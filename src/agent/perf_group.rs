//! A per-CPU perf event group that is reopened after its CPU goes offline and
//! comes back.
//!
//! # What the kernel does on CPU hotplug
//!
//! When a CPU goes offline, `perf_event_exit_cpu_context()` (kernel/events/
//! core.c) calls `__perf_remove_from_context(event, ..., DETACH_GROUP)` on
//! every event in that CPU's context. Each event is set to
//! `PERF_EVENT_STATE_OFF`, detached from its group (every member becomes a
//! singleton) and removed from the context's event list. When the CPU comes
//! back, `perf_event_init_cpu()` only marks the context online again: nothing
//! re-adds the removed events. `PERF_EVENT_IOC_ENABLE` does not help either:
//! it sets the state to `INACTIVE`, but the event is no longer in the
//! context's groups, so it is never scheduled. The open fd stays valid and a
//! read returns the count it had at the moment the CPU went offline, with
//! `time_enabled` and `time_running` frozen. Opening an event on an offline
//! CPU fails with `ENODEV` (`perf_event_open` checks `cpuctx->online`).
//!
//! PMUs with a scope wider than one CPU (uncore, RAPL, C-state, the i915
//! PMU) migrate their events to another CPU with `perf_pmu_migrate_context()`
//! before the context is torn down, so their events survive unless every CPU
//! of the scope goes offline. The core PMU and the `msr` PMU have no such
//! migration.
//!
//! # What this module does
//!
//! [`PerfGroup`] owns one CPU's group and the closure that opened it. Each
//! read checks for the signature above: a member missing from the group read
//! (detached), or `time_enabled` unchanged since the previous read of a group
//! that had run. Either means the kernel has stopped the group for good, so it
//! is closed and opened again, at once and then at most once per
//! [`RETRY_INTERVAL`] while the open fails (the CPU is still offline). A CPU
//! that was offline when the sampler started (`ENODEV`, and its sysfs
//! `online` file reads 0) gets a closed group that is opened the same way
//! once the CPU comes online.
//!
//! A reopened event counts from zero. The published values are cumulative
//! counters, so each member keeps an offset: the old event's final count is
//! added to it when the group is retired, and every later read publishes
//! `offset + count`. The published series neither drops nor jumps; it is flat
//! while the CPU is offline, which is what the CPU counted.
//!
//! Steady-state cost: none beyond the group read the samplers already did.
//! The extra syscalls happen only while a group is closed: one failed
//! `perf_event_open` per [`RETRY_INTERVAL`] per closed group.

use std::time::Duration;

/// How often a closed group's reopen is attempted.
pub const RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// What one group read means. Pure; see [`judge`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Judgement {
    /// The group has never been placed on the PMU since it was enabled
    /// (`time_running == 0`). A pinned group that cannot be scheduled goes to
    /// `PERF_EVENT_STATE_ERROR` and reads a frozen value forever.
    NeverRan,
    /// The group ran, and is still enabled, but has stopped running.
    Stalled,
    /// A live measurement.
    Live,
    /// The kernel has stopped the group for good: it was detached (CPU
    /// offline) or its enabled time stopped advancing after it had run. The
    /// values read are the final counts; the group must be reopened.
    Retired,
}

/// Classify one group read.
///
/// `complete` is false when a member was missing from the group read, which
/// happens only after the kernel detached the group (`DETACH_GROUP` on CPU
/// offline). `prev` is the `(time_enabled, time_running)` of the previous read
/// of this same group (`None` for the first read after an open).
///
/// A group that is still enabled always has `time_enabled` advancing between
/// two reads, whether or not it is running. It stops only when the event's
/// state drops below `INACTIVE`: `OFF` (removed on CPU offline) or `ERROR` (a
/// pinned group that lost its counters). Both are recovered by reopening.
/// A group that never ran is not retired, so an event that cannot be scheduled
/// is reported once (as before) rather than reopened forever.
pub fn judge(
    complete: bool,
    time_enabled: u64,
    time_running: u64,
    prev: Option<(u64, u64)>,
) -> Judgement {
    if !complete {
        return Judgement::Retired;
    }

    if time_running == 0 {
        return Judgement::NeverRan;
    }

    if let Some((prev_enabled, prev_running)) = prev {
        if time_enabled == prev_enabled {
            return Judgement::Retired;
        }

        if time_running == prev_running {
            return Judgement::Stalled;
        }
    }

    Judgement::Live
}

/// Per-member offsets that keep a cumulative counter monotonic across
/// reopens.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Offsets {
    base: Vec<u64>,
}

impl Offsets {
    pub fn new(members: usize) -> Self {
        Self {
            base: vec![0; members],
        }
    }

    /// The published values for raw counts read from the current events.
    pub fn apply(&self, raw: &[u64], out: &mut Vec<u64>) {
        out.clear();
        out.extend(
            self.base
                .iter()
                .zip(raw.iter())
                .map(|(base, raw)| base.wrapping_add(*raw)),
        );
    }

    /// Fold the final counts of events that are being closed into the base,
    /// so the next event's counts continue from them.
    pub fn retire(&mut self, final_raw: &[u64]) {
        for (base, raw) in self.base.iter_mut().zip(final_raw.iter()) {
            *base = base.wrapping_add(*raw);
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use tracing::debug;

    use perf_event::Counter;

    use std::io;
    use std::time::Instant;

    /// Opens one CPU's group: the leader first, already enabled, with
    /// `ReadFormat::GROUP | TOTAL_TIME_ENABLED | TOTAL_TIME_RUNNING`.
    pub type Opener = Box<dyn FnMut(usize) -> io::Result<Vec<Counter>> + Send>;

    /// Called with each newly opened group's counters, for state that refers
    /// to them by fd (a BPF perf event array).
    pub type OnOpen = Box<dyn FnMut(usize, &[Counter]) + Send>;

    enum State {
        Open {
            counters: Vec<Counter>,
            prev: Option<(u64, u64)>,
        },
        Closed {
            next_attempt: Instant,
        },
    }

    /// One read of a [`PerfGroup`].
    pub struct GroupRead<'a> {
        pub judgement: Judgement,
        /// Cumulative values, one per member in open order, offsets applied.
        pub values: &'a [u64],
    }

    /// One CPU's perf event group; see the module docs.
    pub struct PerfGroup {
        name: &'static str,
        cpu: usize,
        members: usize,
        opener: Opener,
        on_open: Option<OnOpen>,
        state: State,
        offsets: Offsets,
        raw: Vec<u64>,
        values: Vec<u64>,
        reopened: bool,
    }

    /// Whether `cpu` is offline, by its sysfs `online` file. A CPU without
    /// that file (often CPU0, which cannot be offlined) is online.
    fn cpu_is_offline(cpu: usize) -> bool {
        std::fs::read_to_string(format!("/sys/devices/system/cpu/cpu{cpu}/online"))
            .is_ok_and(|s| s.trim() == "0")
    }

    impl PerfGroup {
        /// Open the group on `cpu`.
        ///
        /// A CPU that is offline now gets a closed group, opened once the
        /// CPU is online; `members` says how many members the opener
        /// returns. Any other error is returned, and the CPU is left out as
        /// before. `ENODEV` alone does not mean offline: a PMU that is
        /// absent (x86 with no PMU initialised, an uncore PMU with no context
        /// for the CPU) returns it too, and treating that as offline would
        /// retry it forever instead of reporting it. So the CPU's sysfs
        /// `online` file decides.
        pub fn open(
            name: &'static str,
            cpu: usize,
            members: usize,
            mut opener: Opener,
        ) -> io::Result<Self> {
            let state = match opener(cpu) {
                Ok(counters) => {
                    if counters.len() != members {
                        return Err(io::Error::other(format!(
                            "opened {} of {members} perf events on CPU{cpu}",
                            counters.len()
                        )));
                    }
                    State::Open {
                        counters,
                        prev: None,
                    }
                }
                Err(e) if e.raw_os_error() == Some(libc::ENODEV) && cpu_is_offline(cpu) => {
                    debug!("{name}: CPU{cpu} is offline; its perf events open when it is online");
                    State::Closed {
                        next_attempt: Instant::now() + RETRY_INTERVAL,
                    }
                }
                Err(e) => return Err(e),
            };

            Ok(Self {
                name,
                cpu,
                members,
                opener,
                on_open: None,
                state,
                offsets: Offsets::new(members),
                raw: Vec::with_capacity(members),
                values: Vec::with_capacity(members),
                reopened: false,
            })
        }

        /// Run `on_open` on the current counters now (if open) and after
        /// every reopen.
        pub fn on_open(mut self, mut on_open: OnOpen) -> Self {
            if let State::Open { counters, .. } = &self.state {
                on_open(self.cpu, counters);
            }
            self.on_open = Some(on_open);
            self
        }

        pub fn cpu(&self) -> usize {
            self.cpu
        }

        /// Whether the group was reopened since the last call. Lets a caller
        /// redo per-open work of its own, such as pinning a thread.
        pub fn take_reopened(&mut self) -> bool {
            std::mem::take(&mut self.reopened)
        }

        /// Read the group. `None` when it is closed, or the read failed.
        pub fn read(&mut self) -> Option<GroupRead<'_>> {
            if let State::Closed { next_attempt } = self.state {
                if Instant::now() < next_attempt {
                    return None;
                }
                // Read a reopened group from the next refresh on: read at
                // once, its `time_running` could still be 0 and be reported
                // as never scheduled.
                self.try_reopen();
                return None;
            }

            let State::Open { counters, prev } = &mut self.state else {
                return None;
            };

            let data = match counters[0].read_group() {
                Ok(data) => data,
                Err(e) => {
                    debug!("{}: CPU{} perf group read failed: {e}", self.name, self.cpu);
                    return None;
                }
            };

            let time_enabled = data.time_enabled().map(|t| t.as_nanos() as u64)?;
            let time_running = data.time_running().map(|t| t.as_nanos() as u64)?;

            // A member absent from the group read was detached from the group
            // by the kernel; its own fd still reads its final count.
            let mut complete = true;
            self.raw.clear();
            for counter in counters.iter_mut() {
                let value = match data.get(counter) {
                    Some(entry) => entry.value(),
                    None => {
                        complete = false;
                        counter.read().unwrap_or(0)
                    }
                };
                self.raw.push(value);
            }

            let judgement = judge(complete, time_enabled, time_running, *prev);
            *prev = Some((time_enabled, time_running));

            self.offsets.apply(&self.raw, &mut self.values);

            if judgement == Judgement::Retired {
                debug!(
                    "{}: CPU{} perf group stopped counting (CPU offline?); reopening",
                    self.name, self.cpu
                );
                self.offsets.retire(&self.raw);
                self.state = State::Closed {
                    next_attempt: Instant::now(),
                };
                // Reopen now: if the CPU is already back, the next read
                // continues without a gap. The retired read's values (the
                // final counts) are returned either way.
                self.try_reopen();
            }

            Some(GroupRead {
                judgement,
                values: &self.values,
            })
        }

        fn try_reopen(&mut self) {
            match (self.opener)(self.cpu) {
                Ok(counters) if counters.len() == self.members => {
                    debug!("{}: reopened the perf group on CPU{}", self.name, self.cpu);
                    if let Some(on_open) = self.on_open.as_mut() {
                        on_open(self.cpu, &counters);
                    }
                    self.state = State::Open {
                        counters,
                        prev: None,
                    };
                    self.reopened = true;
                }
                Ok(counters) => {
                    debug!(
                        "{}: reopened {} of {} perf events on CPU{}; retrying",
                        self.name,
                        counters.len(),
                        self.members,
                        self.cpu
                    );
                    self.state = State::Closed {
                        next_attempt: Instant::now() + RETRY_INTERVAL,
                    };
                }
                Err(e) => {
                    if e.raw_os_error() != Some(libc::ENODEV) {
                        debug!(
                            "{}: could not reopen the perf group on CPU{}: {e}",
                            self.name, self.cpu
                        );
                    }
                    self.state = State::Closed {
                        next_attempt: Instant::now() + RETRY_INTERVAL,
                    };
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A working group on a healthy PMU: fully scheduled for the whole
    /// window. Measured shape on bare metal (Threadripper 1950X): count 3.5e9,
    /// time_enabled == time_running.
    #[test]
    fn fully_scheduled_group_is_live() {
        assert_eq!(judge(true, 986_862_857, 986_862_857, None), Judgement::Live);
    }

    /// A `pinned` group that could not be placed. Measured shape for `cycles`
    /// on both a KVM guest and bare metal: everything zero. Publishing this
    /// would present "no free PMU counter" as a real measurement of zero.
    #[test]
    fn never_scheduled_group_is_never_ran() {
        assert_eq!(judge(true, 0, 0, None), Judgement::NeverRan);
        // time_running == 0 means never placed, however long it was enabled.
        assert_eq!(judge(true, 1_000_000_000, 0, None), Judgement::NeverRan);
    }

    /// Both clocks advancing is the normal case and must not be mistaken for a
    /// stall, including when the count itself does not move (an idle CPU
    /// retires nothing but the counter is still measuring).
    #[test]
    fn idle_but_scheduled_group_is_live_not_stalled() {
        let prev = Some((1_000_000_000, 1_000_000_000));
        assert_eq!(
            judge(true, 2_000_000_000, 2_000_000_000, prev),
            Judgement::Live
        );
    }

    /// A guest whose PMU is advertised but does not count reports itself fully
    /// scheduled while retiring 395 instructions per second. This rule cannot
    /// detect that; it is recorded here so the limitation is explicit rather
    /// than assumed covered. Detecting it needs a busy-time reference (#1036).
    #[test]
    fn fake_vpmu_is_not_detected_by_time_alone() {
        assert_eq!(
            judge(true, 1_027_487_719, 1_027_487_719, None),
            Judgement::Live
        );
    }

    #[test]
    fn a_detached_group_is_retired() {
        // DETACH_GROUP on CPU offline: a member is missing from the group read.
        assert_eq!(judge(false, 10, 10, Some((5, 5))), Judgement::Retired);
        assert_eq!(judge(false, 10, 10, None), Judgement::Retired);
    }

    #[test]
    fn frozen_enabled_time_after_running_is_retired() {
        // State OFF or ERROR: neither time advances.
        assert_eq!(judge(true, 100, 90, Some((100, 90))), Judgement::Retired);
    }

    #[test]
    fn a_group_that_never_ran_is_not_retired() {
        // Frozen at zero running time: reported, not reopened in a loop.
        assert_eq!(judge(true, 0, 0, None), Judgement::NeverRan);
        assert_eq!(judge(true, 7, 0, Some((7, 0))), Judgement::NeverRan);
    }

    #[test]
    fn enabled_but_not_running_is_stalled() {
        assert_eq!(judge(true, 200, 90, Some((100, 90))), Judgement::Stalled);
    }

    #[test]
    fn advancing_times_are_live() {
        assert_eq!(judge(true, 200, 190, Some((100, 90))), Judgement::Live);
        assert_eq!(judge(true, 200, 190, None), Judgement::Live);
    }

    #[test]
    fn offsets_keep_the_published_counter_monotonic_across_a_reopen() {
        let mut offsets = Offsets::new(2);
        let mut out = Vec::new();

        offsets.apply(&[1_000, 400], &mut out);
        assert_eq!(out, [1_000, 400]);

        // CPU offline: the retired read carries the final counts.
        offsets.apply(&[1_500, 600], &mut out);
        assert_eq!(out, [1_500, 600]);
        offsets.retire(&[1_500, 600]);

        // The reopened events count from zero.
        offsets.apply(&[0, 0], &mut out);
        assert_eq!(out, [1_500, 600]);
        offsets.apply(&[250, 100], &mut out);
        assert_eq!(out, [1_750, 700]);

        // A second cycle adds to the first.
        offsets.retire(&[300, 120]);
        offsets.apply(&[10, 5], &mut out);
        assert_eq!(out, [1_810, 725]);
    }
}
