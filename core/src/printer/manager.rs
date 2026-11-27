use alloc::{boxed::Box, format, rc::Rc, string::String, vec::Vec};
use core::cell::RefCell;
use framework::{debug, framework::Framework};
use shared::gcode_analysis_task::GcodeAnalysisPool;

use crate::app_config::{FakePrinterConfig, SnapmakerU1PrinterConfig};
use crate::bambu::BambuPrinter;
use crate::store::Store;

use super::{
    DriverSpecificQuery, DriverSpecificQueryResult, PRINTER_STATE_FILE_VERSION, PrinterCapabilities, PrinterCommand, PrinterDriver, PrinterDriverKind, PrinterError,
    PrinterId, PrinterObserver, PrinterPersistentStateLoadError, PrinterPersistentStatePayload, PrinterResult, PrinterRuntimePersistenceFuture,
    PrinterRuntimePersistenceRequestKind, PrinterSnapshot, PrinterSnapshotState, PrinterStateFile, SlotId, bambu_adapter::BambuPrinterDriver,
    fake_driver::FakePrinterDriver, sanitize_loaded_snapshot, snapmaker_driver::SnapmakerU1PrinterDriver,
};

pub struct PrinterManager {
    printers: Vec<Box<dyn PrinterDriver>>,
    selected_index: Option<usize>,
    gcode_analysis_pool: Rc<GcodeAnalysisPool<{ crate::settings::MAX_NUM_PRINTERS }>>,
}

impl Default for PrinterManager {
    fn default() -> Self {
        Self {
            printers: Vec::new(),
            selected_index: None,
            gcode_analysis_pool: GcodeAnalysisPool::new(crate::settings::MAX_NUM_PRINTERS),
        }
    }
}

impl PrinterManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_bambu_printer(&mut self, printer: Rc<RefCell<BambuPrinter>>) {
        self.add_driver(Box::new(BambuPrinterDriver::new(printer, self.gcode_analysis_pool.clone())));
    }

    pub fn add_fake_printer(&mut self, name: Option<String>, config: &FakePrinterConfig) {
        let printer_number = self.printers.len() + 1;
        self.add_driver(Box::new(FakePrinterDriver::new(name, config, printer_number)));
    }

    pub fn add_snapmaker_u1_printer(&mut self, name: Option<String>, config: &SnapmakerU1PrinterConfig) -> PrinterResult<()> {
        let printer_number = self.printers.len() + 1;
        self.add_driver(Box::new(SnapmakerU1PrinterDriver::new(name, config, printer_number)?));
        Ok(())
    }

    fn add_driver(&mut self, driver: Box<dyn PrinterDriver>) {
        self.printers.push(driver);
        if self.selected_index.is_none() {
            self.selected_index = Some(0);
        }
    }

    pub fn len(&self) -> usize {
        self.printers.len()
    }

    pub fn set_selected_index(&mut self, index: usize) -> PrinterResult<()> {
        if index < self.printers.len() {
            self.selected_index = Some(index);
            Ok(())
        } else {
            Err(PrinterError::PrinterUnavailable(format!("printer index {index}")))
        }
    }

    pub fn snapshot_at(&self, index: usize) -> Option<PrinterSnapshot> {
        self.printers.get(index).map(|printer| printer.snapshot())
    }

    pub fn snapshot_state_at(&self, index: usize) -> Option<PrinterSnapshotState> {
        self.printers.get(index).map(|printer| printer.snapshot_state())
    }

    pub fn capabilities_at(&self, index: usize) -> Option<PrinterCapabilities> {
        self.printers.get(index).map(|printer| printer.capabilities())
    }

    pub fn query_driver_specific_at(&self, index: usize, query: DriverSpecificQuery) -> PrinterResult<DriverSpecificQueryResult> {
        self.printers
            .get(index)
            .ok_or_else(|| PrinterError::PrinterUnavailable(format!("printer index {index}")))?
            .query_driver_specific(query)
    }

    pub fn id_at(&self, index: usize) -> Option<PrinterId> {
        self.printers.get(index).map(|printer| printer.id().clone())
    }

    pub fn printer_number_at(&self, index: usize) -> Option<usize> {
        self.printers.get(index).map(|_| index + 1)
    }

    pub fn printer_number_by_id(&self, printer_id: &PrinterId) -> Option<usize> {
        self.index_by_id(printer_id).map(|index| index + 1)
    }

    pub fn index_by_id(&self, printer_id: &PrinterId) -> Option<usize> {
        self.printers.iter().position(|printer| printer.id() == printer_id)
    }

    pub fn dispatch_at(&mut self, index: usize, command: PrinterCommand) -> PrinterResult<()> {
        self.printers
            .get_mut(index)
            .ok_or_else(|| PrinterError::PrinterUnavailable(format!("printer index {index}")))?
            .dispatch(command)
    }

    pub fn dispatch_by_id(&mut self, printer_id: &PrinterId, command: PrinterCommand) -> PrinterResult<()> {
        self.printers
            .iter_mut()
            .find(|printer| printer.id() == printer_id)
            .ok_or_else(|| PrinterError::PrinterUnavailable(format!("printer id {}", printer_id.as_str())))?
            .dispatch(command)
    }

    pub fn reconcile_slot_on_connect_by_id(
        &mut self,
        printer_id: &PrinterId,
        slot_id: SlotId,
        spool: crate::spool_record::FullSpoolRecord,
        temps: super::FilamentTemps,
    ) -> PrinterResult<super::ReconnectSlotOutcome> {
        self.printers
            .iter_mut()
            .find(|printer| printer.id() == printer_id)
            .ok_or_else(|| PrinterError::PrinterUnavailable(format!("printer id {}", printer_id.as_str())))?
            .reconcile_slot_on_connect(slot_id, spool, temps)
    }

    pub fn finish_slot_reconciliation(&mut self, printer_id: &PrinterId, slot_id: &SlotId, generation: u64, expected_spool: Option<&str>) {
        if let Some(printer) = self.printers.iter_mut().find(|printer| printer.id() == printer_id) {
            printer.finish_slot_reconciliation(slot_id, generation, expected_spool);
        }
    }

    pub fn prepare_reconnect_assignment(&mut self, printer_id: &PrinterId, slot_id: &SlotId, spool_id: &str) {
        if let Some(printer) = self.printers.iter_mut().find(|printer| printer.id() == printer_id) {
            printer.prepare_reconnect_assignment(slot_id, spool_id);
        }
    }

    pub fn acknowledge_slot_consumption_saved_by_id(
        &mut self,
        printer_id: &PrinterId,
        slot_id: &SlotId,
        consumed_since_load_saved_g: f32,
    ) -> PrinterResult<()> {
        self.printers
            .iter_mut()
            .find(|printer| printer.id() == printer_id)
            .ok_or_else(|| PrinterError::PrinterUnavailable(format!("printer id {}", printer_id.as_str())))?
            .acknowledge_slot_consumption_saved(slot_id, consumed_since_load_saved_g)
    }

    pub fn pending_spool_consumption(&self) -> Vec<(PrinterId, String, f32)> {
        self.printers.iter().flat_map(|printer| {
            printer.pending_spool_consumption().into_iter().map(|(spool_id, grams)| (printer.id().clone(), spool_id, grams))
        }).collect()
    }

    pub fn acknowledge_spool_consumption(&mut self, printer_id: &PrinterId, spool_id: &str, grams: f32) {
        if let Some(printer) = self.printers.iter_mut().find(|printer| printer.id() == printer_id) {
            printer.acknowledge_spool_consumption(spool_id, grams);
        }
    }

    pub fn subscribe_at(&mut self, index: usize, observer: alloc::rc::Weak<RefCell<dyn PrinterObserver>>) -> PrinterResult<()> {
        self.printers
            .get_mut(index)
            .ok_or_else(|| PrinterError::PrinterUnavailable(format!("printer index {index}")))?
            .subscribe(observer);
        Ok(())
    }

    pub fn start_at(&mut self, index: usize, framework: Rc<RefCell<Framework>>) -> PrinterResult<()> {
        self.printers
            .get_mut(index)
            .ok_or_else(|| PrinterError::PrinterUnavailable(format!("printer index {index}")))?
            .start(framework);
        Ok(())
    }

    pub fn persistent_state_path_at(&self, index: usize) -> Option<String> {
        self.printers.get(index).and_then(|printer| printer.persistent_state_path())
    }

    pub fn alternates_persistent_state_at(&self, index: usize) -> bool {
        self.printers.get(index).is_some_and(|printer| printer.kind() == PrinterDriverKind::SnapmakerU1)
    }

    pub fn alternate_persistent_state_path(path: &str) -> String {
        match path.strip_suffix(".jsn") {
            Some(base) => format!("{base}.js2"),
            None => format!("{path}.js2"),
        }
    }

    pub fn persistent_state_restore_finished_at(&mut self, index: usize) {
        if let Some(printer) = self.printers.get_mut(index) {
            printer.persistent_state_restore_finished();
        }
    }

    pub fn persistent_state_paths(&self) -> Vec<(usize, PrinterId, String)> {
        self.printers
            .iter()
            .enumerate()
            .filter_map(|(index, printer)| printer.persistent_state_path().map(|path| (index, printer.id().clone(), path)))
            .collect()
    }

    pub fn load_persistent_state_at(&mut self, index: usize, state_json: &str, store: &Rc<Store>) -> Result<(), PrinterPersistentStateLoadError> {
        let driver = self
            .printers
            .get_mut(index)
            .ok_or_else(|| PrinterPersistentStateLoadError::Other(format!("Unknown printer index {index}")))?;
        let mut state = serde_json::from_str::<PrinterStateFile>(state_json)
            .map_err(|err| PrinterPersistentStateLoadError::Parse(format!("Failed to parse printer state: {err}")))?;
        if state.version != PRINTER_STATE_FILE_VERSION {
            return Err(PrinterPersistentStateLoadError::Other(format!(
                "Unsupported printer state version {}",
                state.version
            )));
        }
        if state.printer_id != *driver.id() {
            return Err(PrinterPersistentStateLoadError::Other(format!(
                "State file belongs to {}, not {}",
                state.printer_id.as_str(),
                driver.id().as_str()
            )));
        }
        if state.driver_kind != driver.kind() {
            return Err(PrinterPersistentStateLoadError::Other(format!(
                "State file has unexpected driver kind {:?}",
                state.driver_kind
            )));
        }
        if state.generic.id != state.printer_id {
            return Err(PrinterPersistentStateLoadError::Other(format!(
                "State file generic snapshot belongs to {}, not {}",
                state.generic.id.as_str(),
                state.printer_id.as_str()
            )));
        }
        if state.generic.kind != state.driver_kind {
            return Err(PrinterPersistentStateLoadError::Other(format!(
                "State file generic snapshot has unexpected driver kind {:?}",
                state.generic.kind
            )));
        }

        let removed_missing_spools = Self::clear_missing_spool_ids(&mut state.generic, store);
        driver.load_private_state(state.driver_private.take(), store)?;
        sanitize_loaded_snapshot(&mut state.generic);
        driver.adjust_loaded_snapshot(&mut state.generic);
        let snapshot_state = driver.snapshot_state();
        snapshot_state.replace_loaded_sanitized(state.generic);
        snapshot_state.persisted_revision.set(state.revision);
        if removed_missing_spools {
            snapshot_state.mark_dirty();
        }
        Ok(())
    }

    pub fn prepare_persistent_state_store_at(&mut self, index: usize) -> Result<Option<PrinterPersistentStatePayload>, String> {
        let printer_number = self.printer_number_at(index).ok_or_else(|| format!("Unknown printer index {index}"))?;
        let driver = &mut self.printers[index];
        let Some(path) = driver.persistent_state_path() else {
            return Ok(None);
        };
        let snapshot_state = driver.snapshot_state();
        let generic_dirty = snapshot_state.is_dirty();
        let private_dirty = driver.private_state_dirty();
        if !generic_dirty && !private_dirty {
            return Ok(None);
        }

        let driver_private = driver.prepare_private_state_store()?;
        if private_dirty && driver_private.is_none() {
            return Ok(None);
        }

        debug!("[{printer_number}] Dirty status: Generic({generic_dirty}), Private({private_dirty})");
        if driver.kind() == PrinterDriverKind::SnapmakerU1 && generic_dirty {
            debug!("[{printer_number}] Snapmaker U1 dirty status: slot data changed");
        }

        snapshot_state.begin_store();
        let revision = if driver.kind() == PrinterDriverKind::SnapmakerU1 {
            snapshot_state.persisted_revision.get() + 1
        } else {
            0
        };
        let path = if revision % 2 == 1 { Self::alternate_persistent_state_path(&path) } else { path };
        #[cfg(feature = "u1_consumption_logs")]
        if revision != 0 {
            debug!("TEMP: U1 {} preparing state revision {revision} at {path}", driver.id().as_str());
        }
        let state = PrinterStateFile {
            version: PRINTER_STATE_FILE_VERSION,
            revision,
            printer_id: driver.id().clone(),
            driver_kind: driver.kind(),
            generic: snapshot_state.clone_snapshot(),
            driver_private,
        };
        let contents = match serde_json::to_string(&state) {
            Ok(contents) => contents,
            Err(err) => {
                snapshot_state.store_failed();
                driver.restore_private_state_after_failed_store();
                return Err(format!("Failed to serialize printer state: {err}"));
            }
        };

        Ok(Some(PrinterPersistentStatePayload { path, contents }))
    }

    pub fn persistent_state_store_succeeded_at(&mut self, index: usize) -> Result<(), String> {
        let driver = self.printers.get_mut(index).ok_or_else(|| format!("printer index {index}"))?;
        let snapshot_state = driver.snapshot_state();
        if driver.kind() == PrinterDriverKind::SnapmakerU1 {
            snapshot_state.persisted_revision.set(snapshot_state.persisted_revision.get() + 1);
            #[cfg(feature = "u1_consumption_logs")]
            debug!("TEMP: U1 {} saved state revision {}", driver.id().as_str(), snapshot_state.persisted_revision.get());
        }
        snapshot_state.store_succeeded();
        driver.private_state_store_succeeded();
        Ok(())
    }

    pub fn restore_persistent_state_after_failed_store_at(&mut self, index: usize) -> Result<(), String> {
        let driver = self.printers.get_mut(index).ok_or_else(|| format!("printer index {index}"))?;
        driver.snapshot_state().store_failed();
        driver.restore_private_state_after_failed_store();
        Ok(())
    }

    pub fn prepare_runtime_state_restore_at(
        &mut self,
        index: usize,
        framework: Rc<RefCell<Framework>>,
    ) -> Result<Option<PrinterRuntimePersistenceFuture>, String> {
        let driver = self.printers.get_mut(index).ok_or_else(|| format!("printer index {index}"))?;
        Ok(driver.restore_runtime_state(framework))
    }

    pub fn prepare_runtime_persistence_request_by_id(
        &mut self,
        printer_id: &PrinterId,
        framework: Rc<RefCell<Framework>>,
        request: PrinterRuntimePersistenceRequestKind,
    ) -> Result<Option<PrinterRuntimePersistenceFuture>, String> {
        let driver = self
            .printers
            .iter_mut()
            .find(|printer| printer.id() == printer_id)
            .ok_or_else(|| format!("printer id {}", printer_id.as_str()))?;
        Ok(driver.handle_runtime_persistence_request(framework, request))
    }

    fn clear_missing_spool_ids(snapshot: &mut PrinterSnapshot, store: &Rc<Store>) -> bool {
        let mut changed = false;
        for slot in snapshot.slot_groups.iter_mut().flat_map(|group| group.slots.iter_mut()) {
            let Some(spool_id) = slot.spool_id.as_ref() else {
                continue;
            };
            if store.get_spool_by_id(spool_id).is_none() {
                slot.clear_spool_id();
                changed = true;
            }
        }
        changed
    }
}
