//! Device slots for slotted BPF counters, shared by the filesystem table
//! (`bpf/filesystems.rs`) and the block device table (`bpf/block_devices.rs`).
//!
//! A BPF hook has a `dev_t` in hand, a sparse 32-bit key that cannot index a
//! counter bank. A table in userspace gives each device it knows a slot, and
//! writes `dev_t → slot` into a lookup hash the program reads. Slot 0 is
//! "other": a device the table does not know (yet), or one past the cap, is
//! counted there, so every event is counted in exactly one slot. The reader of a
//! slotted map (`SlotCounters` in `bpf/counters.rs`) is the same for every
//! table; a table only says how many slots it has, what slot 0 is called and
//! where its assignment comes from.

use std::collections::BTreeMap;
use std::sync::Arc;

/// One occupant of a slot.
pub trait SlotItem: Clone + PartialEq + Send + Sync + 'static {
    /// The kernel's `dev_t`, the key of the BPF lookup map.
    fn dev(&self) -> u32;

    /// Whether `other` is the same device as `self`. A slot whose occupant
    /// changes device is zeroed before the new one is mapped to it; a change
    /// that is the same device (a relabel) keeps its counts.
    fn same_device(&self, other: &Self) -> bool {
        self.dev() == other.dev()
    }

    /// The labels the slot carries.
    fn labels(&self) -> BTreeMap<String, String>;

    /// How a log line names the occupant.
    fn describe(&self) -> String;
}

/// Which device holds which slot, as of one scan. Index is the slot; slot 0
/// is never assigned (it is "other").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Assignment<T> {
    /// Bumped on every change. A reader that applied generation N has
    /// nothing to do while it stays N.
    pub generation: u64,
    pub slots: Vec<Option<T>>,
}

impl<T: Clone> Assignment<T> {
    /// Generation 0, every slot vacant.
    pub fn empty(slots: usize) -> Self {
        Self {
            generation: 0,
            slots: vec![None; slots],
        }
    }

    /// The slots a reader publishes: 0 and every occupied one.
    pub fn members(&self) -> Vec<usize> {
        std::iter::once(0)
            .chain(
                self.slots
                    .iter()
                    .enumerate()
                    .filter_map(|(slot, held)| held.as_ref().map(|_| slot)),
            )
            .collect()
    }

    /// The member bound a reader declares: one past the highest occupied
    /// slot, at least 1 for slot 0. Vacant slots under it read absent.
    pub fn bound(&self) -> usize {
        self.members().last().map_or(1, |slot| slot + 1)
    }
}

/// What a reader does to one slot to go from one assignment to the next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotChange {
    /// The slot's device left (or the slot changes hands): delete `dev` from
    /// the lookup map, release the slot's labels and zero its banks.
    Vacate { slot: usize, dev: u32 },
    /// A device takes the slot: zero its banks, map the device's `dev_t` to
    /// it and label it.
    Occupy { slot: usize },
    /// Same device, new labels: keep the counts.
    Relabel { slot: usize },
}

/// The changes, in order, that take a reader from `before` to `after`. Slot 0
/// is "other" and never changes.
///
/// Every `Vacate` comes before every `Occupy` and `Relabel`. A slot's banks
/// are then zeroed while no device maps to them, and a device that moves to
/// another slot (a new occupant with the same `dev_t`, such as a loop device
/// attached again with a new `diskseq` while a lower slot is free) is first
/// deleted from the lookup map under its old slot and then mapped to its new
/// one. Vacating slot by slot would delete the mapping the lower slot's
/// `Occupy` had just written, and the device would count in slot 0 from then
/// on.
pub fn slot_changes<T: SlotItem>(before: &Assignment<T>, after: &Assignment<T>) -> Vec<SlotChange> {
    let mut vacates = Vec::new();
    let mut rest = Vec::new();
    let slots = before.slots.len().max(after.slots.len());
    for slot in 1..slots {
        let old = before.slots.get(slot).and_then(Option::as_ref);
        let new = after.slots.get(slot).and_then(Option::as_ref);
        if old == new {
            continue;
        }
        let same_device = matches!((old, new), (Some(o), Some(n)) if o.same_device(n));
        if same_device {
            rest.push(SlotChange::Relabel { slot });
            continue;
        }
        if let Some(old) = old {
            vacates.push(SlotChange::Vacate {
                slot,
                dev: old.dev(),
            });
        }
        if new.is_some() {
            rest.push(SlotChange::Occupy { slot });
        }
    }
    vacates.extend(rest);
    vacates
}

/// A source of slot assignments: a table of devices and its lookup map's
/// shape.
pub trait SlotTable: 'static {
    type Item: SlotItem;

    /// Slots per CPU in the counter map, slot 0 included. The BPF header
    /// declares the same number.
    const SLOTS: usize;

    /// Slot 0's label.
    const OTHER: (&'static str, &'static str);

    /// How log lines name the table.
    const NAME: &'static str;

    /// The current assignment, rescanning first when one is due.
    fn current() -> Arc<Assignment<Self::Item>>;

    /// Ask for a rescan on the next `current()`: slot 0 moved, so a device
    /// the table does not know is producing events.
    fn request_rescan();

    /// The BPF hash in which the program records a device it met with no
    /// slot (`dev_t` → the table's own value layout), or `None` when the
    /// table finds every device it can count by itself.
    const UNKNOWN_MAP: Option<&'static str> = None;

    /// One entry of [`Self::UNKNOWN_MAP`]: the program met `dev` with no slot
    /// and described it as `value`. The reader deletes the entry after this
    /// call; the next rescan decides whether the device gets a slot.
    fn note_unknown(_dev: u32, _value: &[u8]) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Debug, PartialEq)]
    struct Dev {
        dev: u32,
        seq: u32,
        name: &'static str,
    }

    impl SlotItem for Dev {
        fn dev(&self) -> u32 {
            self.dev
        }
        fn same_device(&self, other: &Self) -> bool {
            self.dev == other.dev && self.seq == other.seq
        }
        fn labels(&self) -> BTreeMap<String, String> {
            [("device".to_string(), self.name.to_string())]
                .into_iter()
                .collect()
        }
        fn describe(&self) -> String {
            self.name.to_string()
        }
    }

    fn with(slots: &[(usize, Dev)]) -> Assignment<Dev> {
        let mut a = Assignment::empty(8);
        for (slot, dev) in slots {
            a.slots[*slot] = Some(dev.clone());
        }
        a
    }

    const A: Dev = Dev {
        dev: 1,
        seq: 1,
        name: "a",
    };
    const B: Dev = Dev {
        dev: 2,
        seq: 2,
        name: "b",
    };

    #[test]
    fn a_new_device_is_zeroed_then_mapped() {
        let changes = slot_changes(&Assignment::empty(8), &with(&[(1, A)]));
        assert_eq!(changes, vec![SlotChange::Occupy { slot: 1 }]);
    }

    #[test]
    fn a_removed_device_is_unmapped_and_zeroed() {
        let changes = slot_changes(&with(&[(1, A), (2, B)]), &with(&[(2, B)]));
        assert_eq!(changes, vec![SlotChange::Vacate { slot: 1, dev: 1 }]);
    }

    /// A slot that changes hands is vacated (the old dev_t unmapped, the
    /// banks zeroed) before the new device is mapped, so the new device does
    /// not inherit the old one's counts.
    #[test]
    fn a_slot_that_changes_hands_is_vacated_before_it_is_occupied() {
        let changes = slot_changes(&with(&[(1, A)]), &with(&[(1, B)]));
        assert_eq!(
            changes,
            vec![
                SlotChange::Vacate { slot: 1, dev: 1 },
                SlotChange::Occupy { slot: 1 }
            ]
        );
    }

    /// Same dev_t, new sequence number: a different disk that took the old
    /// one's number. It starts from zero.
    #[test]
    fn the_same_dev_t_with_a_new_sequence_is_a_new_occupant() {
        let again = Dev { seq: 9, ..A };
        let changes = slot_changes(&with(&[(1, A)]), &with(&[(1, again)]));
        assert_eq!(
            changes,
            vec![
                SlotChange::Vacate { slot: 1, dev: 1 },
                SlotChange::Occupy { slot: 1 }
            ]
        );
    }

    #[test]
    fn a_relabel_of_the_same_device_keeps_the_counts() {
        let renamed = Dev { name: "a2", ..A };
        let changes = slot_changes(&with(&[(1, A)]), &with(&[(1, renamed)]));
        assert_eq!(changes, vec![SlotChange::Relabel { slot: 1 }]);
        assert!(slot_changes(&with(&[(1, A)]), &with(&[(1, A)])).is_empty());
    }

    #[test]
    fn an_empty_assignment_publishes_only_other() {
        let a = Assignment::<u32>::empty(8);
        assert_eq!(a.members(), vec![0]);
        assert_eq!(a.bound(), 1);
    }

    #[test]
    fn the_bound_is_one_past_the_highest_occupied_slot() {
        let mut a = Assignment::<u32>::empty(8);
        a.slots[2] = Some(7);
        a.slots[5] = Some(9);
        assert_eq!(a.members(), vec![0, 2, 5]);
        assert_eq!(a.bound(), 6);
    }
}
