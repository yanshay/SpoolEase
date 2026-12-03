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
/// `unavailable` marks a local block.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "level", deny_unknown_fields)]
pub enum LayoutOverride {
    Bay {
        at: BayPath,
        #[serde(default, skip_serializing_if = "is_false")]
        unavailable: bool,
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
        #[serde(skip_serializing_if = "Option::is_none")]
        num_containers: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        container_capacity: Option<NonZeroU32>,
    },
    Container {
        at: ContainerPath,
        #[serde(default, skip_serializing_if = "is_false")]
        unavailable: bool,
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

    fn spot_capacity(&self) -> Option<u64> {
        if self.dimensions().iter().any(|&count| count < 0) {
            return None;
        }
        if self.num_containers > 0 {
            (self.container_capacity >= 0).then_some(self.container_capacity.max(1) as u64)
        } else {
            (self.num_positions > 0).then_some(1)
        }
    }
}

// Within a rack: bay, shelf, position, container. Zero means absent or unspecified.
type Slot = [i32; 4];
type Position = [i32; 3];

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
            slot[level] = value.parse().ok().filter(|&value| value >= 0)?;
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

fn position([bay, shelf, position, _]: Slot) -> Position {
    [bay, shelf, position]
}

// Fill in configured singleton levels. If the configuration has changed, only
// trust the prefix ahead of an out-of-range level (and only for actual locations).
fn normalize(slot: Slot, dimensions: Slot) -> (Slot, bool) {
    let mut normalized = [0; 4];
    for (level, (value, count)) in slot.into_iter().zip(dimensions).enumerate() {
        if value > count {
            return (normalized, false);
        }
        normalized[level] = if count == 1 { 1 } else { value };
    }
    (normalized, true)
}

fn complete(slot: &[i32], dimensions: &[i32]) -> bool {
    slot.iter().zip(dimensions).all(|(&value, &count)| (value > 0) == (count > 0))
}

fn shelf_rank(shelf: i32, count: i32) -> u32 {
    if count == 0 {
        return 0;
    }
    let mid = count / 2 + 1;
    if shelf < mid {
        2 * (mid - shelf) as u32 - u32::from(count % 2 == 0)
    } else if shelf > mid {
        2 * (shelf - mid) as u32 - u32::from(count % 2 != 0)
    } else {
        0
    }
}

fn shelves_center_out(count: i32) -> impl Iterator<Item = i32> {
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
    position_usage: HashMap<Position, u64>,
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
    staged_assignment: Option<ManagedLocation>,
}

impl StorageOccupancy {
    pub fn reserve_staged_assignment(&mut self, config: &StorageConfig, assigned: &str) {
        self.add(config, "", assigned, 1);
        self.staged_assignment = ManagedLocation::parse(assigned)
            .filter(|location| location.slot[2] > 0 || location.slot[3] > 0)
            .and_then(|location| {
                let rack = config.rack(location.rack)?;
                rack.spot_capacity()?;
                let dimensions = rack.dimensions();
                let (slot, valid) = normalize(location.slot, dimensions);
                (valid && complete(&slot, &dimensions)).then_some(ManagedLocation { slot, ..location })
            });
    }

    fn search<'a>(&'a self, id: i32, rack: &RackConfig, excluded: &'a HashSet<ManagedLocation>) -> Option<RackSearch<'a>> {
        Some(RackSearch {
            rack: id,
            dimensions: rack.dimensions(),
            capacity: rack.spot_capacity()?,
            usage: self.racks.get(&id),
            excluded,
            staged_assignment: self
                .staged_assignment
                .filter(|assignment| assignment.rack == id)
                .map(|assignment| assignment.slot),
        })
    }

    pub fn add(&mut self, config: &StorageConfig, actual: &str, assigned: &str, spools_count: i32) {
        let count = spools_count.max(1) as u64;
        let actual = ManagedLocation::parse(actual);
        let mut actual_spot = None;
        if let Some(location) = actual
            && let Some(rack) = config.rack(location.rack)
            && let Some(capacity) = rack.spot_capacity()
        {
            let dimensions = rack.dimensions();
            let (slot, valid) = normalize(location.slot, dimensions);
            let usage = self.racks.entry(location.rack).or_default();
            if valid && complete(&slot, &dimensions) {
                usage.take_spot(slot, count, capacity);
                usage.physically_used.insert(slot);
                actual_spot = Some(ManagedLocation { slot, ..location });
            } else {
                usage.partial.insert(slot);
            }
        }

        if let Some(location) = ManagedLocation::parse(assigned)
            && (location.slot[2] > 0 || location.slot[3] > 0)
            && let Some(rack) = config.rack(location.rack)
            && let Some(capacity) = rack.spot_capacity()
        {
            let dimensions = rack.dimensions();
            let (slot, valid) = normalize(location.slot, dimensions);
            if !valid {
                return;
            }
            let usage = self.racks.entry(location.rack).or_default();
            if complete(&slot, &dimensions) {
                if actual_spot != Some(ManagedLocation { slot, ..location }) {
                    usage.take_spot(slot, count, capacity);
                }
            } else if slot[2] > 0 && complete(&slot[..3], &dimensions[..3]) {
                // A reservation at Position level doesn't identify a container.
                let total = usage.position_usage.entry(position(slot)).or_default();
                *total = total.saturating_add(count);
            }
        }
    }

    pub fn is_free(&self, config: &StorageConfig, location: ManagedLocation) -> bool {
        let excluded = HashSet::new();
        let Some(search) = config.rack(location.rack).and_then(|rack| self.search(location.rack, rack, &excluded)) else {
            return false;
        };
        let dimensions = search.dimensions;
        complete(&location.slot, &dimensions)
            && location.slot.iter().zip(dimensions).all(|(&value, count)| (0..=count).contains(&value))
            && search.has_space(location.slot)
    }

    pub fn find(&self, config: &StorageConfig, scope: Option<i32>, excluded: &HashSet<ManagedLocation>) -> Option<ManagedLocation> {
        let best_in_rack = |id, rack: &RackConfig| {
            let search = self.search(id, rack, excluded)?;
            let slot = search.best()?;
            Some((search.rank(slot), ManagedLocation { rack: id, slot }))
        };
        if let Some(id) = scope {
            return best_in_rack(id, config.rack(id)?).map(|(_, location)| location);
        }
        config
            .racks()
            .filter_map(|(id, rack)| best_in_rack(id, rack))
            .min_by_key(|(rank, _)| *rank)
            .map(|(_, location)| location)
    }
}

struct RackSearch<'a> {
    rack: i32,
    dimensions: Slot,
    capacity: u64,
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
        used.saturating_sub(refund) < self.capacity * self.dimensions[3].max(1) as u64
    }

    fn has_space(&self, slot: Slot) -> bool {
        let used = self.usage.and_then(|usage| usage.taken.get(&slot)).copied().unwrap_or(0);
        // Actual and assigned are one claim only when they name the same spot.
        let refund = u64::from(self.staged_assignment == Some(slot));
        used.saturating_sub(refund) < self.capacity && self.position_has_space(slot, refund)
    }

    fn acceptable(&self, slot: Slot) -> bool {
        !self.excluded.contains(&ManagedLocation { rack: self.rack, slot }) && self.has_space(slot)
    }

    fn ambiguous(&self, slot: Slot) -> bool {
        self.usage.is_some_and(|usage| usage.ambiguous(slot))
    }

    fn rank(&self, slot: Slot) -> (bool, u32, bool, i32, Slot) {
        let is_empty = !self.usage.is_some_and(|usage| usage.physically_used.contains(&slot));
        (self.ambiguous(slot), shelf_rank(slot[1], self.dimensions[1]), is_empty, self.rack, slot)
    }

    fn best(&self) -> Option<Slot> {
        // Only recorded, partly filled containers can beat an empty spot on
        // the same shelf. Inspect those sparsely instead of materializing the rack.
        let mut packed = None;
        if self.capacity > 1
            && let Some(usage) = self.usage
        {
            packed = usage
                .physically_used
                .iter()
                .copied()
                .filter(|&slot| self.acceptable(slot))
                .min_by_key(|&slot| self.rank(slot));
        }
        let ordinary = self.first_slot([0; 4], 0, true).or_else(|| self.first_slot([0; 4], 0, false));
        packed.into_iter().chain(ordinary).min_by_key(|&slot| self.rank(slot))
    }

    fn first_slot(&self, slot: Slot, depth: usize, clear_only: bool) -> Option<Slot> {
        if clear_only && self.ambiguous(slot) {
            return None;
        }
        if depth >= 3 && !self.position_has_space(slot, 0) && !self.staged_assignment.is_some_and(|assigned| position(assigned) == position(slot)) {
            return None;
        }
        const LEVELS: [usize; 4] = [1, 0, 2, 3]; // shelf reachability before bay order
        let Some(&level) = LEVELS.get(depth) else {
            return self.acceptable(slot).then_some(slot);
        };
        let count = self.dimensions[level];
        let mut try_value = |value| {
            let mut next = slot;
            next[level] = value;
            self.first_slot(next, depth + 1, clear_only)
        };
        if level == 1 {
            shelves_center_out(count).find_map(try_value)
        } else {
            (i32::from(count > 0)..=count).find_map(&mut try_value)
        }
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
