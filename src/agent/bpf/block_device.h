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
// file spells it (a hidden disk has the dev_t but not the file).
static __always_inline u32 disk_dev(struct gendisk* disk, bool btf) {
    u32 major = BTF_READ(btf, disk, major);
    u32 minor = BTF_READ(btf, disk, first_minor);
    return (major << BDEV_MINORBITS) | minor;
}

// The kernel's DISK_NAME_LEN: the size of gendisk's disk_name.
#define BDEV_NAME_LEN 32

// A disk the program met with no slot, as it reads it: its name and, from
// v5.15, its diskseq (0 before).
struct bdev_name {
    char name[BDEV_NAME_LEN];
    u64 diskseq;
};

// dev_t -> name of disks met with no slot. BPF inserts an entry (never
// overwrites one) on a lookup miss; userspace drains the map when slot 0
// moves and deletes what it read. It is how userspace learns a disk it cannot
// find in /sys/block by its dev_t: a hidden disk, such as a native NVMe
// multipath path (`nvme0c0n1`), has a dev_t but no `dev` file. A HASH for the
// reason bdev_slots is one (a sparse dev_t key), and a map BPF writes, which
// principle 5 allows off the hot path: only a request whose disk has no slot
// touches it, with a lookup first, so a disk without a slot costs one insert
// per drain (at most one per refresh) and a lookup per request for as long
// as it has no slot, and a request on a disk with a slot never touches it.
struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __type(key, u32);
    __type(value, struct bdev_name);
    __uint(max_entries, MAX_BLOCK_DEVICES);
} bdev_unknown SEC(".maps");

// gendisk's diskseq, added in v5.15 (cf179948554a).
struct gendisk___diskseq {
    u64 diskseq;
};

// Record a disk that has no slot, once until userspace has read it. The name
// is read with bpf_probe_read_kernel_str for both program flavours: a char
// array is not a pointer field BTF_READ could load directly.
static __noinline void bdev_note_unknown(struct gendisk* disk, u32 dev) {
    struct bdev_name entry = {};
    struct gendisk___diskseq* d = (void*)disk;

    if (bpf_map_lookup_elem(&bdev_unknown, &dev)) {
        return;
    }
    BPF_CORE_READ_STR_INTO(&entry.name, disk, disk_name);
    if (bpf_core_field_exists(d->diskseq)) {
        entry.diskseq = BPF_CORE_READ(d, diskseq);
    }
    bpf_map_update_elem(&bdev_unknown, &dev, &entry, BPF_NOEXIST);
}

// The slot of the disk a request belongs to: its assignment, or 0 ("other")
// for a disk the table does not know yet (recorded in bdev_unknown), a stale
// value past the bound, or a request with no disk.
static __always_inline u32 request_slot(struct request* rq, bool btf) {
    struct gendisk* disk = request_disk(rq, btf);
    u32 dev, *slot;

    if (!disk) {
        return 0;
    }

    dev = disk_dev(disk, btf);
    slot = bpf_map_lookup_elem(&bdev_slots, &dev);
    if (slot) {
        return *slot < MAX_BLOCK_DEVICES ? *slot : 0;
    }

    bdev_note_unknown(disk, dev);
    return 0;
}

// Index of `counter` in CPU `cpu`'s bank for `slot`; the reader computes the
// same (counters.rs `slot_index`).
static __always_inline u32 bdev_counter_idx(u32 cpu, u32 slot, u32 counter, u32 width) {
    return (cpu * MAX_BLOCK_DEVICES + slot) * width + counter;
}

#endif
