#[cfg(test)]
extern crate alloc;

use alloc::string::String;

#[derive(Default)]
pub(super) struct RfidLoad {
    pub generation: u64,
    inlet: Option<bool>,
    detector_state: Option<u64>,
    pub active: bool,
    detecting: bool,
    pub complete: bool,
    pub tag_id: Option<String>,
    pub reported_load: bool,
    ambiguous: bool,
}

impl RfidLoad {
    // Returns (invalidate previous load, completed read after a reported load).
    pub fn update(&mut self, initial: bool, inlet: Option<bool>, state: Option<u64>, info_changed: bool, uid: Option<String>) -> (bool, bool) {
        if initial {
            self.inlet = inlet;
            self.detector_state = state;
            self.active = false;
            self.detecting = false;
            self.complete = false;
            self.tag_id = None;
            self.reported_load = false;
            self.ambiguous = false;
            return (false, false);
        }
        let invalidated = inlet != self.inlet && inlet.is_some();
        if invalidated {
            self.generation = self.generation.wrapping_add(1);
            self.active = inlet == Some(true);
            self.ambiguous = self.active && self.detector_state == Some(1);
            self.detecting = false;
            self.complete = false;
            self.tag_id = None;
            self.reported_load = false;
        }
        let mut report = false;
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
                report = self.reported_load;
                self.reported_load = false;
            }
        }
        self.inlet = inlet;
        self.detector_state = state;
        (invalidated, report)
    }

    pub fn reset(&mut self) {
        self.active = false;
        self.reported_load = false;
        self.generation = self.generation.wrapping_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retains_failed_attempt_and_clears_on_removal() {
        let mut load = RfidLoad::default();
        load.update(true, Some(false), Some(0), false, None);
        assert!(load.update(false, Some(true), Some(1), false, None).0);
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
        load.reported_load = true;
        assert!(load.update(false, Some(true), Some(0), false, Some("0012E3DF".into())).1);
        assert_eq!(load.tag_id.as_deref(), Some("0012E3DF"));
        assert!(!load.update(false, Some(true), Some(0), false, Some("0012E3DF".into())).1);
    }

    #[test]
    fn old_read_overlapping_new_insertion_is_not_trusted() {
        let mut load = RfidLoad::default();
        load.update(true, Some(false), Some(0), false, None);
        load.update(false, Some(true), Some(1), false, None);
        load.update(false, Some(false), Some(1), false, None);
        load.update(false, Some(true), Some(1), false, None);
        load.update(false, Some(true), Some(0), true, Some("OLD".into()));
        assert!(!load.complete && load.tag_id.is_none());
    }
}
