# Process exits and execs on Linux 7.0: classic tracepoint programs, from 7.0 only

**Status: built; the first design measured, the second not yet.** From 7.0,
`cpu_usage` handles `sched_process_exit` and `sched_process_exec` with
classic tracepoint programs wherever tracefs lists the events; before 7.0 it
keeps the `tp_btf` and `raw_tp` programs. Its `softirq_entry` and
`softirq_exit` programs are `tp_btf` (or `raw_tp`) on every kernel.

## Question

On Linux 7.0 `process_exit` missed exits when many threads exited at once. In
a first test, 256 processes of six threads each killed together three times
per run, it missed 0, 62 and 24 of 768 over three runs, with the `tp_btf`
exit program; 6.12 counted every one. From 7.0 a tracepoint calls its probes
with preemption on (7.0 `include/linux/tracepoint.h:305`; through 6.19 it
disables preemption around them, `:284`), and a `tp_btf` or `raw_tp` program
runs with only migration disabled behind a per-program, per-CPU recursion
count (7.0 `kernel/trace/bpf_trace.c:2079`). A run preempted while it holds
the count makes every other run of the program on that CPU a skip, counted in
`recursion_misses`.

1. Are the lost exits runs that the kernel skipped?
2. Does a classic tracepoint program, which the perf path runs with
   preemption off (`include/trace/perf.h:74`), count every exit?
3. What does it cost before 7.0?

## Method

The first design used the classic exit and exec programs from 5.16 on. Two
builds were compared: main, with `tp_btf` exit and exec programs, and that
design. The agent ran with only `cpu_usage` and `scheduler` enabled.

- **7.0:** an emulated guest (QEMU without KVM, 4 vCPUs) with Ubuntu's
  7.0.0-56 kernel, preemption `full (lazy)`. Six repeats a side, in ABBA
  order, each a workload of 18,105 exits: single, multithreaded and
  exec'ing processes, and bursts of 256 processes of six threads killed
  together. The programs' `run_cnt` and `recursion_misses` (BPF statistics
  on) and a hist trigger on `sched_process_exit` were read around each
  repeat; the workload's own `wait()` results gave the expected counts. One
  more repeat of the classic build ran with one thread per CPU looping
  `bpf()` hash map updates and deletes.
- **6.12:** a c7i.xlarge with Debian 13, kernel 6.12. Six rounds of main, the
  classic build and no agent, order rotated, each pinned to one CPU: 30,000
  forks and 15,000 forks with exec. Cost is the program's `run_time_ns` per
  run, which leaves out the perf path around a classic program, and the
  caller's time per operation. Another Rezolus agent with `tp_btf` exit
  programs ran on the host throughout.

## Results

**7.0, main.** Exits were missed in 5 of 6 repeats, 134 of 108,630 (55, 60,
6, 4, 0 and 9), and whole process exits were lost in 3 of them (15, 7 and
4); the rest were threads that were not the last of their process. In every
repeat the exit program's runs plus its `recursion_misses` equalled the
exits the kernel fired. So the lost exits are runs the kernel skipped and
counted (question 1). That preemption made the skips is read from source, not
measured.

**7.0, classic programs.** 0 of 108,633 exits missed, and no miss of either
classic program (question 2). But the agent's `softirq_entry` and
`softirq_exit` programs, then classic tracepoint programs too, missed 237 to
296 runs each per repeat, 1,608 of about 480,000 (0.33 %); under main they
missed none. With `bpf()` map operations looping on every CPU, the classic
exit program missed 392 of 18,105 exits in one repeat; main was not run under
that load, so whether it loses more or fewer is not measured.

**6.12.** Both builds counted every exit. With the classic programs, the
softirq programs missed runs in 11 of 12 benchmark windows (124 in all,
about 270,000 exits), and so did those of the other agent on the host, by the
same numbers; main and no agent had none in 24 windows. The program body
cost, mean of six repeats (95 % interval of the paired difference):

| | main (`tp_btf`) | classic | difference |
|---|---|---|---|
| exit after a fork | 257.5 ns | 313.9 ns | +56.5 (52 to 61) |
| exit after a fork and exec | 283.3 ns | 357.2 ns | +73.9 (65 to 83) |
| exec | 77.7 ns | 102.9 ns | +25.2 (22 to 28) |

In the caller's time per operation, fork and exit moved by −599 ns (−1,793
to +594) and fork, exec and exit by +1,342 ns (+325 to +2,359), on paths of
about 38 and 73 µs (question 3).

## Why the softirq programs missed

A classic tracepoint program, like a kprobe, checks the per-CPU
`bpf_prog_active` guard (`trace_call_bpf`), which every classic, kprobe and
perf event program on the host shares, whoever loaded it. While the classic
exit or exec program runs, preemption is off but interrupts are not: an
interrupt on that CPU, and the softirqs it runs on its way out, find the
guard held, and every classic or kprobe program in them is skipped. A
`tp_btf` exit program never takes that guard, which fits main's softirq
programs missing nothing. Read from source; not traced per event.

## Design

1. **Classic exit and exec programs only from 7.0.** Before 7.0 they gain
   nothing and cost softirq runs, the agent's and other tools'. Below 7.0,
   where `/proc/sys/kernel/osrelease` cannot be read or parsed, and where
   tracefs does not list the events, the `tp_btf` program is loaded with
   kernel BTF and the `raw_tp` program without, as before
   (`src/agent/samplers/cpu/linux/usage/programs.rs`). The change in 7.0 is
   in inline tracepoint macros and leaves no function, symbol or type to test
   for, so the choice is by release: a kernel numbered below 7.0 that
   backports it keeps the old programs, can miss exits as main does on 7.0,
   and shows it in `rezolus_bpf_recursion_misses`.
2. **Softirq entry and exit as `tp_btf` and `raw_tp` twins with one handler,
   on every kernel**, the `tp_btf` pair where kernel BTF describes both
   tracepoints. Their per-program count is held only by another run of the
   same program. Without `PREEMPT_RT` that cannot happen: `handle_softirqs`
   runs both tracepoints with `SOFTIRQ_OFFSET` in the preempt count (7.0
   `kernel/softirq.c:579`), and an interrupt meanwhile does not start
   softirqs since `in_interrupt()` is true. This also stops them missing when
   any other kprobe, classic program or `bpf()` map operation holds the
   shared guard, which they could on main. On `PREEMPT_RT` from 6.18 without
   `PREEMPT_RT_NEEDS_BH_LOCK`, two tasks' softirqs on one CPU can interleave
   (7.0 `kernel/softirq.c:169`); then the one start stamp per CPU can lose a
   softirq's time or measure it from the other's start, whichever kind of
   program reads it. From 7.0 the `tp_btf` and `raw_tp` programs can also be
   preempted mid-run there, and a softirq's count can then be lost.

What still misses from 7.0: an exit or exec while a preempted `bpf()` map
operation holds the guard on its CPU; and, while the exit or exec program
runs, the agent's programs in an interrupt on that CPU that are classic or
kprobes: `network_interfaces` (`kfree_skb`, `net_dev_xmit`, the driver
transmit-timeout kprobes), `tcp_retransmit`, `tcp_connect_latency`'s
`tcp_destroy_sock`, and where their kprobe twins are loaded `tcp_receive`,
`tcp_traffic`'s `tcp_cleanup_rbuf` (reached from a softirq with kernel TLS, for example),
`cpuacct_account_field` and `cpu_bandwidth`'s period-timer, throttle and
unthrottle programs.

## Ruled out

- `bpf_preempt_disable()` inside a `tp_btf` exit program: enabling
  preemption again can reschedule while the program still holds its
  recursion count.
- Correcting the counts from `recursion_misses`: a miss carries no cause,
  cgroup or CPU time, and counts threads with processes.
- Loading a second exit program as a fallback: it would need deduplication
  and a fixed attach order.

## Not measured yet

The design above: exits and softirqs on 7.0 with it, the softirq programs'
cost as `tp_btf`, which programs load on 6.12 and on 7.0, and both builds
under looping `bpf()` map operations. Bare-metal 7.0 has not been run.
