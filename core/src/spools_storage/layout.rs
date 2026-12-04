//! Sparse layout resolution for validation, picking, and placement.

use super::{LayoutOverride, RackConfig, StorageConfig};
use alloc::{
    format,
    string::{String, ToString},
    vec::Vec,
};
use core::num::NonZeroU32;
use hashbrown::{HashMap, HashSet};

pub(super) type Path = [u32; 4];
const ROOT: Path = [0; 4];
const LIMIT: u32 = i32::MAX as u32;
const FIELDS: [&str; 5] = ["num_bays", "num_shelves", "num_positions", "num_containers", "container_capacity"];

#[derive(Clone, Copy, Default)]
struct Rule {
    unavailable: bool,
    exclude_from_find_free_spot: bool,
    values: [Option<u32>; 5],
}

impl From<&LayoutOverride> for (Path, Rule) {
    fn from(value: &LayoutOverride) -> Self {
        let id = |value: Option<NonZeroU32>| value.map_or(0, NonZeroU32::get);
        let (path, unavailable, exclude_from_find_free_spot, shelves, positions, containers, capacity) = match value {
            LayoutOverride::Bay {
                at,
                unavailable,
                exclude_from_find_free_spot,
                num_shelves,
                num_positions,
                num_containers,
                container_capacity,
            } => (
                [at.bay.get(), 0, 0, 0],
                *unavailable,
                *exclude_from_find_free_spot,
                *num_shelves,
                *num_positions,
                *num_containers,
                *container_capacity,
            ),
            LayoutOverride::Shelf {
                at,
                unavailable,
                exclude_from_find_free_spot,
                num_positions,
                num_containers,
                container_capacity,
            } => (
                [id(at.bay), at.shelf.get(), 0, 0],
                *unavailable,
                *exclude_from_find_free_spot,
                None,
                *num_positions,
                *num_containers,
                *container_capacity,
            ),
            LayoutOverride::Position {
                at,
                unavailable,
                exclude_from_find_free_spot,
                num_containers,
                container_capacity,
            } => (
                [id(at.bay), id(at.shelf), at.position.get(), 0],
                *unavailable,
                *exclude_from_find_free_spot,
                None,
                None,
                *num_containers,
                *container_capacity,
            ),
            LayoutOverride::Container {
                at,
                unavailable,
                exclude_from_find_free_spot,
                container_capacity,
            } => (
                [id(at.bay), id(at.shelf), id(at.position), at.container.get()],
                *unavailable,
                *exclude_from_find_free_spot,
                None,
                None,
                None,
                *container_capacity,
            ),
        };
        (
            path,
            Rule {
                unavailable,
                exclude_from_find_free_spot,
                values: [None, shelves, positions, containers, capacity.map(NonZeroU32::get)],
            },
        )
    }
}

fn depth(path: Path) -> usize {
    path.iter().rposition(|&id| id != 0).map_or(0, |axis| axis + 1)
}

fn ancestors(mut path: Path) -> impl Iterator<Item = Path> {
    core::iter::from_fn(move || {
        let axis = depth(path).checked_sub(1)?;
        let current = path;
        path[axis] = 0;
        Some(current)
    })
}

pub(super) struct ResolvedRack {
    dimensions: [u32; 4],
    base_capacity: u32,
    rules: HashMap<Path, Rule>,
}

impl ResolvedRack {
    pub(super) fn new(rack: &RackConfig) -> Result<Self, String> {
        let dimensions = rack.dimensions();
        if dimensions.iter().any(|&count| count < 0) || rack.container_capacity < 0 {
            return Err("Rack counts and base capacity cannot be negative.".into());
        }
        let mut layout = Self {
            dimensions: dimensions.map(|count| count as u32),
            base_capacity: rack.container_capacity.max(1) as u32,
            rules: HashMap::with_capacity(rack.overrides.len()),
        };
        for (path, rule) in rack.overrides.iter().map(<(Path, Rule)>::from) {
            if layout.rules.insert(path, rule).is_some() {
                return Err(format!("Duplicate layout override at {path:?}."));
            }
        }
        for (&path, rule) in &layout.rules {
            if !layout.exists(path) {
                return Err(format!("Layout override at {path:?} does not exist in the resulting layout."));
            }
            for (field, &value) in rule.values.iter().enumerate() {
                if let Some(value) = value
                    && (value > LIMIT || layout.dimensions[field.min(3)] == 0)
                {
                    return Err(format!("Invalid {} override at {path:?}.", FIELDS[field]));
                }
            }
        }
        Ok(layout)
    }

    pub(super) fn has_placement_levels(&self) -> bool {
        self.dimensions[2] > 0 || self.dimensions[3] > 0
    }

    fn setting_at(&self, path: Path, field: usize) -> u32 {
        ancestors(path)
            .find_map(|ancestor| self.rules.get(&ancestor)?.values[field])
            .unwrap_or_else(|| if field == 4 { self.base_capacity } else { self.dimensions[field] })
    }

    pub(super) fn count_at(&self, parent: Path, axis: usize) -> u32 {
        if self.dimensions[axis] == 0 { 0 } else { self.setting_at(parent, axis) }
    }

    pub(super) fn exists(&self, path: Path) -> bool {
        let mut current = ROOT;
        for (axis, &id) in path.iter().enumerate().take(depth(path)) {
            let count = self.count_at(current, axis);
            if (id == 0) != (count == 0) || id > count {
                return false;
            }
            current[axis] = id;
        }
        true
    }

    pub(super) fn unavailable(&self, path: Path) -> bool {
        ancestors(path).any(|ancestor| self.rules.get(&ancestor).is_some_and(|rule| rule.unavailable))
    }

    pub(super) fn excluded_from_find_free_spot(&self, path: Path) -> bool {
        ancestors(path).any(|ancestor| self.rules.get(&ancestor).is_some_and(|rule| rule.exclude_from_find_free_spot))
    }

    pub(super) fn suggestion_path(&self, path: Path) -> Option<Path> {
        self.recorded_path(path).filter(|&path| !self.excluded_from_find_free_spot(path))
    }

    pub(super) fn children_axis(&self, path: Path) -> Option<usize> {
        (depth(path)..4).find(|&axis| self.count_at(path, axis) > 0)
    }

    pub(super) fn picker_destination(&self, path: Path) -> bool {
        self.exists(path) && !self.unavailable(path) && self.children_axis(path).is_none_or(|axis| self.usable_range(path, axis).1 > 0)
    }

    pub(super) fn usable_range(&self, path: Path, axis: usize) -> (u32, u32, u32) {
        if !self.exists(path) || self.unavailable(path) || depth(path) > axis || (depth(path)..axis).any(|earlier| self.count_at(path, earlier) > 0) {
            return (0, 0, 0);
        }
        let max = self.count_at(path, axis);
        let mut count = max;
        for (child, rule) in &self.rules {
            if rule.unavailable && child[axis] > 0 && child[axis] <= max && child[..axis] == path[..axis] && depth(*child) == axis + 1 {
                count -= 1;
            }
        }
        let only = if count == 1 {
            (1..=max)
                .find(|&id| {
                    let mut child = path;
                    child[axis] = id;
                    !self.unavailable(child)
                })
                .unwrap_or(0)
        } else {
            0
        };
        (max, count, only)
    }

    // Older addresses may omit singleton ancestors. Never infer a trailing child.
    pub(super) fn recorded_path(&self, path: Path) -> Option<Path> {
        let mut resolved = ROOT;
        for (axis, &id) in path.iter().enumerate().take(depth(path)) {
            let count = self.count_at(resolved, axis);
            resolved[axis] = if id == 0 && count == 1 { 1 } else { id };
        }
        (self.exists(resolved) && !self.unavailable(resolved)).then_some(resolved)
    }

    pub(super) fn spot_capacity(&self, path: Path) -> Option<u64> {
        if depth(path) < 3 || !self.exists(path) || self.unavailable(path) || self.children_axis(path).is_some() {
            return None;
        }
        Some(if path[3] > 0 { u64::from(self.setting_at(path, 4)) } else { 1 })
    }

    pub(super) fn suggestion_group_capacity(&self, path: Path) -> u64 {
        self.group_capacity(path, true)
    }

    fn group_capacity(&self, path: Path, suggestions_only: bool) -> u64 {
        if suggestions_only && self.excluded_from_find_free_spot(path) {
            return 0;
        }
        let count = self.count_at(path, 3);
        if count == 0 {
            return u64::from(path[2] > 0);
        }
        let inherited = u64::from(self.setting_at(path, 4));
        let mut capacity = inherited * u64::from(count);
        for (child, rule) in self.rules.iter().filter(|(child, _)| child[3] > 0 && child[..3] == path[..3]) {
            if child[3] <= count {
                capacity -= inherited;
                if !(rule.unavailable || suggestions_only && rule.exclude_from_find_free_spot) {
                    capacity += rule.values[4].map_or(inherited, u64::from);
                }
            }
        }
        capacity
    }

    #[cfg(test)]
    fn capacity_at(&self, path: Path) -> Option<u64> {
        match depth(path) {
            4 => Some(u64::from(self.setting_at(path, 4))),
            3 => Some(self.group_capacity(path, false)),
            _ => None,
        }
    }
}

impl StorageConfig {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.racks().count() != self.rack_config.len() {
            return Err("Rack IDs must be positive integers in canonical form.".into());
        }
        for (id, rack) in self.racks() {
            ResolvedRack::new(rack).map_err(|err| format!("Rack {id} ({}): {err}", rack.name))?;
        }
        Ok(())
    }

    pub(crate) fn normalize_capacities(&mut self) {
        for rack in self.rack_config.values_mut() {
            rack.container_capacity = rack.container_capacity.max(1);
        }
    }

    fn highest_rack_id(&self) -> i32 {
        self.racks().map(|(id, _)| id).max().unwrap_or(0)
    }

    pub(crate) fn assign_new_rack_ids(&mut self, current: &Self, referenced: impl FnOnce(i32) -> Result<HashSet<i32>, String>) -> Result<(), String> {
        let mut added: Vec<_> = self.racks().map(|(id, _)| id).filter(|&id| current.rack(id).is_none()).collect();
        if !added.is_empty() {
            added.sort_unstable();
            let mut next = current.highest_rack_id();
            let referenced = referenced(next)?;
            // Remove all provisional keys first, since their final IDs may overlap.
            let racks: Vec<_> = added.into_iter().filter_map(|id| self.rack_config.remove(&id.to_string())).collect();
            for rack in racks {
                next = next_id_after(next, &referenced)?;
                self.rack_config.insert(next.to_string(), rack);
            }
        }
        Ok(())
    }

    // Reserve the rack ID even if the rest of a recorded address is stale or invalid.
    pub(crate) fn referenced_rack_id(address: &str) -> Option<i32> {
        address
            .trim()
            .strip_prefix("#R:")?
            .split('/')
            .next()?
            .parse::<i32>()
            .ok()
            .filter(|&id| id > 0)
    }
}

fn next_id_after(mut candidate: i32, referenced: &HashSet<i32>) -> Result<i32, String> {
    loop {
        candidate = candidate.checked_add(1).ok_or_else(|| "No rack IDs remain.".to_string())?;
        if !referenced.contains(&candidate) {
            return Ok(candidate);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use serde_json::{from_str, from_value, json};

    #[derive(Deserialize)]
    struct Fixture {
        name: String,
        rack: RackConfig,
        paths: Vec<Query>,
    }

    #[derive(Deserialize)]
    struct Query {
        path: Path,
        exists: bool,
        unavailable: Option<bool>,
        children_axis: Option<usize>,
        capacity: Option<u64>,
        choices: Option<(u32, u32, u32)>,
    }

    fn fixtures() -> Vec<Fixture> {
        from_str(include_str!("../../../../test-fixtures/storage-layout.json")).unwrap()
    }

    #[test]
    fn resolves_shared_layout_fixtures() {
        for Fixture { name, rack, paths } in fixtures() {
            let layout = ResolvedRack::new(&rack).unwrap_or_else(|err| panic!("{name}: {err}"));
            for query in paths {
                let Query {
                    path,
                    exists,
                    unavailable,
                    children_axis,
                    capacity,
                    choices,
                } = query;
                assert_eq!(layout.exists(path), exists, "{name}, path {path:?}");
                if exists {
                    assert_eq!(Some(layout.unavailable(path)), unavailable, "{name}, path {path:?}");
                    assert_eq!(layout.children_axis(path), children_axis, "{name}, path {path:?}");
                    assert_eq!(layout.capacity_at(path), capacity, "{name}, path {path:?}");
                    if let Some(choices) = choices {
                        assert_eq!(layout.usable_range(path, children_axis.unwrap()), choices, "{name}, picker path {path:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn rejects_duplicate_orphan_disabled_and_out_of_range_overrides() {
        let mut rack = serde_json::to_value(&fixtures()[0].rack).unwrap();
        for (rules, expected) in [
            (
                json!([
                    {"level":"Shelf","at":{"shelf":1},"unavailable":true},
                    {"level":"Shelf","at":{"shelf":1},"num_positions":2}
                ]),
                "Duplicate",
            ),
            (
                json!([{"level":"Position","at":{"shelf":1,"position":3},"unavailable":true}]),
                "does not exist",
            ),
            (
                json!([{"level":"Shelf","at":{"shelf":1},"num_positions":2147483648_u32}]),
                "Invalid num_positions",
            ),
        ] {
            rack["overrides"] = rules;
            let parsed = from_value::<RackConfig>(rack.clone()).unwrap();
            assert!(ResolvedRack::new(&parsed).err().unwrap().contains(expected));
        }

        rack["num_containers"] = json!(0);
        rack["overrides"] = json!([{"level":"Shelf","at":{"shelf":1},"container_capacity":3}]);
        let parsed = from_value::<RackConfig>(rack.clone()).unwrap();
        assert!(ResolvedRack::new(&parsed).err().unwrap().contains("Invalid container_capacity"));

        for invalid in [
            json!({"level":"Shelf","at":{"shelf":1},"container_capacity":0}),
            json!({"level":"Shelf","at":{"shelf":1},"num_positions":-1}),
            json!({"level":"Container","at":{"container":1},"num_positions":2}),
        ] {
            rack["overrides"] = json!([invalid]);
            assert!(from_value::<RackConfig>(rack.clone()).is_err());
        }
    }

    #[test]
    fn allocates_rack_ids_above_configured_ids_and_skips_recorded_addresses() {
        let rack = fixtures().remove(0).rack;
        let config = StorageConfig {
            rack_config: [("4".into(), rack.clone())].into_iter().collect(),
        };
        let referenced = || {
            ["#R:5/S:1", "#R:6/P:2", "#R:7", "#R:12/old", "Printer 8"]
                .into_iter()
                .filter_map(StorageConfig::referenced_rack_id)
                .collect::<HashSet<_>>()
        };
        assert_eq!(StorageConfig::referenced_rack_id("#R:12/old"), Some(12));

        let mut proposed = config.clone();
        proposed.rack_config.insert("5".into(), rack.clone());
        proposed.rack_config.insert("6".into(), rack.clone());
        proposed.assign_new_rack_ids(&config, |_| Ok(referenced())).unwrap();
        assert_eq!(proposed.racks().map(|(id, _)| id).collect::<HashSet<_>>(), HashSet::from([4, 8, 9]));
        assert!(next_id_after(i32::MAX, &referenced()).is_err());
    }

    #[test]
    fn full_config_save_round_trips_overrides_without_changing_existing_ids() {
        let legacy = fixtures().remove(0).rack;
        let irregular = fixtures().remove(1).rack;
        let config = StorageConfig {
            rack_config: [("4".into(), legacy.clone())].into_iter().collect(),
        };
        let mut saved = config.clone();
        saved.rack_config.insert("4".into(), irregular.clone());
        saved.validate().unwrap();
        saved.assign_new_rack_ids(&config, |_| unreachable!()).unwrap();
        saved.normalize_capacities();

        let serialized = serde_json::to_string(&saved).unwrap();
        let reloaded: StorageConfig = from_str(&serialized).unwrap();
        reloaded.validate().unwrap();
        assert_eq!(reloaded.rack(4), Some(&irregular));
    }

    #[test]
    fn rack_creation_allocates_and_normalizes_without_changing_saved_numbering() {
        let legacy = fixtures().remove(0).rack;
        let irregular = fixtures().remove(1).rack;
        let config = StorageConfig {
            rack_config: [("4".into(), legacy.clone())].into_iter().collect(),
        };
        let mut saved = config.clone();
        saved.rack_config.insert("5".into(), irregular.clone());
        saved.validate().unwrap();
        saved.assign_new_rack_ids(&config, |_| Ok(HashSet::from([5]))).unwrap();
        saved.normalize_capacities();
        assert_eq!(saved.rack(6), Some(&irregular));
        assert_eq!(
            saved.rack(4),
            Some(&RackConfig {
                container_capacity: 1,
                ..legacy
            })
        );
    }
}
