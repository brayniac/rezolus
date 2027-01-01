//! Times ext4's request-path operations from the calling thread's side using
//! BPF and traces:
//! * `ext4_sync_file_enter` / `ext4_sync_file_exit` — fsync and fdatasync
//! * `ext4_unlink_enter` / `ext4_unlink_exit` — unlink
//! * `fentry`/`fexit` on `ext4_file_write_iter` — write, with bytes written
//! * `fentry`/`fexit` on `ext4_rename2` — rename
//! * `fentry`/`fexit` on `ext4_lookup` — lookup of a name not in the dentry
//!   cache; off with `lookup = false`, since it can be the most frequent
//! * `fentry`/`fexit` on `ext4_create` — regular-file create (open with
//!   `O_CREAT` of a new name, or `mknod` of a regular file; not `O_TMPFILE`,
//!   other `mknod`, `symlink` or `link`)
//! * `fentry`/`fexit` on `ext4_mkdir` — mkdir
//!
//! And produces these stats:
//! * `ext4_op_latency{op}` — host-wide histograms
//! * `ext4_ops{op}`, `ext4_op_time{op}`, `ext4_op_errors{op}`,
//!   `ext4_write_bytes` — per filesystem (`mount`, `fstype`, `devnum`,
//!   `block_device`, plus `mount="other"`), as `ext4_journal`'s counters are
//! * `cgroup_ext4_ops{op}`, `cgroup_ext4_op_time{op}` — per cgroup of the
//!   calling thread: the time request threads are held inside the filesystem.
//!   Only with `cgroup_attribution = true`: the per-cgroup path is half the
//!   end hook's cost (265 of 535 ns), so it is off by default
//!
//! `ext4_op_time / ext4_ops` is the mean latency per filesystem, and
//! `ext4_write_bytes` is the first term of the write-amplification chain the
//! ext4 dashboard's Write Path group draws (bytes written, pages written back,
//! journal blocks logged, device bytes).
//!
//! **Opt-in**: both probes of a pair run on the request path, once per call,
//! so this is the most expensive of the ext4 samplers (measured in the journal
//! entry). It is in the config's `OPT_IN_SAMPLERS`, so `[defaults]` never
//! enables it; only `[samplers.ext4_ops] enabled = true` does. Lookup is a
//! part (`lookup = false` leaves its pair unloaded): it runs on every
//! dentry-cache miss, which on a directory tree larger than the cache is
//! more often than any other operation here.
//!
//! Kernel support: the start timestamp is in task local storage
//! (`BPF_MAP_TYPE_TASK_STORAGE`, usable from tracing programs since 5.12),
//! the functions are `fentry`/`fexit` on ext4 functions (module BTF where
//! ext4 is a module, 5.11), and the fsync and unlink tracepoints are `tp_btf`
//! only, with no `raw_tp` twin, because a kernel old enough to lack the BTF
//! for them cannot load the rest either. So the floor is 5.12. A trampoline
//! program reads arguments and the return value by position, so each exit
//! program is loaded only on the signature it was written for, from BTF:
//! `ext4_rename2` with six arguments; `ext4_lookup` with three;
//! `ext4_create` with five (5.12 to 7.2) or four (7.3 on, `excl` removed),
//! one exit program each; `ext4_mkdir` with four, returning `int` (through
//! 6.14) or `struct dentry *` (6.15 on), one exit program each. Where fentry
//! cannot attach to a function (`kernel_can_fentry`: not in BTF, or aarch64
//! before 6.4) or its signature is none of these, that operation's programs
//! are not loaded and are listed in the sampler's status as unsupported,
//! and its counters (and, for write, `ext4_write_bytes`) are absent and its
//! `ext4_op_latency` has no samples, as with `lookup = false`. See
//! docs/journal/2026-09-28-filesystem-telemetry-gaps.md (C5, C6) and
//! docs/journal/2026-12-31-ext4-directory-operations.md.

const NAME: &str = "ext4_ops";

mod bpf {
    include!(concat!(env!("OUT_DIR"), "/ext4_ops.bpf.rs"));
}

mod stats;

use bpf::*;
use stats::*;

use crate::agent::*;

use metriken::{CounterGroup, RwLockCounterHistogram};
use std::sync::Arc;

unsafe impl plain::Plain for bpf::types::cgroup_info {}
impl_cgroup_info!(bpf::types::cgroup_info);

/// The tracepoints the fsync and unlink pairs attach to. All four or nothing:
/// a `tp_btf` target missing from BTF fails the whole skeleton at load.
const TRACEPOINTS: &[&str] = &[
    "ext4_sync_file_enter",
    "ext4_sync_file_exit",
    "ext4_unlink_enter",
    "ext4_unlink_exit",
];

/// What a filesystem slot means, published when the mount table changes.
static FS_IDENTITY: metriken::group::SlotIdentity =
    metriken::group::SlotIdentity::grouped(FS_IDENTITY_GROUPS);

static FS_IDENTITY_GROUPS: &[&[&dyn metriken::group::SlotMetadata]] = &[&[
    &EXT4_OPS_FSYNC,
    &EXT4_OPS_UNLINK,
    &EXT4_OPS_WRITE,
    &EXT4_OPS_RENAME,
    &EXT4_OPS_LOOKUP,
    &EXT4_OPS_CREATE,
    &EXT4_OPS_MKDIR,
    &EXT4_OP_TIME_FSYNC,
    &EXT4_OP_TIME_UNLINK,
    &EXT4_OP_TIME_WRITE,
    &EXT4_OP_TIME_RENAME,
    &EXT4_OP_TIME_LOOKUP,
    &EXT4_OP_TIME_CREATE,
    &EXT4_OP_TIME_MKDIR,
    &EXT4_OP_ERRORS_FSYNC,
    &EXT4_OP_ERRORS_UNLINK,
    &EXT4_OP_ERRORS_WRITE,
    &EXT4_OP_ERRORS_RENAME,
    &EXT4_OP_ERRORS_LOOKUP,
    &EXT4_OP_ERRORS_CREATE,
    &EXT4_OP_ERRORS_MKDIR,
    &EXT4_WRITE_BYTES,
]];

/// What a cgroup slot means, published as the BPF side discovers cgroups.
static CGROUP_IDENTITY: metriken::group::SlotIdentity =
    metriken::group::SlotIdentity::grouped(CGROUP_IDENTITY_GROUPS);

static CGROUP_IDENTITY_GROUPS: &[&[&dyn metriken::group::SlotMetadata]] = &[&[
    &CGROUP_EXT4_OPS_FSYNC,
    &CGROUP_EXT4_OPS_UNLINK,
    &CGROUP_EXT4_OPS_WRITE,
    &CGROUP_EXT4_OPS_RENAME,
    &CGROUP_EXT4_OPS_LOOKUP,
    &CGROUP_EXT4_OPS_CREATE,
    &CGROUP_EXT4_OPS_MKDIR,
    &CGROUP_EXT4_OP_TIME_FSYNC,
    &CGROUP_EXT4_OP_TIME_UNLINK,
    &CGROUP_EXT4_OP_TIME_WRITE,
    &CGROUP_EXT4_OP_TIME_RENAME,
    &CGROUP_EXT4_OP_TIME_LOOKUP,
    &CGROUP_EXT4_OP_TIME_CREATE,
    &CGROUP_EXT4_OP_TIME_MKDIR,
]];

/// One operation: its `op` label and everything the sampler registers for
/// it. The order is the `OP_*` order in mod.bpf.c, which indexes the
/// per-filesystem counter runs and the program's per-operation slots.
struct Op {
    /// The `op` label; the tests check each metric in the row carries it.
    /// The programs of the op are required under the capability
    /// "<name> latency", which is how `measured` finds it.
    name: &'static str,
    ops: &'static CounterGroup,
    time: &'static CounterGroup,
    errors: &'static CounterGroup,
    latency_map: &'static str,
    latency: &'static RwLockCounterHistogram,
    cgroup_ops_map: &'static str,
    cgroup_ops: &'static CounterGroup,
    cgroup_time_map: &'static str,
    cgroup_time: &'static CounterGroup,
}

/// The operations, in `OP_*` order (mod.bpf.c).
static OPS: &[Op] = &[
    Op {
        name: "fsync",
        ops: &EXT4_OPS_FSYNC,
        time: &EXT4_OP_TIME_FSYNC,
        errors: &EXT4_OP_ERRORS_FSYNC,
        latency_map: "fsync_latency",
        latency: &EXT4_OP_LATENCY_FSYNC,
        cgroup_ops_map: "cgroup_ops_fsync",
        cgroup_ops: &CGROUP_EXT4_OPS_FSYNC,
        cgroup_time_map: "cgroup_time_fsync",
        cgroup_time: &CGROUP_EXT4_OP_TIME_FSYNC,
    },
    Op {
        name: "unlink",
        ops: &EXT4_OPS_UNLINK,
        time: &EXT4_OP_TIME_UNLINK,
        errors: &EXT4_OP_ERRORS_UNLINK,
        latency_map: "unlink_latency",
        latency: &EXT4_OP_LATENCY_UNLINK,
        cgroup_ops_map: "cgroup_ops_unlink",
        cgroup_ops: &CGROUP_EXT4_OPS_UNLINK,
        cgroup_time_map: "cgroup_time_unlink",
        cgroup_time: &CGROUP_EXT4_OP_TIME_UNLINK,
    },
    Op {
        name: "write",
        ops: &EXT4_OPS_WRITE,
        time: &EXT4_OP_TIME_WRITE,
        errors: &EXT4_OP_ERRORS_WRITE,
        latency_map: "write_latency",
        latency: &EXT4_OP_LATENCY_WRITE,
        cgroup_ops_map: "cgroup_ops_write",
        cgroup_ops: &CGROUP_EXT4_OPS_WRITE,
        cgroup_time_map: "cgroup_time_write",
        cgroup_time: &CGROUP_EXT4_OP_TIME_WRITE,
    },
    Op {
        name: "rename",
        ops: &EXT4_OPS_RENAME,
        time: &EXT4_OP_TIME_RENAME,
        errors: &EXT4_OP_ERRORS_RENAME,
        latency_map: "rename_latency",
        latency: &EXT4_OP_LATENCY_RENAME,
        cgroup_ops_map: "cgroup_ops_rename",
        cgroup_ops: &CGROUP_EXT4_OPS_RENAME,
        cgroup_time_map: "cgroup_time_rename",
        cgroup_time: &CGROUP_EXT4_OP_TIME_RENAME,
    },
    Op {
        name: "lookup",
        ops: &EXT4_OPS_LOOKUP,
        time: &EXT4_OP_TIME_LOOKUP,
        errors: &EXT4_OP_ERRORS_LOOKUP,
        latency_map: "lookup_latency",
        latency: &EXT4_OP_LATENCY_LOOKUP,
        cgroup_ops_map: "cgroup_ops_lookup",
        cgroup_ops: &CGROUP_EXT4_OPS_LOOKUP,
        cgroup_time_map: "cgroup_time_lookup",
        cgroup_time: &CGROUP_EXT4_OP_TIME_LOOKUP,
    },
    Op {
        name: "create",
        ops: &EXT4_OPS_CREATE,
        time: &EXT4_OP_TIME_CREATE,
        errors: &EXT4_OP_ERRORS_CREATE,
        latency_map: "create_latency",
        latency: &EXT4_OP_LATENCY_CREATE,
        cgroup_ops_map: "cgroup_ops_create",
        cgroup_ops: &CGROUP_EXT4_OPS_CREATE,
        cgroup_time_map: "cgroup_time_create",
        cgroup_time: &CGROUP_EXT4_OP_TIME_CREATE,
    },
    Op {
        name: "mkdir",
        ops: &EXT4_OPS_MKDIR,
        time: &EXT4_OP_TIME_MKDIR,
        errors: &EXT4_OP_ERRORS_MKDIR,
        latency_map: "mkdir_latency",
        latency: &EXT4_OP_LATENCY_MKDIR,
        cgroup_ops_map: "cgroup_ops_mkdir",
        cgroup_ops: &CGROUP_EXT4_OPS_MKDIR,
        cgroup_time_map: "cgroup_time_mkdir",
        cgroup_time: &CGROUP_EXT4_OP_TIME_MKDIR,
    },
];

/// How many per-filesystem counters the bank holds: three runs of the
/// operations and write bytes (`C_WRITE_BYTES + 1` in mod.bpf.c).
const COUNTER_COUNT: usize = 22;

/// Stand-ins for the counters of an operation whose programs are not loaded,
/// one per bank position. They are not registered metrics, so the series of
/// that operation are absent rather than 0, and the bank keeps its layout.
static UNPUBLISHED: [CounterGroup; COUNTER_COUNT] =
    [const { CounterGroup::new(MAX_FILESYSTEMS) }; COUNTER_COUNT];

/// The per-filesystem counters in the order of the C_* indices in
/// mod.bpf.c: the calls of each operation, then the time of each, then the
/// errors of each, then write bytes (the write operation's). The counters of
/// an operation `measured` rejects are `UNPUBLISHED` stand-ins.
fn counters(measured: impl Fn(usize) -> bool) -> Vec<&'static CounterGroup> {
    let write = OPS
        .iter()
        .position(|op| op.name == "write")
        .expect("write is an operation");
    let run = |field: fn(&Op) -> &'static CounterGroup| {
        OPS.iter().enumerate().map(move |(i, op)| (i, field(op)))
    };
    run(|op| op.ops)
        .chain(run(|op| op.time))
        .chain(run(|op| op.errors))
        .chain([(write, &EXT4_WRITE_BYTES)])
        .enumerate()
        .map(|(position, (op, counter))| {
            if measured(op) {
                counter
            } else {
                &UNPUBLISHED[position]
            }
        })
        .collect()
}

/// Whether the programs of `OPS[op]` are loaded: required, rather than
/// disabled by the config or unavailable on this kernel.
fn measured(selection: &crate::agent::bpf::ProgramSelection, op: usize) -> bool {
    let capability = format!("{} latency", OPS[op].name);
    selection
        .required
        .iter()
        .any(|(_, required)| *required == capability)
}

fn handle_cgroup_info(data: &[u8]) -> i32 {
    process_cgroup_info::<bpf::types::cgroup_info>(data, &CGROUP_IDENTITY)
}

/// What the running kernel offers each function-hooked operation, read from
/// BTF: `None` (or `false`) where `fentry` cannot attach to the function,
/// else the function's argument count, and for `ext4_mkdir` whether it
/// returns a pointer.
#[derive(Clone, Copy, Debug, Default)]
struct Signatures {
    write_iter: bool,
    rename: Option<u32>,
    lookup: Option<u32>,
    create: Option<u32>,
    mkdir: Option<(u32, bool)>,
}

impl Signatures {
    fn of_running_kernel() -> Self {
        let arity = |function: &str| {
            Some(function)
                .filter(|function| kernel_can_fentry(function))
                .and_then(kernel_btf_func_arg_count)
        };

        Self {
            write_iter: kernel_can_fentry("ext4_file_write_iter"),
            rename: arity("ext4_rename2"),
            lookup: arity("ext4_lookup"),
            create: arity("ext4_create"),
            mkdir: arity("ext4_mkdir").zip(kernel_btf_func_returns_pointer("ext4_mkdir")),
        }
    }
}

/// Which programs to load, from the kernel's BTF and whether the `lookup`
/// part is on: the programs disabled (the exit twin a signature does not
/// call for, and the lookup pair when the part is off), the (program,
/// capability) pairs required, and the (program, capability, reason)
/// triples this kernel cannot run.
fn select_programs(kernel: Signatures, lookup: bool) -> crate::agent::bpf::ProgramSelection {
    let mut disabled = Vec::new();
    let mut unavailable = Vec::new();
    let mut required = vec![
        ("ext4_sync_file_enter", "fsync latency"),
        ("ext4_sync_file_exit", "fsync latency"),
        ("ext4_unlink_enter", "unlink latency"),
        ("ext4_unlink_exit", "unlink latency"),
    ];

    if kernel.write_iter {
        required.push(("ext4_file_write_iter_fentry", "write latency"));
        required.push(("ext4_file_write_iter_fexit", "write latency"));
    } else {
        const REASON: &str = "fentry cannot attach to ext4_file_write_iter on this kernel";
        unavailable.push(("ext4_file_write_iter_fentry", "write latency", REASON));
        unavailable.push(("ext4_file_write_iter_fexit", "write latency", REASON));
    }

    // Each exit program reads its function's arguments and the return value
    // by position; on any other arity it would read the wrong slot, so it is
    // disabled.
    let reason = |arity: Option<u32>, absent: &'static str, wrong: &'static str| {
        if arity.is_some() {
            wrong
        } else {
            absent
        }
    };

    if kernel.rename == Some(6) {
        required.push(("ext4_rename2_fentry", "rename latency"));
        required.push(("ext4_rename2_fexit", "rename latency"));
    } else {
        let why = reason(
            kernel.rename,
            "fentry cannot attach to ext4_rename2 on this kernel",
            "ext4_rename2 does not take the 6 arguments the program reads",
        );
        unavailable.push(("ext4_rename2_fentry", "rename latency", why));
        unavailable.push(("ext4_rename2_fexit", "rename latency", why));
    }

    if !lookup {
        disabled.push("ext4_lookup_fentry");
        disabled.push("ext4_lookup_fexit");
    } else if kernel.lookup == Some(3) {
        required.push(("ext4_lookup_fentry", "lookup latency"));
        required.push(("ext4_lookup_fexit", "lookup latency"));
    } else {
        let why = reason(
            kernel.lookup,
            "fentry cannot attach to ext4_lookup on this kernel",
            "ext4_lookup does not take the 3 arguments the program reads",
        );
        unavailable.push(("ext4_lookup_fentry", "lookup latency", why));
        unavailable.push(("ext4_lookup_fexit", "lookup latency", why));
    }

    // ext4_create: (ns, dir, dentry, mode, excl) from 5.12, `excl` gone from
    // 7.3. The entry program reads two arguments and serves both.
    match kernel.create {
        Some(5) => {
            required.push(("ext4_create_fentry", "create latency"));
            required.push(("ext4_create_fexit", "create latency"));
            disabled.push("ext4_create_fexit_noexcl");
        }
        Some(4) => {
            required.push(("ext4_create_fentry", "create latency"));
            required.push(("ext4_create_fexit_noexcl", "create latency"));
            disabled.push("ext4_create_fexit");
        }
        arity => {
            let why = reason(
                arity,
                "fentry cannot attach to ext4_create on this kernel",
                "ext4_create takes neither the 5 nor the 4 arguments the programs read",
            );
            unavailable.push(("ext4_create_fentry", "create latency", why));
            unavailable.push(("ext4_create_fexit", "create latency", why));
            disabled.push("ext4_create_fexit_noexcl");
        }
    }

    // ext4_mkdir: four arguments from 5.12, returning int through 6.14 and a
    // dentry pointer from 6.15.
    match kernel.mkdir {
        Some((4, false)) => {
            required.push(("ext4_mkdir_fentry", "mkdir latency"));
            required.push(("ext4_mkdir_fexit", "mkdir latency"));
            disabled.push("ext4_mkdir_fexit_dentry");
        }
        Some((4, true)) => {
            required.push(("ext4_mkdir_fentry", "mkdir latency"));
            required.push(("ext4_mkdir_fexit_dentry", "mkdir latency"));
            disabled.push("ext4_mkdir_fexit");
        }
        shape => {
            let why = reason(
                shape.map(|(arity, _)| arity),
                "fentry cannot attach to ext4_mkdir on this kernel",
                "ext4_mkdir does not take the 4 arguments the programs read",
            );
            unavailable.push(("ext4_mkdir_fentry", "mkdir latency", why));
            unavailable.push(("ext4_mkdir_fexit", "mkdir latency", why));
            disabled.push("ext4_mkdir_fexit_dentry");
        }
    }

    crate::agent::bpf::ProgramSelection {
        disabled,
        required,
        unavailable,
    }
}

/// Kernel modules this sampler needs loaded; see `samplers::deferred`.
const MODULES: &[&str] = &["ext4"];

fn init(config: Arc<Config>) -> SamplerResult {
    if !config.enabled(NAME) {
        return Ok(None);
    }

    // Checked before waiting for ext4, so a kernel that could never run
    // this sampler says so instead of "waiting for kernel module ext4".
    if !kernel_tracing_has_task_storage() {
        return Err(crate::agent::sampler_status::Unsupported(
            "tracing programs cannot use task local storage on this kernel (needs 5.12+)"
                .to_string(),
        )
        .into());
    }

    crate::agent::samplers::deferred::until_loaded(NAME, MODULES, config, init_now)
}

fn init_now(config: Arc<Config>) -> SamplerResult {
    if !config.enabled(NAME) {
        return Ok(None);
    }

    // This machine cannot, rather than this sampler failed: both checks report
    // unsupported, so `rezolus status` does not exit non-zero for a kernel
    // that predates what the sampler needs. The helper probe is the one that
    // catches 5.8–5.11: those kernels can have every tracepoint in BTF and
    // still refuse `bpf_task_storage_get` from a tracing program at load.
    if !kernel_tracing_has_task_storage() {
        return Err(crate::agent::sampler_status::Unsupported(
            "tracing programs cannot use task local storage on this kernel (needs 5.12+)"
                .to_string(),
        )
        .into());
    }

    if !kernel_btf_has_tracepoints(TRACEPOINTS) {
        return Err(crate::agent::sampler_status::Unsupported(
            "the kernel's BTF does not describe the ext4 fsync and unlink tracepoints; needs \
             vmlinux BTF with ext4 built in, or module BTF (kernels 5.11+) with ext4 as a module"
                .to_string(),
        )
        .into());
    }

    // `kernel_can_fentry`: the function is in BTF and the trampoline can
    // attach to it on this kernel (aarch64 needs ftrace direct calls, 6.4+).
    let kernel = Signatures::of_running_kernel();
    let lookup = config.part(NAME, "lookup");
    let selection = select_programs(kernel, lookup);
    for (program, _, reason) in &selection.unavailable {
        if program.ends_with("_fentry") {
            info!("{NAME}: {reason} ({kernel:?}); its counters are absent and its latency has no samples");
        }
    }
    if !lookup {
        info!("{NAME}: lookup is off in the config; the lookup counters are absent and its latency has no samples");
    }
    let loaded: Vec<bool> = (0..OPS.len()).map(|op| measured(&selection, op)).collect();

    let cgroup_attribution = config.cgroup_attribution(NAME);
    let latency_loaded = loaded.clone();

    let mut builder = BpfBuilder::new(
        &config,
        NAME,
        BpfProgStats {
            run_time: &BPF_RUN_TIME,
            run_count: &BPF_RUN_COUNT,
            recursion_misses: &BPF_RECURSION_MISSES,
            programs: &BPF_PROGRAMS_ACQ,
        },
        ModSkelBuilder::default,
    )
    .filesystem_counters(
        "counters",
        "fs_slots",
        counters(|op| loaded[op]),
        &COUNTERS_ACQ,
        &FS_IDENTITY,
    )
    .disabled_programs(&selection.disabled)
    .required_programs(&selection.required)
    .unavailable_programs(&selection.unavailable)
    // The switch is read-only data the verifier folds at load (see
    // `cgroup_attribution` in mod.bpf.c); the cgroup maps and their series
    // exist only when it is on.
    .pre_load(move |open| {
        open.maps
            .rodata_data
            .as_mut()
            .expect("the program declares read-only data")
            .cgroup_attribution = cgroup_attribution as u8;
        // An operation's latency map is named only by its own exit programs.
        // Where those are not loaded the map is not registered either, so the
        // builder would leave it at its declared size, one slice per MAX_CPUS.
        {
            let maps = &mut open.maps;
            for (map, loaded) in [
                &mut maps.fsync_latency,
                &mut maps.unlink_latency,
                &mut maps.write_latency,
                &mut maps.rename_latency,
                &mut maps.lookup_latency,
                &mut maps.create_latency,
                &mut maps.mkdir_latency,
            ]
            .into_iter()
            .zip(&latency_loaded)
            {
                if !loaded {
                    if let Err(e) = map.set_autocreate(false) {
                        debug!("{NAME}: could not leave a map out of the object: {e}");
                    }
                }
            }
        }
        if !cgroup_attribution {
            let maps = &mut open.maps;
            for map in [
                &mut maps.cgroup_info,
                &mut maps.cgroup_serial_numbers,
                &mut maps.cgroup_ops_fsync,
                &mut maps.cgroup_ops_unlink,
                &mut maps.cgroup_ops_write,
                &mut maps.cgroup_ops_rename,
                &mut maps.cgroup_ops_lookup,
                &mut maps.cgroup_ops_create,
                &mut maps.cgroup_ops_mkdir,
                &mut maps.cgroup_time_fsync,
                &mut maps.cgroup_time_unlink,
                &mut maps.cgroup_time_write,
                &mut maps.cgroup_time_rename,
                &mut maps.cgroup_time_lookup,
                &mut maps.cgroup_time_create,
                &mut maps.cgroup_time_mkdir,
            ] {
                if let Err(e) = map.set_autocreate(false) {
                    debug!("{NAME}: could not leave a map out of the object: {e}");
                }
            }
        }
    });

    // The latencies share ONE group: like entities of one family,
    // distinguished by `op` — see stats.rs.
    // An operation whose programs are not loaded registers no histogram, so
    // its latency has no samples (and its counters are absent).
    for (op, _) in OPS.iter().zip(&loaded).filter(|(_, m)| **m) {
        builder = builder.histogram(op.latency_map, op.latency, &LATENCIES_ACQ);
    }

    if cgroup_attribution {
        for (op, _) in OPS.iter().zip(&loaded).filter(|(_, m)| **m) {
            builder = builder
                .cgroup_counters(
                    op.cgroup_ops_map,
                    op.cgroup_ops,
                    &CGROUP_ACQ,
                    &CGROUP_IDENTITY,
                )
                .cgroup_counters(
                    op.cgroup_time_map,
                    op.cgroup_time,
                    &CGROUP_ACQ,
                    &CGROUP_IDENTITY,
                );
        }
        builder = builder.ringbuf_handler("cgroup_info", handle_cgroup_info);
    }

    let bpf = builder.build()?;

    Ok(Some(Box::new(bpf)))
}

#[distributed_slice(SAMPLERS)]
static SAMPLER_ENTRY: crate::agent::samplers::SamplerEntry = crate::agent::samplers::SamplerEntry {
    name: NAME,
    module: module_path!(),
    init,
};

impl SkelExt for ModSkel<'_> {
    fn map(&self, name: &str) -> &libbpf_rs::Map<'_> {
        match name {
            "counters" => &self.maps.counters,
            "fs_slots" => &self.maps.fs_slots,
            "fsync_latency" => &self.maps.fsync_latency,
            "unlink_latency" => &self.maps.unlink_latency,
            "write_latency" => &self.maps.write_latency,
            "rename_latency" => &self.maps.rename_latency,
            "lookup_latency" => &self.maps.lookup_latency,
            "create_latency" => &self.maps.create_latency,
            "mkdir_latency" => &self.maps.mkdir_latency,
            "cgroup_info" => &self.maps.cgroup_info,
            "cgroup_ops_fsync" => &self.maps.cgroup_ops_fsync,
            "cgroup_ops_unlink" => &self.maps.cgroup_ops_unlink,
            "cgroup_ops_write" => &self.maps.cgroup_ops_write,
            "cgroup_ops_rename" => &self.maps.cgroup_ops_rename,
            "cgroup_ops_lookup" => &self.maps.cgroup_ops_lookup,
            "cgroup_ops_create" => &self.maps.cgroup_ops_create,
            "cgroup_ops_mkdir" => &self.maps.cgroup_ops_mkdir,
            "cgroup_time_fsync" => &self.maps.cgroup_time_fsync,
            "cgroup_time_unlink" => &self.maps.cgroup_time_unlink,
            "cgroup_time_write" => &self.maps.cgroup_time_write,
            "cgroup_time_rename" => &self.maps.cgroup_time_rename,
            "cgroup_time_lookup" => &self.maps.cgroup_time_lookup,
            "cgroup_time_create" => &self.maps.cgroup_time_create,
            "cgroup_time_mkdir" => &self.maps.cgroup_time_mkdir,
            _ => unimplemented!(),
        }
    }
}

impl OpenSkelExt for ModSkel<'_> {
    fn log_prog_instructions(&self) {
        debug!(
            "{NAME} ext4_sync_file_exit() BPF instruction count: {}",
            self.progs.ext4_sync_file_exit.insn_cnt()
        );
        debug!(
            "{NAME} ext4_file_write_iter_fexit() BPF instruction count: {}",
            self.progs.ext4_file_write_iter_fexit.insn_cnt()
        );
        debug!(
            "{NAME} ext4_lookup_fexit() BPF instruction count: {}",
            self.progs.ext4_lookup_fexit.insn_cnt()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every signature the programs were written for, on a kernel where
    /// fentry attaches to all of them (the 5.12 to 6.14 shape of mkdir).
    fn full() -> Signatures {
        Signatures {
            write_iter: true,
            rename: Some(6),
            lookup: Some(3),
            create: Some(5),
            mkdir: Some((4, false)),
        }
    }

    /// Every program in the skeleton is required, disabled or unavailable,
    /// and only one of them: a program in none would be loaded against a
    /// function it was not written for, and one in two is a contradiction.
    fn assert_partition(s: &crate::agent::bpf::ProgramSelection) {
        const PROGRAMS: &[&str] = &[
            "ext4_sync_file_enter",
            "ext4_sync_file_exit",
            "ext4_unlink_enter",
            "ext4_unlink_exit",
            "ext4_file_write_iter_fentry",
            "ext4_file_write_iter_fexit",
            "ext4_rename2_fentry",
            "ext4_rename2_fexit",
            "ext4_lookup_fentry",
            "ext4_lookup_fexit",
            "ext4_create_fentry",
            "ext4_create_fexit",
            "ext4_create_fexit_noexcl",
            "ext4_mkdir_fentry",
            "ext4_mkdir_fexit",
            "ext4_mkdir_fexit_dentry",
        ];
        let source = include_str!("mod.bpf.c");
        for program in PROGRAMS {
            assert!(
                source.contains(&format!("BPF_PROG({program},")),
                "{program} is not a program in mod.bpf.c"
            );
            let places = [
                s.requires(program),
                s.disabled.contains(program),
                s.lacks(program),
            ];
            assert_eq!(
                places.iter().filter(|p| **p).count(),
                1,
                "{program}: required, disabled, unavailable = {places:?}"
            );
        }
        assert_eq!(
            source.matches("int BPF_PROG(").count(),
            PROGRAMS.len(),
            "a program in mod.bpf.c is missing from this list"
        );
    }

    /// The rename pair is loaded on the one arity the program reads and on no
    /// other, so a signature the program was not written for is never read
    /// by position.
    #[test]
    fn rename_programs_are_selected_by_arity() {
        let s = select_programs(full(), true);
        assert!(s.requires("ext4_rename2_fexit"));
        assert!(s.requires("ext4_file_write_iter_fexit"));
        assert!(s.unavailable.is_empty());

        for arity in [None, Some(4), Some(5), Some(7)] {
            let s = select_programs(
                Signatures {
                    write_iter: false,
                    rename: arity,
                    ..full()
                },
                true,
            );
            for prog in [
                "ext4_rename2_fentry",
                "ext4_rename2_fexit",
                "ext4_file_write_iter_fentry",
                "ext4_file_write_iter_fexit",
            ] {
                assert!(s.lacks(prog), "{prog} not reported unavailable");
            }
            assert!(!s.required.iter().any(|(p, _)| p.contains("rename")));
            assert!(!s.required.iter().any(|(p, _)| p.contains("write_iter")));
            assert_partition(&s);
        }
    }

    /// ext4_create's exit program follows its arity: five arguments (5.12 to
    /// 7.2) or four (7.3 on, without `excl`), and neither otherwise.
    #[test]
    fn create_exit_program_follows_the_arity() {
        let s = select_programs(full(), true);
        assert!(s.requires("ext4_create_fentry"));
        assert!(s.requires("ext4_create_fexit"));
        assert!(s.disabled.contains(&"ext4_create_fexit_noexcl"));
        assert_partition(&s);

        let s = select_programs(
            Signatures {
                create: Some(4),
                ..full()
            },
            true,
        );
        assert!(s.requires("ext4_create_fentry"));
        assert!(s.requires("ext4_create_fexit_noexcl"));
        assert!(s.disabled.contains(&"ext4_create_fexit"));
        assert_partition(&s);

        for arity in [None, Some(3), Some(6)] {
            let s = select_programs(
                Signatures {
                    create: arity,
                    ..full()
                },
                true,
            );
            assert!(s.lacks("ext4_create_fentry"), "{arity:?}");
            assert!(s.lacks("ext4_create_fexit"), "{arity:?}");
            assert!(!s.required.iter().any(|(p, _)| p.contains("create")));
            assert_partition(&s);
        }
    }

    /// ext4_mkdir's exit program follows its return type: int through 6.14,
    /// a dentry pointer from 6.15, read by different programs.
    #[test]
    fn mkdir_exit_program_follows_the_return_type() {
        let s = select_programs(full(), true);
        assert!(s.requires("ext4_mkdir_fexit"));
        assert!(s.disabled.contains(&"ext4_mkdir_fexit_dentry"));
        assert_partition(&s);

        let s = select_programs(
            Signatures {
                mkdir: Some((4, true)),
                ..full()
            },
            true,
        );
        assert!(s.requires("ext4_mkdir_fentry"));
        assert!(s.requires("ext4_mkdir_fexit_dentry"));
        assert!(s.disabled.contains(&"ext4_mkdir_fexit"));
        assert_partition(&s);

        for shape in [None, Some((3, false)), Some((5, true))] {
            let s = select_programs(
                Signatures {
                    mkdir: shape,
                    ..full()
                },
                true,
            );
            assert!(s.lacks("ext4_mkdir_fentry"), "{shape:?}");
            assert!(s.lacks("ext4_mkdir_fexit"), "{shape:?}");
            assert!(!s.required.iter().any(|(p, _)| p.contains("mkdir")));
            assert_partition(&s);
        }
    }

    /// The lookup pair is loaded on three arguments, disabled (not
    /// unsupported) when the config turns it off, and unsupported where the
    /// kernel cannot run it.
    #[test]
    fn lookup_follows_the_part_and_the_arity() {
        let s = select_programs(full(), true);
        assert!(s.requires("ext4_lookup_fentry"));
        assert!(s.requires("ext4_lookup_fexit"));

        let s = select_programs(full(), false);
        assert!(s.disabled.contains(&"ext4_lookup_fentry"));
        assert!(s.disabled.contains(&"ext4_lookup_fexit"));
        assert!(s.unavailable.is_empty());
        assert_partition(&s);

        for arity in [None, Some(2), Some(4)] {
            let s = select_programs(
                Signatures {
                    lookup: arity,
                    ..full()
                },
                true,
            );
            assert!(s.lacks("ext4_lookup_fexit"), "{arity:?}");
            assert_partition(&s);
        }
    }

    /// An operation is measured exactly when its programs are required, and
    /// the bank puts stand-ins at the positions of one that is not: its
    /// calls, time and errors (and write bytes, for write), nothing else.
    #[test]
    fn unmeasured_ops_are_left_out_of_the_bank() {
        let index = |name: &str| OPS.iter().position(|op| op.name == name).unwrap();
        let all = counters(|_| true);

        let s = select_programs(full(), true);
        assert!((0..OPS.len()).all(|op| measured(&s, op)));

        for (kernel, lookup, off) in [
            (full(), false, "lookup"),
            (
                Signatures {
                    create: None,
                    ..full()
                },
                true,
                "create",
            ),
            (
                Signatures {
                    write_iter: false,
                    ..full()
                },
                true,
                "write",
            ),
        ] {
            let s = select_programs(kernel, lookup);
            let off = index(off);
            for (i, op) in OPS.iter().enumerate() {
                assert_eq!(measured(&s, i), i != off, "{}", op.name);
            }
            let some = counters(|op| measured(&s, op));
            assert_eq!(some.len(), COUNTER_COUNT);
            let mut left_out = vec![off, OPS.len() + off, 2 * OPS.len() + off];
            if OPS[off].name == "write" {
                left_out.push(3 * OPS.len());
            }
            for position in 0..COUNTER_COUNT {
                if left_out.contains(&position) {
                    assert!(std::ptr::eq(some[position], &UNPUBLISHED[position]));
                } else {
                    assert!(std::ptr::eq(some[position], all[position]), "{position}");
                }
            }
        }
    }

    /// Each program's body in mod.bpf.c, by program name: the text from its
    /// `BPF_PROG(<name>,` to the closing brace at the start of a line.
    fn bpf_programs() -> Vec<(String, String)> {
        let source = include_str!("mod.bpf.c");
        source
            .split("int BPF_PROG(")
            .skip(1)
            .map(|rest| {
                let name = rest.split(',').next().unwrap().trim().to_string();
                let body = rest.split("\n}").next().unwrap().to_string();
                (name, body)
            })
            .collect()
    }

    /// The operation each program's name says it times, by the function it
    /// is attached to.
    fn op_of_program(program: &str) -> &'static str {
        [
            ("ext4_sync_file_", "fsync"),
            ("ext4_unlink_", "unlink"),
            ("ext4_file_write_iter_", "write"),
            ("ext4_rename2_", "rename"),
            ("ext4_lookup_", "lookup"),
            ("ext4_create_", "create"),
            ("ext4_mkdir_", "mkdir"),
        ]
        .iter()
        .find(|(prefix, _)| program.starts_with(prefix))
        .map(|(_, op)| *op)
        .unwrap_or_else(|| panic!("{program} times no known operation"))
    }

    /// Every entry program opens, and every exit program closes, its own
    /// operation: an exit program passing another `OP_*` to `op_end` would
    /// leave its own start stamp set and close another operation's.
    #[test]
    fn each_program_opens_or_closes_its_own_op() {
        let programs = bpf_programs();
        assert_eq!(programs.len(), 16);
        for (program, body) in &programs {
            let op = format!("OP_{}", op_of_program(program).to_uppercase());
            let call = if program.ends_with("_enter") || program.ends_with("_fentry") {
                "op_begin("
            } else {
                "op_end("
            };
            let calls: Vec<&str> = body
                .match_indices(call)
                .map(|(i, _)| body[i + call.len()..].split(',').next().unwrap().trim())
                .collect();
            assert_eq!(calls, [op.as_str()], "{program}");
            let other = if call == "op_begin(" {
                "op_end("
            } else {
                "op_begin("
            };
            assert!(!body.contains(other), "{program}");
        }
    }

    /// The body of the first `switch (op)` in the C function `function`,
    /// split at each `case`: (the case's `OP_*`, the statements under it).
    fn switch_cases(function: &str) -> Vec<(String, String)> {
        let source = include_str!("mod.bpf.c");
        let start = source
            .find(&format!("static __always_inline void {function}("))
            .unwrap_or_else(|| panic!("mod.bpf.c has no {function}"));
        let body = &source[start..];
        let body = &body[..body.find("\n}").unwrap()];
        let switch = &body[body.find("switch (op) {").expect("a switch on op")..];
        switch
            .split("case ")
            .skip(1)
            .map(|case| {
                let (label, rest) = case.split_once(':').unwrap();
                let rest = rest.split("break;").next().unwrap();
                (label.trim().to_string(), rest.to_string())
            })
            .collect()
    }

    /// Each operation's latency goes into its own histogram, and its
    /// per-cgroup calls and time into its own maps: a case writing another
    /// operation's map fails here.
    #[test]
    fn each_op_writes_its_own_maps() {
        let histograms = switch_cases("op_end");
        let cgroups = switch_cases("cgroup_account");
        assert_eq!(histograms.len(), OPS.len());
        assert_eq!(cgroups.len(), OPS.len());
        for op in OPS {
            let label = format!("OP_{}", op.name.to_uppercase());
            let (_, histogram) = histograms
                .iter()
                .find(|(l, _)| *l == label)
                .unwrap_or_else(|| panic!("op_end has no case {label}"));
            let maps: Vec<&str> = histogram
                .match_indices('&')
                .map(|(i, _)| histogram[i + 1..].split(',').next().unwrap())
                .collect();
            assert_eq!(maps, [op.latency_map], "op_end {label}");

            let (_, cgroup) = cgroups
                .iter()
                .find(|(l, _)| *l == label)
                .unwrap_or_else(|| panic!("cgroup_account has no case {label}"));
            let maps: Vec<&str> = cgroup
                .match_indices('&')
                .map(|(i, _)| cgroup[i + 1..].split(',').next().unwrap())
                .collect();
            assert_eq!(
                maps,
                [op.cgroup_ops_map, op.cgroup_time_map],
                "cgroup_account {label}"
            );
            // A new cgroup's counters start at zero in every per-cgroup map.
            let source = include_str!("mod.bpf.c");
            for map in [op.cgroup_ops_map, op.cgroup_time_map] {
                let call = format!("cgroup_zero(&{map}, cgroup_id);");
                assert!(source.contains(&call), "mod.bpf.c lacks {call}");
            }
        }
    }

    /// `pre_load` leaves out the latency map of each operation that is not
    /// loaded by zipping a list of the maps with `loaded`, which follows `OPS`:
    /// the list must name `OPS`' latency maps in `OPS`' order.
    #[test]
    fn unloaded_latency_maps_follow_ops() {
        let source = include_str!("mod.rs");
        let start = source
            .find("for (map, loaded) in [")
            .expect("pre_load zips the latency maps with `loaded`");
        let list = &source[start..];
        let list = &list[..list.find(']').unwrap()];
        let maps: Vec<&str> = list
            .match_indices("maps.")
            .map(|(i, _)| list[i + 5..].split(',').next().unwrap().trim())
            .collect();
        let expected: Vec<&str> = OPS.iter().map(|op| op.latency_map).collect();
        assert_eq!(maps, expected);
    }

    /// No program is both required and unavailable, and the tracepoint pairs
    /// are always required.
    #[test]
    fn required_and_unavailable_are_disjoint() {
        for kernel in [
            full(),
            Signatures::default(),
            Signatures {
                write_iter: false,
                rename: Some(5),
                ..full()
            },
        ] {
            let s = select_programs(kernel, true);
            assert_partition(&s);
            assert!(s.requires("ext4_sync_file_exit"));
            assert!(s.requires("ext4_unlink_exit"));
        }
    }

    /// The value of `#define <name> <n>` in mod.bpf.c.
    fn define(name: &str) -> usize {
        let source = include_str!("mod.bpf.c");
        let line = source
            .lines()
            .find(|l| l.starts_with(&format!("#define {name} ")))
            .unwrap_or_else(|| panic!("mod.bpf.c does not define {name}"));
        line.split_whitespace()
            .nth(2)
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("{name} is not a number: {line}"))
    }

    /// The op table is in mod.bpf.c's `OP_*` order, so the counters the
    /// program indexes by `C_OPS + op` are the ones labelled with that op,
    /// and every operation the program times has a row.
    #[test]
    fn op_table_follows_the_bpf_op_indices() {
        assert_eq!(define("OP_COUNT"), OPS.len());
        for (i, op) in OPS.iter().enumerate() {
            assert_eq!(
                define(&format!("OP_{}", op.name.to_uppercase())),
                i,
                "op {}",
                op.name
            );
        }

        // C_OPS, C_TIME, C_ERRORS: one run of OP_COUNT each, then write
        // bytes, as `counters()` lays them out.
        let counters = counters(|_| true);
        assert_eq!(counters.len(), 3 * OPS.len() + 1);
        assert_eq!(counters.len(), COUNTER_COUNT);
        for (i, op) in OPS.iter().enumerate() {
            assert!(std::ptr::eq(counters[i], op.ops), "{} calls", op.name);
            assert!(
                std::ptr::eq(counters[OPS.len() + i], op.time),
                "{} time",
                op.name
            );
            assert!(
                std::ptr::eq(counters[2 * OPS.len() + i], op.errors),
                "{} errors",
                op.name
            );
        }
        assert!(std::ptr::eq(counters[3 * OPS.len()], &EXT4_WRITE_BYTES));
        // The bank the program writes must hold them: COUNTER_GROUP_WIDTH is
        // the counters padded to whole cache lines, as the reader computes.
        assert_eq!(
            define("COUNTER_GROUP_WIDTH"),
            counters.len().div_ceil(8) * 8
        );
    }

    /// The metadata of a registered metric, found by address.
    fn metadata_of<T: 'static>(metric: &'static T) -> (String, Option<String>, String) {
        let metrics = metriken::metrics();
        let entry = metrics
            .static_metrics()
            .iter()
            .find(|m| {
                m.as_any()
                    .and_then(|a| a.downcast_ref::<T>())
                    .is_some_and(|m| std::ptr::eq(m, metric))
            })
            .expect("registered");
        (
            entry.name().to_string(),
            entry.metadata().get("op").map(str::to_string),
            entry.description().unwrap_or_default().to_string(),
        )
    }

    /// Every metric in an op's row is the family it is filed under, labelled
    /// with that op, and described: a row pointing at another op's metric,
    /// or a metric without a description, fails here.
    #[test]
    fn each_op_row_names_its_own_metrics() {
        for op in OPS {
            for (metric, family) in [
                (metadata_of(op.ops), "ext4_ops"),
                (metadata_of(op.time), "ext4_op_time"),
                (metadata_of(op.errors), "ext4_op_errors"),
                (metadata_of(op.latency), "ext4_op_latency"),
                (metadata_of(op.cgroup_ops), "cgroup_ext4_ops"),
                (metadata_of(op.cgroup_time), "cgroup_ext4_op_time"),
            ] {
                let (name, label, description) = metric;
                assert_eq!(name, family, "op {}", op.name);
                assert_eq!(label.as_deref(), Some(op.name), "{family} of {}", op.name);
                assert!(!description.is_empty(), "{family}{{op={}}}", op.name);
            }
            assert_eq!(op.latency_map, format!("{}_latency", op.name));
            assert_eq!(op.cgroup_ops_map, format!("cgroup_ops_{}", op.name));
            assert_eq!(op.cgroup_time_map, format!("cgroup_time_{}", op.name));
        }
    }

    /// The slot identities list every per-filesystem and per-cgroup counter
    /// the op table registers, so each is labelled with its mount or cgroup.
    #[test]
    fn identities_cover_every_counter() {
        let listed = |groups: &[&[&dyn metriken::group::SlotMetadata]], m: &CounterGroup| {
            groups[0].iter().any(|g| {
                std::ptr::eq(
                    *g as *const dyn metriken::group::SlotMetadata as *const (),
                    m as *const CounterGroup as *const (),
                )
            })
        };
        for counter in counters(|_| true) {
            assert!(listed(FS_IDENTITY_GROUPS, counter));
        }
        assert_eq!(FS_IDENTITY_GROUPS[0].len(), COUNTER_COUNT);
        for op in OPS {
            assert!(listed(CGROUP_IDENTITY_GROUPS, op.cgroup_ops), "{}", op.name);
            assert!(
                listed(CGROUP_IDENTITY_GROUPS, op.cgroup_time),
                "{}",
                op.name
            );
        }
        assert_eq!(CGROUP_IDENTITY_GROUPS[0].len(), 2 * OPS.len());
    }
}
