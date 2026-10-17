#![allow(dead_code)]

pub mod bambu_adapter;
pub mod fake_driver;
pub mod manager;
pub mod snapmaker_driver;
mod snapmaker_comm;
mod snapmaker_state;
mod snapmaker_rfid;
mod snapmaker_usage;

use alloc::{
    boxed::Box,
    format,
    rc::{Rc, Weak},
    string::{String, ToString},
    vec::Vec,
};
use core::{
    cell::{Cell, RefCell},
    future::Future,
    pin::Pin,
};

use embassy_sync::{blocking_mutex::raw::NoopRawMutex, channel::Channel};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{spool_record::FullSpoolRecord, store::Store};
use framework::framework::Framework;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct PrinterId(pub String);

impl PrinterId {
    pub fn new(id: impl ToString) -> Self {
        Self(id.to_string())
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct SlotId(pub String);

impl SlotId {
    pub fn new(id: impl ToString) -> Self {
        Self(id.to_string())
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PrinterDriverKind {
    #[default]
    Unknown,
    Bambu,
    Fake,
    SnapmakerU1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PrinterCapabilities {
    pub material_slot_assign: bool,         // Driver can write material/profile data to a slot.
    pub material_slot_set_spool_id: bool,   // Driver or SpoolEase state can associate a spool ID with a slot.
    pub material_slot_clear: bool,          // Driver can clear/reset slot material and spool state.
    pub material_slot_unassign_spool: bool, // Driver can remove only the spool association from a slot.
    pub print_status_read: bool,            // Driver can report print/job state and progress.
    pub print_control: bool,                // Driver can accept print control commands such as pause/resume/stop.
    pub consumption_tracking: bool,         // Driver can report consumed filament by slot or spool.
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PrinterDisplayLayout {
    #[default]
    Standard,
    BambuToolchanger { main_group_id: String, slot_count: usize },
    OneLineSlots,
}

// This snapshot is persisted; changes to serialized fields require a backwards-compatibility decision.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct PrinterSnapshot {
    pub id: PrinterId,
    pub kind: PrinterDriverKind,
    #[serde(default, alias = "identifier")]
    pub native_id: String, // Driver-specific printer ID; reads legacy persisted `identifier`.
    pub name: String,
    pub connected: bool,
    pub num_extruders: u32,
    #[serde(skip)]
    pub display_layout: PrinterDisplayLayout,
    #[serde(default = "default_true")]
    pub slot_groups_known: bool,
    #[serde(default)]
    pub print_error_code: Option<i32>,
    #[serde(default)]
    pub system_error_codes: Vec<(i32, i32)>,
    pub slot_groups: Vec<SlotGroupSnapshot>,
    #[serde(default)]
    pub slot_group_display_groups: Vec<SlotGroupDisplayGroup>,
    #[serde(skip)]
    pub printer_activity: Option<i32>,
    pub print: PrintSnapshot,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SlotGroupSnapshot {
    pub id: String,
    #[serde(default)]
    pub native_id: Option<String>,
    pub name: String,
    pub short_name: String,
    pub kind: SlotGroupKind,
    #[serde(default)]
    pub driver_info: SlotGroupDriverInfo,
    pub temperature_c: Option<f32>,
    pub humidity_percent: Option<i32>,
    pub slots: Vec<MaterialSlotSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SlotGroupDisplayGroup {
    pub id: String,
    pub name: String,
    pub short_name: String,
    pub slot_group_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub enum SlotGroupDriverInfo {
    #[default]
    None,
    Bambu(crate::bambu::driver_specific::BambuSlotGroupInfo),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SlotGroupKind {
    #[default]
    Other,
    #[serde(rename = "MMS", alias = "InternalChanger")]
    Mms,
    External,
    Virtual,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct MaterialSlotSnapshot {
    pub id: SlotId,
    #[serde(default)]
    pub native_id: Option<String>,
    pub display_name: String,
    pub short_name: String,
    pub state: SlotState,
    pub filament: PrinterFilament,
    pub spool_id: Option<String>,
    #[serde(default)]
    pub previous_spool_id: Option<String>,
    pub consumed_since_load_g: f32,
    #[serde(default)]
    pub consumed_since_load_saved_g: f32,
    pub consumed_since_weight_g: f32,
    // Estimate extruded grams using PLA density when the material is unknown.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub estimated_unconverted_g: f32,
    pub used_in_print: bool,
    pub pressure_advance_value: String,
    pub pressure_advance_meta: String,
}

fn is_zero(value: &f32) -> bool {
    *value == 0.0
}

impl MaterialSlotSnapshot {
    pub fn clear_spool_id(&mut self) {
        if let Some(spool_id) = self.spool_id.take() {
            self.previous_spool_id = Some(spool_id);
        }
    }

    pub fn assign_spool_id(&mut self, spool_id: String) {
        match self.spool_id.take() {
            Some(current_spool_id) if current_spool_id != spool_id => {
                self.previous_spool_id = Some(current_spool_id);
            }
            Some(current_spool_id) => {
                self.spool_id = Some(current_spool_id);
                return;
            }
            None if self.previous_spool_id.as_deref() == Some(spool_id.as_str()) => {
                self.previous_spool_id = None;
            }
            None => {}
        }
        self.spool_id = Some(spool_id);
    }

    pub fn assign_spool_with_consumption(&mut self, spool_id: String, consumed_since_weight_g: f32) {
        if self.spool_id.as_deref() == Some(spool_id.as_str()) {
            return;
        }
        // TODO: Save pending consumption for the previous spool before changing assignments.
        self.assign_spool_id(spool_id);
        self.consumed_since_load_g = 0.0;
        self.consumed_since_load_saved_g = 0.0;
        self.consumed_since_weight_g = consumed_since_weight_g;
    }
}

pub type PrinterSnapshotState = Rc<PrinterSnapshotStateInner>;

#[derive(Debug)]
pub struct PrinterSnapshotStateInner {
    snapshot: RefCell<PrinterSnapshot>,
    dirty: Cell<bool>,
    pending_store_dirty: Cell<bool>,
    pub(super) persisted_revision: Cell<u64>,
}

impl PrinterSnapshotStateInner {
    pub fn new(snapshot: PrinterSnapshot) -> Self {
        Self {
            snapshot: RefCell::new(snapshot),
            dirty: Cell::new(false),
            pending_store_dirty: Cell::new(false),
            persisted_revision: Cell::new(0),
        }
    }

    pub fn clone_snapshot(&self) -> PrinterSnapshot {
        self.snapshot.borrow().clone()
    }

    pub fn with_snapshot<T, F>(&self, f: F) -> T
    where
        F: FnOnce(&PrinterSnapshot) -> T,
    {
        let snapshot = self.snapshot.borrow();
        f(&snapshot)
    }

    pub fn replace(&self, snapshot: PrinterSnapshot, mark_dirty: bool) {
        let mut current = self.snapshot.borrow_mut();
        if *current != snapshot {
            *current = snapshot;
            if mark_dirty {
                self.dirty.set(true);
            }
        }
    }

    pub fn replace_loaded_sanitized(&self, snapshot: PrinterSnapshot) {
        *self.snapshot.borrow_mut() = snapshot;
        self.dirty.set(false);
        self.pending_store_dirty.set(false);
    }

    pub fn update<F>(&self, mark_dirty: bool, f: F)
    where
        F: FnOnce(&mut PrinterSnapshot),
    {
        f(&mut self.snapshot.borrow_mut());
        if mark_dirty {
            self.dirty.set(true);
        }
    }

    pub fn try_update<E, F>(&self, mark_dirty: bool, f: F) -> Result<(), E>
    where
        F: FnOnce(&mut PrinterSnapshot) -> Result<(), E>,
    {
        f(&mut self.snapshot.borrow_mut())?;
        if mark_dirty {
            self.dirty.set(true);
        }
        Ok(())
    }

    pub fn mark_dirty(&self) {
        self.dirty.set(true);
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty.get()
    }

    pub fn begin_store(&self) -> bool {
        let was_dirty = self.dirty.replace(false);
        if was_dirty {
            self.pending_store_dirty.set(true);
        }
        was_dirty
    }

    pub fn store_succeeded(&self) {
        self.pending_store_dirty.set(false);
    }

    pub fn store_failed(&self) {
        if self.pending_store_dirty.replace(false) {
            self.dirty.set(true);
        }
    }
}

pub fn sanitize_loaded_snapshot(snapshot: &mut PrinterSnapshot) {
    snapshot.connected = false;
    snapshot.print.stage_code = None;
    snapshot.print.remaining_minutes = None;
    snapshot.print_error_code = None;
    snapshot.system_error_codes.clear();
    for group in &mut snapshot.slot_groups {
        group.temperature_c = None;
        group.humidity_percent = None;
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrinterStateFile {
    pub version: u32,
    #[serde(default, skip_serializing_if = "is_zero_revision")]
    pub revision: u64,
    pub printer_id: PrinterId,
    pub driver_kind: PrinterDriverKind,
    pub generic: PrinterSnapshot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver_private: Option<Value>,
}

fn is_zero_revision(revision: &u64) -> bool {
    *revision == 0
}

pub const PRINTER_STATE_FILE_VERSION: u32 = 1;

#[derive(Debug)]
pub enum PrinterPersistentStateLoadError {
    Parse(String),
    Other(String),
}

pub fn slot_in_snapshot_mut<'a>(snapshot: &'a mut PrinterSnapshot, slot_id: &SlotId) -> Option<&'a mut MaterialSlotSnapshot> {
    snapshot
        .slot_groups
        .iter_mut()
        .flat_map(|group| group.slots.iter_mut())
        .find(|slot| slot.id == *slot_id)
}

#[derive(Debug, Clone, PartialEq)]
pub struct PrinterPersistentStatePayload {
    pub path: String,
    pub contents: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SlotState {
    #[default]
    Unknown,
    Empty,
    Occupied,
    Reading,
    Ready,
    InTool,
    Loading,
    Unloading,
    Loaded,
    Error,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub enum PrinterFilament {
    #[default]
    Unknown,
    Known(PrinterFilamentInfo),
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct PrinterFilamentInfo {
    pub material_type: String,
    pub material_subtype: String,
    pub brand: String,
    pub color_name: String,
    pub color_codes: Vec<String>,
    pub slicer_filament: String,
    pub temps: FilamentTemps,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FilamentTemps {
    pub nozzle_min_c: Option<u32>,
    pub nozzle_max_c: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct PrintSnapshot {
    pub state: PrintState,
    pub job_name: Option<String>,
    pub progress_percent: Option<u8>,
    pub remaining_minutes: Option<u32>,
    pub current_layer: Option<u32>,
    pub total_layers: Option<u32>,
    #[serde(default)]
    pub stage_code: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PrintState {
    #[default]
    Unknown,
    Idle,
    Slicing,
    Preparing,
    Printing,
    Paused,
    Finished,
    Failed,
    Canceled,
}

// Keep immediate dispatch allocation-free. Channels that store commands should
// box the whole command so their buffers hold pointers instead of large values.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum PrinterCommand {
    Refresh,
    PrintControl(PrintControlCommand),
    AssignMaterialToSlot {
        slot_id: SlotId,
        spool: FullSpoolRecord,
        temps: FilamentTemps,
        mode: SlotAssignMode,
    },
    ClearSlot {
        slot_id: SlotId,
    },
    UnassignSpoolFromSlot {
        slot_id: SlotId,
    },
    DriverSpecific(DriverSpecificCommand),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrintControlCommand {
    Pause,
    Resume,
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SlotAssignMode {
    SpoolIdOnly,
    WritePrinterMaterial,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SlotConfigurationOutcome {
    Unchanged,
    MaterialUpdated,
    SpoolAssigned,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriverSpecificCommand {
    Bambu(crate::bambu::driver_specific::BambuDriverCommand),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriverSpecificQuery {
    Bambu(crate::bambu::driver_specific::BambuDriverQuery),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriverSpecificQueryResult {
    Bambu(crate::bambu::driver_specific::BambuDriverQueryResult),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrinterRuntimePersistenceRequest {
    pub printer_id: PrinterId,
    pub kind: PrinterRuntimePersistenceRequestKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrinterRuntimePersistenceRequestKind {
    StorePrintProject,
    StoreConsumeIndex { consume_store_counter: i32 },
    DeletePrintProject,
}

pub type PrinterRuntimePersistenceRequestChannel = Channel<NoopRawMutex, PrinterRuntimePersistenceRequest, 5>;
pub type PrinterRuntimePersistenceFuture = Pin<Box<dyn Future<Output = Result<(), String>>>>;

pub trait PrinterObserver {
    fn on_printer_event(&mut self, event: PrinterEvent);
}

pub trait PrinterDriver {
    fn id(&self) -> &PrinterId;
    fn kind(&self) -> PrinterDriverKind;
    fn display_name(&self) -> String;
    fn capabilities(&self) -> PrinterCapabilities;
    fn snapshot_state(&self) -> PrinterSnapshotState;
    fn snapshot(&self) -> PrinterSnapshot;
    fn dispatch(&mut self, command: PrinterCommand) -> PrinterResult<()>;
    fn is_current_slot_load(&self, _slot_id: &SlotId, _token: SlotLoadToken) -> bool {
        false
    }
    fn subscribe(&mut self, observer: Weak<RefCell<dyn PrinterObserver>>);
    fn start(&mut self, _framework: Rc<RefCell<Framework>>) {}
    fn acknowledge_slot_consumption_saved(&mut self, slot_id: &SlotId, consumed_since_load_saved_g: f32) -> PrinterResult<()> {
        let snapshot_state = self.snapshot_state();
        snapshot_state.try_update(true, |snapshot| {
            let slot = slot_in_snapshot_mut(snapshot, slot_id).ok_or_else(|| PrinterError::SlotNotFound(slot_id.clone()))?;
            slot.consumed_since_load_saved_g = consumed_since_load_saved_g;
            Ok(())
        })
    }
    fn pending_spool_consumption(&self) -> Vec<(String, f32)> {
        Vec::new()
    }
    fn uses_slot_consumption_debits(&self) -> bool {
        true
    }
    fn acknowledge_spool_consumption(&mut self, _spool_id: &str, _grams: f32) {}
    fn query_driver_specific(&self, query: DriverSpecificQuery) -> PrinterResult<DriverSpecificQueryResult> {
        Err(PrinterError::UnsupportedCommand(format!("{query:?}")))
    }
    fn persistent_state_path(&self) -> Option<String> {
        None
    }
    fn alternates_persistent_state(&self) -> bool {
        false
    }
    fn private_state_dirty(&self) -> bool {
        false
    }
    fn load_private_state(&mut self, _state: Option<Value>, _store: &Rc<Store>) -> Result<(), PrinterPersistentStateLoadError> {
        Ok(())
    }
    fn adjust_loaded_snapshot(&self, _snapshot: &mut PrinterSnapshot) {}
    fn persistent_state_restore_finished(&mut self) {}
    fn prepare_private_state_store(&mut self) -> Result<Option<Value>, String> {
        Ok(None)
    }
    fn private_state_store_succeeded(&mut self) {}
    fn restore_private_state_after_failed_store(&mut self) {}
    fn restore_runtime_state(&mut self, _framework: Rc<RefCell<Framework>>) -> Option<PrinterRuntimePersistenceFuture> {
        None
    }
    // Called instead of restore_runtime_state when there is no storage to restore from
    fn skip_runtime_state_restore(&mut self) {}
    fn handle_runtime_persistence_request(
        &mut self,
        _framework: Rc<RefCell<Framework>>,
        _request: PrinterRuntimePersistenceRequestKind,
    ) -> Option<PrinterRuntimePersistenceFuture> {
        None
    }
}

pub type PrinterResult<T> = Result<T, PrinterError>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PrinterError {
    UnsupportedCommand(String),
    PrinterUnavailable(String),
    SlotNotFound(SlotId),
    InvalidCommand(String),
    DriverError(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrinterEvent {
    pub printer_id: PrinterId,
    pub kind: PrinterEventKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PrinterEventKind {
    ConnectivityChanged { connected: bool },
    SnapshotChanged { change: PrinterChange, snapshot: Box<PrinterSnapshot> },
    SlotTagScanned { slot_id: SlotId, tag_id: String, only_spool_id: bool },
    MaterialSlotPresenceChanged { changes: Vec<MaterialSlotPresenceChange> },
    /// The driver did not identify a spool; the app may assign its staged spool.
    SlotStagingRequested {
        slot_id: SlotId,
        token: SlotLoadToken,
        /// A physical removal in the same update takes precedence over an overwritten ID.
        removed_spool_id: Option<String>,
    },
    /// Result of a driver's local configuration request, not a printer acknowledgement.
    SlotConfigurationFinished {
        slot_id: SlotId,
        spool_id: String,
        /// Only set for a live assignment that replaced a different ID.
        displaced_spool_id: Option<String>,
        result: PrinterResult<SlotConfigurationOutcome>,
    },
}

/// Identifies a particular load in a slot so delayed app work can check it is still current.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotLoadToken(u64);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MaterialSlotPresenceChange {
    pub slot_id: SlotId,
    pub change: MaterialSlotPresenceChangeKind,
    pub spool_id: Option<String>,
    /// For driver-managed assignment, this identifies the physical load. Otherwise the app handles insertion.
    pub load_token: Option<SlotLoadToken>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MaterialSlotPresenceChangeKind {
    Inserted,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PrinterChange {
    All,
    Slots,
}
