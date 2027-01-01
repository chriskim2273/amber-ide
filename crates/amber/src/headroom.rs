//! Decides when the machine is so short of memory that a pane must be paused,
//! and which one. Pure: the caller supplies the time and the measurements and
//! carries out the decision.
//!
//! What counts is who is *growing*. A pane that holds a lot but stands still
//! isn't what is about to take the machine down.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use crate::procinfo::parse_meminfo_kb;

/// Growth is judged over each of these, so that neither a burst nor a slow
/// leak is missed.
const SHORT_WINDOW_MS: u64 = 3_000;
const LONG_WINDOW_MS: u64 = 30_000;
/// Less growth than this within a window is normal work, as long as there is
/// enough left for it: see [`min_growth_kb`].
const MIN_GROWTH_KB: u64 = 256 * 1024;
const PAUSE_GAP_MS: u64 = 2_000;
const RESUME_GAP_MS: u64 = 2_000;
/// How long memory has to stay above the clear line before panes resume.
const CLEAR_FOR_MS: u64 = 10_000;
const CONTINUE_PROTECTS_MS: u64 = 60_000;
const OUTSIDE_NOTICE_GAP_MS: u64 = 60_000;
const AUTO_RESUMES: usize = 3;
const AUTO_RESUME_WINDOW_MS: u64 = 600_000;
/// Look four times a second below this share of free memory.
const WATCHFUL_BELOW_PCT: u64 = 25;
/// Enough for the long window at that pace.
const RING_LEN: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostMemory {
    pub total_kb: u64,
    pub available_kb: u64,
}

pub fn parse_meminfo(body: &str) -> Option<HostMemory> {
    let total_kb = parse_meminfo_kb(body, "MemTotal").filter(|kb| *kb > 0)?;
    Some(HostMemory { total_kb, available_kb: parse_meminfo_kb(body, "MemAvailable")? })
}

impl HostMemory {
    fn is_below(&self, percent: u64) -> bool {
        self.available_kb * 100 < self.total_kb * percent
    }
}

#[derive(Clone, Copy, Debug)]
pub struct PaneSample {
    pub slot: u32,
    /// Memory that only goes away when the pane gives it up, in RAM or swap.
    /// Cached files don't belong here.
    pub private_kb: u64,
    pub paused: bool,
    /// The user said to leave this pane alone.
    pub protected: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuardAction {
    None,
    Pause { slot: u32, grew_kb: u64, over_ms: u64 },
    Resume { slot: u32 },
    /// Memory is running out because of something outside Amber.
    Outside,
}

/// How much growth within a window calls for a pause. An eighth of what is left
/// in half a minute means that nothing is left in four.
fn min_growth_kb(available_kb: u64) -> u64 {
    MIN_GROWTH_KB.min(available_kb / 8)
}

/// The last half minute of one figure.
struct Ring(VecDeque<(u64, u64)>);

impl Ring {
    fn new() -> Self {
        Self(VecDeque::with_capacity(RING_LEN))
    }

    fn push(&mut self, now_ms: u64, kb: u64) {
        if self.0.len() == RING_LEN {
            self.0.pop_front();
        }
        self.0.push_back((now_ms, kb));
    }

    /// How much the figure rose since the first sample at or after `since_ms`,
    /// and over how long.
    fn rise_since(&self, since_ms: u64) -> (i64, u64) {
        let first = self.0.iter().find(|(at, _)| *at >= since_ms);
        match (first, self.0.back()) {
            (Some((from, before)), Some((to, now))) => (*now as i64 - *before as i64, to - from),
            _ => (0, 0),
        }
    }
}

struct Pane {
    private: Ring,
    paused: bool,
    protected_until_ms: u64,
    auto_resumes: VecDeque<u64>,
    /// Resumed by itself too often: only the user can continue it.
    waits_for_user: bool,
}

pub struct HeadroomGuard {
    pause_below_pct: u64,
    clear_above_pct: u64,
    available: Ring,
    panes: HashMap<u32, Pane>,
    last_pause_ms: Option<u64>,
    last_resume_ms: Option<u64>,
    last_outside_ms: Option<u64>,
    clear_since_ms: Option<u64>,
}

impl HeadroomGuard {
    pub fn new(pause_below_pct: u8, clear_above_pct: u8) -> Self {
        Self {
            pause_below_pct: pause_below_pct.into(),
            clear_above_pct: clear_above_pct.into(),
            available: Ring::new(),
            panes: HashMap::new(),
            last_pause_ms: None,
            last_resume_ms: None,
            last_outside_ms: None,
            clear_since_ms: None,
        }
    }

    pub fn poll_interval(&self, host: HostMemory) -> Duration {
        if host.is_below(WATCHFUL_BELOW_PCT) {
            Duration::from_millis(250)
        } else {
            Duration::from_secs(1)
        }
    }

    pub fn tick(&mut self, now_ms: u64, host: HostMemory, panes: &[PaneSample]) -> GuardAction {
        self.available.push(now_ms, host.available_kb);
        for sample in panes {
            let pane = self.panes.entry(sample.slot).or_insert_with(|| Pane {
                private: Ring::new(),
                paused: false,
                protected_until_ms: 0,
                auto_resumes: VecDeque::new(),
                waits_for_user: false,
            });
            pane.private.push(now_ms, sample.private_kb);
            pane.paused = sample.paused;
            if !sample.paused {
                pane.waits_for_user = false;
            }
        }

        // Paused before the user protected it.
        if let Some(sample) = panes.iter().find(|sample| sample.paused && sample.protected) {
            return GuardAction::Resume { slot: sample.slot };
        }
        if host.is_below(self.clear_above_pct) {
            self.clear_since_ms = None;
        } else {
            let clear_since = *self.clear_since_ms.get_or_insert(now_ms);
            return self.resume_one(now_ms, clear_since, panes);
        }
        if host.is_below(self.pause_below_pct) {
            return self.pause_or_blame(now_ms, min_growth_kb(host.available_kb), panes);
        }
        GuardAction::None
    }

    fn resume_one(&mut self, now_ms: u64, clear_since: u64, panes: &[PaneSample]) -> GuardAction {
        let resumed_lately = self.last_resume_ms.is_some_and(|at| now_ms - at < RESUME_GAP_MS);
        if now_ms - clear_since < CLEAR_FOR_MS || resumed_lately {
            return GuardAction::None;
        }
        // The smallest first: it is the least likely to use it all up again.
        let next = panes
            .iter()
            .filter(|sample| sample.paused && !self.panes[&sample.slot].waits_for_user)
            .min_by_key(|sample| sample.private_kb);
        let Some(slot) = next.map(|sample| sample.slot) else { return GuardAction::None };
        if let Some(pane) = self.panes.get_mut(&slot) {
            pane.auto_resumes.push_back(now_ms);
        }
        self.last_resume_ms = Some(now_ms);
        GuardAction::Resume { slot }
    }

    fn pause_or_blame(
        &mut self,
        now_ms: u64,
        min_growth_kb: u64,
        panes: &[PaneSample],
    ) -> GuardAction {
        // Before the last pause, memory was falling because of that pane.
        let last_pause = self.last_pause_ms.unwrap_or(0);
        let since = |window_ms: u64| now_ms.saturating_sub(window_ms).max(last_pause);
        let drop_since = |since_ms: u64| -self.available.rise_since(since_ms).0;
        if drop_since(since(SHORT_WINDOW_MS)) <= 0 {
            return GuardAction::None; // Low, but no longer falling.
        }

        let mut outside = None;
        for window_ms in [SHORT_WINDOW_MS, LONG_WINDOW_MS] {
            let drop_kb = drop_since(since(window_ms));
            if drop_kb <= 0 {
                continue;
            }
            let drop_kb = drop_kb as u64;
            // Several panes can bring the machine down together, so it is their
            // growth taken together that has to be large and explain the drop.
            let (mut grown_kb, mut pausable_kb, mut lasting_kb) = (0, 0, 0);
            let mut fastest: Option<(u32, u64, u64, u64)> = None;
            for sample in panes.iter().filter(|sample| !sample.paused) {
                let pane = &self.panes[&sample.slot];
                let (rise, over_ms) = pane.private.rise_since(since(window_ms));
                let Some(grew_kb) = u64::try_from(rise).ok().filter(|kb| *kb > 0) else { continue };
                grown_kb += grew_kb;
                // The user knows about this one. Nobody else pays for it.
                if sample.protected || now_ms < pane.protected_until_ms {
                    continue;
                }
                pausable_kb += grew_kb;
                // Growth in the long window may be over by now. Only what would
                // come again at the latest pace counts.
                let lately = pane.private.rise_since(since(SHORT_WINDOW_MS)).0.max(0) as u64;
                let lasts_kb = grew_kb.min(lately * window_ms / SHORT_WINDOW_MS);
                lasting_kb += lasts_kb;
                if lasts_kb > 0 && fastest.is_none_or(|(_, most, ..)| lasts_kb > most) {
                    fastest = Some((sample.slot, lasts_kb, grew_kb, over_ms));
                }
            }
            if let (true, true, Some((slot, _, grew_kb, over_ms))) =
                (pausable_kb * 2 >= drop_kb, lasting_kb >= min_growth_kb, fastest)
            {
                if self.last_pause_ms.is_some_and(|at| now_ms - at < PAUSE_GAP_MS) {
                    return GuardAction::None;
                }
                return self.pause(now_ms, slot, grew_kb, over_ms);
            }
            if drop_kb >= min_growth_kb {
                outside.get_or_insert(grown_kb * 2 < drop_kb);
            }
        }

        let told_lately =
            self.last_outside_ms.is_some_and(|at| now_ms - at < OUTSIDE_NOTICE_GAP_MS);
        if outside == Some(true) && !told_lately {
            self.last_outside_ms = Some(now_ms);
            return GuardAction::Outside;
        }
        GuardAction::None
    }

    fn pause(&mut self, now_ms: u64, slot: u32, grew_kb: u64, over_ms: u64) -> GuardAction {
        self.last_pause_ms = Some(now_ms);
        let mut told = (grew_kb, over_ms);
        if let Some(pane) = self.panes.get_mut(&slot) {
            pane.auto_resumes.retain(|at| now_ms - at < AUTO_RESUME_WINDOW_MS);
            pane.waits_for_user = pane.auto_resumes.len() >= AUTO_RESUMES;
            // The longer story says more than its last three seconds.
            let (rise, over_ms) = pane.private.rise_since(now_ms.saturating_sub(LONG_WINDOW_MS));
            if rise > grew_kb as i64 {
                told = (rise as u64, over_ms);
            }
        }
        GuardAction::Pause { slot, grew_kb: told.0, over_ms: told.1 }
    }

    /// The user wants this pane to go on, so leave it alone for a while.
    pub fn user_continued(&mut self, slot: u32, now_ms: u64) {
        if let Some(pane) = self.panes.get_mut(&slot) {
            pane.protected_until_ms = now_ms + CONTINUE_PROTECTS_MS;
            pane.auto_resumes.clear();
            pane.waits_for_user = false;
        }
    }

    /// Whether a paused pane goes on by itself once there is memory again.
    pub fn will_auto_resume(&self, slot: u32) -> bool {
        self.panes.get(&slot).is_none_or(|pane| !pane.waits_for_user)
    }

    /// The pane is gone. The next one in this slot starts clean.
    pub fn forget(&mut self, slot: u32) {
        self.panes.remove(&slot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024;
    const TOTAL: u64 = 32 * 1024 * MIB;

    #[derive(Clone, Copy)]
    struct Pane {
        slot: u32,
        kb: u64,
        mib_per_s: u64,
        paused: bool,
        protected: bool,
    }

    /// A 32 GiB machine: the pause line is at 2.56 GiB, the clear line at 8.
    struct Machine {
        guard: HeadroomGuard,
        now: u64,
        available_kb: u64,
        /// Growth of everything that isn't a pane. Negative frees memory.
        outside_mib_per_s: i64,
        panes: Vec<Pane>,
        actions: Vec<(u64, GuardAction)>,
    }

    impl Machine {
        fn new(available_mib: u64, panes: &[(u32, u64, u64)]) -> Self {
            let pane = |&(slot, mib, mib_per_s): &(u32, u64, u64)| Pane {
                slot,
                kb: mib * MIB,
                mib_per_s,
                paused: false,
                protected: false,
            };
            Machine {
                guard: HeadroomGuard::new(8, 25),
                now: 1_000_000,
                available_kb: available_mib * MIB,
                outside_mib_per_s: 0,
                panes: panes.iter().map(pane).collect(),
                actions: Vec::new(),
            }
        }

        /// Let time pass, doing what the guard says.
        fn run(&mut self, ms: u64) {
            let end = self.now + ms;
            while self.now < end {
                self.now += 250;
                let mut used = self.outside_mib_per_s * MIB as i64 / 4;
                for pane in self.panes.iter_mut().filter(|pane| !pane.paused) {
                    pane.kb += pane.mib_per_s * MIB / 4;
                    used += (pane.mib_per_s * MIB / 4) as i64;
                }
                self.available_kb = self.available_kb.saturating_add_signed(-used).min(TOTAL);
                let host = HostMemory { total_kb: TOTAL, available_kb: self.available_kb };
                let samples: Vec<PaneSample> = self
                    .panes
                    .iter()
                    .map(|p| PaneSample {
                        slot: p.slot,
                        private_kb: p.kb,
                        paused: p.paused,
                        protected: p.protected,
                    })
                    .collect();
                let action = self.guard.tick(self.now, host, &samples);
                match action {
                    GuardAction::Pause { slot, .. } => self.pane(slot).paused = true,
                    GuardAction::Resume { slot } => self.pane(slot).paused = false,
                    GuardAction::None => continue,
                    GuardAction::Outside => {}
                }
                self.actions.push((self.now, action));
            }
        }

        fn pane(&mut self, slot: u32) -> &mut Pane {
            self.panes.iter_mut().find(|pane| pane.slot == slot).unwrap()
        }

        fn paused_slots(&self) -> Vec<u32> {
            self.actions
                .iter()
                .filter_map(|(_, action)| match action {
                    GuardAction::Pause { slot, .. } => Some(*slot),
                    _ => None,
                })
                .collect()
        }

        fn resumes(&self) -> Vec<(u64, u32)> {
            self.actions
                .iter()
                .filter_map(|(at, action)| match action {
                    GuardAction::Resume { slot } => Some((*at, *slot)),
                    _ => None,
                })
                .collect()
        }
    }

    #[test]
    fn nothing_happens_above_the_line_however_fast_a_pane_grows() {
        let mut machine = Machine::new(20_000, &[(1, 100, 2_000)]);
        machine.run(8_000);
        assert!(machine.available_kb > TOTAL * 8 / 100);
        assert_eq!(machine.actions, []);
    }

    #[test]
    fn the_growing_pane_is_paused_not_the_biggest_one() {
        let mut machine = Machine::new(4_500, &[(1, 7_168, 0), (2, 1_024, 700)]);
        machine.run(10_000);
        let [(_, GuardAction::Pause { slot: 2, grew_kb, over_ms })] = machine.actions[..] else {
            panic!("{:?}", machine.actions);
        };
        // What the user is told matches how fast it really grew.
        let mib_per_s = grew_kb / MIB * 1_000 / over_ms;
        assert!((690..=710).contains(&mib_per_s), "{grew_kb} KiB in {over_ms} ms");
        // It stopped right at the line, not after eating what was left.
        assert!(machine.available_kb > 2_200 * MIB, "{} MiB left", machine.available_kb / MIB);
    }

    #[test]
    fn slow_growth_is_caught_by_the_longer_window() {
        let mut machine = Machine::new(3_600, &[(1, 5_000, 0), (2, 1_024, 40)]);
        while machine.available_kb >= TOTAL * 8 / 100 {
            assert_eq!(machine.actions, []);
            machine.run(250);
        }
        machine.run(10_000);
        assert_eq!(machine.paused_slots(), [2]);
    }

    #[test]
    fn a_pane_that_stopped_growing_is_left_alone() {
        let mut machine = Machine::new(5_000, &[(1, 1_024, 150)]);
        machine.run(14_000);
        machine.pane(1).mib_per_s = 0;
        // It did take 2 GiB in the last half minute, but no longer does.
        machine.outside_mib_per_s = 5;
        machine.run(60_000);
        assert!(machine.available_kb < TOTAL * 8 / 100);
        assert_eq!(machine.paused_slots(), [0u32; 0]);
    }

    #[test]
    fn cached_files_do_not_count_as_growth() {
        // Free memory falls while no pane's own memory changes.
        let mut machine = Machine::new(4_000, &[(1, 7_168, 0), (2, 1_024, 0)]);
        machine.outside_mib_per_s = 300;
        machine.run(12_000);
        assert_eq!(machine.paused_slots(), [0u32; 0]);
    }

    #[test]
    fn an_outside_app_is_blamed_when_no_pane_explains_the_drop() {
        let mut machine = Machine::new(3_200, &[(1, 1_024, 2)]);
        machine.outside_mib_per_s = 18;
        machine.run(40_000);
        assert_eq!(machine.actions.len(), 1, "{:?}", machine.actions);
        let (first, action) = machine.actions[0];
        assert_eq!(action, GuardAction::Outside);
        machine.run(first + 59_000 - machine.now);
        assert_eq!(machine.actions.len(), 1, "{:?}", machine.actions);
        // Still going a minute later: say so again.
        machine.run(2_000);
        assert_eq!(machine.actions.len(), 2, "{:?}", machine.actions);
    }

    #[test]
    fn a_steady_low_level_pauses_nobody() {
        let mut machine = Machine::new(1_500, &[(1, 9_000, 0), (2, 4_000, 0)]);
        machine.run(120_000);
        assert_eq!(machine.actions, []);
    }

    /// Three test runs at once: none of them alone is half of the drop.
    #[test]
    fn panes_that_grow_together_are_paused_one_after_another() {
        let mut machine =
            Machine::new(9_000, &[(1, 100, 400), (2, 100, 420), (3, 100, 410), (4, 8_000, 0)]);
        machine.run(20_000);
        assert_eq!(machine.paused_slots(), [2, 3, 1]);
        assert!(machine.available_kb > 0);
    }

    /// Each of them is slower than anything that would be noticed alone.
    #[test]
    fn many_slowly_growing_panes_do_not_use_up_the_memory() {
        for count in [3, 10] {
            let panes: Vec<_> = (1..=count).map(|slot| (slot, 1_000, 7)).collect();
            let mut machine = Machine::new(2_700, &panes);
            machine.run(300_000);
            assert!(machine.available_kb > 128 * MIB, "{count}: {}", machine.available_kb / MIB);
            assert!(!machine.actions.contains(&(machine.now, GuardAction::Outside)));
            assert_eq!(machine.paused_slots().len(), count as usize, "{:?}", machine.actions);
        }
    }

    /// The less is left, the less growth it takes.
    #[test]
    fn even_a_slow_leak_is_paused_before_everything_is_gone() {
        for mib_per_s in [8, 2] {
            let mut machine = Machine::new(2_700, &[(1, 1_000, mib_per_s), (2, 9_000, 0)]);
            machine.run(2_700 / mib_per_s * 1_000);
            assert_eq!(machine.paused_slots(), [1], "{mib_per_s} MiB/s");
            assert!(machine.available_kb > 256 * MIB, "{} MiB left", machine.available_kb / MIB);
        }
    }

    #[test]
    fn a_slow_leak_outside_is_blamed_before_everything_is_gone() {
        let mut machine = Machine::new(1_500, &[(1, 1_024, 0)]);
        machine.outside_mib_per_s = 7;
        machine.run(60_000);
        assert_eq!(machine.actions.first().map(|(_, action)| *action), Some(GuardAction::Outside));
    }

    #[test]
    fn a_small_pane_is_not_paused_for_one_the_user_continued() {
        let mut machine = Machine::new(3_000, &[(1, 100, 200), (2, 100, 20)]);
        machine.run(8_000);
        assert_eq!(machine.paused_slots(), [1]);
        machine.guard.user_continued(1, machine.now);
        machine.pane(1).paused = false;
        machine.run(9_000);
        assert!(machine.available_kb < 512 * MIB);
        assert_eq!(machine.actions.len(), 1, "{:?}", machine.actions);
    }

    #[test]
    fn a_protected_pane_is_never_paused_nor_a_bystander_in_its_place() {
        let mut machine = Machine::new(3_000, &[(1, 100, 200), (2, 100, 20)]);
        machine.pane(1).protected = true;
        machine.run(12_000);
        assert!(machine.available_kb < 512 * MIB);
        assert_eq!(machine.actions, []);
    }

    #[test]
    fn a_protected_pane_does_not_shield_another_one_that_grows() {
        let mut machine = Machine::new(5_000, &[(1, 100, 300), (2, 100, 400)]);
        machine.pane(1).protected = true;
        machine.run(12_000);
        assert_eq!(machine.paused_slots(), [2]);
    }

    #[test]
    fn protecting_a_paused_pane_lets_it_go_on_at_once() {
        let mut machine = paused_machine();
        machine.pane(1).protected = true;
        machine.run(250);
        assert!(machine.available_kb < TOTAL * 8 / 100, "still low");
        assert_eq!(machine.resumes(), [(machine.now, 1)]);
        machine.pane(1).mib_per_s = 200;
        machine.run(5_000);
        assert_eq!(machine.actions.len(), 1, "{:?}", machine.actions);
    }

    #[test]
    fn one_pause_every_two_seconds_while_memory_keeps_falling() {
        let mut machine = Machine::new(7_000, &[(1, 100, 700), (2, 100, 300)]);
        machine.run(20_000);
        assert_eq!(machine.paused_slots(), [1, 2]);
        let gap = machine.actions[1].0 - machine.actions[0].0;
        assert!((2_000..=3_000).contains(&gap), "{gap} ms apart");

        // With the first one paused the drop stops, so nobody else is touched.
        let mut machine = Machine::new(7_000, &[(1, 100, 700), (2, 100, 4)]);
        machine.run(20_000);
        assert_eq!(machine.paused_slots(), [1]);
    }

    #[test]
    fn continue_protects_a_pane_for_sixty_seconds() {
        let mut machine = Machine::new(2_600, &[(1, 100, 0)]);
        machine.run(1_000);
        machine.guard.user_continued(1, machine.now);
        let continued_at = machine.now;
        machine.pane(1).mib_per_s = 200;
        while machine.now < continued_at + 59_000 {
            machine.available_kb = machine.available_kb.max(2_000 * MIB);
            machine.run(250);
        }
        assert_eq!(machine.actions, [], "its growth isn't blamed on anyone else either");
        machine.available_kb = 2_000 * MIB;
        machine.run(2_000);
        assert_eq!(machine.paused_slots(), [1]);
        assert!(machine.actions[0].0 >= continued_at + 60_000);
    }

    /// One pane paused by the guard, with memory still short.
    fn paused_machine() -> Machine {
        let mut machine = Machine::new(3_000, &[(1, 100, 700), (2, 50, 0)]);
        machine.run(3_000);
        assert_eq!(machine.paused_slots(), [1]);
        machine.pane(1).mib_per_s = 0;
        machine.actions.clear();
        machine
    }

    #[test]
    fn paused_panes_resume_after_ten_seconds_above_the_clear_line() {
        let mut machine = paused_machine();
        machine.pane(2).paused = true;
        machine.run(60_000);
        assert_eq!(machine.actions, [], "still low");
        machine.available_kb = 9_000 * MIB;
        machine.run(9_000);
        machine.available_kb = 8_000 * MIB;
        machine.run(250);
        machine.available_kb = 9_000 * MIB;
        let clear_from = machine.now + 250;
        machine.run(9_750);
        assert_eq!(machine.actions, [], "a dip starts the wait over");
        machine.run(5_000);
        // The smallest first: it is the least likely to use it all up again.
        assert_eq!(machine.resumes(), [(clear_from + 10_000, 2), (clear_from + 12_000, 1)]);
    }

    #[test]
    fn the_fourth_automatic_resume_waits_for_the_user() {
        let mut machine = paused_machine();
        for round in 1..=3 {
            assert!(machine.guard.will_auto_resume(1), "round {round}");
            machine.available_kb = 9_000 * MIB;
            machine.run(11_000);
            assert_eq!(machine.resumes().len(), round);
            // Low again, for a while before the pane starts to grow.
            machine.available_kb = 2_600 * MIB;
            machine.run(4_000);
            machine.pane(1).mib_per_s = 700;
            machine.run(3_000);
            assert_eq!(machine.paused_slots().len(), round);
            machine.pane(1).mib_per_s = 0;
        }
        assert!(!machine.guard.will_auto_resume(1));
        machine.available_kb = 9_000 * MIB;
        // The user was told it waits, so it does, however long that takes.
        machine.run(900_000);
        assert_eq!(machine.resumes().len(), 3);

        machine.guard.user_continued(1, machine.now);
        assert!(machine.guard.will_auto_resume(1));
    }

    #[test]
    fn a_reused_slot_starts_clean() {
        let mut machine = Machine::new(2_400, &[(1, 100, 0)]);
        machine.guard.user_continued(1, machine.now);
        machine.run(5_000);
        // A new pane in the same slot, already large when first seen.
        machine.guard.forget(1);
        machine.pane(1).kb = 4_000 * MIB;
        machine.run(5_000);
        assert_eq!(machine.actions, [], "being large isn't growing");
        machine.pane(1).mib_per_s = 400;
        machine.run(2_000);
        assert_eq!(machine.paused_slots(), [1], "the old pane's protection is gone");
    }

    #[test]
    fn it_looks_more_often_when_memory_is_short() {
        let guard = HeadroomGuard::new(8, 25);
        let at = |percent: u64| {
            guard.poll_interval(HostMemory { total_kb: TOTAL, available_kb: TOTAL * percent / 100 })
        };
        assert_eq!(at(30), Duration::from_secs(1));
        assert_eq!(at(24), Duration::from_millis(250));
    }

    #[test]
    fn meminfo_without_both_figures_is_no_reading() {
        let body = "MemTotal:  1000 kB\nMemFree: 1 kB\nMemAvailable:  400 kB\n";
        assert_eq!(parse_meminfo(body), Some(HostMemory { total_kb: 1000, available_kb: 400 }));
        for broken in [
            "MemTotal: 1000 kB\n",
            "MemAvailable: 400 kB\n",
            "MemTotal: 0 kB\nMemAvailable: 0 kB\n",
            "MemTotal: many kB\nMemAvailable: 400 kB\n",
            "",
        ] {
            assert_eq!(parse_meminfo(broken), None, "{broken:?}");
        }
    }
}
