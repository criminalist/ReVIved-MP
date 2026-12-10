//! `revived.toml` (next to revived.dll in larp's `mods\`) and `REVIVED_*` environment overrides.
//! (A71 overflow for B92.)
//!
//! **Off by default:** with no `server`, the client logs one line and does nothing else, so a
//! revived.dll dropped into `mods\` without a config changes nothing.
//!
//! ```toml
//! server = "127.0.0.1:7777"   # host:port; empty = ReVIved stays off
//! name = "ChoccyMilk"         # shown to the others (1..24 chars)
//! password = ""               # the server's password, if it has one
//! enabled = true              # false turns ReVIved off without removing the server line
//! tick_hz = 60                # how often the tick reads the game (10..240)
//! overlay = true              # name tags and edge arrows over the game (A67)
//! chat = true                 # in-game text chat overlay (T to open) — independent of `overlay`
//! puppets = false             # A68 test: borrow nearby peds as bodies for other players
//!                             # (writes game memory; off by default)
//! ambient = false             # B99/A80: offer to host ambient traffic/peds and show the host's
//! ```
//! Only a flat `key = value` subset of TOML: strings in double quotes, numbers, true/false, `#`
//! comments. Unknown keys are an error, so a typo doesn't silently do nothing.
//!
//! Environment (the runner sets these; they win over the file): `REVIVED_SERVER`, `REVIVED_NAME`,
//! `REVIVED_PASSWORD`, `REVIVED_ENABLED` (0/1), `REVIVED_TICK_HZ`, `REVIVED_OVERLAY` (0/1), `REVIVED_PUPPETS` (0/1), `REVIVED_AMBIENT` (0/1), `REVIVED_LOG` (log file path),
//! `REVIVED_CLIENT_STATUS` (status JSON path, off when unset), `REVIVED_PAD` (A121 split screen: `none` or 0-3,
//! the one XInput controller this game reads; see `pads.rs`).

use std::fmt;

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub server: String,
    pub name: String,
    pub password: String,
    pub enabled: bool,
    pub tick_hz: u32,
    /// Draw the ghost overlay (A67).
    pub overlay: bool,
    /// In-game text chat (own GDI overlay + keyboard hook). On by default, and separate from
    /// `overlay`: the launcher ships with name tags off but players still expect chat.
    pub chat: bool,
    /// A68: borrow ambient peds as puppets (game-memory writes). Off by default.
    pub puppets: bool,
    /// B99/A80: ambient sync. On: offer to host, and pass the host's traffic/peds to the game. Off by default.
    pub ambient: bool,
    /// Log file; `None` = `revived.log` next to the DLL.
    pub log: Option<String>,
    /// Status JSON for the runner; `None` = none written.
    pub status_file: Option<String>,
    /// A121: the controller this game reads (split screen); `None` = all, as larp does.
    pub pad: Option<super::pads::Pad>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server: String::new(),
            name: "player".into(),
            password: String::new(),
            enabled: true,
            tick_hz: 60,
            overlay: true,
            chat: true,
            puppets: false,
            ambient: false,
            log: None,
            status_file: None,
            pad: None,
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
        if self.line == 0 {
            write!(f, "revived config: {}", self.msg)
        } else {
            write!(f, "revived.toml line {}: {}", self.line, self.msg)
        }
    }
}

fn err(line: usize, msg: impl Into<String>) -> ConfigError {
    ConfigError { line, msg: msg.into() }
}

/// A value without its comment: a quoted string (no escapes but `\"` and `\\`) or a bare word.
fn value(raw: &str, line: usize) -> Result<String, ConfigError> {
    let raw = raw.trim_start();
    if let Some(rest) = raw.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => {
                    let tail = chars.as_str().trim();
                    if !(tail.is_empty() || tail.starts_with('#')) {
                        return Err(err(line, format!("unexpected {tail:?} after the string")));
                    }
                    return Ok(out);
                }
                '\\' => match chars.next() {
                    Some(e @ ('"' | '\\')) => out.push(e),
                    other => return Err(err(line, format!("unsupported escape \\{}", other.unwrap_or(' ')))),
                },
                c => out.push(c),
            }
        }
        Err(err(line, "string without a closing quote"))
    } else {
        Ok(raw.split('#').next().unwrap_or("").trim().to_string())
    }
}

fn boolean(v: &str, line: usize) -> Result<bool, ConfigError> {
    match v {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        _ => Err(err(line, format!("{v:?}: expected true or false"))),
    }
}

impl Config {
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let mut c = Config::default();
        for (i, l) in text.lines().enumerate() {
            let n = i + 1;
            let l = l.trim();
            if l.is_empty() || l.starts_with('#') {
                continue;
            }
            let (k, v) = l.split_once('=').ok_or_else(|| err(n, "expected key = value"))?;
            c.set(k.trim(), &value(v, n)?, n)?;
        }
        c.check(0)?;
        Ok(c)
    }

    fn set(&mut self, key: &str, v: &str, line: usize) -> Result<(), ConfigError> {
        match key {
            "server" => self.server = v.trim().to_string(),
            "name" => self.name = v.trim().to_string(),
            "password" => self.password = v.to_string(),
            "enabled" => self.enabled = boolean(v, line)?,
            "tick_hz" => self.tick_hz = v.parse().map_err(|_| err(line, format!("tick_hz: {v:?} is not a number")))?,
            "overlay" => self.overlay = boolean(v, line)?,
            "chat" => self.chat = boolean(v, line)?,
            "puppets" => self.puppets = boolean(v, line)?,
            "ambient" => self.ambient = boolean(v, line)?,
            "log" => self.log = (!v.is_empty()).then(|| v.to_string()),
            "status_file" => self.status_file = (!v.is_empty()).then(|| v.to_string()),
            "pad" => self.pad = super::pads::parse(v).map_err(|e| err(line, format!("pad: {e}")))?,
            _ => return Err(err(line, format!("unknown key {key:?}"))),
        }
        Ok(())
    }

    fn check(&self, line: usize) -> Result<(), ConfigError> {
        if !(10..=240).contains(&self.tick_hz) {
            return Err(err(line, format!("tick_hz {} is outside 10..240", self.tick_hz)));
        }
        let len = self.name.chars().count();
        if !(1..=24).contains(&len) {
            return Err(err(line, "name must be 1..24 characters"));
        }
        Ok(())
    }

    /// Applies `REVIVED_*` overrides from `get` (normally `std::env::var`).
    pub fn apply_env(&mut self, get: impl Fn(&str) -> Option<String>) -> Result<(), ConfigError> {
        for (var, key) in [
            ("REVIVED_SERVER", "server"),
            ("REVIVED_NAME", "name"),
            ("REVIVED_PASSWORD", "password"),
            ("REVIVED_ENABLED", "enabled"),
            ("REVIVED_TICK_HZ", "tick_hz"),
            ("REVIVED_OVERLAY", "overlay"),
            ("REVIVED_CHAT", "chat"),
            ("REVIVED_PUPPETS", "puppets"),
            ("REVIVED_AMBIENT", "ambient"),
            ("REVIVED_LOG", "log"),
            ("REVIVED_CLIENT_STATUS", "status_file"),
            ("REVIVED_PAD", "pad"),
        ] {
            if let Some(v) = get(var) {
                self.set(key, &v, 0).map_err(|e| err(0, format!("{var}: {}", e.msg)))?;
            }
        }
        self.check(0)
    }

    /// True when ReVIved should connect: enabled and a server is set.
    pub fn active(&self) -> bool {
        self.enabled && !self.server.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_is_off() {
        let c = Config::parse("").unwrap();
        assert!(!c.active());
        assert_eq!(c.tick_hz, 60);
        assert!(!c.puppets, "puppets are off unless asked for");
        assert!(!c.ambient, "ambient sync is off unless asked for");
        assert!(c.chat, "chat is on unless asked off");
    }

    #[test]
    fn full_file() {
        let c = Config::parse(
            "# hi\nserver = \"127.0.0.1:7777\"  # loopback\nname = \"Choccy \\\"M\\\"\"\npassword = \"a#b\"\nenabled = true\ntick_hz = 120\n",
        )
        .unwrap();
        assert_eq!(c.server, "127.0.0.1:7777");
        assert_eq!(c.name, "Choccy \"M\"");
        assert_eq!(c.password, "a#b");
        assert_eq!(c.tick_hz, 120);
        assert!(c.active() && c.overlay);
        assert!(!Config::parse("overlay = false").unwrap().overlay);
        assert!(!Config::parse("chat = false").unwrap().chat);
        // The launcher turns the tag overlay off; chat must survive that (REVIVED_OVERLAY=0).
        let mut c = Config::parse("overlay = false").unwrap();
        c.apply_env(|k| (k == "REVIVED_OVERLAY").then(|| "0".into())).unwrap();
        assert!(c.chat);
    }

    #[test]
    fn errors_name_the_line() {
        assert_eq!(Config::parse("server = 1\nserevr = \"x\"").unwrap_err().line, 2);
        assert!(Config::parse("tick_hz = 5").is_err());
        assert!(Config::parse("name = \"\"").is_err());
        assert!(Config::parse("name = \"x").is_err());
        assert!(Config::parse("enabled = yes").is_err());
    }

    #[test]
    fn env_wins_and_can_turn_off() {
        let mut c = Config::parse("server = \"a:1\"\nname = \"file\"").unwrap();
        c.apply_env(|k| match k {
            "REVIVED_NAME" => Some("env".into()),
            "REVIVED_CLIENT_STATUS" => Some("C:\\s.json".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!((c.name.as_str(), c.status_file.as_deref()), ("env", Some("C:\\s.json")));
        assert!(c.active());
        c.apply_env(|k| (k == "REVIVED_ENABLED").then(|| "0".into())).unwrap();
        assert!(!c.active());
        assert!(c.apply_env(|k| (k == "REVIVED_TICK_HZ").then(|| "x".into())).is_err());
    }
}
