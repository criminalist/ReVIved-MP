//! Server settings: flat `key = value` lines (a small TOML subset, no tables or arrays).
//!
//! Two files, in this order: `revived-server.toml` (or the `--config FILE`) first, then
//! `server.cfg` from the working directory, applied on top. `server.cfg` is the owner's file:
//! permanent settings (the account database, the world clock, recording) live there and win over
//! the session settings the launcher rewrites each launch.
//!
//! ```toml
//! port = 7777                 # UDP port
//! bind = "0.0.0.0"            # address to listen on; "127.0.0.1" for loopback tests
//! password = ""               # empty = no password
//! max_players = 16
//! motd = "Welcome to ReVIved"
//! exe_sha256 = ""             # if set, only clients whose larp.exe has this SHA-256 may join
//! clock_start = 720           # game clock at server start, minutes since midnight
//! seconds_per_minute = 2.0    # real seconds per game minute
//! weather = 0                 # weather type hash sent to joiners; 0 = leave the weather alone
//! ambient = false             # B99/A80: share one player's traffic and pedestrians with everyone
//! record = ""                 # B107: folder to record every player's path into ("" = off)
//! database = ""               # B125: postgres:// URL for accounts (login window, saved position);
//!                             # "" = no accounts (or set REVIVED_DATABASE_URL)
//! ```

use std::fmt;

use revived_net::proto::parse_hex32;

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub port: u16,
    pub bind: String,
    pub password: String,
    pub max_players: u8,
    pub motd: String,
    pub exe_sha256: Option<[u8; 32]>,
    pub clock_start: u16,
    pub seconds_per_minute: f64,
    pub weather: u32,
    /// B99/A80: ambient world sync on (host-authoritative traffic and peds). Off by default.
    pub ambient: bool,
    /// B107: record each player's path into this folder (empty = off).
    pub record: String,
    /// B125: PostgreSQL URL for accounts. Empty = no accounts (the server joins players as
    /// before), unless `REVIVED_DATABASE_URL` is set. With a database, players log in or
    /// register before joining, and their last position is saved on leave and restored on join.
    pub database: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            port: 7777,
            bind: "0.0.0.0".into(),
            password: String::new(),
            max_players: 16,
            motd: String::new(),
            exe_sha256: None,
            clock_start: 720,
            seconds_per_minute: 2.0,
            weather: 0,
            ambient: false,
            record: String::new(),
            database: String::new(),
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct ConfigError {
    pub line: usize,
    pub msg: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "revived-server.toml line {}: {}", self.line, self.msg)
    }
}

impl std::error::Error for ConfigError {}

/// Strips a `#` comment that isn't inside a quoted string.
fn strip_comment(line: &str) -> &str {
    let mut in_str = false;
    let mut esc = false;
    for (i, c) in line.char_indices() {
        match c {
            '\\' if in_str && !esc => {
                esc = true;
                continue;
            }
            '"' if !esc => in_str = !in_str,
            '#' if !in_str => return &line[..i],
            _ => {}
        }
        esc = false;
    }
    line
}

fn unquote(v: &str) -> Option<String> {
    let inner = v.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                _ => return None,
            }
        } else {
            out.push(c);
        }
    }
    Some(out)
}

impl Config {
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let mut c = Config::default();
        c.apply(text)?;
        Ok(c)
    }

    /// Applies a flat `key = value` text on top of this config: a key set twice keeps the last
    /// value, so a later file (`server.cfg`) overrides an earlier one (`revived-server.toml`).
    pub fn apply(&mut self, text: &str) -> Result<(), ConfigError> {
        let c = self;
        for (i, raw) in text.lines().enumerate() {
            let line = i + 1;
            let err = |msg: String| ConfigError { line, msg };
            let body = strip_comment(raw).trim();
            if body.is_empty() {
                continue;
            }
            let (k, v) = body
                .split_once('=')
                .ok_or_else(|| err("expected key = value".into()))?;
            let (k, v) = (k.trim(), v.trim());
            let string =
                || unquote(v).ok_or_else(|| err(format!("{k}: expected a \"quoted string\"")));
            fn num<T: std::str::FromStr>(k: &str, v: &str, line: usize) -> Result<T, ConfigError> {
                v.parse().map_err(|_| ConfigError {
                    line,
                    msg: format!("{k}: {v:?} is not a valid number"),
                })
            }
            match k {
                "port" => c.port = num(k, v, line)?,
                "bind" => c.bind = string()?,
                "password" => c.password = string()?,
                "max_players" => {
                    c.max_players = num(k, v, line)?;
                    if !(1..=16).contains(&c.max_players) {
                        return Err(err("max_players must be 1..16".into()));
                    }
                }
                "motd" => c.motd = string()?,
                "record" => c.record = string()?,
                "database" => c.database = string()?,
                "exe_sha256" => {
                    let s = string()?;
                    c.exe_sha256 = if s.is_empty() {
                        None
                    } else {
                        Some(
                            parse_hex32(&s)
                                .ok_or_else(|| err("exe_sha256: expected 64 hex digits".into()))?,
                        )
                    };
                }
                "clock_start" => {
                    c.clock_start = num(k, v, line)?;
                    if c.clock_start >= 1440 {
                        return Err(err("clock_start must be 0..1439".into()));
                    }
                }
                "seconds_per_minute" => {
                    c.seconds_per_minute = num(k, v, line)?;
                    if c.seconds_per_minute.is_nan() || c.seconds_per_minute <= 0.0 {
                        return Err(err("seconds_per_minute must be above 0".into()));
                    }
                }
                "weather" => c.weather = num(k, v, line)?,
                "ambient" => {
                    c.ambient = match v {
                        "true" => true,
                        "false" => false,
                        _ => {
                            return Err(err(format!("ambient: expected true or false, got {v:?}")))
                        }
                    }
                }
                _ => return Err(err(format!("unknown key {k:?}"))),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_every_key() {
        assert_eq!(Config::parse("").unwrap(), Config::default());
        let c = Config::parse(
            r#"
            # test server
            port = 7001
            bind = "127.0.0.1"
            password = "p#w \"x\""   # hash inside quotes is kept
            max_players = 4
            motd = "hi"
            exe_sha256 = "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD"
            clock_start = 90
            seconds_per_minute = 0.5
            weather = 12345
            ambient = true
            database = "postgres://revived@127.0.0.1/revived"
            "#,
        )
        .unwrap();
        assert_eq!(c.port, 7001);
        assert_eq!(c.bind, "127.0.0.1");
        assert_eq!(c.password, "p#w \"x\"");
        assert_eq!(c.max_players, 4);
        assert_eq!(c.exe_sha256.unwrap()[0], 0xba);
        assert_eq!(
            (c.clock_start, c.seconds_per_minute, c.weather),
            (90, 0.5, 12345)
        );
        assert!(c.ambient);
        assert_eq!(c.database, "postgres://revived@127.0.0.1/revived");
        assert_eq!(
            Config::parse("").unwrap().database,
            "",
            "accounts are off by default"
        );
        assert!(Config::parse("ambient = yes").is_err());
    }

    #[test]
    fn a_second_file_overrides_the_first() {
        // server.cfg is applied over revived-server.toml: only the keys it names change.
        let mut c = Config::parse("port = 7001\nmotd = \"first\"\n").unwrap();
        c.apply("port = 7002\ndatabase = \"postgres://x/y\"\n").unwrap();
        assert_eq!((c.port, c.motd.as_str()), (7002, "first"));
        assert_eq!(c.database, "postgres://x/y");
        // A bad key in the overlay is an error like any other.
        assert!(c.apply("nope = 1\n").is_err());
    }

    #[test]
    fn errors_name_the_line() {
        assert_eq!(Config::parse("port = 7777\nport = x").unwrap_err().line, 2);
        assert_eq!(Config::parse("nope = 1").unwrap_err().line, 1);
        assert_eq!(Config::parse("password = bare").unwrap_err().line, 1);
        assert_eq!(Config::parse("max_players = 0").unwrap_err().line, 1);
        assert_eq!(Config::parse("exe_sha256 = \"12\"").unwrap_err().line, 1);
        assert_eq!(Config::parse("port").unwrap_err().line, 1);
    }
}
