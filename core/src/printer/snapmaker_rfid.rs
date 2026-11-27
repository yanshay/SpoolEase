#[cfg(test)]
extern crate alloc;

use alloc::string::String;
use serde_json::Value;

pub(super) struct RfidSettingsApplied {
    pub previous_k: Option<f64>,
}

impl RfidSettingsApplied {
    // Inspect the delta before merging it: it can contain both the RFID settings and the reset K.
    pub fn from_update(current: &Value, update: &Value, index: usize, extruder: &str) -> Option<Self> {
        let new = update.get("print_task_config")?;
        let old = &current["print_task_config"];
        let was_official = old["filament_official"][index].as_bool();
        let is_official = new["filament_official"][index].as_bool().or(was_official);
        if is_official != Some(true) {
            return None;
        }

        // Status updates contain whole arrays, so check whether this particular head changed.
        let changed = [
            "filament_sku",
            "filament_vendor",
            "filament_type",
            "filament_sub_type",
            "filament_color_rgba",
            "filament_color_multi",
        ]
        .into_iter()
        .any(|key| new[key].get(index).is_some_and(|value| value != &old[key][index]));
        (was_official != Some(true) || changed).then(|| Self {
            previous_k: current[extruder]["pressure_advance"].as_f64().filter(|k| k.is_finite() && *k >= 0.0),
        })
    }
}

#[derive(Default)]
pub(super) struct SlotLoads {
    current: [Option<u64>; 4],
    next: u64,
}

impl SlotLoads {
    pub fn begin(&mut self, index: usize) -> u64 {
        self.next = self.next.wrapping_add(1);
        self.current[index] = Some(self.next);
        self.next
    }

    pub fn is_current(&self, index: usize, token: u64) -> bool {
        self.current(index) == Some(token)
    }

    pub fn current(&self, index: usize) -> Option<u64> {
        self.current[index]
    }

    pub fn clear(&mut self, index: usize) {
        self.current[index] = None;
    }

    pub fn reset(&mut self) {
        self.current.fill(None);
    }
}

#[derive(Default)]
pub(super) struct RfidLoad {
    pub generation: u64,
    inlet: Option<bool>,
    detector_state: Option<u64>,
    active: bool,
    detecting: bool,
    pub complete: bool,
    pub tag_id: Option<String>,
    assignment_pending: bool,
    ambiguous: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum LoadAssignment<T> {
    Linked(T),
    Staging,
}

impl RfidLoad {
    // Returns whether the inlet invalidated the previous load.
    pub fn update(&mut self, initial: bool, inlet: Option<bool>, state: Option<u64>, info_changed: bool, uid: Option<String>) -> bool {
        if initial {
            self.inlet = inlet;
            self.detector_state = state;
            self.active = false;
            self.detecting = false;
            self.complete = false;
            self.tag_id = None;
            self.assignment_pending = false;
            self.ambiguous = false;
            return false;
        }
        let invalidated = inlet != self.inlet && inlet.is_some();
        if invalidated {
            self.generation = self.generation.wrapping_add(1);
            self.active = inlet == Some(true);
            self.ambiguous = self.active && self.detector_state == Some(1);
            self.detecting = false;
            self.complete = false;
            self.tag_id = None;
            self.assignment_pending = false;
        }
        if self.active {
            if state == Some(1) && self.detector_state != Some(1) {
                self.ambiguous = false;
                self.detecting = true;
                self.complete = false;
                self.tag_id = None;
            }
            if !self.ambiguous && state == Some(0) && (self.detecting || info_changed) {
                self.detecting = false;
                self.complete = true;
                self.tag_id = uid;
            }
        }
        self.inlet = inlet;
        self.detector_state = state;
        invalidated
    }

    pub fn request_assignment(&mut self) {
        self.assignment_pending = true;
    }

    pub fn cancel_assignment(&mut self) {
        self.assignment_pending = false;
    }

    pub fn take_assignment<T>(&mut self, lookup: impl FnOnce(&str) -> Option<T>) -> Option<LoadAssignment<T>> {
        if !self.assignment_pending || (self.active && self.detector_state == Some(1)) {
            return None;
        }
        self.cancel_assignment();
        // Only use a read known to belong to this load, not the reader's cached tag.
        let linked = if self.complete { self.tag_id.as_deref().and_then(lookup) } else { None };
        Some(linked.map_or(LoadAssignment::Staging, LoadAssignment::Linked))
    }

    pub fn reset(&mut self) {
        self.active = false;
        self.cancel_assignment();
        self.generation = self.generation.wrapping_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn linked(tag: &str) -> Option<String> {
        Some(tag.into())
    }

    #[test]
    fn rfid_write_captures_k_before_merge_even_if_reset_arrives_with_it() {
        let current = json!({
            "print_task_config": { "filament_official": [false, false] },
            "extruder": { "pressure_advance": 0.031 },
            "extruder1": { "pressure_advance": 0.0 },
        });
        let update = json!({
            "print_task_config": { "filament_official": [false, true] },
            "extruder1": { "pressure_advance": 0.02 },
        });
        let applied = RfidSettingsApplied::from_update(&current, &update, 1, "extruder1").unwrap();
        assert_eq!(applied.previous_k, Some(0.0));
        assert!(RfidSettingsApplied::from_update(&current, &update, 0, "extruder").is_none());
    }

    #[test]
    fn official_to_official_change_only_fires_for_the_changed_head() {
        let current = json!({
            "print_task_config": {
                "filament_official": [true, true],
                "filament_sku": [100, 200],
                "filament_color_rgba": ["AABBCCFF", "DDEEFFAA"],
            },
            "extruder1": { "pressure_advance": 0.027 },
        });
        let update = json!({
            "print_task_config": {
                "filament_sku": [100, 201],
                "filament_color_rgba": ["AABBCCFF", "FFEEDDFF"],
            },
        });
        assert!(RfidSettingsApplied::from_update(&current, &update, 0, "extruder").is_none());
        let applied = RfidSettingsApplied::from_update(&current, &update, 1, "extruder1").unwrap();
        assert_eq!(applied.previous_k, Some(0.027));
    }

    #[test]
    fn edits_clears_and_unrelated_updates_do_not_trigger_correction() {
        let current = json!({
            "print_task_config": { "filament_official": [true], "filament_color_rgba": ["AABBCCFF"] },
            "extruder": { "pressure_advance": 0.031 },
        });
        for update in [
            json!({"print_task_config": {"filament_official": [false], "filament_color_rgba": ["DDEEFFAA"]}}),
            json!({"print_task_config": {"filament_official": [false], "filament_type": ["NONE"]}}),
            json!({"print_task_config": {"extruder_map_table": [0, 1, 2, 3]}}),
            json!({"extruder": {"pressure_advance": 0.02}}),
        ] {
            assert!(RfidSettingsApplied::from_update(&current, &update, 0, "extruder").is_none());
        }
        let edited = json!({"print_task_config": {"filament_official": [false]}});
        let update = json!({"print_task_config": {"filament_color_rgba": ["DDEEFFAA"]}});
        assert!(RfidSettingsApplied::from_update(&edited, &update, 0, "extruder").is_none());
    }

    #[test]
    fn applies_settings_without_guessing_at_missing_pre_reset_k() {
        let current = json!({"print_task_config": {"filament_official": [false]}});
        let update = json!({
            "print_task_config": { "filament_official": [true] },
            "extruder": { "pressure_advance": 0.02 },
        });
        let applied = RfidSettingsApplied::from_update(&current, &update, 0, "extruder").unwrap();
        assert_eq!(applied.previous_k, None);
    }

    #[test]
    fn retains_failed_attempt_and_clears_on_removal() {
        let mut load = RfidLoad::default();
        load.update(true, Some(false), Some(0), false, None);
        assert!(load.update(false, Some(true), Some(1), false, None));
        load.update(false, Some(true), Some(0), true, Some("30DC6DDF".into()));
        // A feed failure does not change the inlet or the recorded UID.
        load.update(false, Some(true), Some(0), false, Some("30DC6DDF".into()));
        assert_eq!(load.tag_id.as_deref(), Some("30DC6DDF"));
        load.update(false, Some(false), Some(0), false, Some("30DC6DDF".into()));
        load.update(false, Some(true), Some(1), false, Some("30DC6DDF".into()));
        load.update(false, Some(true), Some(0), true, None);
        assert!(load.complete && load.tag_id.is_none());
    }

    #[test]
    fn late_read_and_same_uid_are_reported_once() {
        let mut load = RfidLoad::default();
        load.update(true, Some(false), Some(0), false, Some("0012E3DF".into()));
        load.update(false, Some(true), Some(1), false, Some("0012E3DF".into()));
        load.request_assignment();
        assert!(load.take_assignment(linked).is_none());
        load.update(false, Some(true), Some(0), false, Some("0012E3DF".into()));
        assert_eq!(load.tag_id.as_deref(), Some("0012E3DF"));
        assert_eq!(load.take_assignment(linked), Some(LoadAssignment::Linked("0012E3DF".into())));
        assert!(load.take_assignment(linked).is_none());
    }

    #[test]
    fn old_read_overlapping_new_insertion_is_not_trusted() {
        let mut load = RfidLoad::default();
        load.update(true, Some(false), Some(0), false, None);
        load.update(false, Some(true), Some(1), false, None);
        load.request_assignment();
        load.update(false, Some(false), Some(1), false, None);
        load.update(false, Some(false), Some(0), true, Some("REMOVED".into()));
        assert!(load.take_assignment(linked).is_none());
        load.update(false, Some(false), Some(1), false, None);
        load.update(false, Some(true), Some(1), false, None);
        load.request_assignment();
        assert!(load.take_assignment(linked).is_none());
        load.update(false, Some(true), Some(0), true, Some("OLD".into()));
        assert!(!load.complete && load.tag_id.is_none());
        assert_eq!(load.take_assignment(linked), Some(LoadAssignment::Staging));
        load.update(false, Some(true), Some(1), false, None);
        load.update(false, Some(true), Some(0), true, Some("NEW".into()));
        assert!(load.take_assignment(linked).is_none());
    }

    #[test]
    fn linked_tag_wins_whether_the_read_finishes_before_or_after_preload() {
        for read_finishes_first in [false, true] {
            let mut load = RfidLoad::default();
            load.update(true, Some(false), Some(0), false, None);
            load.update(false, Some(true), Some(1), false, None);
            if !read_finishes_first {
                load.request_assignment();
                assert!(load.take_assignment(linked).is_none());
            }
            load.update(false, Some(true), Some(0), true, Some("TAG-B".into()));
            if read_finishes_first {
                load.request_assignment();
            }
            let assignment = load.take_assignment(|tag| (tag == "TAG-B").then_some("spool-b"));
            assert_eq!(assignment, Some(LoadAssignment::Linked("spool-b")));
            assert!(load.take_assignment(linked).is_none());
        }
    }

    #[test]
    fn unlinked_or_unreadable_tag_falls_back_to_staging_when_the_read_finishes() {
        for tag in [Some("UNLINKED".into()), None] {
            let mut load = RfidLoad::default();
            load.update(true, Some(false), Some(0), false, None);
            load.update(false, Some(true), Some(1), false, None);
            load.request_assignment();
            assert!(load.take_assignment(|_| None::<String>).is_none());
            load.update(false, Some(true), Some(0), true, tag);
            assert_eq!(load.take_assignment(|_| None::<String>), Some(LoadAssignment::Staging));
            assert!(load.take_assignment(linked).is_none());
        }
    }

    #[test]
    fn idle_or_unavailable_reader_falls_back_without_using_a_cached_tag() {
        for state in [Some(0), None] {
            let mut load = RfidLoad::default();
            load.update(true, Some(false), state, false, Some("OLD".into()));
            load.update(false, Some(true), state, false, Some("OLD".into()));
            load.request_assignment();
            assert_eq!(load.take_assignment(linked), Some(LoadAssignment::Staging));
        }
    }

    #[test]
    fn completed_read_before_load_can_be_assigned_once() {
        let mut load = RfidLoad::default();
        load.update(true, Some(false), Some(0), false, None);
        load.update(false, Some(true), Some(1), false, None);
        load.update(false, Some(true), Some(0), true, Some("TAG".into()));
        assert!(load.take_assignment(linked).is_none());
        load.request_assignment();
        assert_eq!(load.take_assignment(linked), Some(LoadAssignment::Linked("TAG".into())));
        assert!(load.take_assignment(linked).is_none());
    }

    #[test]
    fn queued_staging_choice_cannot_follow_a_spool_to_a_replacement_or_reconnect() {
        let mut slots = SlotLoads::default();
        let first = slots.begin(0);
        let other = slots.begin(1);
        assert!(slots.is_current(0, first));
        slots.clear(0);
        assert!(!slots.is_current(0, first));
        let replacement = slots.begin(0);
        assert!(!slots.is_current(0, first));
        assert!(slots.is_current(0, replacement));
        assert!(slots.is_current(1, other));
        slots.reset();
        assert!(!slots.is_current(0, replacement));
        slots.begin(0);
        assert!(!slots.is_current(0, replacement));
    }

    #[test]
    fn disconnect_discards_an_in_flight_assignment() {
        let mut load = RfidLoad::default();
        load.update(true, Some(false), Some(0), false, None);
        load.update(false, Some(true), Some(1), false, None);
        load.request_assignment();
        let generation = load.generation;

        load.reset();
        assert_ne!(load.generation, generation);
        load.update(true, Some(true), Some(0), true, Some("TAG".into()));
        assert!(load.take_assignment(linked).is_none());
    }
}
