use crate::scale_reading::{Reading, ScaleSource};

const SETTLE_TIMEOUT_MS: u64 = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingScanAutoWeigh {
    token: u32,
    pub weight: i32,
}

enum Phase {
    WaitingForLoad,
    Settling(ScaleSource),
    Queued(ScaleSource, PendingScanAutoWeigh),
    Saving(PendingScanAutoWeigh),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Feedback {
    Idle,
    Available(u64),
    Triggered,
    Saving,
}

struct Attempt {
    eligible: [bool; 2],
    deadline_ms: u64,
    phase: Phase,
}

pub struct ScanAutoWeigh {
    readings: [Reading; 2],
    attempt: Option<Attempt>,
    next_token: u32,
}

impl Default for ScanAutoWeigh {
    fn default() -> Self {
        Self {
            readings: [Reading::Unavailable; 2],
            attempt: None,
            next_token: 0,
        }
    }
}

impl ScanAutoWeigh {
    pub fn arm(&mut self, now_ms: u64, window_ms: u64, enabled: [bool; 2]) {
        let eligible = core::array::from_fn(|i| enabled[i] && self.readings[i].is_empty(now_ms));
        self.attempt = eligible.into_iter().any(|value| value).then_some(Attempt {
            eligible,
            deadline_ms: now_ms + window_ms,
            phase: Phase::WaitingForLoad,
        });
    }

    pub fn feedback(&self, now_ms: u64) -> Feedback {
        let Some(attempt) = &self.attempt else { return Feedback::Idle };
        match attempt.phase {
            Phase::WaitingForLoad if now_ms < attempt.deadline_ms && attempt.eligible.contains(&true) => {
                Feedback::Available((attempt.deadline_ms - now_ms).div_ceil(1000))
            }
            Phase::Settling(_) if now_ms < attempt.deadline_ms => Feedback::Triggered,
            Phase::Queued(_, _) if now_ms <= attempt.deadline_ms => Feedback::Triggered,
            Phase::Saving(_) => Feedback::Saving,
            _ => Feedback::Idle,
        }
    }

    pub fn cancel(&mut self) {
        self.attempt = None;
    }

    pub fn settling_deadline_ms(&self) -> Option<u64> {
        self.attempt
            .as_ref()
            .filter(|attempt| matches!(attempt.phase, Phase::Settling(_)))
            .map(|attempt| attempt.deadline_ms)
    }

    pub fn expire_settling(&mut self, now_ms: u64) -> bool {
        if self.settling_deadline_ms().is_some_and(|deadline| now_ms >= deadline) {
            self.cancel();
            true
        } else {
            false
        }
    }

    pub fn invalidate(&mut self, source: ScaleSource) {
        if let Some(attempt) = &mut self.attempt {
            if matches!(attempt.phase, Phase::Settling(selected) | Phase::Queued(selected, _) if selected == source) {
                self.cancel();
            } else {
                attempt.eligible[source.index()] = false;
            }
        }
    }

    pub fn observe(&mut self, source: ScaleSource, reading: Reading, now_ms: u64) -> Option<PendingScanAutoWeigh> {
        let index = source.index();
        let previous = core::mem::replace(&mut self.readings[index], reading);
        if self.attempt.as_ref().is_some_and(|attempt| matches!(attempt.phase, Phase::Saving(_)))
            || self.settling_deadline_ms().is_some_and(|deadline| now_ms >= deadline)
        {
            // Keep an expired settling attempt until the timeout handler can report it.
            return None;
        }
        let mut attempt = self.attempt.take()?;
        if now_ms > attempt.deadline_ms {
            return None;
        }

        let mut ready = None;
        if attempt.eligible[index] {
            let new_load = reading == Reading::NewLoad && previous.is_empty(now_ms);
            match attempt.phase {
                Phase::WaitingForLoad if new_load => {
                    attempt.deadline_ms = now_ms + SETTLE_TIMEOUT_MS;
                    attempt.phase = Phase::Settling(source);
                }
                Phase::Settling(selected) | Phase::Queued(selected, _) if selected != source && new_load => return None,
                Phase::Settling(selected) if selected == source => match reading {
                    Reading::Stable(weight) if weight > 0 => {
                        self.next_token = self.next_token.wrapping_add(1);
                        let pending = PendingScanAutoWeigh {
                            token: self.next_token,
                            weight,
                        };
                        attempt.phase = Phase::Queued(source, pending);
                        ready = Some(pending);
                    }
                    Reading::Unstable => {}
                    _ => return None,
                },
                Phase::Queued(selected, pending) if selected == source => {
                    if reading != Reading::Stable(pending.weight) {
                        return None;
                    }
                }
                _ => {
                    if reading != Reading::Empty {
                        attempt.eligible[index] = false;
                    }
                }
            }
        }

        self.attempt = Some(attempt);
        ready
    }

    /// Commit a queued weight to the store; later readings no longer affect it.
    pub fn take_ready(&mut self, pending: PendingScanAutoWeigh, now_ms: u64) -> bool {
        let Some(attempt) = &mut self.attempt else { return false };
        if !matches!(attempt.phase, Phase::Queued(_, current) if pending == current) {
            return false;
        }
        if now_ms > attempt.deadline_ms {
            self.cancel();
            return false;
        }
        attempt.phase = Phase::Saving(pending);
        true
    }

    pub fn finish_save(&mut self, pending: PendingScanAutoWeigh) -> bool {
        // A failed write may return before it takes the queued weight.
        let matches = self
            .attempt
            .as_ref()
            .is_some_and(|attempt| matches!(attempt.phase, Phase::Queued(_, current) | Phase::Saving(current) if pending == current));
        if matches {
            self.cancel();
        }
        matches
    }
}

#[cfg(test)]
mod tests {
    use super::{Feedback, Reading, ScaleSource::*, ScanAutoWeigh};

    #[test]
    fn countdown_only_shows_while_an_eligible_scale_is_waiting_for_a_load() {
        let mut weigh = ScanAutoWeigh::default();
        weigh.observe(Local, Reading::Empty, 0);
        weigh.arm(100, 3000, [false, true]);
        assert_eq!(weigh.feedback(100), Feedback::Idle);
        weigh.arm(100, 3000, [true, true]);
        assert_eq!(weigh.feedback(100), Feedback::Available(3));
        assert_eq!(weigh.feedback(1100), Feedback::Available(2));
        assert_eq!(weigh.feedback(3099), Feedback::Available(1));
        assert_eq!(weigh.feedback(3100), Feedback::Idle);

        weigh.invalidate(Local);
        assert_eq!(weigh.feedback(1200), Feedback::Idle);
        weigh.arm(1300, 3000, [true, false]);
        weigh.observe(Local, Reading::NewLoad, 1400);
        assert_eq!(weigh.feedback(1400), Feedback::Triggered);
        assert_eq!(weigh.feedback(11_401), Feedback::Idle);
    }

    #[test]
    fn triggered_stays_visible_until_save_finishes() {
        let mut weigh = ScanAutoWeigh::default();
        weigh.observe(Local, Reading::Empty, 0);
        weigh.arm(100, 3000, [true, false]);
        weigh.observe(Local, Reading::NewLoad, 3000);
        assert_eq!(weigh.feedback(10_100), Feedback::Triggered);
        let ready = weigh.observe(Local, Reading::Stable(600), 10_200).unwrap();
        assert_eq!(weigh.feedback(10_200), Feedback::Triggered);
        assert!(weigh.take_ready(ready, 10_201));
        assert_eq!(weigh.feedback(10_201), Feedback::Saving);
        weigh.observe(Local, Reading::Empty, 14_000);
        assert_eq!(weigh.feedback(14_000), Feedback::Saving);
        assert!(weigh.finish_save(ready));
        assert_eq!(weigh.feedback(14_001), Feedback::Idle);
    }

    #[test]
    fn cancel_while_settling_prevents_save() {
        let mut weigh = ScanAutoWeigh::default();
        weigh.observe(Local, Reading::Empty, 0);
        weigh.arm(100, 3000, [true, false]);
        weigh.observe(Local, Reading::NewLoad, 200);
        weigh.cancel();
        assert_eq!(weigh.feedback(600), Feedback::Idle);
        assert_eq!(weigh.observe(Local, Reading::Stable(600), 1000), None);
        assert!(!weigh.expire_settling(10_200));
    }

    #[test]
    fn settling_timeout_is_reported_once_even_if_a_late_reading_arrives() {
        let mut weigh = ScanAutoWeigh::default();
        weigh.observe(Local, Reading::Empty, 0);
        weigh.arm(100, 3000, [true, false]);
        assert!(!weigh.expire_settling(3200));

        weigh.arm(4000, 3000, [true, false]);
        weigh.observe(Local, Reading::NewLoad, 4100);
        assert!(!weigh.expire_settling(14_099));
        assert_eq!(weigh.observe(Local, Reading::Stable(600), 14_100), None);
        assert!(weigh.expire_settling(14_100));
        assert!(!weigh.expire_settling(14_101));
        assert_eq!(weigh.feedback(14_101), Feedback::Idle);
    }

    #[test]
    fn queued_stable_weight_cannot_report_a_settling_timeout() {
        let mut weigh = ScanAutoWeigh::default();
        weigh.observe(Local, Reading::Empty, 0);
        weigh.arm(100, 3000, [true, false]);
        weigh.observe(Local, Reading::NewLoad, 200);
        assert!(weigh.observe(Local, Reading::Stable(600), 1000).is_some());
        assert!(!weigh.expire_settling(10_201));
    }

    #[test]
    fn starts_in_time_and_settles_after_placement_deadline_only_once() {
        let mut weigh = ScanAutoWeigh::default();
        weigh.observe(Remote, Reading::Empty, 0);
        weigh.arm(100, 3000, [false, true]);
        assert_eq!(weigh.observe(Remote, Reading::NewLoad, 3099), None);
        let ready = weigh.observe(Remote, Reading::Stable(600), 4000).unwrap();
        assert_eq!(ready.weight, 600);
        assert_eq!(weigh.observe(Remote, Reading::Stable(600), 4100), None);
        assert!(weigh.take_ready(ready, 4200));
        assert!(!weigh.take_ready(ready, 4201));
    }

    #[test]
    fn ignores_already_loaded_disabled_and_late_loads() {
        let mut weigh = ScanAutoWeigh::default();
        weigh.observe(Local, Reading::NewLoad, 0);
        weigh.observe(Remote, Reading::Empty, 0);
        weigh.arm(100, 3000, [true, false]);
        weigh.observe(Remote, Reading::NewLoad, 500);
        assert_eq!(weigh.observe(Local, Reading::Stable(600), 800), None);
        assert_eq!(weigh.observe(Remote, Reading::Stable(400), 900), None);
        weigh.observe(Local, Reading::Empty, 1000);
        weigh.arm(1000, 3000, [true, true]);
        weigh.observe(Local, Reading::NewLoad, 4001);
        assert_eq!(weigh.observe(Local, Reading::Stable(600), 4500), None);
    }

    #[test]
    fn unload_or_second_scale_cancels_without_retry() {
        for event in [(Local, Reading::Empty), (Remote, Reading::NewLoad), (Local, Reading::Unavailable)] {
            let mut weigh = ScanAutoWeigh::default();
            weigh.observe(Local, Reading::Empty, 0);
            weigh.observe(Remote, Reading::Empty, 0);
            weigh.arm(100, 3000, [true, true]);
            weigh.observe(Local, Reading::NewLoad, 500);
            weigh.observe(event.0, event.1, 600);
            weigh.observe(Local, Reading::NewLoad, 700);
            assert_eq!(weigh.observe(Local, Reading::Stable(600), 1600), None);
        }
    }

    #[test]
    fn legacy_wait_only_applies_to_scans_after_grace() {
        let mut weigh = ScanAutoWeigh::default();
        weigh.observe(Remote, Reading::LegacyStartup { assume_empty_at_ms: 5000 }, 100);
        weigh.arm(4999, 3000, [false, true]);
        weigh.observe(Remote, Reading::NewLoad, 5001);
        assert_eq!(weigh.observe(Remote, Reading::Stable(600), 5900), None);
        weigh.observe(Remote, Reading::LegacyStartup { assume_empty_at_ms: 12000 }, 7000);
        weigh.arm(12100, 3000, [false, true]);
        weigh.observe(Remote, Reading::NewLoad, 12500);
        assert!(weigh.observe(Remote, Reading::Stable(600), 13400).is_some());
    }

    #[test]
    fn nfc_only_remote_does_not_arm_auto_weigh_but_local_scale_can() {
        let mut weigh = ScanAutoWeigh::default();
        weigh.observe(Remote, Reading::LegacyStartup { assume_empty_at_ms: 5000 }, 0);
        weigh.observe(Remote, Reading::Unavailable, 100);
        weigh.arm(6000, 3000, [false, true]);
        assert_eq!(weigh.feedback(6000), Feedback::Idle);

        weigh.observe(Local, Reading::Empty, 6100);
        weigh.arm(6100, 3000, [true, true]);
        weigh.observe(Local, Reading::NewLoad, 6300);
        assert!(weigh.observe(Local, Reading::Stable(600), 7000).is_some());
    }

    #[test]
    fn stale_queue_item_cannot_consume_new_attempt() {
        let mut weigh = ScanAutoWeigh::default();
        weigh.observe(Local, Reading::Empty, 0);
        weigh.arm(100, 3000, [true, false]);
        weigh.observe(Local, Reading::NewLoad, 500);
        let old = weigh.observe(Local, Reading::Stable(600), 1500).unwrap();
        weigh.cancel();
        weigh.observe(Local, Reading::Empty, 1600);
        weigh.arm(1700, 3000, [true, false]);
        weigh.observe(Local, Reading::NewLoad, 2000);
        let new = weigh.observe(Local, Reading::Stable(600), 3000).unwrap();
        assert!(!weigh.take_ready(old, 3100));
        assert!(!weigh.finish_save(old));
        assert!(weigh.take_ready(new, 3200));
    }

    #[test]
    fn confirmed_empty_is_immediate_but_loaded_on_connect_never_arms() {
        let mut weigh = ScanAutoWeigh::default();
        weigh.observe(Remote, Reading::LegacyStartup { assume_empty_at_ms: 5000 }, 0);
        weigh.observe(Remote, Reading::NewLoad, 1600);
        weigh.arm(6000, 3000, [false, true]);
        assert_eq!(weigh.observe(Remote, Reading::Stable(600), 6200), None);

        weigh.observe(Remote, Reading::Unavailable, 7000);
        weigh.observe(Remote, Reading::Empty, 7100);
        weigh.arm(7200, 3000, [false, true]);
        weigh.observe(Remote, Reading::NewLoad, 7300);
        assert!(weigh.observe(Remote, Reading::Stable(400), 8300).is_some());
    }

    #[test]
    fn disconnect_or_name_change_only_invalidates_the_affected_scale() {
        let mut weigh = ScanAutoWeigh::default();
        weigh.observe(Local, Reading::Empty, 0);
        weigh.observe(Remote, Reading::Empty, 0);
        weigh.arm(100, 3000, [true, true]);
        weigh.invalidate(Remote);
        weigh.observe(Remote, Reading::NewLoad, 200);
        weigh.observe(Local, Reading::NewLoad, 300);
        weigh.observe(Remote, Reading::Stable(400), 1300);
        let ready = weigh.observe(Local, Reading::Stable(600), 1400).unwrap();
        assert!(weigh.take_ready(ready, 1500));
    }

    #[test]
    fn settle_deadline_and_lost_stability_cancel() {
        let mut weigh = ScanAutoWeigh::default();
        weigh.observe(Local, Reading::Empty, 0);
        weigh.arm(100, 3000, [true, false]);
        weigh.observe(Local, Reading::NewLoad, 200);
        assert_eq!(weigh.observe(Local, Reading::Stable(600), 10_201), None);
        weigh.observe(Local, Reading::Empty, 11_000);
        weigh.arm(11_100, 3000, [true, false]);
        weigh.observe(Local, Reading::NewLoad, 11_200);
        let ready = weigh.observe(Local, Reading::Stable(600), 12_500).unwrap();
        weigh.observe(Local, Reading::Unstable, 12_600);
        assert!(!weigh.take_ready(ready, 12_700));
    }
}
