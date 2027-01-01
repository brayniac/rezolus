// SPDX-License-Identifier: GPL-2.0
// Copyright (c) 2026 The Rezolus Authors

// Per-block-device counter banks. A block request hook has the request, and
// through it the disk; this header turns the disk's dev_t into a slot and
// indexes a counter map laid out as possible CPUs x MAX_BLOCK_DEVICES
// cacheline-padded banks, which the userspace SlotCounters reader
// (bpf/counters.rs) sums per slot. Assignment and the slot-0 rule are
// documented in bpf/block_devices.rs.

#ifndef BLOCK_DEVICE_H
#define BLOCK_DEVICE_H

#include <vmlinux.h>
#include <bpf/bpf_helpers.h>
#include <bpf/bpf_core_read.h>
#include "btf_read.h"
#include "core_fixes.h"

// Must match crate::agent::bpf::block_devices::MAX_BLOCK_DEVICES.
#define MAX_BLOCK_DEVICES 64

// The kernel's MINORBITS: dev_t is the major above 20 bits of minor.
#define BDEV_MINORBITS 20

// dev_t -> slot. Written by userspace from /sys/block on each rescan; BPF
// only reads it. A HASH rather than an ARRAY (principle 5) because dev_t is a
// sparse 32-bit key and cannot index a bounded array; the principle's
// objection to hash maps -- update contention on a hot path -- does not apply
// to a map BPF never updates.
struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __type(key, u32);
    __type(value, u32);
    __uint(max_entries, MAX_BLOCK_DEVICES);
} bdev_slots SEC(".maps");

// The disk a request belongs to, or NULL (a passthrough command on a queue
// with no disk, such as an NVMe admin command). `rq->rq_disk` until v5.16
// (removed by f3fa33acca9f in v5.17), `rq->q->disk` from v5.15 (added by
// d152c682f03c); CO-RE picks the one the running kernel has, as get_disk()
// in core_fixes.h does. `btf` is a compile-time constant: true when `rq` is a
// BTF pointer (a tp_btf argument), whose fields are direct loads.
static __always_inline struct gendisk* request_disk(struct request* rq, bool btf) {
    struct request___x* r = (void*)rq;
    struct request_queue___x* q;

    if (bpf_core_field_exists(r->rq_disk)) {
        return BTF_READ(btf, r, rq_disk);
    }

    q = BTF_READ(btf, r, q);
    if (!q) {
        return NULL;
    }
    return BTF_READ(btf, q, disk);
}

// The dev_t of a disk, MKDEV(major, first_minor), as its /sys/block/<name>/dev
// file spells it; 0 (no mapping, slot 0) for NULL.
static __always_inline u32 disk_dev(struct gendisk* disk, bool btf) {
    if (!disk) {
        return 0;
    }

    u32 major = BTF_READ(btf, disk, major);
    u32 minor = BTF_READ(btf, disk, first_minor);
    return (major << BDEV_MINORBITS) | minor;
}

// The slot for a device: its assignment, or 0 ("other") for a device the
// table does not know yet, or a stale value past the bound.
static __always_inline u32 bdev_slot(u32 dev) {
    u32* slot = bpf_map_lookup_elem(&bdev_slots, &dev);

    if (slot && *slot < MAX_BLOCK_DEVICES) {
        return *slot;
    }

    return 0;
}

// The slot of the disk a request belongs to.
static __always_inline u32 request_slot(struct request* rq, bool btf) {
    return bdev_slot(disk_dev(request_disk(rq, btf), btf));
}

// Index of `counter` in CPU `cpu`'s bank for `slot`; the reader computes the
// same (counters.rs `slot_index`).
static __always_inline u32 bdev_counter_idx(u32 cpu, u32 slot, u32 counter, u32 width) {
    return (cpu * MAX_BLOCK_DEVICES + slot) * width + counter;
}

#endif
