use alloc::{
    boxed::Box,
    format,
    rc::{Rc, Weak},
    string::{String, ToString},
    vec,
    vec::Vec,
};
use core::cell::RefCell;
use embassy_sync::{blocking_mutex::raw::NoopRawMutex, channel::Channel};
#[cfg(feature = "u1_consumption_logs")]
use framework::debug;
use framework::{info, prelude::Framework, term_error, utils::SpawnerHeapExt, warn};
use serde_json::{Value, json};

use super::snapmaker_comm::snapmaker_u1_comm_task;
use super::snapmaker_state::{U1Message, U1Runtime, snapmaker_u1_messages_task};
use super::snapmaker_usage::{EXTRUDERS, U1Usage, queue_debit};
use super::{
    MaterialSlotSnapshot, PrintControlCommand, PrinterCapabilities, PrinterCommand, PrinterDisplayLayout, PrinterDriver, PrinterDriverKind,
    PrinterError, PrinterFilament, PrinterId, PrinterObserver, PrinterPersistentStateLoadError, PrinterResult, PrinterSnapshot, PrinterSnapshotState,
    PrinterSnapshotStateInner, SlotAssignMode, SlotConfigurationOutcome, SlotGroupKind, SlotGroupSnapshot, SlotId, SlotLoadToken, slot_in_snapshot_mut,
};
use crate::app_config::{AppConfig, SnapmakerU1PrinterConfig};
use crate::spool_record::SpoolRecord;
use crate::store::Store;

pub(super) type U1Channel = Channel<NoopRawMutex, U1Message, 16>;
pub(super) type U1CommandChannel = Channel<NoopRawMutex, Box<String>, 8>;

pub struct SnapmakerU1PrinterDriver {
    id: PrinterId,
    runtime: Rc<U1Runtime>,
    config: SnapmakerU1PrinterConfig,
    printer_number: usize,
    task_started: bool,
    commands: Rc<U1CommandChannel>,
}

impl SnapmakerU1PrinterDriver {
    pub fn new(
        name: Option<String>, config: &SnapmakerU1PrinterConfig, printer_number: usize, store: Rc<Store>, app_config: Rc<RefCell<AppConfig>>,
    ) -> PrinterResult<Self> {
        let serial = config.serial.as_deref().unwrap_or_default().trim();
        if serial.len() != 20 || !serial.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            term_error!(
                "[{}] Invalid Snapmaker U1 serial number. Enter all 20 letters and digits in the printer configuration.",
                printer_number
            );
            return Err(PrinterError::InvalidCommand("Snapmaker U1 serial must be 20 letters or digits".into()));
        }
        let id = config.printer_id().map_err(PrinterError::InvalidCommand)?;
        let name = name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("Snapmaker U1")
            .to_string();
        let slots = (0..4)
            .map(|index| MaterialSlotSnapshot {
                id: SlotId::new(format!("snapmaker_u1:{index}")),
                native_id: Some(index.to_string()),
                display_name: format!("Slot {}", index + 1),
                short_name: format!("Slot {}", index + 1),
                ..Default::default()
            })
            .collect();
        let snapshot = PrinterSnapshot {
            id: id.clone(),
            kind: PrinterDriverKind::SnapmakerU1,
            native_id: config.serial.as_deref().unwrap_or_default().trim().to_string(),
            name,
            connected: false,
            num_extruders: 4,
            display_layout: PrinterDisplayLayout::OneLineSlots,
            slot_groups_known: true,
            slot_groups: vec![SlotGroupSnapshot {
                id: "snapmaker_u1:slots".into(),
                name: "Snapmaker U1".into(),
                short_name: "U1".into(),
                kind: SlotGroupKind::Mms,
                slots,
                ..Default::default()
            }],
            ..Default::default()
        };
        Ok(Self {
            id: id.clone(),
            runtime: Rc::new(U1Runtime {
                id,
                number: printer_number,
                state: Rc::new(PrinterSnapshotStateInner::new(snapshot)),
                observers: RefCell::new(Vec::new()),
                restore_finished: Default::default(),
                usage: Default::default(),
                usage_display_dirty: Default::default(),
                recovery: Default::default(),
                slot_loads: Default::default(),
                store,
                app_config,
            }),
            config: config.clone(),
            printer_number,
            task_started: false,
            commands: Rc::new(U1CommandChannel::new()),
        })
    }

    fn state_path(&self) -> String {
        let serial = self.config.serial.as_deref().unwrap_or_default().trim();
        format!("/state/{}.{}/{}-up.jsn", &serial[..8], &serial[8..11], &serial[11..16])
    }

    fn slot_index(slot_id: &SlotId) -> PrinterResult<usize> {
        slot_id
            .as_str()
            .strip_prefix("snapmaker_u1:")
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|index| *index < 4)
            .ok_or_else(|| PrinterError::SlotNotFound(slot_id.clone()))
    }
}

impl U1Runtime {
    fn configuration(&self, index: usize, spool: &SpoolRecord, previous_k: Option<f64>) -> PrinterResult<Option<String>> {
        for text in [&spool.brand, &spool.material_type, &spool.material_subtype] {
            if text.chars().any(|ch| matches!(ch, '"' | '#' | ';' | '*' | '\r' | '\n')) {
                return Err(PrinterError::InvalidCommand(
                    "Filament information contains characters not supported by the printer".into(),
                ));
            }
        }
        if spool.material_type.trim().is_empty() {
            return Err(PrinterError::InvalidCommand("Filament material is missing".into()));
        }
        let colors: Vec<String> = spool
            .color_code
            .iter()
            .flat_map(|value| value.split(';'))
            .filter(|value| !value.is_empty())
            .map(|value| value.trim().trim_start_matches('#').to_ascii_uppercase())
            .collect();
        if colors.is_empty()
            || colors.len() > 5
            || colors
                .iter()
                .any(|color| !matches!(color.len(), 6 | 8) || !color.bytes().all(|byte| byte.is_ascii_hexdigit()))
        {
            return Err(PrinterError::InvalidCommand("U1 requires one to five valid filament colors".into()));
        }
        let alpha = if colors[0].len() == 8 {
            u8::from_str_radix(&colors[0][6..8], 16).unwrap_or(255)
        } else {
            255
        };
        let rgb: Vec<&str> = colors.iter().map(|color| &color[..6]).collect();
        let matches = self.state.with_snapshot(|snapshot| {
            let Some(slot) = snapshot.slot_groups.first().and_then(|group| group.slots.get(index)) else {
                return false;
            };
            let PrinterFilament::Known(filament) = &slot.filament else {
                return false;
            };
            let wanted: Vec<String> = rgb.iter().map(|color| format!("{color}{alpha:02X}")).collect();
            let same_text = |a: &str, b: &str| a.chars().flat_map(char::to_lowercase).eq(b.chars().flat_map(char::to_lowercase));
            same_text(&filament.material_type, &spool.material_type)
                && same_text(&filament.material_subtype, &spool.material_subtype)
                && same_text(&filament.brand, &spool.brand)
                && filament.color_codes.len() == wanted.len()
                && filament.color_codes.iter().zip(&wanted).all(|(a, b)| a.eq_ignore_ascii_case(b))
        });
        if matches {
            return Ok(None);
        }
        let mut script = format!(
            "SET_PRINT_FILAMENT_CONFIG CONFIG_EXTRUDER={index} VENDOR=\"{}\" FILAMENT_TYPE=\"{}\" FILAMENT_SUBTYPE=\"{}\" COLOR_NUMS={} COLORS={} ALPHA={alpha} MULTI_MODE=0 FORCE=1",
            spool.brand,
            spool.material_type,
            spool.material_subtype,
            rgb.len(),
            rgb.join(",")
        );
        if let Some(k) = previous_k {
            use core::fmt::Write;
            let _ = write!(script, "\nSET_PRESSURE_ADVANCE EXTRUDER={} ADVANCE={k}", EXTRUDERS[index]);
        }
        Ok(Some(
            json!({"jsonrpc":"2.0", "id":3, "method":"printer.gcode.script", "params":{"script":script}}).to_string(),
        ))
    }

    fn queue_filament_configuration(
        &self, commands: &U1CommandChannel, index: usize, spool: &SpoolRecord, previous_k: Option<f64>,
    ) -> PrinterResult<bool> {
        let Some(command) = self.configuration(index, spool, previous_k)? else {
            return Ok(false);
        };
        commands
            .try_send(Box::new(command))
            .map_err(|err| PrinterError::DriverError(format!("Failed to queue U1 configuration: {err:?}")))?;
        Ok(true)
    }

    pub(super) fn restore_rfid_settings(&self, commands: &U1CommandChannel, index: usize, previous_k: Option<f64>) {
        let Some(spool_id) = self.assigned_spool(index) else { return };
        let Some(spool) = self.store.get_spool_by_id(&spool_id) else { return };
        match self.queue_filament_configuration(commands, index, &spool, previous_k) {
            Ok(true) => info!("[{}] Snapmaker U1 slot {} restoring spool {} settings after RFID", self.number, index + 1, spool_id),
            Ok(false) => {}
            Err(err) => warn!("[{}] Snapmaker U1 slot {} could not restore spool {} settings after RFID: {err:?}",
                self.number, index + 1, spool_id),
        }
    }

    fn assigned_spool(&self, index: usize) -> Option<String> {
        self.state.with_snapshot(|snapshot| snapshot.slot_groups.first()?.slots.get(index)?.spool_id.clone())
    }

    pub(super) fn configure_tagged_spool(
        &self, commands: &U1CommandChannel, index: usize, spool_id: &str, reconnect: bool,
    ) -> PrinterResult<SlotConfigurationOutcome> {
        let spool = self.store.get_spool_by_id(spool_id)
            .ok_or_else(|| PrinterError::InvalidCommand(format!("Spool {spool_id} Not Found")))?;
        if reconnect && self.assigned_spool(index).as_deref() == Some(spool_id) {
            return if self.queue_filament_configuration(commands, index, &spool, None)? {
                info!("[{}] Snapmaker U1 slot {} updating material for existing spool {}", self.number, index + 1, spool_id);
                Ok(SlotConfigurationOutcome::MaterialUpdated)
            } else {
                Ok(SlotConfigurationOutcome::Unchanged)
            };
        }
        // Match manual assignment's material validation. The U1 doesn't use nozzle temps
        // or the spool's extended Bambu K profiles when writing this configuration.
        if self.app_config.borrow().filament_info(&spool.slicer_filament, Some(&spool.material_type)).is_none() {
            return Err(PrinterError::InvalidCommand(format!("Spool {spool_id} Missing Required Information")));
        }
        if reconnect {
            self.prepare_reconnect_assignment(index, spool_id);
        }
        self.assign_material(commands, index, &spool, SlotAssignMode::WritePrinterMaterial)?;
        Ok(SlotConfigurationOutcome::SpoolAssigned)
    }

    fn assign_material(
        &self, commands: &U1CommandChannel, index: usize, record: &SpoolRecord, mode: SlotAssignMode,
    ) -> PrinterResult<()> {
        if !self.state.with_snapshot(|snapshot| snapshot.connected) {
            return Err(PrinterError::PrinterUnavailable("Snapmaker U1 disconnected".into()));
        }
        if mode == SlotAssignMode::WritePrinterMaterial {
            if self.queue_filament_configuration(commands, index, record, None)? {
                info!("[{}] Snapmaker U1 slot {} configuring material for spool {}", self.number, index + 1, record.id);
            } else {
                info!("[{}] Snapmaker U1 slot {} material already matches spool {}", self.number, index + 1, record.id);
            }
        }
        self.state.try_update(true, |snapshot| {
            let slot = snapshot.slot_groups.first_mut().and_then(|group| group.slots.get_mut(index))
                .ok_or_else(|| PrinterError::SlotNotFound(Self::slot_id(index)))?;
            let mut usage = self.usage.borrow_mut();
            #[cfg(feature = "u1_consumption_logs")]
            let previous = slot.spool_id.clone();
            let grams = usage.loads[index].assign(slot, record.id.clone(), record.consumed_since_weight, &record.material_type, &record.material_subtype);
            queue_debit(&mut usage.pending_g, slot, grams);
            #[cfg(feature = "u1_consumption_logs")]
            debug!("TEMP: U1 {} slot {} assignment {:?} -> {}; queued {:.3} g, slot total {:.3} g, PLA estimate {:.3} g",
                self.number, index + 1, previous, record.id, grams, slot.consumed_since_load_g, slot.estimated_unconverted_g);
            Ok(())
        })?;
        info!("[{}] Snapmaker U1 slot {} spool ID set to {}", self.number, index + 1, record.id);
        Ok(())
    }
}

impl PrinterDriver for SnapmakerU1PrinterDriver {
    fn id(&self) -> &PrinterId {
        &self.id
    }
    fn kind(&self) -> PrinterDriverKind {
        PrinterDriverKind::SnapmakerU1
    }
    fn display_name(&self) -> String {
        self.runtime.state.with_snapshot(|snapshot| snapshot.name.clone())
    }
    fn capabilities(&self) -> PrinterCapabilities {
        PrinterCapabilities {
            material_slot_assign: true,
            material_slot_set_spool_id: true,
            material_slot_clear: true,
            material_slot_unassign_spool: true,
            print_status_read: true,
            print_control: true,
            consumption_tracking: true,
            ..Default::default()
        }
    }
    fn snapshot_state(&self) -> PrinterSnapshotState {
        self.runtime.state.clone()
    }
    fn snapshot(&self) -> PrinterSnapshot {
        self.runtime.snapshot()
    }
    fn is_current_slot_load(&self, slot_id: &SlotId, token: SlotLoadToken) -> bool {
        Self::slot_index(slot_id).is_ok_and(|index| self.runtime.slot_loads.borrow().is_current(index, token.0))
    }
    fn dispatch(&mut self, command: PrinterCommand) -> PrinterResult<()> {
        match command {
            PrinterCommand::PrintControl(command) => {
                if !self.runtime.state.with_snapshot(|snapshot| snapshot.connected) {
                    return Err(PrinterError::PrinterUnavailable("Snapmaker U1 disconnected".into()));
                }
                let method = match command {
                    PrintControlCommand::Pause => "printer.print.pause",
                    PrintControlCommand::Resume => "printer.print.resume",
                    PrintControlCommand::Stop => "printer.print.cancel",
                };
                let request = json!({"jsonrpc":"2.0", "id":5, "method":method, "params":{}}).to_string();
                self.commands
                    .try_send(Box::new(request))
                    .map_err(|err| PrinterError::DriverError(format!("Failed to queue U1 print command: {err:?}")))?;
                info!("[{}] Snapmaker U1 print command {} queued", self.printer_number, method);
                Ok(())
            }
            PrinterCommand::AssignMaterialToSlot { slot_id, spool, mode, .. } => {
                let index = Self::slot_index(&slot_id)?;
                self.runtime.assign_material(&self.commands, index, &spool.spool_rec, mode)
            }
            PrinterCommand::ClearSlot { slot_id } => {
                let index = Self::slot_index(&slot_id)?;
                if !self.runtime.state.with_snapshot(|snapshot| snapshot.connected) {
                    return Err(PrinterError::PrinterUnavailable("Snapmaker U1 disconnected".into()));
                }
                let request = json!({"jsonrpc":"2.0", "id":100 + index, "method":"printer.gcode.script", "params":{"script":format!("FILAMENT_DT_CLEAR CHANNEL={index}")}}).to_string();
                self.commands.try_send(Box::new(request))
                    .map_err(|err| PrinterError::DriverError(format!("Failed to queue U1 slot reset: {err:?}")))?;
                self.runtime.state.try_update(true, |snapshot| {
                    let slot = slot_in_snapshot_mut(snapshot, &slot_id).ok_or_else(|| PrinterError::SlotNotFound(slot_id.clone()))?;
                    #[cfg(feature = "u1_consumption_logs")]
                    debug!("TEMP: U1 {} slot {} manually cleared; dropping {:.3} g from slot display for {:?}",
                        self.printer_number, index + 1, slot.consumed_since_load_g, slot.spool_id);
                    self.runtime.usage.borrow_mut().loads[index].clear(slot);
                    Ok(())
                })?;
                info!("[{}] Snapmaker U1 slot {} reset queued", self.printer_number, index + 1);
                Ok(())
            }
            PrinterCommand::UnassignSpoolFromSlot { slot_id } => {
                let index = Self::slot_index(&slot_id)?;
                self.runtime.state.try_update(true, |snapshot| {
                    let slot = slot_in_snapshot_mut(snapshot, &slot_id).ok_or_else(|| PrinterError::SlotNotFound(slot_id.clone()))?;
                    self.runtime.usage.borrow_mut().loads[index].unassign(slot);
                    Ok(())
                })?;
                info!("[{}] Snapmaker U1 slot {} spool ID cleared", self.printer_number, index + 1);
                Ok(())
            }
            _ => Err(PrinterError::UnsupportedCommand("Snapmaker U1 command".into())),
        }
    }
    fn subscribe(&mut self, observer: Weak<RefCell<dyn PrinterObserver>>) {
        self.runtime.observers.borrow_mut().push(observer);
    }
    fn start(&mut self, framework: Rc<RefCell<Framework>>) {
        if self.task_started {
            return;
        }
        let channel = Rc::new(U1Channel::new());
        let spawner = framework.borrow().spawner;
        let name = self.display_name();
        if let Err(err) = spawner.spawn_heap(snapmaker_u1_messages_task(self.runtime.clone(), channel.clone(), self.commands.clone())) {
            warn!(
                "[{}] Snapmaker U1 {:?}: failed to start message task: {:?}",
                self.printer_number, name, err
            );
            return;
        }
        self.task_started = true;
        if let Err(err) = spawner.spawn_heap(snapmaker_u1_comm_task(
            framework,
            self.runtime.clone(),
            self.config.clone(),
            self.printer_number,
            name.clone(),
            channel,
            self.commands.clone(),
        )) {
            warn!(
                "[{}] Snapmaker U1 {:?}: failed to start communication task: {:?}",
                self.printer_number, name, err
            );
        }
    }

    fn persistent_state_path(&self) -> Option<String> {
        Some(self.state_path())
    }
    fn alternates_persistent_state(&self) -> bool {
        true
    }
    fn uses_slot_consumption_debits(&self) -> bool {
        false
    }
    fn load_private_state(&mut self, state: Option<Value>, _store: &Rc<crate::store::Store>) -> Result<(), PrinterPersistentStateLoadError> {
        let usage = state.map(serde_json::from_value::<U1Usage>).transpose()
            .map_err(|err| PrinterPersistentStateLoadError::Parse(format!("Failed to read U1 filament usage: {err}")))?;
        *self.runtime.usage.borrow_mut() = usage.unwrap_or_default();
        Ok(())
    }
    fn prepare_private_state_store(&mut self) -> Result<Option<Value>, String> {
        serde_json::to_value(&*self.runtime.usage.borrow()).map(Some).map_err(|err| err.to_string())
    }
    fn pending_spool_consumption(&self) -> Vec<(String, f32)> {
        self.runtime.usage.borrow().pending_g.iter().map(|(id, grams)| (id.clone(), *grams)).collect()
    }
    fn acknowledge_spool_consumption(&mut self, spool_id: &str, grams: f32) {
        let mut usage = self.runtime.usage.borrow_mut();
        if let Some(pending) = usage.pending_g.get_mut(spool_id) {
            *pending -= grams;
            if *pending <= 0.0 {
                usage.pending_g.remove(spool_id);
            }
            self.runtime.state.mark_dirty();
        }
    }
    fn persistent_state_restore_finished(&mut self) {
        self.runtime.restore_finished.signal(());
    }
    fn adjust_loaded_snapshot(&self, snapshot: &mut PrinterSnapshot) {
        snapshot.connected = false;
        snapshot.name = self.display_name();
        snapshot.display_layout = PrinterDisplayLayout::OneLineSlots;
    }
}
