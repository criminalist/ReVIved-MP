//! revived-server: UDP relay and session owner. Owner: Agent B (B91).
//!
//! ```text
//! revived-server [--config revived-server.toml] [--port N] [--bind ADDR] [--password PW] [--ambient] [--record DIR]
//! ```
//! With no `--config`, `revived-server.toml` next to the working directory is read if it exists.
//! Then `server.cfg` (same folder) is applied on top: it is the owner's file and wins, so it can
//! hold the address and port, the account database and anything else permanently.
//! Logs go to stdout, one line each, prefixed with seconds since start.

use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use revived_net::Socket;
use revived_server::record::{Rec, Recorder};
use revived_server::{Config, LogLine, Server, TICK_US};

const USAGE: &str = "usage: revived-server [--config FILE] [--port N] [--bind ADDR] [--password PW] [--ambient] [--record DIR] [--database URL]";

static STOP: AtomicBool = AtomicBool::new(false);

fn version() -> [u16; 3] {
    let v: Vec<u16> = env!("CARGO_PKG_VERSION")
        .split('.')
        .map(|x| x.parse().unwrap_or(0))
        .collect();
    [v[0], v[1], v[2]]
}

/// Where `server.cfg` is looked for, in the order applied (a later file wins): next to the
/// executable first, then the working directory. The launcher starts the exe from `server\`,
/// while a double-clicked `Host-Server.cmd` has the package root as its working directory, so
/// both launch styles find the same file.
fn server_cfg_paths() -> Vec<std::path::PathBuf> {
    let mut v = Vec::new();
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(std::path::Path::to_path_buf))
    {
        v.push(dir.join("server.cfg"));
    }
    v.push(std::path::PathBuf::from("server.cfg"));
    v
}

fn load_config(args: &[String]) -> Result<Config, String> {
    let mut path = None;
    let mut over: Vec<(&str, &str)> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let val = || {
            args.get(i + 1)
                .map(|s| s.as_str())
                .ok_or(format!("{flag} needs a value\n{USAGE}"))
        };
        match flag {
            "--config" => path = Some(val()?.to_string()),
            // B99: switch ambient sync on (takes no value).
            "--ambient" => {
                over.push((flag, "true"));
                i += 1;
                continue;
            }
            "--port" | "--bind" | "--password" | "--record" | "--database" => {
                over.push((flag, val()?))
            }
            "-h" | "--help" => return Err(USAGE.into()),
            _ => return Err(format!("unknown argument {flag:?}\n{USAGE}")),
        }
        i += 2;
    }
    let mut cfg = match &path {
        Some(p) => {
            let text = std::fs::read_to_string(p).map_err(|e| format!("can't read {p}: {e}"))?;
            Config::parse(&text).map_err(|e| e.to_string())?
        }
        None => match std::fs::read_to_string("revived-server.toml") {
            Ok(text) => Config::parse(&text).map_err(|e| e.to_string())?,
            Err(_) => Config::default(),
        },
    };
    // server.cfg: the owner's file, applied last so its keys win (address and port, database,
    // world clock...). It is read whether or not revived-server.toml exists, and command-line
    // flags still override both.
    for path in server_cfg_paths() {
        if let Ok(text) = std::fs::read_to_string(&path) {
            cfg.apply(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        }
    }
    for (flag, v) in over {
        match flag {
            "--port" => {
                cfg.port = v
                    .parse()
                    .map_err(|_| format!("--port: {v:?} is not a port"))?
            }
            "--bind" => cfg.bind = v.to_string(),
            "--password" => cfg.password = v.to_string(),
            "--record" => cfg.record = v.to_string(),
            "--database" => cfg.database = v.to_string(),
            "--ambient" => cfg.ambient = true,
            _ => unreachable!(),
        }
    }
    Ok(cfg)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cfg = match load_config(&args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let addr = format!("{}:{}", cfg.bind, cfg.port);
    let mut sock = match Socket::bind(&addr) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("can't listen on udp {addr}: {e}");
            return ExitCode::from(1);
        }
    };
    let start = Instant::now();
    let now_us = || start.elapsed().as_micros() as u64;
    let log = |msg: String| println!("[{:9.3}] {msg}", start.elapsed().as_secs_f64());
    log(format!(
        "revived-server {} listening on udp {} (proto {}, max {} players, password {}, build check {})",
        env!("CARGO_PKG_VERSION"),
        sock.local_addr().map(|a| a.to_string()).unwrap_or(addr),
        revived_net::proto::PROTO,
        cfg.max_players,
        if cfg.password.is_empty() { "off" } else { "on" },
        if cfg.exe_sha256.is_some() { "on" } else { "off" },
    ));
    let _ = stdin_quit();
    let mut rec = match Recording::start(&cfg.record, now_us()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(1);
        }
    };
    if let Some(r) = &rec {
        log(format!(
            "recording every player's path into {} (B107)",
            r.dir.display()
        ));
    }
    // B125: accounts (login window, saved position) when a database is configured, by
    // `database = "..."` in the config or `REVIVED_DATABASE_URL` in the environment. A server
    // meant to have accounts must not silently run without them, so a bad database stops it.
    let database = if cfg.database.trim().is_empty() {
        std::env::var("REVIVED_DATABASE_URL").unwrap_or_default()
    } else {
        cfg.database.clone()
    };
    let mut server = Server::new(cfg, version());
    if !database.trim().is_empty() {
        match revived_server::accounts::Accounts::connect(&database) {
            Ok(accounts) => {
                server.set_accounts(accounts);
                log("accounts on (B125): players log in or register; positions are saved".into());
            }
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::from(1);
            }
        }
    }
    let send = |sock: &Socket, out: Vec<(revived_net::proto::Packet, SocketAddr)>| {
        for (p, to) in out {
            if let Err(e) = sock.send(&p, to) {
                // Over-size or a dead address: worth a line, never fatal.
                println!(
                    "[{:9.3}] send to {to} failed: {e}",
                    start.elapsed().as_secs_f64()
                );
            }
        }
    };
    let mut next_tick = now_us();
    let mut next_status = 60_000_000;
    while !STOP.load(Ordering::Relaxed) {
        loop {
            match sock.recv() {
                Ok(Some((p, from))) => {
                    let out = server.handle(p, from, now_us());
                    send(&sock, out);
                }
                Ok(None) => break,
                Err(e) => {
                    log(format!("recv error: {e}"));
                    break;
                }
            }
        }
        let t = now_us();
        if t >= next_tick {
            let out = server.tick(t);
            send(&sock, out);
            if let Some(r) = &mut rec {
                let recs = r.rec.feed(server.states());
                if let Err(e) = r.write(recs) {
                    log(format!("recording stopped: {e}"));
                    rec = None;
                }
            }
            next_tick += TICK_US;
            if next_tick < t {
                next_tick = t + TICK_US; // fell behind (suspend): don't burst
            }
        }
        for l in server.log.drain(..) {
            log(match l {
                LogLine::Joined { id, name, addr } => format!("join  #{id} {name:?} from {addr}"),
                LogLine::Left { id, name, why } => format!("leave #{id} {name:?} ({why})"),
                LogLine::Refused { addr, reason, text } => {
                    format!("refused {addr}: {reason:?}: {text}")
                }
                LogLine::Notice { text } => text,
                LogLine::Chat { id, text } => format!("chat  #{id}: {text}"),
                LogLine::AmbientSource { id, source } if id == source => {
                    format!("world #{id} hosts its own area")
                }
                LogLine::AmbientSource { id, source: 0 } => {
                    format!("world #{id} has no host in reach")
                }
                LogLine::AmbientSource { id, source } => format!("world #{id} follows #{source}"),
            });
        }
        if t >= next_status {
            next_status = t + 60_000_000;
            log(format!(
                "status: {} players {:?}, {} bad datagrams, {} unrelayed events",
                server.player_count(),
                server.player_names(),
                sock.rejected,
                server.dropped_events
            ));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    send(&sock, server.shutdown());
    log("stopped".into());
    ExitCode::SUCCESS
}

/// B107: `--record DIR` / `record = "DIR"`: the recorder plus its open files.
struct Recording {
    dir: std::path::PathBuf,
    rec: Recorder,
    files: std::collections::HashMap<String, std::fs::File>,
}

impl Recording {
    fn start(dir: &str, now_us: u64) -> Result<Option<Self>, String> {
        if dir.is_empty() {
            return Ok(None);
        }
        // A folder per run, so a restart never overwrites an earlier recording.
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let dir = std::path::Path::new(dir).join(format!("session-{stamp}"));
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("can't create recording folder {}: {e}", dir.display()))?;
        Ok(Some(Self {
            dir,
            rec: Recorder::new(now_us, env!("CARGO_PKG_VERSION")),
            files: Default::default(),
        }))
    }

    fn write(&mut self, recs: Vec<Rec>) -> std::io::Result<()> {
        use std::io::Write;
        for r in recs {
            match r {
                Rec::Open { file, header } => {
                    let mut f = std::fs::File::create(self.dir.join(&file))?;
                    f.write_all(header.as_bytes())?;
                    self.files.insert(file, f);
                }
                Rec::Line { file, line } => {
                    if let Some(f) = self.files.get_mut(&file) {
                        writeln!(f, "{line}")?;
                    }
                }
                Rec::Close { file } => {
                    self.files.remove(&file);
                }
            }
        }
        Ok(())
    }
}

/// A stdin line "quit" stops the server cleanly (Bye to everyone). Ctrl+C or killing the process
/// also works; players then time out after 10 s.
fn stdin_quit() -> std::io::Result<()> {
    std::thread::Builder::new().name("stdin".into()).spawn(|| {
        let mut line = String::new();
        while std::io::stdin()
            .read_line(&mut line)
            .map(|n| n > 0)
            .unwrap_or(false)
        {
            if line.trim() == "quit" {
                STOP.store(true, Ordering::Relaxed);
                return;
            }
            line.clear();
        }
    })?;
    Ok(())
}
