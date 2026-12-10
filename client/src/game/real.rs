//! The real `GameApi` for GTA VI 1.0.2.1 under larp (Agent A, A66).
//!
//! Every offset here was found on the tester's PC with revived-probe snapshots through the runner (jobs a66-02,
//! a66-03) or comes from larp's source; see docs/game-facts.md "Player and camera (A66)" and
//! docs/findings/a66-player-camera.md. Readers return `None` rather than guess.
//!
//! Done: in_world, local_state (position, heading, velocity, flags, the vehicle part: seat, type, transform;
//! see vehicle.rs), camera (view-projection from the dominant director's frame). Not yet: model, health, armour,
//! weapon, move mode beyond speed, vehicle model/velocities (A70), map_to_screen (A67), puppets (A68), set_world.

use std::cell::Cell;
use std::time::Instant;

use super::mem;
use super::puppet::{nearest_free, ped_position, Borrowed, Pool};
use super::{Camera, GameApi, PlayerState, PuppetId};
use revived_proto::MoveMode;

/// RVAs (game-facts.md).
pub const LOCAL_PLAYER: usize = 0x0ab5_6e38;
const ENGINE_TIME_MS: usize = 0x0abb_ef40;
const UI_FRONTEND_ACTIVE: usize = 0x0984_8c01;
const USER_PAUSE: usize = 0x0abb_e2e0;
const MENU_PAUSE: usize = 0x0abb_e2e1;
const SYS_PAUSE: usize = 0x0744_6278;
const CAM_DOMINANT_DIRECTOR: usize = 0x098c_14e8;
const CAM_GAMEPLAY_DIRECTOR: usize = 0x099f_ece8;

/// Ped transform (a66-02): rows right +0x40, forward +0x50, up +0x60; position packed at +0x70.
const PED_FORWARD: usize = 0x50;
const PED_POSITION: usize = 0x70;
/// Camera director frame (a66-02): rows right +0x20, forward +0x30, up +0x40; position packed at +0x50;
/// vertical field of view (degrees) +0x70, near clip +0x74, far clip +0x78.
const DIR_RIGHT: usize = 0x20;
const DIR_FORWARD: usize = 0x30;
const DIR_UP: usize = 0x40;
const DIR_POSITION: usize = 0x50;
const DIR_FOV: usize = 0x70;
const DIR_NEAR: usize = 0x74;
const DIR_FAR: usize = 0x78;

/// The title draws 16:9 (larp letterboxes other window shapes).
const ASPECT: f32 = 16.0 / 9.0;

/// Below these horizontal speeds (m/s) the move mode is idle / walk / run; above, sprint.
const IDLE_BELOW: f32 = 0.3;
const WALK_BELOW: f32 = 2.5;
const RUN_BELOW: f32 = 5.5;

#[derive(Default)]
pub struct RealGame {
    last: Cell<Option<([f64; 3], Instant)>>,
    vel: Cell<[f32; 3]>,
    /// A68: borrowing peds is allowed (`puppets` switch). Off: the puppet calls do nothing.
    puppets_on: bool,
    puppets: std::collections::BTreeMap<u32, Borrowed>,
    next_puppet: u32,
    /// Borrowed peds the game removed under us (re-borrowed).
    pub puppets_lost: u64,
}

impl RealGame {
    pub fn new() -> Self {
        Self::default()
    }

    /// With the A68 puppet switch on: the puppet calls borrow and drive ambient peds (game-memory writes).
    pub fn with_puppets(on: bool) -> Self {
        Self {
            puppets_on: on,
            ..Self::default()
        }
    }

    /// One line per puppet, for the log and the status file.
    pub fn puppet_report(&self) -> Vec<String> {
        self.puppets
            .iter()
            .flat_map(|(id, b)| {
                [
                    format!("puppet {id} {}", b.report()),
                    format!("puppet {id} {}", b.cost_report()),
                ]
            })
            .collect()
    }

    /// (writes, put-back %) of each puppet.
    pub fn puppet_stats(&self) -> Vec<(u32, u64, f64)> {
        self.puppets
            .iter()
            .map(|(id, b)| (*id, b.writes, b.putback_pct()))
            .collect()
    }

    fn borrow_one(&self) -> Option<Borrowed> {
        let base = mem::base();
        let pool = Pool::get(base)?;
        let player = self.player()?;
        let taken: Vec<usize> = self.puppets.values().map(|b| b.ped).collect();
        let (slot, ped) = nearest_free(base, &pool, player, ped_position(player), &taken)?;
        Some(Borrowed::new(slot, ped))
    }

    fn player(&self) -> Option<usize> {
        mem::global_ptr(LOCAL_PLAYER)
    }

    fn flags_clear() -> bool {
        [UI_FRONTEND_ACTIVE, USER_PAUSE, MENU_PAUSE, SYS_PAUSE]
            .iter()
            .all(|&rva| mem::global::<u8>(rva) == Some(0))
    }

    /// The camera that renders the frame, unless it isn't the gameplay one (cutscene).
    fn gameplay_camera_dominant() -> bool {
        match (
            mem::global_ptr(CAM_DOMINANT_DIRECTOR),
            mem::global_ptr(CAM_GAMEPLAY_DIRECTOR),
        ) {
            (Some(d), Some(g)) => d == g,
            _ => false,
        }
    }

    /// Engine time in ms (a counter of the title's own; stops while paused).
    pub fn engine_ms() -> Option<u32> {
        mem::global::<u32>(ENGINE_TIME_MS)
    }

    /// Heading in radians: 0 = facing +Y (north), counter-clockwise positive (the game's convention).
    fn heading_of(forward: [f32; 3]) -> f32 {
        (-forward[0]).atan2(forward[1])
    }

    fn move_mode_of(speed: f32) -> MoveMode {
        if speed < IDLE_BELOW {
            MoveMode::Idle
        } else if speed < WALK_BELOW {
            MoveMode::Walk
        } else if speed < RUN_BELOW {
            MoveMode::Run
        } else {
            MoveMode::Sprint
        }
    }

    /// Velocity from successive positions (smoothed), until a stored velocity field is found (A66 notes).
    fn track_velocity(&self, pos: [f64; 3]) -> [f32; 3] {
        let now = Instant::now();
        if let Some((p, t)) = self.last.get() {
            let dt = now.duration_since(t).as_secs_f64();
            if dt > 0.004 {
                let d = [
                    (pos[0] - p[0]) / dt,
                    (pos[1] - p[1]) / dt,
                    (pos[2] - p[2]) / dt,
                ];
                // A jump of more than 100 m/s is a teleport or respawn, not motion.
                let v = if d.iter().any(|c| c.abs() > 100.0) {
                    [0.0; 3]
                } else {
                    let old = self.vel.get();
                    let a = (dt / 0.1).min(1.0) as f32; // ~100 ms smoothing
                    [
                        old[0] + a * (d[0] as f32 - old[0]),
                        old[1] + a * (d[1] as f32 - old[1]),
                        old[2] + a * (d[2] as f32 - old[2]),
                    ]
                };
                self.vel.set(v);
                self.last.set(Some((pos, now)));
            }
        } else {
            self.last.set(Some((pos, now)));
        }
        self.vel.get()
    }
}

/// Row-major, row-vector (Direct3D) view-projection, camera-relative, from the camera's world axes.
pub fn view_proj(
    right: [f32; 3],
    forward: [f32; 3],
    up: [f32; 3],
    fov_deg: f32,
    near: f32,
    far: f32,
    aspect: f32,
) -> [[f32; 4]; 4] {
    let ys = 1.0 / (fov_deg.to_radians() * 0.5).tan();
    let xs = ys / aspect;
    let zf = far / (far - near);
    // view: columns are the camera axes (x right, y up, z forward; left-handed).
    let v = [
        [right[0], up[0], forward[0], 0.0],
        [right[1], up[1], forward[1], 0.0],
        [right[2], up[2], forward[2], 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ];
    let p = [
        [xs, 0.0, 0.0, 0.0],
        [0.0, ys, 0.0, 0.0],
        [0.0, 0.0, zf, 1.0],
        [0.0, 0.0, -near * zf, 0.0],
    ];
    let mut m = [[0.0f32; 4]; 4];
    for (i, row) in m.iter_mut().enumerate() {
        for (j, out) in row.iter_mut().enumerate() {
            *out = (0..4).map(|k| v[i][k] * p[k][j]).sum();
        }
    }
    m
}

/// A96: the gameplay camera has been dominant since the last load or pause.
static SEEN_GAMEPLAY_CAMERA: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

impl GameApi for RealGame {
    fn in_world(&self) -> bool {
        // A96: the gameplay camera has to be dominant to *enter* the world (loading art and the save's
        // load-in flyover stay out), but once it has been, another camera alone no longer takes us out:
        // the idle camera of a standing player, a parked-car camera or the death camera made the client
        // stop sending and drop the other players' bodies (two-game session c93-09: a drawn pistol
        // reached the other game 5 s late, with the next movement). A pause, a load or a lost ped
        // still does, and resets this.
        use std::sync::atomic::Ordering::Relaxed;
        if self.player().is_none() || !Self::flags_clear() {
            SEEN_GAMEPLAY_CAMERA.store(false, Relaxed);
            return false;
        }
        if Self::gameplay_camera_dominant() {
            SEEN_GAMEPLAY_CAMERA.store(true, Relaxed);
            return true;
        }
        SEEN_GAMEPLAY_CAMERA.load(Relaxed) && !super::IN_WORLD_STRICT.load(Relaxed)
    }

    fn local_state(&self) -> Option<PlayerState> {
        let ped = self.player()?;
        // SAFETY: a ptr_ok ped; the transform is at the start of the object.
        let (pos, fwd) = unsafe {
            (
                mem::packed_position(ped + PED_POSITION),
                mem::vec3(ped + PED_FORWARD),
            )
        };
        // A ped not placed yet sits at the origin (b92-01 sent (0, 0, 1) on its first frame in the world).
        if (pos[0].abs() < 1.0 && pos[1].abs() < 1.0) || !fwd.iter().all(|c| c.is_finite()) {
            return None;
        }
        let vel = self.track_velocity(pos);
        let mut s = PlayerState {
            pos,
            heading: Self::heading_of(fwd),
            vel,
            move_mode: Self::move_mode_of(vel[0].hypot(vel[1])),
            ..Default::default()
        };
        s.set(revived_proto::flags::PAUSED, !Self::flags_clear());
        s.model = super::LOCAL_MODEL.load(std::sync::atomic::Ordering::Relaxed) as u32;
        let w = super::LOCAL_WEAPON.load(std::sync::atomic::Ordering::Relaxed);
        if w >> 63 != 0 {
            s.weapon = w as u32;
            s.set(revived_proto::flags::AIMING, w >> 32 & 1 != 0);
            // A105: while aiming, the heading is the camera's yaw and the (otherwise unused) armor byte its pitch.
            let aim = super::LOCAL_AIM.load(std::sync::atomic::Ordering::Relaxed);
            if w >> 32 & 1 != 0 && aim >> 63 != 0 {
                s.heading = f32::from_bits((aim >> 16) as u32);
                s.armor = (aim & 0xff) as u8;
            }
            s.set(revived_proto::flags::JUMPING, w >> 33 & 1 != 0);
            s.set(super::FLAG_CLIMBING, w >> 34 & 1 != 0);
            s.set(super::FLAG_CROUCHING, w >> 35 & 1 != 0);
        }
        let life = super::LOCAL_LIFE.load(std::sync::atomic::Ordering::Relaxed);
        if life & super::LIFE_VALID != 0 {
            s.health = (life & 0xff) as u8;
            s.set(revived_proto::flags::DEAD, life & super::LIFE_DEAD != 0);
        }
        // A70: the car moves with the player, so the player's velocity is the car's (smooth following).
        s.set_vehicle(
            super::vehicle::vehicle_state(mem::base(), ped).map(|mut v| {
                v.vel = vel;
                v
            }),
        );
        Some(s)
    }

    fn camera(&self) -> Option<Camera> {
        live_camera()
    }

    fn map_to_screen(&self, _world: [f64; 3]) -> Option<[f32; 2]> {
        None // A67
    }

    fn puppet_create(&mut self, _model: u32) -> Option<PuppetId> {
        if !self.puppets_on {
            return None;
        }
        let b = self.borrow_one()?;
        self.next_puppet += 1;
        self.puppets.insert(self.next_puppet, b);
        Some(PuppetId(self.next_puppet))
    }

    fn puppet_apply(&mut self, id: PuppetId, state: &PlayerState, _dt: f32) {
        if !self.puppets_on || !self.puppets.contains_key(&id.0) {
            return;
        }
        let Some(pool) = Pool::get(mem::base()) else {
            return;
        };
        if !self.puppets[&id.0].alive(&pool) {
            // The game removed the ped: borrow another one under the same id.
            self.puppets_lost += 1;
            super::puppet::unpublish(self.puppets[&id.0].ped);
            match self.borrow_one() {
                Some(b) => {
                    self.puppets.insert(id.0, b);
                }
                None => return,
            }
        }
        if let Some(b) = self.puppets.get_mut(&id.0) {
            b.drive_with_copies(mem::base(), state.pos, state.heading);
        }
    }

    fn puppet_remove(&mut self, id: PuppetId) {
        // Handing the ped back = no longer writing it; the game carries on with it from where it is.
        if let Some(b) = self.puppets.remove(&id.0) {
            super::puppet::unpublish(b.ped);
        }
    }

    fn set_world(&mut self, _clock_minutes: Option<u32>, _weather: Option<u32>) {}

    /// B125: the saved place from the account, put back with the engine's own setters (the ones
    /// the menu's teleport uses: they move every copy the game keeps of the entity). Windows
    /// only; elsewhere there is no game to move.
    fn teleport(&mut self, pos: [f64; 3]) {
        #[cfg(windows)]
        if let Some(ped) = self.player() {
            let at = viper_rt::math::Vec3::new(pos[0] as f32, pos[1] as f32, pos[2] as f32);
            // SAFETY: a live local ped; the engine setters validate the entity themselves.
            unsafe {
                match viper_rt::engine::ped_vehicle(ped) {
                    // In a car the car carries the player: move it, and the seat follows.
                    Some(veh) => {
                        let _ = viper_rt::engine::set_entity_position(veh, at, true);
                    }
                    None => viper_rt::engine::set_ped_position(ped, at, true),
                }
            };
        }
        #[cfg(not(windows))]
        let _ = pos;
    }

    /// A80: who hosts ambient sync; when it's someone else, the dedicated world suppresses our own population.
    #[cfg(windows)]
    fn ambient_host(&mut self, host: u8, is_me: bool) {
        super::dedicated::set_ambient_host(host, is_me);
    }

    /// A80 receiver: queue the host's entities for the game tick.
    #[cfg(windows)]
    fn ambient_apply(&mut self, _server_time_us: u64, entities: &[super::AmbientEntity]) {
        super::dedicated::ambient_apply(entities);
    }

    /// A80 host side: the dedicated world's scan (our own bodies and cars left out).
    #[cfg(windows)]
    fn ambient_report(&mut self) -> Vec<super::AmbientEntity> {
        super::dedicated::ambient_report(crate::core::session::MAX_AMBIENT_REPORT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Numbers from runner job a66-02 (record at 123.8 s): camera frame and player position; the player's head
    /// projects top-left, as in that job's last screenshot.
    #[test]
    fn projects_like_the_screenshot() {
        let m = view_proj(
            [0.999, 0.043, 0.0],
            [-0.041, 0.956, -0.291],
            [-0.013, 0.291, 0.957],
            49.5503,
            0.05,
            800.0,
            ASPECT,
        );
        let cam = Camera {
            pos: [-2354.494, -5523.774, 7.734],
            view_proj: m,
        };
        let head = cam.project([-2354.93, -5522.94, 7.92]).expect("in front");
        assert!(head[0] > 0.1 && head[0] < 0.25, "{head:?}");
        let centre = cam
            .project([
                -2354.494 - 0.041 * 10.0,
                -5523.774 + 0.956 * 10.0,
                7.734 - 0.291 * 10.0,
            ])
            .unwrap();
        assert!(
            (centre[0] - 0.5).abs() < 0.01 && (centre[1] - 0.5).abs() < 0.01,
            "{centre:?}"
        );
        assert!(
            cam.project([-2354.494 + 0.041 * 10.0, -5523.774 - 0.956 * 10.0, 7.734])
                .is_none(),
            "behind"
        );
    }

    #[test]
    fn heading_convention() {
        assert!(RealGame::heading_of([0.0, 1.0, 0.0]).abs() < 1e-6); // north
        assert!(
            (RealGame::heading_of([-1.0, 0.0, 0.0]) - std::f32::consts::FRAC_PI_2).abs() < 1e-6
        ); // west = +90°
    }

    #[test]
    fn move_modes() {
        assert_eq!(RealGame::move_mode_of(0.1), MoveMode::Idle);
        assert_eq!(RealGame::move_mode_of(1.5), MoveMode::Walk);
        assert_eq!(RealGame::move_mode_of(4.0), MoveMode::Run);
        assert_eq!(RealGame::move_mode_of(7.0), MoveMode::Sprint);
    }
}

/// The dominant camera director's frame right now; callable from the game-frame tick (A74 tags).
/// A105: where the camera is and which way it looks (unit vector), for aim and shot directions.
pub fn live_camera_aim() -> Option<([f64; 3], [f32; 3])> {
    let d = mem::global_ptr(CAM_DOMINANT_DIRECTOR)?;
    // SAFETY: a ptr_ok director; its frame lies in its first 0x80 bytes.
    let (f, pos) = unsafe {
        (
            mem::vec3(d + DIR_FORWARD),
            mem::packed_position(d + DIR_POSITION),
        )
    };
    let len = (f[0] * f[0] + f[1] * f[1] + f[2] * f[2]).sqrt();
    if !(0.5..=1.5).contains(&len) {
        return None;
    }
    Some((pos, [f[0] / len, f[1] / len, f[2] / len]))
}

pub fn live_camera() -> Option<Camera> {
    let d = mem::global_ptr(CAM_DOMINANT_DIRECTOR)?;
    // SAFETY: a ptr_ok director; its frame lies in its first 0x80 bytes.
    let (r, f, u, pos, fov, near, far) = unsafe {
        (
            mem::vec3(d + DIR_RIGHT),
            mem::vec3(d + DIR_FORWARD),
            mem::vec3(d + DIR_UP),
            mem::packed_position(d + DIR_POSITION),
            mem::read::<f32>(d + DIR_FOV),
            mem::read::<f32>(d + DIR_NEAR),
            mem::read::<f32>(d + DIR_FAR),
        )
    };
    if !(1.0..=170.0).contains(&fov) || !(near > 0.0 && far > near) {
        return None;
    }
    Some(Camera {
        pos,
        view_proj: view_proj(r, f, u, fov, near, far, ASPECT),
    })
}
