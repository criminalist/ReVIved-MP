//! Server + ClientLinks with no sockets: handshake, password, build and version checks, relay,
//! chat, leave and timeout, over a link that can drop packets.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use revived_net::proto::{Event, Packet, PlayerState, RefuseReason};
use revived_net::{ClientConfig, ClientLink, LinkEvent, LinkState};
use revived_server::accounts::{Accounts, Login, Reply, Request};
use revived_server::{Config, Server, TICK_US};

const V: [u16; 3] = [0, 0, 1];

fn addr(n: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 40000 + n))
}

fn cfg(name: &str, password: &str) -> ClientConfig {
    ClientConfig {
        name: name.into(),
        password: password.into(),
        version: V,
        exe_sha256: [7; 32],
    }
}

struct Client {
    link: ClientLink,
    addr: SocketAddr,
    events: Vec<LinkEvent>,
    /// Drop every packet to or from this client while set.
    cut: bool,
}

struct World {
    server: Server,
    clients: Vec<Client>,
    now: u64,
    /// Packets in flight: (to client index or None = server, from, packet).
    wire: Vec<(Option<usize>, SocketAddr, Packet)>,
    /// Chance of dropping each packet, both ways.
    loss: f64,
    rng: u64,
}

impl World {
    fn new(c: Config) -> Self {
        Self {
            server: Server::new(c, V),
            clients: Vec::new(),
            now: 1_000_000,
            wire: Vec::new(),
            loss: 0.0,
            rng: 0x9E37_79B9_7F4A_7C15,
        }
    }

    fn add(&mut self, c: ClientConfig) -> usize {
        let n = self.clients.len();
        self.clients.push(Client {
            link: ClientLink::new(c),
            addr: addr(n as u16),
            events: Vec::new(),
            cut: false,
        });
        n
    }

    fn put(&mut self, to: Option<usize>, from: SocketAddr, p: Packet) {
        // xorshift, deterministic so a failure reproduces.
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        if ((self.rng % 1_000_000) as f64) < self.loss * 1e6 {
            return;
        }
        // Every packet goes through a real encode/decode.
        let p = Packet::decode(&p.encode().unwrap()).unwrap();
        self.wire.push((to, from, p));
    }

    fn deliver(&mut self) {
        while !self.wire.is_empty() {
            let batch = std::mem::take(&mut self.wire);
            for (to, from, p) in batch {
                match to {
                    None => {
                        let ci = self.clients.iter().position(|c| c.addr == from).unwrap();
                        if self.clients[ci].cut {
                            continue;
                        }
                        for (q, a) in self.server.handle(p, from, self.now) {
                            let ci = self.clients.iter().position(|c| c.addr == a).unwrap();
                            let sa = addr(999);
                            self.put(Some(ci), sa, q);
                        }
                    }
                    Some(ci) => {
                        if self.clients[ci].cut {
                            continue;
                        }
                        let (out, evs) = self.clients[ci].link.receive(p, self.now);
                        self.clients[ci].events.extend(evs);
                        let a = self.clients[ci].addr;
                        for q in out {
                            self.put(None, a, q);
                        }
                    }
                }
            }
        }
    }

    /// One 50 ms step: clients poll and send state, server ticks.
    fn step(&mut self, state_of: impl Fn(usize, u64) -> Option<PlayerState>) {
        self.now += TICK_US;
        for ci in 0..self.clients.len() {
            let (out, ev) = self.clients[ci].link.poll(self.now);
            self.clients[ci].events.extend(ev);
            let a = self.clients[ci].addr;
            for q in out {
                self.put(None, a, q);
            }
            if let Some(s) = state_of(ci, self.now) {
                if let Some(q) = self.clients[ci].link.send_state(s, self.now) {
                    self.put(None, a, q);
                }
            }
        }
        self.deliver();
        let out = self.server.tick(self.now);
        for (q, a) in out {
            let ci = self.clients.iter().position(|c| c.addr == a).unwrap();
            self.put(Some(ci), addr(999), q);
        }
        self.deliver();
    }

    fn run(&mut self, steps: usize) {
        for _ in 0..steps {
            self.step(|ci, t| Some(walker(ci, t)));
        }
    }
}

fn walker(ci: usize, t: u64) -> PlayerState {
    PlayerState {
        pos: [ci as f64 * 100.0 + t as f64 / 1e6, 0.0, 10.0],
        ..Default::default()
    }
}

fn snapshots(c: &Client) -> Vec<&LinkEvent> {
    c.events
        .iter()
        .filter(|e| matches!(e, LinkEvent::Snapshot { .. }))
        .collect()
}

fn chat(c: &Client) -> Vec<(u8, String)> {
    c.events
        .iter()
        .filter_map(|e| match e {
            LinkEvent::Event(Event::Chat { id, text }) => Some((*id, text.clone())),
            _ => None,
        })
        .collect()
}

#[test]
fn two_players_join_and_see_each_other() {
    let mut w = World::new(Config {
        motd: "hello".into(),
        ..Config::default()
    });
    let a = w.add(cfg("alice", ""));
    let b = w.add(cfg("bob", ""));
    w.run(20);
    assert_eq!(w.clients[a].link.player_id(), Some(1));
    assert_eq!(w.clients[b].link.player_id(), Some(2));
    assert_eq!(w.server.player_count(), 2);
    assert!(w.clients[a].link.clock().best().is_some(), "Ping/Pong ran");
    // Each sees only the other, at its newest position, with a small age.
    let LinkEvent::Snapshot { players, .. } = snapshots(&w.clients[a]).last().unwrap() else {
        unreachable!()
    };
    assert_eq!(players.len(), 1);
    assert_eq!(players[0].id, 2);
    assert!(players[0].state.pos[0] > 100.0);
    assert!(players[0].age_ms <= 50);
    // alice heard bob join; motd arrived as chat from id 0.
    assert!(w.clients[a].events.contains(&LinkEvent::Event(Event::Join {
        id: 2,
        name: "bob".into()
    })));
    assert_eq!(chat(&w.clients[b])[0], (0, "hello".into()));
    assert!(w.clients[b]
        .events
        .iter()
        .any(|e| matches!(e, LinkEvent::Event(Event::Clock { .. }))));
    // bob already knew alice from his Welcome.
    assert!(
        matches!(&w.clients[b].events[0], LinkEvent::Joined { player_id: 2, players, .. } if players == &vec![(1, "alice".to_string())])
    );
}

#[test]
fn password_challenge_and_refusal() {
    let mut w = World::new(Config {
        password: "s3cret".into(),
        ..Config::default()
    });
    let good = w.add(cfg("good", "s3cret"));
    let bad = w.add(cfg("bad", "guess"));
    w.run(10);
    assert!(w.clients[good].link.player_id().is_some());
    assert_eq!(
        w.clients[bad].link.state(),
        &LinkState::Refused {
            reason: RefuseReason::Password,
            text: "wrong password".into()
        }
    );
    assert_eq!(w.server.player_count(), 1);
}

#[test]
fn version_build_full_and_name_checks() {
    let mut want = [0u8; 32];
    want[0] = 1;
    let mut w = World::new(Config {
        exe_sha256: Some(want),
        max_players: 2,
        ..Config::default()
    });
    let wrong_build = w.add(cfg("a", ""));
    let wrong_ver = w.add(ClientConfig {
        version: [0, 1, 0],
        exe_sha256: want,
        ..cfg("b", "")
    });
    let ok1 = w.add(ClientConfig {
        exe_sha256: want,
        ..cfg("c", "")
    });
    let same_name = w.add(ClientConfig {
        exe_sha256: want,
        ..cfg("C", "")
    });
    w.run(5);
    let ok2 = w.add(ClientConfig {
        exe_sha256: want,
        version: [0, 0, 9],
        ..cfg("d", "")
    });
    w.run(5);
    let full = w.add(ClientConfig {
        exe_sha256: want,
        ..cfg("e", "")
    });
    w.run(5);
    let reason = |i: usize| match w.clients[i].link.state() {
        LinkState::Refused { reason, .. } => Some(*reason),
        _ => None,
    };
    assert_eq!(reason(wrong_build), Some(RefuseReason::WrongBuild));
    assert_eq!(reason(wrong_ver), Some(RefuseReason::WrongVersion));
    assert_eq!(reason(same_name), Some(RefuseReason::NameTaken));
    assert!(w.clients[ok1].link.player_id().is_some());
    assert!(
        w.clients[ok2].link.player_id().is_some(),
        "patch version may differ"
    );
    assert_eq!(reason(full), Some(RefuseReason::Full));
}

#[test]
fn chat_relays_with_the_sender_id() {
    let mut w = World::new(Config::default());
    let a = w.add(cfg("alice", ""));
    let b = w.add(cfg("bob", ""));
    w.run(5);
    w.clients[a].link.send_event(Event::Chat {
        id: 99,
        text: "hi bob".into(),
    });
    w.run(5);
    assert_eq!(
        chat(&w.clients[b]),
        vec![(1, "hi bob".to_string())],
        "id is the server's, not the sender's claim"
    );
    assert!(chat(&w.clients[a]).is_empty(), "not echoed back");
}

/// B92 clean leave: a Bye built ahead of time (what the DLL sends from DLL_PROCESS_DETACH once its
/// net thread is gone) is still taken after the link sent more packets, and others get Leave at once.
#[test]
fn a_parting_bye_built_earlier_still_leaves() {
    let mut w = World::new(Config::default());
    let a = w.add(cfg("alice", ""));
    let b = w.add(cfg("bob", ""));
    assert!(
        w.clients[b].link.parting_bye().is_none(),
        "nothing to leave before joining"
    );
    w.run(5);
    let parting = w.clients[b].link.parting_bye().expect("joined");
    // A second of states (and pings) after it was built, then the process dies without a word.
    w.run(20);
    let from = w.clients[b].addr;
    w.put(None, from, parting);
    w.deliver();
    w.clients[b].cut = true;
    w.run(2);
    assert!(w.clients[a]
        .events
        .contains(&LinkEvent::Event(Event::Leave { id: 2 })));
    assert_eq!(w.server.player_names(), vec![(1, "alice".to_string())]);
}

#[test]
fn bye_and_timeout_send_leave() {
    let mut w = World::new(Config::default());
    let a = w.add(cfg("alice", ""));
    let b = w.add(cfg("bob", ""));
    let c = w.add(cfg("carol", ""));
    w.run(5);
    let bye = w.clients[b].link.bye();
    let from = w.clients[b].addr;
    w.put(None, from, bye);
    w.deliver();
    w.run(2);
    assert!(w.clients[a]
        .events
        .contains(&LinkEvent::Event(Event::Leave { id: 2 })));
    w.clients[c].cut = true;
    w.run(10_000_000 / TICK_US as usize + 2);
    assert!(w.clients[a]
        .events
        .contains(&LinkEvent::Event(Event::Leave { id: 3 })));
    assert_eq!(w.server.player_names(), vec![(1, "alice".to_string())]);
    // carol's side gives up on the silent server too.
    assert_eq!(w.clients[c].link.state(), &LinkState::Closed);
}

#[test]
fn joins_and_chat_survive_packet_loss() {
    for seed in 1..=20u64 {
        let mut w = World::new(Config {
            password: "pw".into(),
            ..Config::default()
        });
        w.loss = 0.3; // both ways, Challenge and Welcome included
        w.rng ^= seed.wrapping_mul(0x2545_F491_4F6C_DD1D);
        let a = w.add(cfg("alice", "pw"));
        let b = w.add(cfg("bob", "pw"));
        // Hello is resent every 500 ms and a join takes two round trips: 8 s is plenty at 30 %.
        w.run(160);
        assert!(w.clients[a].link.player_id().is_some(), "seed {seed}");
        assert!(w.clients[b].link.player_id().is_some(), "seed {seed}");
        for i in 0..10 {
            w.clients[a].link.send_event(Event::Chat {
                id: 0,
                text: format!("m{i}"),
            });
        }
        w.run(60);
        let alice = w.clients[a].link.player_id().unwrap();
        let got: Vec<String> = chat(&w.clients[b])
            .into_iter()
            .filter(|(id, _)| *id == alice)
            .map(|(_, t)| t)
            .collect();
        assert_eq!(
            got,
            (0..10).map(|i| format!("m{i}")).collect::<Vec<_>>(),
            "seed {seed}: exactly once, in order"
        );
        assert!(snapshots(&w.clients[b]).len() > 20, "seed {seed}");
    }
}

#[test]
fn restarted_client_rejoins_a_password_server() {
    let mut w = World::new(Config {
        password: "pw".into(),
        ..Config::default()
    });
    let a = w.add(cfg("alice", "pw"));
    w.run(5);
    w.clients[a].link = ClientLink::new(cfg("alice", "pw"));
    w.run(5);
    assert_eq!(w.clients[a].link.player_id(), Some(1));
    w.clients[a].link = ClientLink::new(cfg("alice", "nope"));
    w.run(5);
    assert!(matches!(
        w.clients[a].link.state(),
        LinkState::Refused {
            reason: RefuseReason::Password,
            ..
        }
    ));
}

#[test]
fn rejoin_from_the_same_address_keeps_the_id() {
    let mut w = World::new(Config::default());
    let a = w.add(cfg("alice", ""));
    w.run(5);
    // The client restarts on the same port: new link, seq from 0 again.
    w.clients[a].link = ClientLink::new(cfg("alice", ""));
    w.clients[a].events.clear();
    w.run(5);
    assert_eq!(w.clients[a].link.player_id(), Some(1));
    assert_eq!(w.server.player_count(), 1);
    assert!(
        snapshots(&w.clients[a]).len() >= 4,
        "new link's packets are not taken for stale ones"
    );
}

#[test]
fn a_late_hello_starts_a_new_session_and_the_client_follows() {
    let mut w = World::new(Config::default());
    let a = w.add(cfg("alice", ""));
    let b = w.add(cfg("bob", ""));
    w.run(5);
    let session = w.clients[a].link.conn().session;
    // A copy of alice's first Hello, delayed in the network, turns up now.
    let late = revived_net::raw(revived_net::proto::Message::Hello {
        name: "alice".into(),
        password_hash: [0; 32],
        version: V,
        exe_sha256: [7; 32],
    });
    let from = w.clients[a].addr;
    w.put(None, from, late);
    w.deliver();
    w.run(5);
    assert_ne!(
        w.clients[a].link.conn().session,
        session,
        "client moved to the new session"
    );
    assert_eq!(w.clients[a].link.player_id(), Some(1));
    w.clients[a].events.clear();
    w.clients[b].events.clear();
    w.clients[b].link.send_event(Event::Chat {
        id: 0,
        text: "still there?".into(),
    });
    w.run(5);
    assert_eq!(chat(&w.clients[a]), vec![(2, "still there?".to_string())]);
    assert!(snapshots(&w.clients[a]).len() >= 4);
    assert_eq!(w.server.player_count(), 2);
}

#[test]
fn sixteen_clients_receive_every_other_players_vehicle_state() {
    let mut world = World::new(Config::default());
    for i in 0..16 {
        world.add(cfg(&format!("peer{i}"), ""));
    }
    let overflow = world.add(cfg("overflow", ""));
    for _ in 0..60 {
        world.step(|i, t| {
            let mut state = walker(i, t);
            state.set_vehicle(Some(Default::default()));
            Some(state)
        });
    }
    assert!(world.clients[overflow].events.iter().any(|event| matches!(
        event,
        LinkEvent::Refused {
            reason: RefuseReason::Full,
            ..
        }
    )));
    for client in &world.clients[..16] {
        let ids: std::collections::BTreeSet<_> = client
            .events
            .iter()
            .filter_map(|event| match event {
                LinkEvent::Snapshot {
                    server_time_us,
                    players,
                } if *server_time_us == world.now => Some(players),
                _ => None,
            })
            .flatten()
            .map(|entry| {
                assert!(entry.state.vehicle.is_some());
                entry.id
            })
            .collect();
        assert_eq!(ids.len(), 15);
    }
}

// ---- B98: shots and hits ----

fn id_of(c: &Client) -> u8 {
    c.link.player_id().expect("joined")
}

fn shots(c: &Client) -> Vec<(u8, u32)> {
    c.events
        .iter()
        .filter_map(|e| match e {
            LinkEvent::Event(Event::Shot { id, weapon, .. }) => Some((*id, *weapon)),
            _ => None,
        })
        .collect()
}

fn hits(c: &Client) -> Vec<(u8, u8, u16)> {
    c.events
        .iter()
        .filter_map(|e| match e {
            LinkEvent::Event(Event::Hit { id, target, damage }) => Some((*id, *target, *damage)),
            _ => None,
        })
        .collect()
}

/// `n` walkers 100 m apart along x (walker()), all joined with states in.
fn combat_world(n: usize) -> World {
    let mut w = World::new(Config::default());
    for i in 0..n {
        w.add(cfg(&format!("p{i}"), ""));
    }
    w.run(10);
    w
}

#[test]
fn shots_go_to_players_in_range_with_the_shooters_id() {
    let mut w = combat_world(6); // p5 is 500 m from p0: out of the 400 m shot range
    let me = id_of(&w.clients[0]);
    let origin = walker(0, w.now).pos;
    w.clients[0].link.send_event(Event::Shot {
        id: 0,
        origin,
        dir: [1.0, 0.0, 0.0],
        weapon: 0xABC,
    });
    w.run(3);
    assert!(shots(&w.clients[0]).is_empty(), "not echoed to the shooter");
    for i in 1..5 {
        assert_eq!(shots(&w.clients[i]), vec![(me, 0xABC)], "p{i}");
    }
    assert!(shots(&w.clients[5]).is_empty(), "p5 is out of range");
    assert_eq!(w.server.combat.shots_relayed, 1);
}

#[test]
fn bad_shots_are_dropped() {
    let mut w = combat_world(2);
    let far = [5_000.0, 0.0, 10.0]; // nowhere near the shooter
    w.clients[0].link.send_event(Event::Shot {
        id: 0,
        origin: far,
        dir: [1.0, 0.0, 0.0],
        weapon: 1,
    });
    w.clients[0].link.send_event(Event::Shot {
        id: 0,
        origin: walker(0, w.now).pos,
        dir: [0.0, 0.0, 0.0],
        weapon: 2,
    });
    w.run(3);
    assert!(shots(&w.clients[1]).is_empty());
    assert_eq!(w.server.combat.shots_dropped, 2);
}

#[test]
fn shots_are_rate_limited() {
    let mut w = combat_world(2);
    for _ in 0..100 {
        w.clients[0].link.send_event(Event::Shot {
            id: 0,
            origin: walker(0, w.now).pos,
            dir: [0.0, 1.0, 0.0],
            weapon: 3,
        });
    }
    w.run(1);
    let got = shots(&w.clients[1]).len();
    // The reliable queue drains over a few packets; within that the burst (30) plus the rate apply.
    w.run(20);
    let total = shots(&w.clients[1]).len();
    assert!(
        (30..=60).contains(&total),
        "relayed {total} (first step {got})"
    );
    assert_eq!(
        w.server.combat.shots_relayed + w.server.combat.shots_dropped,
        100
    );
}

#[test]
fn hits_reach_only_their_target_capped() {
    let mut w = combat_world(4);
    let (p0, p1, p2) = (
        id_of(&w.clients[0]),
        id_of(&w.clients[1]),
        id_of(&w.clients[2]),
    );
    w.clients[0].link.send_event(Event::Hit {
        id: 0,
        target: p1,
        damage: 40,
    });
    w.clients[0].link.send_event(Event::Hit {
        id: 0,
        target: p2,
        damage: 9_999,
    });
    w.clients[0].link.send_event(Event::Hit {
        id: 0,
        target: p0,
        damage: 10,
    }); // self
    w.clients[0].link.send_event(Event::Hit {
        id: 0,
        target: 200,
        damage: 10,
    }); // nobody
    w.run(3);
    assert_eq!(hits(&w.clients[1]), vec![(p0, p1, 40)]);
    assert_eq!(
        hits(&w.clients[2]),
        vec![(p0, p2, revived_server::combat::DAMAGE_CAP)]
    );
    assert!(hits(&w.clients[0]).is_empty() && hits(&w.clients[3]).is_empty());
    let c = w.server.combat;
    assert_eq!(
        (c.hits_delivered, c.hits_dropped, c.damage_capped),
        (2, 2, 1)
    );
}

#[test]
fn hits_out_of_range_are_dropped() {
    let mut w = combat_world(12); // p11 is 1100 m from p0
    let far = id_of(&w.clients[11]);
    w.clients[0].link.send_event(Event::Hit {
        id: 0,
        target: far,
        damage: 10,
    });
    w.run(3);
    assert!(hits(&w.clients[11]).is_empty());
    assert_eq!(w.server.combat.hits_dropped, 1);
}

#[test]
fn hits_and_shots_survive_packet_loss_exactly_once() {
    let mut w = combat_world(2);
    w.loss = 0.3;
    let p1 = id_of(&w.clients[1]);
    for i in 0..20u16 {
        w.clients[0].link.send_event(Event::Hit {
            id: 0,
            target: p1,
            damage: i + 1,
        });
        w.clients[0].link.send_event(Event::Shot {
            id: 0,
            origin: walker(0, w.now).pos,
            dir: [0.0, 1.0, 0.0],
            weapon: i as u32,
        });
        w.run(1);
    }
    w.run(100);
    let got: Vec<u16> = hits(&w.clients[1]).into_iter().map(|h| h.2).collect();
    assert_eq!(
        got,
        (1..=20).collect::<Vec<_>>(),
        "every hit once, in order"
    );
    let s: Vec<u32> = shots(&w.clients[1]).into_iter().map(|s| s.1).collect();
    assert_eq!(s, (0..20).collect::<Vec<_>>());
}

/// B100: 15 players in vehicles (14 others = two full batches of 7, no short packet) all send a
/// 64-item outfit. Outfits (515 bytes) don't fit beside a full in-vehicle batch, so they must
/// find room elsewhere (Pong, heartbeats); every player should still have all 14 within 2 s (was 6.5 s before the Events packet).
#[test]
fn big_outfits_reach_everyone_with_full_vehicle_batches() {
    let mut w = World::new(Config::default());
    for i in 0..15 {
        w.add(cfg(&format!("p{i}"), ""));
    }
    let in_car = |ci: usize, t: u64| {
        let mut s = walker(ci, t);
        s.set_vehicle(Some(Default::default()));
        Some(s)
    };
    for _ in 0..10 {
        w.step(in_car);
    }
    for ci in 0..15 {
        let items: Vec<[u32; 2]> = (0..64).map(|k| [ci as u32 * 1000 + k, 1]).collect();
        w.clients[ci]
            .link
            .send_event(Event::Outfit { id: 0, items });
    }
    let mut steps = 0;
    let all_in = |w: &World| {
        w.clients.iter().all(|c| {
            c.events.iter().filter(|e| matches!(e, LinkEvent::Event(Event::Outfit { items, .. }) if items.len() == 64)).count() == 14
        })
    };
    while !all_in(&w) && steps < 40 {
        w.step(in_car);
        steps += 1;
    }
    assert!(all_in(&w), "not every outfit arrived in 2 s");
    eprintln!("all 15 x 14 outfits in after {} ms", steps * 50);
}

fn outfits(c: &Client) -> Vec<(u8, Vec<[u32; 2]>)> {
    c.events
        .iter()
        .filter_map(|e| match e {
            LinkEvent::Event(Event::Outfit { id, items }) => Some((*id, items.clone())),
            _ => None,
        })
        .collect()
}

/// B102: a player who joins after an outfit was sent gets it (the newest one) at once, not on the
/// sender's next 10 s resend; players with no outfit yet send nothing.
#[test]
fn late_joiner_gets_the_newest_outfits_at_once() {
    let mut w = World::new(Config::default());
    let a = w.add(cfg("alice", ""));
    let b = w.add(cfg("bob", ""));
    w.run(5);
    w.clients[a].link.send_event(Event::Outfit {
        id: 0,
        items: vec![[1, 1]],
    });
    w.run(2);
    w.clients[a].link.send_event(Event::Outfit {
        id: 0,
        items: vec![[2, 3], [4, 5]],
    });
    w.run(2);
    assert_eq!(
        outfits(&w.clients[b]),
        vec![(1, vec![[1, 1]]), (1, vec![[2, 3], [4, 5]])]
    );
    let c = w.add(cfg("carol", ""));
    w.run(2); // Hello, Welcome + events: within 100 ms
    assert_eq!(w.clients[c].link.player_id(), Some(3));
    assert_eq!(
        outfits(&w.clients[c]),
        vec![(1, vec![[2, 3], [4, 5]])],
        "only alice's newest; bob never sent one"
    );
    // Nothing comes back to the sender itself.
    assert!(outfits(&w.clients[a]).is_empty());
}

/// B102: a client that restarts (new session from the same address) gets the outfits again;
/// a player who left takes theirs with them.
#[test]
fn restarted_client_gets_outfits_again_and_leavers_take_theirs() {
    let mut w = World::new(Config::default());
    let a = w.add(cfg("alice", ""));
    let b = w.add(cfg("bob", ""));
    let c = w.add(cfg("carol", ""));
    w.run(5);
    w.clients[a].link.send_event(Event::Outfit {
        id: 0,
        items: vec![[9, 0]],
    });
    w.clients[c].link.send_event(Event::Outfit {
        id: 0,
        items: vec![[8, 0]],
    });
    w.run(3);
    w.clients[b].link = ClientLink::new(cfg("bob", ""));
    w.clients[b].events.clear();
    w.run(3);
    assert_eq!(w.clients[b].link.player_id(), Some(2));
    let mut got = outfits(&w.clients[b]);
    got.sort();
    assert_eq!(got, vec![(1, vec![[9, 0]]), (3, vec![[8, 0]])]);
    // carol leaves; a newcomer hears only alice's.
    let bye = w.clients[c].link.bye();
    let from = w.clients[c].addr;
    w.put(None, from, bye);
    w.deliver();
    w.run(2);
    let d = w.add(cfg("dave", ""));
    w.run(3);
    // dave takes carol's old id 3, and none of her clothes.
    assert_eq!(w.clients[d].link.player_id(), Some(3));
    assert_eq!(outfits(&w.clients[d]), vec![(1, vec![[9, 0]])]);
}

// ---- B99: ambient sync ----

fn ambient_host_seen(c: &Client) -> Vec<u8> {
    c.events
        .iter()
        .filter_map(|e| match e {
            LinkEvent::Event(Event::AmbientHost { id }) => Some(*id),
            _ => None,
        })
        .collect()
}

fn ambient_keys(c: &Client) -> std::collections::BTreeSet<u16> {
    c.events
        .iter()
        .filter_map(|e| match e {
            LinkEvent::Ambient { entities, .. } => Some(entities.iter().map(|e| e.key)),
            _ => None,
        })
        .flatten()
        .collect()
}

/// Cars at x = 0, 10, 20, ... 490 m on the host's side; walker() puts client i at x = i * 100.
fn host_report(w: &mut World, host: usize) {
    use revived_net::proto::AmbientEntity;
    let cars: Vec<AmbientEntity> = (0..50)
        .map(|i| AmbientEntity {
            key: i,
            pos: [i as f64 * 10.0, 0.0, 10.0],
            rot: [0.0, 0.0, 0.0, 1.0],
            ..Default::default()
        })
        .collect();
    let a = w.clients[host].addr;
    let now = w.now;
    for p in w.clients[host].link.send_ambient(&cars, now) {
        w.put(None, a, p);
    }
    w.deliver();
}

#[test]
fn ambient_host_is_chosen_and_others_get_the_entities_near_them() {
    let mut w = World::new(Config {
        ambient: true,
        ..Config::default()
    });
    let a = w.add(cfg("host", ""));
    let b = w.add(cfg("near", ""));
    let c = w.add(cfg("far", ""));
    w.run(10);
    // Two offer; the first to offer hosts, everyone hears it.
    w.clients[a]
        .link
        .send_event(Event::AmbientOffer { on: true });
    w.run(3);
    w.clients[b]
        .link
        .send_event(Event::AmbientOffer { on: true });
    w.run(3);
    assert_eq!(w.server.ambient.host(), 1);
    for ci in [a, b, c] {
        assert_eq!(ambient_host_seen(&w.clients[ci]), vec![1], "client {ci}");
    }
    // Only the host's reports count.
    host_report(&mut w, b);
    assert_eq!(w.server.ambient.stored(), 0);
    for _ in 0..10 {
        host_report(&mut w, a);
        w.run(1);
    }
    // b walks near x = 100, so it gets cars within 150 m of that.
    let kb = ambient_keys(&w.clients[b]);
    assert!(
        !kb.is_empty() && kb.iter().all(|&k| (k as f64 * 10.0 - 100.0).abs() <= 151.0),
        "{kb:?}"
    );
    assert!(
        ambient_keys(&w.clients[a]).is_empty(),
        "the host gets nothing back"
    );
    let s = w.server.ambient.stats;
    assert!(
        s.entities_out > 0 && s.not_host == 5,
        "b's 50 cars were 5 messages, all dropped: {s:?}"
    );
    // The host leaves: b (still offering) takes over, and stale entities are gone.
    w.clients[a].cut = true;
    for _ in 0..(10_000_000 / TICK_US as usize + 2) {
        w.step(|ci, t| Some(walker(ci, t)));
    }
    assert_eq!(w.server.ambient.host(), 2);
    assert_eq!(ambient_host_seen(&w.clients[c]), vec![1, 2]);
    assert_eq!(w.server.ambient.stored(), 0);
}

#[test]
fn ambient_is_ignored_when_the_server_has_it_off() {
    let mut w = World::new(Config::default());
    let a = w.add(cfg("host", ""));
    let b = w.add(cfg("other", ""));
    w.run(10);
    w.clients[a]
        .link
        .send_event(Event::AmbientOffer { on: true });
    w.run(5);
    host_report(&mut w, a);
    w.run(10);
    assert_eq!(w.server.ambient.host(), 0);
    assert!(ambient_host_seen(&w.clients[b]).is_empty());
    assert!(ambient_keys(&w.clients[b]).is_empty());
}

#[test]
fn ambient_survives_loss_and_a_late_joiner_learns_the_host() {
    let mut w = World::new(Config {
        ambient: true,
        ..Config::default()
    });
    w.loss = 0.2;
    let a = w.add(cfg("host", ""));
    let b = w.add(cfg("other", ""));
    w.run(40);
    w.clients[a]
        .link
        .send_event(Event::AmbientOffer { on: true });
    for _ in 0..40 {
        host_report(&mut w, a);
        w.run(1);
    }
    assert_eq!(
        ambient_host_seen(&w.clients[b]).last(),
        Some(&1),
        "reliable AmbientHost got through 20 % loss"
    );
    assert!(!ambient_keys(&w.clients[b]).is_empty());
    w.loss = 0.0;
    let late = w.add(cfg("late", ""));
    w.run(10);
    assert_eq!(ambient_host_seen(&w.clients[late]), vec![1], "told on join");
}

fn ambient_outfits(c: &Client) -> Vec<u16> {
    c.events
        .iter()
        .filter_map(|e| match e {
            LinkEvent::Event(Event::AmbientOutfit { key, .. }) => Some(*key),
            _ => None,
        })
        .collect()
}

/// B111: the host's ped outfits reach everyone else once; a late joiner gets the ones of peds the server
/// still holds; a non-host's are dropped; a host change forgets them.
#[test]
fn ambient_ped_outfits_reach_others_and_late_joiners() {
    let mut w = World::new(Config {
        ambient: true,
        ..Config::default()
    });
    let a = w.add(cfg("host", ""));
    let b = w.add(cfg("viewer", ""));
    w.run(10);
    w.clients[a]
        .link
        .send_event(Event::AmbientOffer { on: true });
    w.run(3);
    host_report(&mut w, a); // keys 0..50 held
    w.clients[a].link.send_event(Event::AmbientOutfit {
        key: 3,
        items: vec![[0xAA, 1]; 50],
    });
    w.clients[a].link.send_event(Event::AmbientOutfit {
        key: 900,
        items: vec![[0xBB, 0]],
    }); // not held
    w.clients[b].link.send_event(Event::AmbientOutfit {
        key: 4,
        items: vec![],
    }); // not the host
    w.run(5);
    assert_eq!(ambient_outfits(&w.clients[b]), vec![3, 900]);
    assert!(
        ambient_outfits(&w.clients[a]).is_empty(),
        "not echoed to the host"
    );
    assert_eq!(
        (
            w.server.ambient.stats.outfits_in,
            w.server.ambient.stats.outfits_not_host
        ),
        (2, 1)
    );
    let late = w.add(cfg("late", ""));
    w.run(5);
    assert_eq!(
        ambient_outfits(&w.clients[late]),
        vec![3],
        "only peds still held"
    );
    let pos = w.clients[late]
        .events
        .iter()
        .position(|e| matches!(e, LinkEvent::Event(Event::AmbientOutfit { .. })));
    let host_pos = w.clients[late]
        .events
        .iter()
        .position(|e| matches!(e, LinkEvent::Event(Event::AmbientHost { .. })));
    assert!(host_pos < pos, "AmbientHost first");
    w.clients[b]
        .link
        .send_event(Event::AmbientOffer { on: true });
    w.clients[a]
        .link
        .send_event(Event::AmbientOffer { on: false });
    w.run(5);
    assert_eq!(
        (w.server.ambient.host(), w.server.ambient.outfits_stored()),
        (2, 0)
    );
}

/// B118 (Agent A-2's 21:32Z test 1): the host's reports cross on the way. Report 1 (car 1 at x = 10, car 2)
/// arrives after report 2 (car 1 at x = 20). The viewer must keep car 1 at x = 20, and still get car 2, which
/// only the older report carried.
#[test]
fn a_late_older_host_report_does_not_move_an_entity_back() {
    use revived_net::proto::AmbientEntity;
    let mut w = World::new(Config {
        ambient: true,
        ..Config::default()
    });
    let a = w.add(cfg("host", ""));
    let b = w.add(cfg("viewer", ""));
    w.run(10);
    w.clients[a]
        .link
        .send_event(Event::AmbientOffer { on: true });
    w.run(3);
    assert_eq!(w.server.ambient.host(), 1);
    let car = |key: u16, x: f64| AmbientEntity {
        key,
        pos: [x, 0.0, 10.0],
        rot: [0.0, 0.0, 0.0, 1.0],
        ..Default::default()
    };
    let t1 = w.now;
    let old = w.clients[a]
        .link
        .send_ambient(&[car(1, 10.0), car(2, 50.0)], t1)
        .remove(0);
    let new = w.clients[a]
        .link
        .send_ambient(&[car(1, 20.0)], t1 + 50_000)
        .remove(0);
    let from = w.clients[a].addr;
    w.put(None, from, new);
    w.put(None, from, old);
    w.deliver();
    w.clients[b].events.clear();
    w.run(5);
    let last = w.clients[b]
        .events
        .iter()
        .rev()
        .find_map(|e| match e {
            LinkEvent::Ambient { entities, .. } => Some(entities.clone()),
            _ => None,
        })
        .expect("viewer got a relay");
    let x_of = |k: u16| last.iter().find(|e| e.key == k).map(|e| e.pos[0]);
    assert_eq!(
        x_of(1),
        Some(20.0),
        "car 1 stays where the newer report put it: {last:?}"
    );
    assert_eq!(
        x_of(2),
        Some(50.0),
        "car 2 from the older report is still delivered"
    );
}

/// B106: larp killed without a Bye and restarted: the new client comes from a new port under the same name
/// while the old player hasn't timed out yet. It replaces the old one, even on a full server; a live
/// player's name stays taken, and so does a silent one's from another IP.
#[test]
fn crashed_client_restarting_under_its_name_replaces_its_old_self() {
    let mut w = World::new(Config {
        max_players: 3,
        ..Config::default()
    });
    let a = w.add(cfg("alice", ""));
    let b = w.add(cfg("bob", ""));
    w.run(5);
    // Live alice: a second "alice" from the same IP is refused.
    let twin = w.add(cfg("Alice", ""));
    w.run(5);
    assert!(matches!(
        w.clients[twin].link.state(),
        LinkState::Refused {
            reason: RefuseReason::NameTaken,
            ..
        }
    ));
    w.add(cfg("carol", "")); // now the server is full
    w.run(5);
    assert_eq!(w.server.player_count(), 3);
    // alice crashes, and comes back 2 s later from a new port.
    w.clients[a].cut = true;
    w.clients[twin].cut = true;
    w.run(40);
    w.clients[b].events.clear();
    let again = w.add(cfg("alice", ""));
    w.run(5);
    assert!(
        w.clients[again].link.player_id().is_some(),
        "{:?}",
        w.clients[again].link.state()
    );
    assert_eq!(w.server.player_count(), 3);
    let old = 1u8;
    assert!(w.clients[b]
        .events
        .contains(&LinkEvent::Event(Event::Leave { id: old })));
    assert!(w.clients[b]
        .events
        .iter()
        .any(|e| matches!(e, LinkEvent::Event(Event::Join { name, .. }) if name == "alice")));
    // bob goes silent; "bob" from another IP doesn't take his place.
    w.clients[b].cut = true;
    w.run(40);
    let n = w.clients.len();
    w.clients.push(Client {
        link: ClientLink::new(cfg("bob", "")),
        addr: SocketAddr::from(([10, 0, 0, 2], 5000)),
        events: Vec::new(),
        cut: false,
    });
    w.run(5);
    assert!(matches!(
        w.clients[n].link.state(),
        LinkState::Refused { .. }
    ));
}

/// B106 (soak, every link lossy): alice's Welcome is lost, bob joins, alice's resent Hello gets the Welcome
/// again. It must list the players as of her session's start, since bob's Join is already queued on that
/// session: listing bob too announced him twice.
#[test]
fn a_resent_welcome_does_not_announce_later_joiners_twice() {
    let mut w = World::new(Config::default());
    let a = w.add(cfg("alice", ""));
    w.clients[a].cut = true; // the server hears alice's Hello, but she hears nothing back
    let hello = w.clients[a].link.poll(w.now).0.remove(0);
    let from = w.clients[a].addr;
    w.clients[a].cut = false;
    for (_, _) in w.server.handle(hello, from, w.now) {} // Welcome dropped
    assert_eq!(w.server.player_count(), 1);
    w.add(cfg("bob", ""));
    w.run(30); // alice resends Hello, gets the Welcome and then bob's Join
    let roster = w.clients[a].events.iter().find_map(|e| match e {
        LinkEvent::Joined { players, .. } => Some(players.clone()),
        _ => None,
    });
    let joins = w.clients[a]
        .events
        .iter()
        .filter(|e| matches!(e, LinkEvent::Event(Event::Join { id: 2, .. })))
        .count();
    let listed = roster
        .expect("alice joined")
        .iter()
        .filter(|(id, _)| *id == 2)
        .count();
    assert_eq!(
        joins + listed,
        1,
        "bob announced once, by Welcome or by Join"
    );
}

/// B106: an hour-plus session. Packet seq (u16) wraps after ~55 min at 20 Hz and sooner for the server's
/// snapshot stream; reliable rseq wraps after 65536 events. Over a 10 % lossy link, snapshots keep coming
/// and every chat line arrives exactly once, in order, across both wraps.
#[test]
fn seq_and_rseq_wrap_in_a_long_lossy_session() {
    let mut w = World::new(Config::default());
    w.loss = 0.1;
    let a = w.add(cfg("alice", ""));
    let b = w.add(cfg("bob", ""));
    w.run(40);
    let mut sent = 0u32;
    let steps = 70_000; // 58 min of 50 ms steps
    for k in 0..steps {
        // Two events per step from alice: 140k > 65536 rseqs.
        if k < steps - 400 {
            for _ in 0..2 {
                w.clients[a].link.send_event(Event::Chat {
                    id: 0,
                    text: format!("{sent}"),
                });
                sent += 1;
            }
        }
        w.run(1);
        if k % 10_000 == 0 {
            w.clients[b]
                .events
                .retain(|e| matches!(e, LinkEvent::Event(Event::Chat { .. })));
        }
    }
    assert!(
        w.clients[a].link.conn().stats.sent > 65_536
            && w.clients[b].link.conn().stats.received > 65_536
    );
    let got: Vec<u32> = chat(&w.clients[b])
        .into_iter()
        .map(|(_, t)| t.parse().unwrap())
        .collect();
    assert_eq!(got.len(), sent as usize, "every line once");
    assert!(got.windows(2).all(|p| p[1] == p[0] + 1), "in order");
    w.clients[b].events.clear();
    w.run(20);
    assert!(
        snapshots(&w.clients[b]).len() >= 15,
        "snapshots still flow after the wrap"
    );
    assert_eq!(w.server.player_count(), 2);
}

// ---- B120 / B121: ambient kills, vehicle looks on join, combat and wanted limits ----

fn ambient_world() -> (World, usize, usize) {
    let mut w = World::new(Config {
        ambient: true,
        ..Config::default()
    });
    let a = w.add(cfg("host", ""));
    let b = w.add(cfg("viewer", ""));
    w.run(10);
    w.clients[a]
        .link
        .send_event(Event::AmbientOffer { on: true });
    w.run(3);
    assert_eq!(w.server.ambient.host(), 1);
    (w, a, b)
}

/// The host's ped `key` and vehicle `key` (the same number, A117/c93-47), near walker(1).
fn report_ped_and_car(w: &mut World, host: usize, key: u16) {
    use revived_net::proto::{AmbientEntity, AmbientKind};
    let e = |kind| AmbientEntity {
        key,
        kind,
        pos: [100.0, 0.0, 10.0],
        rot: [0.0, 0.0, 0.0, 1.0],
        ..Default::default()
    };
    let a = w.clients[host].addr;
    let now = w.now;
    for p in w.clients[host]
        .link
        .send_ambient(&[e(AmbientKind::Ped), e(AmbientKind::Vehicle)], now)
    {
        w.put(None, a, p);
    }
    w.deliver();
}

fn kills(c: &Client) -> Vec<(u16, u8)> {
    c.events
        .iter()
        .filter_map(|e| match e {
            LinkEvent::Event(Event::AmbientKill { key, how }) => Some((*key, *how)),
            _ => None,
        })
        .collect()
}

/// B120: a follower's AmbientKill reaches the host only for a ped the server holds for that host; a made-up
/// key, a vehicle-only key, a bad `how` and the host's own kill never do.
#[test]
fn ambient_kills_reach_the_host_only_for_its_held_peds() {
    use revived_net::proto::{AmbientEntity, AmbientKind};
    let (mut w, a, b) = ambient_world();
    report_ped_and_car(&mut w, a, 7);
    // Vehicle-only key 9.
    let car = AmbientEntity {
        key: 9,
        kind: AmbientKind::Vehicle,
        pos: [100.0, 0.0, 10.0],
        rot: [0.0, 0.0, 0.0, 1.0],
        ..Default::default()
    };
    let (from, now) = (w.clients[a].addr, w.now);
    for p in w.clients[a].link.send_ambient(&[car], now) {
        w.put(None, from, p);
    }
    w.deliver();
    for (key, how) in [(7, 1), (500, 1), (9, 1), (7, 3)] {
        w.clients[b]
            .link
            .send_event(Event::AmbientKill { key, how });
    }
    w.clients[a]
        .link
        .send_event(Event::AmbientKill { key: 7, how: 2 });
    w.run(5);
    assert_eq!(kills(&w.clients[a]), vec![(7, 1)]);
    assert!(kills(&w.clients[b]).is_empty());
    let s = w.server.ambient.stats;
    assert_eq!((s.kills_in, s.kills_dropped), (1, 4));
}

fn looks(c: &Client) -> Vec<u16> {
    c.events
        .iter()
        .filter_map(|e| match e {
            LinkEvent::Event(Event::VehicleLook { key, .. }) => Some(*key),
            _ => None,
        })
        .collect()
}

/// B121 (2): the worst join backlog, 64 full ped outfits and 120 full vehicle looks, drains through the
/// 20 Hz relay over a lossy link, and a chat line queued behind it still arrives.
#[test]
fn a_late_joiner_gets_a_full_backlog_of_looks_and_outfits() {
    use revived_net::proto::{AmbientEntity, AmbientKind, MAX_LOOK, MAX_OUTFIT};
    let (mut w, a, b) = ambient_world();
    let mut ents = Vec::new();
    for k in 1..=120u16 {
        let kind = if k <= 64 {
            AmbientKind::Ped
        } else {
            AmbientKind::Vehicle
        };
        ents.push(AmbientEntity {
            key: k,
            kind,
            pos: [100.0, 0.0, 10.0],
            rot: [0.0, 0.0, 0.0, 1.0],
            ..Default::default()
        });
        ents.push(AmbientEntity {
            key: k,
            kind: AmbientKind::Vehicle,
            ..ents[ents.len() - 1]
        });
    }
    for k in 1..=120u16 {
        if k <= 64 {
            w.clients[a].link.send_event(Event::AmbientOutfit {
                key: k,
                items: vec![[k as u32, 1]; MAX_OUTFIT],
            });
        }
        w.clients[a].link.send_event(Event::VehicleLook {
            id: 0,
            key: k,
            items: vec![k as u32; MAX_LOOK],
        });
    }
    // Keep the entities held while the host's events drain to the server and the viewer.
    for _ in 0..400 {
        let (from, now) = (w.clients[a].addr, w.now);
        for p in w.clients[a].link.send_ambient(&ents, now) {
            w.put(None, from, p);
        }
        w.run(1);
        if looks(&w.clients[b]).len() == 120 {
            break;
        }
    }
    assert_eq!(looks(&w.clients[b]).len(), 120);
    w.loss = 0.1;
    let late = w.add(cfg("late", ""));
    let mut steps = 0;
    let mut chat_at = None;
    while looks(&w.clients[late]).len() < 120 && steps < 2000 {
        let (from, now) = (w.clients[a].addr, w.now);
        for p in w.clients[a].link.send_ambient(&ents, now) {
            w.put(None, from, p);
        }
        w.run(1);
        steps += 1;
        if steps == 5 {
            w.clients[b].link.send_event(Event::Chat {
                id: 0,
                text: "hi".into(),
            });
        }
        if chat_at.is_none() && !chat(&w.clients[late]).is_empty() {
            chat_at = Some(steps);
        }
    }
    let outfits = ambient_outfits(&w.clients[late]).len();
    eprintln!("B121 join backlog: {} looks + {outfits} outfits in {steps} steps ({} s), chat queued at step 5 arrived at {chat_at:?}",
        looks(&w.clients[late]).len(), steps as f64 * TICK_US as f64 / 1e6);
    assert_eq!(looks(&w.clients[late]).len(), 120);
    assert_eq!(outfits, 64);
    // Before B121 the chat waited behind the whole backlog (arrived at step 167 of 167).
    assert!(
        chat_at.is_some_and(|s| s <= 30),
        "chat queued at step 5 waited for the backlog: {chat_at:?}"
    );
}

/// B121: a live look for a key still in a joiner's backlog replaces the pending one (no older look after it).
#[test]
fn a_live_look_replaces_the_pending_backlog_copy() {
    use revived_net::proto::{AmbientEntity, AmbientKind, MAX_LOOK};
    let (mut w, a, _b) = ambient_world();
    let ents: Vec<_> = (1..=40u16)
        .map(|k| AmbientEntity {
            key: k,
            kind: AmbientKind::Vehicle,
            pos: [100.0, 0.0, 10.0],
            rot: [0.0, 0.0, 0.0, 1.0],
            ..Default::default()
        })
        .collect();
    let feed = |w: &mut World| {
        let (from, now) = (w.clients[a].addr, w.now);
        for p in w.clients[a].link.send_ambient(&ents, now) {
            w.put(None, from, p);
        }
    };
    for k in 1..=40u16 {
        w.clients[a].link.send_event(Event::VehicleLook {
            id: 0,
            key: k,
            items: vec![1; MAX_LOOK],
        });
    }
    for _ in 0..80 {
        feed(&mut w);
        w.run(1);
    }
    let late = w.add(cfg("late", ""));
    feed(&mut w);
    w.run(2);
    // Looks go newest first, so key 1 is last in the backlog.
    w.clients[a].link.send_event(Event::VehicleLook {
        id: 0,
        key: 1,
        items: vec![2; 3],
    });
    for _ in 0..80 {
        feed(&mut w);
        w.run(1);
    }
    let got: Vec<_> = w.clients[late]
        .events
        .iter()
        .filter_map(|e| match e {
            LinkEvent::Event(Event::VehicleLook { key: 1, items, .. }) => Some(items.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        got.last(),
        Some(&vec![2; 3]),
        "the newest look for key 1 is the last one heard"
    );
    assert_eq!(looks(&w.clients[late]).len(), 40);
}

/// B121: AmbientCombat only from a host and capped per host; Wanted capped per player.
#[test]
fn ambient_combat_and_wanted_are_rate_limited() {
    use revived_server::combat::{AMBIENT_COMBAT_BURST, WANTED_BURST};
    let (mut w, a, b) = ambient_world();
    report_ped_and_car(&mut w, a, 7);
    w.clients[b].link.send_event(Event::AmbientCombat {
        key: 7,
        weapon: 1,
        target: 0,
        flags: 0,
        shots: 0,
    });
    for n in 0..300u32 {
        w.clients[a].link.send_event(Event::AmbientCombat {
            key: 7,
            weapon: 1,
            target: 0,
            flags: 1,
            shots: n as u8,
        });
    }
    for n in 0..50u8 {
        w.clients[b].link.send_event(Event::Wanted {
            id: 0,
            level: n % 7,
        });
    }
    w.run(120);
    let combat = w.clients[b]
        .events
        .iter()
        .filter(|e| matches!(e, LinkEvent::Event(Event::AmbientCombat { .. })))
        .count();
    let wanted = w.clients[a]
        .events
        .iter()
        .filter(|e| matches!(e, LinkEvent::Event(Event::Wanted { .. })))
        .count();
    assert!(
        combat >= AMBIENT_COMBAT_BURST as usize && combat < 300,
        "{combat}"
    );
    assert!(wanted >= WANTED_BURST as usize && wanted < 50, "{wanted}");
    assert!(w.clients[a]
        .events
        .iter()
        .all(|e| !matches!(e, LinkEvent::Event(Event::AmbientCombat { .. }))));
    let s = w.server.combat;
    assert_eq!(s.ambient_combat_dropped as usize, 301 - combat);
    assert_eq!(s.wanted_dropped as usize, 50 - wanted);
}

/// B125: accounts gate the join (AuthNeeded, then Auth), Welcome carries the saved spawn, and
/// leaving saves the position. The database is a fake worker on channels: no PostgreSQL here.
#[test]
fn accounts_gate_the_join_carry_the_spawn_and_save_on_leave() {
    let mut w = World::new(Config::default());
    let (req_tx, req_rx) = std::sync::mpsc::channel();
    let (rep_tx, rep_rx) = std::sync::mpsc::channel();
    let saves: Arc<Mutex<Vec<(i64, [f64; 3])>>> = Arc::new(Mutex::new(Vec::new()));
    let saved = saves.clone();
    std::thread::spawn(move || {
        while let Ok(req) = req_rx.recv() {
            match req {
                Request::Login {
                    addr,
                    username,
                    password,
                    register,
                } => {
                    let result = if register {
                        Ok(Login {
                            player_id: 8,
                            name: "New".into(),
                            spawn: None,
                        })
                    } else if username == "known" && password == "pw" {
                        Ok(Login {
                            player_id: 7,
                            name: "Known".into(),
                            spawn: Some([100.0, 200.0, 30.0]),
                        })
                    } else {
                        Err("wrong password".into())
                    };
                    let _ = rep_tx.send(Reply::Login { addr, result });
                }
                Request::SavePos { player_id, pos } => {
                    saved.lock().unwrap().push((player_id, pos));
                }
            }
        }
    });
    w.server
        .set_accounts(Accounts::from_channels(req_tx, rep_rx));
    let a = w.add(cfg("Known", ""));
    w.run(3);
    // Not logged in: no Welcome, the server asked for a login.
    assert_eq!(w.clients[a].link.player_id(), None);
    assert!(
        w.clients[a]
            .events
            .iter()
            .any(|e| matches!(e, LinkEvent::AuthNeeded { .. })),
        "{:?}",
        w.clients[a].events
    );
    // A wrong password is answered with the reason and the window stays.
    let bad = w.clients[a].link.auth("known", "nope", false);
    w.put(None, w.clients[a].addr, bad);
    w.deliver();
    // The fake worker answers on its own thread: step until its answer comes back.
    let mut refused = false;
    let wait = Instant::now();
    while !refused && wait.elapsed() < Duration::from_secs(2) {
        w.run(1);
        refused = w.clients[a].events.iter().any(
            |e| matches!(e, LinkEvent::AuthResult { ok: false, text } if text == "wrong password"),
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(refused);
    assert_eq!(w.clients[a].link.player_id(), None);
    // The right one joins, and Welcome says where to spawn.
    let good = w.clients[a].link.auth("known", "pw", false);
    w.put(None, w.clients[a].addr, good);
    w.deliver();
    let mut joined = None;
    let wait = Instant::now();
    while joined.is_none() && wait.elapsed() < Duration::from_secs(2) {
        w.run(1);
        joined = w.clients[a].events.iter().find_map(|e| match e {
            LinkEvent::Joined {
                player_id, spawn, ..
            } => Some((*player_id, *spawn)),
            _ => None,
        });
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(joined, Some((1, Some([100.0, 200.0, 30.0]))));
    // A few steps so the server has a State (the join step sent none: it wasn't joined yet).
    w.run(3);
    // Leaving saves the last state's place under the account id.
    let bye = w.clients[a].link.bye();
    w.put(None, w.clients[a].addr, bye);
    w.deliver();
    let wait = Instant::now();
    while saves.lock().unwrap().is_empty() && wait.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(5));
    }
    let saved = saves.lock().unwrap().clone();
    assert_eq!(saved.len(), 1, "{saved:?}");
    assert_eq!(saved[0].0, 7, "the account, not the player id");
    assert!(saved[0].1[2] > 0.0, "a real position: {:?}", saved[0]);
}
