# Cost of four sampler changes against main (unthrottle fexit, autogroups, syscall errors, congestion drops)

Status: measured. Opened 2026-12-31, closed 2027-01-01. Full write-up: autobahn
doc `experiments/rezolus-155-four-sampler-changes`; SystemsLab experiment
01a2cef8-48b0-71fa-7bc9-59033969506e (an earlier attempt, 01a2cee7-88b9-71b8-de74-7ef288c1f647,
filled the root disk with a swap file and measured nothing).

## Method

One c7i.xlarge, Debian 13, kernel 6.12.111+deb13-cloud-amd64; main 883878037d56
and the four branches built in one job (LTO off). 30 s windows with
`kernel.bpf_stats_enabled=1`, agent pinned to CPU 3; main A A main ... (6 a side)
for unthrottle, autogroups and network_interfaces, 4 rounds of five
configurations for syscall. Noise floor: main A-vs-A and the larger range.
Drop totals on QEMU TCG guests (7.3.0-28, 6.14.0-37), both agents at once.

## Results (means)

- Unthrottle fentry -> fexit: our program 1596 -> 1066 ns/call, but the host
  agent's entry program on the same function rose 1196 -> 1630 ns in the same
  windows; the sum moved -96 ns, within a range of 254 ns. The first program on
  a trampoline pays for the cold `cfs_rq` reads (inferred). Caller time was not
  measurable: the Debian cloud kernel has no ftrace function profiler.
- Autogroups slot: nothing outside the floor (CPU +0.03 ms/s against 0.065;
  refresh p50 +1 µs against 7).
- Syscall errors: off vs main +2.05 ns per syscall (enter + exit), within a
  range of 2.7 ns; on vs off +9.0 ns (all in sys_exit), +10 % agent CPU,
  +5.3 MB peak RSS. `latency = false` saves 77 ns, `cgroup_attribution = false` 26 ns.
- Congestion drops: counted drop 44.1 -> 46.5 ns, within a range of 5.4 ns;
  agent VmHWM +5.6 MB (29.7 -> 35.3 MB), outside the 0.5 MB range. Drop totals
  equal `tc` in every guest case; main misses the `htb`/`fq_codel` dequeue drops
  on 7.3 and `QDISC_CONGESTED` drops on 6.14.

## Gotchas for the next run of this form

- The c7i.xlarge root disk is 7.7 GB with 3.7 GB free: five release builds in
  one target fit (low point 1.46 GB free after the test build); a swap file does not.
- A raw_tp link cannot be detached with `bpftool link detach`.
- The other agent on the host shares trampolines with ours: compare the sum of
  both programs on a traced function, not ours alone.
- `cargo test` as root fails `upgrade_of_a_read_only_archive_names_the_copy`.
