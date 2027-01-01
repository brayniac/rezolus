// Which programs run `sched_process_exit`, `sched_process_exec`,
// `softirq_entry` and `softirq_exit`.
//
// Exit and exec each have three: a classic tracepoint program (`_tp`), a
// `tp_btf` program (`_btf`) and a `raw_tp` program (`_raw`), sharing one
// handler in mod.bpf.c. Exactly one of each hook's three is loaded.
//
// From 7.0 a `tp_btf` or `raw_tp` program runs preemptible (7.0
// `include/linux/tracepoint.h:305`; 6.19 `:284` still disables preemption
// around a tracepoint's probes), and a run preempted at these hooks makes
// the program skip every other run on that CPU until it resumes. A classic
// program runs with preemption off: from 7.0 the perf path disables it
// (include/trace/perf.h:74). So from 7.0 the classic program is loaded
// wherever tracefs lists the events. Before 7.0 the `tp_btf` and `raw_tp`
// programs do not skip this way, and the classic one would cost more per
// event and share the global `bpf_prog_active` guard (see the comment above
// the programs in mod.bpf.c), so the `tp_btf` program is loaded with kernel
// BTF, else the `raw_tp` program. So is it where the release cannot be read
// or parsed.
//
// The change in 7.0 is in inline tracepoint macros and leaves no function,
// symbol or type to test for, so the choice is by release. A kernel before
// 7.0 with the change backported keeps the `tp_btf` or `raw_tp` program, can
// miss exits as 7.0 with those programs does, and shows it in that program's
// `rezolus_bpf_recursion_misses`.
//
// A classic program attaches by the event's id in tracefs, which an agent in
// a container may not have mounted. There the `tp_btf` program is loaded
// with kernel BTF, else the `raw_tp` program.
//
// A classic program also needs `perf_event_open`, which libbpf uses to attach
// it. Where that is refused but `bpf()` is allowed, the attach fails, nothing
// falls back to the other programs, and the sampler reads degraded (an
// undeclared program is required, `sampler_status.rs`).
//
// Softirq entry and exit each have a `tp_btf` and a `raw_tp` program, on
// every kernel: the `tp_btf` one where kernel BTF describes both
// tracepoints, else the `raw_tp` one.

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
    /// The running kernel's `(major, minor)` (`kernel_release`), or `None`
    /// when `/proc/sys/kernel/osrelease` cannot be read or parsed.
    pub release: Option<(u32, u32)>,
}

/// The first release whose tracepoints call their probes with preemption on
/// (7.0 `include/linux/tracepoint.h:305`), where a `tp_btf` or `raw_tp` exit
/// or exec program can be preempted and skip other runs.
const CLASSIC_FROM: (u32, u32) = (7, 0);

/// The programs to load for exit and exec on `kernel`, as (exit, exec).
pub(super) fn lifecycle_programs(kernel: Kernel) -> (&'static str, &'static str) {
    let classic = kernel.classic && kernel.release.is_some_and(|r| r >= CLASSIC_FROM);
    let i = if classic {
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

/// The tracepoints the softirq programs attach to.
pub(super) const SOFTIRQ_TRACEPOINTS: [&str; 2] = ["softirq_entry", "softirq_exit"];

/// The softirq programs, as (entry, exit), by kind.
const SOFTIRQ_BTF: [&str; 2] = ["handle__softirq_entry_btf", "handle__softirq_exit_btf"];
const SOFTIRQ_RAW: [&str; 2] = ["handle__softirq_entry_raw", "handle__softirq_exit_raw"];

/// The softirq programs not to load: the `raw_tp` ones when kernel BTF
/// describes both tracepoints (`kernel_btf_has_tracepoints`), else the
/// `tp_btf` ones.
pub(super) fn unused_softirq_programs(btf_tracepoints: bool) -> [&'static str; 2] {
    if btf_tracepoints {
        SOFTIRQ_RAW
    } else {
        SOFTIRQ_BTF
    }
}

/// Whether libbpf can find the id of every one of `events` (`category/name`)
/// under the tracefs root it would use, which is what a classic tracepoint
/// program needs to attach.
// Called only from the Linux sampler; the tests on other platforms do not.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn classic_tracepoints_available(events: &[&str]) -> bool {
    events_listed_under(
        std::path::Path::new(DEBUGFS_TRACING),
        std::path::Path::new(TRACEFS),
        events,
    )
}

/// [`classic_tracepoints_available`] with the two roots given: the events
/// are looked up under `debugfs_tracing` when it exists, even if they are
/// only under `tracefs`, since libbpf does not look further.
fn events_listed_under(
    debugfs_tracing: &std::path::Path,
    tracefs: &std::path::Path,
    events: &[&str],
) -> bool {
    let root = if debugfs_tracing.exists() {
        debugfs_tracing
    } else {
        tracefs
    };
    events_listed(root, events)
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

    const CLASSIC: (&str, &str) = (
        "handle__sched_process_exit_tp",
        "handle__sched_process_exec_tp",
    );
    const BTF: (&str, &str) = (
        "handle__sched_process_exit_btf",
        "handle__sched_process_exec_btf",
    );
    const RAW: (&str, &str) = (
        "handle__sched_process_exit_raw",
        "handle__sched_process_exec_raw",
    );

    /// The other programs, with BTF or without.
    fn others(btf: bool) -> (&'static str, &'static str) {
        if btf {
            BTF
        } else {
            RAW
        }
    }

    const RELEASES: [Option<(u32, u32)>; 7] = [
        None,
        Some((5, 8)),
        Some((5, 16)),
        Some((6, 12)),
        Some((6, 19)),
        Some((7, 0)),
        Some((7, 4)),
    ];

    fn every_kernel() -> impl Iterator<Item = Kernel> {
        RELEASES.into_iter().flat_map(|release| {
            [(true, true), (true, false), (false, true), (false, false)]
                .into_iter()
                .map(move |(classic, btf)| Kernel {
                    classic,
                    btf,
                    release,
                })
        })
    }

    #[test]
    fn from_7_0_the_classic_programs_load_wherever_tracefs_lists_the_events() {
        for release in [(7, 0), (7, 4), (8, 0)] {
            for btf in [true, false] {
                assert_eq!(
                    lifecycle_programs(Kernel {
                        classic: true,
                        btf,
                        release: Some(release),
                    }),
                    CLASSIC,
                    "release: {release:?}, btf: {btf}"
                );
            }
        }
    }

    /// Before 7.0 a tracepoint's probes run with preemption off, so the
    /// `tp_btf` and `raw_tp` programs do not skip, and the classic one would
    /// only cost more.
    #[test]
    fn before_7_0_the_other_programs_load_though_tracefs_lists_the_events() {
        for release in [(6, 19), (6, 12), (5, 16), (5, 15), (5, 8), (4, 19)] {
            for btf in [true, false] {
                assert_eq!(
                    lifecycle_programs(Kernel {
                        classic: true,
                        btf,
                        release: Some(release),
                    }),
                    others(btf),
                    "release: {release:?}, btf: {btf}"
                );
            }
        }
    }

    #[test]
    fn an_unknown_release_loads_the_other_programs() {
        for btf in [true, false] {
            assert_eq!(
                lifecycle_programs(Kernel {
                    classic: true,
                    btf,
                    release: None,
                }),
                others(btf),
                "btf: {btf}"
            );
        }
    }

    #[test]
    fn without_tracefs_the_tp_btf_programs_load_with_btf() {
        for release in RELEASES {
            assert_eq!(
                lifecycle_programs(Kernel {
                    classic: false,
                    btf: true,
                    release,
                }),
                BTF,
                "release: {release:?}"
            );
        }
    }

    #[test]
    fn without_tracefs_or_btf_the_raw_tp_programs_load() {
        for release in RELEASES {
            assert_eq!(
                lifecycle_programs(Kernel {
                    classic: false,
                    btf: false,
                    release,
                }),
                RAW,
                "release: {release:?}"
            );
        }
    }

    /// The softirq programs are `tp_btf` where kernel BTF describes both
    /// tracepoints and `raw_tp` elsewhere, on every release: their choice
    /// does not read the release or tracefs.
    #[test]
    fn the_softirq_programs_are_tp_btf_with_btf_else_raw_tp() {
        assert_eq!(
            unused_softirq_programs(true),
            ["handle__softirq_entry_raw", "handle__softirq_exit_raw"]
        );
        assert_eq!(
            unused_softirq_programs(false),
            ["handle__softirq_entry_btf", "handle__softirq_exit_btf"]
        );
    }

    /// Each softirq program is in mod.bpf.c, attached to the hook its name
    /// says, and no classic softirq program is left: it would share the
    /// global guard with the classic exit and exec programs.
    #[test]
    fn the_softirq_programs_are_in_the_bpf_source() {
        let source = include_str!("mod.bpf.c");
        for (kind, programs) in [("tp_btf", SOFTIRQ_BTF), ("raw_tp", SOFTIRQ_RAW)] {
            for (tracepoint, program) in SOFTIRQ_TRACEPOINTS.iter().zip(programs) {
                let head = format!("SEC(\"{kind}/{tracepoint}\")\nint {program}(");
                assert!(source.contains(&head), "mod.bpf.c lacks {head:?}");
            }
        }
        assert!(!source.contains("SEC(\"tracepoint/irq/"));
    }

    /// Exactly one program of each hook stays loaded: two would run the
    /// handler twice per event, none would lose every exit or exec.
    #[test]
    fn every_other_program_is_disabled() {
        for kernel in every_kernel() {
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

    /// The body of the program `head` opens in mod.bpf.c, up to its closing
    /// brace at the start of a line.
    fn program_body<'a>(source: &'a str, head: &str) -> &'a str {
        let start = source.find(head).expect("program in mod.bpf.c") + head.len();
        let len = source[start..].find("\n}\n").expect("program ends");
        &source[start..start + len]
    }

    /// Each program calls the handler of its own hook, so swapping two
    /// handlers (entry for exit, exit for exec) fails here rather than in a
    /// kernel.
    #[test]
    fn each_program_calls_its_own_handler() {
        let source = include_str!("mod.bpf.c");
        let sections = [
            "tp_btf/softirq_entry",
            "tp_btf/softirq_exit",
            "raw_tp/softirq_entry",
            "raw_tp/softirq_exit",
            "tracepoint/sched/sched_process_exit",
            "tp_btf/sched_process_exit",
            "raw_tp/sched_process_exit",
            "tracepoint/sched/sched_process_exec",
            "tp_btf/sched_process_exec",
            "raw_tp/sched_process_exec",
        ];
        let programs = SOFTIRQ_BTF
            .iter()
            .chain(SOFTIRQ_RAW.iter())
            .chain(EXIT.iter())
            .chain(EXEC.iter());
        let others = [
            "account_softirq_entry(",
            "account_softirq_exit(",
            "account__sched_process_exit(",
            "account__sched_process_exec(",
        ];
        for (section, program) in sections.into_iter().zip(programs) {
            let handler = if section.ends_with("softirq_entry") {
                "account_softirq_entry("
            } else if section.ends_with("softirq_exit") {
                "account_softirq_exit("
            } else if section.ends_with("sched_process_exit") {
                "account__sched_process_exit("
            } else {
                "account__sched_process_exec("
            };
            let body = program_body(source, &format!("SEC(\"{section}\")\nint {program}("));
            assert!(body.contains(handler), "{program} does not call {handler}");
            for other in others.iter().filter(|other| **other != handler) {
                assert!(!body.contains(other), "{program} calls {other}");
            }
        }
    }

    /// The roots libbpf reads, as its `tracefs_path` names them.
    #[test]
    fn the_roots_are_libbpfs() {
        assert_eq!(DEBUGFS_TRACING, "/sys/kernel/debug/tracing");
        assert_eq!(TRACEFS, "/sys/kernel/tracing");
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

    fn both_events() -> tempfile::TempDir {
        tracefs_with(&[
            ("sched/sched_process_exit", "311\n"),
            ("sched/sched_process_exec", "312\n"),
        ])
    }

    #[test]
    fn the_events_are_read_from_debugfs_when_it_exists() {
        let debugfs = both_events();
        let tracefs = tempfile::tempdir().unwrap();
        assert!(events_listed_under(
            debugfs.path(),
            tracefs.path(),
            &LIFECYCLE_EVENTS
        ));
    }

    /// libbpf does not look past an existing debugfs `tracing` directory.
    #[test]
    fn an_existing_debugfs_without_the_events_hides_tracefs() {
        let debugfs = tempfile::tempdir().unwrap();
        let tracefs = both_events();
        assert!(!events_listed_under(
            debugfs.path(),
            tracefs.path(),
            &LIFECYCLE_EVENTS
        ));
    }

    #[test]
    fn the_events_are_read_from_tracefs_without_debugfs() {
        let scratch = tempfile::tempdir().unwrap();
        let debugfs = scratch.path().join("absent");
        let tracefs = both_events();
        assert!(events_listed_under(
            &debugfs,
            tracefs.path(),
            &LIFECYCLE_EVENTS
        ));
        let empty = tempfile::tempdir().unwrap();
        assert!(!events_listed_under(
            &debugfs,
            empty.path(),
            &LIFECYCLE_EVENTS
        ));
    }

    #[test]
    fn the_events_are_listed_when_each_has_an_id() {
        let root = both_events();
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
