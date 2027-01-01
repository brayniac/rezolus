//! Block device slots for the per-device `blockio` counters.
//!
//! `block_rq_complete` and `block_rq_requeue` have the request in hand, and
//! through it the disk (`rq->q->disk`, `rq->rq_disk` before v5.17), whose
//! `dev_t` is `MKDEV(disk->major, disk->first_minor)`: the `dev` file of the
//! disk's `/sys/block/<name>` directory. As with filesystems
//! (`bpf/filesystems.rs`, whose model this follows), userspace owns the
//! `dev_t → slot` table and BPF only reads it: the lookup map is a
//! `BPF_MAP_TYPE_HASH` because a `dev_t` is a sparse key, and principle 5's
//! objection to hash maps, update contention on a hot path, does not arise
//! for a map BPF never writes.
//!
//! # Which devices
//!
//! Every entry of `/sys/block` whose `size` is not 0: whole disks only, since
//! a request belongs to the disk, not to a partition (a partition's I/O is
//! counted under its disk). Device-mapper, md, loop, zram and nbd devices are
//! entries too; which of them complete requests is in `docs/metrics.md`. A
//! device with no media (an unattached loop device, an empty optical drive)
//! has size 0 and completes no read or write, so it takes no slot until it
//! has a size.
//!
//! # Slot 0 is "other"
//!
//! Every counted request lands in some slot, so the sum over `device` is the
//! host total the metrics carried before they had the label. Slot 0,
//! `device="other"`, takes a request whose disk the table does not know (a
//! disk younger than the last scan, one past the cap) or that has no disk.
//! Movement in slot 0 asks for a rescan (at most once per [`RESCAN_FLOOR`]),
//! so a new disk has its own series within two refreshes of its first
//! request; the requests before that stay in "other".
//!
//! # Stability
//!
//! A disk keeps its slot while it exists. A disk that goes away frees its
//! slot, and the slot's counters are zeroed (while no `dev_t` maps to it)
//! before another disk takes it. A disk that comes back, or a new disk that
//! takes the same name and `dev_t`, is a new occupant when the kernel gave
//! it a new `diskseq` (v5.15 and later): its slot is zeroed and its series
//! starts again from zero rather than continuing the old disk's count.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::{debug, info, warn};

use super::filesystems::kernel_dev;
use super::slots::{SlotItem, SlotTable};

const SYS_BLOCK: &str = "/sys/block";

/// The number of block device slots per CPU: slot 0 is "other", 63 are
/// assignable. Must match `MAX_BLOCK_DEVICES` in `bpf/block_device.h`.
pub use crate::agent::MAX_BLOCK_DEVICES;

/// How often `/sys/block` is re-read when nothing asks sooner. Bounds how
/// long a removed disk holds its slot.
const RESCAN_INTERVAL: Duration = Duration::from_secs(10);

/// The least time between rescans. A disk beyond the cap moves slot 0 on
/// every refresh; without a floor each refresh would walk `/sys/block`.
const RESCAN_FLOOR: Duration = Duration::from_secs(1);

/// The label slot 0 carries.
pub const OTHER: &str = "other";

/// One disk holding a slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockDevice {
    /// The kernel's `dev_t`: what the BPF program computes from the disk.
    pub dev: u32,
    /// `major:minor`.
    pub devnum: String,
    /// The kernel's name for the disk (`nvme1n1`, `sda`, `dm-0`, `loop3`).
    pub name: String,
    /// The disk's sequence number (`/sys/block/<name>/diskseq`, v5.15+),
    /// which the kernel never reuses.
    pub diskseq: Option<u64>,
}

impl SlotItem for BlockDevice {
    fn dev(&self) -> u32 {
        self.dev
    }

    fn same_device(&self, other: &Self) -> bool {
        self.dev == other.dev && self.diskseq == other.diskseq
    }

    fn labels(&self) -> BTreeMap<String, String> {
        [("device".to_string(), self.name.clone())]
            .into_iter()
            .collect()
    }

    fn describe(&self) -> String {
        format!("{} ({})", self.name, self.devnum)
    }
}

/// Which disk holds which slot, as of one scan.
pub type Assignment = super::slots::Assignment<BlockDevice>;

impl Default for Assignment {
    fn default() -> Self {
        Self::empty(MAX_BLOCK_DEVICES)
    }
}

/// The block device table, as a source of slots for `SlotCounters`.
pub struct BlockDevices;

impl SlotTable for BlockDevices {
    type Item = BlockDevice;
    const SLOTS: usize = MAX_BLOCK_DEVICES;
    const OTHER: (&'static str, &'static str) = ("device", OTHER);
    const NAME: &'static str = "block device slots";

    fn current() -> Arc<Assignment> {
        current()
    }

    fn request_rescan() {
        request_rescan()
    }
}

struct Registry {
    assignment: Arc<Assignment>,
    last_scan: Option<Instant>,
    rescan_requested: bool,
    /// Disks over the cap at the last scan, so the warning fires on change.
    dropped: usize,
}

impl Registry {
    fn new() -> Self {
        Self {
            assignment: Arc::new(Assignment::default()),
            last_scan: None,
            rescan_requested: false,
            dropped: 0,
        }
    }
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(|| Mutex::new(Registry::new()));

/// The current assignment, rescanning `/sys/block` first when one is due:
/// [`RESCAN_INTERVAL`] has passed, or [`request_rescan`] was called and at
/// least [`RESCAN_FLOOR`] has passed, or this is the first call.
pub fn current() -> Arc<Assignment> {
    let mut registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    let due = match registry.last_scan.map(|t| t.elapsed()) {
        None => true,
        Some(elapsed) => {
            elapsed >= RESCAN_INTERVAL || (registry.rescan_requested && elapsed >= RESCAN_FLOOR)
        }
    };
    if due {
        registry.rescan_requested = false;
        registry.last_scan = Some(Instant::now());
        match scan(Path::new(SYS_BLOCK)) {
            Ok(devices) => {
                assign(&mut registry, devices);
            }
            Err(e) => warn!("block device slots: could not read {SYS_BLOCK}: {e}"),
        }
    }
    registry.assignment.clone()
}

/// Ask for `/sys/block` to be re-read on the next [`current`] call.
pub fn request_rescan() {
    REGISTRY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .rescan_requested = true;
}

fn read_trim(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
}

/// The disks under `sys_block` that can complete a request: those with a
/// readable `dev` and a nonzero `size`. Only reads small sysfs attributes,
/// which never block on the device.
fn scan(sys_block: &Path) -> std::io::Result<Vec<BlockDevice>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(sys_block)?.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let dir = sys_block.join(&name);
        let Some(devnum) = read_trim(&dir.join("dev")) else {
            continue;
        };
        let Some(dev) = kernel_dev(&devnum) else {
            continue;
        };
        let size: u64 = read_trim(&dir.join("size"))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if size == 0 {
            continue;
        }
        let diskseq = read_trim(&dir.join("diskseq")).and_then(|s| s.parse().ok());
        out.push(BlockDevice {
            dev,
            devnum,
            name,
            diskseq,
        });
    }
    Ok(out)
}

/// Re-derive the assignment from `devices`. A disk already holding a slot
/// keeps it; a disk that left frees its slot; a new disk takes the lowest
/// free slot above 0, in name order. Returns whether anything changed.
fn assign(registry: &mut Registry, mut devices: Vec<BlockDevice>) -> bool {
    devices.sort_by(|a, b| a.name.cmp(&b.name));

    let mut slots = registry.assignment.slots.clone();
    let mut changed = false;

    // Free the slots of disks that are gone, or whose dev_t now names a
    // different disk (a new diskseq).
    for slot in slots.iter_mut().skip(1) {
        let Some(held) = slot.as_ref() else {
            continue;
        };
        if !devices.iter().any(|d| d.same_device(held)) {
            *slot = None;
            changed = true;
        }
    }

    let by_dev: HashMap<u32, usize> = slots
        .iter()
        .enumerate()
        .filter_map(|(slot, held)| held.as_ref().map(|d| (d.dev, slot)))
        .collect();

    let mut dropped = 0;
    for device in devices {
        match by_dev.get(&device.dev) {
            Some(&slot) => {
                // Same disk: a name cannot change while the disk exists, but
                // keep the table exact if sysfs says otherwise.
                if slots[slot].as_ref() != Some(&device) {
                    slots[slot] = Some(device);
                    changed = true;
                }
            }
            None => match slots.iter().skip(1).position(Option::is_none) {
                Some(free) => {
                    slots[free + 1] = Some(device);
                    changed = true;
                }
                None => dropped += 1,
            },
        }
    }

    if dropped != registry.dropped {
        if dropped > 0 {
            warn!(
                "block device slots: {dropped} disk(s) beyond the {} -slot cap are counted as \
                 device=\"{OTHER}\"",
                MAX_BLOCK_DEVICES - 1
            );
        } else {
            info!("block device slots: every disk has its own slot again");
        }
        registry.dropped = dropped;
    }

    if changed {
        let generation = registry.assignment.generation + 1;
        let assigned = slots.iter().filter(|s| s.is_some()).count();
        registry.assignment = Arc::new(Assignment { generation, slots });
        debug!("block device slots: generation {generation}, {assigned} disk(s) assigned");
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk(name: &str, devnum: &str, diskseq: Option<u64>) -> BlockDevice {
        BlockDevice {
            dev: kernel_dev(devnum).unwrap(),
            devnum: devnum.to_string(),
            name: name.to_string(),
            diskseq,
        }
    }

    fn occupants(r: &Registry) -> Vec<(usize, String)> {
        r.assignment
            .slots
            .iter()
            .enumerate()
            .filter_map(|(s, d)| d.as_ref().map(|d| (s, d.name.clone())))
            .collect()
    }

    fn host() -> Vec<BlockDevice> {
        vec![
            disk("nvme1n1", "259:1", Some(2)),
            disk("nvme0n1", "259:0", Some(1)),
            disk("dm-0", "253:0", Some(3)),
        ]
    }

    #[test]
    fn disks_take_slots_above_zero_in_name_order() {
        let mut r = Registry::new();
        assert!(assign(&mut r, host()));
        assert_eq!(
            occupants(&r),
            vec![
                (1, "dm-0".to_string()),
                (2, "nvme0n1".to_string()),
                (3, "nvme1n1".to_string()),
            ]
        );
        assert_eq!(r.assignment.generation, 1);
        assert_eq!(r.assignment.members(), vec![0, 1, 2, 3]);
        let labels = r.assignment.slots[2].as_ref().unwrap().labels();
        assert_eq!(labels.get("device").map(String::as_str), Some("nvme0n1"));
        assert_eq!(labels.len(), 1);

        // The same scan again changes nothing.
        assert!(!assign(&mut r, host()));
        assert_eq!(r.assignment.generation, 1);
    }

    #[test]
    fn a_removed_disk_frees_its_slot_for_the_next_one_and_others_stay() {
        let mut r = Registry::new();
        assign(&mut r, host());
        // nvme0n1 is removed; a new disk sorting first appears.
        let mut devices = host();
        devices.retain(|d| d.name != "nvme0n1");
        devices.push(disk("sda", "8:0", Some(9)));
        assert!(assign(&mut r, devices));
        assert_eq!(
            occupants(&r),
            vec![
                (1, "dm-0".to_string()),
                (2, "sda".to_string()),
                (3, "nvme1n1".to_string()),
            ],
            "the newcomer reuses the freed slot; the others keep theirs"
        );
        assert_eq!(r.assignment.generation, 2);
    }

    #[test]
    fn a_disk_that_comes_back_with_a_new_diskseq_is_a_new_occupant() {
        let mut r = Registry::new();
        assign(&mut r, host());
        let before = r.assignment.slots[2].clone().unwrap();
        // Same name and dev_t, new diskseq: hot-removed and re-added between
        // two scans.
        let mut devices = host();
        for d in &mut devices {
            if d.name == "nvme0n1" {
                d.diskseq = Some(10);
            }
        }
        assert!(assign(&mut r, devices));
        let after = r.assignment.slots[2].clone().unwrap();
        assert_eq!(after.name, "nvme0n1");
        assert!(
            !before.same_device(&after),
            "the reader zeroes a slot whose occupant is not the same device"
        );
    }

    #[test]
    fn disks_past_the_cap_are_dropped_and_counted() {
        let mut r = Registry::new();
        let devices: Vec<BlockDevice> = (0..(MAX_BLOCK_DEVICES + 4))
            .map(|i| disk(&format!("sd{i:03}"), &format!("8:{}", i * 16), None))
            .collect();
        assert!(assign(&mut r, devices));
        assert_eq!(r.assignment.members().len(), MAX_BLOCK_DEVICES);
        assert_eq!(r.dropped, 5);
        assert_eq!(r.assignment.bound(), MAX_BLOCK_DEVICES);
    }

    #[test]
    fn scan_reads_dev_size_and_diskseq_and_skips_empty_disks() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, dev: &str, size: &str, diskseq: Option<&str>| {
            let d = dir.path().join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("dev"), format!("{dev}\n")).unwrap();
            std::fs::write(d.join("size"), format!("{size}\n")).unwrap();
            if let Some(seq) = diskseq {
                std::fs::write(d.join("diskseq"), format!("{seq}\n")).unwrap();
            }
        };
        write("nvme0n1", "259:0", "7814037168", Some("1"));
        write("loop0", "7:0", "0", Some("5"));
        write("sda", "8:0", "1000", None);
        let mut devices = scan(dir.path()).unwrap();
        devices.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(
            devices,
            vec![
                disk("nvme0n1", "259:0", Some(1)),
                disk("sda", "8:0", None),
            ]
        );
    }

    /// The C header and the Rust constant must agree on the slot count.
    #[test]
    fn the_bpf_header_declares_the_same_slot_count() {
        let header = include_str!("block_device.h");
        let line = format!("#define MAX_BLOCK_DEVICES {MAX_BLOCK_DEVICES}\n");
        assert!(
            header.contains(&line),
            "bpf/block_device.h does not say {line}"
        );
    }
}
