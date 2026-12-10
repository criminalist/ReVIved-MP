//! Connection and pool configuration.
//!
//! The module reads a normal PostgreSQL URL plus a handful of environment variables, so the server
//! can keep its existing "environment first, config file second" style. Passwords are never
//! printed: [`DbConfig`]'s `Debug` implementation redacts them.

use std::fmt;
use std::time::Duration;

use crate::error::{Error, Result};

/// Connections kept open even when idle. Eager connections make the first login after a quiet
/// period cheap; two is enough for a small server and costs almost nothing.
pub const DEFAULT_MIN_CONNECTIONS: u32 = 2;
/// Upper bound on concurrent queries. Each character/page query is short, so 16 covers a busy
/// 60 Hz server with several admin/tools requests in flight without letting a bug exhaust Postgres.
pub const DEFAULT_MAX_CONNECTIONS: u32 = 16;
/// How long a query waits for a free connection before failing.
pub const DEFAULT_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);
/// Idle connections are closed after this long; the pool reopens them on demand.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(600);
/// A connection is recycled after this long, which also rotates server-side prepared statements.
pub const DEFAULT_MAX_LIFETIME: Duration = Duration::from_secs(1800);
/// Prepared statements cached per connection. The API has a small, fixed set of queries.
pub const DEFAULT_STATEMENT_CACHE: usize = 64;
/// Default `application_name`, visible in `pg_stat_activity`.
pub const DEFAULT_APPLICATION_NAME: &str = "revived";

/// Everything needed to build a pool.
///
/// ```
/// use revived_db::DbConfig;
///
/// let mut cfg = DbConfig::new("postgres://revived:secret@127.0.0.1:5432/revived");
/// cfg.max_connections = 32;
/// assert!(!format!("{cfg:?}").contains("secret"), "the password must stay out of logs");
/// ```
#[derive(Clone)]
pub struct DbConfig {
    /// PostgreSQL URL, e.g. `postgres://user:password@host:5432/database`.
    pub url: String,
    /// Pool size ceiling.
    pub max_connections: u32,
    /// Connections opened eagerly.
    pub min_connections: u32,
    /// Maximum wait for a free pooled connection.
    pub acquire_timeout: Duration,
    /// Close idle connections after this long; `None` keeps them until `max_lifetime`.
    pub idle_timeout: Option<Duration>,
    /// Recycle a connection after this long; `None` keeps it forever.
    pub max_lifetime: Option<Duration>,
    /// Prepared statements cached per connection.
    pub statement_cache: usize,
    /// Shown in `pg_stat_activity.application_name`.
    pub application_name: String,
    /// Run the embedded migrations from [`crate::Db::open`].
    pub auto_migrate: bool,
}

impl DbConfig {
    /// Defaults for a local/LAN server. The URL is the only required value.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            max_connections: DEFAULT_MAX_CONNECTIONS,
            min_connections: DEFAULT_MIN_CONNECTIONS,
            acquire_timeout: DEFAULT_ACQUIRE_TIMEOUT,
            idle_timeout: Some(DEFAULT_IDLE_TIMEOUT),
            max_lifetime: Some(DEFAULT_MAX_LIFETIME),
            statement_cache: DEFAULT_STATEMENT_CACHE,
            application_name: DEFAULT_APPLICATION_NAME.to_string(),
            auto_migrate: true,
        }
    }

    /// Read `REVIVED_DATABASE_URL` (falling back to the conventional `DATABASE_URL`) and the
    /// optional `REVIVED_DB_*` tuning variables from the process environment.
    pub fn from_env() -> Result<Self> {
        Self::from_env_with(|key| std::env::var(key).ok())
    }

    /// Testable form of [`DbConfig::from_env`]: the closure is the environment.
    pub fn from_env_with(get: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let url = get("REVIVED_DATABASE_URL")
            .or_else(|| get("DATABASE_URL"))
            .filter(|url| !url.trim().is_empty())
            .ok_or_else(|| {
                Error::Config(
                    "set REVIVED_DATABASE_URL (or DATABASE_URL) to a postgres:// URL".into(),
                )
            })?;

        let mut cfg = Self::new(url);
        if let Some(value) = get("REVIVED_DB_MAX_CONNECTIONS") {
            cfg.max_connections = parse_number("REVIVED_DB_MAX_CONNECTIONS", &value)?;
        }
        if let Some(value) = get("REVIVED_DB_MIN_CONNECTIONS") {
            cfg.min_connections = parse_number("REVIVED_DB_MIN_CONNECTIONS", &value)?;
        }
        if let Some(value) = get("REVIVED_DB_ACQUIRE_TIMEOUT_MS") {
            cfg.acquire_timeout = Duration::from_millis(parse_number::<u64>(
                "REVIVED_DB_ACQUIRE_TIMEOUT_MS",
                &value,
            )?);
        }
        if let Some(value) = get("REVIVED_DB_IDLE_TIMEOUT_MS") {
            cfg.idle_timeout = timeout_from_ms("REVIVED_DB_IDLE_TIMEOUT_MS", &value)?;
        }
        if let Some(value) = get("REVIVED_DB_MAX_LIFETIME_MS") {
            cfg.max_lifetime = timeout_from_ms("REVIVED_DB_MAX_LIFETIME_MS", &value)?;
        }
        if let Some(value) = get("REVIVED_DB_STATEMENT_CACHE") {
            cfg.statement_cache = parse_number("REVIVED_DB_STATEMENT_CACHE", &value)?;
        }
        if let Some(value) = get("REVIVED_DB_APPLICATION_NAME") {
            cfg.application_name = value;
        }
        if let Some(value) = get("REVIVED_DB_AUTO_MIGRATE") {
            cfg.auto_migrate = parse_bool("REVIVED_DB_AUTO_MIGRATE", &value)?;
        }

        cfg.validate()?;
        Ok(cfg)
    }

    /// Check that the pool and URL settings make sense before a connection is attempted.
    pub fn validate(&self) -> Result<()> {
        let url = self.url.trim();
        if !(url.starts_with("postgres://") || url.starts_with("postgresql://")) {
            return Err(Error::Config(
                "the database URL must start with postgres:// or postgresql://".into(),
            ));
        }
        if self.max_connections == 0 {
            return Err(Error::Config("max_connections must be at least 1".into()));
        }
        if self.min_connections > self.max_connections {
            return Err(Error::Config(
                "min_connections cannot be greater than max_connections".into(),
            ));
        }
        if self.acquire_timeout.is_zero() {
            return Err(Error::Config(
                "acquire_timeout must be greater than zero".into(),
            ));
        }
        if self.statement_cache == 0 {
            return Err(Error::Config("statement_cache must be at least 1".into()));
        }
        if self.application_name.trim().is_empty() || self.application_name.len() > 63 {
            return Err(Error::Config(
                "application_name must be 1..=63 bytes (PostgreSQL's limit)".into(),
            ));
        }
        if self.application_name.chars().any(char::is_control) {
            return Err(Error::Config(
                "application_name must not contain control characters".into(),
            ));
        }
        if matches!(self.idle_timeout, Some(timeout) if timeout.is_zero()) {
            return Err(Error::Config(
                "idle_timeout must be greater than zero or None".into(),
            ));
        }
        if matches!(self.max_lifetime, Some(timeout) if timeout.is_zero()) {
            return Err(Error::Config(
                "max_lifetime must be greater than zero or None".into(),
            ));
        }
        Ok(())
    }

    /// The URL with the password replaced by `***`, safe for logs and error messages.
    pub fn redacted_url(&self) -> String {
        let Some(scheme_end) = self.url.find("://") else {
            return self.url.clone();
        };
        let rest = &self.url[scheme_end + 3..];
        let Some(at) = rest.rfind('@') else {
            return self.url.clone();
        };
        let userinfo = &rest[..at];
        let Some(colon) = userinfo.find(':') else {
            return self.url.clone();
        };
        format!(
            "{}://{}:***@{}",
            &self.url[..scheme_end],
            &userinfo[..colon],
            &rest[at + 1..]
        )
    }
}

impl fmt::Debug for DbConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DbConfig")
            .field("url", &self.redacted_url())
            .field("max_connections", &self.max_connections)
            .field("min_connections", &self.min_connections)
            .field("acquire_timeout", &self.acquire_timeout)
            .field("idle_timeout", &self.idle_timeout)
            .field("max_lifetime", &self.max_lifetime)
            .field("statement_cache", &self.statement_cache)
            .field("application_name", &self.application_name)
            .field("auto_migrate", &self.auto_migrate)
            .finish()
    }
}

fn parse_number<T: std::str::FromStr>(name: &str, value: &str) -> Result<T> {
    value
        .trim()
        .parse()
        .map_err(|_| Error::Config(format!("{name}: {value:?} is not a number")))
}

fn parse_bool(name: &str, value: &str) -> Result<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(Error::Config(format!("{name}: {value:?} is not a boolean"))),
    }
}

/// `0` disables the timeout; any other value is milliseconds.
fn timeout_from_ms(name: &str, value: &str) -> Result<Option<Duration>> {
    let ms: u64 = parse_number(name, value)?;
    Ok((ms > 0).then(|| Duration::from_millis(ms)))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |key| map.get(key).cloned()
    }

    #[test]
    fn defaults_are_sane() {
        let cfg = DbConfig::new("postgres://revived@127.0.0.1/revived");
        cfg.validate().unwrap();
        assert_eq!(cfg.max_connections, DEFAULT_MAX_CONNECTIONS);
        assert_eq!(cfg.min_connections, DEFAULT_MIN_CONNECTIONS);
        assert!(cfg.auto_migrate);
    }

    #[test]
    fn env_overrides_every_knob() {
        let cfg = DbConfig::from_env_with(env(&[
            ("REVIVED_DATABASE_URL", "postgres://u:p@db:5432/revived"),
            ("REVIVED_DB_MAX_CONNECTIONS", "32"),
            ("REVIVED_DB_MIN_CONNECTIONS", "4"),
            ("REVIVED_DB_ACQUIRE_TIMEOUT_MS", "1500"),
            ("REVIVED_DB_IDLE_TIMEOUT_MS", "0"),
            ("REVIVED_DB_MAX_LIFETIME_MS", "60000"),
            ("REVIVED_DB_STATEMENT_CACHE", "128"),
            ("REVIVED_DB_APPLICATION_NAME", "revived-test"),
            ("REVIVED_DB_AUTO_MIGRATE", "no"),
        ]))
        .unwrap();
        assert_eq!(cfg.url, "postgres://u:p@db:5432/revived");
        assert_eq!(cfg.max_connections, 32);
        assert_eq!(cfg.min_connections, 4);
        assert_eq!(cfg.acquire_timeout, Duration::from_millis(1500));
        assert_eq!(cfg.idle_timeout, None);
        assert_eq!(cfg.max_lifetime, Some(Duration::from_secs(60)));
        assert_eq!(cfg.statement_cache, 128);
        assert_eq!(cfg.application_name, "revived-test");
        assert!(!cfg.auto_migrate);
    }

    #[test]
    fn database_url_is_the_fallback() {
        let cfg = DbConfig::from_env_with(env(&[(
            "DATABASE_URL",
            "postgresql://revived@localhost/revived",
        )]))
        .unwrap();
        assert_eq!(cfg.url, "postgresql://revived@localhost/revived");
    }

    #[test]
    fn missing_url_is_an_error() {
        let err = DbConfig::from_env_with(env(&[])).unwrap_err();
        assert!(matches!(err, Error::Config(_)));
    }

    #[test]
    fn invalid_values_are_rejected() {
        assert!(DbConfig::from_env_with(env(&[("REVIVED_DATABASE_URL", "mysql://x"),])).is_err());
        assert!(DbConfig::from_env_with(env(&[
            ("REVIVED_DATABASE_URL", "postgres://x"),
            ("REVIVED_DB_MAX_CONNECTIONS", "many"),
        ]))
        .is_err());
        assert!(DbConfig::from_env_with(env(&[
            ("REVIVED_DATABASE_URL", "postgres://x"),
            ("REVIVED_DB_MIN_CONNECTIONS", "17"),
        ]))
        .is_err());
    }

    #[test]
    fn debug_redacts_the_password() {
        let cfg = DbConfig::new("postgres://revived:supersecret@db.example:5432/revived");
        let text = format!("{cfg:?}");
        assert!(!text.contains("supersecret"), "{text}");
        assert!(
            text.contains("revived:***@db.example:5432/revived"),
            "{text}"
        );
    }

    #[test]
    fn redaction_handles_urls_without_credentials() {
        let cfg = DbConfig::new("postgres://db.example/revived");
        assert_eq!(cfg.redacted_url(), "postgres://db.example/revived");
        let cfg = DbConfig::new("postgres://user@db.example/revived");
        assert_eq!(cfg.redacted_url(), "postgres://user@db.example/revived");
    }
}
