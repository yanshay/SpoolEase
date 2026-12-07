use super::snapmaker_driver::{U1Channel, U1CommandChannel};
use super::snapmaker_rfid::{LoadAssignment, RfidLoad, RfidSettingsApplied, SlotLoads};
use super::snapmaker_usage::{EXTRUDERS, LoadIdentity, PrintConversion, U1Session, U1Usage, print_rate, queue_debit};
use super::{
    MaterialSlotPresenceChange, MaterialSlotPresenceChangeKind, PrintState, PrinterChange, PrinterEvent, PrinterEventKind, PrinterFilament,
    PrinterFilamentInfo, PrinterId, PrinterObserver, PrinterSnapshotState, SlotConfigurationOutcome, SlotId, SlotLoadToken, SlotState,
};
use crate::app_config::AppConfig;
use crate::store::Store;
use alloc::{
    boxed::Box,
    format,
    rc::{Rc, Weak},
    string::{String, ToString},
    vec::Vec,
};
use core::cell::{Cell, RefCell};
use embassy_futures::select::{Either, select};
use embassy_sync::{blocking_mutex::raw::NoopRawMutex, signal::Signal};
use embassy_time::{Duration, Ticker};
#[cfg(feature = "u1_consumption_logs")]
use framework::debug;
use framework::info;
use serde_json::{Map, Value, json};

pub(super) enum U1Message {
    DiscoveredName(alloc::string::String),
    Reset,
    KlipperReset,
    Initial(Value, Option<f64>, Option<U1Session>),
    Update(Value, Option<f64>),
    Metadata(Value),
}

pub(super) struct U1Runtime {
    pub id: PrinterId,
    pub number: usize,
    pub state: PrinterSnapshotState,
    pub observers: RefCell<Vec<Weak<RefCell<dyn PrinterObserver>>>>,
    pub restore_finished: Signal<NoopRawMutex, ()>,
    pub usage: RefCell<U1Usage>,
    pub usage_display_dirty: Cell<bool>,
    pub recovery: RefCell<[RecoverySlot; 4]>,
    pub slot_loads: RefCell<SlotLoads>,
    pub store: Rc<Store>,
    pub app_config: Rc<RefCell<AppConfig>>,
}

#[derive(Default)]
pub(super) struct RecoverySlot {
    generation: u64,
    waiting: bool,
    decide: bool,
    tag: Option<String>,
    original_load: Option<LoadIdentity>,
    first_sample: Option<MotionSample>,
    later_peak: Option<MotionSample>,
    skip: Option<&'static str>,
    #[cfg(feature = "u1_consumption_logs")]
    had_history: bool,
}

#[derive(Clone, Copy)]
struct MotionSample {
    e: f64,
    eventtime: Option<f64>,
    has_filament: bool,
}

impl RecoverySlot {
    fn clear_samples(&mut self) {
        self.first_sample = None;
        self.later_peak = None;
    }

    fn record_sample(&mut self, sample: MotionSample) {
        if self.first_sample.is_none() {
            self.first_sample = Some(sample);
        } else if self.later_peak.is_none_or(|old| {
            (sample.has_filament && !old.has_filament)
                || (sample.has_filament == old.has_filament && sample.e > old.e)
        }) {
            self.later_peak = Some(sample);
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
pub(super) struct U1SlotLoaded {
    feeder: bool,
    toolhead: bool,
    loaded: bool,
}

fn card_uid(info: Option<&Value>) -> Option<String> {
    let uid = info?.get("CARD_UID")?.as_array()?;
    if uid.is_empty() {
        return None;
    }
    let bytes: Option<Vec<u8>> = uid.iter().map(|value| value.as_u64().and_then(|v| u8::try_from(v).ok())).collect();
    bytes.map(hex::encode_upper)
}

impl U1Runtime {
    pub(super) fn slot_id(index: usize) -> SlotId {
        SlotId::new(format!("snapmaker_u1:{index}"))
    }

    pub(super) fn prepare_reconnect_assignment(&self, index: usize, spool_id: &str) {
        let mut recovery = self.recovery.borrow_mut();
        let gap = &mut recovery[index];
        if !gap.waiting || gap.original_load.as_ref().is_some_and(|old| old.identifies_spool(spool_id, gap.tag.as_deref())) {
            return;
        }
        // Automatic reconciliation must not hand an unverified load's usage to the new spool.
        self.state.update(true, |snapshot| {
            if let Some(slot) = snapshot.slot_groups.first_mut().and_then(|group| group.slots.get_mut(index)) {
                self.usage.borrow_mut().loads[index].clear(slot);
            }
        });
        gap.skip = gap.skip.or(Some("RFID assignment did not identify the old load"));
        self.usage_display_dirty.set(true);
    }

    fn finish_reconciliation(&self, index: usize, generation: u64, expected_spool: Option<&str>) {
        let gap = &mut self.recovery.borrow_mut()[index];
        if gap.decide && gap.waiting && gap.generation == generation {
            let mut mismatched = false;
            self.state.update(false, |snapshot| {
                let Some(slot) = snapshot.slot_groups.first_mut().and_then(|group| group.slots.get_mut(index)) else { return };
                if expected_spool.is_some_and(|expected| slot.spool_id.as_deref().is_some_and(|id| id != expected)) {
                    self.usage.borrow_mut().loads[index].clear(slot);
                    mismatched = true;
                }
            });
            if mismatched {
                gap.skip = Some("RFID assignment did not match");
                self.state.mark_dirty();
                self.usage_display_dirty.set(true);
            }
            gap.waiting = false;
        }
    }

    fn assign_linked_spool(&self, commands: &U1CommandChannel, index: usize, spool_id: String, reconnect_generation: Option<u64>) {
        info!("[{}] Snapmaker U1 slot {} RFID matched spool {}", self.number, index + 1, spool_id);
        let displaced_spool_id = if reconnect_generation.is_none() {
            self.assigned_spool(index).filter(|id| id != &spool_id)
        } else {
            None
        };
        let result = self.configure_tagged_spool(commands, index, &spool_id, reconnect_generation.is_some());
        if let Some(generation) = reconnect_generation {
            self.finish_reconciliation(index, generation, Some(&spool_id));
        }
        self.notify(PrinterEventKind::SlotConfigurationFinished {
            slot_id: Self::slot_id(index),
            spool_id,
            displaced_spool_id: displaced_spool_id.filter(|_| result == Ok(SlotConfigurationOutcome::SpoolAssigned)),
            result,
        });
    }

    pub(super) fn snapshot(&self) -> super::PrinterSnapshot {
        self.state.clone_snapshot()
    }

    pub(super) fn notify(&self, kind: PrinterEventKind) {
        let event = PrinterEvent {
            printer_id: self.id.clone(),
            kind,
        };
        let observers = self.observers.borrow().clone();
        for observer in observers {
            if let Some(observer) = observer.upgrade() {
                observer.borrow_mut().on_printer_event(event.clone());
            }
        }
        self.observers.borrow_mut().retain(|observer| observer.strong_count() > 0);
    }

    fn set_connected(&self, connected: bool) {
        let changed = self.state.with_snapshot(|snapshot| snapshot.connected != connected);
        if changed {
            self.state.update(false, |snapshot| {
                snapshot.connected = connected;
                if !connected {
                    snapshot.printer_activity = None;
                }
            });
            self.notify(PrinterEventKind::ConnectivityChanged { connected });
        }
    }

    fn apply(
        &self,
        data: &Value,
        initial: bool,
        motion: Option<(usize, f64)>,
        eventtime: Option<f64>,
        armed: &mut [bool; 4],
        previous_actions: &mut [Option<alloc::string::String>; 4],
        previous_operations: &mut [Option<alloc::string::String>; 4],
        rfid: &mut [RfidLoad; 4],
        rfid_info: &mut [Option<Value>; 4],
        tracked: &mut [U1SlotLoaded; 4],
        reconciled: &mut [bool; 4],
    ) -> Option<String> {
        let previous_snapshot = self.state.clone_snapshot();
        let mut snapshot = previous_snapshot.clone();
        let mut changes = Vec::new();
        let mut usage = self.usage.borrow_mut();
        let mut recovery = self.recovery.borrow_mut();
        if let Some(group) = snapshot.slot_groups.first_mut() {
            for (index, slot) in group.slots.iter_mut().enumerate() {
                let key = format!("extruder{index}");
                let feeder = data
                    .get("filament_feed left")
                    .and_then(|v| v.get(&key))
                    .or_else(|| data.get("filament_feed right").and_then(|v| v.get(&key)));
                let inlet = feeder.and_then(|v| v.get("filament_detected")).and_then(Value::as_bool);
                let action = feeder.and_then(|v| v.get("channel_state")).and_then(Value::as_str);
                let operation = feeder.and_then(|v| v.get("channel_action_state")).and_then(Value::as_str);
                let detector = data.get("filament_detect");
                let detector_state = detector.and_then(|v| v.get("state")).and_then(|v| v.get(index)).and_then(Value::as_u64);
                let detector_info = detector.and_then(|v| v.get("info")).and_then(|v| v.get(index));
                let read = &mut rfid[index];
                let info_changed = detector_info.is_some() && detector_info != rfid_info[index].as_ref();
                let invalidated = read.update(initial, inlet, detector_state, info_changed, card_uid(detector_info));
                rfid_info[index] = detector_info.cloned();
                if invalidated {
                    let gap = &mut recovery[index];
                    gap.tag = None;
                    if gap.decide {
                        gap.waiting = false;
                        gap.clear_samples();
                        gap.skip = Some("load changed during reconciliation");
                    }
                    self.slot_loads.borrow_mut().clear(index);
                }
                let sensor = data
                    .get(format!("filament_motion_sensor e{index}_filament"))
                    .and_then(|v| v.get("filament_detected"))
                    .and_then(Value::as_bool);
                let initial_slot = initial || !reconciled[index];
                if let Some(inlet) = inlet && (!initial_slot || sensor.is_some()) {
                    let old = tracked[index];
                    let mut new = old;
                    let action_changed = action.is_some() && previous_actions[index].as_deref() != action;
                    let operation_changed = operation.is_some() && previous_operations[index].as_deref() != operation;
                    let completed = |value| matches!(value, Some("load_finish" | "manual_sta_finish" | "unload_finish"));
                    let completed_operation = if (initial_slot || action_changed) && completed(action) {
                        action
                    } else if (initial_slot || operation_changed) && completed(operation) {
                        operation
                    } else {
                        None
                    };
                    if !inlet {
                        new.feeder = false;
                    } else if action == Some("preload_finish") && (initial_slot || action_changed) {
                        new.feeder = true;
                    }
                    let auto_feeder = inlet
                        && feeder.and_then(|v| v.get("module_exist")).and_then(Value::as_bool) == Some(true)
                        && feeder.and_then(|v| v.get("disable_auto")).and_then(Value::as_bool) == Some(false);
                    match completed_operation {
                        Some("load_finish" | "manual_sta_finish") => {
                            new.toolhead = true;
                            if auto_feeder {
                                new.feeder = true;
                            }
                        }
                        Some("unload_finish") => {
                            new.toolhead = false;
                            if auto_feeder && (initial_slot || old.toolhead) {
                                new.feeder = true;
                            }
                        }
                        _ => {}
                    }
                    if initial_slot && action == Some("preload_finish") && completed_operation.is_none() {
                        new.toolhead = false;
                    }
                    if !initial_slot {
                        if let Some(completed_operation) = completed_operation {
                            info!("[{}] Snapmaker U1 slot {} operation {}", self.number, index + 1, completed_operation);
                        }
                        if action_changed && action == Some("preload_finish") && inlet {
                            info!("[{}] Snapmaker U1 slot {} pre-feeding completed", self.number, index + 1);
                        }
                    }
                    let was_loaded = old.loaded;
                    // Seed the transition baseline from live sensors, without synthesizing operations.
                    if initial_slot {
                        new.feeder = inlet;
                        if let Some(sensor) = sensor {
                            new.toolhead = sensor;
                        }
                    } else if !inlet && sensor == Some(false) && !loading_in_progress(action) {
                        new.toolhead = false;
                    }
                    new.loaded = new.feeder || new.toolhead;
                    let is_loaded = new.loaded;
                    if initial_slot {
                        armed[index] = !is_loaded && !loading_in_progress(action);
                        if !inlet && sensor == Some(false) {
                            if slot.spool_id.is_some() || slot.consumed_since_load_g > 0.0 {
                                #[cfg(feature = "u1_consumption_logs")]
                                debug!("TEMP: U1 {} slot {} empty on reconnect; clearing {:.3} g for {:?}", self.number, index + 1, slot.consumed_since_load_g, slot.spool_id);
                                info!(
                                    "[{}] Snapmaker U1 slot {} is empty after connection; clearing spool {:?} and slot usage",
                                    self.number,
                                    index + 1,
                                    slot.spool_id.as_deref()
                                );
                            }
                            usage.loads[index].clear(slot);
                            recovery[index].skip = Some("slot empty");
                        }
                    } else {
                        if was_loaded && !is_loaded {
                            #[cfg(feature = "u1_consumption_logs")]
                            debug!("TEMP: U1 {} slot {} unloaded; clearing {:.3} g for {:?}", self.number, index + 1, slot.consumed_since_load_g, slot.spool_id);
                            let spool_id = slot.spool_id.clone();
                            info!("[{}] Snapmaker U1 slot {} filament removed, spool {:?}", self.number, index + 1, spool_id);
                            usage.loads[index].clear(slot);
                            recovery[index].clear_samples();
                            recovery[index].tag = None;
                            recovery[index].skip = Some("load removed");
                            self.slot_loads.borrow_mut().clear(index);
                            read.cancel_assignment();
                            changes.push((index, MaterialSlotPresenceChange {
                                slot_id: slot.id.clone(),
                                change: MaterialSlotPresenceChangeKind::Removed,
                                spool_id,
                                load_token: None,
                            }));
                        } else if !was_loaded && is_loaded && armed[index] {
                            info!(
                                "[{}] Snapmaker U1 slot {} filament loaded ({})",
                                self.number,
                                index + 1,
                                if new.toolhead { "toolhead" } else { "feeder" }
                            );
                            changes.push((index, MaterialSlotPresenceChange {
                                slot_id: slot.id.clone(),
                                change: MaterialSlotPresenceChangeKind::Inserted,
                                spool_id: None,
                                load_token: None,
                            }));
                            armed[index] = false;
                        }
                        if !is_loaded && !loading_in_progress(action) {
                            armed[index] = true;
                        }
                    }
                    tracked[index] = new;
                    reconciled[index] = true;
                    previous_actions[index] = action.map(ToString::to_string);
                    previous_operations[index] = operation.map(ToString::to_string);
                }
                let extruder = if index == 0 {
                    "extruder".to_string()
                } else {
                    format!("extruder{index}")
                };
                let tool = data.get(&extruder).and_then(|v| v.get("state")).and_then(Value::as_str);
                if let Some(value) = data.get(&extruder).and_then(|v| v.get("pressure_advance")).and_then(Value::as_f64).filter(|v| v.is_finite()) {
                    slot.pressure_advance_value = value.to_string();
                }
                if sensor.is_some() && inlet.is_some() {
                    slot.state = match (sensor, tool, inlet, action) {
                        (Some(true), Some("ACTIVATE"), _, _) => SlotState::Loaded,
                        // Filament is still in the toolhead even if its dock status is unknown.
                        (Some(true), _, _, _) => SlotState::InTool,
                        (Some(false), _, Some(false), _) => SlotState::Empty,
                        (Some(false), _, Some(true), Some("preload_finish")) => SlotState::Ready,
                        (Some(false), _, Some(true), Some("preload_prepare" | "preload_feeding")) => SlotState::Reading,
                        (Some(false), _, Some(true), _) => SlotState::Occupied,
                        _ => SlotState::Unknown,
                    };
                }
                let config = data.get("print_task_config");
                let field = |name: &str| {
                    config
                        .and_then(|v| v.get(name))
                        .and_then(|v| v.get(index))
                        .and_then(Value::as_str)
                        .filter(|v| !v.is_empty() && *v != "NONE")
                };
                if config.and_then(|v| v.get("filament_type")).and_then(|v| v.get(index)).is_some() {
                    slot.filament = if let Some(material) = field("filament_type") {
                        let multi = config.and_then(|v| v.get("filament_color_multi")).and_then(|v| v.get(index));
                        let alpha = multi
                            .and_then(|v| v.get("alpha"))
                            .and_then(Value::as_u64)
                            .filter(|v| *v <= 255)
                            .unwrap_or(255);
                        let colors = multi
                            .and_then(|v| v.get("colors"))
                            .and_then(Value::as_array)
                            .map(|colors| {
                                colors
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .filter(|color| color.len() == 6 && color.bytes().all(|byte| byte.is_ascii_hexdigit()))
                                    .map(|color| format!("{color}{alpha:02X}"))
                                    .collect::<Vec<_>>()
                            })
                            .filter(|colors| !colors.is_empty())
                            .unwrap_or_else(|| {
                                field("filament_color_rgba")
                                    .map(|color| alloc::vec![color.to_string()])
                                    .unwrap_or_default()
                            });
                        PrinterFilament::Known(PrinterFilamentInfo {
                            material_type: material.into(),
                            material_subtype: field("filament_sub_type").unwrap_or_default().into(),
                            brand: field("filament_vendor").unwrap_or_default().into(),
                            color_codes: colors,
                            ..Default::default()
                        })
                    } else {
                        PrinterFilament::Unknown
                    };
                }
            }
        }
        snapshot.printer_activity = data
            .get("machine_state_manager")
            .and_then(|v| v.get("action_code"))
            .and_then(Value::as_i64)
            .and_then(|code| i32::try_from(code).ok());
        snapshot.print.state = match data.get("print_stats").and_then(|v| v.get("state")).and_then(Value::as_str) {
            Some("standby") => PrintState::Idle,
            Some("printing") => PrintState::Printing,
            Some("paused") => PrintState::Paused,
            Some("complete") => PrintState::Finished,
            Some("cancelled") => PrintState::Canceled,
            Some("error") => PrintState::Failed,
            _ => PrintState::Unknown,
        };
        let stats = data.get("print_stats");
        snapshot.print.job_name = stats
            .and_then(|v| v.get("filename"))
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(ToString::to_string);
        let layer = |name: &str| {
            stats
                .and_then(|v| v.get("info"))
                .and_then(|v| v.get(name))
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
        };
        snapshot.print.current_layer = layer("current_layer");
        snapshot.print.total_layers = layer("total_layer");
        snapshot.print.progress_percent = None;
        snapshot.print.remaining_minutes = None;
        if matches!(snapshot.print.state, PrintState::Printing | PrintState::Paused) {
            let position = data.get("virtual_sdcard").and_then(|v| v.get("file_position")).and_then(Value::as_f64);
            let metadata = data.get("u1_print_metadata");
            let start = metadata.and_then(|v| v.get("gcode_start_byte")).and_then(Value::as_f64);
            let end = metadata.and_then(|v| v.get("gcode_end_byte")).and_then(Value::as_f64);
            if let (Some(position), Some(start), Some(end)) = (position, start, end) {
                if end > start {
                    let progress = ((position - start) / (end - start)).clamp(0.0, 1.0);
                    snapshot.print.progress_percent = Some((progress * 100.0 + 0.5) as u8);
                    if let Some(seconds) = metadata
                        .and_then(|v| v.get("estimated_time"))
                        .and_then(Value::as_f64)
                        .filter(|v| v.is_finite() && *v > 0.0)
                    {
                        let minutes = seconds * (1.0 - progress) / 60.0;
                        snapshot.print.remaining_minutes = Some((minutes + 0.999_999) as u32);
                    }
                }
            }
        }
        let slots_changed = snapshot.slot_groups != previous_snapshot.slot_groups;
        let mut usage_changed = false;
        if let Some((head, e)) = motion {
            let has_filament = data
                .get(format!("filament_motion_sensor e{head}_filament"))
                .and_then(|sensor| sensor.get("filament_detected"))
                .and_then(Value::as_bool)
                .unwrap_or(tracked[head].toolhead);
            recovery[head].record_sample(MotionSample { e, eventtime, has_filament });
        }
        let status_time = eventtime;
        let U1Usage { loads, pending_g, .. } = &mut *usage;
        for (head, gap) in recovery.iter_mut().enumerate() {
            if gap.waiting || !reconciled[head] {
                continue;
            }
            let Some(slot) = snapshot.slot_groups.first_mut().and_then(|group| group.slots.get_mut(head)) else { continue };
            let loaded = tracked[head];
            let load = &mut loads[head];
            let tag = if rfid[head].complete { rfid[head].tag_id.clone() } else { gap.tag.clone() };
            let identity = LoadIdentity::new(slot, tag);
            let deciding = gap.decide;
            let anchor = load.peak_mm.zip(load.peak_time);
            let mut accepted = false;
            let mut gap_rate = None;
            let mut observed = false;
            #[cfg(feature = "u1_consumption_logs")]
            let (mut decision_log, mut counted_mm, mut skipped_peak) = (None, 0.0, false);
            for MotionSample { e, eventtime, has_filament } in [gap.first_sample.take(), gap.later_peak.take()].into_iter().flatten() {
                observed = true;
                let old_peak = load.peak_mm;
                let mut baseline_only = false;
                if gap.decide {
                    let elapsed = eventtime.zip(load.peak_time).map(|(new, old)| new - old);
                    let reason = gap.skip
                        .or_else(|| (!has_filament && !loaded.loaded).then_some("slot empty"))
                        .or_else(|| (!gap.original_load.as_ref().is_some_and(|old| old.same_load(&identity))).then_some("load not matched"))
                        .or_else(|| match (old_peak, elapsed) {
                            (Some(old), Some(seconds)) if seconds.is_finite() && seconds > 0.0 => {
                                if e < old - 100.0 { Some("backward limit") }
                                else if e - old > 13.0 * seconds { Some("forward limit") }
                                else if !has_filament && e > old { Some("filament not in toolhead") }
                                else { None }
                            }
                            _ => Some("no comparable saved reading"),
                        });
                    accepted = reason.is_none();
                    #[cfg(feature = "u1_consumption_logs")]
                    if gap.had_history {
                        decision_log = Some((reason.unwrap_or("matched printer and load"), old_peak, e, elapsed));
                    }
                    if accepted {
                        gap_rate = status_time.and_then(|time| load.print_conversion.as_ref()?.rate_for_gap(data, head, time));
                    } else {
                        load.peak_mm = None;
                        load.peak_time = None;
                        baseline_only = true;
                    }
                    gap.decide = false;
                    gap.original_load = None;
                    usage_changed = true;
                } else if deciding {
                    // The buffered peak must not bypass the plausibility check on the gap.
                    baseline_only = !accepted || !anchor.zip(eventtime).is_some_and(|((old, old_time), time)| {
                        time > old_time && e - old <= 13.0 * (time - old_time)
                    });
                    #[cfg(feature = "u1_consumption_logs")]
                    {
                        skipped_peak = accepted && baseline_only;
                    }
                }
                #[cfg(feature = "u1_consumption_logs")]
                if old_peak.is_none() {
                    debug!("TEMP: U1 {} T{head} starts from E={e:.3} mm", self.number);
                }
                let before = load.peak_mm;
                let rate = if deciding { gap_rate } else { print_rate(data, head) };
                let mm = load.observe(e, !baseline_only && has_filament && (!initial || accepted));
                if load.peak_mm != before {
                    load.peak_time = eventtime;
                    load.print_conversion = eventtime.filter(|_| motion == Some((head, e)))
                        .and_then(|time| PrintConversion::new(data, head, time));
                }
                usage_changed |= old_peak != load.peak_mm;
                if mm > 0.0 {
                    #[cfg(feature = "u1_consumption_logs")]
                    {
                        counted_mm += mm;
                    }
                    let grams = load.count(slot, mm, rate);
                    queue_debit(pending_g, slot, grams);
                    self.usage_display_dirty.set(true);
                }
            }
            #[cfg(feature = "u1_consumption_logs")]
            if let Some((reason, old_peak, e, elapsed)) = decision_log {
                let extra = if skipped_peak { "; buffered peak skipped (forward limit or missing time)" } else { "" };
                debug!("TEMP: U1 {} T{head} reconnect: {reason} (old E={old_peak:?}, first E={e:.3}, elapsed={elapsed:?}); counted {counted_mm:.3} mm{extra}",
                    self.number);
            }
            if observed {
                if loaded.loaded && slot.state != SlotState::Empty {
                    load.identity = Some(identity);
                } else {
                    usage_changed |= load.identity.take().is_some() || load.peak_time.is_some();
                    load.peak_time = None;
                    load.print_conversion = None;
                }
            }
        }
        drop(recovery);
        drop(usage);
        if initial || snapshot != previous_snapshot {
            self.state.replace(snapshot, slots_changed || usage_changed);
            // Print/progress/activity-only changes are visible through polling
            // (for example the web app) and do not need to rebuild slot UI.
            if slots_changed || initial {
                self.usage_display_dirty.set(false);
                let change = if initial { PrinterChange::All } else { PrinterChange::Slots };
                self.notify(PrinterEventKind::SnapshotChanged {
                    change,
                    snapshot: Box::new(self.snapshot()),
                });
            }
        } else if usage_changed {
            self.state.mark_dirty();
        }
        let removed_spool_id = changes.iter()
            .filter(|(_, change)| change.change == MaterialSlotPresenceChangeKind::Removed)
            .find_map(|(_, change)| change.spool_id.clone());
        if !changes.is_empty() {
            // Match the app's existing rule: only a single insertion triggers assignment.
            let mut insertions = changes.iter_mut().filter(|(_, change)| change.change == MaterialSlotPresenceChangeKind::Inserted);
            if let Some((index, change)) = insertions.next() && insertions.next().is_none() {
                let token = SlotLoadToken(self.slot_loads.borrow_mut().begin(*index));
                change.load_token = Some(token);
                rfid[*index].request_assignment();
            }
            let changes = changes.into_iter().map(|(_, change)| change).collect();
            self.notify(PrinterEventKind::MaterialSlotPresenceChanged { changes });
        }
        removed_spool_id
    }
}

/// Read only new motion in this message, never a cached value from the previous head.
fn live_sample(
    data: &Value, fresh_e: Option<f64>, fresh_velocity: Option<f64>, switched: bool, initial: bool,
) -> Option<(usize, f64)> {
    let head = data.pointer("/toolhead/extruder")?.as_str()?;
    let index = EXTRUDERS.iter().position(|name| *name == head)?;
    let moving = fresh_velocity.is_some_and(|v| v.is_finite() && v != 0.0);
    let zero_origin = (initial || switched)
        && data.pointer("/toolhead/position/3").and_then(Value::as_f64) == Some(0.0)
        && fresh_e == Some(0.0);
    if switched && !zero_origin {
        return None;
    }
    let e = fresh_e.or_else(|| {
        // Velocity alone confirms a zero crossing, not a cached nonzero E from the prior head.
        (moving && data.pointer("/motion_report/live_position/3").and_then(Value::as_f64) == Some(0.0)).then_some(0.0)
    })?;
    (e.is_finite() && (e != 0.0 || moving || zero_origin)).then_some((index, e))
}

fn loading_in_progress(action: Option<&str>) -> bool {
    matches!(
        action,
        Some(
            "preload_prepare"
                | "preload_feeding"
                | "load_prepare"
                | "load_homing"
                | "load_picking"
                | "load_heating"
                | "load_feeding"
                | "load_extruding"
                | "load_flushing"
                | "manual_sta_prepare"
                | "manual_sta_homing"
                | "manual_sta_picking"
                | "manual_sta_prepare_finish"
                | "manual_sta_heating"
                | "manual_sta_extruding"
                | "manual_sta_extrude_finish"
                | "manual_sta_flushing"
                | "manual_sta_flush_finish"
        )
    )
}

fn merge(dst: &mut Value, src: Value) {
    match (dst, src) {
        (Value::Object(dst), Value::Object(src)) => {
            for (key, value) in src {
                merge(dst.entry(key).or_insert(Value::Null), value);
            }
        }
        (dst, src) => *dst = src,
    }
}

fn request_print_metadata(current: &mut Value, requested: &mut Option<String>, commands: &U1CommandChannel) {
    let stats = current.get("print_stats");
    let active = matches!(stats.and_then(|v| v.get("state")).and_then(Value::as_str), Some("printing" | "paused"));
    let filename = stats
        .and_then(|v| v.get("filename"))
        .and_then(Value::as_str)
        .filter(|name| active && !name.is_empty())
        .map(ToString::to_string);
    if *requested != filename {
        if let Some(object) = current.as_object_mut() {
            object.remove("u1_print_metadata");
        }
        *requested = None;
        if let Some(filename) = filename {
            let request = json!({"jsonrpc":"2.0", "id":4, "method":"server.files.metadata", "params":{"filename":filename}}).to_string();
            if commands.try_send(Box::new(request)).is_ok() {
                *requested = Some(filename);
            }
        }
    }
}

/// Reconcile occupied slots without staging or synthesizing load events. Usage
/// recovery stays blocked until the lookup and any assignment have finished.
fn reconcile_connect_tags(
    runtime: &U1Runtime, commands: &U1CommandChannel, current: &Value, rfid: &[RfidLoad; 4], generations: &[u64; 4], pending: &mut [bool; 4],
) {
    for (index, read) in rfid.iter().enumerate() {
        if !pending[index] {
            continue;
        }
        if read.generation != generations[index] {
            pending[index] = false;
            let gap = &mut runtime.recovery.borrow_mut()[index];
            gap.waiting = false;
            gap.clear_samples();
            gap.skip = Some("load changed during reconciliation");
            continue;
        }
        let key = format!("extruder{index}");
        let feeder = current.get("filament_feed left").and_then(|v| v.get(&key))
            .or_else(|| current.get("filament_feed right").and_then(|v| v.get(&key)));
        let inlet = feeder.and_then(|v| v.get("filament_detected")).and_then(Value::as_bool);
        let sensor = current.get(format!("filament_motion_sensor e{index}_filament"))
            .and_then(|v| v.get("filament_detected")).and_then(Value::as_bool);
        if inlet == Some(false) && sensor == Some(false) {
            pending[index] = false;
            runtime.recovery.borrow_mut()[index].waiting = false;
            continue;
        }
        let detector = current.get("filament_detect");
        let state = detector.and_then(|v| v.get("state")).and_then(|v| v.get(index)).and_then(Value::as_u64);
        let ready = state.is_none() || state == Some(0);
        if (inlet == Some(true) || sensor == Some(true)) && ready {
            let tag_id = card_uid(detector.and_then(|v| v.get("info")).and_then(|v| v.get(index)));
            {
                let mut recovery = runtime.recovery.borrow_mut();
                let gap = &mut recovery[index];
                gap.tag = tag_id.clone();
                let mut usage = runtime.usage.borrow_mut();
                let load = &mut usage.loads[index];
                let mut replaced = None;
                runtime.state.update(false, |snapshot| {
                    if let Some(slot) = snapshot.slot_groups.first_mut().and_then(|group| group.slots.get_mut(index))
                        && let Some(old) = gap.original_load.as_ref()
                    {
                        replaced = load.reset_if_replaced(slot, old, tag_id.as_deref());
                    }
                });
                if replaced.is_some() {
                    gap.skip = replaced;
                    runtime.state.mark_dirty();
                    runtime.usage_display_dirty.set(true);
                }
            }
            pending[index] = false;
            if let Some(spool_id) = tag_id.as_deref().and_then(|tag| runtime.store.get_spool_id_by_tag_id(tag)) {
                runtime.assign_linked_spool(commands, index, spool_id, Some(read.generation));
            } else {
                runtime.finish_reconciliation(index, read.generation, None);
            }
        }
    }
}

pub(super) async fn snapmaker_u1_messages_task(runtime: Rc<U1Runtime>, channel: Rc<U1Channel>, commands: Rc<U1CommandChannel>) {
    let mut current = Value::Object(Map::new());
    let mut initialized = false;
    let mut last_eventtime = None;
    let mut armed = [false; 4];
    let mut previous_actions = [None, None, None, None];
    let mut previous_operations = [None, None, None, None];
    let mut rfid: [RfidLoad; 4] = core::array::from_fn(|_| RfidLoad::default());
    let mut rfid_info: [Option<Value>; 4] = core::array::from_fn(|_| None);
    let mut tracked = [U1SlotLoaded::default(); 4];
    let mut reconciled = [false; 4];
    let mut connect_tags_pending = [false; 4];
    let mut connect_tag_generations = [0; 4];
    let mut requested_metadata = None;
    let mut display_tick = Ticker::every(Duration::from_secs(3));
    #[cfg(feature = "u1_consumption_logs")]
    let mut waiting_for_switch_sample = false;
    loop {
        let message = match select(channel.receive(), display_tick.next()).await {
            Either::First(message) => message,
            Either::Second(()) => {
                if initialized && runtime.recovery.borrow().iter().any(|gap| !gap.waiting && gap.first_sample.is_some()) {
                    runtime.apply(&current, false, None, last_eventtime, &mut armed, &mut previous_actions, &mut previous_operations, &mut rfid, &mut rfid_info, &mut tracked, &mut reconciled);
                }
                if runtime.usage_display_dirty.replace(false) {
                    let snapshot = runtime.snapshot();
                    #[cfg(feature = "u1_consumption_logs")]
                    if let Some(group) = snapshot.slot_groups.first() {
                        let usage = runtime.usage.borrow();
                        for (head, (slot, load)) in group.slots.iter().zip(&usage.loads).enumerate() {
                            if let Some((source, rate)) = load.last_conversion {
                                debug!("TEMP: U1 {} T{head} usage {:.3} g (PLA estimate {:.3} g), spool {:?}, latest conversion {source} at {:.3} g/m",
                                    runtime.number, slot.consumed_since_load_g, slot.estimated_unconverted_g, slot.spool_id, rate * 1000.0);
                            }
                        }
                    }
                    runtime.notify(PrinterEventKind::SnapshotChanged {
                        change: PrinterChange::Slots,
                        snapshot: Box::new(snapshot),
                    });
                }
                continue;
            }
        };
        match message {
            U1Message::DiscoveredName(name) => {
                // Only the live status name changes; the Console's selector label is independent.
                runtime.state.update(false, |snapshot| snapshot.name = name);
            }
            reset @ (U1Message::Reset | U1Message::KlipperReset) => {
                #[cfg(feature = "u1_consumption_logs")]
                {
                    if initialized {
                        debug!("TEMP: U1 {} disconnected; preserving saved usage", runtime.number);
                    }
                    waiting_for_switch_sample = false;
                }
                runtime.set_connected(false);
                current = Value::Object(Map::new());
                if matches!(reset, U1Message::KlipperReset) {
                    #[cfg(feature = "u1_consumption_logs")]
                    debug!("TEMP: U1 {} observed Klipper restart/disconnect; invalidating saved session", runtime.number);
                    runtime.usage.borrow_mut().session = None;
                    runtime.state.mark_dirty();
                }
                *runtime.recovery.borrow_mut() = Default::default();
                initialized = false;
                last_eventtime = None;
                requested_metadata = None;
                connect_tags_pending.fill(false);
                reconciled.fill(false);
                runtime.slot_loads.borrow_mut().reset();
                for read in &mut rfid {
                    read.reset();
                }
            }
            U1Message::Initial(status, eventtime, session) => {
                current = status;
                initialized = true;
                last_eventtime = eventtime;
                {
                    let mut usage = runtime.usage.borrow_mut();
                    let skip = match usage.session.zip(session) {
                        Some((old, new)) => old.discontinuity(new),
                        None => Some("printer session unavailable"),
                    };
                    usage.session = session;
                    *runtime.recovery.borrow_mut() = core::array::from_fn(|head| {
                        let load = &mut usage.loads[head];
                        #[cfg(feature = "u1_consumption_logs")]
                        let had_history = load.peak_mm.is_some();
                        if skip.is_some() {
                            load.peak_mm = None;
                            load.peak_time = None;
                        }
                        RecoverySlot {
                            generation: rfid[head].generation,
                            waiting: true,
                            decide: true,
                            original_load: load.identity.clone(),
                            #[cfg(feature = "u1_consumption_logs")]
                            had_history,
                            skip,
                            ..Default::default()
                        }
                    });
                    runtime.state.mark_dirty();
                }
                request_print_metadata(&mut current, &mut requested_metadata, &commands);
                let motion = live_sample(
                    &current,
                    current.pointer("/motion_report/live_position/3").and_then(Value::as_f64),
                    current.pointer("/motion_report/live_extruder_velocity").and_then(Value::as_f64),
                    false, true,
                );
                runtime.apply(&current, true, motion, eventtime, &mut armed, &mut previous_actions, &mut previous_operations, &mut rfid, &mut rfid_info, &mut tracked, &mut reconciled);
                runtime.set_connected(true);
                connect_tags_pending.fill(true);
                for (generation, read) in connect_tag_generations.iter_mut().zip(&rfid) {
                    *generation = read.generation;
                }
                reconcile_connect_tags(&runtime, &commands, &current, &rfid, &connect_tag_generations, &mut connect_tags_pending);
            }
            U1Message::Update(status, eventtime) => {
                if initialized {
                    if eventtime.zip(last_eventtime).is_some_and(|(new, old)| new < old) {
                        continue;
                    }
                    last_eventtime = eventtime.or(last_eventtime);
                    let rfid_settings: [_; 4] = core::array::from_fn(|index| {
                        if connect_tags_pending[index] {
                            return None;
                        }
                        RfidSettingsApplied::from_update(&current, &status, index, EXTRUDERS[index])
                    });
                    let switched = status.pointer("/toolhead/extruder").is_some_and(|head| current.pointer("/toolhead/extruder") != Some(head));
                    let fresh_e = status.pointer("/motion_report/live_position/3").and_then(Value::as_f64);
                    let fresh_velocity = status.pointer("/motion_report/live_extruder_velocity").and_then(Value::as_f64);
                    #[cfg(feature = "u1_consumption_logs")]
                    if switched {
                        debug!("TEMP: U1 {} tool switch {:?} -> {:?}; reported live E={fresh_e:?}, velocity={fresh_velocity:?}",
                            runtime.number, current.pointer("/toolhead/extruder").and_then(Value::as_str), status.pointer("/toolhead/extruder").and_then(Value::as_str));
                        waiting_for_switch_sample = true;
                    }
                    merge(&mut current, status);
                    request_print_metadata(&mut current, &mut requested_metadata, &commands);
                    let motion = live_sample(&current, fresh_e, fresh_velocity, switched, false);
                    #[cfg(feature = "u1_consumption_logs")]
                    if waiting_for_switch_sample && let Some((head, e)) = motion {
                        debug!("TEMP: U1 {} T{head} first accepted E after switch: {e:.3} mm", runtime.number);
                        waiting_for_switch_sample = false;
                    }
                    let removed_spool_id = runtime.apply(&current, false, motion, eventtime, &mut armed, &mut previous_actions, &mut previous_operations, &mut rfid, &mut rfid_info, &mut tracked, &mut reconciled);
                    reconcile_connect_tags(&runtime, &commands, &current, &rfid, &connect_tag_generations, &mut connect_tags_pending);
                    for (index, applied) in rfid_settings.into_iter().enumerate() {
                        if let Some(applied) = applied {
                            runtime.restore_rfid_settings(&commands, index, applied.previous_k);
                        }
                    }
                    for (index, read) in rfid.iter_mut().enumerate() {
                        let token = runtime.slot_loads.borrow().current(index);
                        if let Some(token) = token
                            && let Some(assignment) = read.take_assignment(|tag| runtime.store.get_spool_id_by_tag_id(tag))
                        {
                            match assignment {
                                LoadAssignment::Linked(spool_id) => runtime.assign_linked_spool(&commands, index, spool_id, None),
                                LoadAssignment::Staging => runtime.notify(PrinterEventKind::SlotStagingRequested {
                                    slot_id: U1Runtime::slot_id(index),
                                    token: SlotLoadToken(token),
                                    removed_spool_id: removed_spool_id.clone(),
                                }),
                            }
                        }
                    }
                }
            }
            U1Message::Metadata(metadata) => {
                if initialized && requested_metadata.is_some() && metadata.get("filename").and_then(Value::as_str) == requested_metadata.as_deref() {
                    if let Some(object) = current.as_object_mut() {
                        object.insert("u1_print_metadata".into(), metadata);
                    }
                    runtime.apply(&current, false, None, None, &mut armed, &mut previous_actions, &mut previous_operations, &mut rfid, &mut rfid_info, &mut tracked, &mut reconciled);
                }
            }
        }
    }
}
