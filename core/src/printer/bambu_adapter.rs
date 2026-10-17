use alloc::{
    boxed::Box,
    format,
    rc::{Rc, Weak},
    string::{String, ToString},
    vec::Vec,
};
use core::cell::RefCell;
use framework::{error, info};
use hashbrown::HashMap;
use serde_json::Value;
use shared::gcode_analysis_task::{
    Fetch3mf, FilamentUsage, GcodeAnalysisPool, GcodeAnalysisRequest, GcodeAnalyzerObserver,
};

use crate::app_config::BambuPrinterConfig;
use crate::bambu::{
    BambuFilaSwitchPos, BambuPrinter, BambuPrinterObserver, SpoolId,
    bambu_api::{GcodeState, PrintCommand as BambuPrintCommand},
    bambu_print::PrintProject,
    driver_specific::{
        BambuAddPressureAdvance, BambuAmsType, BambuDriverCommand, BambuDriverQuery, BambuDriverQueryResult, BambuPressureAdvanceEntry,
        BambuSlotGroupInfo,
    },
    filament::Filament as BambuFilament,
    printer_state::BambuPersistentDirtyState,
    tray::{AMS_3H_TRAY_COUNT, AMS_3H_TRAY_START, AMS_3P_TRAY_COUNT, AMS_3P_TRAY_START, MAX_AMS_TRAYS, Tray, TrayBits, TrayState as BambuTrayState, canonical_tray_id},
};
use crate::store::Store;

const AMS_ID_32_DEFAULT_TRAY_COUNT: usize = AMS_3H_TRAY_COUNT;

use super::{
    DriverSpecificCommand, DriverSpecificQuery, DriverSpecificQueryResult, FilamentTemps, MaterialSlotPresenceChange, MaterialSlotPresenceChangeKind,
    MaterialSlotSnapshot, PrintControlCommand, PrintSnapshot, PrintState, PrinterCapabilities, PrinterChange, PrinterCommand, PrinterDriver,
    PrinterDriverKind, PrinterError, PrinterEvent, PrinterEventKind, PrinterFilament, PrinterFilamentInfo, PrinterId, PrinterObserver,
    PrinterPersistentStateLoadError, PrinterResult, PrinterRuntimePersistenceFuture, PrinterRuntimePersistenceRequestKind, PrinterSnapshot,
    PrinterSnapshotState, PrinterSnapshotStateInner, SlotAssignMode, SlotGroupDisplayGroup, SlotGroupDriverInfo, SlotGroupKind, SlotGroupSnapshot,
    SlotId, SlotState, slot_in_snapshot_mut,
};

type PrinterObserverList = Rc<RefCell<Vec<Weak<RefCell<dyn PrinterObserver>>>>>;

pub struct BambuPrinterDriver {
    id: PrinterId,
    printer: Rc<RefCell<BambuPrinter>>,
    // Partial generic slot state, not a full Bambu snapshot cache.
    // Trust only spool_id, consumption counters, and used_in_print here; live data comes from BambuPrinter.
    snapshot_state: PrinterSnapshotState,
    observers: PrinterObserverList,
    // Keeps the Bambu event bridge alive; BambuPrinter stores only weak observer refs.
    bridge_observer: Option<Rc<RefCell<dyn BambuPrinterObserver>>>,
    // Dirty flags saved while private state is being written; restored if the write fails.
    pending_dirty_state: Option<BambuPersistentDirtyState>,
    gcode_analysis_pool: Rc<GcodeAnalysisPool<{ crate::settings::MAX_NUM_PRINTERS }>>,
}

// Translates BambuPrinter callbacks into generic printer events and runtime tasks.
struct BambuPrinterEventBridge {
    printer_id: PrinterId,
    printer_number: usize,
    printer: Rc<RefCell<BambuPrinter>>,
    framework: Rc<RefCell<framework::framework::Framework>>,
    // Same partial generic slot-state handle, updated by Bambu callbacks for app-tracked fields.
    snapshot_state: PrinterSnapshotState,
    observers: PrinterObserverList,
    gcode_analysis_pool: Rc<GcodeAnalysisPool<{ crate::settings::MAX_NUM_PRINTERS }>>,
    // Weak self-reference used by analysis jobs to report results without keeping this bridge alive.
    gcode_analysis_observer: Option<Weak<RefCell<dyn GcodeAnalyzerObserver>>>,
    next_gcode_job_number: i32,
}

impl BambuPrinterDriver {
    pub fn new(printer: Rc<RefCell<BambuPrinter>>, gcode_analysis_pool: Rc<GcodeAnalysisPool<{ crate::settings::MAX_NUM_PRINTERS }>>) -> Self {
        let mut printer_borrow = printer.borrow_mut();
        let id = BambuPrinterConfig::printer_id_for_serial(&printer_borrow.printer_serial);
        let snapshot_state = Rc::new(PrinterSnapshotStateInner::new(Self::raw_snapshot_from_printer(&printer_borrow)));
        printer_borrow.set_snapshot_state(snapshot_state.clone());
        drop(printer_borrow);
        Self {
            id,
            printer,
            snapshot_state,
            observers: Rc::new(RefCell::new(Vec::new())),
            bridge_observer: None,
            pending_dirty_state: None,
            gcode_analysis_pool,
        }
    }

    pub fn printer(&self) -> Rc<RefCell<BambuPrinter>> {
        self.printer.clone()
    }

    pub fn snapshot_from_printer(printer: &BambuPrinter) -> PrinterSnapshot {
        if let Some(snapshot_state) = printer.snapshot_state() {
            return Self::sync_snapshot_state_from_printer(printer, &snapshot_state);
        }

        Self::raw_snapshot_from_printer(printer)
    }

    // Builds from BambuPrinter only. App-tracked fields like spool_id and consumption stay empty/zero here.
    fn raw_snapshot_from_printer(printer: &BambuPrinter) -> PrinterSnapshot {
        let slot_groups_known = Self::slot_groups_known_from_printer(printer);
        let slot_groups = if slot_groups_known {
            Self::slot_groups_from_printer(printer)
        } else {
            Vec::new()
        };
        let slot_group_display_groups = if slot_groups_known {
            Self::slot_group_display_groups_from_printer(printer, &slot_groups)
        } else {
            Vec::new()
        };
        PrinterSnapshot {
            id: BambuPrinterConfig::printer_id_for_serial(&printer.printer_serial),
            kind: PrinterDriverKind::Bambu,
            native_id: printer.printer_serial.clone(),
            name: printer.printer_name().clone(),
            connected: printer.printer_connectivity_ok.unwrap_or_default(),
            num_extruders: printer.num_extruders(),
            display_layout: Self::display_layout(printer),
            slot_groups_known,
            print_error_code: printer.print_error,
            system_error_codes: printer
                .hms
                .as_ref()
                .map(|errors| errors.iter().map(|error| (error.attr.unwrap_or(0), error.code.unwrap_or(0))).collect())
                .unwrap_or_default(),
            slot_groups,
            slot_group_display_groups,
            printer_activity: None,
            print: Self::print_from_printer(printer),
        }
    }

    fn display_layout(printer: &BambuPrinter) -> super::PrinterDisplayLayout {
        match printer.model() {
            crate::bambu::PrinterModel::H3C => super::PrinterDisplayLayout::BambuToolchanger {
                main_group_id: "bambu:group:13".into(),
                slot_count: AMS_3H_TRAY_COUNT,
            },
            crate::bambu::PrinterModel::P3C => super::PrinterDisplayLayout::BambuToolchanger {
                main_group_id: "bambu:group:14".into(),
                slot_count: AMS_3P_TRAY_COUNT,
            },
            _ => super::PrinterDisplayLayout::Standard,
        }
    }

    // Builds from BambuPrinter, fills app-tracked slot fields from snapshot_state, then stores that result back.
    fn sync_snapshot_state_from_printer(printer: &BambuPrinter, snapshot_state: &PrinterSnapshotState) -> PrinterSnapshot {
        let state_snapshot = snapshot_state.clone_snapshot();
        let mut snapshot = Self::raw_snapshot_from_printer(printer);
        if !snapshot.slot_groups_known && state_snapshot.slot_groups_known && !state_snapshot.slot_groups.is_empty() {
            snapshot.slot_groups_known = true;
            snapshot.slot_groups = state_snapshot.slot_groups.clone();
            snapshot.slot_group_display_groups = state_snapshot.slot_group_display_groups.clone();
            if matches!(printer.model(), crate::bambu::PrinterModel::H3C | crate::bambu::PrinterModel::P3C) {
                snapshot.slot_groups.retain(|group| group.kind != SlotGroupKind::External);
                let slot_groups = &snapshot.slot_groups;
                for display_group in &mut snapshot.slot_group_display_groups {
                    display_group.slot_group_ids.retain(|id| slot_groups.iter().any(|group| group.id == *id));
                }
            }
        } else {
            Self::overlay_generic_fields_from_state(&mut snapshot, &state_snapshot);
            if printer.model() == crate::bambu::PrinterModel::P3C
                && let Some(group) = snapshot.slot_groups.iter_mut().find(|group| group.native_id.as_deref() == Some("33"))
            {
                // Use the same InTool/Loaded rule as H3C, but don't wait for tray_read_done_bits.
                // With no filament in a PrintTool, use the local spool assignment because
                // AMS 3P's tray_exist_bits don't reliably report spool presence.
                for slot in &mut group.slots {
                    let Ok(tray_id) = Self::tray_id_from_slot_id(&slot.id) else {
                        continue;
                    };
                    slot.state = match printer.get_tray_detailed_ready_state(tray_id) {
                        BambuTrayState::Loaded => SlotState::Loaded,
                        BambuTrayState::InTool => SlotState::InTool,
                        _ if slot.spool_id.is_some() => SlotState::Ready,
                        _ => SlotState::Empty,
                    };
                }
            }
        }
        snapshot_state.replace(snapshot.clone(), false);
        snapshot
    }

    fn slot_groups_known_from_printer(printer: &BambuPrinter) -> bool {
        if printer.ams_exist_bits().is_none() {
            return false;
        }

        match printer.model_series() {
            crate::bambu::PrinterModelSeries::H2 | crate::bambu::PrinterModelSeries::X2 => printer.extruder_state().is_some(),
            _ => true,
        }
    }

    // Copies app-tracked fields: spool IDs, consumption counters, and used_in_print.
    // Do not copy live Bambu data like material, connection, or print status; it may be stale.
    fn overlay_generic_fields_from_state(snapshot: &mut PrinterSnapshot, state: &PrinterSnapshot) {
        for slot in snapshot.slot_groups.iter_mut().flat_map(|group| group.slots.iter_mut()) {
            let Some(state_slot) = state
                .slot_groups
                .iter()
                .flat_map(|group| group.slots.iter())
                .find(|state_slot| state_slot.id == slot.id)
            else {
                continue;
            };
            slot.spool_id = state_slot.spool_id.clone();
            slot.previous_spool_id = state_slot.previous_spool_id.clone();
            slot.consumed_since_load_g = state_slot.consumed_since_load_g;
            slot.consumed_since_load_saved_g = state_slot.consumed_since_load_saved_g;
            slot.consumed_since_weight_g = state_slot.consumed_since_weight_g;
            slot.used_in_print = state_slot.used_in_print;
        }
    }

    pub fn dispatch_to_printer(printer: &mut BambuPrinter, command: PrinterCommand) -> PrinterResult<()> {
        match command {
            PrinterCommand::Refresh => {
                printer.request_full_update_sync();
                Ok(())
            }
            PrinterCommand::PrintControl(command) => {
                printer.request_printer_command_sync(match command {
                    PrintControlCommand::Pause => BambuPrintCommand::Pause,
                    PrintControlCommand::Resume => BambuPrintCommand::Resume,
                    PrintControlCommand::Stop => BambuPrintCommand::Stop,
                });
                Ok(())
            }
            PrinterCommand::AssignMaterialToSlot { slot_id, spool, temps, mode } => {
                let tray_id = Self::tray_id_from_slot_id(&slot_id)?;
                match mode {
                    SlotAssignMode::SpoolIdOnly => {
                        printer.set_tray_spool_rec(tray_id as usize, &spool.spool_rec);
                        Ok(())
                    }
                    SlotAssignMode::WritePrinterMaterial => printer
                        .set_tray_filament(
                            tray_id,
                            &spool,
                            temps.nozzle_min_c.unwrap_or_default(),
                            temps.nozzle_max_c.unwrap_or_default(),
                        )
                        .map_err(PrinterError::DriverError),
                }
            }
            PrinterCommand::ClearSlot { slot_id } => {
                let tray_id = Self::tray_id_from_slot_id(&slot_id)?;
                printer.reset_tray(tray_id);
                printer.clear_snapshot_slot_consumption(tray_id as usize);
                Ok(())
            }
            PrinterCommand::UnassignSpoolFromSlot { slot_id } => {
                let tray_id = Self::tray_id_from_slot_id(&slot_id)?;
                printer.unassign_snapshot_slot_spool(tray_id as usize);
                Ok(())
            }
            PrinterCommand::DriverSpecific(command) => Self::dispatch_driver_specific(printer, command),
        }
    }

    // Handles Bambu-only commands behind the generic command enum.
    fn dispatch_driver_specific(printer: &mut BambuPrinter, command: DriverSpecificCommand) -> PrinterResult<()> {
        #[allow(unreachable_patterns)] // Only Bambu currently needs a driver-specific command.
        match command {
            DriverSpecificCommand::Bambu(BambuDriverCommand::AddPressureAdvance(command)) => Self::add_pressure_advance(printer, &command),
            _ => Err(PrinterError::UnsupportedCommand("Command not supported by Bambu".into())),
        }
    }

    fn add_pressure_advance(printer: &mut BambuPrinter, command: &BambuAddPressureAdvance) -> PrinterResult<()> {
        printer.add_calibration_to_printer(
            command.extruder,
            &command.diameter,
            &command.nozzle_id,
            &command.filament_id,
            &command.setting_id,
            &command.k_value,
            &command.name,
        );
        Ok(())
    }

    fn pressure_advance_entries(&self, filament_id: &str) -> Vec<BambuPressureAdvanceEntry> {
        self.printer
            .borrow()
            .calibrations
            .iter()
            .filter(|calibration| calibration.filament_id == filament_id)
            .map(|calibration| BambuPressureAdvanceEntry {
                extruder: calibration.extruder,
                diameter: calibration.diameter.clone(),
                nozzle_id: calibration.nozzle_id.clone(),
                name: calibration.name.clone(),
                k_value: calibration.k_value.clone(),
                cali_idx: calibration.cali_idx,
                setting_id: calibration.setting_id.clone(),
            })
            .collect()
    }

    fn capabilities_from_printer(printer: &BambuPrinter) -> PrinterCapabilities {
        PrinterCapabilities {
            material_slot_assign: true,
            material_slot_set_spool_id: true,
            material_slot_clear: true,
            material_slot_unassign_spool: true,
            print_status_read: true,
            print_control: true,
            consumption_tracking: printer.track_print_consume,
        }
    }

    fn slot_groups_from_printer(printer: &BambuPrinter) -> Vec<SlotGroupSnapshot> {
        let mut groups = Vec::new();

        if let Some(ams_exist_bits) = *printer.ams_exist_bits() {
            for ams_index in Self::ams_list(ams_exist_bits) {
                let ams_info = printer.ams_info.get(ams_index as usize);
                let mut slots = Vec::new();
                let (slots_offset, num_slots) = if ams_index <= 3 {
                    (ams_index as usize * 4, 4)
                } else if ams_index == 12 {
                    (24, 4)
                } else if ams_index == 13 {
                    let count = match ams_info.map(|info| &info.ams_type) {
                        Some(BambuAmsType::Ams3h) => AMS_3H_TRAY_COUNT,
                        // Future AMS ID 32 types may have a different number of trays.
                        _ => AMS_ID_32_DEFAULT_TRAY_COUNT,
                    };
                    (AMS_3H_TRAY_START, count)
                } else if ams_index == 14 {
                    (AMS_3P_TRAY_START, AMS_3P_TRAY_COUNT)
                } else {
                    (16 + (ams_index - 4) as usize, 1)
                };

                for tray_id in slots_offset..slots_offset + num_slots {
                    if let Some(tray) = printer.ams_trays().get(tray_id) {
                        slots.push(Self::slot_from_tray(printer, tray_id as i32, tray));
                    }
                }

                groups.push(SlotGroupSnapshot {
                    id: format!("bambu:group:{ams_index}"),
                    native_id: Some(Self::slot_group_native_id_from_ams_index(ams_index)),
                    name: printer.ams_name(ams_index as usize),
                    short_name: printer.ams_name(ams_index as usize),
                    kind: SlotGroupKind::Mms,
                    driver_info: SlotGroupDriverInfo::Bambu(BambuSlotGroupInfo {
                        ams_type: ams_info.map(|info| info.ams_type.clone()).unwrap_or_default(),
                        bound_extruders: ams_info.map(|info| info.bound_extruders.clone()).unwrap_or_default(),
                    }),
                    temperature_c: ams_info.and_then(|info| info.temp),
                    humidity_percent: ams_info.and_then(|info| info.humidity),
                    slots,
                });
            }
        }

        // Per-tool external slots are ignored for now.
        // Maybe should be supported somehow through the base slots since external is considered possible for every tool, not per extruder
        if !matches!(printer.model(), crate::bambu::PrinterModel::H3C | crate::bambu::PrinterModel::P3C) {
            groups.push(Self::external_group(printer, 255, 0));
            if printer.num_extruders() == 2 {
                groups.push(Self::external_group(printer, 254, 1));
            }
        }

        groups
    }

    fn external_group(printer: &BambuPrinter, tray_id: i32, extruder: u32) -> SlotGroupSnapshot {
        SlotGroupSnapshot {
            id: format!("bambu:external:{tray_id}"),
            native_id: Some(tray_id.to_string()),
            name: Self::external_group_name(printer, extruder),
            short_name: Self::external_group_short_name(printer, extruder),
            kind: SlotGroupKind::External,
            driver_info: SlotGroupDriverInfo::Bambu(BambuSlotGroupInfo {
                ams_type: BambuAmsType::ExternalSpool,
                bound_extruders: alloc::vec![extruder],
            }),
            temperature_c: None,
            humidity_percent: None,
            slots: alloc::vec![Self::slot_from_tray(printer, tray_id, printer.get_any_tray(tray_id as usize))],
        }
    }

    fn external_group_name(printer: &BambuPrinter, extruder: u32) -> String {
        if printer.num_extruders() == 1 {
            "External".into()
        } else if extruder == 1 {
            "Ext Left".into()
        } else {
            "Ext Right".into()
        }
    }

    fn external_group_short_name(printer: &BambuPrinter, extruder: u32) -> String {
        if printer.num_extruders() == 1 {
            "Ext".into()
        } else if extruder == 1 {
            "Ext L".into()
        } else {
            "Ext R".into()
        }
    }

    fn slot_group_display_groups_from_printer(printer: &BambuPrinter, groups: &[SlotGroupSnapshot]) -> Vec<SlotGroupDisplayGroup> {
        if printer.fila_switch_installed() {
            let (left, right) = Self::bambu_group_ids_by_panel(printer, groups, true);
            return alloc::vec![
                SlotGroupDisplayGroup {
                    id: "bambu:display:filament-inlet-a".into(),
                    name: "Filament Inlet A".into(),
                    short_name: "Inlet A".into(),
                    slot_group_ids: left,
                },
                SlotGroupDisplayGroup {
                    id: "bambu:display:filament-inlet-b".into(),
                    name: "Filament Inlet B".into(),
                    short_name: "Inlet B".into(),
                    slot_group_ids: right,
                },
            ];
        }

        if printer.num_extruders() != 2 {
            return Vec::new();
        }

        let (left, right) = Self::bambu_group_ids_by_panel(printer, groups, false);
        alloc::vec![
            SlotGroupDisplayGroup {
                id: "bambu:display:left-extruder".into(),
                name: "Left Extruder".into(),
                short_name: "Left".into(),
                slot_group_ids: left,
            },
            SlotGroupDisplayGroup {
                id: "bambu:display:right-extruder".into(),
                name: "Right Extruder".into(),
                short_name: "Right".into(),
                slot_group_ids: right,
            },
        ]
    }

    fn bambu_group_ids_by_panel(printer: &BambuPrinter, groups: &[SlotGroupSnapshot], fts_layout: bool) -> (Vec<String>, Vec<String>) {
        let mut left = Vec::new();
        let mut right = Vec::new();

        for group in groups {
            let left_panel = if fts_layout {
                Self::group_is_left_fts_panel(printer, group)
            } else {
                Self::group_is_left_extruder_panel(group)
            };
            if left_panel {
                left.push(group.id.clone());
            } else {
                right.push(group.id.clone());
            }
        }

        (left, right)
    }

    fn group_is_left_fts_panel(printer: &BambuPrinter, group: &SlotGroupSnapshot) -> bool {
        if group.id == "bambu:external:254" {
            return true;
        }
        if group.id == "bambu:external:255" {
            return false;
        }

        Self::ams_index_from_group(group)
            .and_then(|ams_index| printer.ams_info.get(ams_index))
            .and_then(|info| info.bound_switcher_pos)
            == Some(BambuFilaSwitchPos::InA)
    }

    fn group_is_left_extruder_panel(group: &SlotGroupSnapshot) -> bool {
        if group.id == "bambu:external:254" {
            return true;
        }
        if group.id == "bambu:external:255" {
            return false;
        }

        match &group.driver_info {
            SlotGroupDriverInfo::Bambu(info) => info.bound_extruders.as_slice() == [1],
            SlotGroupDriverInfo::None => false,
        }
    }

    fn ams_index_from_group(group: &SlotGroupSnapshot) -> Option<usize> {
        group.id.strip_prefix("bambu:group:")?.parse().ok()
    }

    fn slot_from_tray(printer: &BambuPrinter, tray_id: i32, tray: &Tray) -> MaterialSlotSnapshot {
        let (pressure_advance_value, pressure_advance_meta) = Self::pressure_advance_from_tray(printer, tray_id, tray);
        MaterialSlotSnapshot {
            id: Self::slot_id_from_tray_id(tray_id),
            native_id: Some(Self::slot_native_id_from_tray_id(tray_id)),
            display_name: printer.full_slot_description(tray_id),
            short_name: Self::slot_short_name_from_tray_id(tray_id),
            state: Self::slot_state_from_bambu(tray.state),
            filament: Self::filament_from_bambu(&tray.filament),
            spool_id: None,
            previous_spool_id: None,
            consumed_since_load_g: 0.0,
            consumed_since_load_saved_g: 0.0,
            consumed_since_weight_g: 0.0,
            estimated_unconverted_g: 0.0,
            used_in_print: false,
            pressure_advance_value,
            pressure_advance_meta,
        }
    }

    fn slot_short_name_from_tray_id(tray_id: i32) -> String {
        match tray_id {
            255 => "Ext R".to_string(),
            254 => "Ext L".to_string(),
            0..=15 => {
                let ams_letter = (b'A' + (tray_id / 4) as u8) as char;
                format!("{ams_letter}{}", tray_id % 4 + 1)
            }
            16..=23 => format!("HT-{}", tray_id - 15),
            24..=27 => format!("Lite-{}", tray_id - 23),
            28..=36 => format!("3H-{}", tray_id - 27),
            37..=43 => format!("3P-{}", tray_id - 36),
            _ => tray_id.to_string(),
        }
    }

    fn pressure_advance_from_tray(printer: &BambuPrinter, tray_id: i32, tray: &Tray) -> (String, String) {
        let value = printer.get_tray_resolved_k_value(tray, tray_id);
        let meta = Self::pressure_advance_meta_from_tray(printer, tray_id, tray).unwrap_or_default();
        (value, meta)
    }

    fn pressure_advance_meta_from_tray(printer: &BambuPrinter, tray_id: i32, tray: &Tray) -> Option<String> {
        let cali_idx = tray.cali_idx?;
        if cali_idx == -1 || cali_idx == 0 {
            return None;
        }
        let extruder = printer.get_extruder_for_tray(tray_id).ok()?;
        let nozzle_diameter = extruder.diameter.as_deref()?;
        let nozzle_type = extruder.nozzle_type_code()?;

        printer
            .calibrations
            .iter()
            .find(|calibration| {
                calibration.extruder == extruder.id as i32
                    && calibration.diameter == nozzle_diameter
                    && calibration.nozzle_type_code() == nozzle_type
                    && calibration.cali_idx == cali_idx
            })
            .map(|calibration| calibration.name.clone())
    }

    fn print_from_printer(printer: &BambuPrinter) -> PrintSnapshot {
        PrintSnapshot {
            state: Self::print_state_from_bambu(printer.gcode_state),
            job_name: printer.subtask_name.clone(),
            progress_percent: match printer.gcode_state {
                GcodeState::PREPARE => Self::percent(printer.gcode_file_prepare_percent),
                GcodeState::RUNNING | GcodeState::PAUSE => Self::percent(printer.mc_percent),
                _ => None,
            },
            remaining_minutes: Self::non_negative_u32(printer.mc_remaining_time),
            current_layer: Self::non_negative_u32(printer.layer_num),
            total_layers: Self::non_negative_u32(printer.total_layer_num),
            stage_code: printer.stg_cur,
        }
    }

    fn ams_list(mut ams_exist_bits: u32) -> Vec<i32> {
        let mut ams_ids = Vec::new();
        for ams_id in 0..=14 {
            if ams_exist_bits & 1 != 0 {
                ams_ids.push(ams_id);
            }
            ams_exist_bits >>= 1;
        }
        ams_ids
    }

    fn slot_group_native_id_from_ams_index(ams_index: i32) -> String {
        if ams_index <= 3 {
            ams_index.to_string()
        } else if ams_index == 12 {
            "16".to_string()
        } else if ams_index == 13 {
            "32".to_string()
        } else if ams_index == 14 {
            "33".to_string()
        } else {
            (128 + (ams_index - 4)).to_string()
        }
    }

    fn slot_native_id_from_tray_id(tray_id: i32) -> String {
        match tray_id {
            0..=15 => (tray_id % 4).to_string(),
            16..=23 | 254 | 255 => "0".to_string(),
            24..=27 => (tray_id - 24).to_string(),
            28..=36 => (tray_id - 28).to_string(),
            37..=43 => (tray_id - 37).to_string(),
            _ => tray_id.to_string(),
        }
    }

    fn slot_id_from_tray_id(tray_id: i32) -> SlotId {
        SlotId::new(format!("bambu:{tray_id}"))
    }

    fn tray_id_from_slot_id(slot_id: &SlotId) -> PrinterResult<i32> {
        let raw_slot_id = slot_id.as_str().strip_prefix("bambu:").unwrap_or(slot_id.as_str());
        let tray_id = raw_slot_id
            .parse::<i32>()
            .map_err(|_| PrinterError::InvalidCommand(format!("Invalid Bambu slot id: {}", slot_id.as_str())))?;

        if (0..MAX_AMS_TRAYS as i32).contains(&tray_id) || tray_id == 254 || tray_id == 255 {
            Ok(tray_id)
        } else {
            Err(PrinterError::SlotNotFound(slot_id.clone()))
        }
    }

    fn slot_state_from_bambu(state: BambuTrayState) -> SlotState {
        match state {
            BambuTrayState::Unknown => SlotState::Unknown,
            BambuTrayState::Empty => SlotState::Empty,
            BambuTrayState::Spool => SlotState::Occupied,
            BambuTrayState::Reading => SlotState::Reading,
            BambuTrayState::Ready => SlotState::Ready,
            BambuTrayState::InTool => SlotState::InTool,
            BambuTrayState::Loading => SlotState::Loading,
            BambuTrayState::Unloading => SlotState::Unloading,
            BambuTrayState::Loaded => SlotState::Loaded,
        }
    }

    fn filament_from_bambu(filament: &BambuFilament) -> PrinterFilament {
        match filament {
            BambuFilament::Unknown => PrinterFilament::Unknown,
            BambuFilament::Known(filament_info) => PrinterFilament::Known(PrinterFilamentInfo {
                material_type: filament_info.tray_type.clone(),
                material_subtype: String::new(),
                brand: String::new(),
                color_name: String::new(),
                color_codes: filament_info.tray_color.clone(),
                slicer_filament: filament_info.tray_info_idx.clone(),
                temps: FilamentTemps {
                    nozzle_min_c: Self::non_zero_u32(filament_info.nozzle_temp_min),
                    nozzle_max_c: Self::non_zero_u32(filament_info.nozzle_temp_max),
                },
            }),
        }
    }

    fn print_state_from_bambu(state: GcodeState) -> PrintState {
        match state {
            GcodeState::Unknown | GcodeState::Unsupported => PrintState::Unknown,
            GcodeState::IDLE => PrintState::Idle,
            GcodeState::SLICING => PrintState::Slicing,
            GcodeState::PREPARE => PrintState::Preparing,
            GcodeState::RUNNING => PrintState::Printing,
            GcodeState::FINISH => PrintState::Finished,
            GcodeState::FAILED => PrintState::Failed,
            GcodeState::PAUSE => PrintState::Paused,
        }
    }

    fn non_zero_u32(value: u32) -> Option<u32> {
        if value == 0 { None } else { Some(value) }
    }

    fn non_negative_u32(value: Option<i32>) -> Option<u32> {
        value.and_then(|value| if value >= 0 { Some(value as u32) } else { None })
    }

    fn percent(value: Option<i32>) -> Option<u8> {
        value.and_then(|value| if (0..=100).contains(&value) { Some(value as u8) } else { None })
    }

    fn notify_observers(observers: &PrinterObserverList, event: PrinterEvent) {
        let observer_list = observers.borrow().clone();
        let mut has_dead_observer = false;

        for weak_observer in observer_list {
            if let Some(observer) = weak_observer.upgrade() {
                observer.borrow_mut().on_printer_event(event.clone());
            } else {
                has_dead_observer = true;
            }
        }

        if has_dead_observer {
            observers.borrow_mut().retain(|observer| observer.upgrade().is_some());
        }
    }
}

impl BambuPrinterEventBridge {
    fn notify(&self, kind: PrinterEventKind) {
        BambuPrinterDriver::notify_observers(
            &self.observers,
            PrinterEvent {
                printer_id: self.printer_id.clone(),
                kind,
            },
        );
    }

    fn build_gcode_analysis_request(&self, printer: &BambuPrinter, print_project: &PrintProject, job_number: i32) -> GcodeAnalysisRequest {
        let threemf_url = print_project.threemf_url.clone();
        let required_tls_slots = if printer.fetch_3mf == Fetch3mf::PrinterFtp
            || threemf_url.starts_with("file://")
            || threemf_url.starts_with("ftp://")
            || threemf_url.starts_with("brtc://")
        {
            match printer.model_series() {
                crate::bambu::PrinterModelSeries::Unknown => 2,
                crate::bambu::PrinterModelSeries::X1 => 2,
                crate::bambu::PrinterModelSeries::P1 => 1,
                crate::bambu::PrinterModelSeries::A1 => 1,
                crate::bambu::PrinterModelSeries::A2 => 2,
                crate::bambu::PrinterModelSeries::H2 => 2,
                crate::bambu::PrinterModelSeries::P2 => 2,
                crate::bambu::PrinterModelSeries::X2 => 2,
                crate::bambu::PrinterModelSeries::H3 => 2,
                crate::bambu::PrinterModelSeries::P3 => 2,
            }
        } else {
            1
        };

        let chars_to_replace_for_file = match printer.model_series() {
            crate::bambu::PrinterModelSeries::P1 | crate::bambu::PrinterModelSeries::A1 | crate::bambu::PrinterModelSeries::A2 => "!@#\'@/",
            crate::bambu::PrinterModelSeries::X1
            | crate::bambu::PrinterModelSeries::H2
            | crate::bambu::PrinterModelSeries::P2
            | crate::bambu::PrinterModelSeries::X2
            | crate::bambu::PrinterModelSeries::H3
            | crate::bambu::PrinterModelSeries::P3
            | crate::bambu::PrinterModelSeries::Unknown => "/",
        };

        let threemf_ftp_filename: String = print_project
            .subtask_name
            .chars()
            .map(|c| if chars_to_replace_for_file.contains(c) { '_' } else { c })
            .collect();

        GcodeAnalysisRequest {
            fetch_3mf: printer.fetch_3mf,
            ip: printer.printer_ip,
            serial: printer.printer_serial.clone(),
            access_code: printer.printer_access_code.clone(),
            printer_number: printer.printer_number,
            // Legacy scale-protocol field; current console routing does not use it.
            printer_index: printer.printer_number,
            threemf_ftp_filename,
            job_number,
            threemf_url,
            gcode_filename_in_3mf: print_project.gcode_filename_in_3mf.clone(),
            ftp_memory_save: required_tls_slots == 1,
            printer_selector_name: printer.printer_selector_name.clone(),
        }
    }
}

impl BambuPrinterObserver for BambuPrinterEventBridge {
    fn on_trays_update(
        &mut self,
        bambu_printer: &mut BambuPrinter,
        prev_tray_bits: &TrayBits,
        new_tray_bits: &TrayBits,
        removed_tags: &HashMap<usize, SpoolId>,
    ) {
        self.notify(PrinterEventKind::SnapshotChanged {
            change: PrinterChange::Slots,
            snapshot: Box::new(BambuPrinterDriver::sync_snapshot_state_from_printer(bambu_printer, &self.snapshot_state)),
        });

        let mut changes = Vec::new();
        if let Some(new_tray_exist_bits) = new_tray_bits.tray_exist_bits {
            let prev_tray_exist_bits = prev_tray_bits.tray_exist_bits.unwrap_or_default();
            for tray_id in 0..bambu_printer.ams_trays().len() {
                let tray_bit = tray_id;
                let prev_exists = ((prev_tray_exist_bits >> tray_bit) & 0x01) != 0;
                let new_exists = ((new_tray_exist_bits >> tray_bit) & 0x01) != 0;
                if !prev_exists && new_exists {
                    changes.push(MaterialSlotPresenceChange {
                        load_token: None,
                        slot_id: BambuPrinterDriver::slot_id_from_tray_id(tray_id as i32),
                        change: MaterialSlotPresenceChangeKind::Inserted,
                        spool_id: bambu_printer.snapshot_slot_spool_id(tray_id),
                    });
                }
            }
        }

        for (tray_id, spool_id) in removed_tags {
            changes.push(MaterialSlotPresenceChange {
                load_token: None,
                slot_id: BambuPrinterDriver::slot_id_from_tray_id(*tray_id as i32),
                change: MaterialSlotPresenceChangeKind::Removed,
                spool_id: Some(spool_id.clone()),
            });
        }

        if !changes.is_empty() {
            self.notify(PrinterEventKind::MaterialSlotPresenceChanged { changes });
        }
    }

    fn on_printer_connect_status(&self, _bambu_printer: &mut BambuPrinter, status: bool) {
        self.notify(PrinterEventKind::ConnectivityChanged { connected: status });
    }

    fn on_request_gcode_analysis(&mut self, bambu_printer: &mut BambuPrinter, print_project: &PrintProject) -> i32 {
        let Some(observer) = self.gcode_analysis_observer.clone() else {
            error!("[{}] Gcode analysis observer is not initialized", bambu_printer.printer_number);
            return 0;
        };

        self.next_gcode_job_number += 1;
        let job_number = self.next_gcode_job_number;
        let request = self.build_gcode_analysis_request(bambu_printer, print_project, job_number);
        shared::last_print_topic_info!(
            "[{}] Launching gcode analysis job {} for {} {}",
            bambu_printer.printer_number, job_number, print_project.subtask_name, print_project.gcode_filename_in_3mf
        );

        match self.gcode_analysis_pool.submit(self.framework.clone(), request, observer) {
            Ok(()) => job_number,
            Err(err) => {
                shared::last_print_topic_error!("[{}] Failed to launch gcode analysis task: {err:?}", bambu_printer.printer_number);
                0
            }
        }
    }

    fn on_cancel_gcode_analysis(&mut self, job_number: i32) {
        self.gcode_analysis_pool.cancel(job_number, Some(self.printer_number));
    }

    fn on_tag_scanned(&self, tray_id: i32, tag_id: &str, only_spool_id: bool) {
        self.notify(PrinterEventKind::SlotTagScanned {
            slot_id: SlotId::new(format!("bambu:{tray_id}")),
            tag_id: tag_id.to_string(),
            only_spool_id,
        });
    }

    fn on_slot_consumption_reported(&mut self, tray_id: i32, grams: f32) {
        let Some(tray_id) = canonical_tray_id(tray_id) else {
            error!("Ignoring consumption for unsupported Bambu tray {tray_id}");
            return;
        };
        if grams == 0.0 {
            return;
        }
        if grams < 0.0 || !grams.is_finite() {
            error!("Invalid consumption amount from Bambu tray {tray_id}: {grams}");
            return;
        }

        let slot_id = BambuPrinterDriver::slot_id_from_tray_id(tray_id);
        if self
            .snapshot_state
            .try_update(true, |snapshot| {
                let Some(slot) = slot_in_snapshot_mut(snapshot, &slot_id) else {
                    return Err(());
                };
                slot.consumed_since_load_g += grams;
                slot.consumed_since_weight_g += grams;
                Ok(())
            })
            .is_err()
        {
            error!("Missing snapshot slot for consumed Bambu tray {tray_id}");
        }
    }
}

impl GcodeAnalyzerObserver for BambuPrinterEventBridge {
    fn on_gcode_analysis(&mut self, job_number: i32, _printer_index: usize, filament_usage: FilamentUsage) {
        self.printer.borrow_mut().set_gcode_analysis(job_number, filament_usage);
    }

    fn on_canceled(&mut self, job_number: i32, _printer_index: usize) {
        let printer_log_id = self.printer.borrow().printer_number;
        shared::last_print_topic_info!("[{printer_log_id}] Gcode analysis job {job_number} canceled before completion (print canceled?)");
    }

    fn on_failed(&mut self, job_number: i32, _printer_index: usize) {
        let printer_log_id = self.printer.borrow().printer_number;
        shared::last_print_topic_error!("[{printer_log_id}] Gcode analysis job {job_number} failed (exact error above?)");
    }

    fn on_completed(&mut self, job_number: i32, _printer_index: usize) {
        let printer_log_id = self.printer.borrow().printer_number;
        shared::last_print_topic_info!("[{printer_log_id}] Gcode analysis job {job_number} completed successfuly");
    }
}

impl PrinterDriver for BambuPrinterDriver {
    fn id(&self) -> &PrinterId {
        &self.id
    }

    fn kind(&self) -> PrinterDriverKind {
        PrinterDriverKind::Bambu
    }

    fn display_name(&self) -> String {
        self.printer.borrow().printer_name().clone()
    }

    fn capabilities(&self) -> PrinterCapabilities {
        Self::capabilities_from_printer(&self.printer.borrow())
    }

    // Returns generic slot state, not a fresh Bambu printer snapshot; use snapshot() for that.
    fn snapshot_state(&self) -> PrinterSnapshotState {
        self.snapshot_state.clone()
    }

    fn snapshot(&self) -> PrinterSnapshot {
        Self::sync_snapshot_state_from_printer(&self.printer.borrow(), &self.snapshot_state)
    }

    fn dispatch(&mut self, command: PrinterCommand) -> PrinterResult<()> {
        let mut printer = self.printer.borrow_mut();
        Self::dispatch_to_printer(&mut printer, command)
    }

    fn acknowledge_slot_consumption_saved(&mut self, slot_id: &SlotId, consumed_since_load_saved_g: f32) -> PrinterResult<()> {
        let tray_id = Self::tray_id_from_slot_id(slot_id)?;
        self.printer
            .borrow_mut()
            .acknowledge_snapshot_slot_consumption_saved(tray_id as usize, consumed_since_load_saved_g);
        Ok(())
    }

    // Handles Bambu-only read queries; other drivers may reject these.
    fn query_driver_specific(&self, query: DriverSpecificQuery) -> PrinterResult<DriverSpecificQueryResult> {
        match query {
            DriverSpecificQuery::Bambu(BambuDriverQuery::PressureAdvanceEntries { filament_id }) => Ok(DriverSpecificQueryResult::Bambu(
                BambuDriverQueryResult::PressureAdvanceEntries(self.pressure_advance_entries(&filament_id)),
            )),
        }
    }

    // Restores transient print-tracking state after boot; this is not generic snapshot/private state.
    fn restore_runtime_state(&mut self, framework: Rc<RefCell<framework::framework::Framework>>) -> Option<PrinterRuntimePersistenceFuture> {
        let printer = self.printer.clone();
        Some(Box::pin(async move {
            let printer_number = printer.borrow().printer_number;
            info!("[{printer_number}] Checking for print project resume state");
            let result = match BambuPrinter::load_print_project_state(&framework, &printer).await {
                Ok(found_print_project_state) => {
                    if !found_print_project_state {
                        info!("[{printer_number}] Print project resume state not found");
                        let _ = BambuPrinter::delete_print_project_state(&framework, &printer).await;
                    }
                    Ok(())
                }
                Err(err) => {
                    error!("{err} - Print tracking can't be resumed");
                    let _ = BambuPrinter::delete_print_project_state(&framework, &printer).await;
                    Err(err)
                }
            };
            printer.borrow_mut().mark_runtime_state_restored();
            result
        }))
    }

    fn skip_runtime_state_restore(&mut self) {
        self.printer.borrow_mut().mark_runtime_state_restored();
    }

    // Runs async save/delete requests for Bambu print-tracking files outside the driver borrow.
    fn handle_runtime_persistence_request(
        &mut self,
        framework: Rc<RefCell<framework::framework::Framework>>,
        request: PrinterRuntimePersistenceRequestKind,
    ) -> Option<PrinterRuntimePersistenceFuture> {
        let printer = self.printer.clone();
        Some(Box::pin(async move {
            match request {
                PrinterRuntimePersistenceRequestKind::StorePrintProject => {
                    let result = BambuPrinter::store_print_project_state(&framework, &printer).await;
                    if result.is_err() {
                        let _ = BambuPrinter::delete_print_project_state(&framework, &printer).await;
                    }
                    result
                }
                PrinterRuntimePersistenceRequestKind::StoreConsumeIndex { consume_store_counter } => {
                    BambuPrinter::store_consume_index_state(&framework, &printer, consume_store_counter).await
                }
                PrinterRuntimePersistenceRequestKind::DeletePrintProject => {
                    let _ = BambuPrinter::delete_print_project_state(&framework, &printer).await;
                    Ok(())
                }
            }
        }))
    }

    fn subscribe(&mut self, observer: Weak<RefCell<dyn PrinterObserver>>) {
        self.observers.borrow_mut().push(observer);
    }

    fn start(&mut self, framework: Rc<RefCell<framework::framework::Framework>>) {
        if self.bridge_observer.is_some() {
            return;
        }

        shared::topic_logs::LAST_PRINT_TOPIC_LOGS.initialize();

        let bridge_observer = Rc::new(RefCell::new(BambuPrinterEventBridge {
            printer_id: self.id.clone(),
            printer_number: self.printer.borrow().printer_number,
            printer: self.printer.clone(),
            framework,
            snapshot_state: self.snapshot_state.clone(),
            observers: self.observers.clone(),
            gcode_analysis_pool: self.gcode_analysis_pool.clone(),
            gcode_analysis_observer: None,
            next_gcode_job_number: 0,
        }));
        let gcode_analysis_observer: Rc<RefCell<dyn GcodeAnalyzerObserver>> = bridge_observer.clone();
        bridge_observer.borrow_mut().gcode_analysis_observer = Some(Rc::downgrade(&gcode_analysis_observer));

        let bambu_observer: Rc<RefCell<dyn BambuPrinterObserver>> = bridge_observer;
        let bridge_observer_weak = Rc::downgrade(&bambu_observer);
        self.printer.borrow_mut().subscribe(bridge_observer_weak);
        self.bridge_observer = Some(bambu_observer);
    }

    fn persistent_state_path(&self) -> Option<String> {
        let printer = self.printer.borrow();
        Some(BambuPrinter::printer_state_file_path(&printer.printer_serial))
    }

    fn adjust_loaded_snapshot(&self, snapshot: &mut PrinterSnapshot) {
        snapshot.display_layout = Self::display_layout(&self.printer.borrow());
    }

    fn private_state_dirty(&self) -> bool {
        let printer = self.printer.borrow();
        printer.printer_persistent_state_store_blocked() || printer.printer_persistent_state_dirty()
    }

    fn load_private_state(&mut self, state: Option<Value>, store: &Rc<Store>) -> Result<(), PrinterPersistentStateLoadError> {
        let Some(state) = state else {
            return Ok(());
        };
        self.printer.borrow_mut().load_printer_private_state_value(state, store)
    }

    // Serializes Bambu private restart state and remembers dirty flags until the file write succeeds.
    fn prepare_private_state_store(&mut self) -> Result<Option<Value>, String> {
        let mut printer = self.printer.borrow_mut();
        let Some((state, dirty_state)) = printer.prepare_printer_private_state_store()? else {
            return Ok(None);
        };
        self.pending_dirty_state = dirty_state;
        Ok(Some(state))
    }

    fn private_state_store_succeeded(&mut self) {
        self.pending_dirty_state = None;
    }

    // If storing failed, restore the remembered dirty flags so a later store can retry.
    fn restore_private_state_after_failed_store(&mut self) {
        if let Some(dirty_state) = self.pending_dirty_state.take() {
            self.printer.borrow_mut().restore_printer_persistent_dirty_state(dirty_state);
        }
    }
}
