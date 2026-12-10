//! B94: CPU cost of ReVIved's own code, measured without the game (cloud or any PC).
//!
//!   cargo run --release -p revived --example b94_cost [-- <players 2..16> <seconds> [<ambient entities>]]
//!
//! With a third number N (B99), the server has ambient sync on and the last client hosts it,
//! reporting N cars around the group at 5 Hz; client 0 takes the relays into its Session.
//!
//! A full server (`revived_server::Server`) and N `ClientLink`s on an in-memory wire, every
//! packet really encoded and decoded, every player in a vehicle (biggest states) at 20 Hz. One of
//! the clients also runs the client `Session` tick at 60 Hz against `MockGame`, fed by its link the
//! way the net thread feeds it. Prints, per part, the time per call and per second of game time.
//! Game reads (`RealGame`, ReadProcessMemory) are not in it: those come from the PC's budget line.

use std::net::SocketAddr;
use std::time::Instant;

use revived::core::mock::MockGame;
use revived::core::session::{FromNet, Session};
use revived_net::proto::{AmbientEntity, Event, Packet, PlayerState, VehicleState};
use revived_net::{ClientConfig, ClientLink, LinkEvent};
use revived_server::{Config, Server, TICK_US};

const FRAME_US: u64 = 16_667; // 60 fps
const V: [u16; 3] = [0, 0, 9999];

#[derive(Default)]
struct Cost {
    name: &'static str,
    samples: Vec<f64>, // µs per call
}
impl Cost {
    fn time<T>(&mut self, f: impl FnOnce() -> T) -> T {
        let t = Instant::now();
        let r = f();
        self.samples.push(t.elapsed().as_secs_f64() * 1e6);
        r
    }
    fn report(&mut self, seconds: f64) {
        let s = &mut self.samples;
        s.sort_by(|a, b| a.total_cmp(b));
        let n = s.len().max(1);
        let sum: f64 = s.iter().sum();
        let pct = |p: f64| {
            s.get(((n as f64 * p) as usize).min(n - 1))
                .copied()
                .unwrap_or(0.0)
        };
        println!(
            "{:<34} {:>7} calls  avg {:>7.2} us  p99 {:>7.2} us  max {:>8.2} us  = {:>8.1} us per second",
            self.name,
            s.len(),
            sum / n as f64,
            pct(0.99),
            s.last().copied().unwrap_or(0.0),
            sum / seconds
        );
    }
}

fn wire(p: &Packet) -> Packet {
    Packet::decode(&p.encode().expect("encodes")).expect("decodes")
}

fn state(i: usize, t: u64) -> PlayerState {
    let s = t as f64 / 1e6;
    let mut st = PlayerState {
        health: 200,
        pos: [i as f64 * 3.0 + s * 10.0, 5.0, 10.0],
        ..Default::default()
    };
    st.set_vehicle(Some(VehicleState {
        model: 0x1234_5678,
        vel: [10.0, 0.0, 0.0],
        ..Default::default()
    }));
    st
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let players: usize = args
        .get(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(16)
        .clamp(2, 16);
    let seconds: u64 = args.get(2).and_then(|a| a.parse().ok()).unwrap_or(60);
    let ambient: u16 = args.get(3).and_then(|a| a.parse().ok()).unwrap_or(0);

    let mut server = Server::new(
        Config {
            ambient: ambient > 0,
            ..Config::default()
        },
        V,
    );
    let host = players - 1;
    let (mut offered, mut next_ambient, mut ambient_in) = (false, 0u64, 0u64);
    let addr = |i: usize| SocketAddr::from(([127, 0, 0, 1], 40000 + i as u16));
    let mut links: Vec<ClientLink> = (0..players)
        .map(|i| {
            ClientLink::new(ClientConfig {
                name: format!("p{i}"),
                password: String::new(),
                version: V,
                exe_sha256: [0; 32],
            })
        })
        .collect();
    let mut game = MockGame::new();
    let mut session = Session::new();

    let mut c_server = Cost {
        name: "server: handle + 20 Hz tick",
        ..Default::default()
    };
    let mut c_net = Cost {
        name: "client net: receive + send (1 pkt)",
        ..Default::default()
    };
    let mut c_on_net = Cost {
        name: "client: Session::on_net (1 msg)",
        ..Default::default()
    };
    let mut c_tick = Cost {
        name: "client: Session::tick (60 Hz)",
        ..Default::default()
    };

    let mut to_server: Vec<(Packet, SocketAddr)> = Vec::new();
    let mut now = 1_000_000u64;
    let end = now + seconds * 1_000_000;
    let warm = now + 3_000_000; // joins + clock sync first; measured from here
    let mut next_server = now;
    let mut next_state = now;
    let mut snaps = 0u64;
    while now < end {
        let measuring = now >= warm;
        // Clients: timers, and the 20 Hz state.
        for (i, l) in links.iter_mut().enumerate() {
            let (pk, _) = l.poll(now);
            to_server.extend(pk.into_iter().map(|p| (p, addr(i))));
            if now >= next_state {
                if let Some(p) = l.send_state(state(i, now), now) {
                    to_server.push((p, addr(i)));
                }
            }
        }
        if now >= next_state {
            next_state += TICK_US;
        }
        // B99: the last client offers once joined, then reports `ambient` cars at 5 Hz.
        if ambient > 0 && links[host].player_id().is_some() {
            if !offered {
                offered = true;
                links[host].send_event(Event::AmbientOffer { on: true });
            }
            if now >= next_ambient {
                next_ambient = now + 200_000;
                let centre = state(0, now).pos;
                let cars: Vec<AmbientEntity> = (0..ambient)
                    .map(|k| AmbientEntity {
                        key: k,
                        pos: [
                            centre[0] + (k as f64 * 2.399).cos() * (10.0 + k as f64),
                            centre[1] + (k as f64 * 2.399).sin() * (10.0 + k as f64),
                            10.0,
                        ],
                        rot: [0.0, 0.0, 0.0, 1.0],
                        vel: [10.0, 0.0, 0.0],
                        ..Default::default()
                    })
                    .collect();
                for p in links[host].send_ambient(&cars, now) {
                    to_server.push((p, addr(host)));
                }
            }
        }
        // Server.
        let mut to_clients = Vec::new();
        let mut server_step = || {
            let mut out = Vec::new();
            for (p, from) in to_server.drain(..) {
                out.extend(server.handle(wire(&p), from, now));
            }
            if now >= next_server {
                out.extend(server.tick(now));
            }
            out
        };
        if measuring && now >= next_server {
            to_clients = c_server.time(&mut server_step);
        } else {
            to_clients.extend(server_step());
        }
        if now >= next_server {
            next_server += TICK_US;
        }
        // Clients receive; client 0's events go into the Session like the net thread does.
        for (p, to) in to_clients {
            let i = (to.port() - 40000) as usize;
            let mut step = || {
                let (out, evs) = links[i].receive(wire(&p), now);
                for o in out {
                    to_server.push((o, addr(i)));
                }
                evs
            };
            let evs = if i == 0 && measuring {
                c_net.time(step)
            } else {
                step()
            };
            if i != 0 {
                continue;
            }
            for e in evs {
                let m = match e {
                    LinkEvent::Joined {
                        player_id,
                        players,
                        spawn,
                    } => FromNet::Joined {
                        player_id,
                        players,
                        spawn,
                    },
                    LinkEvent::Snapshot {
                        server_time_us,
                        players,
                    } => {
                        snaps += 1;
                        FromNet::Snapshot(
                            players
                                .into_iter()
                                .map(|p| {
                                    (
                                        p.id,
                                        server_time_us.saturating_sub(p.age_ms as u64 * 1000),
                                        p.state,
                                    )
                                })
                                .collect(),
                        )
                    }
                    LinkEvent::Event(ev) => {
                        if matches!(ev, Event::AmbientHost { id } if id != 0) {
                            session.ambient.on = true;
                        }
                        FromNet::Event(ev)
                    }
                    LinkEvent::Ambient {
                        server_time_us,
                        entities,
                    } => {
                        ambient_in += entities.len() as u64;
                        FromNet::Ambient {
                            server_time_us,
                            entities,
                        }
                    }
                    _ => continue,
                };
                if measuring {
                    c_on_net.time(|| session.on_net(m));
                } else {
                    session.on_net(m);
                }
            }
            if let Some(b) = links[0].clock().best() {
                session.on_net(FromNet::Clock {
                    offset_us: b.offset_us,
                    rtt_us: b.rtt_us,
                });
            }
        }
        // Client 0's frame.
        game.advance(FRAME_US as f32 / 1e6);
        if measuring {
            c_tick.time(|| session.tick(&mut game, now));
        } else {
            session.tick(&mut game, now);
        }
        now += FRAME_US;
    }
    let secs = (end - warm) as f64 / 1e6;
    println!(
        "B94 cost harness: {players} players, all in vehicles, {secs:.0} s measured; client 0 saw {} others, {} snapshot events",
        session.views.len(),
        snaps
    );
    if ambient > 0 {
        println!(
            "ambient: host #{} reported {ambient} cars at 5 Hz; client 0 received {ambient_in} entities, its game got {}",
            server.ambient.host(),
            game.ambient_seen.len()
        );
    }
    for c in [&mut c_server, &mut c_net, &mut c_on_net, &mut c_tick] {
        c.report(secs);
    }
    assert_eq!(
        session.views.len(),
        players - 1,
        "client 0 should draw every other player"
    );
}
