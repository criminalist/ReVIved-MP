//! B92: one tick of the client, callable from whichever thread drives it.
//!
//! `Ticker` owns the `Session`, the game and the budget counter, and the mailboxes to and from the
//! net thread. `revived-main` keeps it behind a `Mutex`:
//! - **frame mode** (default since A82/A83, see [`hook_modes`]; needs the `look_pull` frame hook): the hook calls
//!   `step` on the game's own thread, at most once per tick period, with `try_lock` so the game never
//!   waits on us. `revived-main` only steps when the hook hasn't ticked for [`FRAME_STALE_US`]
//!   (loading screens, menus, a hook that never fires), so the session never stalls;
//! - **own-thread mode** (`REVIVED_TICK_ON_FRAME=0`, or `REVIVED_GAME_THREAD=0` which also skips the
//!   hook): `revived-main` calls `step` at `tick_hz`, as before B92.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::time::Instant;

use super::budget::Budget;
use super::session::{FromNet, Session, ToNet};
use crate::game::GameApi;

/// B92: which game-thread features to turn on, from `REVIVED_TICK_ON_FRAME` and `REVIVED_GAME_THREAD`.
/// Returns `(hook, tick_on_frame)`. Frame mode is the default: A82/A83 on the PC (0.0.38) measured
/// 54 us/tick and 0 ticks over 300 us with 15 bodies, against 96 us and 3.5 % over on revived-main.
/// `REVIVED_GAME_THREAD=0` (the tester kit and older runner jobs) keeps the hook off and so the tick on
/// revived-main, as before; `REVIVED_TICK_ON_FRAME=0` keeps the hook (if asked for) but not the tick.
pub fn hook_modes(tick_on_frame: Option<&str>, game_thread: Option<&str>) -> (bool, bool) {
    let off = |v: Option<&str>| v.is_some_and(|v| v.trim() == "0");
    let on = |v: Option<&str>| v.is_some_and(|v| v.trim() == "1");
    if off(game_thread) {
        return (false, false);
    }
    let tick = !off(tick_on_frame);
    (tick || on(game_thread), tick)
}

/// The main thread takes over when the frame hook hasn't ticked for this long.
pub const FRAME_STALE_US: u64 = 500_000;

/// Time (µs since the DLL's epoch) of the last tick the frame hook ran; 0 = never.
pub static LAST_FRAME_TICK_US: AtomicU64 = AtomicU64::new(0);
/// Ticks run by the frame hook, and frames where `revived-main` held the lock (tick skipped).
pub static FRAME_TICKS: AtomicU64 = AtomicU64::new(0);
pub static FRAME_BUSY: AtomicU64 = AtomicU64::new(0);

pub struct Ticker<G> {
    pub session: Session,
    pub game: G,
    pub budget: Budget,
    from_net: Receiver<FromNet>,
    to_net: Sender<ToNet>,
    period_us: u64,
    last_us: Option<u64>,
    /// Log lines from `on_net`, for `revived-main` to write (no file I/O on the game thread).
    pub lines: Vec<String>,
    pub ticks: u64,
}

impl<G: GameApi> Ticker<G> {
    pub fn new(
        session: Session,
        game: G,
        tick_hz: u32,
        from_net: Receiver<FromNet>,
        to_net: Sender<ToNet>,
    ) -> Self {
        Self {
            session,
            game,
            budget: Budget::default(),
            from_net,
            to_net,
            period_us: 1_000_000 / tick_hz.max(1) as u64,
            last_us: None,
            lines: Vec::new(),
            ticks: 0,
        }
    }

    /// Maximum number of net messages to process per tick to prevent a lagging peer from
    /// overwhelming the game thread. A burst of snapshots from a frozen player can otherwise
    /// blow the 0.3 ms frame budget.
    const MAX_NET_PER_TICK: usize = 32;

    /// Runs one tick if a tick period has passed since the last one (from any thread). Returns
    /// whether it ticked.
    pub fn step(&mut self, now_us: u64) -> bool {
        // 1 ms slack: a 60 Hz game frame and a 60 Hz tick shouldn't skip every other frame.
        if self
            .last_us
            .is_some_and(|t| now_us.saturating_sub(t) + 1_000 < self.period_us)
        {
            return false;
        }
        self.last_us = Some(now_us);
        // Bound the net backlog drain so a lag spike from one player can't starve the frame.
        for _ in 0..Self::MAX_NET_PER_TICK {
            match self.from_net.try_recv() {
                Ok(m) => {
                    if let Some(l) = self.session.on_net(m) {
                        self.lines.push(l);
                    }
                }
                Err(_) => break,
            }
        }
        let t0 = Instant::now();
        let out = self.session.tick(&mut self.game, now_us);
        self.budget.record(t0.elapsed().as_secs_f64() * 1e6);
        for m in out {
            let _ = self.to_net.send(m);
        }
        self.ticks += 1;
        true
    }
}

/// Should `revived-main` tick itself now? Yes unless frame mode is on and the hook ticked recently.
pub fn main_should_tick(frame_mode: bool, now_us: u64) -> bool {
    let last = LAST_FRAME_TICK_US.load(Ordering::Relaxed);
    !frame_mode || last == 0 || now_us.saturating_sub(last) > FRAME_STALE_US
}

/// The frame hook's side: tick if the lock is free and a period has passed. Never waits.
pub fn frame_step<G: GameApi>(ticker: &std::sync::Mutex<Ticker<G>>, now_us: u64) {
    match ticker.try_lock() {
        Ok(mut t) => {
            if t.step(now_us) {
                LAST_FRAME_TICK_US.store(now_us.max(1), Ordering::Relaxed);
                FRAME_TICKS.fetch_add(1, Ordering::Relaxed);
            }
        }
        Err(_) => {
            FRAME_BUSY.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::mock::MockGame;
    use revived_proto::PlayerState;
    use std::sync::mpsc::channel;
    use std::sync::{Arc, Mutex};

    fn joined_ticker() -> (Ticker<MockGame>, Sender<FromNet>, Receiver<ToNet>) {
        let (to_tick, from_net) = channel();
        let (to_net, from_tick) = channel();
        let t = Ticker::new(Session::new(), MockGame::new(), 60, from_net, to_net);
        to_tick
            .send(FromNet::Joined {
                player_id: 1,
                players: vec![(1, "me".into())],
                spawn: None,
            })
            .unwrap();
        (t, to_tick, from_tick)
    }

    #[test]
    fn steps_at_most_once_per_period_and_forwards_both_ways() {
        let (mut t, to_tick, from_tick) = joined_ticker();
        assert!(t.step(1_000_000));
        assert!(!t.step(1_005_000), "5 ms later: not due at 60 Hz");
        assert!(t.step(1_016_000), "16 ms later: due (1 ms slack)");
        assert_eq!(t.ticks, 2);
        assert!(t.lines.iter().any(|l| l.contains("joined")) || t.session.player_id == Some(1));
        // The session sends our state to the net thread.
        assert!(from_tick.try_iter().any(|m| matches!(m, ToNet::State(_))));
        to_tick
            .send(FromNet::Snapshot(vec![(
                2,
                1_000_000,
                PlayerState::default(),
            )]))
            .unwrap();
        assert!(t.step(1_040_000));
        assert_eq!(t.session.snapshots, 1);
    }

    #[test]
    fn frame_hook_ticks_on_another_thread_without_waiting() {
        let (t, _to_tick, _from_tick) = joined_ticker();
        let t = Arc::new(Mutex::new(t));
        // Main holds the lock: the frame tick is skipped, not blocked.
        let guard = t.lock().unwrap();
        let t2 = t.clone();
        std::thread::spawn(move || frame_step(&t2, 2_000_000))
            .join()
            .unwrap();
        assert!(FRAME_BUSY.load(Ordering::Relaxed) >= 1);
        drop(guard);
        let t2 = t.clone();
        std::thread::spawn(move || frame_step(&t2, 2_000_000))
            .join()
            .unwrap();
        assert_eq!(t.lock().unwrap().ticks, 1);
        assert!(LAST_FRAME_TICK_US.load(Ordering::Relaxed) >= 2_000_000);
        assert!(!main_should_tick(true, 2_100_000), "hook ticked 100 ms ago");
        assert!(
            main_should_tick(true, 2_000_000 + FRAME_STALE_US + 1),
            "hook went quiet: main takes over"
        );
        assert!(
            main_should_tick(false, 2_100_000),
            "own-thread mode always ticks on main"
        );
    }

    #[test]
    fn frame_mode_is_the_default_and_both_switches_turn_it_off() {
        assert_eq!(
            hook_modes(None, None),
            (true, true),
            "default: hook + frame tick"
        );
        assert_eq!(hook_modes(Some("1"), None), (true, true));
        assert_eq!(hook_modes(None, Some("1")), (true, true));
        assert_eq!(
            hook_modes(Some("0"), None),
            (false, false),
            "own-thread tick, no hook"
        );
        assert_eq!(
            hook_modes(Some("0"), Some("1")),
            (true, false),
            "hook for puppet writes, tick on main"
        );
        assert_eq!(
            hook_modes(None, Some("0")),
            (false, false),
            "tester kit / old runner jobs"
        );
        assert_eq!(
            hook_modes(Some("1"), Some("0")),
            (false, false),
            "no hook means no frame tick"
        );
        assert_eq!(
            hook_modes(Some("yes"), None),
            (true, true),
            "unknown values keep the default"
        );
    }
}
