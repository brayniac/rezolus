# Classic exit/exec programs on 7.0: exits counted, softirq runs lost

Status: measured. Opened and closed 2026-12-31 (REZOLUS-156). The full
result, with per-repeat tables, is the autobahn doc
`experiments/rezolus-156-classic-exit-7-0`.

## Question

On a 7.0 kernel, `handle__sched_process_exit_btf` (`tp_btf`) missed exits
under the whole `rzlife` workload (REZOLUS-126: 62 and 24 of 768 sigkill exits).
Are those the runs the kernel skipped and counted in `recursion_misses`?
Does a build with classic tracepoint exit and exec programs (brayniac/rezolus
`task/rezolus-135` @ 09e58d51) count every exit? What does it cost on 6.12?

## Method

One SystemsLab experiment, `01a2ceb8-730e-7115-5072-6eaf4c36ef37` (instance
iop-aws, c7i.xlarge, Debian 13 / 6.12). The arms were main 883878037d56 and the
fix 09e58d51. The guest was Ubuntu 26.04's `7.0.0-56-generic` (PREEMPT_DYNAMIC,
full (lazy)) under QEMU TCG with 4 vCPUs and `bpf_stats_enabled=1`. It ran 6
ABBA rounds of the whole workload and one fix repeat with `bpf()` map
churn on every CPU. The host ran a fork and fork+exec cost benchmark, 6 rotated
rounds of main/fix/none. Cost: 0.45 instance-hours, $0.08.

## Result

- **Main:** 2 of 6 repeats were short (15 and 4 sigkill exits). The exit
  program's `recursion_misses` rose by 55 and 60. In all 6 repeats,
  `run_cnt + recursion_misses` equals the expected exits exactly, and a
  `sched_process_exit` hist trigger confirms that the kernel fired them all.
- **Fix:** 6 of 6 repeats were exact, with 0 misses on
  `handle__sched_process_exit_tp`.
- **The fix costs the softirq programs runs.** With the fix loaded, the
  classic `softirq_enter`/`_exit` programs missed 237–296 runs per repeat
  (about 0.33%). On main they missed 0. The host's system rezolus's softirq
  programs missed too. Under `bpf()` churn, the classic exit program missed
  392 of 18,105 exits. Inferred: classic tracepoint and kprobe programs share
  the per-CPU `bpf_prog_active` guard, and `tp_btf` programs do not. The fix
  moves the loss; it does not remove it. Follow-up: REZOLUS-157.
- **6.12 cost** (6 repeats per arm, mean):
  - exit `run_time_ns` per run: +56.5 ns (fork) and +73.9 ns (fork+exec), against
    a floor (range) of 39.0 and 45.5 ns;
  - exec: +25.2 ns, against a floor of 6.6 ns;
  - caller time per fork or fork+exec: within a floor of 2.5–3.4 µs.

## Not measured

- Bare-metal or KVM 7.0.
- Main under `bpf()` churn.
- `rezolus status` on 7.0: the CLI exited with `builder error` in the guest,
  and `/status` JSON showed both samplers active.
- Softirq accuracy against `/proc/softirqs` (the guest has no network).
