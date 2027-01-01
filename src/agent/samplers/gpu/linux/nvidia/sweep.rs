//! The parts of the `gpu_nvidia` sweep that make no NVML call: the sweep's
//! interval, its dispatch to the blocking pool, and the buffer that holds a
//! sweep's values until the sweep publishes them together.
//!
//! This file uses neither NVML nor metriken types, so that its tests build on
//! every platform: `gpu/mod.rs` also compiles it as a test module where the
//! Linux sampler is not built.

use crate::agent::samplers::blocking::{recover_lock, BlockingWorker};
use crate::agent::Config;

use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;

pub const NAME: &str = "gpu_nvidia";

/// Built-in sweep cadence when `[samplers.gpu_nvidia] interval` is unset.
///
/// One second is the interval recordings are usually taken at. A sweep of
/// one L4 takes about 52 ms, and eight GPUs would take about 0.42 s if the
/// cost scales per GPU (not measured), so a consumer polling every second
/// still gets a new sweep on every poll. A shorter interval would make
/// the sweep run back to back on large hosts for values (clocks, power,
/// memory, PCIe) that a 1 s recording cannot resolve more finely anyway.
pub const DEFAULT_READ_INTERVAL: Duration = Duration::from_secs(1);

/// The sweep interval: `[samplers.gpu_nvidia] interval`, else
/// `[defaults] interval`, else [`DEFAULT_READ_INTERVAL`].
pub fn read_interval(config: &Config) -> Duration {
    config
        .sampler_interval(NAME)
        .unwrap_or(DEFAULT_READ_INTERVAL)
}

/// Dispatch `sweep` over `state` to the blocking pool when `worker` admits
/// one, and return without waiting for it. `None` when no sweep is due or one
/// is still running; the handle is only for tests.
pub fn dispatch<S, F>(
    worker: &BlockingWorker,
    state: &Arc<Mutex<S>>,
    sweep: F,
) -> Option<JoinHandle<()>>
where
    S: Send + 'static,
    F: FnOnce(&mut S) + Send + 'static,
{
    let permit = worker.try_acquire()?;
    let state = state.clone();
    Some(permit.spawn(move || sweep(&mut recover_lock(NAME, &state))))
}

/// A metric group the sweep writes by GPU index.
pub trait Group<T> {
    fn write(&self, id: usize, value: T);
}

/// One sweep's values, held until [`Collected::publish`] writes them.
///
/// The pass that dispatches a sweep builds its snapshot while that sweep
/// runs, so a value written as soon as NVML returned it could be read beside
/// the previous sweep's values, and a counter could be seen to advance by
/// nothing on one pass and by two sweeps on the next.
pub struct Collected<'a, C: ?Sized, G: ?Sized, V> {
    counters: Vec<(&'a C, usize, u64)>,
    gauges: Vec<(&'a G, usize, i64)>,
    video: Vec<(usize, V)>,
}

impl<'a, C, G, V> Collected<'a, C, G, V>
where
    C: Group<u64> + ?Sized,
    G: Group<i64> + ?Sized,
{
    pub fn new() -> Self {
        Self {
            counters: Vec::new(),
            gauges: Vec::new(),
            video: Vec::new(),
        }
    }

    pub fn counter(&mut self, group: &'a C, id: usize, value: u64) {
        self.counters.push((group, id, value));
    }

    pub fn gauge(&mut self, group: &'a G, id: usize, value: i64) {
        self.gauges.push((group, id, value));
    }

    pub fn video(&mut self, id: usize, readings: V) {
        self.video.push((id, readings));
    }

    /// Write every collected value, in the order collected within each kind,
    /// the video readings through `write_video`.
    pub fn publish(self, write_video: impl Fn(usize, &V)) {
        for (group, id, value) in self.counters {
            group.write(id, value);
        }
        for (group, id, value) in self.gauges {
            group.write(id, value);
        }
        for (id, readings) in &self.video {
            write_video(*id, readings);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::samplers::blocking::Cadence;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    fn config(toml: &str) -> Config {
        toml::from_str(toml).expect("valid config")
    }

    #[test]
    fn the_interval_is_the_samplers_key_then_the_default_key_then_one_second() {
        assert_eq!(read_interval(&config("")), Duration::from_secs(1));
        assert_eq!(
            read_interval(&config("[samplers.gpu_nvidia]\ninterval = \"250ms\"\n")),
            Duration::from_millis(250)
        );
        assert_eq!(
            read_interval(&config("[defaults]\ninterval = \"5s\"\n")),
            Duration::from_secs(5)
        );
        assert_eq!(
            read_interval(&config(
                "[defaults]\ninterval = \"5s\"\n[samplers.gpu_nvidia]\ninterval = \"2s\"\n"
            )),
            Duration::from_secs(2)
        );
        // Another sampler's key is not this one's.
        assert_eq!(
            read_interval(&config("[samplers.gpu_amd_sysfs]\ninterval = \"5s\"\n")),
            Duration::from_secs(1)
        );
    }

    #[tokio::test]
    async fn dispatch_returns_while_the_sweep_runs_and_starts_no_second_one() {
        let worker = BlockingWorker::new(NAME, Duration::ZERO, Cadence::FromDispatch);
        let (release, wait) = mpsc::channel::<()>();
        let returned = Arc::new(AtomicBool::new(false));
        // The sweep records whether dispatch had returned before it finished.
        let state = Arc::new(Mutex::new((wait, None::<bool>, 0u32)));

        let flag = returned.clone();
        let first = dispatch(&worker, &state, move |(wait, saw_return, runs)| {
            *runs += 1;
            // Time out rather than hang if dispatch waits for the sweep.
            let released = wait.recv_timeout(Duration::from_secs(10)).is_ok();
            *saw_return = Some(released && flag.load(Ordering::SeqCst));
        })
        .expect("a first sweep is due");
        returned.store(true, Ordering::SeqCst);

        // With an interval of zero only the running sweep keeps this one out.
        assert!(worker.is_running());
        assert!(dispatch(&worker, &state, |(_, _, runs)| *runs += 1).is_none());

        release.send(()).unwrap();
        first.await.unwrap();
        let state = state.lock().unwrap();
        assert_eq!(state.1, Some(true), "dispatch waited for the sweep");
        assert_eq!(state.2, 1, "a second sweep ran");
    }

    #[derive(Default)]
    struct Fake<T>(Mutex<Vec<(usize, T)>>);

    impl<T> Group<T> for Fake<T> {
        fn write(&self, id: usize, value: T) {
            self.0.lock().unwrap().push((id, value));
        }
    }

    #[test]
    fn collected_values_are_written_only_when_published() {
        let energy = Fake::<u64>::default();
        let power = Fake::<i64>::default();
        let video = Fake::<&str>::default();

        let mut collected = Collected::new();
        collected.counter(&energy, 0, 72_000);
        collected.gauge(&power, 0, 72);
        collected.counter(&energy, 1, 5);
        collected.video(1, "none");
        assert!(energy.0.lock().unwrap().is_empty());
        assert!(power.0.lock().unwrap().is_empty());

        collected.publish(|id, readings| video.write(id, *readings));
        assert_eq!(*energy.0.lock().unwrap(), vec![(0, 72_000), (1, 5)]);
        assert_eq!(*power.0.lock().unwrap(), vec![(0, 72)]);
        assert_eq!(*video.0.lock().unwrap(), vec![(1, "none")]);
    }
}
