use alloc::{
    format,
    string::{String, ToString},
    vec::Vec,
};
use core::num::NonZeroU32;
use hashbrown::{HashMap, HashSet};
use serde::{Deserialize, Serialize};

use crate::csvdb::CsvDbId;

#[path = "spools_storage/layout.rs"]
mod layout;
use layout::ResolvedRack;

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct StorageConfig {
    pub rack_config: HashMap<String, RackConfig>,
}

impl StorageConfig {
    pub fn racks(&self) -> impl Iterator<Item = (i32, &RackConfig)> {
        self.rack_config.iter().filter_map(|(key, rack)| {
            let id = key.parse::<i32>().ok()?;
            (id > 0 && key == &id.to_string()).then_some((id, rack))
        })
    }

    pub fn rack(&self, id: i32) -> Option<&RackConfig> {
        self.rack_config.get(&id.to_string())
    }

    pub(crate) fn allows_assigned_destination(&self, address: &str) -> bool {
        let address = address.trim();
        if !address.starts_with("#R:") {
            return !address.is_empty(); // Keep support for free-text locations.
        }
        ManagedLocation::parse(address).is_some_and(|location| {
            self.rack(location.rack)
                .and_then(|rack| ResolvedRack::new(rack).ok())
                .is_some_and(|layout| layout.recorded_path(location.slot).is_some_and(|path| layout.picker_destination(path)))
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RackConfig {
    pub name: String,
    pub num_bays: i32,
    pub num_shelves: i32,
    pub num_positions: i32,
    pub num_containers: i32,
    #[serde(default)]
    pub container_capacity: i32,
    pub bay_numbering_order: BayNumOrder,
    pub shelf_numbering_order: ShelfNumOrder,
    pub position_numbering_order: PosNumOrder,
    pub container_numbering_order: ContainerNumOrder,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overrides: Vec<LayoutOverride>,
}

/// One explicit edit at a numbered path within the containing rack.
/// A missing numeric field inherits; a count of zero omits the level on this branch.
/// `unavailable` blocks a branch; `exclude_from_find_free_spot` only blocks suggestions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "level", deny_unknown_fields)]
pub enum LayoutOverride {
    Bay {
        at: BayPath,
        #[serde(default, skip_serializing_if = "is_false")]
        unavailable: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        exclude_from_find_free_spot: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        num_shelves: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        num_positions: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        num_containers: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        container_capacity: Option<NonZeroU32>,
    },
    Shelf {
        at: ShelfPath,
        #[serde(default, skip_serializing_if = "is_false")]
        unavailable: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        exclude_from_find_free_spot: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        num_positions: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        num_containers: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        container_capacity: Option<NonZeroU32>,
    },
    Position {
        at: PositionPath,
        #[serde(default, skip_serializing_if = "is_false")]
        unavailable: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        exclude_from_find_free_spot: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        num_containers: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        container_capacity: Option<NonZeroU32>,
    },
    Container {
        at: ContainerPath,
        #[serde(default, skip_serializing_if = "is_false")]
        unavailable: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        exclude_from_find_free_spot: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        container_capacity: Option<NonZeroU32>,
    },
}

fn is_false(value: &bool) -> bool {
    !*value
}

// An omitted ancestor denotes a skipped level on this path, not a wildcard.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BayPath {
    pub bay: NonZeroU32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShelfPath {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bay: Option<NonZeroU32>,
    pub shelf: NonZeroU32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PositionPath {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bay: Option<NonZeroU32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shelf: Option<NonZeroU32>,
    pub position: NonZeroU32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerPath {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bay: Option<NonZeroU32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shelf: Option<NonZeroU32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<NonZeroU32>,
    pub container: NonZeroU32,
}

impl RackConfig {
    fn dimensions(&self) -> [i32; 4] {
        [self.num_bays, self.num_shelves, self.num_positions, self.num_containers]
    }

    pub(crate) fn picker_range(&self, path: [i32; 4], axis: usize) -> (i32, i32, i32) {
        let Some(layout) = ResolvedRack::new(self).ok().filter(|_| path.iter().all(|&id| id >= 0) && axis < 4) else {
            return (0, 0, 0);
        };
        let (max, count, only) = layout.usable_range(path.map(|id| id as u32), axis);
        (max as i32, count as i32, only as i32)
    }

    pub(crate) fn picker_path_exists(&self, path: [i32; 4]) -> bool {
        if path.iter().any(|&id| id < 0) {
            return false;
        }
        let path = path.map(|id| id as u32);
        ResolvedRack::new(self).is_ok_and(|layout| layout.exists(path) && !layout.unavailable(path))
    }

    pub(crate) fn picker_destination(&self, path: [i32; 4]) -> bool {
        if path.iter().any(|&id| id < 0) {
            return false;
        }
        let path = path.map(|id| id as u32);
        ResolvedRack::new(self).is_ok_and(|layout| layout.picker_destination(path))
    }
}

// Within a rack: bay, shelf, position, container. Zero means absent or unspecified.
type Slot = layout::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ManagedLocation {
    rack: i32,
    slot: Slot,
}

impl ManagedLocation {
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.strip_prefix("#R:")?.split('/');
        let rack = parts.next()?.parse().ok().filter(|&rack| rack > 0)?;
        let mut slot = [0; 4];
        let mut next_level = 0;
        for part in parts {
            let (key, value) = part.split_once(':')?;
            let level = ["B", "S", "P", "C"].iter().position(|&label| label == key)?;
            if level < next_level {
                return None;
            }
            next_level = level + 1;
            slot[level] = value.parse::<i32>().ok().filter(|&value| value >= 0)? as u32;
        }
        Some(Self { rack, slot })
    }

    pub fn encode(self) -> String {
        let mut text = format!("#R:{}", self.rack);
        for (key, value) in ["B", "S", "P", "C"].into_iter().zip(self.slot) {
            if value != 0 {
                use core::fmt::Write;
                let _ = write!(text, "/{key}:{value}");
            }
        }
        text
    }
}

fn position([bay, shelf, position, _]: Slot) -> Slot {
    [bay, shelf, position, 0]
}

fn shelf_rank(shelf: u32, count: u32) -> u32 {
    if count == 0 {
        return 0;
    }
    let mid = count / 2 + 1;
    if shelf < mid {
        2 * (mid - shelf) - u32::from(count % 2 == 0)
    } else if shelf > mid {
        2 * (shelf - mid) - u32::from(count % 2 != 0)
    } else {
        0
    }
}

fn shelves_center_out(count: u32) -> impl Iterator<Item = u32> {
    let mid = count / 2 + 1;
    (0..count.max(1)).map(move |step| {
        if count == 0 {
            0
        } else if step == 0 {
            mid
        } else if (step % 2 == 1) == (count % 2 == 1) {
            mid + (step / 2 + step % 2)
        } else {
            mid - (step / 2 + step % 2)
        }
    })
}

#[derive(Default)]
struct RackUsage {
    taken: HashMap<Slot, u64>,
    physically_used: HashSet<Slot>,
    position_usage: HashMap<Slot, u64>,
    partial: HashSet<Slot>,
}

impl RackUsage {
    fn take_spot(&mut self, slot: Slot, count: u64, capacity: u64) {
        let used = self.taken.entry(slot).or_default();
        let before = (*used).min(capacity);
        *used = used.saturating_add(count);
        let total = self.position_usage.entry(position(slot)).or_default();
        *total = total.saturating_add((*used).min(capacity) - before);
    }

    fn ambiguous(&self, slot: Slot) -> bool {
        if self.partial.is_empty() {
            return false;
        }
        // Match partial locations by wildcarding any subset of known levels.
        let known = slot.iter().enumerate().fold(0u8, |mask, (i, &value)| mask | (u8::from(value > 0) << i));
        let mut mask = known;
        loop {
            let prefix = core::array::from_fn(|i| if mask & (1 << i) != 0 { slot[i] } else { 0 });
            if self.partial.contains(&prefix) {
                return true;
            }
            if mask == 0 {
                return false;
            }
            mask = (mask - 1) & known;
        }
    }
}

#[derive(Default)]
pub struct StorageOccupancy {
    racks: HashMap<i32, RackUsage>,
    layouts: HashMap<i32, ResolvedRack>,
    staged_assignment: Option<ManagedLocation>,
}

impl StorageOccupancy {
    pub fn new(config: &StorageConfig) -> Self {
        Self {
            layouts: config
                .racks()
                .filter_map(|(id, rack)| {
                    let layout = ResolvedRack::new(rack).ok()?;
                    layout.has_placement_levels().then_some((id, layout))
                })
                .collect(),
            ..Self::default()
        }
    }

    pub fn reserve_staged_assignment(&mut self, assigned: &str) {
        self.add("", assigned, 1);
        self.staged_assignment = ManagedLocation::parse(assigned)
            .filter(|location| location.slot[2] > 0 || location.slot[3] > 0)
            .and_then(|location| {
                let layout = self.layouts.get(&location.rack)?;
                let slot = layout.suggestion_path(location.slot)?;
                layout.spot_capacity(slot)?;
                Some(ManagedLocation { slot, ..location })
            });
    }

    fn search<'a>(&'a self, id: i32, layout: &'a ResolvedRack, excluded: &'a HashSet<ManagedLocation>) -> RackSearch<'a> {
        RackSearch {
            rack: id,
            layout,
            usage: self.racks.get(&id),
            excluded,
            staged_assignment: self
                .staged_assignment
                .filter(|assignment| assignment.rack == id)
                .map(|assignment| assignment.slot),
        }
    }

    pub fn add(&mut self, actual: &str, assigned: &str, spools_count: i32) {
        let count = spools_count.max(1) as u64;
        let actual = ManagedLocation::parse(actual);
        let mut actual_spot = None;
        if let Some(location) = actual
            && let Some(layout) = self.layouts.get(&location.rack)
            && let Some(slot) = layout.suggestion_path(location.slot)
        {
            let usage = self.racks.entry(location.rack).or_default();
            if let Some(capacity) = layout.spot_capacity(slot) {
                usage.take_spot(slot, count, capacity);
                usage.physically_used.insert(slot);
                actual_spot = Some(ManagedLocation { slot, ..location });
            } else {
                usage.partial.insert(slot);
            }
        }

        if let Some(location) = ManagedLocation::parse(assigned)
            && (location.slot[2] > 0 || location.slot[3] > 0)
            && let Some(layout) = self.layouts.get(&location.rack)
            && let Some(slot) = layout.suggestion_path(location.slot)
        {
            let usage = self.racks.entry(location.rack).or_default();
            if let Some(capacity) = layout.spot_capacity(slot) {
                if actual_spot != Some(ManagedLocation { slot, ..location }) {
                    usage.take_spot(slot, count, capacity);
                }
            } else if slot[2] > 0 && layout.children_axis(slot) == Some(3) {
                // A reservation at Position level doesn't identify a container.
                let total = usage.position_usage.entry(position(slot)).or_default();
                *total = total.saturating_add(count);
            }
        }
    }

    pub fn is_free(&self, location: ManagedLocation) -> bool {
        let excluded = HashSet::new();
        self.layouts
            .get(&location.rack)
            .is_some_and(|layout| self.search(location.rack, layout, &excluded).has_space(location.slot))
    }

    pub fn find(&self, scope: Option<i32>, excluded: &HashSet<ManagedLocation>) -> Option<ManagedLocation> {
        let best_in_rack = |id, layout: &ResolvedRack| {
            let search = self.search(id, layout, excluded);
            let slot = search.best()?;
            Some((search.rank(slot), ManagedLocation { rack: id, slot }))
        };
        if let Some(id) = scope {
            return best_in_rack(id, self.layouts.get(&id)?).map(|(_, location)| location);
        }
        self.layouts
            .iter()
            .filter_map(|(&id, layout)| best_in_rack(id, layout))
            .min_by_key(|(rank, _)| *rank)
            .map(|(_, location)| location)
    }
}

struct RackSearch<'a> {
    rack: i32,
    layout: &'a ResolvedRack,
    usage: Option<&'a RackUsage>,
    excluded: &'a HashSet<ManagedLocation>,
    staged_assignment: Option<Slot>,
}

impl<'a> RackSearch<'a> {
    fn position_has_space(&self, slot: Slot, refund: u64) -> bool {
        let used = self
            .usage
            .and_then(|usage| usage.position_usage.get(&position(slot)))
            .copied()
            .unwrap_or(0);
        used.saturating_sub(refund) < self.layout.suggestion_group_capacity(position(slot))
    }

    fn has_space(&self, slot: Slot) -> bool {
        let Some(capacity) = self
            .layout
            .spot_capacity(slot)
            .filter(|_| !self.layout.excluded_from_find_free_spot(slot))
        else {
            return false;
        };
        let used = self.usage.and_then(|usage| usage.taken.get(&slot)).copied().unwrap_or(0);
        // Actual and assigned are one claim only when they name the same spot.
        let refund = u64::from(self.staged_assignment == Some(slot));
        used.saturating_sub(refund) < capacity && self.position_has_space(slot, refund)
    }

    fn acceptable(&self, slot: Slot) -> bool {
        !self.excluded.contains(&ManagedLocation { rack: self.rack, slot }) && self.has_space(slot)
    }

    fn ambiguous(&self, slot: Slot) -> bool {
        self.usage.is_some_and(|usage| usage.ambiguous(slot))
    }

    fn rank(&self, slot: Slot) -> (bool, u32, bool, i32, Slot) {
        let is_empty = !self.usage.is_some_and(|usage| usage.physically_used.contains(&slot));
        (self.ambiguous(slot), self.shelf_rank(slot), is_empty, self.rack, slot)
    }

    fn shelf_rank(&self, slot: Slot) -> u32 {
        shelf_rank(slot[1], self.layout.count_at([slot[0], 0, 0, 0], 1))
    }

    fn first_on_branch(&self, path: Slot, clear_only: bool) -> Option<Slot> {
        if self.layout.unavailable(path) || self.layout.excluded_from_find_free_spot(path) || (clear_only && self.ambiguous(path)) {
            return None;
        }
        let Some(axis) = self.layout.children_axis(path) else {
            return self.acceptable(path).then_some(path);
        };
        if axis == 3 && !self.position_has_space(path, 0) && !self.staged_assignment.is_some_and(|assigned| position(assigned) == path) {
            return None; // Fully reserved container group.
        }
        let count = self.layout.count_at(path, axis);
        let mut try_value = |value| {
            let mut child = path;
            child[axis] = value;
            self.first_on_branch(child, clear_only)
        };
        if axis == 1 {
            shelves_center_out(count).find_map(try_value)
        } else {
            (1..=count).find_map(&mut try_value)
        }
    }

    fn first_by_bay(&self, clear_only: bool) -> Option<Slot> {
        if clear_only && self.ambiguous([0; 4]) {
            return None;
        }
        let bays = self.layout.count_at([0; 4], 0);
        let mut best = None;
        for bay in u32::from(bays > 0)..=bays {
            if let Some(slot) = self.first_on_branch([bay, 0, 0, 0], clear_only) {
                let rank = self.shelf_rank(slot);
                if rank == 0 {
                    return Some(slot); // Later bays cannot beat the best shelf rank.
                }
                if best.is_none_or(|previous| rank < self.shelf_rank(previous)) {
                    best = Some(slot);
                }
            }
        }
        best
    }

    fn best(&self) -> Option<Slot> {
        let packed = self
            .usage
            .into_iter()
            .flat_map(|usage| usage.physically_used.iter().copied())
            .filter(|&slot| self.acceptable(slot))
            .min_by_key(|&slot| self.rank(slot));
        let ordinary = self.first_by_bay(true).or_else(|| self.first_by_bay(false));
        packed.into_iter().chain(ordinary).min_by_key(|&slot| self.rank(slot))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BayNumOrder {
    LeftToRight,
    RightToLeft,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShelfNumOrder {
    TopDown,
    BottomUp,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PosNumOrder {
    LeftToRight,
    RightToLeft,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContainerNumOrder {
    Unordered,
    TopDown,
    BottomUp,
    FrontToBack,
    BackToFront,
    LeftToRight,
    RightToLeft,
}

#[derive(Serialize, Deserialize, PartialEq, Debug, Clone, Default)]
pub struct TagLocationRecord {
    pub tag_id_hex: String,
    pub location: String,
}

impl CsvDbId for TagLocationRecord {
    fn id(&self) -> &String {
        &self.tag_id_hex
    }
}

#[cfg(test)]
#[path = "spools_storage/tests.rs"]
mod tests;
