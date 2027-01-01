//! Collects ext4 allocator, inode, writeback and metadata-read stats using BPF
//! and traces:
//! * `ext4_mballoc_alloc` — every extent allocation: requested vs allocated
//!   length, groups scanned, the criterion reached
//! * `ext4_free_blocks`, `ext4_allocate_inode`, `ext4_free_inode`
//! * `ext4_writepages_result` — every writeback pass: pages written, skipped, errors
//! * `ext4_trim_extent`, `ext4_discard_preallocations`
//! * `ext4_load_inode`, `ext4_read_block_bitmap_load`, `ext4_load_inode_bitmap`
//!   — synchronous metadata reads on the calling thread
//! * `fentry` on `do_split` and `ext4_append` (static functions in
//!   fs/ext4/namei.c) — htree directory splits: a leaf block split in two, or
//!   an index block added; loaded together where BTF shows both out of line
//!   with the arguments the programs read, else both left out
//!
//! And produces these stats:
//! * `ext4_allocation_size`, `ext4_allocations`, `ext4_allocation_blocks{kind}`,
//!   `ext4_allocation_groups_scanned`, `ext4_allocations_by_criterion{criterion}`,
//!   `ext4_freed_blocks`
//! * `ext4_inodes{op}`
//! * `ext4_writepages`, `ext4_writepages_pages{outcome}`, `ext4_writepages_errors`
//! * `ext4_trimmed_blocks`, `ext4_preallocation_discards`,
//!   `ext4_preallocation_discarded_blocks`
//! * `ext4_inode_loads`, `ext4_bitmap_loads{kind}`
//! * `ext4_dir_splits{kind}` — `leaf` or `index`; absent where the split
//!   programs are not loaded
//!
//! Counters are per filesystem, exactly as `ext4_journal`'s: one slot per
//! mounted ext4 filesystem labeled `mount`, `fstype`, `devnum` and
//! `block_device`, plus slot 0 `mount="other"`; the slot is a `dev_t` lookup
//! on the superblock each hook reaches (`bpf/filesystem.h`,
//! `bpf/filesystems.rs`). The allocation-size histogram stays host-wide.
//! Kernel support is the same as `ext4_journal`'s: the allocator hook reads
//! `struct ext4_allocation_context` through CO-RE, which needs the ext4 types
//! in vmlinux or module BTF.

const NAME: &str = "ext4_alloc";

mod bpf {
    include!(concat!(env!("OUT_DIR"), "/ext4_alloc.bpf.rs"));
}

mod stats;

use bpf::*;
use stats::*;

use crate::agent::*;

use metriken::CounterGroup;
use std::sync::Arc;

/// Every hook: the tracepoint name, its `tp_btf` and `raw_tp` program names,
/// and the capability label `rezolus status` shows if the active twin fails
/// to attach.
const HOOKS: &[(&str, &str, &str, &str)] = &[
    (
        "ext4_mballoc_alloc",
        "ext4_mballoc_alloc_btf",
        "ext4_mballoc_alloc_raw",
        "block allocator effort",
    ),
    (
        "ext4_free_blocks",
        "ext4_free_blocks_btf",
        "ext4_free_blocks_raw",
        "blocks freed",
    ),
    (
        "ext4_allocate_inode",
        "ext4_allocate_inode_btf",
        "ext4_allocate_inode_raw",
        "inodes allocated",
    ),
    (
        "ext4_free_inode",
        "ext4_free_inode_btf",
        "ext4_free_inode_raw",
        "inodes freed",
    ),
    (
        "ext4_writepages_result",
        "ext4_writepages_result_btf",
        "ext4_writepages_result_raw",
        "writeback results",
    ),
    (
        "ext4_trim_extent",
        "ext4_trim_extent_btf",
        "ext4_trim_extent_raw",
        "discarded blocks",
    ),
    (
        "ext4_discard_preallocations",
        "ext4_discard_preallocations_btf",
        "ext4_discard_preallocations_raw",
        "preallocation discards",
    ),
    (
        "ext4_load_inode",
        "ext4_load_inode_btf",
        "ext4_load_inode_raw",
        "inode-table reads",
    ),
    (
        "ext4_read_block_bitmap_load",
        "ext4_read_block_bitmap_load_btf",
        "ext4_read_block_bitmap_load_raw",
        "block bitmap reads",
    ),
    (
        "ext4_load_inode_bitmap",
        "ext4_load_inode_bitmap_btf",
        "ext4_load_inode_bitmap_raw",
        "inode bitmap reads",
    ),
];

/// What a filesystem slot means, published when the mount table changes.
static FS_IDENTITY: metriken::group::SlotIdentity =
    metriken::group::SlotIdentity::grouped(FS_IDENTITY_GROUPS);

static FS_IDENTITY_GROUPS: &[&[&dyn metriken::group::SlotMetadata]] = &[&[
    &EXT4_ALLOCATIONS,
    &EXT4_ALLOCATION_BLOCKS_REQUESTED,
    &EXT4_ALLOCATION_BLOCKS_ALLOCATED,
    &EXT4_ALLOCATION_GROUPS_SCANNED,
    &EXT4_ALLOCATIONS_CR0,
    &EXT4_ALLOCATIONS_CR1,
    &EXT4_ALLOCATIONS_CR2,
    &EXT4_ALLOCATIONS_CR3,
    &EXT4_ALLOCATIONS_CR4,
    &EXT4_FREED_BLOCKS,
    &EXT4_INODES_ALLOCATED,
    &EXT4_INODES_FREED,
    &EXT4_WRITEPAGES,
    &EXT4_WRITEPAGES_PAGES_WRITTEN,
    &EXT4_WRITEPAGES_PAGES_SKIPPED,
    &EXT4_WRITEPAGES_ERRORS,
    &EXT4_TRIMMED_BLOCKS,
    &EXT4_PREALLOCATION_DISCARDS,
    &EXT4_PREALLOCATION_DISCARDED_BLOCKS,
    &EXT4_INODE_LOADS,
    &EXT4_BITMAP_LOADS_BLOCK,
    &EXT4_BITMAP_LOADS_INODE,
    &EXT4_DIR_SPLITS_LEAF,
    &EXT4_DIR_SPLITS_INDEX,
]];

/// The directory-split pair: the function, its program, and the arity the
/// program was written against. Each program reads the inode in the second
/// argument, which both functions have taken there since 5.8 (fs/ext4/namei.c
/// at v5.8, v5.15, v6.1, v6.12, v6.18, v7.0 and v7.4).
const SPLIT_HOOKS: &[(&str, &str, u32)] = &[
    ("do_split", "do_split_fentry", 5),
    ("ext4_append", "ext4_append_fentry", 3),
];

const SPLIT_LABEL: &str = "directory index splits";

/// Whether to load the directory-split pair, given each function's arity
/// where `fentry` can attach to it (`None` where it cannot): both programs
/// or neither, since an append is classified as a leaf split only by the
/// record do_split's program leaves. Returns the (program, label) pairs
/// required and the (program, label, reason) triples unavailable.
#[allow(clippy::type_complexity)]
fn select_split_programs(
    arities: &[Option<u32>],
) -> (
    Vec<(&'static str, &'static str)>,
    Vec<(&'static str, &'static str, &'static str)>,
) {
    let usable = SPLIT_HOOKS.len() == arities.len()
        && SPLIT_HOOKS
            .iter()
            .zip(arities)
            .all(|((_, _, want), got)| *got == Some(*want));

    if usable {
        (
            SPLIT_HOOKS
                .iter()
                .map(|(_, prog, _)| (*prog, SPLIT_LABEL))
                .collect(),
            Vec::new(),
        )
    } else {
        const REASON: &str = "fentry cannot attach to do_split and ext4_append with the \
                              arguments the programs read on this kernel";
        (
            Vec::new(),
            SPLIT_HOOKS
                .iter()
                .map(|(_, prog, _)| (*prog, SPLIT_LABEL, REASON))
                .collect(),
        )
    }
}

/// The per-filesystem counters, in the order of the C_* indices in
/// mod.bpf.c (the tests check the directory-split pair against them).
static COUNTERS: &[&CounterGroup] = &[
    &EXT4_ALLOCATIONS,
    &EXT4_ALLOCATION_BLOCKS_REQUESTED,
    &EXT4_ALLOCATION_BLOCKS_ALLOCATED,
    &EXT4_ALLOCATION_GROUPS_SCANNED,
    &EXT4_ALLOCATIONS_CR0,
    &EXT4_ALLOCATIONS_CR1,
    &EXT4_ALLOCATIONS_CR2,
    &EXT4_ALLOCATIONS_CR3,
    &EXT4_ALLOCATIONS_CR4,
    &EXT4_FREED_BLOCKS,
    &EXT4_INODES_ALLOCATED,
    &EXT4_INODES_FREED,
    &EXT4_WRITEPAGES,
    &EXT4_WRITEPAGES_PAGES_WRITTEN,
    &EXT4_WRITEPAGES_PAGES_SKIPPED,
    &EXT4_WRITEPAGES_ERRORS,
    &EXT4_TRIMMED_BLOCKS,
    &EXT4_PREALLOCATION_DISCARDS,
    &EXT4_PREALLOCATION_DISCARDED_BLOCKS,
    &EXT4_INODE_LOADS,
    &EXT4_BITMAP_LOADS_BLOCK,
    &EXT4_BITMAP_LOADS_INODE,
    &EXT4_DIR_SPLITS_LEAF,
    &EXT4_DIR_SPLITS_INDEX,
];

/// How many of `COUNTERS` are published where the directory-split programs
/// are unavailable: every counter but the split pair, which is last, so its
/// series are absent rather than 0. The bank stays as wide as mod.bpf.c
/// lays it out, since both counts round up to the same whole cachelines.
const COUNTERS_WITHOUT_SPLITS: usize = 22;

/// Kernel modules this sampler needs loaded; see `samplers::deferred`.
const MODULES: &[&str] = &["ext4"];

fn init(config: Arc<Config>) -> SamplerResult {
    if !config.enabled(NAME) {
        return Ok(None);
    }

    crate::agent::samplers::deferred::until_loaded(NAME, MODULES, config, init_now)
}

fn init_now(config: Arc<Config>) -> SamplerResult {
    if !config.enabled(NAME) {
        return Ok(None);
    }

    // Per hook, keep the tp_btf twin only when the kernel's BTF (vmlinux or a
    // module's) carries that tracepoint; otherwise the raw_tp twin. See
    // `kernel_btf_has_tracepoints`.
    let mut disabled: Vec<&'static str> = Vec::with_capacity(HOOKS.len());
    let mut required: Vec<(&'static str, &'static str)> = Vec::with_capacity(HOOKS.len());

    for (tracepoint, btf, raw, label) in HOOKS {
        if kernel_btf_has_tracepoints(&[tracepoint]) {
            disabled.push(raw);
            required.push((btf, label));
        } else {
            disabled.push(btf);
            required.push((raw, label));
        }
    }

    // do_split and ext4_append are static and called directly, so they are
    // attachable only where the compiler kept them out of line; BTF says.
    let arities: Vec<Option<u32>> = SPLIT_HOOKS
        .iter()
        .map(|(function, _, _)| {
            Some(*function)
                .filter(|function| kernel_can_fentry(function))
                .and_then(kernel_btf_func_arg_count)
        })
        .collect();
    let (split_required, split_unavailable) = select_split_programs(&arities);
    let counters = if split_unavailable.is_empty() {
        COUNTERS.to_vec()
    } else {
        info!(
            "{NAME}: fentry cannot attach to do_split and ext4_append as the programs expect \
             ({arities:?}); ext4_dir_splits is absent"
        );
        COUNTERS[..COUNTERS_WITHOUT_SPLITS].to_vec()
    };
    required.extend(split_required);

    let bpf = BpfBuilder::new(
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
        counters,
        &COUNTERS_ACQ,
        &FS_IDENTITY,
    )
    .histogram(
        "allocation_size",
        &EXT4_ALLOCATION_SIZE,
        &ALLOCATION_SIZES_ACQ,
    )
    .disabled_programs(&disabled)
    .required_programs(&required)
    .unavailable_programs(&split_unavailable)
    .build()?;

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
            "allocation_size" => &self.maps.allocation_size,
            _ => unimplemented!(),
        }
    }
}

impl OpenSkelExt for ModSkel<'_> {
    fn log_prog_instructions(&self) {
        debug!(
            "{NAME} ext4_mballoc_alloc_btf() BPF instruction count: {}",
            self.progs.ext4_mballoc_alloc_btf.insn_cnt()
        );
        debug!(
            "{NAME} ext4_writepages_result_btf() BPF instruction count: {}",
            self.progs.ext4_writepages_result_btf.insn_cnt()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every hook names two distinct programs and no program is named twice:
    /// `disabled_programs` refuses a name not in the skeleton, and a
    /// duplicate would leave a twin autoloaded and double-count.
    #[test]
    fn hook_program_names_are_distinct() {
        let mut names: Vec<&str> = HOOKS
            .iter()
            .flat_map(|(_, btf, raw, _)| [*btf, *raw])
            .collect();
        let total = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), total);
        assert_eq!(total, 2 * HOOKS.len());
    }

    /// The split pair loads together on the arities the programs read, and
    /// on anything else neither loads: an append is told from a leaf split
    /// only by do_split's record.
    #[test]
    fn split_programs_load_together_or_not_at_all() {
        let (required, unavailable) = select_split_programs(&[Some(5), Some(3)]);
        assert_eq!(required.len(), 2);
        assert!(unavailable.is_empty());

        for arities in [
            [None, Some(3)],
            [Some(5), None],
            [Some(4), Some(3)],
            [Some(5), Some(4)],
            [None, None],
        ] {
            let (required, unavailable) = select_split_programs(&arities);
            assert!(required.is_empty(), "{arities:?}");
            let names: Vec<_> = unavailable.iter().map(|(p, _, _)| *p).collect();
            assert_eq!(
                names,
                ["do_split_fentry", "ext4_append_fentry"],
                "{arities:?}"
            );
        }
    }

    /// Leaving the split pair out drops exactly the last two counters, and
    /// the bank the refresh reads keeps the width mod.bpf.c writes.
    #[test]
    fn counters_without_splits_keep_the_bank_width() {
        assert_eq!(COUNTERS_WITHOUT_SPLITS, COUNTERS.len() - 2);
        let at = |i: usize| COUNTERS[i] as *const CounterGroup as *const ();
        let splits = [
            &EXT4_DIR_SPLITS_LEAF as *const CounterGroup as *const (),
            &EXT4_DIR_SPLITS_INDEX as *const CounterGroup as *const (),
        ];
        assert!((0..COUNTERS_WITHOUT_SPLITS).all(|i| !splits.contains(&at(i))));
        // CounterMap rounds a bank up to whole 64-byte cachelines of u64s.
        let bank = |n: usize| n.div_ceil(8) * 8;
        let width: usize = include_str!("mod.bpf.c")
            .lines()
            .find_map(|l| l.strip_prefix("#define COUNTER_GROUP_WIDTH "))
            .expect("COUNTER_GROUP_WIDTH defined")
            .trim()
            .parse()
            .unwrap();
        assert_eq!(bank(COUNTERS_WITHOUT_SPLITS), width);
        assert_eq!(bank(COUNTERS.len()), width);
    }

    /// The counter vec ends with the two split kinds, at the indices
    /// mod.bpf.c's C_DIR_SPLITS_LEAF and C_DIR_SPLITS_INDEX name.
    #[test]
    fn split_counters_are_at_the_bpf_indices() {
        let src = include_str!("mod.bpf.c");
        let index = |name: &str| -> usize {
            let line = src
                .lines()
                .find(|l| l.starts_with(&format!("#define {name} ")))
                .unwrap_or_else(|| panic!("{name} not defined"));
            line.split_whitespace().nth(2).unwrap().parse().unwrap()
        };
        let at = |i: usize| COUNTERS[i] as *const CounterGroup as *const ();
        assert_eq!(
            at(index("C_DIR_SPLITS_LEAF")),
            &EXT4_DIR_SPLITS_LEAF as *const CounterGroup as *const ()
        );
        assert_eq!(
            at(index("C_DIR_SPLITS_INDEX")),
            &EXT4_DIR_SPLITS_INDEX as *const CounterGroup as *const ()
        );
    }
}
