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
//! Every entry of `/sys/block` with a `dev` file, an `mq` directory and a
//! nonzero `size`. Whole disks only, since a request belongs to the disk,
//! not to a partition (a partition's I/O is counted under its disk). The
//! kernel creates `mq` for a blk-mq queue only (`blk_register_queue` calls
//! `blk_mq_sysfs_register`, `__blk_mq_register_dev` before v6.0, when
//! `queue_is_mq`, v5.8 through v7.4), and only a blk-mq queue completes
//! requests: bio-based devices (device-mapper linear, striped and crypt
//! targets, md, zram, the head disk of native NVMe multipath) pass their I/O
//! to the disks below them and take no slot, however many of them a host
//! has. Request-based device-mapper (multipath), loop, nbd, virtio-blk,
//! NVMe and SCSI disks are blk-mq. A disk with no media (an unattached loop
//! device, an empty optical drive) has size 0 and takes no slot until it has
//! a size.
//!
//! # Hidden disks
//!
//! A hidden disk (`GENHD_FL_HIDDEN`: the per-path disk of native NVMe
//! multipath, `nvme0c0n1`) completes the requests of its path and has a
//! `dev_t` (`major`, `first_minor`, from the extended minor allocator, unique
//! while the disk exists) but no `dev` file, because `device_add_disk` sets
//! the device's `devt` only for a disk that is not hidden. A scan cannot find
//! its `dev_t`, so the program reports it: on a lookup miss it records the
//! disk's `dev_t`, `disk_name` and `diskseq` in `bdev_unknown`, which the
//! reader drains into [`note_unknown`] when slot 0 moves. A reported disk
//! takes a slot at the next scan while `/sys/block/<name>` exists with no
//! `dev` file, with `mq`, a nonzero `size` and (v5.15 and later) the reported
//! `diskseq`; otherwise the report is dropped. Each path is its own series
//! under its own name.
//!
//! # Slot 0 is "other"
//!
//! Every counted request lands in exactly one slot. Slot 0,
//! `device="other"`, takes a request whose disk the table does not know (a
//! disk younger than the last scan, one past the cap, one that is neither
//! in `/sys/block` with a `dev` file nor reported) or that has no disk (a
//! passthrough command on a queue without one). Movement in slot 0 asks for
//! a rescan, so a new disk has its own series within two refreshes of its
//! first request; the requests before that stay in "other". A rescan that
//! was asked for and changed nothing doubles the least time before the next
//! asked-for one, from [`RESCAN_FLOOR`] up to [`RESCAN_INTERVAL`], so a
//! request that no scan can place (a disk past the cap, a queue with no disk)
//! does not walk `/sys/block` every second. A report the last scan dropped
//! (a disk past the cap is reported again after every scan) does not bring
//! the floor back; a new report, or a scan that changed something, does. So
//! a new disk normally waits for the first refresh at least 1 s after the
//! last scan, and never more than [`RESCAN_INTERVAL`] (10 s).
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

/// The least time between asked-for rescans, while they find something. A
/// disk beyond the cap moves slot 0 on every refresh; without a floor each
/// refresh would walk `/sys/block`. Doubles, up to [`RESCAN_INTERVAL`], after
/// each asked-for rescan that changed nothing.
const RESCAN_FLOOR: Duration = Duration::from_secs(1);

/// The most hidden disks the table remembers from the program's reports.
const MAX_REPORTED: usize = MAX_BLOCK_DEVICES;

/// The kernel's `DISK_NAME_LEN`; `struct bdev_name` in `bpf/block_device.h`
/// is the name and then the `diskseq`.
const BDEV_NAME_LEN: usize = 32;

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

    const UNKNOWN_MAP: Option<&'static str> = Some("bdev_unknown");

    fn note_unknown(dev: u32, value: &[u8]) {
        note_unknown(dev, value)
    }
}

/// A disk the program met with no slot, as it described it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Reported {
    name: String,
    /// 0 before v5.15, which has no `diskseq`.
    diskseq: u64,
}

struct Registry {
    assignment: Arc<Assignment>,
    last_scan: Option<Instant>,
    rescan_requested: bool,
    /// The least time between asked-for rescans, doubled by each one that
    /// changed nothing (see [`RESCAN_FLOOR`]).
    floor: Duration,
    /// Disks over the cap at the last scan, so the warning fires on change.
    dropped: usize,
    /// Hidden disks the program reported, by `dev_t`, re-checked against
    /// `/sys/block` at every scan.
    reported: BTreeMap<u32, Reported>,
    /// The reports the last scan dropped, replaced at every scan. A disk
    /// past the cap is among the scanned disks, so each scan drops its
    /// report and the program reports it again; that report is not new and
    /// must not bring the floor back.
    refused: BTreeMap<u32, Reported>,
}

impl Registry {
    fn new() -> Self {
        Self {
            assignment: Arc::new(Assignment::default()),
            last_scan: None,
            rescan_requested: false,
            floor: RESCAN_FLOOR,
            dropped: 0,
            reported: BTreeMap::new(),
            refused: BTreeMap::new(),
        }
    }

    /// Whether a scan is due at `now`, and whether it is an asked-for one.
    fn due(&self, now: Instant) -> Option<bool> {
        let Some(last) = self.last_scan else {
            return Some(false);
        };
        let elapsed = now.saturating_duration_since(last);
        if elapsed >= RESCAN_INTERVAL {
            Some(false)
        } else if self.rescan_requested && elapsed >= self.floor {
            Some(true)
        } else {
            None
        }
    }

    /// Record a scan at `now`: an asked-for scan that changed nothing
    /// doubles the floor; a change resets it.
    fn scanned(&mut self, now: Instant, asked: bool, changed: bool) {
        self.rescan_requested = false;
        self.last_scan = Some(now);
        if changed {
            self.floor = RESCAN_FLOOR;
        } else if asked {
            self.floor = (self.floor * 2).min(RESCAN_INTERVAL);
        }
    }

    /// Remember a disk the program reported. A report the table did not
    /// have, and the last scan did not drop, resets the floor, since the
    /// next scan may place it. A report replaces any other under the same
    /// name: that disk was removed and added again with a new `dev_t`, and
    /// before v5.15 (no `diskseq`) the old report would still check out.
    fn report(&mut self, dev: u32, reported: Reported) {
        if self.reported.get(&dev) == Some(&reported) {
            return;
        }
        if !self.reported.contains_key(&dev) && self.reported.len() >= MAX_REPORTED {
            return;
        }
        if self.refused.get(&dev) != Some(&reported) {
            self.floor = RESCAN_FLOOR;
        }
        self.reported.retain(|_, r| r.name != reported.name);
        self.reported.insert(dev, reported);
    }

    /// Scan `sys_block` when a scan is due at `now`.
    fn refresh(&mut self, sys_block: &Path, now: Instant) {
        let Some(asked) = self.due(now) else {
            return;
        };
        let changed = match scan(sys_block) {
            Ok(mut devices) => {
                devices.extend(hidden(
                    sys_block,
                    &mut self.reported,
                    &mut self.refused,
                    &devices,
                ));
                assign(self, devices)
            }
            Err(e) => {
                warn!(
                    "block device slots: could not read {}: {e}",
                    sys_block.display()
                );
                false
            }
        };
        self.scanned(now, asked, changed);
    }
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(|| Mutex::new(Registry::new()));

/// The current assignment, rescanning `/sys/block` first when one is due:
/// [`RESCAN_INTERVAL`] has passed, or [`request_rescan`] was called and at
/// least the current floor has passed (from [`RESCAN_FLOOR`] up to
/// [`RESCAN_INTERVAL`]), or this is the first call.
pub fn current() -> Arc<Assignment> {
    let mut registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    registry.refresh(Path::new(SYS_BLOCK), Instant::now());
    registry.assignment.clone()
}

/// Ask for `/sys/block` to be re-read on the next [`current`] call.
pub fn request_rescan() {
    REGISTRY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .rescan_requested = true;
}

/// An entry of the program's `bdev_unknown` map: `dev` has no slot, and the
/// program read `value` (`struct bdev_name`) from its disk.
pub fn note_unknown(dev: u32, value: &[u8]) {
    let Some(reported) = parse_reported(value) else {
        debug!(
            "block device slots: unknown-disk entry of {} bytes",
            value.len()
        );
        return;
    };
    REGISTRY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .report(dev, reported);
}

/// `struct bdev_name`: a NUL-padded name, then the `diskseq`.
fn parse_reported(value: &[u8]) -> Option<Reported> {
    let name = value.get(..BDEV_NAME_LEN)?;
    let diskseq = value.get(BDEV_NAME_LEN..BDEV_NAME_LEN + 8)?;
    let len = name.iter().position(|&b| b == 0).unwrap_or(BDEV_NAME_LEN);
    let name = std::str::from_utf8(&name[..len]).ok()?.to_string();
    if name.is_empty() {
        return None;
    }
    Some(Reported {
        name,
        diskseq: u64::from_ne_bytes(diskseq.try_into().ok()?),
    })
}

fn read_trim(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
}

/// The disks under `sys_block` that can complete a request: those with a
/// readable `dev`, an `mq` directory and a nonzero `size`. Only reads small
/// sysfs attributes, which never block on the device.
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
        if !completes_requests(&dir) {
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

/// Whether the disk at `dir` can complete a request: a blk-mq queue (`mq`)
/// with media (`size` not 0).
fn completes_requests(dir: &Path) -> bool {
    let size: u64 = read_trim(&dir.join("size"))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    size != 0 && dir.join("mq").is_dir()
}

/// The reported hidden disks that still check out against `sys_block`, as
/// table entries. A report is dropped when its `dev_t` is one of the
/// scanned disks (`found`; a disk younger than the last scan, or past the
/// cap, is reported too), or when `/sys/block/<name>` is gone, has a `dev`
/// file, cannot complete requests or has another `diskseq`: the disk was
/// removed, and the program reports whatever has the `dev_t` now on its next
/// request. The dropped reports replace `refused`.
fn hidden(
    sys_block: &Path,
    reported: &mut BTreeMap<u32, Reported>,
    refused: &mut BTreeMap<u32, Reported>,
    found: &[BlockDevice],
) -> Vec<BlockDevice> {
    let mut out = Vec::new();
    refused.clear();
    reported.retain(|&dev, r| {
        if found.iter().any(|d| d.dev == dev) {
            refused.insert(dev, r.clone());
            return false;
        }
        // sysfs spells a '/' in a disk name as '!'.
        let dir = sys_block.join(r.name.replace('/', "!"));
        if !dir.is_dir() || dir.join("dev").exists() || !completes_requests(&dir) {
            refused.insert(dev, r.clone());
            return false;
        }
        let diskseq = read_trim(&dir.join("diskseq")).and_then(|s| s.parse::<u64>().ok());
        if r.diskseq != 0 && diskseq != Some(r.diskseq) {
            refused.insert(dev, r.clone());
            return false;
        }
        out.push(BlockDevice {
            dev,
            devnum: format!("{}:{}", dev >> 20, dev & ((1 << 20) - 1)),
            name: r.name.clone(),
            diskseq: (r.diskseq != 0).then_some(r.diskseq),
        });
        true
    });
    out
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
    use super::super::slots::SlotChange;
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

    /// A `/sys/block/<name>` directory; `dev` of `None` is a hidden disk.
    fn sysfs_disk(
        root: &Path,
        name: &str,
        dev: Option<&str>,
        size: &str,
        diskseq: Option<&str>,
        mq: bool,
    ) {
        let d = root.join(name);
        std::fs::create_dir_all(&d).unwrap();
        if let Some(dev) = dev {
            std::fs::write(d.join("dev"), format!("{dev}\n")).unwrap();
        }
        std::fs::write(d.join("size"), format!("{size}\n")).unwrap();
        if let Some(seq) = diskseq {
            std::fs::write(d.join("diskseq"), format!("{seq}\n")).unwrap();
        }
        if mq {
            std::fs::create_dir_all(d.join("mq").join("0")).unwrap();
        }
    }

    #[test]
    fn scan_reads_dev_size_and_diskseq_and_skips_empty_disks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        sysfs_disk(
            root,
            "nvme0n1",
            Some("259:0"),
            "7814037168",
            Some("1"),
            true,
        );
        sysfs_disk(root, "loop0", Some("7:0"), "0", Some("5"), true);
        sysfs_disk(root, "sda", Some("8:0"), "1000", None, true);
        let mut devices = scan(root).unwrap();
        devices.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(
            devices,
            vec![disk("nvme0n1", "259:0", Some(1)), disk("sda", "8:0", None),]
        );
    }

    /// Bio-based devices (device-mapper linear, md, zram, the NVMe multipath
    /// head) have no `mq` and complete no request: no slot, however many.
    #[test]
    fn scan_skips_disks_without_a_blk_mq_queue() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for i in 0..100 {
            sysfs_disk(
                root,
                &format!("dm-{i}"),
                Some(&format!("253:{i}")),
                "1000",
                Some("3"),
                false,
            );
        }
        sysfs_disk(root, "md0", Some("9:0"), "1000", Some("4"), false);
        sysfs_disk(root, "zram0", Some("252:0"), "1000", Some("5"), false);
        sysfs_disk(root, "dm-100", Some("253:100"), "1000", Some("6"), true); // multipath
        sysfs_disk(root, "loop0", Some("7:0"), "1000", Some("7"), true);
        sysfs_disk(root, "sda", Some("8:0"), "1000", Some("8"), true);
        let mut names: Vec<String> = scan(root).unwrap().into_iter().map(|d| d.name).collect();
        names.sort();
        assert_eq!(names, vec!["dm-100", "loop0", "sda"]);
    }

    fn name_value(name: &str, diskseq: u64) -> Vec<u8> {
        let mut v = vec![0u8; BDEV_NAME_LEN];
        v[..name.len()].copy_from_slice(name.as_bytes());
        v.extend_from_slice(&diskseq.to_ne_bytes());
        v
    }

    #[test]
    fn a_reported_value_parses_as_the_bpf_struct() {
        assert_eq!(
            parse_reported(&name_value("nvme0c0n1", 12)),
            Some(Reported {
                name: "nvme0c0n1".to_string(),
                diskseq: 12
            })
        );
        assert_eq!(parse_reported(&name_value("", 1)), None);
        assert_eq!(parse_reported(&[0u8; 8]), None);
    }

    /// Native NVMe multipath: requests carry the hidden path disks, which
    /// have no `dev` file. Reported by the program, each path takes a slot
    /// under its own name; the head has no `mq` and takes none.
    #[test]
    fn reported_hidden_paths_take_slots_under_their_own_names() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        sysfs_disk(root, "nvme0n1", Some("259:0"), "1000", Some("3"), false);
        sysfs_disk(root, "nvme0c0n1", None, "1000", Some("1"), true);
        sysfs_disk(root, "nvme0c1n1", None, "1000", Some("2"), true);
        sysfs_disk(root, "sda", Some("8:0"), "1000", Some("4"), true);

        let mut r = Registry::new();
        let c0 = kernel_dev("259:1").unwrap();
        let c1 = kernel_dev("259:2").unwrap();
        let stale = kernel_dev("259:7").unwrap();
        let mut reported = BTreeMap::new();
        for (dev, name, seq) in [
            (c0, "nvme0c0n1", 1),
            (c1, "nvme0c1n1", 2),
            (stale, "nvme9c9n9", 9),
        ] {
            reported.insert(dev, parse_reported(&name_value(name, seq)).unwrap());
        }
        // sda was reported too, before the scan found it.
        reported.insert(
            kernel_dev("8:0").unwrap(),
            parse_reported(&name_value("sda", 4)).unwrap(),
        );
        r.reported = reported;

        let mut devices = scan(root).unwrap();
        devices.extend(hidden(root, &mut r.reported, &mut r.refused, &devices));
        assert!(assign(&mut r, devices));
        assert_eq!(
            occupants(&r),
            vec![
                (1, "nvme0c0n1".to_string()),
                (2, "nvme0c1n1".to_string()),
                (3, "sda".to_string()),
            ]
        );
        assert_eq!(r.assignment.slots[1].as_ref().unwrap().dev, c0);
        assert_eq!(r.assignment.slots[1].as_ref().unwrap().devnum, "259:1");
        assert_eq!(
            r.reported.keys().copied().collect::<Vec<_>>(),
            vec![c0, c1],
            "the scanned disk's and the vanished disk's reports are dropped"
        );

        // Path 1 goes away and comes back as another disk (new diskseq): the
        // old report no longer checks out and its slot is freed.
        std::fs::write(root.join("nvme0c1n1").join("diskseq"), "8\n").unwrap();
        // Path 0 is removed.
        std::fs::remove_dir_all(root.join("nvme0c0n1")).unwrap();
        let mut devices = scan(root).unwrap();
        devices.extend(hidden(root, &mut r.reported, &mut r.refused, &devices));
        assert!(assign(&mut r, devices));
        assert_eq!(occupants(&r), vec![(3, "sda".to_string())]);
        assert!(r.reported.is_empty());
    }

    /// Before v5.15 there is no diskseq: a report of 0 checks only the name.
    #[test]
    fn a_report_without_a_diskseq_checks_the_name_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        sysfs_disk(root, "nvme0c0n1", None, "1000", None, true);
        let mut reported = BTreeMap::new();
        reported.insert(7, parse_reported(&name_value("nvme0c0n1", 0)).unwrap());
        let found = hidden(root, &mut reported, &mut BTreeMap::new(), &[]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].diskseq, None);
    }

    #[test]
    fn asked_for_scans_that_change_nothing_back_off_to_the_interval() {
        let mut r = Registry::new();
        let t0 = Instant::now();
        assert_eq!(r.due(t0), Some(false), "the first call scans");
        r.scanned(t0, false, true);
        assert_eq!(r.due(t0), None);

        // Slot 0 keeps moving and nothing changes: 1 s, 2 s, 4 s, 8 s, 10 s.
        let mut t = t0;
        let mut waits = Vec::new();
        for _ in 0..6 {
            r.rescan_requested = true;
            let mut waited = Duration::ZERO;
            while r.due(t + waited).is_none() {
                waited += Duration::from_millis(500);
            }
            waits.push(waited.as_secs_f64());
            t += waited;
            let asked = r.due(t).unwrap();
            r.scanned(t, asked, false);
        }
        assert_eq!(waits, vec![1.0, 2.0, 4.0, 8.0, 10.0, 10.0]);

        // A change, or a new report, brings the floor back.
        r.scanned(t, true, true);
        assert_eq!(r.floor, RESCAN_FLOOR);
        r.floor = RESCAN_INTERVAL;
        r.report(9, parse_reported(&name_value("nvme0c0n1", 1)).unwrap());
        assert_eq!(r.floor, RESCAN_FLOOR);
        r.floor = RESCAN_INTERVAL;
        r.report(9, parse_reported(&name_value("nvme0c0n1", 1)).unwrap());
        assert_eq!(r.floor, RESCAN_INTERVAL, "a report it already has does not");
    }

    /// 70 busy disks: the 7 past the cap move slot 0 on every refresh and
    /// are reported again after each scan drops their reports. Those
    /// reports are not new, so the asked-for scans still back off.
    #[test]
    fn disks_past_the_cap_reported_again_do_not_undo_the_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let disks: Vec<(u32, String)> = (0..70)
            .map(|i| {
                let name = format!("sd{i:03}");
                let devnum = format!("8:{}", i * 16);
                sysfs_disk(root, &name, Some(&devnum), "1000", Some("1"), true);
                (kernel_dev(&devnum).unwrap(), name)
            })
            .collect();
        let past_cap = &disks[MAX_BLOCK_DEVICES - 1..];
        assert_eq!(past_cap.len(), 7);

        let mut r = Registry::new();
        let t0 = Instant::now();
        let mut scans = Vec::new();
        for second in 0..60u64 {
            let now = t0 + Duration::from_secs(second);
            if second > 0 {
                // A refresh: slot 0 moved, the reader drained the reports.
                for (dev, name) in past_cap {
                    r.report(*dev, parse_reported(&name_value(name, 1)).unwrap());
                }
                r.rescan_requested = true;
            }
            let before = r.last_scan;
            r.refresh(root, now);
            if r.last_scan != before {
                scans.push(second);
            }
        }
        assert_eq!(r.dropped, 7);
        assert_eq!(scans, vec![0, 1, 3, 7, 15, 25, 35, 45, 55]);
    }

    /// Before v5.15 (no diskseq), a hidden path removed and added again with
    /// a new `dev_t` between two scans keeps one slot under its name.
    #[test]
    fn a_hidden_path_back_under_a_new_dev_t_holds_one_slot() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        sysfs_disk(root, "nvme0c0n1", None, "1000", None, true);
        let mut r = Registry::new();
        r.report(1, parse_reported(&name_value("nvme0c0n1", 0)).unwrap());
        r.report(2, parse_reported(&name_value("nvme0c0n1", 0)).unwrap());
        r.refresh(root, Instant::now());
        let held: Vec<(u32, String)> = r
            .assignment
            .slots
            .iter()
            .flatten()
            .map(|d| (d.dev, d.name.clone()))
            .collect();
        assert_eq!(held, vec![(2, "nvme0c0n1".to_string())]);
    }

    /// Apply a reader's changes to a model of the BPF lookup map and the
    /// slots it labels, the way `SlotCounters::apply` does, and check that
    /// afterwards the map holds exactly the assignment.
    struct Model {
        lookup: HashMap<u32, usize>,
        slots: Vec<Option<BlockDevice>>,
        applied: Assignment,
    }

    impl Model {
        fn new() -> Self {
            Self {
                lookup: HashMap::new(),
                slots: vec![None; MAX_BLOCK_DEVICES],
                applied: Assignment::default(),
            }
        }

        fn apply(&mut self, after: &Assignment) {
            for change in super::super::slots::slot_changes(&self.applied, after) {
                match change {
                    SlotChange::Vacate { slot, dev } => {
                        self.lookup.remove(&dev);
                        self.slots[slot] = None;
                    }
                    SlotChange::Occupy { slot } => {
                        let d = after.slots[slot].clone().unwrap();
                        assert!(
                            self.slots[slot].is_none(),
                            "slot {slot} occupied while mapped"
                        );
                        self.lookup.insert(d.dev, slot);
                        self.slots[slot] = Some(d);
                    }
                    SlotChange::Relabel { slot } => {
                        self.slots[slot] = after.slots[slot].clone();
                    }
                }
            }
            self.applied = after.clone();
            let expected: HashMap<u32, usize> = after
                .slots
                .iter()
                .enumerate()
                .filter_map(|(slot, d)| d.as_ref().map(|d| (d.dev, slot)))
                .collect();
            assert_eq!(self.lookup, expected, "lookup map differs from {after:?}");
            assert_eq!(self.slots, after.slots);
        }
    }

    /// A loop device attached again (new diskseq, same dev_t) while a lower
    /// slot is free moves down. Vacating slot by slot deleted the mapping
    /// the lower slot's Occupy had just written.
    #[test]
    fn a_device_that_moves_to_a_lower_slot_stays_mapped() {
        let mut r = Registry::new();
        let mut model = Model::new();
        for scan in [
            vec![
                disk("dm-0", "253:0", Some(1)),
                disk("loop0", "7:0", Some(5)),
            ],
            vec![disk("loop0", "7:0", Some(5))],
            vec![disk("loop0", "7:0", Some(6))],
        ] {
            assign(&mut r, scan);
            model.apply(&r.assignment);
        }
        assert_eq!(occupants(&r), vec![(1, "loop0".to_string())]);
        assert_eq!(model.lookup.get(&kernel_dev("7:0").unwrap()), Some(&1));
    }

    /// Random scans over a pool larger than the slots, with devices that
    /// come, go and come back under a new diskseq: after every scan the
    /// lookup map holds exactly the assignment, no dev_t holds two slots,
    /// and the overflow count is what did not fit.
    #[test]
    fn random_scans_keep_the_lookup_map_exact() {
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let pool = MAX_BLOCK_DEVICES + 16;
        let mut seqs: Vec<u64> = (0..pool as u64).collect();
        let mut r = Registry::new();
        let mut model = Model::new();
        for _ in 0..2000 {
            let mut devices = Vec::new();
            for (i, seq) in seqs.iter_mut().enumerate() {
                let roll = next() % 100;
                if roll < 5 {
                    *seq += pool as u64; // removed and re-added
                }
                if roll < 60 {
                    devices.push(disk(&format!("d{i:03}"), &format!("7:{i}"), Some(*seq)));
                }
            }
            let present = devices.len();
            assign(&mut r, devices);
            model.apply(&r.assignment);
            let assigned = r.assignment.members().len() - 1;
            assert_eq!(assigned + r.dropped, present);
        }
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
