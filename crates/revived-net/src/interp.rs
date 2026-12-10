//! Interpolation buffer for one remote player (blueprint §6 "Smoothing").
//!
//! Remote players are drawn `delay` behind the server clock, between the two snapshots around that
//! time. Past the newest snapshot they extrapolate along their velocity for up to
//! `max_extrapolation`, then freeze.

use std::collections::VecDeque;

use revived_proto::{PlayerState, VehicleState};

pub const DEFAULT_DELAY_US: u64 = 100_000;
pub const DEFAULT_MAX_EXTRAPOLATION_US: u64 = 250_000;
const CAPACITY: usize = 32;

/// Where a sample came from, for logs and for dimming a tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleKind {
    /// Between two snapshots.
    Interpolated,
    /// Before the oldest snapshot we hold (just joined): the oldest one as is.
    Oldest,
    /// Past the newest snapshot, moving along its velocity.
    Extrapolated,
    /// Past the newest snapshot by more than the extrapolation limit: held still.
    Frozen,
}

pub struct InterpBuffer {
    snaps: VecDeque<(u64, PlayerState)>,
    pub delay_us: u64,
    pub max_extrapolation_us: u64,
}

impl Default for InterpBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl InterpBuffer {
    pub fn new() -> Self {
        Self {
            snaps: VecDeque::with_capacity(CAPACITY),
            delay_us: DEFAULT_DELAY_US,
            max_extrapolation_us: DEFAULT_MAX_EXTRAPOLATION_US,
        }
    }

    pub fn len(&self) -> usize {
        self.snaps.len()
    }

    pub fn is_empty(&self) -> bool {
        self.snaps.is_empty()
    }

    /// Server time of the newest snapshot held.
    pub fn newest_time(&self) -> Option<u64> {
        self.snaps.back().map(|(t, _)| *t)
    }

    /// Adds a snapshot taken at server time `t_us` (Snapshot time − age). Out-of-order snapshots
    /// are slotted in; a duplicate time, or one older than everything held when full, is dropped.
    pub fn push(&mut self, t_us: u64, state: PlayerState) {
        let i = self.snaps.partition_point(|(t, _)| *t < t_us);
        if self.snaps.get(i).is_some_and(|(t, _)| *t == t_us) {
            return;
        }
        if self.snaps.len() == CAPACITY {
            if i == 0 {
                return;
            }
            self.snaps.pop_front();
            self.snaps.insert(i - 1, (t_us, state));
        } else {
            self.snaps.insert(i, (t_us, state));
        }
    }

    /// The state to draw at `server_now_us` (the synced server clock now).
    /// Also drops snapshots no longer needed.
    pub fn sample(&mut self, server_now_us: u64) -> Option<(PlayerState, SampleKind)> {
        let t = server_now_us.saturating_sub(self.delay_us);
        // Keep exactly one snapshot at or before t.
        while self.snaps.len() >= 2 && self.snaps[1].0 <= t {
            self.snaps.pop_front();
        }
        let (t0, s0) = *self.snaps.front()?;
        if t < t0 {
            return Some((s0, SampleKind::Oldest));
        }
        if let Some(&(t1, s1)) = self.snaps.get(1) {
            let a = (t - t0) as f64 / (t1 - t0) as f64;
            return Some((lerp_state(&s0, &s1, a), SampleKind::Interpolated));
        }
        let dt = t - t0;
        if dt > self.max_extrapolation_us {
            return Some((extrapolate(&s0, self.max_extrapolation_us), SampleKind::Frozen));
        }
        Some((extrapolate(&s0, dt), SampleKind::Extrapolated))
    }
}

fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

fn lerp3_f64(a: [f64; 3], b: [f64; 3], t: f64) -> [f64; 3] {
    [lerp(a[0], b[0], t), lerp(a[1], b[1], t), lerp(a[2], b[2], t)]
}

fn lerp3_f32(a: [f32; 3], b: [f32; 3], t: f64) -> [f32; 3] {
    let t = t as f32;
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t]
}

/// Heading the short way round, result in (-π, π].
fn lerp_angle(a: f32, b: f32, t: f64) -> f32 {
    use std::f32::consts::{PI, TAU};
    let mut d = (b - a) % TAU;
    if d > PI {
        d -= TAU;
    } else if d < -PI {
        d += TAU;
    }
    let mut r = (a + d * t as f32) % TAU;
    if r > PI {
        r -= TAU;
    } else if r <= -PI {
        r += TAU;
    }
    r
}

/// Normalised lerp, flipping `b` onto `a`'s hemisphere.
fn nlerp_quat(a: [f32; 4], b: [f32; 4], t: f64) -> [f32; 4] {
    let dot: f32 = (0..4).map(|i| a[i] * b[i]).sum();
    let sign = if dot < 0.0 { -1.0 } else { 1.0 };
    let t = t as f32;
    let mut q = [0.0f32; 4];
    for i in 0..4 {
        q[i] = a[i] + (b[i] * sign - a[i]) * t;
    }
    let n = q.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n < 1e-6 {
        return a;
    }
    q.map(|x| x / n)
}

/// Continuous fields blend; discrete ones (flags, model, move mode, ...) come from the older
/// snapshot until the newer one is reached. A vehicle part blends only if both sides have one.
fn lerp_state(a: &PlayerState, b: &PlayerState, t: f64) -> PlayerState {
    // A respawn starts a new trajectory. Keep the last corpse state until its
    // replacement reaches the render clock, even if the spawn is across town.
    if a.has(revived_proto::flags::DEAD) && !b.has(revived_proto::flags::DEAD) {
        return *a;
    }
    let mut s = *a;
    s.pos = lerp3_f64(a.pos, b.pos, t);
    s.heading = lerp_angle(a.heading, b.heading, t);
    s.vel = lerp3_f32(a.vel, b.vel, t);
    // B117: the aim direction blends only if both sides have one (yaw the short way).
    if let (Some([ya, pa]), Some([yb, pb])) = (a.aim, b.aim) {
        s.aim = Some([lerp_angle(ya, yb, t), pa + (pb - pa) * t as f32]);
    }
    if let (Some(va), Some(vb)) = (&a.vehicle, &b.vehicle) {
        s.vehicle = Some(VehicleState {
            pos: lerp3_f64(va.pos, vb.pos, t),
            rot: nlerp_quat(va.rot, vb.rot, t),
            vel: lerp3_f32(va.vel, vb.vel, t),
            angvel: lerp3_f32(va.angvel, vb.angvel, t),
            steer: va.steer + (vb.steer - va.steer) * t as f32,
            ..*va
        });
    }
    s
}

/// Extends a snapshot forward in time while newer ones are late: positions move by velocity and, for
/// a vehicle, the heading turns by its yaw rate. This is what keeps a car gliding and turning through
/// a short packet gap instead of freezing in place, then snapping when the next snapshot lands.
fn extrapolate(s: &PlayerState, dt_us: u64) -> PlayerState {
    let dt = dt_us as f64 / 1e6;
    let mut out = *s;
    for i in 0..3 {
        out.pos[i] += s.vel[i] as f64 * dt;
    }
    if let Some(v) = out.vehicle.as_mut() {
        for i in 0..3 {
            v.pos[i] += v.vel[i] as f64 * dt;
        }
        // Turn the body by its yaw rate. `angvel` is the world-space angular velocity (rad/s), so the
        // extra rotation is about world +Z; that is a *pre*-multiply of the orientation: `delta * q`.
        // For a yaw θ the delta quaternion is (0, 0, sin θ/2, cos θ/2); expanding delta*q in the
        // (x, y, z, w) layout gives the components below. Only the yaw (z) rate is applied: a car does
        // not meaningfully roll/pitch in free roam, and roll/pitch from a single snapshot would drift.
        let yaw_dt = v.angvel[2] * dt as f32;
        if yaw_dt.abs() > 1e-6 {
            let q = v.rot;
            let half = yaw_dt * 0.5;
            let cz = half.cos();
            let sz = half.sin();
            v.rot = [
                cz * q[0] - sz * q[1],
                cz * q[1] + sz * q[0],
                cz * q[2] + sz * q[3],
                cz * q[3] - sz * q[2],
            ];
            // Renormalise: repeated extrapolation would otherwise let rounding grow the quaternion.
            let n = (v.rot[0] * v.rot[0] + v.rot[1] * v.rot[1] + v.rot[2] * v.rot[2] + v.rot[3] * v.rot[3]).sqrt();
            if n > 1e-6 {
                v.rot[0] /= n;
                v.rot[1] /= n;
                v.rot[2] /= n;
                v.rot[3] /= n;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: f64, vx: f32) -> PlayerState {
        PlayerState { pos: [x, 0.0, 0.0], vel: [vx, 0.0, 0.0], ..Default::default() }
    }

    #[test]
    fn interpolates_between_snapshots_100ms_behind() {
        let mut b = InterpBuffer::new();
        b.push(1_000_000, at(0.0, 10.0));
        b.push(1_050_000, at(0.5, 10.0));
        b.push(1_100_000, at(1.0, 10.0));
        let (s, k) = b.sample(1_125_000).unwrap(); // render time 1.025 s
        assert_eq!(k, SampleKind::Interpolated);
        assert!((s.pos[0] - 0.25).abs() < 1e-9);
        let (s, _) = b.sample(1_175_000).unwrap();
        assert!((s.pos[0] - 0.75).abs() < 1e-9);
        assert_eq!(b.len(), 2, "the oldest is dropped once passed");
    }

    #[test]
    fn extrapolates_then_freezes() {
        let mut b = InterpBuffer::new();
        b.push(1_000_000, at(0.0, 10.0));
        let (s, k) = b.sample(1_200_000).unwrap(); // 100 ms past the only snapshot
        assert_eq!(k, SampleKind::Extrapolated);
        assert!((s.pos[0] - 1.0).abs() < 1e-9);
        let (s, k) = b.sample(2_000_000).unwrap();
        assert_eq!(k, SampleKind::Frozen);
        assert!((s.pos[0] - 2.5).abs() < 1e-9, "capped at 250 ms of motion");
        let (_, k) = b.sample(900_000).unwrap();
        assert_eq!(k, SampleKind::Oldest);
    }

    #[test]
    fn out_of_order_and_duplicates() {
        let mut b = InterpBuffer::new();
        b.push(1_100_000, at(1.0, 0.0));
        b.push(1_000_000, at(0.0, 0.0));
        b.push(1_050_000, at(0.5, 0.0));
        b.push(1_050_000, at(99.0, 0.0));
        assert_eq!(b.len(), 3);
        let (s, _) = b.sample(1_175_000).unwrap();
        assert!((s.pos[0] - 0.75).abs() < 1e-9);
    }

    #[test]
    fn capacity_keeps_the_newest() {
        let mut b = InterpBuffer::new();
        for i in 0..100u64 {
            b.push(i * 1000, at(i as f64, 0.0));
        }
        assert_eq!(b.len(), CAPACITY);
        b.push(0, at(-1.0, 0.0)); // older than all held: dropped
        assert_eq!(b.newest_time(), Some(99_000));
        assert_eq!(b.len(), CAPACITY);
    }

    #[test]
    fn heading_takes_the_short_way() {
        let a = 3.0f32;
        let b = -3.0f32; // 0.28 rad apart across ±π
        let mid = lerp_angle(a, b, 0.5);
        assert!((mid.abs() - std::f32::consts::PI).abs() < 1e-5, "mid = {mid}");
        assert!((lerp_angle(0.1, 0.3, 0.5) - 0.2).abs() < 1e-6);
    }

    #[test]
    fn distant_respawn_starts_at_the_first_live_snapshot() {
        let mut buffer = InterpBuffer::new();
        let mut corpse = at(0.0, 0.0);
        corpse.set(revived_proto::flags::DEAD, true);
        let respawn = at(1000.0, 0.0);
        buffer.push(1_000_000, corpse);
        buffer.push(1_050_000, respawn);
        let delay = buffer.delay_us;
        let (before, _) = buffer.sample(1_025_000 + delay).unwrap();
        assert!(before.has(revived_proto::flags::DEAD));
        assert_eq!(before.pos, corpse.pos);
        let (after, _) = buffer.sample(1_050_000 + delay).unwrap();
        assert!(!after.has(revived_proto::flags::DEAD));
        assert_eq!(after.pos, respawn.pos);
    }

    #[test]
    fn vehicle_rotation_stays_unit_length() {
        let va = VehicleState { rot: [0.0, 0.0, 0.0, 1.0], ..Default::default() };
        let vb = VehicleState { rot: [0.0, 0.0, -std::f32::consts::FRAC_1_SQRT_2, -std::f32::consts::FRAC_1_SQRT_2], ..Default::default() };
        let mut a = PlayerState::default();
        a.set_vehicle(Some(va));
        let mut b2 = PlayerState::default();
        b2.set_vehicle(Some(vb));
        let s = lerp_state(&a, &b2, 0.5);
        let q = s.vehicle.unwrap().rot;
        let n: f32 = q.iter().map(|x| x * x).sum();
        assert!((n - 1.0).abs() < 1e-5);
        assert!(q[3] > 0.0, "took the short way (hemisphere flip)");
    }

    #[test]
    fn extrapolating_turns_a_car_by_its_yaw_rate() {
        // Start upright (identity orientation) with a 90°/s yaw rate; one second later it has turned a
        // quarter turn about world +Z. That is the quaternion (0, 0, sin 45°, cos 45°) — a positive
        // (left-hand) yaw, and the z/w-only result proves the rotation stayed about the yaw axis.
        let mut s = PlayerState::default();
        s.set_vehicle(Some(VehicleState { rot: [0.0, 0.0, 0.0, 1.0], angvel: [0.0, 0.0, std::f32::consts::FRAC_PI_2], ..Default::default() }));
        let out = extrapolate(&s, 1_000_000);
        let q = out.vehicle.unwrap().rot;
        let h = 0.5 * std::f32::consts::FRAC_PI_2;
        // Short way, half of a 90° turn.
        assert!((q[0]).abs() < 1e-6 && (q[1]).abs() < 1e-6, "yaw only touches z,w: {q:?}");
        assert!((q[2] - h.sin()).abs() < 1e-5 && (q[3] - h.cos()).abs() < 1e-5, "left yaw of 90°: {q:?}");
    }

    #[test]
    fn extrapolating_keeps_a_car_moving_and_its_yaw_steady() {
        // A car doing 20 m/s along +X with no yaw rate keeps its heading and gains 2 m in 0.1 s.
        let mut s = PlayerState::default();
        s.set_vehicle(Some(VehicleState { pos: [0.0, 0.0, 0.0], vel: [20.0, 0.0, 0.0], rot: [0.0, 0.0, 0.0, 1.0], ..Default::default() }));
        let out = extrapolate(&s, 100_000);
        let v = out.vehicle.unwrap();
        assert!((v.pos[0] - 2.0).abs() < 1e-4, "moved along +X: {}", v.pos[0]);
        assert!((v.rot[3] - 1.0).abs() < 1e-6 && v.rot[2].abs() < 1e-6, "heading unchanged: {:?}", v.rot);
    }

    #[test]
    fn aim_blends_the_short_way_only_when_both_have_it() {
        let a = PlayerState { aim: Some([3.0, 0.0]), ..Default::default() };
        let b = PlayerState { aim: Some([-3.0, 0.4]), ..Default::default() };
        let m = lerp_state(&a, &b, 0.5).aim.unwrap();
        assert!((m[0].abs() - std::f32::consts::PI).abs() < 0.01, "through ±π, not 0: {m:?}");
        assert!((m[1] - 0.2).abs() < 1e-6);
        let none = PlayerState::default();
        assert_eq!(lerp_state(&a, &none, 0.5).aim, a.aim, "from the older one");
    }
}
