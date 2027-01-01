# ext4 directory operations and index splits

- **Opened:** 2026-12-31
- **Status:** Built, not yet run on a kernel. `ext4_ops` times `lookup`,
  `create` and `mkdir`; `ext4_alloc` counts `ext4_dir_splits{kind="leaf"}`
  and `{kind="index"}`. Verifier acceptance, the cost per lookup and the
  one-directory against wide-tree test below are still to be run.
- **Driver:** #1534. A storage characterisation run (Amazon Linux 2023,
  kernel 6.18, about 45 M files in one tree) degraded with age, and of the
  three candidate mechanisms the directory index was the only one the ext4
  samplers could not measure: there was no lookup latency and no sign of the
  index growing.
- **Scope (owner decision):** the directory operations, and index splits if
  a stable hook exists. Index depth and leaf occupancy are out.

## What the kernel offers

All citations are `fs/ext4/namei.c` unless marked; line numbers are the
definitions at each tag.

| | v5.8 | v5.15 | v6.1 | v6.12 | v6.18 | v7.0 | v7.4 |
|---|---|---|---|---|---|---|---|
| `ext4_lookup` | 1682 | 1760 | 1811 | 1788 | 1762 | 1760 | 1610 |
| `ext4_create` | 2602 | 2732 | 2795 | 2820 | 2808 | 2806 | 2667 |
| `ext4_mkdir` | 2776 | 2912 | 2975 | 3000 | 2990 | 2988 | 2851 |
| `ext4_dir_inode_operations` | 4059 | 4106 | 4183 | 4215 | 4214 | 4212 | 4082 |
| `do_split` | 1817 | 1904 | 1955 | 1931 | 1905 | 1903 | 1754 |
| `make_indexed_dir` | 2043 | 2151 | 2206 | 2228 | 2211 | 2209 | 2062 |
| `ext4_dx_add_entry` | 2283 | 2401 | 2464 | 2488 | 2468 | 2466 | 2326 |
| `ext4_append` | 53 | 53 | 53 | 53 | 53 | 53 | 55 |
| `EXT4_INODE_INDEX = 12` (`fs/ext4/ext4.h`) | 500 | 531 | 530 | 588 | 588 | 596 | 596 |

**The operations.** All three are `static` and appear in `namei.c` only in
their definition and in `ext4_dir_inode_operations` (`.create`, `.lookup`,
`.mkdir` at 4060/4061/4065 in v5.8, 4216/4217/4221 in v6.12, 4083/4084/4088
in v7.4; the other `ext4_lookup` matches are comments). No direct call, so
the compiler must keep an out-of-line body under the exact name for the
table, and no inlining can remove the attach point. Signatures:

- `ext4_lookup(struct inode *dir, struct dentry *, unsigned int flags)`
  returns `struct dentry *` at every tag: `NULL` or a dentry on success
  (a name that does not exist is a success), `ERR_PTR` on failure.
- `ext4_create`: `(dir, dentry, mode, bool excl)` at v5.8; a namespace first
  argument from 5.12 (`struct user_namespace *` at v5.15 and v6.1,
  `struct mnt_idmap *` at v6.12 to v7.2, `const struct mnt_idmap *` at
  v7.4); `excl` removed in 7.3 (v7.2 line 2813 has it, v7.3 line 2815 does
  not). Returns `int`.
- `ext4_mkdir`: `(ns, dir, dentry, mode)` from 5.12 (three arguments at
  v5.8). Returns `int` through 6.14 (v6.14 line 3007) and `struct dentry *`
  from 6.15 (v6.15 line 2990: `return err ? ERR_PTR(err) : NULL;`).

**Distribution builds.** BTF and symbol tables of eight kernels were read
(the packages' `ext4.ko` or vmlinux BTF): Debian 13 6.12.117 amd64 and
arm64, Debian trixie-backports 6.18.15 amd64, Debian sid 7.3.11 amd64,
Ubuntu 24.04 6.8.0-163 and HWE 7.0.0-56 (ext4 built in), Amazon Linux 2023
`kernel6.18` 6.18.65 and `kernel6.12` 6.12.120. In every one `ext4_lookup`,
`ext4_create`, `ext4_mkdir`, `do_split`, `make_indexed_dir`,
`ext4_dx_add_entry` and `ext4_append` are BTF `FUNC`s with the source
prototypes: `ext4_create` has 5 parameters except on 7.3 (4),
`ext4_mkdir` returns `int` on 6.8 and 6.12 and a pointer on 6.18, 7.0 and
7.3. `dx_insert_block` exists only as `dx_insert_block.isra.0` without BTF,
and `ext4_handle_dirty_dx_node` is inlined in five of the eight, so neither
is usable.

**Nesting.** The VFS calls `->lookup` and then `->create` or `->mkdir` as
separate calls (`lookup_open`, `filename_create`); `ext4_create` and
`ext4_mkdir` call `ext4_add_entry`, `ext4_new_inode_start_handle`,
`ext4_init_new_dir` and journal functions, none of which reaches another
hooked operation. Each operation has its own start slot in task storage
anyway, so the only overwrite possible is the same operation nesting in
itself on one thread, and none does. A stacked filesystem (overlayfs) calls
`ext4_lookup` from its own lookup: one ext4 lookup in flight, not two.

**What `create` counts.** `ext4_create` is reached from `open(O_CREAT)` of a
new name and from `mknod` of a regular file (`vfs_create` in
`do_mknodat`), so those are counted. `O_TMPFILE` (`ext4_tmpfile`), `mknod`
of a device, FIFO or socket (`ext4_mknod`), `symlink` (`ext4_symlink`) and
`link` (`ext4_link`) are not. They were left out rather than added as more
`op` values: the issue is about directory growth by new regular files, and
each further pair costs a program pair and two cgroup maps.

**Index splits.** No tracepoint exists near any of it (the only tracepoints
in `namei.c` are `ext4_unlink_enter`/`_exit`). The functions:

- `do_split` splits one full leaf block of an indexed directory in two. It
  is called from `ext4_dx_add_entry` (v7.4 2485) and `make_indexed_dir`
  (v7.4 2179), and its first call after a checksum-feature test is
  `ext4_append(handle, dir, &newblock)` (v5.8 1836, v6.12 1951, v7.4 1774).
- An index split, or a new level when the root is full, is code inside
  `ext4_dx_add_entry` (the `if` at v7.4 2365 through 2481), not a function: it calls
  `ext4_append` for the new index block (v5.8 2355, v6.12 2560, v7.4 2398)
  and, for a new level, increments `dxroot->info.indirect_levels`
  (v7.4 2470). `ext4_dx_add_entry` runs for every entry added to an indexed
  directory, so hooking it would put a pair of probes on every create.
- `ext4_append` is the one function that adds a block to a directory. Its
  callers at every tag: `do_split`, `make_indexed_dir`, `ext4_dx_add_entry`,
  the linear append at the end of `ext4_add_entry` (v7.4 2290, reached only
  when the directory is not indexed or its index was just found corrupt and
  the flag cleared, v7.4 2246–2261), and `ext4_init_new_dir` for a new
  directory's first block (v7.4 2841; the new inode does not inherit
  `EXT4_INDEX_FL`, which is not in `EXT4_FL_INHERITED`). `make_indexed_dir`
  appends before it sets `EXT4_INODE_INDEX` (v5.8 2086/2091, v6.12
  2272/2277, v7.4 2106/2111).

So on an indexed directory an `ext4_append` is either `do_split`'s, or an
index block from `ext4_dx_add_entry`. That is the design: `fentry` on
`do_split` counts a leaf split and records the directory under the thread id
in an LRU hash; `fentry` on `ext4_append` takes the record back when it
matches (the leaf's block), and otherwise counts an index split if the inode
carries `EXT4_INODE_INDEX` (read through a CO-RE `container_of` to
`ext4_inode_info.i_flags`). Both programs run only when a directory gains a
block, roughly once per hundred entries added, so their cost does not scale
with creates. They go in `ext4_alloc`, which is on by default, rather than
the opt-in `ext4_ops`: the counter is what would have separated the issue's
mechanisms, and that run had `ext4_alloc` on and `ext4_ops` off.

`make_indexed_dir` (a one-block directory converted to an index) was not
given a counter: its `do_split` is counted as a leaf, and a third counter
would widen `ext4_alloc`'s per-filesystem bank from 24 to 32 (12 to 16 MiB).

## Cost

Static instruction counts of the programs as compiled (clang `-O2 -target
bpf`, x86_64 headers; arm64 the same), with `cgroup_attribution` folded to
0 as the verifier does when it is off:

| program | instructions | for comparison |
|---|---|---|
| `ext4_lookup_fentry` | 31 | `ext4_rename2_fentry` 31 |
| `ext4_lookup_fexit` | 88 | `ext4_rename2_fexit` 91 (89 before this change) |
| `ext4_create_fexit`, `_noexcl`, `ext4_mkdir_fexit` | 91 | |
| `ext4_mkdir_fexit_dentry` | 88 | |
| `do_split_fentry` | 57 | |
| `ext4_append_fentry` | 74 | |

Every exit program also calls the 227-instruction `value_to_index`
subprogram for the histogram bucket, as before. The lookup pair has the
shape of the rename pair. The rename pair measured 339 ns entry and 651 ns
exit with the per-cgroup path on. That path cost 265 ns in the fsync and
write exits (`2026-09-28-filesystem-telemetry-gaps.md`, *Deferred*), so a
lookup should cost about 0.73 µs of program time (339 + 651 - 265 ns) plus
about 0.3 µs of trampoline, some 1.0 µs, with `cgroup_attribution` off. This
is an inference from the rename measurement, not a measurement.

Map memory, allocated by the kernel when the sampler loads. The `ext4_ops`
counter map grows from 8 to 12 MiB, whether or not `lookup` is on: its
per-filesystem bank goes from 16 to 24 counters (22 used), times `MAX_CPUS`
(1024) times `MAX_FILESYSTEMS` (64) times 8 bytes. Each of the three new
latency histograms takes 3,968 bytes per possible CPU (496 buckets times 8
bytes), since the builder sizes a histogram to the possible CPUs before
load: 744 KiB for the three at 64 CPUs, 11.6 MiB at the 1024 maximum. The
histogram of an operation whose programs are not loaded is not created.
With `cgroup_attribution` on, the six new per-cgroup maps add 3 MiB (4096
cgroups times 16 shards times 8 bytes each), also with `lookup = false`,
because every exit program zeroes all of them for a new cgroup.
`ext4_alloc`'s bank already had room for the two split counters (22 of 24
used before), so it stays 12 MiB; the split record map holds at most 1024
entries of 12 bytes.

Because lookups follow dentry-cache misses rather than the application's
call rate, they are the one operation whose rate can be far above the
others (every `stat` and `open` of a cold name). Hence the `lookup` part:
`lookup = false` in `[samplers.ext4_ops]` leaves both programs unloaded, the
lookup counters absent and its latency without samples.

## Test to run (acceptance of #1534)

Not run here. One guest, the agent with `ext4_alloc` and `ext4_ops`
(`lookup` on) enabled, recording at 1 s, and for each arm a fresh ext4
filesystem (4 KiB blocks, `dir_index`), so that the arm's splits are the
increase of that mount's `ext4_dir_splits`:

1. **One directory:** create N = 5,000,000 empty files with 20-byte names in
   one directory, then `stat` every one with the dentry cache dropped
   (`echo 2 > /proc/sys/vm/drop_caches`).
2. **Wide tree:** a fresh filesystem, the same N over 5,000 directories of
   1,000 files, same `stat` pass.

Prediction, from a simulation of the htree insert path with these names:
the one directory about 49,550 leaf splits and 128 index splits; the wide
tree about 38,300 leaf splits and 0 index splits (a 1,000-entry directory is
8 to 11 leaves, far below a full root of about 500 entries; its parent of
5,000 entries is a few dozen leaves). Lookup latency higher in the one
directory. 5,000,000 entries need two index levels only (a root of about 500
nodes of about 500 leaves holds far more than 50,000 leaves), so the third
level `large_dir` allows is not tested, and `large_dir` is not needed.

Exact check, which catches double counting as the rate comparison cannot:
every block an indexed directory has beyond its first two came from one
counted split (`make_indexed_dir` appends the second block before the index
flag is set, then its `do_split` counts one leaf and appends the third; each
later `do_split` or index split appends one block). So for each directory
`lsattr -d` shows with the `I` (indexed) flag, leaf plus index splits =
`st_size`/4096 - 2; summed over all of an arm's indexed directories (the
parent included; `lost+found` is not indexed), the sum must equal the arm's
leaf plus index increase exactly. The wide-tree index count above 0, the
one-directory count at 0, or the exact check off by any amount refutes the
design. Expected host time: about 15 minutes per arm for creation at a few
tens of thousands of creates per second on NVMe, plus the `stat` pass, so
about 45 minutes with setup on one host. The measured cost per lookup comes
from the same run (`kernel.bpf_stats_enabled=1`, run time over run count of
`ext4_lookup_fentry` and `_fexit`).
