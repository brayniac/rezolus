//! Which programs run `sched_process_exit` and `sched_process_exec`.
//!
//! Each hook has three: a classic tracepoint program (`_tp`), a `tp_btf`
//! program (`_btf`) and a `raw_tp` program (`_raw`), sharing one handler in
//! mod.bpf.c. Exactly one of each hook's three is loaded.
//!
//! The classic program is loaded wherever it can attach, on every kernel.
//! From 7.0 a `tp_btf` or `raw_tp` program runs preemptible, and a run
//! preempted at these hooks makes the program skip every other run on that
//! CPU until it resumes; the perf path that runs a classic program keeps
//! preemption off on every kernel. The change is in inline tracepoint macros
//! (7.0 `include/linux/tracepoint.h:305`) and leaves no function, symbol or
//! type to test for, so choosing by it would mean choosing by kernel version,
//! which a backport defeats. Before 7.0 the classic program costs a little
//! more per exit and exec and shares the global `bpf_prog_active` guard (see
//! the comment above the programs in mod.bpf.c); exits and execs are rare
//! enough for that cost not to decide it.
//!
//! A classic program attaches by the event's id in tracefs, which an agent in
//! a container may not have mounted. There the `tp_btf` program is loaded
//! with kernel BTF, else the `raw_tp` program, as before.

/// The tracefs root libbpf reads a classic tracepoint's id from: debugfs's
/// `tracing` directory when it exists, else `/sys/kernel/tracing`
/// (`tracefs_path` in libbpf.c).
const DEBUGFS_TRACING: &str = "/sys/kernel/debug/tracing";
const TRACEFS: &str = "/sys/kernel/tracing";

/// The classic tracepoint events the `_tp` programs attach to.
pub(super) const LIFECYCLE_EVENTS: [&str; 2] =
    ["sched/sched_process_exit", "sched/sched_process_exec"];

/// The three programs of each hook, in the order (classic, `tp_btf`,
/// `raw_tp`).
const EXIT: [&str; 3] = [
    "handle__sched_process_exit_tp",
    "handle__sched_process_exit_btf",
    "handle__sched_process_exit_raw",
];
const EXEC: [&str; 3] = [
    "handle__sched_process_exec_tp",
    "handle__sched_process_exec_btf",
    "handle__sched_process_exec_raw",
];

/// What the running kernel offers these hooks.
#[derive(Clone, Copy, Debug)]
pub(super) struct Kernel {
    /// tracefs lists both events, so the classic programs can attach
    /// ([`classic_tracepoints_available`]).
    pub classic: bool,
    /// The kernel exposes its own BTF, so a `tp_btf` program can load
    /// (`kernel_has_btf`).
    pub btf: bool,
}

/// The programs to load for exit and exec on `kernel`, as (exit, exec).
pub(super) fn lifecycle_programs(kernel: Kernel) -> (&'static str, &'static str) {
    let i = if kernel.classic {
        0
    } else if kernel.btf {
        1
    } else {
        2
    };
    (EXIT[i], EXEC[i])
}

/// The exit and exec programs not to load on `kernel`: every one but those
/// [`lifecycle_programs`] picks.
pub(super) fn unused_lifecycle_programs(kernel: Kernel) -> Vec<&'static str> {
    let (exit, exec) = lifecycle_programs(kernel);
    EXIT.iter()
        .chain(EXEC.iter())
        .copied()
        .filter(|p| *p != exit && *p != exec)
        .collect()
}

/// Whether libbpf can find the id of every one of `events` (`category/name`)
/// under the tracefs root it would use, which is what a classic tracepoint
/// program needs to attach.
// Called only from the Linux sampler; the tests on other platforms do not.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn classic_tracepoints_available(events: &[&str]) -> bool {
    let root = tracefs_root(std::path::Path::new(DEBUGFS_TRACING).exists());
    events_listed(std::path::Path::new(root), events)
}

/// The root libbpf picks: `DEBUGFS_TRACING` when it exists, even if the
/// events are only under `TRACEFS`, since libbpf does not look further.
fn tracefs_root(debugfs_tracing_exists: bool) -> &'static str {
    if debugfs_tracing_exists {
        DEBUGFS_TRACING
    } else {
        TRACEFS
    }
}

fn events_listed(root: &std::path::Path, events: &[&str]) -> bool {
    events.iter().all(|event| {
        let id = root.join("events").join(event).join("id");
        std::fs::read_to_string(&id).is_ok_and(|s| s.trim().parse::<u32>().is_ok())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Kernel; 4] = [
        Kernel {
            classic: true,
            btf: true,
        },
        Kernel {
            classic: true,
            btf: false,
        },
        Kernel {
            classic: false,
            btf: true,
        },
        Kernel {
            classic: false,
            btf: false,
        },
    ];

    #[test]
    fn the_classic_programs_load_wherever_tracefs_lists_the_events() {
        for btf in [true, false] {
            assert_eq!(
                lifecycle_programs(Kernel { classic: true, btf }),
                (
                    "handle__sched_process_exit_tp",
                    "handle__sched_process_exec_tp"
                ),
                "btf: {btf}"
            );
        }
    }

    #[test]
    fn without_tracefs_the_tp_btf_programs_load_with_btf() {
        assert_eq!(
            lifecycle_programs(Kernel {
                classic: false,
                btf: true
            }),
            (
                "handle__sched_process_exit_btf",
                "handle__sched_process_exec_btf"
            )
        );
    }

    #[test]
    fn without_tracefs_or_btf_the_raw_tp_programs_load() {
        assert_eq!(
            lifecycle_programs(Kernel {
                classic: false,
                btf: false
            }),
            (
                "handle__sched_process_exit_raw",
                "handle__sched_process_exec_raw"
            )
        );
    }

    /// Exactly one program of each hook stays loaded: two would run the
    /// handler twice per event, none would lose every exit or exec.
    #[test]
    fn every_other_program_is_disabled() {
        for kernel in ALL {
            let (exit, exec) = lifecycle_programs(kernel);
            let disabled = unused_lifecycle_programs(kernel);
            assert_eq!(disabled.len(), 4, "{kernel:?}");
            for program in EXIT.iter().chain(EXEC.iter()) {
                let loaded = *program == exit || *program == exec;
                assert_eq!(disabled.contains(program), !loaded, "{kernel:?}: {program}");
            }
        }
    }

    /// Each name is a program in mod.bpf.c, attached to the hook its name
    /// says, and the classic programs to the events tracefs is checked for.
    #[test]
    fn the_programs_are_in_the_bpf_source() {
        let source = include_str!("mod.bpf.c");
        let sections = [
            "tracepoint/sched/sched_process_exit",
            "tp_btf/sched_process_exit",
            "raw_tp/sched_process_exit",
            "tracepoint/sched/sched_process_exec",
            "tp_btf/sched_process_exec",
            "raw_tp/sched_process_exec",
        ];
        for (section, program) in sections.iter().zip(EXIT.iter().chain(EXEC.iter())) {
            let head = format!("SEC(\"{section}\")\nint {program}(");
            assert!(source.contains(&head), "mod.bpf.c lacks {head:?}");
        }
        for event in LIFECYCLE_EVENTS {
            let head = format!("SEC(\"tracepoint/{event}\")");
            assert!(source.contains(&head), "mod.bpf.c lacks {head:?}");
        }
    }

    #[test]
    fn libbpf_reads_debugfs_when_it_exists() {
        assert_eq!(tracefs_root(true), "/sys/kernel/debug/tracing");
        assert_eq!(tracefs_root(false), "/sys/kernel/tracing");
    }

    fn tracefs_with(events: &[(&str, &str)]) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        for (event, id) in events {
            let dir = root.path().join("events").join(event);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("id"), id).unwrap();
        }
        root
    }

    #[test]
    fn the_events_are_listed_when_each_has_an_id() {
        let root = tracefs_with(&[
            ("sched/sched_process_exit", "311\n"),
            ("sched/sched_process_exec", "312\n"),
        ]);
        assert!(events_listed(root.path(), &LIFECYCLE_EVENTS));
    }

    #[test]
    fn one_missing_event_is_not_listed() {
        let root = tracefs_with(&[("sched/sched_process_exit", "311\n")]);
        assert!(!events_listed(root.path(), &LIFECYCLE_EVENTS));
        let empty = tempfile::tempdir().unwrap();
        assert!(!events_listed(empty.path(), &LIFECYCLE_EVENTS));
    }

    #[test]
    fn an_id_that_is_not_a_number_is_not_listed() {
        let root = tracefs_with(&[
            ("sched/sched_process_exit", "311\n"),
            ("sched/sched_process_exec", ""),
        ]);
        assert!(!events_listed(root.path(), &LIFECYCLE_EVENTS));
    }
}
