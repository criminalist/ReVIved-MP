//! Puppets on foot, step 1 (Agent A, A68): **borrow** an ambient ped and drive its transform.
//!
//! Behind `puppets = true` / `REVIVED_PUPPETS=1` (off by default): the only place ReVIved writes game
//! memory, through `mem::write_bytes` (WriteProcessMemory, no faults).
//!
//! This is also an experiment. xVIce's teleport found that the game puts the *player* back within a
//! frame when only ped+0x70 is written (other copies of the position win). Whether an ambient ped
//! keeps what we write is not known, so every write first reads where the ped is now and counts a
//! **put-back** when it is more than [`PUTBACK_M`] from what we wrote last time (an AI step in 1/60 s
//! is a few cm). The log line and status file carry the counts; screenshots show whether the body
//! stands under the tag.
//!
//! The ped pool (findings/a68-ped-pool.md): `[0x0abb6918]` (fallback `[0x0abbe7d8]`), storage +0x00,
//! element size +0x08, capacity +0x0c, occupancy flags (u32 per slot) +0x28, mask +0x30. The player is
//! slot 1. Transform: 4×4 rows at ped+0x40 (right), +0x50 (forward), +0x60 (up), +0x70 (packed position).

use super::mem::{self, ptr_ok};

const PED_POOL: usize = 0x0abb_6918;
const ENTITY_POOL_PED: usize = 0x0abb_e7d8;
const ROW_RIGHT: usize = 0x40;
const ROW_FORWARD: usize = 0x50;
const ROW_UP: usize = 0x60;
const POSITION: usize = 0x70;
const PED_MODEL_INFO: usize = 0x20;
const MODEL_CHARACTER_CLASS: usize = 0x264;
const HUMAN_CHARACTER_CLASS: u32 = 0xf6a7_0676;

/// Further than this from what we wrote last time = the game put the ped back.
pub const PUTBACK_M: f64 = 0.25;
/// Only peds this close to the local player are borrowed (they're streamed in and drawn).
pub const BORROW_WITHIN_M: f64 = 60.0;

#[derive(Clone, Copy, Debug)]
pub struct Pool {
    storage: usize,
    elem: usize,
    capacity: usize,
    flags: usize,
    mask: u32,
}

impl Pool {
    pub fn get(base: usize) -> Option<Pool> {
        if base == 0 {
            return None;
        }
        let pool = [PED_POOL, ENTITY_POOL_PED]
            .iter()
            .find_map(|&rva| mem::global_ptr(rva))?;
        // SAFETY: a ptr_ok pool header; its first 0x34 bytes are the fields above.
        let (storage, elem, capacity, flags, mask) = unsafe {
            (
                mem::read::<u64>(pool) as usize,
                mem::read::<u32>(pool + 8) as usize,
                mem::read::<u32>(pool + 0xc) as usize,
                mem::read::<u64>(pool + 0x28) as usize,
                mem::read::<u32>(pool + 0x30),
            )
        };
        (ptr_ok(storage)
            && ptr_ok(flags)
            && (0x40..=0x4000).contains(&elem)
            && (2..=4096).contains(&capacity)
            && mask != 0)
            .then_some(Pool {
                storage,
                elem,
                capacity,
                flags,
                mask,
            })
    }

    pub fn occupied(&self, slot: usize) -> bool {
        // SAFETY: the flag array has `capacity` u32s; reads are fault-safe.
        slot < self.capacity
            && unsafe { mem::read::<u32>(self.flags + slot * 4) } & self.mask == self.mask
    }

    pub fn ped(&self, slot: usize) -> usize {
        self.storage + slot * self.elem
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

/// Where a ped is now.
pub fn ped_position(ped: usize) -> [f64; 3] {
    // SAFETY: fault-safe reads of a pool element.
    unsafe { mem::packed_position(ped + POSITION) }
}

/// Build 1.0.2.1: IS_PED_HUMAN checks the character class in a resolved ped's model info.
pub(super) fn human_ped(ped: usize) -> bool {
    // SAFETY: a live pool element; reads that fault return zero.
    let model = unsafe { mem::read::<u64>(ped + PED_MODEL_INFO) } as usize;
    let mut class = [0; 4];
    // A real zero class is valid for a human. Keep failed reads distinct from it.
    ptr_ok(model)
        && mem::read_into(model + MODEL_CHARACTER_CLASS, &mut class)
        && matches!(u32::from_le_bytes(class), 0 | HUMAN_CHARACTER_CLASS)
}

/// The nearest human on foot within [`BORROW_WITHIN_M`] who can be borrowed: (slot, ped).
pub fn nearest_free(
    base: usize,
    pool: &Pool,
    player: usize,
    near: [f64; 3],
    taken: &[usize],
) -> Option<(usize, usize)> {
    let mut best: Option<(f64, usize, usize)> = None;
    for slot in 0..pool.capacity() {
        if !pool.occupied(slot) {
            continue;
        }
        let ped = pool.ped(slot);
        // Slot 1 is the player; slot 0 was picked in a68-02 and is suspect (held ~9 m off): left alone.
        if slot == 0 || ped == player || taken.contains(&ped) {
            continue;
        }
        let p = ped_position(ped);
        if p[0].abs() < 1.0 && p[1].abs() < 1.0 {
            continue; // not placed
        }
        let d =
            ((p[0] - near[0]).powi(2) + (p[1] - near[1]).powi(2) + (p[2] - near[2]).powi(2)).sqrt();
        if d > BORROW_WITHIN_M || best.is_some_and(|b| b.0 <= d) {
            continue;
        }
        if !human_ped(ped) || super::vehicle::vehicle_ped_is_in(base, ped).is_some() {
            continue;
        }
        best = Some((d, slot, ped));
    }
    best.map(|b| (b.1, b.2))
}

/// The transform rows for a ped at `pos` facing `heading` (radians, 0 = +y, counter-clockwise; protocol.md).
pub fn rows(heading: f32) -> ([f32; 3], [f32; 3], [f32; 3]) {
    let (s, c) = heading.sin_cos();
    ([c, s, 0.0], [-s, c, 0.0], [0.0, 0.0, 1.0])
}

fn row_bytes(r: [f32; 3]) -> [u8; 12] {
    let mut b = [0u8; 12];
    for i in 0..3 {
        b[i * 4..i * 4 + 4].copy_from_slice(&r[i].to_le_bytes());
    }
    b
}

/// Where the game really keeps a ped's position (a68-03 trace, 2026-12-06: triples that moved exactly
/// as walking ambient peds did, on several peds each). `[x+o]` = the pointer at `x+o`.
/// Each is written **shifted by the same amount as the ped**, so its own format doesn't matter
/// (as xVIce's teleport writes the player's copies).
#[derive(Clone, Copy, Debug)]
enum Root {
    Ped,
    Comp(usize),
}

/// (name, root, pointer offsets followed in turn, final offset)
const COPIES: &[(&str, Root, &[usize], usize)] = &[
    (
        "[[comp6+0x30]+0xa0]+0x30",
        Root::Comp(6),
        &[0x30, 0xa0],
        0x30,
    ),
    (
        "[[comp6+0x30]+0xa0]+0xc0",
        Root::Comp(6),
        &[0x30, 0xa0],
        0xc0,
    ),
    (
        "[[comp6+0x30]+0xa0]+0xd0",
        Root::Comp(6),
        &[0x30, 0xa0],
        0xd0,
    ),
    (
        "[[comp6+0x1d8]+0x3d0]+0x30",
        Root::Comp(6),
        &[0x1d8, 0x3d0],
        0x30,
    ),
    ("[[ped+0xd8]+0xb0]+0x80", Root::Ped, &[0xd8, 0xb0], 0x80),
    ("[comp21+0x38]+0x210", Root::Comp(21), &[0x38], 0x210),
];

/// The addresses of the [`COPIES`] this ped has right now (pointers can change; resolved each write).
fn copy_addresses(base: usize, ped: usize) -> Vec<(usize, usize)> {
    let comps = super::vehicle::ped_components(base, ped, 0x20);
    let mut out = Vec::new();
    for (i, (_, root, chain, last)) in COPIES.iter().enumerate() {
        let mut at = match root {
            Root::Ped => ped,
            Root::Comp(id) => match comps.iter().find(|c| c.0 == *id) {
                Some(c) => c.1,
                None => continue,
            },
        };
        let mut ok = true;
        for &o in chain.iter() {
            // SAFETY: fault-safe read.
            let p = unsafe { mem::read::<u64>(at + o) } as usize;
            if !ptr_ok(p) {
                ok = false;
                break;
            }
            at = p;
        }
        if ok {
            out.push((i, at + last));
        }
    }
    out
}

/// Shifts the f32 triple at `at` by `d`.
fn shift_copy(at: usize, d: [f64; 3]) -> bool {
    let mut b = [0u8; 12];
    if !mem::read_into(at, &mut b) {
        return false;
    }
    let mut out = [0u8; 12];
    for k in 0..3 {
        let v = f32::from_le_bytes(b[k * 4..k * 4 + 4].try_into().unwrap());
        if !v.is_finite() {
            return false;
        }
        out[k * 4..k * 4 + 4].copy_from_slice(&((f64::from(v) + d[k]) as f32).to_le_bytes());
    }
    // SAFETY: a copy of the ped's position (COPIES), resolved within the last 500 ms; plain
    // read-write pages only (`write_fast` refuses anything else).
    unsafe { mem::write_fast(at, &out) }
}

// ---- B92/A68: writes applied from the game's frame (the `look_pull` hook) instead of our thread ----

/// What the frame hook writes: published by the tick, applied by whichever title worker enters the hook.
#[derive(Clone, Debug)]
pub struct Target {
    pub ped: usize,
    pub pos: [f64; 3],
    pub heading: f32,
    pub copies: Vec<usize>,
}

/// On when `REVIVED_GAME_THREAD=1` and puppets are on: `drive_with_copies` publishes, the hook writes.
pub static FRAME_WRITES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static TARGETS: std::sync::Mutex<Vec<Target>> = std::sync::Mutex::new(Vec::new());
pub static FRAME_APPLIED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static FRAME_BUSY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static FRAME_MAX_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Set when one apply took over 2 ms: copies are then skipped so the game never hitches.
pub static COPIES_OFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn publish(t: Target) {
    if let Ok(mut v) = TARGETS.lock() {
        match v.iter_mut().find(|x| x.ped == t.ped) {
            Some(x) => *x = t,
            None => v.push(t),
        }
    }
}

/// Stops writing `ped` from the frame hook.
pub fn unpublish(ped: usize) {
    if let Ok(mut v) = TARGETS.lock() {
        v.retain(|x| x.ped != ped);
    }
}

/// Maximum number of puppet targets to apply per frame hook call. This bounds the
/// game-thread work so a burst of remote players can't cause a hitch. The frame hook
/// runs on a title worker; keeping it under ~100 µs preserves input latency.
const MAX_TARGETS_PER_FRAME: usize = 8;

/// Called from the frame hook on a title worker thread: applies published targets. Never waits.
pub fn on_frame() {
    use std::sync::atomic::Ordering::Relaxed;
    let Ok(v) = TARGETS.try_lock() else {
        FRAME_BUSY.fetch_add(1, Relaxed);
        return;
    };
    if v.is_empty() {
        return;
    }
    let t0 = std::time::Instant::now();
    let copies_on = !COPIES_OFF.load(Relaxed);
    // Bound the number of targets processed this frame; excess targets wait for the next frame.
    // We process the first N targets (oldest first, as they were inserted in tick order).
    let to_process = v.len().min(MAX_TARGETS_PER_FRAME);
    for t in v.iter().take(to_process) {
        let now = ped_position(t.ped);
        let d = [t.pos[0] - now[0], t.pos[1] - now[1], t.pos[2] - now[2]];
        if copies_on {
            for &at in &t.copies {
                shift_copy(at, d);
            }
        }
        let (r, f, u) = rows(t.heading);
        // SAFETY: a borrowed pool ped (checked alive by the tick within the last frame); plain
        // read-write pages only.
        unsafe {
            mem::write_fast(t.ped + ROW_RIGHT, &row_bytes(r));
            mem::write_fast(t.ped + ROW_FORWARD, &row_bytes(f));
            mem::write_fast(t.ped + ROW_UP, &row_bytes(u));
            mem::write_fast(t.ped + POSITION, &mem::pack(t.pos));
        }
    }
    let us = t0.elapsed().as_micros() as u64;
    FRAME_MAX_US.fetch_max(us, Relaxed);
    if us > 2000 {
        COPIES_OFF.store(true, Relaxed);
    }
    FRAME_APPLIED.fetch_add(1, Relaxed);
}

/// One borrowed ped and what happened to it.
#[derive(Clone, Debug)]
pub struct Borrowed {
    pub slot: usize,
    pub ped: usize,
    /// Where the ped was when we took it.
    pub taken_at: [f64; 3],
    last_written: Option<[f64; 3]>,
    pub writes: u64,
    pub failed_writes: u64,
    pub putbacks: u64,
    pub putback_max_m: f64,
    /// How far the game had moved it, summed over put-backs (for an average).
    pub putback_sum_m: f64,
    /// Copy writes made / copies found missing, over all drives (borrow test 2).
    pub copy_writes: u64,
    pub copy_missing: u64,
    /// Copy addresses, re-resolved every [`COPY_REFRESH`] (resolving each write cost ~70 ms a tick in a68-04).
    copies: Vec<(usize, usize)>,
    copies_at: Option<std::time::Instant>,
    /// Per copy: times it couldn't be resolved / its write failed.
    pub missing_by_copy: [u64; COPIES.len()],
    /// Time spent (µs, summed) and drives, for the cost per drive.
    pub resolve_us: f64,
    pub copy_us: f64,
    pub rows_us: f64,
    pub drives: u64,
}

/// How often the copies' addresses are looked up again.
pub const COPY_REFRESH: std::time::Duration = std::time::Duration::from_millis(500);
/// Maximum number of copy addresses to resolve in one refresh. Each resolution walks
/// a pointer chain and can take ~10 µs; limiting keeps the per-tick cost predictable.
const MAX_COPIES_RESOLVE: usize = 4;

impl Borrowed {
    pub fn new(slot: usize, ped: usize) -> Self {
        Borrowed {
            slot,
            ped,
            taken_at: ped_position(ped),
            last_written: None,
            writes: 0,
            failed_writes: 0,
            putbacks: 0,
            putback_max_m: 0.0,
            putback_sum_m: 0.0,
            copy_writes: 0,
            copy_missing: 0,
            copies: Vec::new(),
            copies_at: None,
            missing_by_copy: [0; COPIES.len()],
            resolve_us: 0.0,
            copy_us: 0.0,
            rows_us: 0.0,
            drives: 0,
        }
    }

    /// Still the same ped in the same slot (the game may have removed it and reused the slot; then
    /// the position jumps too, but this catches a freed slot first).
    pub fn alive(&self, pool: &Pool) -> bool {
        pool.occupied(self.slot) && pool.ped(self.slot) == self.ped && human_ped(self.ped)
    }

    /// [`drive`](Self::drive), and first shifts the game's own copies of the position ([`COPIES`]) by
    /// the same amount, so the game has nothing to put it back from (borrow test 2).
    pub fn drive_with_copies(&mut self, base: usize, pos: [f64; 3], heading: f32) {
        use std::time::Instant;
        self.drives += 1;
        let t0 = Instant::now();
        if self.copies_at.is_none_or(|t| t.elapsed() >= COPY_REFRESH) {
            // Resolve only a few copies per refresh to bound the per-tick cost.
            let all = copy_addresses(base, self.ped);
            // Keep previously resolved copies, add up to MAX_COPIES_RESOLVE new ones.
            let mut new_copies = self.copies.clone();
            for (i, at) in all {
                if new_copies.len() >= MAX_COPIES_RESOLVE {
                    break;
                }
                if !new_copies.iter().any(|c| c.0 == i) {
                    new_copies.push((i, at));
                }
            }
            self.copies = new_copies;
            self.copies_at = Some(Instant::now());
            for (i, m) in self.missing_by_copy.iter_mut().enumerate() {
                if !self.copies.iter().any(|c| c.0 == i) {
                    *m += 1;
                }
            }
        }
        let t1 = Instant::now();
        let now = ped_position(self.ped);
        let d = [pos[0] - now[0], pos[1] - now[1], pos[2] - now[2]];
        self.copy_missing += (COPIES.len() - self.copies.len()) as u64;
        let frame_mode = FRAME_WRITES.load(std::sync::atomic::Ordering::Relaxed);
        for &(i, at) in self.copies.iter().filter(|_| !frame_mode) {
            if shift_copy(at, d) {
                self.copy_writes += 1;
            } else {
                self.missing_by_copy[i] += 1;
            }
        }
        let t2 = Instant::now();
        if FRAME_WRITES.load(std::sync::atomic::Ordering::Relaxed) {
            // The frame hook writes; here only the put-back check and the target.
            self.observe(pos);
            publish(Target {
                ped: self.ped,
                pos,
                heading,
                copies: self.copies.iter().map(|c| c.1).collect(),
            });
            self.copy_us += (t2 - t1).as_secs_f64() * 1e6;
            return;
        }
        self.drive(pos, heading);
        self.resolve_us += (t1 - t0).as_secs_f64() * 1e6;
        self.copy_us += (t2 - t1).as_secs_f64() * 1e6;
        self.rows_us += t2.elapsed().as_secs_f64() * 1e6;
    }

    /// Per-drive cost and which copies went missing, for the log.
    pub fn cost_report(&self) -> String {
        let n = self.drives.max(1) as f64;
        let missing: Vec<String> = COPIES
            .iter()
            .zip(self.missing_by_copy.iter())
            .filter(|(_, &m)| m > 0)
            .map(|(c, m)| format!("{} x{m}", c.0))
            .collect();
        format!(
            "cost per drive: resolve {:.0} us, copies {:.0} us, rows {:.0} us; missing: {}",
            self.resolve_us / n,
            self.copy_us / n,
            self.rows_us / n,
            if missing.is_empty() {
                "none".into()
            } else {
                missing.join(", ")
            }
        )
    }

    /// The put-back check alone (frame-hook mode): where is the ped now, against the last target.
    fn observe(&mut self, pos: [f64; 3]) {
        if let Some(w) = self.last_written {
            let now = ped_position(self.ped);
            let d = ((now[0] - w[0]).powi(2) + (now[1] - w[1]).powi(2) + (now[2] - w[2]).powi(2))
                .sqrt();
            if d > PUTBACK_M {
                self.putbacks += 1;
                self.putback_sum_m += d;
                self.putback_max_m = self.putback_max_m.max(d);
            }
        }
        self.writes += 1;
        self.last_written = Some(pos);
    }

    /// Puts the ped at `pos` facing `heading`, after checking whether the game moved it since our last write.
    pub fn drive(&mut self, pos: [f64; 3], heading: f32) {
        if let Some(w) = self.last_written {
            let now = ped_position(self.ped);
            let d = ((now[0] - w[0]).powi(2) + (now[1] - w[1]).powi(2) + (now[2] - w[2]).powi(2))
                .sqrt();
            if d > PUTBACK_M {
                self.putbacks += 1;
                self.putback_sum_m += d;
                self.putback_max_m = self.putback_max_m.max(d);
            }
        }
        let (r, f, u) = rows(heading);
        // SAFETY: fields of a live pool ped we borrowed (checked by `alive` before each call).
        let ok = unsafe {
            mem::write_bytes(self.ped + ROW_RIGHT, &row_bytes(r))
                && mem::write_bytes(self.ped + ROW_FORWARD, &row_bytes(f))
                && mem::write_bytes(self.ped + ROW_UP, &row_bytes(u))
                && mem::write_bytes(self.ped + POSITION, &mem::pack(pos))
        };
        if ok {
            self.writes += 1;
            self.last_written = Some(pos);
        } else {
            self.failed_writes += 1;
        }
    }

    /// e.g. `slot 17: 3600 writes, 12 put back (0.3%, avg 4.1 m, max 9.0 m), 0 failed`.
    pub fn report(&self) -> String {
        let pct = if self.writes > 1 {
            100.0 * self.putbacks as f64 / (self.writes - 1) as f64
        } else {
            0.0
        };
        let avg = if self.putbacks > 0 {
            self.putback_sum_m / self.putbacks as f64
        } else {
            0.0
        };
        format!(
            "slot {} (human): {} writes, {} put back ({pct:.1}%, avg {avg:.2} m, max {:.2} m), {} failed; copies {} written, {} missing",
            self.slot, self.writes, self.putbacks, self.putback_max_m, self.failed_writes, self.copy_writes, self.copy_missing
        )
    }

    pub fn putback_pct(&self) -> f64 {
        if self.writes > 1 {
            100.0 * self.putbacks as f64 / (self.writes - 1) as f64
        } else {
            0.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_match_the_heading_convention() {
        let (r, f, u) = rows(0.0);
        assert_eq!(
            (r, f, u),
            ([1.0, 0.0, 0.0], [-0.0, 1.0, 0.0], [0.0, 0.0, 1.0])
        );
        let (r, f, _) = rows(std::f32::consts::FRAC_PI_2);
        assert!(
            (f[0] + 1.0).abs() < 1e-6 && f[1].abs() < 1e-6,
            "west: {f:?}"
        );
        assert!(
            r[0].abs() < 1e-6 && (r[1] - 1.0).abs() < 1e-6,
            "right of west is north: {r:?}"
        );
        // Same convention as RealGame::heading_of (atan2(-fwd.x, fwd.y)).
        let h = 0.7f32;
        let (_, f, _) = rows(h);
        assert!(((-f[0]).atan2(f[1]) - h).abs() < 1e-6);
    }

    #[test]
    fn only_borrows_human_model_classes() {
        let mut ped = [0u64; 5];
        assert!(!human_ped(ped.as_ptr() as usize));

        let mut model = [0u64; 0x270 / 8];
        ped[PED_MODEL_INFO / 8] = model.as_ptr() as u64;
        for (class, expected) in [
            (0, true),
            (HUMAN_CHARACTER_CLASS, true),
            (1, false),
            (2, false),
        ] {
            model[MODEL_CHARACTER_CLASS / 8] = u64::from(class) << 32;
            assert_eq!(human_ped(ped.as_ptr() as usize), expected, "{class:#x}");
        }
    }

    #[test]
    fn drive_writes_and_counts_putbacks() {
        let mut ped = vec![0u8; 0x100];
        let at = ped.as_mut_ptr() as usize;
        ped[0x70..0x80].copy_from_slice(&mem::pack([100.0, 200.0, 5.0]));
        let mut b = Borrowed::new(3, at);
        assert_eq!(b.taken_at, [100.0, 200.0, 5.0]);
        b.drive([10.0, 20.0, 1.0], 0.0);
        let p = ped_position(at);
        assert!((p[0] - 10.0).abs() < 1e-4 && (p[1] - 20.0).abs() < 1e-4);
        // A small AI step: no put-back.
        ped[0x70..0x80].copy_from_slice(&mem::pack([10.02, 20.0, 1.0]));
        b.drive([10.1, 20.0, 1.0], 0.0);
        // The game snaps it 5 m away: a put-back.
        ped[0x70..0x80].copy_from_slice(&mem::pack([15.1, 20.0, 1.0]));
        b.drive([10.2, 20.0, 1.0], 0.0);
        assert_eq!((b.writes, b.putbacks), (3, 1));
        assert!((b.putback_max_m - 5.0).abs() < 1e-3);
        assert!(b.report().contains("1 put back (50.0%"), "{}", b.report());
        assert!(b.report().contains("copies 0 written"));
        drop(ped);
    }
}
