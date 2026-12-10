//! `MockGame`: a `GameApi` that needs no game. Agent B builds and tests the client core against
//! it; it also backs a headless client for the bot and for perf runs in the cloud.
//!
//! The mock is plain state you can set from a test, plus a call log you can assert on.

use std::collections::BTreeMap;

use revived_proto::{MoveMode, PlayerState};

use crate::game::{Camera, GameApi, PuppetId};

/// One recorded call into the mock's write side.
#[derive(Clone, Debug, PartialEq)]
pub enum Call {
    PuppetCreate {
        model: u32,
        result: Option<PuppetId>,
    },
    PuppetApply {
        id: PuppetId,
        dt: f32,
    },
    PuppetRemove {
        id: PuppetId,
    },
    SetWorld {
        clock_minutes: Option<u32>,
        weather: Option<u32>,
    },
    AmbientHost {
        host: u8,
        is_me: bool,
    },
    AmbientApply {
        server_time_us: u64,
        count: usize,
    },
    /// B125: the local player was moved to a saved place.
    Teleport {
        pos: [f64; 3],
    },
}

/// A puppet as the mock sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct MockPuppet {
    pub model: u32,
    /// The last state applied, `None` until the first `puppet_apply`.
    pub state: Option<PlayerState>,
    pub applies: u32,
}

#[derive(Clone, Debug)]
pub struct MockGame {
    pub in_world: bool,
    /// The local player. `None` makes `local_state` return `None` (as when the reader fails).
    pub local: Option<PlayerState>,
    pub camera: Option<Camera>,
    /// The pause map's visible world rectangle `[min_x, min_y, max_x, max_y]`; `None` = map closed.
    pub map: Option<[f64; 4]>,
    /// The most puppets `puppet_create` will hand out; past it, it returns `None`.
    pub max_puppets: usize,
    pub puppets: BTreeMap<PuppetId, MockPuppet>,
    pub clock_minutes: Option<u32>,
    pub weather: Option<u32>,
    pub calls: Vec<Call>,
    /// B99: what `ambient_report` hands out (as the host).
    pub ambient: Vec<revived_proto::AmbientEntity>,
    /// B99: every entity `ambient_apply` got, newest last.
    pub ambient_seen: Vec<revived_proto::AmbientEntity>,
    next_id: u32,
}

impl Default for MockGame {
    fn default() -> Self {
        Self::new()
    }
}

impl MockGame {
    /// In the world, local player standing at the origin, camera behind it looking along +y,
    /// map closed, room for 16 puppets.
    pub fn new() -> Self {
        let local = PlayerState {
            health: 200,
            ..Default::default()
        };
        Self {
            in_world: true,
            camera: Some(Self::chase_camera(&local)),
            local: Some(local),
            map: None,
            max_puppets: 16,
            puppets: BTreeMap::new(),
            clock_minutes: None,
            weather: None,
            calls: Vec::new(),
            ambient: Vec::new(),
            ambient_seen: Vec::new(),
            next_id: 1,
        }
    }

    /// Not in the world yet (loading or title screen): every reader returns `None`.
    pub fn loading() -> Self {
        Self {
            in_world: false,
            local: None,
            camera: None,
            ..Self::new()
        }
    }

    /// A simple perspective camera 5 m behind and 2 m above the player, looking along its heading
    /// (heading 0 = +y, counter-clockwise, z up). 90° horizontal and vertical field of view.
    pub fn chase_camera(p: &PlayerState) -> Camera {
        let (s, c) = (p.heading.sin() as f64, p.heading.cos() as f64);
        let fwd = [-s, c, 0.0];
        let pos = [
            p.pos[0] - fwd[0] * 5.0,
            p.pos[1] - fwd[1] * 5.0,
            p.pos[2] + 2.0,
        ];
        let right = [c, s, 0.0];
        let up = [0.0, 0.0, 1.0];
        // Rows map camera-relative world axes to clip (x = right, y = up, w = forward).
        let mut m = [[0.0f32; 4]; 4];
        for i in 0..3 {
            m[i][0] = right[i] as f32;
            m[i][1] = up[i] as f32;
            m[i][2] = fwd[i] as f32;
            m[i][3] = fwd[i] as f32;
        }
        Camera { pos, view_proj: m }
    }

    /// Moves the local player by its velocity for `dt` seconds, faces it along the motion,
    /// sets its move mode from the speed, and keeps the camera behind it.
    pub fn advance(&mut self, dt: f32) {
        let Some(p) = self.local.as_mut() else { return };
        for i in 0..3 {
            p.pos[i] += p.vel[i] as f64 * dt as f64;
        }
        let speed = (p.vel[0] * p.vel[0] + p.vel[1] * p.vel[1]).sqrt();
        if speed > 0.01 {
            p.heading = (-p.vel[0]).atan2(p.vel[1]);
        }
        p.move_mode = match speed {
            s if s < 0.1 => MoveMode::Idle,
            s if s < 2.5 => MoveMode::Walk,
            s if s < 5.5 => MoveMode::Run,
            _ => MoveMode::Sprint,
        };
        let p = *p;
        if self.camera.is_some() {
            self.camera = Some(Self::chase_camera(&p));
        }
    }

    /// Clears the call log and returns what was in it.
    pub fn take_calls(&mut self) -> Vec<Call> {
        std::mem::take(&mut self.calls)
    }
}

impl GameApi for MockGame {
    fn in_world(&self) -> bool {
        self.in_world
    }

    fn local_state(&self) -> Option<PlayerState> {
        if self.in_world {
            self.local
        } else {
            None
        }
    }

    fn camera(&self) -> Option<Camera> {
        if self.in_world {
            self.camera
        } else {
            None
        }
    }

    fn map_to_screen(&self, world: [f64; 3]) -> Option<[f32; 2]> {
        let [x0, y0, x1, y1] = self.map.filter(|_| self.in_world)?;
        let u = (world[0] - x0) / (x1 - x0);
        let v = 1.0 - (world[1] - y0) / (y1 - y0); // north is up
        Some([u as f32, v as f32])
    }

    fn puppet_create(&mut self, model: u32) -> Option<PuppetId> {
        let result = (self.in_world && self.puppets.len() < self.max_puppets).then(|| {
            let id = PuppetId(self.next_id);
            self.next_id += 1;
            self.puppets.insert(
                id,
                MockPuppet {
                    model,
                    state: None,
                    applies: 0,
                },
            );
            id
        });
        self.calls.push(Call::PuppetCreate { model, result });
        result
    }

    fn puppet_apply(&mut self, id: PuppetId, state: &PlayerState, dt: f32) {
        if let Some(p) = self.puppets.get_mut(&id) {
            p.state = Some(*state);
            p.applies += 1;
        }
        self.calls.push(Call::PuppetApply { id, dt });
    }

    fn puppet_remove(&mut self, id: PuppetId) {
        self.puppets.remove(&id);
        self.calls.push(Call::PuppetRemove { id });
    }

    fn set_world(&mut self, clock_minutes: Option<u32>, weather: Option<u32>) {
        if let Some(m) = clock_minutes {
            self.clock_minutes = Some(m % 1440);
        }
        if weather.is_some() {
            self.weather = weather;
        }
        self.calls.push(Call::SetWorld {
            clock_minutes,
            weather,
        });
    }

    fn ambient_host(&mut self, host: u8, is_me: bool) {
        self.calls.push(Call::AmbientHost { host, is_me });
    }

    fn ambient_report(&mut self) -> Vec<revived_proto::AmbientEntity> {
        self.ambient.clone()
    }

    fn ambient_apply(&mut self, server_time_us: u64, entities: &[revived_proto::AmbientEntity]) {
        self.calls.push(Call::AmbientApply {
            server_time_us,
            count: entities.len(),
        });
        self.ambient_seen.extend_from_slice(entities);
    }

    fn teleport(&mut self, pos: [f64; 3]) {
        if let Some(l) = self.local.as_mut() {
            l.pos = pos;
        }
        self.calls.push(Call::Teleport { pos });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The core only ever sees `dyn GameApi`; make sure the mock works through it.
    fn as_api(g: &mut MockGame) -> &mut dyn GameApi {
        g
    }

    #[test]
    fn loading_reads_nothing() {
        let mut g = MockGame::loading();
        let api = as_api(&mut g);
        assert!(!api.in_world());
        assert!(api.local_state().is_none());
        assert!(api.camera().is_none());
        assert!(api.puppet_create(0).is_none());
    }

    #[test]
    fn local_player_walks_and_camera_follows() {
        let mut g = MockGame::new();
        g.local.as_mut().unwrap().vel = [0.0, 2.0, 0.0];
        for _ in 0..20 {
            g.advance(0.05);
        }
        let p = g.local_state().unwrap();
        assert!((p.pos[1] - 2.0).abs() < 1e-6);
        assert_eq!(p.move_mode, MoveMode::Walk);
        assert!(p.heading.abs() < 1e-6);
        let cam = g.camera().unwrap();
        // The player is dead ahead of the chase camera, a bit below centre.
        let [x, y] = cam.project(p.pos).unwrap();
        assert!((x - 0.5).abs() < 1e-4, "x = {x}");
        assert!(y > 0.5 && y < 1.0, "y = {y}");
        // A point behind the camera doesn't project.
        assert!(cam.project([p.pos[0], p.pos[1] - 20.0, p.pos[2]]).is_none());
    }

    #[test]
    fn camera_follows_heading() {
        let mut g = MockGame::new();
        g.local.as_mut().unwrap().vel = [6.0, 0.0, 0.0]; // east, sprinting
        g.advance(1.0);
        let p = g.local_state().unwrap();
        assert_eq!(p.move_mode, MoveMode::Sprint);
        let cam = g.camera().unwrap();
        let ahead = cam
            .project([p.pos[0] + 10.0, p.pos[1], p.pos[2] + 2.0])
            .unwrap();
        assert!((ahead[0] - 0.5).abs() < 1e-4 && (ahead[1] - 0.5).abs() < 1e-4);
    }

    #[test]
    fn map_only_when_open() {
        let mut g = MockGame::new();
        assert!(g.map_to_screen([0.0, 0.0, 0.0]).is_none());
        g.map = Some([-1000.0, -1000.0, 1000.0, 1000.0]);
        assert_eq!(g.map_to_screen([0.0, 0.0, 0.0]), Some([0.5, 0.5]));
        assert_eq!(g.map_to_screen([-1000.0, 1000.0, 0.0]), Some([0.0, 0.0]));
    }

    #[test]
    fn puppets_lifecycle_and_limit() {
        let mut g = MockGame::new();
        g.max_puppets = 2;
        let a = g.puppet_create(11).unwrap();
        let b = g.puppet_create(22).unwrap();
        assert_ne!(a, b);
        assert!(g.puppet_create(33).is_none(), "limit reached");

        let s = PlayerState {
            pos: [1.0, 2.0, 3.0],
            ..Default::default()
        };
        g.puppet_apply(a, &s, 0.05);
        g.puppet_apply(a, &s, 0.05);
        assert_eq!(g.puppets[&a].applies, 2);
        assert_eq!(g.puppets[&a].state.unwrap().pos, [1.0, 2.0, 3.0]);

        g.puppet_remove(a);
        g.puppet_apply(a, &s, 0.05); // ignored, no panic
        g.puppet_remove(a); // ignored, no panic
        assert!(!g.puppets.contains_key(&a));
        let c = g.puppet_create(33).unwrap();
        assert!(c != a && c != b, "ids are never reused");

        let calls = g.take_calls();
        assert_eq!(calls.len(), 9);
        assert_eq!(
            calls[2],
            Call::PuppetCreate {
                model: 33,
                result: None
            }
        );
        assert!(g.calls.is_empty());
    }

    #[test]
    fn set_world_keeps_unset_parts() {
        let mut g = MockGame::new();
        g.set_world(Some(1500), Some(0xABCD));
        assert_eq!((g.clock_minutes, g.weather), (Some(60), Some(0xABCD)));
        g.set_world(None, None);
        assert_eq!((g.clock_minutes, g.weather), (Some(60), Some(0xABCD)));
        g.set_world(Some(720), None);
        assert_eq!((g.clock_minutes, g.weather), (Some(720), Some(0xABCD)));
    }
}
