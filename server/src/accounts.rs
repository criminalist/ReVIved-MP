//! B125: accounts for the server, kept off its UDP loop.
//!
//! The server's loop must never wait on PostgreSQL: a login hashes a password with Argon2id
//! (~100 ms), which would stall every player's relay. So this module owns one worker thread that
//! holds the [`BlockingDb`](revived_db::BlockingDb) and does all database work: the loop sends a
//! [`Request`] and reads the answers from [`Accounts::poll`] on later iterations, exactly like
//! the net thread's mailboxes.
//!
//! One worker is enough: logins are rare, and one at a time keeps the hardware-binding and
//! username checks race-free without extra locking. Position saves are fire-and-forget: a lost
//! save only costs a few metres on the next join.

use std::net::SocketAddr;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};

use revived_db::{BlockingDb, DbConfig, NewPlayer};

/// Work for the database worker.
pub enum Request {
    /// Log in (`register = false`) or create (`register = true`) the account.
    Login {
        addr: SocketAddr,
        username: String,
        password: String,
        register: bool,
    },
    /// Remember where the player left from.
    SavePos { player_id: i64, pos: [f64; 3] },
}

/// A successful login: who the player is and where they left last time.
#[derive(Clone, Debug, PartialEq)]
pub struct Login {
    pub player_id: i64,
    /// The account's display name, used as the in-game name.
    pub name: String,
    /// The last saved place, if any.
    pub spawn: Option<[f64; 3]>,
}

/// An answer from the database worker.
pub enum Reply {
    Login {
        addr: SocketAddr,
        result: Result<Login, String>,
    },
    /// A save failed (logged by the caller). The player keeps playing.
    SaveFailed { player_id: i64, error: String },
}

/// The server's handle to the database worker.
pub struct Accounts {
    tx: Sender<Request>,
    rx: Receiver<Reply>,
}

impl Accounts {
    /// Connects (and migrates) a database, then starts the worker.
    ///
    /// `url` may come from `revived-server.toml` (`database = "..."`) or, when empty, from
    /// `REVIVED_DATABASE_URL` (read by [`DbConfig::from_env`]).
    pub fn connect(url: &str) -> Result<Self, String> {
        let mut cfg = if url.trim().is_empty() {
            DbConfig::from_env().map_err(|e| format!("accounts: {e}"))?
        } else {
            DbConfig::new(url.trim())
        };
        // The server process is the only user of this pool; a small one is plenty.
        cfg.max_connections = cfg.max_connections.min(4);
        cfg.min_connections = 0;
        let db = BlockingDb::open(&cfg)
            .map_err(|e| format!("accounts: cannot open the database: {e}"))?;
        Ok(Self::spawn(db))
    }

    /// Builds the handle from channels, for a caller that runs its own worker (tests: a fake
    /// database that answers instantly).
    pub fn from_channels(tx: Sender<Request>, rx: Receiver<Reply>) -> Self {
        Self { tx, rx }
    }

    /// Starts the worker on an already opened database (tests, or a caller that opened it itself).
    pub fn spawn(db: BlockingDb) -> Self {
        let (tx, req_rx) = std::sync::mpsc::channel();
        let (rep_tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("revived-accounts".into())
            .spawn(move || worker(db, req_rx, rep_tx))
            .expect("spawn the accounts thread");
        Self { tx, rx }
    }

    /// Sends work to the worker. `false` = the worker is gone (never for a live process).
    pub fn send(&self, req: Request) -> bool {
        self.tx.send(req).is_ok()
    }

    /// Saves a position without waiting for it.
    pub fn save_position(&self, player_id: i64, pos: [f64; 3]) {
        let _ = self.send(Request::SavePos { player_id, pos });
    }

    /// Takes every finished login; save failures are returned so the caller can log them.
    pub fn poll(&self) -> (Vec<(SocketAddr, Result<Login, String>)>, Vec<String>) {
        let mut logins = Vec::new();
        let mut failures = Vec::new();
        loop {
            match self.rx.try_recv() {
                Ok(Reply::Login { addr, result }) => logins.push((addr, result)),
                Ok(Reply::SaveFailed { player_id, error }) => failures.push(format!(
                    "position of account {player_id} not saved: {error}"
                )),
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
        (logins, failures)
    }
}

/// The worker: one database operation at a time, in request order.
fn worker(db: BlockingDb, req_rx: Receiver<Request>, rep_tx: Sender<Reply>) {
    while let Ok(req) = req_rx.recv() {
        match req {
            Request::Login {
                addr,
                username,
                password,
                register,
            } => {
                let result = login(&db, &username, &password, register);
                if rep_tx.send(Reply::Login { addr, result }).is_err() {
                    return;
                }
            }
            Request::SavePos { player_id, pos } => match db.players().save_position(player_id, pos)
            {
                Ok(()) => {}
                Err(e) => {
                    let _ = rep_tx.send(Reply::SaveFailed {
                        player_id,
                        error: e.to_string(),
                    });
                }
            },
        }
    }
    let _ = db.shutdown();
}

/// Log in or register, then load the saved place. Every error is player-facing text.
fn login(db: &BlockingDb, username: &str, password: &str, register: bool) -> Result<Login, String> {
    let players = db.players();
    let found = players
        .find_by_username(username)
        .map_err(|e| format!("database error: {e}"))?;
    let player = match (found, register) {
        (Some(p), false) => {
            let ok = players
                .verify_password(p.id, password)
                .map_err(|e| format!("database error: {e}"))?;
            if !ok {
                return Err("wrong password".into());
            }
            p
        }
        (Some(_), true) => return Err("that name is taken; log in instead".into()),
        (None, true) => players
            .create(NewPlayer::new(username).password(password))
            .map_err(|e| match e {
                revived_db::Error::UsernameTaken(n) => format!("the name {n:?} is taken"),
                revived_db::Error::Invalid { field, reason } => format!("{field}: {reason}"),
                other => format!("database error: {other}"),
            })?,
        (None, false) => return Err("no account with that name; press F2 to register".into()),
    };
    if player.is_banned_now() {
        return Err("this account is banned".into());
    }
    let _ = players.touch(player.id);
    let spawn = players
        .position(player.id)
        .map_err(|e| format!("database error: {e}"))?;
    Ok(Login {
        player_id: player.id,
        name: player.display_name,
        spawn,
    })
}
