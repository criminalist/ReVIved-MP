//! revived-server: UDP relay and session owner (docs/protocol.md "Server rules"). Owner: Agent B (B91).
//!
//! [`Server`] does no I/O and reads no clock: `handle` takes one packet, `tick` runs the 20 Hz
//! relay, and both return the packets to send. `main.rs` wires it to a socket.

pub mod accounts;
pub mod ambient;
pub mod combat;
pub mod config;
pub mod record;

/// Oldest 0.0.x client this server accepts (0.0.33: Outfit event; 0.0.35: shooter id in Shot/Hit, B98;
/// 0.0.47: vehicle colours in PlayerState, B102; 0.0.50: aim direction in PlayerState, B117; 0.0.62: VehicleStatus health on the title's 0..1 scale, a 0.0.61
/// client sets every car copy to health 0; 0.0.63: vehicle presets in the ambient rot slots, AmbientCombat, Wanted;
/// 0.0.64: outfit lists end with outfit asset references and NPC copies are dressed from those alone, a wanted
/// player hosts its area: a 0.0.63 client next to 0.0.64 ones would dress and host differently;
/// 0.0.68: AmbientKill carries hits (how >= 0x80), which a host before 0.0.68 would take for a death).
/// 0.0.77: Welcome carries the saved spawn and the account messages exist (B125); an older client
/// cannot decode the new Welcome.
/// Applies once the
/// server itself is at least this version.
pub const MIN_PATCH_0_0: u16 = 77;
/// A123: most world object states kept for joiners (B124: the least recently reported goes first).
pub const MAX_OBJECTS: usize = 2000;
/// A123: object states a joiner (or a restarted client) gets: the newest this many, through its paced backlog (B124).
pub const JOIN_OBJECTS: usize = 300;

use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::hash::{BuildHasher, Hasher};
use std::net::SocketAddr;

use revived_net::proto::{
    password_hash, Event, Message, Packet, PlayerState, RefuseReason, SnapshotEntry,
    MAX_AMBIENT_PER_MSG, MAX_NAME,
};
use revived_net::{raw, Connection};

use crate::accounts::Accounts;

pub use config::Config;

/// Relay rate (docs/protocol.md: Welcome tick rate 20).
pub const TICK_RATE: u8 = 20;
pub const TICK_US: u64 = 1_000_000 / TICK_RATE as u64;
/// A player silent this long is dropped with Leave.
pub const PLAYER_TIMEOUT_US: u64 = 10_000_000;
/// B106: a Hello under a joined player's name, from that player's IP, replaces that player once it has
/// been silent this long (a restarted client); a live player's name stays taken.
pub const TAKEOVER_SILENT_US: u64 = 1_000_000;
/// Clock is sent this often.
pub const CLOCK_EVERY_US: u64 = 30_000_000;
/// Most addresses holding a Challenge at once; the oldest is forgotten past this.
const MAX_PENDING: usize = 64;
/// B125: joined players' positions are saved this often (plus on leave and shutdown), so a
/// server crash costs at most this much walking.
pub const POS_SAVE_EVERY_US: u64 = 10_000_000;

/// Bye reasons sent by the server.
pub mod bye {
    pub const SHUTDOWN: u8 = 1;
}

struct Player {
    id: u8,
    name: String,
    addr: SocketAddr,
    conn: Connection,
    /// The salt this player answered, so a resent Hello (lost Welcome) is accepted without a
    /// new Challenge.
    salt: [u8; 16],
    last_heard_us: u64,
    /// Newest state and the server time it arrived.
    state: Option<(u64, PlayerState)>,
    shots: combat::Bucket,
    hits: combat::Bucket,
    /// B102: their last outfit (A77), handed to players who join later.
    outfit: Option<Vec<[u32; 2]>>,
    /// B106: who else was in when this session started. A resent Welcome (the first was lost) lists
    /// these, not today's roster: Join/Leave since then are already queued on the same session, so the
    /// current roster plus those events would announce some players twice.
    roster: Vec<(u8, String)>,
    /// B121: the ambient host's ped outfits and vehicle looks for a player who starts following it (up to
    /// 64 + 120 events of up to ~800 bytes). Fed into `conn` a few at a time by `tick` (see
    /// [`BACKLOG_IN_FLIGHT`]), so a chat, shot or hit queued after them waits ~0.2 s, not the ~8 s the whole
    /// backlog takes to drain. A live outfit or look for the same key drops the pending one.
    backlog: VecDeque<Event>,
    /// B121: AmbientCombat and Wanted from this player, rate-limited (see `combat`).
    ambient_combat: combat::Bucket,
    wanted: combat::Bucket,
    /// A123: world object states (broken, looted) this player may report.
    objects: combat::Bucket,
    /// B125: the database account this player logged in as (`None` without accounts).
    account: Option<i64>,
    /// B125: where the account last left, sent in Welcome so the client can put the player back.
    spawn: Option<[f64; 3]>,
}

/// B121: a player's join backlog is fed into its connection while fewer reliable events than this wait there.
pub const BACKLOG_IN_FLIGHT: usize = 4;

/// B121: the backlog event `ev` is about the same thing as `live` (an ambient ped outfit or vehicle look by key).
fn same_subject(ev: &Event, live: &Event) -> bool {
    match (ev, live) {
        (Event::AmbientOutfit { key: a, .. }, Event::AmbientOutfit { key: b, .. }) => a == b,
        (Event::VehicleLook { key: a, .. }, Event::VehicleLook { key: b, .. }) => a == b,
        _ => false,
    }
}

impl Player {
    /// B121: a live ambient outfit or look: drop a pending backlog copy for the same key (it is older), then send.
    fn send_live(&mut self, ev: Event) {
        self.backlog.retain(|b| !same_subject(b, &ev));
        self.conn.send_event(ev);
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum LogLine {
    Joined {
        id: u8,
        name: String,
        addr: SocketAddr,
    },
    /// B125: something worth a line that no other variant covers (a failed position save).
    Notice {
        text: String,
    },
    Left {
        id: u8,
        name: String,
        why: &'static str,
    },
    Refused {
        addr: SocketAddr,
        reason: RefuseReason,
        text: String,
    },
    Chat {
        id: u8,
        text: String,
    },
    /// A118: player `id` now gets the ambient world from `source` (its own id: it hosts its area; 0: nobody).
    AmbientSource {
        id: u8,
        source: u8,
    },
}

pub struct Server {
    cfg: Config,
    version: [u16; 3],
    players: BTreeMap<u8, Player>,
    by_addr: HashMap<SocketAddr, u8>,
    pending: Vec<(SocketAddr, [u8; 16])>,
    last_clock_us: u64,
    /// Things worth a log line, drained by the caller.
    pub log: Vec<LogLine>,
    /// Events the server doesn't relay (Enter/ExitVehicle, and anything only the server sends).
    pub dropped_events: u64,
    /// A113: the weather authority's last report (prev type, next type, blend), for relays and joiners.
    pub weather_now: Option<(u32, u32, f32)>,
    /// A123: world objects reported broken / looted: (model, the place's bits) -> (place, state bits, B124: the
    /// report's number, for dropping the oldest and sending joiners the newest).
    pub objects: std::collections::BTreeMap<(u32, [u32; 3]), ([f32; 3], u8, u64)>,
    objects_seq: u64,
    /// Shots and hits relayed or refused (B98).
    pub combat: combat::CombatStats,
    /// B99: ambient sync (host choice, the host's entities, relay).
    pub ambient: ambient::Ambient,
    /// B125: the database worker, when this server uses accounts.
    accounts: Option<Accounts>,
    /// B125: addresses that logged in, with their account, until they leave.
    authed: HashMap<SocketAddr, accounts::Login>,
    /// B125: addresses with a login being checked, so one Auth is not sent twice.
    auth_pending: std::collections::HashSet<SocketAddr>,
    /// B125: when positions were last saved (see [`POS_SAVE_EVERY_US`]).
    last_pos_save_us: u64,
}

fn random_u64() -> u64 {
    // RandomState is seeded from the OS RNG; good enough for salts and session ids.
    let mut h = RandomState::new().build_hasher();
    h.write_u64(0);
    h.finish()
}

impl Server {
    /// `version` is this server's ReVIved version; clients must match its first two numbers.
    pub fn new(cfg: Config, version: [u16; 3]) -> Self {
        Self {
            cfg,
            version,
            players: BTreeMap::new(),
            by_addr: HashMap::new(),
            pending: Vec::new(),
            last_clock_us: 0,
            log: Vec::new(),
            dropped_events: 0,
            weather_now: None,
            objects: std::collections::BTreeMap::new(),
            objects_seq: 0,
            combat: combat::CombatStats::default(),
            ambient: ambient::Ambient::default(),
            accounts: None,
            authed: HashMap::new(),
            auth_pending: std::collections::HashSet::new(),
            last_pos_save_us: 0,
        }
    }

    /// B125: turns accounts on (the login window before a join, and saved positions). The
    /// database worker is opened by the caller (see [`accounts::Accounts::connect`]).
    pub fn set_accounts(&mut self, accounts: Accounts) {
        self.accounts = Some(accounts);
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn player_count(&self) -> usize {
        self.players.len()
    }

    pub fn player_names(&self) -> Vec<(u8, String)> {
        self.players
            .values()
            .map(|p| (p.id, p.name.clone()))
            .collect()
    }

    /// B107: everyone with a state: (id, name, server time it arrived, newest state), for recording.
    pub fn states(&self) -> Vec<(u8, &str, u64, PlayerState)> {
        self.players
            .values()
            .filter_map(|p| p.state.map(|(t, s)| (p.id, p.name.as_str(), t, s)))
            .collect()
    }

    /// Game-clock minutes since midnight at server time `now_us`.
    pub fn clock_minutes(&self, now_us: u64) -> u16 {
        let mins = self.cfg.clock_start as f64
            + now_us as f64 / 1e6 / self.cfg.seconds_per_minute.max(0.001);
        (mins as u64 % 1440) as u16
    }

    /// B125: a login or registration request. The database worker checks it; its answer
    /// ([`Self::poll_accounts`]) is an AuthResult, and a Hello then joins under the account.
    fn auth(
        &mut self,
        from: SocketAddr,
        username: &str,
        password: &str,
        register: bool,
        out: &mut Vec<(Packet, SocketAddr)>,
    ) {
        if let Some(a) = self.authed.get(&from) {
            // Already logged in (a resent Auth): repeat the good answer.
            out.push((
                raw(Message::AuthResult {
                    ok: true,
                    text: format!("logged in as {}", a.name),
                }),
                from,
            ));
            return;
        }
        let Some(accounts) = &self.accounts else {
            out.push((
                raw(Message::AuthResult {
                    ok: false,
                    text: "this server has no accounts; just join".into(),
                }),
                from,
            ));
            return;
        };
        if self.auth_pending.contains(&from) {
            return; // one check at a time; the answer comes to the same address
        }
        let sent = accounts.send(accounts::Request::Login {
            addr: from,
            username: username.to_string(),
            password: password.to_string(),
            register,
        });
        if sent {
            self.auth_pending.insert(from);
        } else {
            out.push((
                raw(Message::AuthResult {
                    ok: false,
                    text: "accounts are unavailable right now".into(),
                }),
                from,
            ));
        }
    }

    /// B125: takes every finished login from the database worker: an AuthResult to its
    /// address, and the account remembered so the next Hello joins.
    fn poll_accounts(&mut self) -> Vec<(Packet, SocketAddr)> {
        let Some(accounts) = &self.accounts else {
            return Vec::new();
        };
        let (logins, failures) = accounts.poll();
        for text in failures {
            self.log.push(LogLine::Notice { text });
        }
        let mut out = Vec::with_capacity(logins.len());
        for (addr, result) in logins {
            self.auth_pending.remove(&addr);
            match result {
                Ok(login) => {
                    out.push((
                        raw(Message::AuthResult {
                            ok: true,
                            text: format!("logged in as {}", login.name),
                        }),
                        addr,
                    ));
                    self.authed.insert(addr, login);
                }
                Err(text) => out.push((raw(Message::AuthResult { ok: false, text }), addr)),
            }
        }
        out
    }

    fn refuse(
        &mut self,
        from: SocketAddr,
        reason: RefuseReason,
        text: String,
    ) -> (Packet, SocketAddr) {
        self.log.push(LogLine::Refused {
            addr: from,
            reason,
            text: text.clone(),
        });
        (raw(Message::Refuse { reason, text }), from)
    }

    /// Takes in one packet from `from` at server time `now_us`.
    pub fn handle(
        &mut self,
        p: Packet,
        from: SocketAddr,
        now_us: u64,
    ) -> Vec<(Packet, SocketAddr)> {
        // B125: answers from the database worker (logins checked off this loop) go out first.
        let mut out = self.poll_accounts();
        // B125: an Auth is answered by the worker; the join waits for its AuthResult.
        if let Message::Auth {
            username,
            password,
            register,
        } = &p.msg
        {
            self.auth(from, username, password, *register, &mut out);
            return out;
        }
        if let Message::Hello {
            name,
            password_hash: hash,
            version,
            exe_sha256,
        } = &p.msg
        {
            self.hello(from, name, hash, *version, exe_sha256, now_us, &mut out);
            return out;
        }
        let Some(&id) = self.by_addr.get(&from) else {
            return out; // not joined: only Hello is answered
        };
        let Some(pl) = self.players.get_mut(&id) else {
            return out;
        };
        if p.header.session != pl.conn.session {
            return out;
        }
        let Some(r) = pl.conn.receive(p) else {
            return out;
        };
        pl.last_heard_us = now_us;
        match r.msg {
            Message::State { state, .. } if r.newest => pl.state = Some((now_us, state)),
            Message::Ping { t0 } => {
                let pong = pl.conn.build(Message::Pong { t0, t1: now_us });
                out.push((pong, from));
            }
            Message::Bye { .. } => {
                self.remove(id, "bye");
                return out;
            }
            Message::Ambient { time_us, entities } => {
                if self.cfg.ambient {
                    self.ambient.report(id, &entities, time_us, now_us);
                } else {
                    self.ambient.stats.not_host += 1;
                }
            }
            _ => {}
        }
        for ev in r.events {
            match ev {
                Event::Chat { text, .. } => {
                    self.log.push(LogLine::Chat {
                        id,
                        text: text.clone(),
                    });
                    self.broadcast(Event::Chat { id, text }, Some(id));
                }
                // A77: relayed as is, with the sender's id.
                // B102: and kept for players who join later.
                Event::Outfit { items, .. } => {
                    if let Some(pl) = self.players.get_mut(&id) {
                        pl.outfit = Some(items.clone());
                    }
                    self.broadcast(Event::Outfit { id, items }, Some(id));
                }
                Event::Shot {
                    origin,
                    dir,
                    weapon,
                    ..
                } => self.shot(id, origin, dir, weapon, now_us),
                Event::Hit { target, damage, .. } => self.hit(id, target, damage, now_us),
                // B99: ignored (host stays 0) while ambient sync is off on this server.
                Event::AmbientOffer { on } if self.cfg.ambient => {
                    let changed = self.ambient.offer(id, on);
                    self.tell_sources(&changed);
                }
                // B111: the host's ped outfits, kept per key and relayed to everyone else.
                Event::AmbientOutfit { key, items } if self.cfg.ambient => {
                    if self.ambient.outfit(id, key, &items) {
                        for to in self.ambient.dependents(id) {
                            if let Some(p) = self.players.get_mut(&to) {
                                p.send_live(Event::AmbientOutfit {
                                    key,
                                    items: items.clone(),
                                });
                            }
                        }
                    }
                }
                // A114: a vehicle's parts. A player's own car (key 0) goes to everyone else under their id;
                // an ambient vehicle (key != 0) only from the ambient host, under id 0.
                Event::VehicleStatus {
                    key,
                    doors_open,
                    doors_broken,
                    tyres,
                    windows,
                    body,
                    engine,
                    ..
                } => {
                    if key == 0 {
                        self.broadcast(
                            Event::VehicleStatus {
                                id,
                                key,
                                doors_open,
                                doors_broken,
                                tyres,
                                windows,
                                body,
                                engine,
                            },
                            Some(id),
                        );
                    } else if self.cfg.ambient && self.ambient.is_host(id) {
                        // A118: an ambient vehicle's key means something only to the players following this host.
                        for to in self.ambient.dependents(id) {
                            if let Some(p) = self.players.get_mut(&to) {
                                p.conn.send_event(Event::VehicleStatus {
                                    id: 0,
                                    key,
                                    doors_open,
                                    doors_broken,
                                    tyres,
                                    windows,
                                    body,
                                    engine,
                                });
                            }
                        }
                    }
                }
                // A114: the parts fitted to a vehicle. A player's own car (key 0) goes to everyone else under
                // their id; a host's ambient vehicle goes to its followers under id 0 and is kept for later ones.
                Event::VehicleLook { key, items, .. } => {
                    if key == 0 {
                        self.broadcast(Event::VehicleLook { id, key, items }, Some(id));
                    } else if self.cfg.ambient && self.ambient.look(id, key, &items) {
                        for to in self.ambient.dependents(id) {
                            if let Some(p) = self.players.get_mut(&to) {
                                p.send_live(Event::VehicleLook {
                                    id: 0,
                                    key,
                                    items: items.clone(),
                                });
                            }
                        }
                    }
                }
                // A116: a host's armed ped, to the players following that host.
                Event::AmbientCombat {
                    key,
                    weapon,
                    target,
                    flags,
                    shots,
                } if self.cfg.ambient => {
                    use combat::{AMBIENT_COMBAT_BURST, AMBIENT_COMBAT_RATE};
                    // B121: per host, AMBIENT_COMBAT_RATE on average (see combat.rs).
                    let ok = self.ambient.is_host(id)
                        && self.players.get_mut(&id).is_some_and(|p| {
                            p.ambient_combat
                                .take(now_us, AMBIENT_COMBAT_RATE, AMBIENT_COMBAT_BURST)
                        });
                    if !ok {
                        self.combat.ambient_combat_dropped += 1;
                    } else {
                        for to in self.ambient.dependents(id) {
                            if let Some(p) = self.players.get_mut(&to) {
                                p.conn.send_event(Event::AmbientCombat {
                                    key,
                                    weapon,
                                    target,
                                    flags,
                                    shots,
                                });
                            }
                        }
                    }
                }
                // A116: a player's wanted level, to everyone else under their id.
                Event::Wanted { level, .. } => {
                    use combat::{WANTED_BURST, WANTED_RATE};
                    // B121: a player's wanted level changes a few times a minute; WANTED_RATE caps a looping client.
                    if self
                        .players
                        .get_mut(&id)
                        .is_some_and(|p| p.wanted.take(now_us, WANTED_RATE, WANTED_BURST))
                    {
                        self.broadcast(
                            Event::Wanted {
                                id,
                                level: level.min(6),
                            },
                            Some(id),
                        );
                        // A116: a wanted player hosts its area (see Ambient::set_wanted).
                        if self.cfg.ambient {
                            let changed = self.ambient.set_wanted(id, level.min(6));
                            self.tell_sources(&changed);
                        }
                    } else {
                        self.combat.wanted_dropped += 1;
                    }
                }
                // A123: a world object broke or was looted on a player's game: to everyone else, and kept.
                Event::WorldObject {
                    model, pos, state, ..
                } => {
                    if pos.iter().all(|c| c.is_finite())
                        && self.players.get_mut(&id).is_some_and(|p| {
                            p.objects
                                .take(now_us, combat::OBJECT_RATE, combat::OBJECT_BURST)
                        })
                    {
                        let key = (
                            model,
                            [pos[0].to_bits(), pos[1].to_bits(), pos[2].to_bits()],
                        );
                        self.objects_seq += 1;
                        let s = self.objects.entry(key).or_insert((pos, 0, 0));
                        s.1 |= state & 3;
                        s.2 = self.objects_seq;
                        // B124: drop the least recently reported (the map's own order is by model hash, so its
                        // first entry could be the one just added).
                        if self.objects.len() > MAX_OBJECTS {
                            if let Some(old) = self
                                .objects
                                .iter()
                                .min_by_key(|(_, v)| v.2)
                                .map(|(k, _)| *k)
                            {
                                self.objects.remove(&old);
                            }
                        }
                        self.broadcast(
                            Event::WorldObject {
                                id,
                                model,
                                pos,
                                state: state & 3,
                            },
                            Some(id),
                        );
                    } else {
                        self.dropped_events += 1;
                    }
                }
                // A113: the weather. Every client reports its own; only the authority's counts (the ambient
                // host, else the lowest player id) and goes to everyone else.
                Event::WorldWeather { prev, next, blend } => {
                    let host = self.ambient.host();
                    let authority = if host != 0 {
                        host
                    } else {
                        self.players.keys().copied().min().unwrap_or(0)
                    };
                    if id == authority && blend.is_finite() {
                        let blend = blend.clamp(0.0, 1.0);
                        self.weather_now = Some((prev, next, blend));
                        self.broadcast(Event::WorldWeather { prev, next, blend }, Some(id));
                    }
                }
                // A110: a player's copy of the host's ped died there: tell the host (only), who kills the ped.
                Event::AmbientKill { key, how } if self.cfg.ambient => {
                    // B119/B120: only for a ped the sender's host holds, rate-limited per player.
                    if let Some(host) = self.ambient.kill(id, key, how, now_us) {
                        if let Some(h) = self.players.get_mut(&host) {
                            h.conn.send_event(Event::AmbientKill { key, how });
                        }
                    }
                }
                _ => self.dropped_events += 1,
            }
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn hello(
        &mut self,
        from: SocketAddr,
        name: &str,
        hash: &[u8; 32],
        version: [u16; 3],
        exe: &[u8; 32],
        now_us: u64,
        out: &mut Vec<(Packet, SocketAddr)>,
    ) {
        // Checks that need no password first, so a wrong build hears why straight away.
        // 0.0.33 added the Outfit event: older clients can't read it, so they're told to update.
        if version[0] == 0
            && version[1] == 0
            && version[2] < MIN_PATCH_0_0
            && self.version == [0, 0, self.version[2]]
            && self.version[2] >= MIN_PATCH_0_0
        {
            let text = format!(
                "this server needs ReVIved 0.0.{MIN_PATCH_0_0} or newer, you have {}.{}.{}: please update",
                version[0], version[1], version[2]
            );
            out.push(self.refuse(from, RefuseReason::WrongVersion, text));
            return;
        }
        if version[0] != self.version[0] || version[1] != self.version[1] {
            let text = format!(
                "server runs ReVIved {}.{}.x, you have {}.{}.{}",
                self.version[0], self.version[1], version[0], version[1], version[2]
            );
            out.push(self.refuse(from, RefuseReason::WrongVersion, text));
            return;
        }
        if let Some(want) = self.cfg.exe_sha256 {
            if *exe != want {
                let text = "your larp.exe differs from the server's (SHA-256)".to_string();
                out.push(self.refuse(from, RefuseReason::WrongBuild, text));
                return;
            }
        }
        let mut joined_salt = [0u8; 16];
        if !self.cfg.password.is_empty() {
            let pending = self
                .pending
                .iter()
                .find(|(a, _)| *a == from)
                .map(|(_, s)| *s);
            let salt = pending.or_else(|| self.by_addr.get(&from).map(|id| self.players[id].salt));
            let no_hash = *hash == [0; 32];
            match salt {
                Some(salt) if password_hash(&self.cfg.password, &salt) == *hash => {
                    self.pending.retain(|(a, _)| *a != from);
                    joined_salt = salt;
                }
                // No hash yet and a Challenge is out (it was lost): send the same one again.
                Some(salt) if no_hash && pending.is_some() => {
                    out.push((raw(Message::Challenge { salt }), from));
                    return;
                }
                Some(_) if !no_hash => {
                    self.pending.retain(|(a, _)| *a != from);
                    out.push(self.refuse(from, RefuseReason::Password, "wrong password".into()));
                    return;
                }
                // A new address, or a restarted client at a joined one: new Challenge.
                _ => {
                    let mut salt = [0u8; 16];
                    salt[..8].copy_from_slice(&random_u64().to_le_bytes());
                    salt[8..].copy_from_slice(&random_u64().to_le_bytes());
                    if self.pending.len() >= MAX_PENDING {
                        self.pending.remove(0);
                    }
                    self.pending.push((from, salt));
                    out.push((raw(Message::Challenge { salt }), from));
                    return;
                }
            }
        }

        // B125: with accounts on, a Hello joins only after its address logged in. The client
        // shows the login window on AuthNeeded and answers with an Auth. A joined address keeps
        // its entry until it leaves (remove drops it), so a resent Hello joins the same identity.
        let login = self.authed.get(&from).cloned();
        if self.accounts.is_some() && login.is_none() {
            out.push((
                raw(Message::AuthNeeded {
                    text: "log in or register".into(),
                }),
                from,
            ));
            return;
        }
        // The account's display name is the in-game name; the Hello name only matters without one.
        let name = match &login {
            Some(login) => login.name.clone(),
            None => clean_name(name),
        };
        // Hello from an address already in. If we've heard nothing from it since Welcome, the
        // Welcome was lost: send it again on the same connection. Otherwise the client restarted
        // (or a late copy of its Hello arrived): start a new session, so both ends begin fresh.
        if let Some(&id) = self.by_addr.get(&from) {
            if self.players[&id].name == name || name.is_empty() {
                if self.players[&id].conn.heard_from_peer() {
                    let session = self.new_session();
                    let mut conn = Connection::new(session);
                    let mut backlog = self.queue_outfits(&mut conn, id);
                    // B124: a restarted game is a fresh world: its broken and looted objects again.
                    self.prepend_objects(&mut backlog);
                    let roster = self.roster_for(id);
                    let pl = self.players.get_mut(&id).unwrap();
                    pl.conn = conn;
                    pl.roster = roster;
                    pl.backlog = backlog;
                }
                let pl = self.players.get_mut(&id).unwrap();
                pl.salt = joined_salt;
                pl.last_heard_us = now_us;
                out.push(self.welcome(id, now_us));
                return;
            }
            self.remove(id, "rejoined under a new name");
        }
        // B125: one session per account: a second login (another PC, or a restart from a new
        // port) replaces the old one instead of joining twice under the same account.
        if let Some(login) = &login {
            if let Some(id) = self
                .players
                .values()
                .find(|p| p.account == Some(login.player_id) && p.addr != from)
                .map(|p| p.id)
            {
                self.remove(id, "logged in again");
            }
        }
        // B106: a client that crashed (larp killed, no Bye) and restarted comes back from a new port under
        // the same name while its old self is still waiting out PLAYER_TIMEOUT_US. Same IP and the old one
        // silent for TAKEOVER_SILENT_US: that's the same player, so the new Hello replaces the old one
        // instead of hearing NameTaken (or Full) for up to 10 s.
        if !name.is_empty() {
            let stale = self.players.values().find(|p| {
                p.name.eq_ignore_ascii_case(&name)
                    && p.addr.ip() == from.ip()
                    && now_us.saturating_sub(p.last_heard_us) >= TAKEOVER_SILENT_US
            });
            if let Some(id) = stale.map(|p| p.id) {
                self.remove(id, "restarted (same name, same IP)");
            }
        }
        if self.players.len() >= self.cfg.max_players as usize {
            let text = format!("server is full ({} players)", self.cfg.max_players);
            out.push(self.refuse(from, RefuseReason::Full, text));
            return;
        }
        let Some(id) = (1..=u8::MAX).find(|i| !self.players.contains_key(i)) else {
            return;
        };
        let name = if name.is_empty() {
            format!("player{id}")
        } else {
            name
        };
        // Names are unique without accounts. An account's display name is only a label (two
        // accounts may pick the same one), so accounts skip this.
        if login.is_none()
            && self
                .players
                .values()
                .any(|p| p.name.eq_ignore_ascii_case(&name))
        {
            out.push(self.refuse(
                from,
                RefuseReason::NameTaken,
                format!("the name {name:?} is taken"),
            ));
            return;
        }
        let session = self.new_session();
        let mut conn = Connection::new(session);
        // What a new player should know, reliably: motd, clock, weather.
        if !self.cfg.motd.is_empty() {
            conn.send_event(Event::Chat {
                id: 0,
                text: self.cfg.motd.clone(),
            });
        }
        conn.send_event(Event::Clock {
            minutes: self.clock_minutes(now_us),
        });
        if self.cfg.weather != 0 {
            conn.send_event(Event::Weather {
                hash: self.cfg.weather,
                blend: 1.0,
            });
        }
        if let Some((prev, next, blend)) = self.weather_now {
            conn.send_event(Event::WorldWeather { prev, next, blend });
        }
        // A118: known to ambient sync from now on (it follows the first host until its first State says where
        // it is); queue_outfits tells it.
        if self.cfg.ambient {
            for (p, source) in self.ambient.join(id) {
                self.log.push(LogLine::AmbientSource { id: p, source });
            }
        }
        let mut backlog = self.queue_outfits(&mut conn, id);
        self.prepend_objects(&mut backlog);
        self.broadcast(
            Event::Join {
                id,
                name: name.clone(),
            },
            None,
        );
        let roster = self.roster_for(id);
        self.players.insert(
            id,
            Player {
                id,
                name: name.clone(),
                addr: from,
                conn,
                salt: joined_salt,
                last_heard_us: now_us,
                state: None,
                shots: combat::Bucket::new(combat::SHOT_BURST),
                hits: combat::Bucket::new(combat::HIT_BURST),
                outfit: None,
                roster,
                backlog,
                ambient_combat: combat::Bucket::new(combat::AMBIENT_COMBAT_BURST),
                wanted: combat::Bucket::new(combat::WANTED_BURST),
                objects: combat::Bucket::new(combat::OBJECT_BURST),
                account: login.as_ref().map(|a| a.player_id),
                spawn: login.as_ref().and_then(|a| a.spawn),
            },
        );
        self.by_addr.insert(from, id);
        self.log.push(LogLine::Joined {
            id,
            name,
            addr: from,
        });
        out.push(self.welcome(id, now_us));
    }

    /// B102: the outfits everyone else has sent so far, queued (reliable) on a new or restarted
    /// session of player `id`, so they don't wait for the next 10 s resend. B111: then the ambient host
    /// (restarted sessions too) and, if `id` isn't it, the host's ped outfits for peds still held.
    /// B121: returns the host's outfits and looks as the player's backlog instead of queuing them.
    fn queue_outfits(&self, conn: &mut Connection, id: u8) -> VecDeque<Event> {
        let mut backlog = VecDeque::new();
        for p in self.players.values().filter(|p| p.id != id) {
            if let Some(items) = &p.outfit {
                conn.send_event(Event::Outfit {
                    id: p.id,
                    items: items.clone(),
                });
            }
        }
        let host = self.ambient.source_of(id);
        if host != 0 {
            conn.send_event(Event::AmbientHost { id: host });
            if host != id {
                for (key, items) in self.ambient.outfits_for_joiner(host) {
                    backlog.push_back(Event::AmbientOutfit { key, items });
                }
                for (key, items) in self.ambient.looks_for_joiner(host) {
                    backlog.push_back(Event::VehicleLook { id: 0, key, items });
                }
            }
        }
        backlog
    }

    /// A123/B124: what was broken or looted before a player came (the newest [`JOIN_OBJECTS`], oldest first),
    /// ahead of its backlog. Sent through the paced backlog, not straight into the connection: WorldObject is
    /// an urgent event (it jumps queued bulk), so 300 of them queued at once would hold up every other player's
    /// outfit, chat, shot and hit to this player until they drained.
    fn prepend_objects(&self, backlog: &mut VecDeque<Event>) {
        let mut newest: Vec<_> = self.objects.iter().collect();
        newest.sort_by_key(|(_, v)| std::cmp::Reverse(v.2));
        for ((model, _), (pos, state, _)) in newest.into_iter().take(JOIN_OBJECTS) {
            backlog.push_front(Event::WorldObject {
                id: 0,
                model: *model,
                pos: *pos,
                state: *state,
            });
        }
    }

    /// A118: tell each player in `changed` (player, its new ambient source) who it gets the world from now
    /// (its own id: it hosts its area), with that host's ped outfits when it starts following one.
    fn tell_sources(&mut self, changed: &[(u8, u8)]) {
        for (id, source) in changed {
            let following = *source != 0 && source != id;
            let outfits = if following {
                self.ambient.outfits_for_joiner(*source)
            } else {
                Vec::new()
            };
            let looks = if following {
                self.ambient.looks_for_joiner(*source)
            } else {
                Vec::new()
            };
            if let Some(p) = self.players.get_mut(id) {
                p.conn.send_event(Event::AmbientHost { id: *source });
                // B121: a new source makes the old one's keys meaningless, pending ones too. B124: object
                // states name their object by model and place, so they stay.
                p.backlog.retain(|e| matches!(e, Event::WorldObject { .. }));
                p.backlog.extend(
                    outfits
                        .into_iter()
                        .map(|(key, items)| Event::AmbientOutfit { key, items }),
                );
                p.backlog
                    .extend(looks.into_iter().map(|(key, items)| Event::VehicleLook {
                        id: 0,
                        key,
                        items,
                    }));
            }
            self.log.push(LogLine::AmbientSource {
                id: *id,
                source: *source,
            });
        }
    }

    fn new_session(&self) -> u32 {
        loop {
            let s = random_u64() as u32;
            if s != 0 && self.players.values().all(|p| p.conn.session != s) {
                return s;
            }
        }
    }

    fn roster_for(&self, id: u8) -> Vec<(u8, String)> {
        self.players
            .values()
            .filter(|p| p.id != id)
            .map(|p| (p.id, p.name.clone()))
            .collect()
    }

    fn welcome(&mut self, id: u8, now_us: u64) -> (Packet, SocketAddr) {
        let pl = self.players.get_mut(&id).unwrap();
        let players = pl.roster.clone();
        let p = pl.conn.build(Message::Welcome {
            player_id: id,
            tick_rate: TICK_RATE,
            server_time_us: now_us,
            players,
            // B125: the saved place (accounts only), applied once by the client.
            spawn: pl.spawn,
        });
        (p, pl.addr)
    }

    /// Queues a reliable event for every player but `except`.
    fn pos(&self, id: u8) -> Option<[f64; 3]> {
        self.players.get(&id)?.state.map(|(_, s)| s.pos)
    }

    /// B98: relay a shot to the players in range (see `combat`).
    fn shot(&mut self, id: u8, origin: [f64; 3], dir: [f32; 3], weapon: u32, now_us: u64) {
        use combat::*;
        let near_shooter = self
            .pos(id)
            .is_none_or(|p| dist(p, origin) <= SHOT_ORIGIN_SLACK_M);
        let ok = shot_ok(origin, dir)
            && near_shooter
            && self
                .players
                .get_mut(&id)
                .is_some_and(|p| p.shots.take(now_us, SHOT_RATE, SHOT_BURST));
        if !ok {
            self.combat.shots_dropped += 1;
            return;
        }
        self.combat.shots_relayed += 1;
        let ev = Event::Shot {
            id,
            origin,
            dir,
            weapon,
        };
        for p in self.players.values_mut().filter(|p| p.id != id) {
            if p.state
                .is_none_or(|(_, s)| dist(s.pos, origin) <= SHOT_RANGE_M)
            {
                p.conn.send_event(ev.clone());
            }
        }
    }

    /// B98: deliver a shooter-reported hit to its target only (see `combat`).
    fn hit(&mut self, id: u8, target: u8, damage: u16, now_us: u64) {
        use combat::*;
        let in_range = match (self.pos(id), self.pos(target)) {
            (Some(a), Some(b)) => dist(a, b) <= HIT_RANGE_M,
            _ => true,
        };
        let ok = target != id
            && self.players.contains_key(&target)
            && in_range
            && self
                .players
                .get_mut(&id)
                .is_some_and(|p| p.hits.take(now_us, HIT_RATE, HIT_BURST));
        if !ok {
            self.combat.hits_dropped += 1;
            return;
        }
        if damage > DAMAGE_CAP {
            self.combat.damage_capped += 1;
        }
        self.combat.hits_delivered += 1;
        if let Some(t) = self.players.get_mut(&target) {
            t.conn.send_event(Event::Hit {
                id,
                target,
                damage: damage.min(DAMAGE_CAP),
            });
        }
    }

    fn broadcast(&mut self, ev: Event, except: Option<u8>) {
        for p in self.players.values_mut().filter(|p| Some(p.id) != except) {
            p.conn.send_event(ev.clone());
        }
    }

    fn remove(&mut self, id: u8, why: &'static str) {
        if let Some(p) = self.players.remove(&id) {
            self.by_addr.remove(&p.addr);
            self.authed.remove(&p.addr);
            // B125: remember where the player left from, so the next join starts there.
            if let (Some(account), Some(accounts), Some((_, s))) =
                (p.account, &self.accounts, p.state)
            {
                accounts.save_position(account, s.pos);
            }
            self.log.push(LogLine::Left {
                id,
                name: p.name,
                why,
            });
            self.broadcast(Event::Leave { id }, None);
            let changed = self.ambient.remove(id);
            self.tell_sources(&changed);
        }
    }

    /// B125: hands every joined account's newest place to the database worker (no waiting).
    fn save_positions(&self) {
        let Some(accounts) = &self.accounts else {
            return;
        };
        for p in self.players.values() {
            if let (Some(account), Some((_, s))) = (p.account, p.state) {
                accounts.save_position(account, s.pos);
            }
        }
    }

    /// The 20 Hz relay: drops silent players, sends Clock every 30 s, and one or more Snapshots to every
    /// player with the newest state of everyone else.
    pub fn tick(&mut self, now_us: u64) -> Vec<(Packet, SocketAddr)> {
        // B125: finished logins go out, and everyone's place is saved now and then (a crash then
        // costs at most a few seconds of walking).
        let mut out = self.poll_accounts();
        if now_us.saturating_sub(self.last_pos_save_us) >= POS_SAVE_EVERY_US {
            self.last_pos_save_us = now_us;
            self.save_positions();
        }
        let silent: Vec<u8> = self
            .players
            .values()
            .filter(|p| now_us.saturating_sub(p.last_heard_us) > PLAYER_TIMEOUT_US)
            .map(|p| p.id)
            .collect();
        for id in silent {
            self.remove(id, "timed out");
        }
        if now_us.saturating_sub(self.last_clock_us) >= CLOCK_EVERY_US {
            self.last_clock_us = now_us;
            let minutes = self.clock_minutes(now_us);
            self.broadcast(Event::Clock { minutes }, None);
        }
        let states: Vec<(u8, u64, PlayerState)> = self
            .players
            .values()
            .filter_map(|p| p.state.map(|(t, s)| (p.id, t, s)))
            .collect();
        out.reserve(self.players.len());
        // B99: the host's ambient entities near each other player, at 5 Hz.
        // A118: who hosts where follows the players' places.
        if self.cfg.ambient {
            let places: Vec<(u8, [f64; 3])> =
                states.iter().map(|(id, _, s)| (*id, s.pos)).collect();
            let changed = self.ambient.place(&places, now_us);
            self.tell_sources(&changed);
        }
        if self.cfg.ambient && self.ambient.relay_due(now_us) {
            for p in self.players.values_mut() {
                let Some((_, s)) = p.state else { continue };
                let near = self.ambient.near(p.id, s.pos);
                for chunk in near.chunks(MAX_AMBIENT_PER_MSG) {
                    out.push((
                        p.conn.build(Message::Ambient {
                            time_us: now_us,
                            entities: chunk.to_vec(),
                        }),
                        p.addr,
                    ));
                }
            }
        }
        for p in self.players.values_mut() {
            // B121: the join backlog, a few events at a time.
            while p.conn.unacked_events() < BACKLOG_IN_FLIGHT {
                let Some(ev) = p.backlog.pop_front() else {
                    break;
                };
                p.conn.send_event(ev);
            }
            let players: Vec<_> = states
                .iter()
                .filter(|(id, _, _)| *id != p.id)
                .map(|(id, t, s)| SnapshotEntry {
                    id: *id,
                    age_ms: (now_us.saturating_sub(*t) / 1000).min(u16::MAX as u64) as u16,
                    state: *s,
                })
                .collect();
            // Seven entries always fit, even with vehicle state. Preserve a heartbeat
            // when no peer has published state yet.
            if players.is_empty() {
                out.push((
                    p.conn.build(Message::Snapshot {
                        server_time_us: now_us,
                        players,
                    }),
                    p.addr,
                ));
            } else {
                for batch in players.chunks(7) {
                    let msg = Message::Snapshot {
                        server_time_us: now_us,
                        players: batch.to_vec(),
                    };
                    out.push((p.conn.build(msg), p.addr));
                }
            }
            // Reliable events still waiting (e.g. a 515-byte Outfit that doesn't fit beside a full
            // in-vehicle batch): give them a packet of their own each tick until acked (B100).
            if p.conn.unacked_events() > 0 {
                out.push((p.conn.build(Message::Events), p.addr));
            }
        }
        out
    }

    /// Bye to everyone, for a clean shutdown.
    pub fn shutdown(&mut self) -> Vec<(Packet, SocketAddr)> {
        // B125: the last places before the session ends.
        self.save_positions();
        let out = self
            .players
            .values_mut()
            .map(|p| {
                (
                    p.conn.build(Message::Bye {
                        reason: bye::SHUTDOWN,
                    }),
                    p.addr,
                )
            })
            .collect();
        self.players.clear();
        self.by_addr.clear();
        out
    }
}

/// Trims, drops control characters and cuts to `MAX_NAME` bytes on a char boundary.
fn clean_name(name: &str) -> String {
    let mut s: String = name.trim().chars().filter(|c| !c.is_control()).collect();
    while s.len() > MAX_NAME {
        s.pop();
    }
    s
}
