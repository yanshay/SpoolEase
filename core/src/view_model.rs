use core::cell::RefCell;
use core::cmp::max;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::{
    format,
    rc::{Rc, Weak},
    string::ToString,
    vec,
    vec::Vec,
};
use embassy_net::Stack;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::channel::Channel;
use embassy_time::{Duration, Instant, Timer, with_timeout};
use embedded_hal_bus::spi::ExclusiveDevice;
use embedded_sdmmc::asynchronous::LfnBuffer;
use esp_hal::gpio::AnyPin;
use hashbrown::{HashMap, HashSet};
use ndef_rs::NdefMessage;
use serde::{Deserialize, Serialize};
use shared::settings::OTA_TLS_CERTIFICATE;
use shared::types::{AppOtaTrain, WifiSignal};
use shared::utils::channel_send;
use slint::{ComponentHandle, Model, SharedString, ToSharedString};

use framework::prelude::*;
use framework::{
    framework::{FrameworkObserver, WebConfigMode, WifiSignalState},
    terminal::{self, TerminalObserver, term_mut},
};

use crate::api_types::{ApiPrinterSlot, ApiPrinterSlotGroup, ApiPrinterSlotsPrinter, ApiPrinterSlotsResponse};
use crate::app::{UiFilament, UiSlot, UiSlotDisplay, UiSlotGroup, UiSlotGroupKind, UiSlotState, UiSpoolRecord, UiSpoolRecordDisplay};
use crate::app_config::{BAMBU_COLOR_NAMES, BASE_FILAMENTS, BambuPrinterConfig, FILAMENT_BRAND_NAMES, PrinterDriverConfig};
use crate::app_ota::{AppOtaProduct, AppOtaRequest, AppOtaRequestChannel, AppOtaSource, app_ota_task};
use crate::bambu::bambu_api::GcodeState;
use crate::bambu::driver_specific::{
    BambuAddPressureAdvance, BambuDriverCommand, BambuDriverQuery, BambuDriverQueryResult, BambuPressureAdvanceEntry,
};
use crate::filament_staging::StagingOrigin;
use crate::printer::{
    self as printer_domain, DriverSpecificCommand, DriverSpecificQuery, DriverSpecificQueryResult, FilamentTemps, MaterialSlotPresenceChange,
    MaterialSlotPresenceChangeKind, PrintControlCommand, PrinterChange, PrinterCommand, PrinterEvent, PrinterEventKind, PrinterId,
    PrinterRuntimePersistenceRequestChannel, PrinterRuntimePersistenceRequestKind, SlotAssignMode, SlotConfigurationOutcome, SlotId, SlotLoadToken,
    manager::PrinterManager,
};
use crate::scale_reading::Reading;
use crate::scan_auto_weigh::{Feedback, PendingScanAutoWeigh};
use crate::settings::{DISPLAY_HEIGHT_PX, DISPLAY_WIDTH_PX, MAX_NUM_PRINTERS};
use crate::spool_record::{FullSpoolRecord, OriginData, SpoolRecord, SpoolRecordExt};
use crate::spool_scale::{self, ScaleSource, ScaleStatus, ScaleWeight, SpoolScaleObserver};
use crate::spools_storage::ManagedLocation;
use crate::ssdp::{SSDPPubSubChannel, ssdp_task};
use crate::store::{BackupMeta, FileMeta, Store, StoreObserver, store_safe_time_now};

use crate::tag_standards::{BAMBULAB_TAG_TYPE, BambuLabTag, OPENPRINTTAG_TAG_TYPE, OpenPrintTagTag, SNAPMAKER_TAG_TYPE, SnapmakerTag};
use crate::types::FilamentSupInfo;
use crate::{app_config::AppConfig, bambu, filament_staging::FilamentStaging};
use shared::spool_tag::{self, SpoolTagObserver, Status, TAG_PLACEHOLDER};

#[allow(dead_code)]
const EXTRA_DEBUG: bool = false;

const TRAYS_SPACING: u32 = 5; // from app.slint AppConsts
const TITLE_CHECKERBOARD_WIDTH: u32 = DISPLAY_WIDTH_PX;
const TITLE_CHECKERBOARD_HEIGHT: u32 = 40;
const TITLE_CHECKER_CELL_W: u32 = 8;
const TITLE_CHECKER_CELL_H: u32 = 8;
const COLOR_CHECKERBOARD_WIDTH: u32 = (DISPLAY_WIDTH_PX - 4 * TRAYS_SPACING) / 5;
const COLOR_CHECKERBOARD_HEIGHT: u32 = if DISPLAY_HEIGHT_PX == 480 { 210 } else { 160 };
const COLOR_CHECKER_CELL_W: u32 = 6;
const COLOR_CHECKER_CELL_H: u32 = 6;
const AMS_COLOR_CHECKERBOARD_WIDTH: u32 = (DISPLAY_WIDTH_PX - 4 * TRAYS_SPACING) / 5;
const AMS_COLOR_CHECKERBOARD_HEIGHT: u32 = 40;
const AMS_COLOR_CHECKER_CELL_W: u32 = 6;
const AMS_COLOR_CHECKER_CELL_H: u32 = 6;
const TITLE_CHECKER_LIGHT: (u8, u8, u8, u8) = (255, 255, 255, 255);
const TITLE_CHECKER_DARK: (u8, u8, u8, u8) = (204, 204, 204, 255);

#[derive(Clone, Copy, Eq, PartialEq, Hash)]
enum ControlPanelPillId {
    Wifi,
    ScaleWifi,
    NoTime,
}

const CONTROL_PANEL_PILL_ORDER: [ControlPanelPillId; 3] = [ControlPanelPillId::Wifi, ControlPanelPillId::ScaleWifi, ControlPanelPillId::NoTime];

fn scale_version_is_newer(available: &str, installed: &str) -> bool {
    match (semver::Version::parse(available), semver::Version::parse(installed)) {
        (Ok(available), Ok(installed)) => available > installed,
        _ => false,
    }
}

#[allow(unused_macros)]
macro_rules! debugex {
    ($($t:tt)*) => {
        if EXTRA_DEBUG {
            debug!($($t)*);
        }
    };
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PrintState {
    Unknown,
    Idle,
    Prepare,
    Slicing,
    Running,
    Pause,
    Finish,
    Failed,
    Canceled,
}
impl From<GcodeState> for PrintState {
    fn from(value: GcodeState) -> Self {
        match value {
            GcodeState::Unknown => PrintState::Unknown,
            GcodeState::IDLE => PrintState::Idle,
            GcodeState::SLICING => PrintState::Slicing,
            GcodeState::PREPARE => PrintState::Prepare,
            GcodeState::RUNNING => PrintState::Running,
            GcodeState::FINISH => PrintState::Finish,
            GcodeState::FAILED => PrintState::Failed,
            GcodeState::PAUSE => PrintState::Pause,
            GcodeState::Unsupported => PrintState::Unknown,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SpoolsSlotsKind {
    Ams,
    Ext,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlotSet {
    id: String,
    kind: SpoolsSlotsKind,
    name: String,
    short_name: String,
    driver_info: printer_domain::SlotGroupDriverInfo,
    slots: Vec<String>,
    temp: Option<f32>,
    humidity: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlotSetDisplayGroup {
    id: String,
    name: String,
    short_name: String,
    slot_set_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrinterInfo {
    printer_id: String,
    printer_kind: printer_domain::PrinterDriverKind,
    printer_name: String,
    printer_serial: String,
    connected: bool,
    num_ams: Option<u32>,
    print_state: PrintState,
    progress_percent: Option<i32>,
    remain_secs: Option<i32>,
    print_name: Option<String>,
    layer: Option<i32>,
    num_layers: Option<i32>,
    print_stage: Option<i32>,
    printer_activity: Option<i32>,
    print_error: Option<i32>,
    hms_errors: Vec<(i32, i32)>,
    num_extruders: u32,
    slots_sets: Vec<SlotSet>,
    slot_set_display_groups: Vec<SlotSetDisplayGroup>,
}

pub struct ViewModel {
    // Framework
    stack: Stack<'static>,
    ui_weak: slint::Weak<crate::app::AppWindow>,
    view_model: Option<Rc<RefCell<Self>>>,
    framework: Rc<RefCell<Framework>>,
    _terminal_view_model: Rc<RefCell<TerminalViewModel>>,
    // Application
    #[allow(dead_code)]
    app_config: Rc<RefCell<AppConfig>>,
    printer_manager: RefCell<PrinterManager>,
    spool_tag_model: Rc<RefCell<spool_tag::SpoolTag>>,
    spool_scale_model: Rc<RefCell<spool_scale::SpoolScale>>,
    pub filament_staging: Rc<RefCell<FilamentStaging>>,
    pub store: Rc<Store>,
    ui_selected_printer_id: Option<PrinterId>,
    ssdp_pub_sub: &'static SSDPPubSubChannel,
    app_async_tasks_channel: Rc<AppAsyncTasksChannel>,
    pub recently_added_spool_id: Option<String>,
    /// What the last quick-weight update overwrote, so its Undo button can put it back.
    weight_undo: Option<WeightUndo>,
    runtime_persistence_request_channel: Rc<PrinterRuntimePersistenceRequestChannel>,
    pub app_ota_request_channel: Rc<AppOtaRequestChannel>,
    pub scale_version: Option<String>,
    remote_scale_device_name: Option<String>,
    scan_auto_weigh_settle_timer: slint::Timer,
    no_time_pill_timer: slint::Timer,
    control_panel_pills: RefCell<HashMap<ControlPanelPillId, crate::app::ScrollPill>>,
    storage_search: RefCell<StorageSearchSession>,
}

#[derive(Clone)]
struct WeightUndo {
    spool_id: String,
    weight_current: Option<i32>,
    consumed_since_weight: f32,
}

pub trait StoreBackupPlaintextSink {
    type Error;

    async fn write_backup_chunk(&mut self, chunk: &[u8]) -> Result<(), Self::Error>;
}

pub struct StoreBackupGenerator {
    framework: Rc<RefCell<Framework>>,
    spoolease_console_ver: String,
}

impl StoreBackupGenerator {
    pub async fn write_plaintext<S: StoreBackupPlaintextSink>(&self, sink: &mut S) -> Result<(), S::Error> {
        info!("Data store backup started");
        let file_store = self.framework.borrow().file_store();
        let mut files: Vec<String> = Vec::new();
        let mut dirs: Vec<String> = Vec::new();
        dirs.push("/store".to_string());
        let mut lfn_buffer_storage = alloc::vec![0u8; 32];
        let mut lfn_buffer = LfnBuffer::new(lfn_buffer_storage.as_mut_slice());
        let backup_meta = BackupMeta {
            spoolease_console_ver: self.spoolease_console_ver.clone(),
        };
        let mut backup_meta_str = serde_json::to_string(&backup_meta).unwrap();
        backup_meta_str += "\n";
        sink.write_backup_chunk(backup_meta_str.as_bytes()).await?;

        while !dirs.is_empty() {
            let curr_dir_path = dirs.remove(0);
            {
                info!("Traversing directory: {curr_dir_path}");
                {
                    let mut file_store = file_store.lock().await;
                    match file_store.open_dir(&curr_dir_path, framework::sdcard_store::Mode::ReadOnly).await {
                        Ok(rawdir) => {
                            let dir = rawdir.to_directory(file_store.volume_mgr());
                            if let Err(e) = dir
                                .iterate_dir_lfn(&mut lfn_buffer, |dir_entry, long_name| {
                                    let dir_entry_name = if let Some(long_name) = long_name {
                                        long_name.to_string()
                                    } else {
                                        dir_entry.name.to_string()
                                    };
                                    if !dir_entry_name.starts_with(".") {
                                        let full_path = format!("{}/{}", curr_dir_path, dir_entry.name);
                                        if dir_entry.attributes.is_directory() {
                                            dirs.push(full_path);
                                        } else {
                                            files.push(full_path);
                                        }
                                    }
                                })
                                .await
                            {
                                error!("Error iterating directory {curr_dir_path} : {e:?}");
                            }
                            let rawdir = dir.to_raw_directory();
                            if let Err(e) = file_store.close_dir(rawdir).await {
                                error!("Error closing sdcard directory : {e:?}");
                            }
                        }
                        Err(_) => todo!(),
                    }
                }
                let mut buffer = Vec::<u8>::with_capacity(1024);

                for file_path in files.drain(..) {
                    info!("Backing up file {file_path}");
                    buffer.clear();
                    let file_content = {
                        let mut file_store = file_store.lock().await;
                        if let Ok(file_content) = file_store.read_file_str(&file_path).await {
                            file_content
                        } else {
                            error!("Error reading file {file_path}");
                            format!("Error reading file {file_path}")
                        }
                    };

                    let file_meta = FileMeta {
                        path: file_path,
                        length: file_content.len(),
                    };
                    let file_meta_str = serde_json::to_string(&file_meta).unwrap();
                    buffer.extend_from_slice(file_meta_str.as_bytes());
                    buffer.extend_from_slice("\n".as_bytes());
                    buffer.extend_from_slice(file_content.as_bytes());
                    buffer.extend_from_slice("\n".as_bytes());
                    sink.write_backup_chunk(&buffer).await?;
                }
            }
        }

        info!("Data store backup completed");
        Ok(())
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct SpoolEncodeCookie {
    spool_rec_id: String,
    encode_time: Option<i32>,
}

#[derive(Serialize, Deserialize, Clone)]
struct LocationEncodeCookie {
    location: String, // required for now just to identify the write was for a location tag
}

#[derive(Default)]
struct StorageSearchSession {
    spool_id: String,
    rack: Option<i32>,
    shown: HashSet<ManagedLocation>,
}

/// Max rows a 480x320 page can show alongside the "Enter Spool ID…" row.
/// See UPDATED_SCAN_PLAN.md §3 - raising this overflows the picker page.
const MAX_SPOOL_CANDIDATES: usize = 3;

/// Max stock rows any of the stock pages can show. Both the new-tag-scan picker and the staging
/// stocks page are laid out for three; anything past that is reported as "+N more".
const MAX_STOCK_MATCHES: usize = 3;

/// Rows for the SpoolPicker page plus the two counts the UI needs to label itself.
struct LinkCandidates {
    rows: slint::ModelRc<crate::app::UiSpoolMatch>,
    /// Full product-match total, before the cap - drives the "(N matching)" label.
    product_match_count: i32,
    /// Product matches dropped by the cap - drives the "+N more" note.
    match_overflow: i32,
    /// Stock records holding this same filament, newest first, capped at `MAX_STOCK_MATCHES`.
    stock_rows: slint::ModelRc<crate::app::UiStockMatch>,
    /// Full stock-match total, before the cap.
    stock_match_count: i32,
}

/// Why a spool is being offered, in the order the picker should prefer them.
/// Declaration order is load-bearing: the derived `Ord` is what ranks the rows,
/// and what picks the winner when one spool qualifies under several reasons.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CandidateReason {
    MatchesTag,
    LastScanned,
    JustAdded,
    Untagged,
}

impl CandidateReason {
    fn label(self) -> &'static str {
        match self {
            Self::MatchesTag => "matches tag",
            Self::LastScanned => "last scanned",
            Self::JustAdded => "just added",
            Self::Untagged => "untagged",
        }
    }

    /// Rows the user has a reason to expect in the list: show them greyed out with the
    /// reason, rather than dropping them and leaving the user hunting for the spool.
    fn show_when_blocked(self) -> bool {
        matches!(self, Self::MatchesTag | Self::LastScanned)
    }

    /// Rows that come from what the user just did rather than from the tag.
    /// One of these is always given a slot - see `build_link_candidates`.
    fn is_context(self) -> bool {
        matches!(self, Self::LastScanned | Self::JustAdded)
    }
}

impl ViewModel {
    pub fn store_backup_generator(&self) -> StoreBackupGenerator {
        StoreBackupGenerator {
            framework: self.framework.clone(),
            spoolease_console_ver: self.framework.borrow().settings.app_cargo_pkg_version.to_string(),
        }
    }

    fn normalize_hex_color(hex: &str) -> &str {
        hex.trim().trim_start_matches('#')
    }

    fn create_checkerboard_image(width: u32, height: u32, cell_w: u32, cell_h: u32) -> slint::Image {
        let width_usize = width as usize;
        let mut buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(width, height);
        let pixels = buffer.make_mut_slice();

        for y in 0..height as usize {
            for x in 0..width as usize {
                let x_block = x / cell_w as usize;
                let y_block = y / cell_h as usize;
                let use_light = (x_block + y_block).is_multiple_of(2);
                let (r, g, b, a) = if use_light { TITLE_CHECKER_LIGHT } else { TITLE_CHECKER_DARK };
                pixels[y * width_usize + x] = slint::Rgba8Pixel { r, g, b, a };
            }
        }

        slint::Image::from_rgba8(buffer)
    }

    fn create_title_checkerboard_image() -> slint::Image {
        Self::create_checkerboard_image(
            TITLE_CHECKERBOARD_WIDTH,
            TITLE_CHECKERBOARD_HEIGHT,
            TITLE_CHECKER_CELL_W,
            TITLE_CHECKER_CELL_H,
        )
    }

    fn create_color_checkerboard_image() -> slint::Image {
        Self::create_checkerboard_image(
            COLOR_CHECKERBOARD_WIDTH,
            COLOR_CHECKERBOARD_HEIGHT,
            COLOR_CHECKER_CELL_W,
            COLOR_CHECKER_CELL_H,
        )
    }

    fn create_ams_color_checkerboard_image() -> slint::Image {
        Self::create_checkerboard_image(
            AMS_COLOR_CHECKERBOARD_WIDTH,
            AMS_COLOR_CHECKERBOARD_HEIGHT,
            AMS_COLOR_CHECKER_CELL_W,
            AMS_COLOR_CHECKER_CELL_H,
        )
    }

    fn create_circular_checkerboard_image(diameter: u32, offset_x: i32, offset_y: i32) -> slint::Image {
        let width_usize = diameter as usize;
        let mut buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(diameter, diameter);
        let pixels = buffer.make_mut_slice();

        let radius = diameter as f32 / 2.0;
        let center = radius;
        let checker_cell_w = COLOR_CHECKER_CELL_W as i32;
        let checker_cell_h = COLOR_CHECKER_CELL_H as i32;

        for y in 0..diameter as usize {
            for x in 0..diameter as usize {
                let fx = x as f32 + 0.5;
                let fy = y as f32 + 0.5;
                let dx = fx - center;
                let dy = fy - center;
                let inside_circle = (dx * dx + dy * dy) <= (radius * radius);

                let pixel = if inside_circle {
                    let global_x = offset_x + x as i32;
                    let global_y = offset_y + y as i32;
                    let x_block = global_x.div_euclid(checker_cell_w);
                    let y_block = global_y.div_euclid(checker_cell_h);
                    let use_light = ((x_block + y_block) % 2) == 0;
                    let (r, g, b, a) = if use_light { TITLE_CHECKER_LIGHT } else { TITLE_CHECKER_DARK };
                    slint::Rgba8Pixel { r, g, b, a }
                } else {
                    slint::Rgba8Pixel { r: 0, g: 0, b: 0, a: 0 }
                };

                pixels[y * width_usize + x] = pixel;
            }
        }

        slint::Image::from_rgba8(buffer)
    }

    fn rgba_hex_to_slint_color(hex: &str) -> Option<slint::Color> {
        let hex = Self::normalize_hex_color(hex);
        if hex.len() < 8 {
            return None;
        }
        let rgba = u32::from_str_radix(&hex[..8], 16).ok()?;
        let r = (rgba >> 24) & 0xFF;
        let g = (rgba >> 16) & 0xFF;
        let b = (rgba >> 8) & 0xFF;
        let a = rgba & 0xFF;
        let argb = (a << 24) | (r << 16) | (g << 8) | b;
        Some(slint::Color::from_argb_encoded(argb))
    }

    fn ui_colors_from_color_codes(color_codes: &[String]) -> Vec<slint::Color> {
        color_codes
            .iter()
            .flat_map(|color_code| color_code.split(';'))
            .filter_map(Self::rgb_or_rgba_hex_to_slint_color)
            .collect()
    }

    fn rgb_or_rgba_hex_to_slint_color(hex: &str) -> Option<slint::Color> {
        let hex = Self::normalize_hex_color(hex);
        if hex.len() >= 8 {
            return Self::rgba_hex_to_slint_color(hex);
        }
        if hex.len() >= 6 {
            let rgb = u32::from_str_radix(&hex[..6], 16).ok()?;
            return Some(slint::Color::from_argb_encoded(0xFF000000 | rgb));
        }
        None
    }

    fn rgba_hex_has_alpha(hex: &str) -> bool {
        let hex = Self::normalize_hex_color(hex);
        if hex.len() < 8 {
            return false;
        }
        !hex[6..8].eq_ignore_ascii_case("FF")
    }

    fn color_codes_have_alpha(color_codes: &[String]) -> bool {
        color_codes
            .iter()
            .flat_map(|color_code| color_code.split(';'))
            .any(Self::rgba_hex_has_alpha)
    }

    pub fn new(
        // Framework
        stack: Stack<'static>,
        ui_weak: slint::Weak<crate::app::AppWindow>,
        framework: Rc<RefCell<Framework>>,
        // Application
        app_config: Rc<RefCell<AppConfig>>,
        spi_device: Option<
            ExclusiveDevice<esp_hal::spi::master::SpiDmaBus<'static, esp_hal::Async>, esp_hal::gpio::Output<'static>, embassy_time::Delay>,
        >,
        irq: Option<esp_hal::gpio::Input<'static>>,
        local_hx711_sck: Option<AnyPin<'static>>,
        local_hx711_dt: Option<AnyPin<'static>>,
    ) -> Rc<RefCell<ViewModel>> {
        let spawner = framework.borrow().spawner;
        // Setup Terminal
        let terminal_view_model = Rc::new(RefCell::new(TerminalViewModel {
            ui_weak: ui_weak.clone(),
            term_text: String::with_capacity(8192),
        }));
        let trait_for_terminal_rc: Rc<RefCell<dyn terminal::TerminalObserver>> = terminal_view_model.clone();
        let trait_for_terminal_weak: Weak<RefCell<dyn terminal::TerminalObserver>> = Rc::downgrade(&trait_for_terminal_rc);
        term_mut().subscribe(trait_for_terminal_weak);

        let printer_manager = RefCell::new(PrinterManager::new());
        framework.borrow().mdns_discovery.set_max_listeners(crate::settings::MAX_NUM_PRINTERS);

        // Initialize SpoolTag
        let spool_tag_model = if let (Some(spi_device), Some(irq)) = (spi_device, irq) {
            spool_tag::init(spi_device, irq, 1000, spawner)
        } else {
            spool_tag::init_disabled()
        };

        // Initialize ssdp
        let ssdp_pub_sub = mk_static!(SSDPPubSubChannel, SSDPPubSubChannel::new());
        spawner.spawn_heap(ssdp_task(framework.clone(), ssdp_pub_sub)).ok();

        // Initialize store
        let store = Store::new(framework.clone());

        // Initialize spool_scale_model
        let spool_scale_model = crate::spool_scale::init(
            framework.clone(),
            app_config.clone(),
            stack,
            spawner,
            ssdp_pub_sub,
            local_hx711_sck,
            local_hx711_dt,
        );

        let app_async_tasks_channel = Rc::new(AppAsyncTasksChannel::new());

        // Create the ViewModel
        let view_model = ViewModel {
            // Framework
            stack,
            ui_weak: ui_weak.clone(),
            view_model: None,
            framework: framework.clone(),
            _terminal_view_model: terminal_view_model, // used by Terminal with weak reference, hold it so it won't be released
            // Application
            printer_manager,
            spool_tag_model: spool_tag_model.clone(),
            spool_scale_model: spool_scale_model.clone(),
            app_config: app_config.clone(),
            filament_staging: Rc::new(RefCell::new(FilamentStaging::new(store.clone()))),
            store,
            ui_selected_printer_id: None,
            ssdp_pub_sub,
            app_async_tasks_channel,
            recently_added_spool_id: None,
            weight_undo: None,
            runtime_persistence_request_channel: Rc::new(PrinterRuntimePersistenceRequestChannel::new()),
            app_ota_request_channel: Rc::new(AppOtaRequestChannel::new()),
            scale_version: None,
            remote_scale_device_name: None,
            scan_auto_weigh_settle_timer: slint::Timer::default(),
            no_time_pill_timer: slint::Timer::default(),
            control_panel_pills: RefCell::new(HashMap::new()),
            storage_search: RefCell::default(),
        };
        let view_model_rc = Rc::new(RefCell::new(view_model));

        // hold a reference to itself to hand over to others, this is a 'memory leak' but object never gets destroyed so eaiser than weak reference
        view_model_rc.borrow_mut().view_model = Some(view_model_rc.clone());

        // Initialize
        view_model_rc.borrow_mut().init_framework_stuff();
        view_model_rc.borrow_mut().init_app_stuff();

        // later from main will be called the part that depends on sd_card only if sd_card initialized properly

        // Done
        view_model_rc
    }

    fn pill_color(rgb: u32) -> slint::Color {
        slint::Color::from_argb_encoded(0xFF000000 | rgb)
    }

    fn refresh_control_panel_pills(&self) {
        let pill_map = self.control_panel_pills.borrow();
        let pills: Vec<crate::app::ScrollPill> = CONTROL_PANEL_PILL_ORDER.iter().filter_map(|id| pill_map.get(id).cloned()).collect();

        self.ui_weak
            .unwrap()
            .global::<crate::app::AppState>()
            .set_control_panel_pills(slint::ModelRc::from(Rc::new(slint::VecModel::from(pills))));
    }

    fn set_control_panel_pill(&self, id: ControlPanelPillId, pill: crate::app::ScrollPill) {
        self.control_panel_pills.borrow_mut().insert(id, pill);
        self.refresh_control_panel_pills();
    }

    fn remove_control_panel_pill(&self, id: ControlPanelPillId) {
        if self.control_panel_pills.borrow_mut().remove(&id).is_some() {
            self.refresh_control_panel_pills();
        }
    }

    fn init_no_time_pill(&self) {
        if store_safe_time_now().is_some() {
            return;
        }

        self.set_control_panel_pill(
            ControlPanelPillId::NoTime,
            crate::app::ScrollPill {
                text: "No Time".into(),
                background: Self::pill_color(0xD32F2F),
                foreground: Self::pill_color(0xFFFFFF),
            },
        );

        let view_model = Rc::downgrade(self.view_model.as_ref().unwrap());
        self.no_time_pill_timer.start(slint::TimerMode::Repeated, core::time::Duration::from_secs(1), move || {
            if store_safe_time_now().is_some()
                && let Some(view_model) = view_model.upgrade()
            {
                let vm = view_model.borrow();
                vm.remove_control_panel_pill(ControlPanelPillId::NoTime);
                vm.no_time_pill_timer.stop();
            }
        });
    }

    fn wifi_signal_from_framework(signal: WifiSignalState) -> WifiSignal {
        match signal {
            WifiSignalState::Unknown => WifiSignal::Unknown,
            WifiSignalState::Disconnected => WifiSignal::Disconnected,
            WifiSignalState::ConnectedNoSignal => WifiSignal::ConnectedNoSignal,
            WifiSignalState::Connected(strength) => WifiSignal::Connected {
                rssi_dbm: strength.rssi_dbm,
                bars: strength.bars,
            },
        }
    }

    fn wifi_signal_pill(label: &str, signal: WifiSignal, show_disconnected: bool) -> Option<crate::app::ScrollPill> {
        let white = Self::pill_color(0xFFFFFF);
        let black = Self::pill_color(0x000000);
        let (text, background, foreground) = match signal {
            WifiSignal::Connected { bars, .. } => {
                let bars = bars.min(4);
                let (background, foreground) = match bars {
                    4 | 3 => (Self::pill_color(0x27AE60), white),
                    2 => (Self::pill_color(0xF2C94C), black),
                    1 => (Self::pill_color(0xF2994A), black),
                    _ => (Self::pill_color(0xEB5757), white),
                };
                (format!("{label}: {bars}/4"), background, foreground)
            }
            WifiSignal::ConnectedNoSignal => (format!("{label}: -/4"), Self::pill_color(0x607D8B), white),
            WifiSignal::Disconnected => {
                if show_disconnected {
                    (format!("{label}: Off"), Self::pill_color(0xD32F2F), white)
                } else {
                    return None;
                }
            }
            WifiSignal::Unknown => (format!("{label}: ?"), Self::pill_color(0x828282), white),
        };

        Some(crate::app::ScrollPill {
            text: SharedString::from(text.as_str()),
            background,
            foreground,
        })
    }

    fn update_wifi_signal_pill(&self, signal: WifiSignalState) {
        if let Some(pill) = Self::wifi_signal_pill("WiFi", Self::wifi_signal_from_framework(signal), true) {
            let unchanged = self
                .control_panel_pills
                .borrow()
                .get(&ControlPanelPillId::Wifi)
                .is_some_and(|current| current.text == pill.text);
            if !unchanged {
                self.set_control_panel_pill(ControlPanelPillId::Wifi, pill);
            }
        }
    }

    fn update_scale_wifi_signal_pill(&self, signal: WifiSignal) {
        if let Some(pill) = Self::wifi_signal_pill("Scale", signal, false) {
            let unchanged = self
                .control_panel_pills
                .borrow()
                .get(&ControlPanelPillId::ScaleWifi)
                .is_some_and(|current| current.text == pill.text);
            if !unchanged {
                self.set_control_panel_pill(ControlPanelPillId::ScaleWifi, pill);
            }
        } else {
            self.remove_control_panel_pill(ControlPanelPillId::ScaleWifi);
        }
    }

    fn ui_scale_source(source: ScaleSource) -> crate::app::SpoolScaleSource {
        match source {
            ScaleSource::Local => crate::app::SpoolScaleSource::Local,
            ScaleSource::Remote => crate::app::SpoolScaleSource::Remote,
        }
    }

    fn scale_source_from_ui(source: crate::app::SpoolScaleSource) -> ScaleSource {
        match source {
            crate::app::SpoolScaleSource::Local => ScaleSource::Local,
            crate::app::SpoolScaleSource::Remote => ScaleSource::Remote,
        }
    }

    fn ui_scale_status(status: ScaleStatus) -> crate::app::SpoolScaleState {
        match status {
            ScaleStatus::NotAvailable => crate::app::SpoolScaleState::NotAvailable,
            ScaleStatus::Unknown => crate::app::SpoolScaleState::Unknown,
            ScaleStatus::Uncalibrated => crate::app::SpoolScaleState::Uncalibrated,
            ScaleStatus::Disconnected => crate::app::SpoolScaleState::Disconnected,
            ScaleStatus::Connected => crate::app::SpoolScaleState::Connected,
            ScaleStatus::Empty => crate::app::SpoolScaleState::Empty,
            ScaleStatus::Loaded => crate::app::SpoolScaleState::Loaded,
        }
    }

    fn update_calibration_scale_ui(
        ui_app_state: &crate::app::AppState<'_>,
        spool_scale_model: &Rc<RefCell<spool_scale::SpoolScale>>,
        source: ScaleSource,
    ) {
        let source_state = spool_scale_model.borrow().source_state(source);
        ui_app_state.set_calibration_scale_source(Self::ui_scale_source(source));
        ui_app_state.set_calibration_scale_state(Self::ui_scale_status(source_state.state));
        ui_app_state.set_calibration_scale_raw_data(source_state.raw_data);
    }

    fn update_calibration_status_if_selected(&self, source: ScaleSource, status: ScaleStatus) {
        let ui = self.ui_weak.unwrap();
        let ui_app_state = ui.global::<crate::app::AppState>();
        if ui_app_state.get_calibration_scale_source() == Self::ui_scale_source(source) {
            ui_app_state.set_calibration_scale_state(Self::ui_scale_status(status));
        }
    }

    pub fn message_box(&self, title: &str, text: &str, text2: &str, status_type: crate::app::StatusType, timeout: i32) {
        let ui = self.ui_weak.unwrap();
        let ui_app_state: crate::app::AppState<'_> = ui.global::<crate::app::AppState>();
        ui_app_state.invoke_show_message_box(title.into(), text.into(), text2.into(), status_type, timeout);
        self.framework.borrow().undim_display();
    }

    pub fn init_only_if_sdcard_init_ok(&mut self) {
        // Subscribe before starting the store task so startup errors can be shown immediately.
        let trait_for_store_rc: Rc<RefCell<dyn StoreObserver>> = self.view_model.as_ref().unwrap().clone();
        let trait_for_store_weak: Weak<RefCell<dyn StoreObserver>> = Rc::downgrade(&trait_for_store_rc);
        self.store.subscribe(trait_for_store_weak);

        self.store.start(self.view_model.clone().unwrap());

        // Initialize Printers ///////////////////////////

        let mut default_printer_ui_index = None;
        let mut available_printers: Vec<crate::app::Printer> = Vec::new();

        let configured_printers = self.app_config.borrow().configured_printers.printers.clone();
        let configured_default_printer_id = self.app_config.borrow().configured_default_printer.printer_id.clone();
        let no_configured_printers = configured_printers.is_empty();

        for printer_config in configured_printers.iter() {
            let manager_index = self.printer_manager.borrow().len();
            let printer_number = manager_index + 1;
            if printer_number > MAX_NUM_PRINTERS {
                term_info!("Printers limit reached - max five printers supported");
                break;
            }

            match &printer_config.driver {
                PrinterDriverConfig::Bambu(bambu_config) => {
                    match bambu::init(
                        self.framework.clone(),
                        printer_number,
                        &printer_config.name,
                        bambu_config,
                        self.app_config.clone(),
                        self.ssdp_pub_sub,
                        self.runtime_persistence_request_channel.clone(),
                    ) {
                        Ok(bambu_printer_model) => {
                            self.printer_manager.borrow_mut().add_bambu_printer(bambu_printer_model.clone());
                            let printer_id = BambuPrinterConfig::printer_id_for_serial(&bambu_printer_model.borrow().printer_serial);
                            if default_printer_ui_index.is_none() && Some(&printer_id.0) == configured_default_printer_id.as_ref() {
                                default_printer_ui_index = Some(available_printers.len());
                            }
                            let capabilities = self.printer_manager.borrow().capabilities_at(manager_index).unwrap_or_default();
                            let printer = crate::app::Printer {
                                id: printer_id.0.to_shared_string(),
                                can_assign_slot: capabilities.material_slot_assign,
                                can_set_spool_id: capabilities.material_slot_set_spool_id,
                                can_clear_slot: capabilities.material_slot_clear,
                                can_unassign_slot: capabilities.material_slot_unassign_spool,
                                connected: false,
                                name: bambu_printer_model.borrow().printer_selector_name.to_shared_string(),
                                kind: crate::app::UiPrinterKind::Bambu,
                            };
                            available_printers.push(printer);

                            // notification from printer on events, should be treated for all printers,
                            // but selected printer should be considered as to what to update in the UI
                            if let Some(view_model_rc) = &self.view_model {
                                let trait_for_printer_rc: Rc<RefCell<dyn printer_domain::PrinterObserver>> = view_model_rc.clone();
                                let trait_for_printer_weak: Weak<RefCell<dyn printer_domain::PrinterObserver>> = Rc::downgrade(&trait_for_printer_rc);
                                if let Err(err) = self.printer_manager.borrow_mut().subscribe_at(manager_index, trait_for_printer_weak) {
                                    error!("Failed to subscribe generic printer observer: {err:?}");
                                }
                            }
                            if let Err(err) = self.printer_manager.borrow_mut().start_at(manager_index, self.framework.clone()) {
                                error!("Failed to start generic printer runtime: {err:?}");
                            }
                        }
                        Err(e) => {
                            term_info!("[{}] Error initializing printer: {}", printer_number, e);
                        }
                    }
                }
                PrinterDriverConfig::Fake(fake_config) => {
                    let Ok(printer_id) = fake_config.printer_id() else {
                        term_info!("[{}] Skipping fake printer with invalid config", printer_number);
                        continue;
                    };
                    self.printer_manager
                        .borrow_mut()
                        .add_fake_printer(printer_config.name.clone(), fake_config);
                    if let Some(view_model_rc) = &self.view_model {
                        let trait_for_printer_rc: Rc<RefCell<dyn printer_domain::PrinterObserver>> = view_model_rc.clone();
                        let trait_for_printer_weak: Weak<RefCell<dyn printer_domain::PrinterObserver>> = Rc::downgrade(&trait_for_printer_rc);
                        if let Err(err) = self.printer_manager.borrow_mut().subscribe_at(manager_index, trait_for_printer_weak) {
                            error!("Failed to subscribe generic printer observer: {err:?}");
                        }
                    }
                    if let Err(err) = self.printer_manager.borrow_mut().start_at(manager_index, self.framework.clone()) {
                        error!("Failed to start generic printer runtime: {err:?}");
                    }
                    let capabilities = self.printer_manager.borrow().capabilities_at(manager_index).unwrap_or_default();
                    if default_printer_ui_index.is_none() && Some(&printer_id.0) == configured_default_printer_id.as_ref() {
                        default_printer_ui_index = Some(available_printers.len());
                    }
                    available_printers.push(crate::app::Printer {
                        id: printer_id.0.to_shared_string(),
                        can_assign_slot: capabilities.material_slot_assign,
                        can_set_spool_id: capabilities.material_slot_set_spool_id,
                        can_clear_slot: capabilities.material_slot_clear,
                        can_unassign_slot: capabilities.material_slot_unassign_spool,
                        connected: true,
                        name: crate::app_config::FakePrinterConfig::configured_display_name(&printer_config.name).to_shared_string(),
                        kind: crate::app::UiPrinterKind::Fake,
                    });
                }
                PrinterDriverConfig::SnapmakerU1(config) => {
                    let Ok(printer_id) = config.printer_id() else {
                        term_info!("[{}] Skipping Snapmaker U1 printer with invalid config", printer_number);
                        continue;
                    };
                    if let Err(err) = self
                        .printer_manager
                        .borrow_mut()
                        .add_snapmaker_u1_printer(printer_config.name.clone(), config, self.store.clone(), self.app_config.clone())
                    {
                        term_info!("[{}] Error initializing Snapmaker U1 printer: {:?}", printer_number, err);
                        continue;
                    }
                    if let Some(view_model_rc) = &self.view_model {
                        let trait_for_printer_rc: Rc<RefCell<dyn printer_domain::PrinterObserver>> = view_model_rc.clone();
                        let trait_for_printer_weak: Weak<RefCell<dyn printer_domain::PrinterObserver>> = Rc::downgrade(&trait_for_printer_rc);
                        if let Err(err) = self.printer_manager.borrow_mut().subscribe_at(manager_index, trait_for_printer_weak) {
                            error!("Failed to subscribe generic printer observer: {err:?}");
                        }
                    }
                    if let Err(err) = self.printer_manager.borrow_mut().start_at(manager_index, self.framework.clone()) {
                        error!("Failed to start Snapmaker U1 printer runtime: {err:?}");
                    }
                    if default_printer_ui_index.is_none() && Some(&printer_id.0) == configured_default_printer_id.as_ref() {
                        default_printer_ui_index = Some(available_printers.len());
                    }
                    let snapshot = self.printer_manager.borrow().snapshot_at(manager_index).unwrap();
                    let capabilities = self.printer_manager.borrow().capabilities_at(manager_index).unwrap_or_default();
                    let selector_name = printer_config
                        .name
                        .as_deref()
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .unwrap_or(&snapshot.native_id);
                    available_printers.push(crate::app::Printer {
                        id: printer_id.0.to_shared_string(),
                        can_assign_slot: capabilities.material_slot_assign,
                        can_set_spool_id: capabilities.material_slot_set_spool_id,
                        can_clear_slot: capabilities.material_slot_clear,
                        can_unassign_slot: capabilities.material_slot_unassign_spool,
                        connected: false,
                        name: selector_name.to_shared_string(),
                        kind: crate::app::UiPrinterKind::Unknown,
                    });
                }
            }
        }

        if default_printer_ui_index.is_none() && !available_printers.is_empty() {
            default_printer_ui_index = Some(0);
        }

        let ui = self.ui_weak.unwrap();
        let ui_app_backend = ui.global::<crate::app::AppBackend>();
        let ui_app_state = ui.global::<crate::app::AppState>();
        let default_printer_id = default_printer_ui_index
            .and_then(|index| available_printers.get(index))
            .map(|printer| PrinterId::new(printer.id.to_string()));
        self.ui_selected_printer_id = default_printer_id.clone();
        if let Some(default_printer_id) = default_printer_id {
            let manager_index = self.printer_manager.borrow().index_by_id(&default_printer_id);
            if let Some(manager_index) = manager_index {
                let _ = self.printer_manager.borrow_mut().set_selected_index(manager_index);
            }
        }

        ui_app_state.set_title_checkerboard_bg(Self::create_title_checkerboard_image());
        ui_app_state.set_color_checkerboard_bg(Self::create_color_checkerboard_image());
        ui_app_state.set_ams_color_checkerboard_bg(Self::create_ams_color_checkerboard_image());

        if no_configured_printers || available_printers.is_empty() {
            ui_app_state.set_no_printers_configured(true);
        }

        let default_printer = default_printer_ui_index.map(|index| index as i32).unwrap_or(-1);
        let available_printers = slint::ModelRc::new(slint::VecModel::from(available_printers));
        ui_app_state.invoke_set_printers_info(available_printers, default_printer);
        ui_app_state.invoke_set_curr_printer(default_printer);
        self.update_slot_groups_from_selected_printer();

        let moved_ui = self.ui_weak.clone();
        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        // this select_printer handler CAN'T depend on printer because then it would need to change itself while running
        ui_app_backend.on_select_printer(move |selected_printer_id| {
            // First stored UI for this printer for when we switch back to it
            Self::perform_select_printer(moved_ui.clone(), moved_view_model.clone(), selected_printer_id.to_string());
        });

        if self.printer_manager.borrow().len() > 0 {
            self.framework
                .borrow()
                .spawner
                .spawn_heap(printers_scheduled_store_state_task(
                    self.framework.clone(),
                    self.view_model.clone().unwrap(),
                    self.store.clone(),
                ))
                .ok();
        }

        let has_consumption_tracking = {
            let printer_manager = self.printer_manager.borrow();
            (0..printer_manager.len()).any(|printer_index| printer_manager.capabilities_at(printer_index).unwrap_or_default().consumption_tracking)
        };

        if has_consumption_tracking {
            self.framework
                .borrow()
                .spawner
                .spawn_heap(store_printers_consume(self.view_model.clone().unwrap()))
                .ok();
        }

        let moved_view_model = self.view_model.clone().unwrap();
        ui_app_backend.on_link_tag_to_untagged_spool_id(move |tag_id, tag_type, spool_id, final_step| {
            let result = moved_view_model.borrow().dispatch_async_task(AppAsyncTaskRequest::LinkTagToSpool {
                tag_id: tag_id.into(),
                tag_type: tag_type.into(),
                spool_id: spool_id.into(),
                mode: LinkTagMode::ToUntaggedSpool,
                final_step,
            });
            if let Err(err) = result {
                let ui = moved_view_model.borrow().ui_weak.unwrap();
                let state = ui.global::<crate::app::AppState>();
                if state.get_control_state() == crate::app::ControlState::NewTagScan {
                    state.invoke_link_tag_to_spool_id_status(format!("Unable to start linking: {err}").into());
                }
            }
        });

        let moved_view_model = self.view_model.clone().unwrap();
        ui_app_backend.on_link_tag_to_tagged_spool_id(move |tag_id, tag_type, spool_id, final_step| {
            let result = moved_view_model.borrow().dispatch_async_task(AppAsyncTaskRequest::LinkTagToSpool {
                tag_id: tag_id.into(),
                tag_type: tag_type.into(),
                spool_id: spool_id.into(),
                mode: LinkTagMode::ToTaggedSpool,
                final_step,
            });
            if let Err(err) = result {
                let ui = moved_view_model.borrow().ui_weak.unwrap();
                let state = ui.global::<crate::app::AppState>();
                if state.get_control_state() == crate::app::ControlState::NewTagScan {
                    state.invoke_link_tag_to_spool_id_status(format!("Unable to start linking: {err}").into());
                }
            }
        });

        let moved_view_model = self.view_model.clone().unwrap();
        ui_app_backend.on_unlink_spool_from_all_tags(move |spool_id| {
            let _ = moved_view_model.borrow().dispatch_async_task(AppAsyncTaskRequest::UnLinkSpoolTags {
                spool_id: spool_id.into(),
                mode: UnlinkTagMode::AllTags,
            });
        });

        let moved_view_model = self.view_model.clone().unwrap();
        ui_app_backend.on_unlink_scanned_tag_from_spool(move |spool_id| {
            let _ = moved_view_model.borrow().dispatch_async_task(AppAsyncTaskRequest::UnLinkSpoolTags {
                spool_id: spool_id.into(),
                mode: UnlinkTagMode::ScannedTag,
            });
        });

        let moved_view_model = self.view_model.clone().unwrap();
        ui_app_backend.on_unlink_tag_from_spool(move |tag_id, spool_id| {
            let _ = moved_view_model.borrow().dispatch_async_task(AppAsyncTaskRequest::UnLinkSpoolTags {
                spool_id: spool_id.into(),
                mode: UnlinkTagMode::SpecificTag { tag_id: tag_id.into() },
            });
        });

        let moved_view_model = self.view_model.clone().unwrap();
        ui_app_backend.on_link_extra_tag_to_spool(move |tag_id, tag_type, spool_id| {
            moved_view_model.borrow().link_extra_tag(tag_id.as_str(), tag_type.as_str(), spool_id.as_str());
        });

        let moved_view_model = self.view_model.clone().unwrap();
        ui_app_backend.on_undo_spool_weight(move || {
            let _ = moved_view_model.borrow().dispatch_async_task(AppAsyncTaskRequest::UndoSpoolWeight);
        });

        let moved_view_model = self.view_model.clone().unwrap();
        ui_app_backend.on_set_spool_weight(move |spool_id, weight_current, weight_new, final_step, from_scale| {
            let vm = moved_view_model.borrow();
            vm.cancel_scan_auto_weigh();
            let source = if from_scale { vm.spool_scale_model.borrow().effective_state().source } else { None };
            let _ = vm.dispatch_async_task(AppAsyncTaskRequest::SetSpoolWeight {
                spool_id: spool_id.into(),
                weight_current,
                weight_new,
                final_step,
                trigger: WeighTrigger::Console(source),
            });
        });

        let moved_view_model = self.view_model.clone().unwrap();
        ui_app_backend.on_cancel_scan_auto_weigh(move || moved_view_model.borrow().cancel_scan_auto_weigh());

        let moved_filament_staging = self.filament_staging.clone();
        ui_app_backend.on_scan_auto_weigh_feedback(move || {
            Self::ui_scan_auto_weigh_feedback(moved_filament_staging.borrow().scan_auto_weigh.feedback(Instant::now().as_millis()))
        });

        let moved_view_model = self.view_model.clone().unwrap();
        ui_app_backend.on_encode_tag(move || {
            let view_model_borrow = moved_view_model.borrow();
            let filament_staging_borrow = view_model_borrow.filament_staging.borrow();
            let ui_borrow = view_model_borrow.ui_weak.unwrap();
            let ui = ui_borrow.global::<crate::app::AppState>();
            match filament_staging_borrow.spool_rec() {
                Some(spool_rec) => {
                    let store = view_model_borrow.store.clone();
                    // getting most updated spool_rec from store (not from staging in case changed)
                    let mut spool_rec = if let Some(spool_rec) = store.get_spool_by_id(&spool_rec.id) {
                        spool_rec
                    } else {
                        ui.invoke_encoding_failure(slint::format!("Spool {} not Found", spool_rec.id));
                        return false;
                    };
                    spool_rec.encode_time = store_safe_time_now();
                    let filament_sup_info = view_model_borrow.get_filament_info(&spool_rec.slicer_filament, Some(&spool_rec.material_type));
                    match spool_rec.to_tag_descriptor_s1(&filament_sup_info) {
                        Some(descriptor) => {
                            let spool_tag_borrow = view_model_borrow.spool_tag_model.borrow();
                            let spool_scale_borrow = view_model_borrow.spool_scale_model.borrow();
                            let encode_cookie = SpoolEncodeCookie {
                                spool_rec_id: spool_rec.id.clone(),
                                encode_time: spool_rec.encode_time,
                            };
                            let encode_cookie_str = serde_json::to_string(&encode_cookie).unwrap();
                            let allowed_uids: Vec<Vec<u8>> = spool_rec.linked_tag_ids().filter_map(|tag_id| hex::decode(tag_id).ok()).collect();
                            if !allowed_uids.is_empty() {
                                spool_tag_borrow.write_tag(&descriptor, Some(allowed_uids.clone()), encode_cookie_str.clone());
                                let _ = spool_scale_borrow.write_tag(&descriptor, Some(allowed_uids), encode_cookie_str);
                                true
                            } else {
                                ui.invoke_encoding_failure("Spool has no valid linked tag IDs".to_shared_string());
                                false
                            }
                        }
                        None => {
                            ui.invoke_encoding_failure("Failed to Create Tag Descriptor".to_shared_string());
                            false
                        }
                    }
                }
                None => {
                    ui.invoke_encoding_failure("Staging is Empty".to_shared_string());
                    false
                }
            }
        });
    }

    pub fn init_framework_stuff(&mut self) {
        // Subscribe to rust structs framework events
        let trait_for_framework_rc: Rc<RefCell<dyn FrameworkObserver>> = self.view_model.as_ref().unwrap().clone();
        let trait_for_framework_weak: Weak<RefCell<dyn FrameworkObserver>> = Rc::downgrade(&trait_for_framework_rc);
        self.framework.borrow_mut().subscribe(trait_for_framework_weak);

        let ui = self.ui_weak.unwrap();

        // Initialize UI FrameworkState with framework information
        let ui_framework_state = ui.global::<crate::app::FrameworkState>();
        ui_framework_state.set_display_width(DISPLAY_WIDTH_PX as f32);
        ui_framework_state.set_display_height(DISPLAY_HEIGHT_PX as f32);
        ui_framework_state.set_app_info(crate::app::AppInfo {
            name: env!("CARGO_PKG_NAME").into(),
            version: env!("CARGO_PKG_VERSION").into(),
        });
        if let Some(updater_version) = crate::app_ota::installed_updater_version() {
            ui_framework_state.set_updater_version(updater_version.into());
        }

        let wifi_signal = self.framework.borrow().wifi_signal();
        self.update_wifi_signal_pill(wifi_signal);

        // Register to UI (Slint) framework events (UI FrameworkBackend API's)
        let ui_framework_backend = ui.global::<crate::app::FrameworkBackend>();

        let framework = self.framework.clone();
        ui_framework_backend.on_reset_flash_wifi_credentials(move || {
            framework.borrow_mut().erase_stored_wifi_credentials();
            framework.borrow_mut().reset_device_safer(Some(Duration::from_secs(3)));
        });

        let framework = self.framework.clone();
        ui_framework_backend.on_reset_fixed_security_key(move || {
            let _ = framework.borrow_mut().set_fixed_key("");
        });

        let framework = self.framework.clone();
        let stack = self.stack;
        ui_framework_backend.on_start_web_config(move || {
            framework.borrow_mut().start_web_app(stack, WebConfigMode::STA);
        });

        let framework = self.framework.clone();
        ui_framework_backend.on_stop_web_config(move || {
            framework.borrow().stop_web_app();
        });

        let framework = self.framework.clone();
        ui_framework_backend.on_reset_device(move || {
            framework.borrow_mut().reset_device_safer(Some(Duration::from_secs(3)));
        });

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::FrameworkBackend>()
            .on_info(move |text| moved_view_model.borrow().ui_info(text.as_str()));

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::FrameworkBackend>()
            .on_debug(move |text| moved_view_model.borrow().ui_debug(text.as_str()));
    }

    pub fn init_app_stuff(&mut self) {
        self.init_no_time_pill();

        self.framework
            .borrow()
            .spawner
            .spawn_heap(app_async_task(self.view_model.clone().unwrap()))
            .ok();

        self.framework
            .borrow()
            .spawner
            .spawn_heap(app_ota_task(self.framework.clone(), self.view_model.clone().unwrap()))
            .ok();

        // Subscribe to rust spool_tag events
        let trait_for_spool_tag_rc: Rc<RefCell<dyn spool_tag::SpoolTagObserver>> = self.view_model.as_ref().unwrap().clone();
        let trait_for_spool_tag_weak: Weak<RefCell<dyn spool_tag::SpoolTagObserver>> = Rc::downgrade(&trait_for_spool_tag_rc);
        self.spool_tag_model.borrow_mut().subscribe(trait_for_spool_tag_weak);

        // Subscribe to rust spool_scale events
        let trait_for_spool_scale_rc: Rc<RefCell<dyn spool_scale::SpoolScaleObserver>> = self.view_model.as_ref().unwrap().clone();
        let trait_for_spool_scale_weak: Weak<RefCell<dyn spool_scale::SpoolScaleObserver>> = Rc::downgrade(&trait_for_spool_scale_rc);
        self.spool_scale_model.borrow_mut().subscribe(trait_for_spool_scale_weak);

        let ui = self.ui_weak.unwrap();
        let ui_app_backend = ui.global::<crate::app::AppBackend>();
        let ui_app_state = ui.global::<crate::app::AppState>();

        let moved_ui = self.ui_weak.clone();
        let moved_circle_checker_cache = Rc::new(RefCell::new(HashMap::<(i32, i32, i32), slint::Image>::new()));
        let moved_expected_circle_checker_key = Rc::new(RefCell::new(None::<(i32, i32, i32)>));
        let ensure_circle_checkerboard: Rc<dyn Fn(i32, i32, i32)> = Rc::new(move |diameter, offset_x, offset_y| {
            if diameter <= 0 {
                return;
            }
            let request_key = (diameter, offset_x, offset_y);
            {
                let mut expected_key = moved_expected_circle_checker_key.borrow_mut();
                if expected_key.is_none() {
                    *expected_key = Some(request_key);
                }
                expected_key
                    .as_ref()
                    .filter(|key| **key == request_key)
                    .expect(
                        "Circle checkerboard geometry changed after first request. This is unexpected for now; update cache/flow before allowing multiple sizes/offsets.",
                    );
            }
            let maybe_cached = moved_circle_checker_cache.borrow().get(&request_key).cloned();
            let checker_image = if let Some(image) = maybe_cached {
                image
            } else {
                let diameter_u32 = diameter as u32;
                let checker_image = Self::create_circular_checkerboard_image(diameter_u32, offset_x, offset_y);
                moved_circle_checker_cache.borrow_mut().insert(request_key, checker_image.clone());
                checker_image
            };
            moved_ui
                .unwrap()
                .global::<crate::app::AppState>()
                .set_circle_checkerboard_bg(checker_image);
        });
        let ensure_circle_checkerboard_for_callback = ensure_circle_checkerboard.clone();
        ui_app_backend.on_ensure_circle_checkerboard(move |diameter, offset_x, offset_y| {
            ensure_circle_checkerboard_for_callback(diameter, offset_x, offset_y);
        });

        // Catch up in case UI computed diameter before callback registration finished.
        let initial_circle_diameter = ui_app_state.get_circle_checkerboard_diameter();
        let initial_circle_offset_x = ui_app_state.get_circle_checkerboard_offset_x();
        let initial_circle_offset_y = ui_app_state.get_circle_checkerboard_offset_y();
        if initial_circle_diameter > 0 {
            ensure_circle_checkerboard(initial_circle_diameter, initial_circle_offset_x, initial_circle_offset_y);
        }

        // Register to UI(Slint) app UI events
        let moved_filament_staging = self.filament_staging.clone();
        let moved_ui = self.ui_weak.clone();
        ui_app_backend.on_clear_staging(move || {
            moved_filament_staging.borrow_mut().clear();
            moved_ui.unwrap().global::<crate::app::AppState>().invoke_empty_spool_staging();
        });

        let moved_spool_tag = self.spool_tag_model.clone();
        let moved_spool_scale = self.spool_scale_model.clone();
        ui_app_backend.on_read_tag_mode(move || {
            moved_spool_tag.borrow().read_tag();
            if let Err(err) = moved_spool_scale.borrow().read_tag() {
                error!("Error sending read_tag to scale : {err}");
            }
        });

        let moved_spool_tag = self.spool_tag_model.clone();
        let moved_framework = self.framework.clone();
        ui_app_backend.on_web_config_web_app(move || {
            // moved_app_config.borrow_mut().set_redirect_web_to_config();
            let borrowed_framework = moved_framework.borrow();
            let web_config_ip_url = &borrowed_framework.web_config_ip_url;
            let web_config_key = &borrowed_framework.web_config_key;
            let full_web_config_url = format!("{web_config_ip_url}/config#sk={web_config_key}");
            moved_spool_tag.borrow().emulate_tag(&full_web_config_url);
        });

        // Spool Scale
        let scale_available = self.app_config.borrow().is_scale_available();
        ui_app_state.set_remote_scale_configured(self.app_config.borrow().remote_scale_available());
        ui_app_state.set_local_scale_configured(self.app_config.borrow().local_scale_available());
        ui_app_state.set_spool_scale_show_source(self.app_config.borrow().show_scale_source_selection());
        if !scale_available {
            ui_app_state.set_spool_scale_state(crate::app::SpoolScaleState::NotAvailable);
        }
        let moved_spool_scale_model = self.spool_scale_model.clone();
        ui_app_backend.on_calibrate_scale(move |source, weight| {
            let source = Self::scale_source_from_ui(source);
            moved_spool_scale_model.borrow_mut().calibrate(source, weight);
        });

        let (local_can_calibrate, remote_status) = {
            let scales = self.spool_scale_model.borrow();
            (
                scales.source_state(ScaleSource::Local).state.can_calibrate(),
                scales.source_state(ScaleSource::Remote).state,
            )
        };
        ui_app_state.set_local_scale_can_calibrate(local_can_calibrate);
        ui_app_state.set_remote_scale_can_calibrate(remote_status.can_calibrate());
        ui_app_state.set_remote_scale_calibration_disconnected(remote_status == ScaleStatus::Disconnected);
        let calibration_source = if local_can_calibrate {
            ScaleSource::Local
        } else {
            ScaleSource::Remote
        };
        Self::update_calibration_scale_ui(&ui_app_state, &self.spool_scale_model, calibration_source);

        let moved_ui = self.ui_weak.clone();
        let moved_spool_scale_model = self.spool_scale_model.clone();
        ui_app_backend.on_select_calibration_scale_source(move |source| {
            let source = ViewModel::scale_source_from_ui(source);
            let ui = moved_ui.unwrap();
            let ui_app_state = ui.global::<crate::app::AppState>();
            ViewModel::update_calibration_scale_ui(&ui_app_state, &moved_spool_scale_model, source);
        });

        let effective_scale_state = self.spool_scale_model.borrow().effective_state();
        if let Some(source) = effective_scale_state.source {
            let ui_source = Self::ui_scale_source(source);
            match effective_scale_state.state {
                ScaleStatus::NotAvailable => ui_app_state.invoke_spool_scale_not_available(),
                ScaleStatus::Unknown => ui_app_state.invoke_spool_scale_unknown(ui_source),
                ScaleStatus::Connected => ui_app_state.invoke_spool_scale_connected(ui_source),
                ScaleStatus::Disconnected => ui_app_state.invoke_spool_scale_disconnected(ui_source),
                ScaleStatus::Uncalibrated => ui_app_state.invoke_spool_scale_uncalibrated(ui_source),
                ScaleStatus::Empty => ui_app_state.invoke_spool_scale_load_removed(ui_source),
                ScaleStatus::Loaded => {
                    let (weight, stable) = match effective_scale_state.weight {
                        ScaleWeight::Stable(weight) => (weight, true),
                        ScaleWeight::Unstable(weight) => (weight, false),
                        ScaleWeight::Unknown => (0, false),
                    };
                    ui_app_state.invoke_spool_scale_loaded(ui_source, weight, stable);
                }
            }
            ui_app_state.invoke_spool_scale_raw_samples_avg(ui_source, effective_scale_state.raw_data);
        }

        let moved_spool_scale_model = self.spool_scale_model.clone();
        ui_app_backend.on_get_connected_scale_info(move || {
            let connected_scale = &moved_spool_scale_model.borrow().connected_scale;
            if let Some(connected_scale) = connected_scale {
                let scale_name = match &connected_scale.0 {
                    Some(s) if !s.is_empty() => s.as_str(),
                    _ => "<Unnamed Scale/IP set w/o name>",
                };
                format!("{} - {}", connected_scale.1, scale_name).to_shared_string()
            } else {
                "<No Remote Scale Connected>".to_shared_string()
            }
        });

        let moved_spool_scale_model = self.spool_scale_model.clone();
        ui_app_backend.on_get_available_scales_info(move || {
            let available_scales = &moved_spool_scale_model.borrow().available_scales;
            let mut available_scales_res = Vec::<SharedString>::new();

            for scale in available_scales {
                let scale_name = match &scale.0 {
                    Some(s) if !s.is_empty() => s.as_str(),
                    _ => "<Unnamed Scale>",
                };
                available_scales_res.push(format!("{} - {}", scale.1, scale_name).to_shared_string());
            }
            slint::ModelRc::new(slint::VecModel::from(available_scales_res))
        });

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_get_spool_record_display(move |spool_id| moved_view_model.borrow().ui_get_spool_record_display(&spool_id));

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_get_spool_tag_definition_display(move |tag_definition_type, tag_definition_info, empty_spool_weight| {
                moved_view_model
                    .borrow()
                    .ui_get_spool_tag_definition_display(&tag_definition_type, &tag_definition_info, empty_spool_weight)
            });

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_get_slot_display(move |slot_id| moved_view_model.borrow().ui_get_slot_display(slot_id.as_str()));

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_spool_tag_count(move |spool_id| moved_view_model.borrow().ui_spool_tag_count(spool_id.as_str()));

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_staging_scanned_tag_id(move || moved_view_model.borrow().ui_staging_scanned_tag_id());

        let moved_view_model = self.view_model.clone().unwrap();
        ui_app_backend.on_can_link_spool_to_tag(move |spool_id, tag_id| {
            moved_view_model.borrow().ui_can_link_spool_to_tag(spool_id.as_str(), tag_id.as_str())
        });

        let moved_view_model = self.view_model.clone().unwrap();
        ui_app_backend.on_default_spool_type_is_low_temp(move |ty, info| {
            moved_view_model.borrow().default_spool_type_is_low_temp(ty.as_str(), info.as_str())
        });

        let moved_view_model = self.view_model.clone().unwrap();
        ui_app_backend.on_tag_spool_differences(move |ty, info, spool_id| {
            moved_view_model.borrow().ui_tag_spool_differences(ty.as_str(), info.as_str(), spool_id.as_str())
        });
        let moved_view_model = self.view_model.clone().unwrap();
        ui_app_backend.on_import_definition_tag_to_inventory(
            move |tag_id, tag_definition_type, tag_definition_info, empty_spool_weight, spool_is_full, deduct_stock_id| {
                moved_view_model.borrow().ui_import_definition_tag_to_inventory(
                    tag_id.as_str(),
                    tag_definition_type.as_str(),
                    tag_definition_info.as_str(),
                    empty_spool_weight,
                    spool_is_full,
                    deduct_stock_id.as_str(),
                )
            },
        );

        let moved_view_model = self.view_model.clone().unwrap();
        // `revision` only exists to make the slint binding re-evaluate after a stock changes.
        ui_app_backend.on_matching_stock_count(move |spool_id, _revision| moved_view_model.borrow().ui_matching_stock_count(spool_id.as_str()));

        let moved_view_model = self.view_model.clone().unwrap();
        ui_app_backend.on_get_matching_stocks(move |spool_id, _revision| moved_view_model.borrow().ui_get_matching_stocks(spool_id.as_str()));

        let moved_view_model = self.view_model.clone().unwrap();
        ui_app_backend.on_create_stock_from_spool(move |spool_id| moved_view_model.borrow().ui_create_stock_from_spool(spool_id.as_str()));

        let moved_view_model = self.view_model.clone().unwrap();
        ui_app_backend.on_adjust_stock_count(move |stock_id, delta| moved_view_model.borrow().ui_adjust_stock_count(stock_id.as_str(), delta));

        let moved_view_model = self.view_model.clone().unwrap();
        ui_app_backend.on_delete_stock(move |stock_id| moved_view_model.borrow().ui_delete_stock(stock_id.as_str()));

        let moved_view_model = self.view_model.clone().unwrap();
        ui_app_backend.on_discard_imported_spool(move |spool_id, restore_stock_id| {
            let _ = moved_view_model
                .borrow()
                .dispatch_async_task(AppAsyncTaskRequest::DiscardImportedSpool {
                    spool_id: spool_id.into(),
                    restore_stock_id: restore_stock_id.into(),
                });
        });

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_erase_tag(move |tag_id| moved_view_model.borrow().ui_erase_tag(tag_id.as_str()));

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_erase_staging_tag(move || moved_view_model.borrow().ui_erase_staging_tag());

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::FrameworkBackend>()
            .on_term_info(move |text| moved_view_model.borrow().ui_term_info(text.as_str()));

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_unassign_slot(move |slot_id| moved_view_model.borrow().ui_unassign_slot(slot_id.as_str()));

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_reset_slot(move |slot_id| moved_view_model.borrow().ui_reset_slot(slot_id.as_str()));

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_configure_slot_with_spool_id(move |slot_id, spool_id| {
                moved_view_model.borrow().ui_configure_slot_with_spool_id(slot_id.as_str(), &spool_id)
            });

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_set_staging_to_slot(move |slot_id| moved_view_model.borrow().ui_set_staging_to_slot(slot_id.as_str()));

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_ota_check_firmwares(move || moved_view_model.borrow().ui_ota_check_firmwares());

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_ota_update_firmware(move |product, train| moved_view_model.borrow_mut().ui_ota_update_firmware(&product, &train));

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_encode_location_tag(move || moved_view_model.borrow().ui_encode_location_tag());

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_update_actual_location(move |spool_id, location, message| {
                moved_view_model.borrow().ui_update_actual_location(&spool_id, &location, &message)
            });

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_get_storage_picker(move |spool_id| moved_view_model.borrow().ui_get_storage_picker(&spool_id));

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_suggest_storage_location(move |spool_id, rack_id| {
                moved_view_model.borrow().ui_suggest_storage_location(&spool_id, rack_id)
            });

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_suggest_another_storage_location(move |spool_id| moved_view_model.borrow().ui_suggest_another_storage_location(&spool_id));

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_confirm_suggested_storage_location(move |spool_id, location| {
                moved_view_model
                    .borrow()
                    .dispatch_async_task(AppAsyncTaskRequest::ConfirmSuggestedStorage { spool_id: spool_id.into(), location: location.into() })
                    .is_ok()
            });

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_storage_available_bays(move |rack_id| moved_view_model.borrow().ui_storage_range(rack_id, [0; 4], 0));

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_storage_available_shelves(move |rack_id, bay| moved_view_model.borrow().ui_storage_range(rack_id, [bay, 0, 0, 0], 1));

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_storage_available_positions(move |rack_id, bay, shelf| moved_view_model.borrow().ui_storage_range(rack_id, [bay, shelf, 0, 0], 2));

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_storage_available_containers(move |rack_id, bay, shelf, position| {
                moved_view_model.borrow().ui_storage_range(rack_id, [bay, shelf, position, 0], 3)
            });

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_storage_choice_allowed(move |rack_id, bay, shelf, position, container| {
                moved_view_model.borrow().store.storage_config.borrow().rack(rack_id)
                    .is_some_and(|rack| rack.picker_path_exists([bay, shelf, position, container]))
            });

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_storage_assigned_allowed(move |location| {
                moved_view_model.borrow().store.storage_config.borrow().allows_assigned_destination(&location)
            });

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_storage_location_str(move |rack_id, bay, shelf, position, container| {
                moved_view_model
                    .borrow()
                    .ui_storage_location_str(rack_id, bay, shelf, position, container)
            });

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_location_str_to_location(move |location_str| moved_view_model.borrow().ui_location_str_to_location(&location_str));

        let moved_view_model = self.view_model.as_ref().unwrap().clone();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppBackend>()
            .on_load_staging(move |spool_id| moved_view_model.borrow().ui_load_staging(&spool_id));
    }

    fn perform_select_printer(moved_ui: slint::Weak<crate::app::AppWindow>, moved_view_model: Rc<RefCell<ViewModel>>, selected_printer_id: String) {
        let ui = moved_ui.unwrap();
        let ui_app_state = ui.global::<crate::app::AppState>();
        let printer_id = PrinterId::new(selected_printer_id);

        let mut borrowed_view_model = moved_view_model.borrow_mut();
        let manager_index = borrowed_view_model.printer_manager.borrow().index_by_id(&printer_id);
        let Some(manager_index) = manager_index else {
            error!("Selected printer {} has no generic manager mapping", printer_id.as_str());
            return;
        };
        let selected_ui_index = borrowed_view_model.ui_index_for_printer_id(&printer_id).unwrap_or(-1);
        if borrowed_view_model.ui_selected_printer_id.as_ref() != Some(&printer_id) {
            ui_app_state.set_toolchanger_show_other(false);
        }
        ui_app_state.invoke_set_curr_printer(selected_ui_index);
        borrowed_view_model.ui_selected_printer_id = Some(printer_id);
        if let Err(err) = borrowed_view_model.printer_manager.borrow_mut().set_selected_index(manager_index) {
            error!("Failed to select printer at index {manager_index}: {err:?}");
        }
        borrowed_view_model.update_slot_groups_from_selected_printer();
    }

    fn selected_manager_index(&self) -> Option<usize> {
        self.ui_selected_printer_id
            .as_ref()
            .and_then(|printer_id| self.printer_manager.borrow().index_by_id(printer_id))
    }

    fn selected_printer_snapshot(&self) -> Option<(i32, usize, printer_domain::PrinterSnapshot)> {
        let manager_index = self.selected_manager_index()?;
        let snapshot = self.printer_manager.borrow().snapshot_at(manager_index)?;
        let current_printer = self
            .ui_selected_printer_id
            .as_ref()
            .and_then(|printer_id| self.ui_index_for_printer_id(printer_id))
            .unwrap_or(-1);
        Some((current_printer, manager_index, snapshot))
    }

    fn printer_snapshot_by_id(&self, printer_id: &PrinterId) -> Option<(usize, printer_domain::PrinterSnapshot)> {
        let printer_manager = self.printer_manager.borrow();
        let manager_index = printer_manager.index_by_id(printer_id)?;
        let snapshot = printer_manager.snapshot_at(manager_index)?;
        Some((manager_index, snapshot))
    }

    fn ui_index_for_manager_index(&self, manager_index: usize) -> Option<i32> {
        let printer_id = self.printer_manager.borrow().id_at(manager_index)?;
        self.ui_index_for_printer_id(&printer_id)
    }

    fn printer_id_for_manager_index(&self, manager_index: usize) -> Option<String> {
        self.printer_manager.borrow().id_at(manager_index).map(|printer_id| printer_id.0)
    }

    fn ui_index_for_printer_id(&self, printer_id: &PrinterId) -> Option<i32> {
        let ui = self.ui_weak.unwrap();
        let ui_printers = ui.global::<crate::app::AppState>().get_available_printers();
        for index in 0..ui_printers.row_count() {
            if let Some(printer) = ui_printers.row_data(index)
                && printer.id.as_str() == printer_id.as_str()
            {
                return Some(index as i32);
            }
        }
        None
    }

    fn slot_description_from_snapshot(snapshot: &printer_domain::PrinterSnapshot, slot_id: &str) -> String {
        snapshot
            .slot_groups
            .iter()
            .flat_map(|group| group.slots.iter())
            .find(|slot| slot.id.as_str() == slot_id)
            .map(|slot| slot.display_name.clone())
            .unwrap_or_else(|| slot_id.to_string())
    }

    fn assigned_slot_spool_id(&self, printer_id: &PrinterId, slot_id: &SlotId) -> Option<String> {
        let manager = self.printer_manager.borrow();
        let state = manager.snapshot_state_at(manager.index_by_id(printer_id)?)?;
        state.with_snapshot(|snapshot| {
            snapshot
                .slot_groups
                .iter()
                .flat_map(|group| &group.slots)
                .find(|slot| slot.id == *slot_id)
                .and_then(|slot| slot.spool_id.clone())
        })
    }

    fn dispatch_slot_assignment(
        &self, printer_id: &PrinterId, slot_id: &SlotId, spool: &FullSpoolRecord, temps: FilamentTemps, mode: SlotAssignMode,
    ) -> printer_domain::PrinterResult<Option<String>> {
        let displaced_spool_id = self.assigned_slot_spool_id(printer_id, slot_id).filter(|id| id != &spool.spool_rec.id);
        self.printer_manager.borrow_mut().dispatch_by_id(
            printer_id,
            PrinterCommand::AssignMaterialToSlot { slot_id: slot_id.clone(), spool: spool.clone(), temps, mode },
        )?;
        Ok(displaced_spool_id)
    }

    fn update_slot_groups_from_selected_printer(&self) {
        let selected_snapshot = self
            .ui_selected_printer_id
            .as_ref()
            .and_then(|printer_id| self.printer_snapshot_by_id(printer_id).map(|(_, snapshot)| snapshot));

        if let Some(snapshot) = &selected_snapshot {
            self.update_slot_groups_from_snapshot(snapshot);
        } else {
            let ui = self.ui_weak.unwrap();
            let ui_app_state = ui.global::<crate::app::AppState>();
            if ui_app_state.get_slot_groups_loading() {
                #[cfg(feature = "metrics")]
                // Start ui_redraw_request_to_draw_us before writing Slint data (that is known to cause a redraw for sure) due to (only) an MQTT update. Otherwise the metric will be wrong.
                framework::metrics::mark_ui_redraw_requested();
                ui_app_state.set_slot_groups_loading(false);
            }
            self.set_ui_slot_groups(Vec::new());
        }
    }

    fn update_slot_groups_from_snapshot(&self, snapshot: &printer_domain::PrinterSnapshot) -> bool {
        let ui = self.ui_weak.unwrap();
        let ui_app_state = ui.global::<crate::app::AppState>();
        let (layout, main_group_id, slot_count) = match &snapshot.display_layout {
            printer_domain::PrinterDisplayLayout::Standard => (crate::app::UiPrinterDisplayLayout::Standard, "", 0),
            printer_domain::PrinterDisplayLayout::OneLineSlots => (crate::app::UiPrinterDisplayLayout::OneLineSlots, "", 0),
            printer_domain::PrinterDisplayLayout::BambuToolchanger { main_group_id, slot_count } => (
                crate::app::UiPrinterDisplayLayout::BambuToolchanger,
                main_group_id.as_str(),
                *slot_count as i32,
            ),
        };
        let layout_changed = ui_app_state.get_printer_display_layout() != layout
            || ui_app_state.get_toolchanger_main_group_id().as_str() != main_group_id
            || ui_app_state.get_toolchanger_slot_count() != slot_count;
        if layout_changed {
            ui_app_state.set_printer_display_layout(layout);
            ui_app_state.set_toolchanger_main_group_id(main_group_id.into());
            ui_app_state.set_toolchanger_slot_count(slot_count);
            ui_app_state.set_toolchanger_show_other(false);
        }
        if !snapshot.slot_groups_known {
            if !ui_app_state.get_slot_groups_loading() {
                #[cfg(feature = "metrics")]
                // Start ui_redraw_request_to_draw_us before writing Slint data (that is known to cause a redraw for sure) due to (only) an MQTT update. Otherwise the metric will be wrong.
                framework::metrics::mark_ui_redraw_requested();
                ui_app_state.set_slot_groups_loading(true);
            }
            self.set_ui_slot_groups(Vec::new());
            return false;
        }

        if ui_app_state.get_slot_groups_loading() {
            #[cfg(feature = "metrics")]
            // Start ui_redraw_request_to_draw_us before writing Slint data (that is known to cause a redraw for sure) due to (only) an MQTT update. Otherwise the metric will be wrong.
            framework::metrics::mark_ui_redraw_requested();
            ui_app_state.set_slot_groups_loading(false);
        }
        if layout_changed || !self.ui_slot_groups_match_snapshot(snapshot, &ui_app_state.get_slot_groups()) {
            let groups = snapshot
                .slot_groups
                .iter()
                .map(|group| self.ui_slot_group_from_snapshot(group))
                .collect::<Vec<_>>();
            self.set_ui_slot_groups(groups);
            return true;
        }

        self.update_ui_slot_rows(snapshot, &ui_app_state.get_slot_groups())
    }

    fn ui_slot_groups_match_snapshot(&self, snapshot: &printer_domain::PrinterSnapshot, current_groups: &slint::ModelRc<UiSlotGroup>) -> bool {
        if current_groups.row_count() != snapshot.slot_groups.len() {
            return false;
        }

        for (group_index, snapshot_group) in snapshot.slot_groups.iter().enumerate() {
            let Some(current_group) = current_groups.row_data(group_index) else {
                return false;
            };
            if current_group.id.as_str() != snapshot_group.id
                || current_group.name.as_str() != snapshot_group.name
                || current_group.short_name.as_str() != snapshot_group.short_name
                || current_group.kind != Self::ui_slot_group_kind(snapshot_group.kind)
                || current_group.slots.row_count() != snapshot_group.slots.len()
            {
                return false;
            }

            for (slot_index, snapshot_slot) in snapshot_group.slots.iter().enumerate() {
                let Some(current_slot) = current_group.slots.row_data(slot_index) else {
                    return false;
                };
                if current_slot.id.as_str() != snapshot_slot.id.as_str() {
                    return false;
                }
            }
        }

        true
    }

    fn update_ui_slot_rows(&self, snapshot: &printer_domain::PrinterSnapshot, current_groups: &slint::ModelRc<UiSlotGroup>) -> bool {
        let mut row_updated = false;

        for (group_index, snapshot_group) in snapshot.slot_groups.iter().enumerate() {
            let Some(current_group) = current_groups.row_data(group_index) else {
                continue;
            };

            for (slot_index, snapshot_slot) in snapshot_group.slots.iter().enumerate() {
                let current_slot = current_group.slots.row_data(slot_index);
                let next_slot = self.ui_slot_from_snapshot(snapshot_slot, current_slot.as_ref());
                if current_slot.as_ref() != Some(&next_slot) {
                    #[cfg(feature = "metrics")]
                    // Start ui_redraw_request_to_draw_us before writing Slint data (that is known to cause a redraw for sure) due to (only) an MQTT update. Otherwise the metric will be wrong.
                    framework::metrics::mark_ui_redraw_requested();
                    current_group.slots.set_row_data(slot_index, next_slot);
                    row_updated = true;
                }
            }
        }

        row_updated
    }

    fn set_ui_slot_groups(&self, groups: Vec<UiSlotGroup>) {
        let primary_groups = groups
            .iter()
            .filter(|group| group.kind != UiSlotGroupKind::External)
            .cloned()
            .collect::<Vec<_>>();
        let external_groups = groups
            .iter()
            .filter(|group| group.kind == UiSlotGroupKind::External)
            .cloned()
            .collect::<Vec<_>>();
        let ui = self.ui_weak.unwrap();
        let ui_app_state = ui.global::<crate::app::AppState>();
        let main_group_id = ui_app_state.get_toolchanger_main_group_id();
        let toolchanger_main = groups.iter().find(|group| group.id == main_group_id).cloned();
        let toolchanger_others = primary_groups
            .iter()
            .filter(|group| group.id != main_group_id)
            .cloned()
            .collect::<Vec<_>>();
        if toolchanger_others.is_empty() {
            ui_app_state.set_toolchanger_show_other(false);
        }
        ui_app_state.set_toolchanger_main_group_available(toolchanger_main.is_some());
        ui_app_state.set_toolchanger_main_group(toolchanger_main.unwrap_or_default());
        ui_app_state.set_toolchanger_other_groups(slint::ModelRc::from(Rc::new(slint::VecModel::from(toolchanger_others))));

        #[cfg(feature = "metrics")]
        // Start ui_redraw_request_to_draw_us before writing Slint data (that is known to cause a redraw for sure) due to (only) an MQTT update. Otherwise the metric will be wrong.
        framework::metrics::mark_ui_redraw_requested();
        ui_app_state.set_slot_groups(slint::ModelRc::from(Rc::new(slint::VecModel::from(groups))));
        ui_app_state.set_primary_slot_groups(slint::ModelRc::from(Rc::new(slint::VecModel::from(primary_groups))));
        ui_app_state.set_external_slot_groups(slint::ModelRc::from(Rc::new(slint::VecModel::from(external_groups))));

        if ui_app_state.get_selected_primary_slot_group() >= ui_app_state.get_primary_slot_groups().row_count() as i32 {
            ui_app_state.set_selected_primary_slot_group(0);
        }
        if ui_app_state.get_displayed_external_slot_group() >= ui_app_state.get_external_slot_groups().row_count() as i32 {
            ui_app_state.set_displayed_external_slot_group(0);
        }
    }

    fn ui_pressure_advance(value: &str) -> SharedString {
        let (number, parenthesized) = match value.strip_prefix('(').and_then(|value| value.strip_suffix(')')) {
            Some(number) => (number, true),
            None => (value, false),
        };
        if let Ok(number) = number.parse::<f64>() {
            if number.is_finite() {
                let precision = if parenthesized { 3 } else { 4 };
                let formatted = format!("{number:.precision$}");
                let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
                let trimmed = if trimmed == "-0" { "0" } else { trimmed };
                return if parenthesized {
                    format!("({trimmed})").to_shared_string()
                } else {
                    trimmed.to_shared_string()
                };
            }
        }
        value.to_shared_string()
    }

    fn ui_slot_group_from_snapshot(&self, group: &printer_domain::SlotGroupSnapshot) -> UiSlotGroup {
        let slots = group.slots.iter().map(|slot| self.ui_slot_from_snapshot(slot, None)).collect::<Vec<_>>();
        UiSlotGroup {
            id: group.id.to_shared_string(),
            kind: Self::ui_slot_group_kind(group.kind),
            name: group.name.to_shared_string(),
            short_name: group.short_name.to_shared_string(),
            slots: slint::ModelRc::from(Rc::new(slint::VecModel::from(slots))),
        }
    }

    fn ui_slot_from_snapshot(&self, slot: &printer_domain::MaterialSlotSnapshot, current: Option<&UiSlot>) -> UiSlot {
        let (filament_state, filament_colors, filament_has_alpha, material) = match &slot.filament {
            printer_domain::PrinterFilament::Known(filament) => {
                let material = if filament.material_type.is_empty() {
                    filament.slicer_filament.as_str()
                } else {
                    filament.material_type.as_str()
                };
                (
                    crate::app::UiFilamentState::Known,
                    Self::non_empty_ui_colors(Self::ui_colors_from_color_codes(&filament.color_codes)),
                    Self::color_codes_have_alpha(&filament.color_codes),
                    material.to_shared_string(),
                )
            }
            printer_domain::PrinterFilament::Unknown => (
                crate::app::UiFilamentState::Unknown,
                Self::non_empty_ui_colors(Vec::new()),
                false,
                "???".to_shared_string(),
            ),
        };
        let (spool_colors, spool_has_alpha) = slot
            .spool_id
            .as_ref()
            .and_then(|spool_id| self.store.get_spool_by_id(spool_id))
            .map(|spool| {
                (
                    Self::ui_colors_from_color_codes(&spool.color_code),
                    Self::color_codes_have_alpha(&spool.color_code),
                )
            })
            .unwrap_or_default();
        let previous_spool_configurable = slot
            .previous_spool_id
            .as_ref()
            .and_then(|spool_id| self.store.get_spool_by_id(spool_id))
            .is_some_and(|spool| self.get_filament_info(&spool.slicer_filament, Some(&spool.material_type)).is_some());

        UiSlot {
            id: slot.id.as_str().to_shared_string(),
            name: if slot.short_name.is_empty() {
                slot.display_name.as_str()
            } else {
                slot.short_name.as_str()
            }
            .to_shared_string(),
            state: Self::ui_slot_state_from_slot_state(slot.state),
            state_label: Self::slot_state_label(slot.state).into(),
            filament: UiFilament {
                state: filament_state,
                colors: Self::ui_color_model_reusing_current(filament_colors, current.map(|slot| &slot.filament.colors)),
                material,
            },
            filament_has_alpha,
            spool_has_alpha,
            spool_colors: Self::ui_color_model_reusing_current(spool_colors, current.map(|slot| &slot.spool_colors)),
            k: Self::ui_pressure_advance(&slot.pressure_advance_value),
            k_meta: slot.pressure_advance_meta.to_shared_string(),
            tagged: slot.spool_id.is_some(),
            weight_display: self.weight_display_snapshot(slot).to_shared_string(),
            used_in_print: slot.used_in_print,
            spool_id: slot.spool_id.as_deref().unwrap_or_default().to_shared_string(),
            previous_spool_id: slot.previous_spool_id.as_deref().unwrap_or_default().to_shared_string(),
            previous_spool_configurable,
        }
    }

    fn non_empty_ui_colors(mut colors: Vec<slint::Color>) -> Vec<slint::Color> {
        if colors.is_empty() {
            colors.push(slint::Color::from_argb_encoded(0xFF000000));
        }
        colors
    }

    fn ui_color_model(colors: Vec<slint::Color>) -> slint::ModelRc<slint::Color> {
        slint::ModelRc::from(Rc::new(slint::VecModel::from(colors)))
    }

    fn ui_color_model_reusing_current(colors: Vec<slint::Color>, current: Option<&slint::ModelRc<slint::Color>>) -> slint::ModelRc<slint::Color> {
        // Slint compares ModelRc by the list object, not its rows. Reuse a list whose colors
        // have not changed so UiSlot == UiSlot can skip an unchanged row. Do the same for every
        // ModelRc field added to UiSlot or other displayed data that contains a Slint list.
        if let Some(current) = current
            && Self::ui_colors_match_model(&colors, current)
        {
            return current.clone();
        }

        Self::ui_color_model(colors)
    }

    fn ui_colors_match_model(colors: &[slint::Color], current: &slint::ModelRc<slint::Color>) -> bool {
        colors.len() == current.row_count() && colors.iter().enumerate().all(|(index, color)| current.row_data(index) == Some(*color))
    }

    fn ui_slot_group_kind(kind: printer_domain::SlotGroupKind) -> UiSlotGroupKind {
        match kind {
            printer_domain::SlotGroupKind::Mms => UiSlotGroupKind::InternalChanger,
            printer_domain::SlotGroupKind::External => UiSlotGroupKind::External,
            printer_domain::SlotGroupKind::Virtual => UiSlotGroupKind::Virtual,
            printer_domain::SlotGroupKind::Other => UiSlotGroupKind::Other,
        }
    }

    fn ui_slot_state_from_slot_state(state: printer_domain::SlotState) -> UiSlotState {
        match state {
            printer_domain::SlotState::Unknown | printer_domain::SlotState::Error => UiSlotState::Unknown,
            printer_domain::SlotState::Empty => UiSlotState::Empty,
            printer_domain::SlotState::Occupied => UiSlotState::Occupied,
            printer_domain::SlotState::Reading => UiSlotState::Reading,
            printer_domain::SlotState::Ready => UiSlotState::Ready,
            printer_domain::SlotState::InTool => UiSlotState::InTool,
            printer_domain::SlotState::Loading => UiSlotState::Loading,
            printer_domain::SlotState::Unloading => UiSlotState::Unloading,
            printer_domain::SlotState::Loaded => UiSlotState::Loaded,
        }
    }

    fn slot_state_label(state: printer_domain::SlotState) -> &'static str {
        match state {
            printer_domain::SlotState::Unknown => "Unknown",
            printer_domain::SlotState::Empty => "Empty",
            printer_domain::SlotState::Occupied => "Occupied",
            printer_domain::SlotState::Reading => "Reading",
            printer_domain::SlotState::Ready => "Ready",
            printer_domain::SlotState::InTool => "Staged",
            printer_domain::SlotState::Loading => "Loading",
            printer_domain::SlotState::Unloading => "Unloading",
            printer_domain::SlotState::Loaded => "Loaded",
            printer_domain::SlotState::Error => "Error",
        }
    }

    fn snapmaker_spool_record(&self, tag: &SnapmakerTag) -> Result<SpoolRecord, String> {
        let mut spool = tag.to_spool_rec()?;
        if !spool.material_type.is_empty() {
            let custom_match = {
                let config = self.app_config.borrow();
                config.custom_filaments.as_ref().and_then(|filaments| {
                    let mut reader = serde_csv_core::Reader::<512>::new();
                    filaments.lines().find_map(|line| {
                        let (row, _) = reader.deserialize::<(String, String, String, String, String)>(line.as_bytes()).ok()?;
                        let (id, name, _, _, material) = row;
                        let mut words = name.split_whitespace();
                        if !words.next().is_some_and(|word| word.eq_ignore_ascii_case("Snapmaker"))
                            || !words.next().is_some_and(|word| word.eq_ignore_ascii_case(&spool.material_type))
                            || (!material.is_empty() && !material.eq_ignore_ascii_case(&spool.material_type))
                        {
                            return None;
                        }
                        let remaining = words.collect::<Vec<_>>().join(" ");
                        let profile_subtype = remaining.split('@').next().unwrap_or("").trim();
                        if !profile_subtype.eq_ignore_ascii_case(&spool.material_subtype) {
                            return None;
                        }
                        Some(id)
                    })
                })
            };
            spool.slicer_filament = custom_match
                .or_else(|| {
                    self.get_filament_info("", Some(&spool.material_type))
                        .filter(|info| info.slicer_name.starts_with("Generic "))
                        .map(|info| info.slicer_code)
                        .or_else(|| {
                            let generic_name = format!("Generic {}", spool.material_type);
                            BASE_FILAMENTS.lines().find_map(|line| {
                                let mut fields = line.split(',');
                                let id = fields.next()?;
                                let name = fields.next()?;
                                fields.next()?;
                                fields.next()?;
                                let material = fields.next()?;
                                (name.eq_ignore_ascii_case(&generic_name) && material.eq_ignore_ascii_case(&spool.material_type))
                                    .then(|| id.to_string())
                            })
                        })
                })
                .unwrap_or_default();
        }
        Ok(spool)
    }

    fn get_filament_info(&self, search_code: &str, material: Option<&str>) -> Option<FilamentSupInfo> {
        self.app_config.borrow().filament_info(search_code, material)
    }

    fn ui_set_staging_to_slot(&self, slot_id: &str) {
        let ui_borrow = self.ui_weak.unwrap();
        let ui = ui_borrow.global::<crate::app::AppState>();
        let Some((_current_printer, manager_index, snapshot)) = self.selected_printer_snapshot() else {
            error!("No selected printer snapshot for generic slot assignment");
            return;
        };
        let capabilities = self.printer_manager.borrow().capabilities_at(manager_index).unwrap_or_default();
        let full_slot_description = Self::slot_description_from_snapshot(&snapshot, slot_id);

        if !snapshot.connected {
            ui.invoke_slot_operation_failed(
                "Configure".into(),
                full_slot_description.to_shared_string(),
                "Printer disconnected".to_shared_string(),
            );
            return;
        }
        if !capabilities.material_slot_assign {
            ui.invoke_slot_operation_failed(
                "Configure".into(),
                full_slot_description.to_shared_string(),
                "Material assignment unsupported".to_shared_string(),
            );
            return;
        }
        if !capabilities.material_slot_set_spool_id {
            ui.invoke_slot_operation_failed(
                "Configure".into(),
                full_slot_description.to_shared_string(),
                "Spool ID assignment unsupported".to_shared_string(),
            );
            return;
        }

        let full_spool_rec = {
            let filament_staging = self.filament_staging.borrow();
            let Some(full_spool_rec) = filament_staging.full_spool_rec().clone() else {
                return;
            };
            full_spool_rec
        };
        let Some(filament_info) = self.get_filament_info(&full_spool_rec.spool_rec.slicer_filament, Some(&full_spool_rec.spool_rec.material_type))
        else {
            ui.invoke_slot_operation_failed(
                "Configure".into(),
                full_slot_description.to_shared_string(),
                slint::format!("Spool {} Missing Required Information", full_spool_rec.spool_rec.id),
            );
            return;
        };

        let dispatch_result = self.dispatch_slot_assignment(
            &snapshot.id,
            &SlotId::new(slot_id),
            &full_spool_rec,
            FilamentTemps {
                nozzle_min_c: Some(filament_info.nozzle_temp_low as u32),
                nozzle_max_c: Some(filament_info.nozzle_temp_high as u32),
            },
            SlotAssignMode::WritePrinterMaterial,
        );

        match dispatch_result {
            Ok(displaced_spool_id) => {
                if !full_spool_rec.spool_rec.actual_location.is_empty() {
                    let mut spool_rec = Box::new(full_spool_rec.spool_rec.clone());
                    spool_rec.actual_location = String::new();
                    let _ = self.dispatch_async_task(AppAsyncTaskRequest::UpdateSpoolRec {
                        spool_rec,
                        message_box: None,
                    });
                }
                let staged_spool = self.finish_staging_slot_assignment(&snapshot.id, displaced_spool_id.as_deref(), None);
                self.update_slot_groups_from_selected_printer();
                let target_printer_id = self.printer_id_for_manager_index(manager_index).unwrap_or_default();
                ui.invoke_slot_update_succeeded(
                    "Configure".into(),
                    full_slot_description.to_shared_string(),
                    slot_id.into(),
                    target_printer_id.into(),
                    staged_spool,
                );
            }
            Err(err) => {
                ui.invoke_slot_operation_failed("Configure".into(), full_slot_description.to_shared_string(), slint::format!("{err:?}"));
            }
        }
    }

    fn ui_reset_slot(&self, slot_id: &str) {
        self.ui_dispatch_slot_command(
            slot_id,
            PrinterCommand::ClearSlot {
                slot_id: SlotId::new(slot_id),
            },
            |capabilities| capabilities.material_slot_clear,
            "Reset",
            "Slot reset unsupported",
        );
    }

    fn ui_unassign_slot(&self, slot_id: &str) {
        self.stage_unassigned_slot_if_possible(slot_id);
        self.ui_dispatch_slot_command(
            slot_id,
            PrinterCommand::UnassignSpoolFromSlot {
                slot_id: SlotId::new(slot_id),
            },
            |capabilities| capabilities.material_slot_unassign_spool,
            "Untag",
            "Slot untag unsupported",
        );
    }

    fn stage_unassigned_slot_if_possible(&self, slot_id: &str) {
        if self.has_staged_spool() {
            return;
        }

        let Some((_current_printer, _manager_index, snapshot)) = self.selected_printer_snapshot() else {
            return;
        };
        let spool_id = snapshot
            .slot_groups
            .iter()
            .flat_map(|group| group.slots.iter())
            .find(|slot| slot.id.as_str() == slot_id)
            .and_then(|slot| slot.spool_id.as_ref());
        if let Some(spool_id) = spool_id {
            self.stage_unloaded_spool_with_ext(spool_id);
        }
    }

    fn stage_unloaded_spool(&self, spool_id: &str) -> bool {
        if self.has_staged_spool() {
            return false;
        }
        let Some(spool_rec) = self.store.get_spool_by_id(spool_id) else {
            return false;
        };

        self.filament_staging.borrow_mut().set_spool_record(spool_rec, StagingOrigin::Unloaded);
        self.display_filament_staging(true);
        true
    }

    fn stage_unloaded_spool_with_ext(&self, spool_id: &str) -> bool {
        if self.stage_unloaded_spool(spool_id) {
            let _ = self.dispatch_async_task(AppAsyncTaskRequest::SetStagingRecExt {});
            true
        } else {
            false
        }
    }

    fn stage_replaced_slot_spool(&self, printer_id: &PrinterId, displaced_spool_id: Option<&str>) -> bool {
        let Some(spool_id) = displaced_spool_id else { return false };
        let enabled = self.app_config.borrow().configured_printers.stage_replaced_spools_enabled(printer_id);
        enabled && self.stage_unloaded_spool_with_ext(spool_id)
    }

    fn finish_staging_slot_assignment(&self, printer_id: &PrinterId, displaced_spool_id: Option<&str>, removed_spool_id: Option<&str>) -> bool {
        self.filament_staging.borrow_mut().clear();
        // A physical removal takes precedence and is not controlled by the replacement setting.
        let staged_removal = displaced_spool_id.is_some() && removed_spool_id.is_some_and(|id| self.stage_unloaded_spool_with_ext(id));
        let staged_spool = staged_removal || self.stage_replaced_slot_spool(printer_id, displaced_spool_id);
        if !staged_spool {
            self.ui_weak.unwrap().global::<crate::app::AppState>().invoke_empty_spool_staging();
        }
        staged_spool
    }

    fn ui_dispatch_slot_command(
        &self,
        slot_id: &str,
        command: PrinterCommand,
        supports: impl FnOnce(&printer_domain::PrinterCapabilities) -> bool,
        operation: &str,
        unsupported_message: &str,
    ) {
        let ui_borrow = self.ui_weak.unwrap();
        let ui = ui_borrow.global::<crate::app::AppState>();
        let Some((_current_printer, manager_index, snapshot)) = self.selected_printer_snapshot() else {
            error!("No selected printer snapshot for generic slot operation");
            return;
        };
        let capabilities = self.printer_manager.borrow().capabilities_at(manager_index).unwrap_or_default();
        let full_slot_description = Self::slot_description_from_snapshot(&snapshot, slot_id);

        if !snapshot.connected {
            ui.invoke_slot_operation_failed(
                operation.into(),
                full_slot_description.to_shared_string(),
                "Printer disconnected".to_shared_string(),
            );
            return;
        }
        if !supports(&capabilities) {
            ui.invoke_slot_operation_failed(
                operation.into(),
                full_slot_description.to_shared_string(),
                unsupported_message.to_shared_string(),
            );
            return;
        }

        let dispatch_result = { self.printer_manager.borrow_mut().dispatch_at(manager_index, command) };
        match dispatch_result {
            Ok(()) => {
                self.update_slot_groups_from_selected_printer();
                ui.invoke_slot_operation_succeeded(operation.into(), full_slot_description.to_shared_string());
            }
            Err(err) => {
                ui.invoke_slot_operation_failed(operation.into(), full_slot_description.to_shared_string(), slint::format!("{err:?}"));
            }
        }
    }

    fn ui_load_staging(&self, spool_id: &str) -> SharedString {
        if let Some(spool_rec) = self.store.get_spool_by_id(spool_id) {
            if spool_rec.spools_count <= 1 {
                self.filament_staging.borrow_mut().set_spool_record(spool_rec, StagingOrigin::Scanned);
                self.filament_staging.borrow_mut().set_scanned_tag_id(None);
                self.display_filament_staging(true);
                let _ = self.dispatch_async_task(AppAsyncTaskRequest::SetStagingRecExt {});
                SharedString::new()
            } else {
                SharedString::from("Can't load Stock")
            }
        } else {
            SharedString::from("Spool Not Found")
        }
    }

    fn ui_get_storage_picker(&self, spool_id: &str) -> crate::app::StoragePicker {
        let config = self.store.storage_config.borrow();
        let mut racks = config.racks().collect::<Vec<_>>();
        racks.sort_unstable_by_key(|(id, _)| *id);
        let occupancy = self.store.storage_occupancy(&config, spool_id);
        let excluded = HashSet::new();
        let can_find = |scope| occupancy.as_ref().is_some_and(|occupancy| occupancy.find(scope, &excluded).is_some());
        // Keep the compact picker to six tiles; automatic placement can still use any rack.
        let visible: Vec<_> = racks
            .into_iter()
            .take(6)
            .map(|(id, rack)| crate::app::StorageRackOption { id, name: rack.name.to_shared_string(), can_find: can_find(Some(id)) })
            .collect();
        crate::app::StoragePicker {
            can_find_anywhere: visible.iter().any(|rack| rack.can_find) || can_find(None),
            racks: slint::ModelRc::new(slint::VecModel::from(visible)),
        }
    }

    fn ui_suggest_storage_location(&self, spool_id: &str, rack_id: i32) -> crate::app::StorageSuggestion {
        *self.storage_search.borrow_mut() = StorageSearchSession {
            spool_id: spool_id.to_string(),
            rack: (rack_id > 0).then_some(rack_id),
            shown: HashSet::new(),
        };
        self.ui_suggest_another_storage_location(spool_id)
    }

    fn ui_suggest_another_storage_location(&self, spool_id: &str) -> crate::app::StorageSuggestion {
        let search = &mut *self.storage_search.borrow_mut();
        if search.spool_id != spool_id {
            return crate::app::StorageSuggestion::default();
        }
        let config = self.store.storage_config.borrow();
        let Some(occupancy) = self.store.storage_occupancy(&config, spool_id) else {
            return crate::app::StorageSuggestion::default();
        };
        let Some(location) = occupancy.find(search.rack, &search.shown) else {
            return crate::app::StorageSuggestion::default();
        };
        search.shown.insert(location);
        crate::app::StorageSuggestion {
            location: location.encode().into(),
            has_alternative: occupancy.find(search.rack, &search.shown).is_some(),
        }
    }

    fn ui_storage_range(&self, rack_id: i32, path: [i32; 4], axis: usize) -> crate::app::StorageRange {
        let storage_config = self.store.storage_config.borrow();
        let (max, count, only) = storage_config.rack(rack_id).map_or((0, 0, 0), |rack| rack.picker_range(path, axis));
        crate::app::StorageRange { max, count, only }
    }

    fn ui_storage_location_str(&self, rack_id: i32, bay: i32, shelf: i32, position: i32, container: i32) -> SharedString {
        if !self.store.storage_config.borrow().rack(rack_id)
            .is_some_and(|rack| rack.picker_destination([bay, shelf, position, container]))
        {
            return SharedString::new();
        }

        let mut location = format!("#R:{rack_id}");
        if bay > 0 {
            location.push_str(&format!("/B:{bay}"));
        }
        if shelf > 0 {
            location.push_str(&format!("/S:{shelf}"));
        }
        if position > 0 {
            location.push_str(&format!("/P:{position}"));
        }
        if container > 0 {
            location.push_str(&format!("/C:{container}"));
        }
        location.to_shared_string()
    }

    fn ui_location_str_to_location(&self, location_str: &str) -> crate::app::Location {
        let mut location = crate::app::Location::default();

        if let Some(input) = location_str.strip_prefix('#') {
            for segment in input.split('/') {
                if let Some((key, value_str)) = segment.split_once(':')
                    && let Ok(value) = value_str.parse::<i32>()
                {
                    match key {
                        "R" => {
                            location.rack = value;
                            if let Some(rack) = self.store.storage_config.borrow().rack_config.get(value_str) {
                                location.rack_name = rack.name.to_shared_string();
                            } else {
                                location.rack_name = value_str.into();
                            }
                        }
                        "B" => location.bay = value,
                        "S" => location.shelf = value,
                        "P" => location.position = value,
                        "C" => location.container = value,
                        _ => (),
                    }
                }
            }
        } else {
            location.free_text = location_str.strip_prefix('@').unwrap_or(location_str).into();
        }
        location
    }

    fn ui_update_actual_location(&self, spool_id: &str, location: &str, message: &str) {
        let store = self.store.clone();
        if let Some(mut spool_rec) = store.get_spool_by_id(spool_id).map(Box::new) {
            spool_rec.actual_location = location.to_string();
            let message_box = Some(MessageBox {
                title: "Storage Notice".to_string(),
                text: message.to_string(),
                text2: "".to_string(),
                timeout: -1,
            });
            let _ = self.dispatch_async_task(AppAsyncTaskRequest::UpdateSpoolRec { spool_rec, message_box });
        } else {
            self.message_box(
                "Unexpected Internal Error",
                &format!("Spool {}  not Found", spool_id),
                "",
                crate::app::StatusType::Error,
                0,
            );
        }
    }

    fn ui_encode_location_tag(&self) {
        const LOCATION_URL_PREFIX_V1: &str = "https://tag.spoolease.io/L1/";
        let spool_tag_borrow = self.spool_tag_model.borrow();
        let descriptor = format!("{LOCATION_URL_PREFIX_V1}?TG={TAG_PLACEHOLDER}");
        let encode_cookie = LocationEncodeCookie { location: String::new() };
        let encode_cookie_str = serde_json::to_string(&encode_cookie).unwrap();
        spool_tag_borrow.write_tag(&descriptor, None, encode_cookie_str);
    }

    pub fn console_version(&self) -> String {
        self.framework.borrow().settings.app_cargo_pkg_version.to_string()
    }

    pub fn remote_scale_connected(&self) -> bool {
        self.spool_scale_model.borrow().remote_device_connected
    }

    pub fn prepare_web_console_ota(&self) {
        self.ui_weak
            .unwrap()
            .global::<crate::app::FrameworkState>()
            .set_ota_allow_close_during_update(false);
    }

    pub fn request_web_firmware_update(&self, product: &str, train: &str, name: Option<&str>) -> Result<(), String> {
        let source = match (train, name) {
            ("release", None) => AppOtaSource::Train(AppOtaTrain::Stable),
            ("beta", None) => AppOtaSource::Train(AppOtaTrain::Unstable),
            ("debug", None) => AppOtaSource::Train(AppOtaTrain::Debug),
            ("oneoff", Some(name))
                if !name.is_empty() && name.len() <= 64 && name.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.')) =>
            {
                AppOtaSource::Oneoff(format!("{name}.toml"))
            }
            ("oneoff", _) => return Err("Update name must contain 1–64 letters, numbers, periods, hyphens or underscores".to_string()),
            ("release" | "beta" | "debug", Some(_)) => return Err("Only one-off updates accept an update name".to_string()),
            _ => return Err("Unknown update train".to_string()),
        };
        self.queue_firmware_update(product, source, true)
    }

    fn queue_firmware_update(&self, product: &str, source: AppOtaSource, from_web: bool) -> Result<(), String> {
        match product {
            "console" => self
                .app_ota_request_channel
                .try_send(AppOtaRequest::UpdateConsole { source, from_web })
                .map_err(|_| "Could not queue console update".to_string()),
            "scale" => {
                let scale = self.spool_scale_model.borrow();
                if !scale.remote_device_connected {
                    return Err("Remote scale is not connected".to_string());
                }
                if self.app_config.borrow().scale_encryption_key.borrow().is_empty() {
                    return Err("Scale security key is not configured".to_string());
                }
                let (domain, path, filename) = source.manifest(AppOtaProduct::Scale);
                scale.update_firmware(domain, path, filename, OTA_TLS_CERTIFICATE)
            }
            _ => Err("Unknown update device".to_string()),
        }
    }

    fn ui_ota_update_firmware(&mut self, product: &str, train: &str) {
        let train = match train {
            "stable" => AppOtaTrain::Stable,
            "unstable" => AppOtaTrain::Unstable,
            "debug" => AppOtaTrain::Debug,
            _ => {
                error!("Internal Error: unsupported train {train} in request to update");
                return;
            }
        };
        if let Err(message) = self.queue_firmware_update(product, AppOtaSource::Train(train), false) {
            self.on_ota_failed(&message);
        }
    }

    fn ui_ota_check_firmwares(&self) {
        channel_send(&self.app_ota_request_channel, AppOtaRequest::CheckOta {});
    }

    fn ui_configure_slot_with_spool_id(&self, slot_id: &str, spool_id: &str) {
        let Some((_current_printer, _manager_index, snapshot)) = self.selected_printer_snapshot() else {
            error!("No selected printer snapshot for slot reconfigure");
            return;
        };
        let _ = self.dispatch_async_task(AppAsyncTaskRequest::ConfigureSlotWithSpool {
            printer_id: snapshot.id,
            slot_id: SlotId::new(slot_id),
            spool_id: spool_id.to_string(),
            only_spool_id: false,
        });
    }
    fn ui_term_info(&self, text: &str) {
        self._terminal_view_model.borrow_mut().on_add_text(text);
    }
    fn ui_info(&self, text: &str) {
        info!("{}", text);
    }
    fn ui_debug(&self, text: &str) {
        debug!("{}", text);
    }

    fn ui_erase_staging_tag(&self) -> bool {
        let filament_staging_borrow = self.filament_staging.borrow();
        if let Some(spool_rec) = filament_staging_borrow.spool_rec() {
            if !spool_rec.has_valid_tag_id() {
                // no tags for this spool
                error!("Received to erase staging tag when spool is not tagged");
                let ui = self.ui_weak.unwrap();
                let ui_app_state: crate::app::AppState<'_> = ui.global::<crate::app::AppState>();
                ui_app_state.invoke_show_message_box(
                    "Erase Tag Notice".into(),
                    slint::format!("Spool {} is not linked to a Tag", spool_rec.id),
                    SharedString::new(),
                    crate::app::StatusType::Error,
                    -1,
                );
                false
            } else if spool_rec.tag_id.len() == 1 {
                self.ui_erase_tag(&spool_rec.tag_id[0]);
                true
            } else if let Some(scanned_tag_id) = filament_staging_borrow.scanned_tag_id() {
                self.ui_erase_tag(scanned_tag_id);
                true
            } else {
                // error case
                error!("Received to erase staging tag when which tag is not clear");
                let ui = self.ui_weak.unwrap();
                let ui_app_state: crate::app::AppState<'_> = ui.global::<crate::app::AppState>();
                ui_app_state.invoke_show_message_box(
                    "Erase Tag Notice".into(),
                    slint::format!("Can't tell which of Spool {} tags to erase", spool_rec.id),
                    SharedString::new(),
                    crate::app::StatusType::Error,
                    -1,
                );
                false
            }
        } else {
            // noh spool in staging ??
            error!("Unexpected error: Arrived to erase staging tag when no spool in staging");
            false
        }
    }

    fn ui_erase_tag(&self, tag_id: &str) -> bool {
        if let Ok(uid) = hex::decode(tag_id) {
            let spool_tag_borrow = self.spool_tag_model.borrow();
            spool_tag_borrow.erase_tag(Some(uid.clone()), String::new());
            let _ = self.spool_scale_model.borrow().erase_tag(Some(uid), String::new());
            true
        } else {
            // ui.invoke_encoding_failure("Spool Tag Id isn't valid".to_shared_string());
            false
        }
    }

    fn ui_import_definition_tag_to_inventory(
        &self,
        tag_id: &str,
        tag_definition_type: &str,
        tag_definition_info: &str,
        empty_spool_weight: i32,
        spool_is_full: bool,
        deduct_stock_id: &str,
    ) {
        let _ = self.dispatch_async_task(AppAsyncTaskRequest::ImportDefinitionTagToInventory {
            tag_id: tag_id.to_string(),
            tag_definition_type: tag_definition_type.to_string(),
            tag_definition_info: tag_definition_info.to_string(),
            empty_spool_weight,
            spool_is_full,
            deduct_stock_id: deduct_stock_id.to_string(),
        });
    }

    fn ui_create_stock_from_spool(&self, spool_id: &str) {
        let _ = self.dispatch_async_task(AppAsyncTaskRequest::CreateStockFromSpool {
            spool_id: spool_id.to_string(),
        });
    }

    fn ui_adjust_stock_count(&self, stock_id: &str, delta: i32) {
        let _ = self.dispatch_async_task(AppAsyncTaskRequest::AdjustStockCount {
            stock_id: stock_id.to_string(),
            delta,
        });
    }

    fn ui_delete_stock(&self, stock_id: &str) {
        let _ = self.dispatch_async_task(AppAsyncTaskRequest::DeleteStock {
            stock_id: stock_id.to_string(),
        });
    }


    fn ui_spool_tag_count(&self, spool_id: &str) -> i32 {
        self.store
            .get_spool_by_id(spool_id)
            .map(|spool_rec| spool_rec.linked_tag_ids().count() as i32)
            .unwrap_or_default()
    }

    fn ui_staging_scanned_tag_id(&self) -> SharedString {
        self.filament_staging.borrow().scanned_tag_id().unwrap_or_default().to_shared_string()
    }

    fn ui_get_slot_display(&self, slot_id: &str) -> UiSlotDisplay {
        let Some((_current_printer, _manager_index, snapshot)) = self.selected_printer_snapshot() else {
            return UiSlotDisplay::default();
        };
        let Some(slot) = snapshot
            .slot_groups
            .iter()
            .flat_map(|group| group.slots.iter())
            .find(|slot| slot.id.as_str() == slot_id)
        else {
            return UiSlotDisplay::default();
        };

        self.ui_get_slot_display_from_snapshot(slot)
    }

    fn ui_get_slot_display_from_snapshot(&self, slot: &printer_domain::MaterialSlotSnapshot) -> UiSlotDisplay {
        let (filament_title, slicer_name, color_code, temp_min, temp_max) = match &slot.filament {
            printer_domain::PrinterFilament::Known(filament) => self.ui_slot_filament_display(filament),
            printer_domain::PrinterFilament::Unknown => Default::default(),
        };

        UiSlotDisplay {
            available_in_spool: self.weight_left_snapshot(slot).unwrap_or_default(),
            color_code,
            consumed_since_loaded: slot.consumed_since_load_g,
            filament_title,
            slicer_name,
            temp_max,
            temp_min,
            pa: Self::ui_pressure_advance(&slot.pressure_advance_value),
            pa_meta: slot.pressure_advance_meta.to_shared_string(),
        }
    }

    fn ui_slot_filament_display(&self, filament: &printer_domain::PrinterFilamentInfo) -> (SharedString, SharedString, SharedString, i32, i32) {
        let material = if filament.material_type.is_empty() {
            filament.slicer_filament.as_str()
        } else {
            filament.material_type.as_str()
        };
        let (slicer_name, temp_min, temp_max) = if let Some(filament_info) = self.get_filament_info(&filament.slicer_filament, Some(material)) {
            (
                slint::format!(
                    "{}{}",
                    filament_info.slicer_name,
                    if filament_info.base_filament { " (base)" } else { "" }
                ),
                filament_info.nozzle_temp_low,
                filament_info.nozzle_temp_high,
            )
        } else {
            (
                filament.slicer_filament.to_shared_string(),
                filament.temps.nozzle_min_c.unwrap_or_default() as i32,
                filament.temps.nozzle_max_c.unwrap_or_default() as i32,
            )
        };
        let brand = if !slicer_name.is_empty() {
            if filament.brand.is_empty() {
                get_brand_from_text(slicer_name.as_str()).unwrap_or("")
            } else {
                filament.brand.as_str()
            }
        } else {
            ""
        };
        let color_name = if !filament.color_name.is_empty() {
            format!(" {}", filament.color_name)
        } else if brand == "Bambu" {
            Self::bambu_filament_color_name(&filament.slicer_filament, &filament.color_codes)
        } else {
            String::new()
        };
        let filament_title = format!("{brand} {material}{color_name}").trim().to_shared_string();
        (
            filament_title,
            slicer_name,
            filament.color_codes.join(";").to_shared_string(),
            temp_min,
            temp_max,
        )
    }

    fn bambu_filament_color_name(slicer_filament: &str, color_codes: &[String]) -> String {
        let mut colors_rgba_for_compare = color_codes.iter().map(|s| s.to_ascii_uppercase()).collect::<Vec<_>>();
        colors_rgba_for_compare.sort();
        BAMBU_COLOR_NAMES
            .lines()
            .find_map(|line| {
                let mut s = line.split(',');
                let id = s.next()?;
                if id != slicer_filament {
                    return None;
                }

                let colors = s.next()?;
                let mut color_name_colors = colors.split('/').map(|s| s.to_ascii_uppercase()).collect::<Vec<_>>();
                color_name_colors.sort();

                if colors_rgba_for_compare != color_name_colors {
                    return None;
                }

                let name = s.next()?;
                let code = s.next()?;
                Some(format!(" {name} ({code})"))
            })
            .unwrap_or_default()
    }

    fn ui_get_spool_tag_definition_display(
        &self,
        tag_definition_type: &str,
        tag_definition_info: &str,
        empty_spool_weight: i32,
    ) -> UiSpoolRecordDisplay {
        let empty_weight_override = (empty_spool_weight > 0).then_some(empty_spool_weight);
        let mut spool_rec = match self.candidate_from_definition(tag_definition_type, tag_definition_info, empty_weight_override) {
            Some(rec) => rec,
            None => return UiSpoolRecordDisplay::default(),
        };

        spool_rec.weight_core = empty_weight_override.or(spool_rec.weight_core);

        let color_code = spool_rec
            .color_code
            .iter()
            .map(String::as_str)
            .filter(|color| !color.is_empty())
            .collect::<Vec<_>>()
            .join(";");
        let record = UiSpoolRecord {
            brand: spool_rec.brand.into(),
            color_code: color_code.into(),
            color_name: spool_rec.color_name.into(),
            material_type: spool_rec.material_type.into(),
            material_subtype: spool_rec.material_subtype.into(),
            slicer_filament: spool_rec.slicer_filament.into(),
            weight_advertised: spool_rec.weight_advertised.unwrap_or_default(),
            weight_core: spool_rec.weight_core.unwrap_or_default(),
            note: spool_rec.note.into(),
            ..Default::default()
        };

        let (slicer_filament_name, temp_min, temp_max) = if let Some(filament_info) = &self.get_filament_info(&record.slicer_filament, None) {
            (
                slint::format!(
                    "{}{}",
                    filament_info.slicer_name,
                    if filament_info.base_filament { " (base)" } else { "" }
                ),
                filament_info.nozzle_temp_low,
                filament_info.nozzle_temp_high,
            )
        } else {
            Default::default()
        };

        let parsed_colors = Self::ui_colors_from_color_codes(&spool_rec.color_code);
        let color = parsed_colors.first().copied().unwrap_or_default();
        let colors_has_alpha = parsed_colors.iter().any(|color| color.alpha() < 255);
        let colors = slint::ModelRc::from(Rc::new(slint::VecModel::from(parsed_colors)));

        UiSpoolRecordDisplay {
            slicer_filament_name,
            spool_record: record,
            temp_min,
            temp_max,
            color,
            colors,
            colors_has_alpha,
            missing_empty_spool_weight: spool_rec.weight_core.is_none(),
            ..Default::default()
        }
    }

    fn candidate_from_definition(&self, ty: &str, info: &str, empty_weight_override: Option<i32>) -> Option<SpoolRecord> {
        if ty.is_empty() || info.is_empty() {
            return None;
        }
        match ty {
            BAMBULAB_TAG_TYPE => serde_json::from_str::<BambuLabTag>(info).ok().map(|t| t.to_spool_rec()),
            SNAPMAKER_TAG_TYPE => serde_json::from_str::<SnapmakerTag>(info).ok().and_then(|t| self.snapmaker_spool_record(&t).ok()),
            OPENPRINTTAG_TAG_TYPE => serde_json::from_str::<OpenPrintTagTag>(info).ok()?.to_spool_rec(empty_weight_override).ok(),
            _ => None,
        }
    }

    fn parse_open_print_tag(hex_tag: &str, message: Option<&Vec<u8>>) -> Option<OpenPrintTagTag> {
        let ndef_bytes = message?;
        let ndef = NdefMessage::decode(ndef_bytes).ok()?;
        for record in ndef.records() {
            if core::str::from_utf8(record.record_type()) == Ok("application/vnd.openprinttag") {
                return Some(OpenPrintTagTag::new(hex_tag, ndef_bytes));
            }
        }
        None
    }

    /// The final page of the new-roll flow accepts **one** extra tag (a Bambu spool's second tag).
    /// `definition` is the scanned tag's own filament data, when it carries any.
    /// Returns false to let the scan fall through to the normal new-tag workflow.
    fn try_handle_extra_tag_scan(&self, hex_tag: &str, definition: Option<(&str, &str)>) -> bool {
        let ui = self.ui_weak.unwrap();
        let ui_app_state = ui.global::<crate::app::AppState>();
        if ui_app_state.get_control_state() != crate::app::ControlState::NewTagScan
            || ui_app_state.get_new_tag_scan_page() != crate::app::NewTagScanPage::LinkAnotherTag
        {
            return false;
        }
        let spool_id = ui_app_state.get_new_tag_scan_spool_id().to_string();
        if spool_id.is_empty() {
            return false;
        }
        // This spool's own tags (the one that opened the flow, or the extra one already linked)
        // sitting on the reader must not re-trigger anything.
        let linked_to = self.store.get_spool_id_by_tag_id(hex_tag);
        if linked_to.as_deref() == Some(spool_id.as_str()) {
            return true;
        }
        // Past the first extra tag the user has moved on to the next roll: hand the scan to the
        // normal workflow instead of quietly adding it to the spool they just finished.
        if !ui_app_state.get_new_tag_scan_extra_tag_id().is_empty() {
            return false;
        }
        if let Some(existing) = linked_to {
            ui_app_state.set_new_tag_scan_extra_tag_status(slint::format!("Tag already linked to spool #{existing}"));
            ui_app_state.set_new_tag_scan_extra_tag_success(false);
            return true;
        }
        // A second tag that describes different filament is more likely the wrong roll than a
        // genuine mismatch, so make the user say so.
        if let Some((tag_type, info)) = definition {
            let diffs = self.ui_tag_spool_differences(tag_type, info, &spool_id);
            if diffs.row_count() > 0 {
                ui_app_state.invoke_confirm_extra_tag_mismatch(hex_tag.into(), tag_type.into(), diffs);
                return true;
            }
        }
        let tag_type = definition.map_or_else(
            || ui_app_state.get_new_tag_scan_definition_type().to_string(),
            |(tag_type, _)| tag_type.to_string(),
        );
        self.link_extra_tag(hex_tag, &tag_type, &spool_id);
        true
    }

    fn link_extra_tag(&self, hex_tag: &str, tag_type: &str, spool_id: &str) {
        // The spool was auto-linked at import, but the race guard there can leave it untagged;
        // pick the mode from the record rather than assuming.
        let mode = match self.store.get_spool_by_id(spool_id) {
            Some(rec) if rec.has_valid_tag_id() => LinkTagMode::ToTaggedSpool,
            _ => LinkTagMode::ToUntaggedSpool,
        };
        let ui = self.ui_weak.unwrap();
        // Claim the single extra-tag slot up front so a scan while the link is in flight cannot
        // take it too. Cleared again by link-tag-to-spool-id-status if the link fails.
        ui.global::<crate::app::AppState>().set_new_tag_scan_extra_tag_id(hex_tag.into());
        let _ = self.dispatch_async_task(AppAsyncTaskRequest::LinkTagToSpool {
            tag_id: hex_tag.to_string(),
            tag_type: tag_type.to_string(),
            spool_id: spool_id.to_string(),
            mode,
            final_step: false,
        });
    }

    fn default_spool_type_is_low_temp(&self, ty: &str, info: &str) -> bool {
        let m = self.candidate_from_definition(ty, info, None)
            .map(|rec| rec.material_type.to_ascii_uppercase())
            .unwrap_or_default();
        m.starts_with("PLA") || m.starts_with("PETG")
    }

    fn ui_tag_spool_differences(&self, ty: &str, info: &str, spool_id: &str) -> slint::ModelRc<crate::app::UiTagDiff> {
        let empty = || slint::ModelRc::new(slint::VecModel::from(Vec::new()));
        let (Some(tag), Some(spool)) = (self.candidate_from_definition(ty, info, None), self.store.get_spool_by_id(spool_id))
        else { return empty() };

        let mut diffs: Vec<crate::app::UiTagDiff> = Vec::new();

        if !tag.brand.is_empty() && !spool.brand.is_empty() && !tag.brand.eq_ignore_ascii_case(&spool.brand) {
            diffs.push(crate::app::UiTagDiff {
                label: "Brand".into(),
                tag_value: tag.brand.as_str().into(),
                spool_value: spool.brand.as_str().into(),
            });
        }

        let tag_mat = if tag.material_subtype.is_empty() { tag.material_type.clone() } else { format!("{} {}", tag.material_type, tag.material_subtype) };
        let spool_mat = if spool.material_subtype.is_empty() { spool.material_type.clone() } else { format!("{} {}", spool.material_type, spool.material_subtype) };
        if !tag.material_type.is_empty() && !tag_mat.eq_ignore_ascii_case(&spool_mat) {
            diffs.push(crate::app::UiTagDiff {
                label: "Material".into(),
                tag_value: tag_mat.into(),
                spool_value: spool_mat.into(),
            });
        }

        if !tag.slicer_filament.is_empty() && !spool.slicer_filament.is_empty() && !tag.slicer_filament.eq_ignore_ascii_case(&spool.slicer_filament) {
            diffs.push(crate::app::UiTagDiff {
                label: "Filament ID".into(),
                tag_value: tag.slicer_filament.as_str().into(),
                spool_value: spool.slicer_filament.as_str().into(),
            });
        }

        let ca = Self::normalized_color_set(&tag.color_code);
        let cb = Self::normalized_color_set(&spool.color_code);
        if !ca.is_empty() && !cb.is_empty() {
            if ca != cb {
                let tag_val = match Self::usable_color_name(&tag) {
                    Some(name) => format!("{} ({})", name, tag.color_code.join(";")),
                    None => tag.color_code.join(";"),
                };
                let spool_val = match Self::usable_color_name(&spool) {
                    Some(name) => format!("{} ({})", name, spool.color_code.join(";")),
                    None => spool.color_code.join(";"),
                };
                diffs.push(crate::app::UiTagDiff {
                    label: "Colour".into(),
                    tag_value: tag_val.into(),
                    spool_value: spool_val.into(),
                });
            }
        } else if let (Some(an), Some(bn)) = (Self::usable_color_name(&tag), Self::usable_color_name(&spool)) {
            if !an.eq_ignore_ascii_case(bn) {
                diffs.push(crate::app::UiTagDiff {
                    label: "Colour".into(),
                    tag_value: an.into(),
                    spool_value: bn.into(),
                });
            }
        }

        if let (Some(tw), Some(sw)) = (tag.weight_advertised, spool.weight_advertised) {
            if (tw - sw).abs() > 50 {
                diffs.push(crate::app::UiTagDiff {
                    label: "Spool Size".into(),
                    tag_value: format!("{}g", tw).into(),
                    spool_value: format!("{}g", sw).into(),
                });
            }
        }

        const MAX_TAG_DIFFS: usize = 4;
        diffs.truncate(MAX_TAG_DIFFS);
        slint::ModelRc::new(slint::VecModel::from(diffs))
    }

    /// `a_colors` is `normalized_color_set(&a.color_code)`, passed in rather than recomputed:
    /// `a` is the scanned tag, which is compared against every record in the db.
    fn spools_are_same_product(a: &SpoolRecord, a_colors: &[String], b: &SpoolRecord) -> bool {
        if !Self::colors_agree(a, a_colors, b) {
            return false;
        }
        if !a.slicer_filament.is_empty() && !b.slicer_filament.is_empty() {
            return a.slicer_filament.eq_ignore_ascii_case(&b.slicer_filament);
        }
        a.brand.eq_ignore_ascii_case(&b.brand)
            && a.material_type.eq_ignore_ascii_case(&b.material_type)
            && a.material_subtype.eq_ignore_ascii_case(&b.material_subtype)
    }

    fn colors_agree(a: &SpoolRecord, a_colors: &[String], b: &SpoolRecord) -> bool {
        let cb = Self::normalized_color_set(&b.color_code);
        if !a_colors.is_empty() && !cb.is_empty() {
            return a_colors == cb;
        }
        match (Self::usable_color_name(a), Self::usable_color_name(b)) {
            (Some(an), Some(bn)) => an.eq_ignore_ascii_case(bn),
            _ => false,
        }
    }

    fn normalized_color_set(codes: &[String]) -> Vec<String> {
        let mut set: Vec<String> = codes
            .iter()
            .flat_map(|code| code.split(';'))
            .map(|code| code.trim().trim_start_matches('#').to_ascii_uppercase())
            .filter(|code| !code.is_empty())
            .collect();
        set.sort_unstable();
        set.dedup();
        set
    }

    fn usable_color_name(rec: &SpoolRecord) -> Option<&str> {
        if rec.color_name.is_empty() || rec.color_name.starts_with("(Fill Color-Name") {
            None
        } else {
            Some(&rec.color_name)
        }
    }

    fn ui_can_link_spool_to_tag(&self, spool_id: &str, tag_id: &str) -> SharedString {
        match self.store.get_spool_by_id(spool_id) {
            Some(rec) => Self::can_link_spool_to_tag(&rec, tag_id),
            None => "Spool Not Found".into(),
        }
    }

    /// Empty when the tag can be linked to the spool, otherwise the short reason
    /// shown on the blocked picker row.
    fn can_link_spool_to_tag(rec: &SpoolRecord, tag_id: &str) -> SharedString {
        if rec.spools_count > 1 {
            return "Stock".into();
        }
        if rec.linked_tag_ids().any(|existing| existing == tag_id) {
            return "Tag Already Linked".into();
        }
        SharedString::new()
    }

    fn build_link_candidates(&self, candidate: Option<&SpoolRecord>, tag_id: &str) -> LinkCandidates {
        // Read the other stores first - the scan below holds the spools_db borrow throughout.
        let staged_id = self.filament_staging.borrow().spool_rec().map(|rec| rec.id.clone());
        // `recently_added_spool_id` is not cleared when the spool gets a tag, so it would keep
        // offering the same spool forever. It is only worth showing while it still needs one -
        // a spool added from the web app. Staging covers the "last scanned" case on its own.
        let recent_id = self
            .recently_added_spool_id
            .clone()
            .filter(|id| self.store.get_spool_by_id(id).is_some_and(|rec| !rec.has_valid_tag_id()));
        // The scanned tag's own colors are identical for every comparison in the scan, so
        // normalize them once instead of once per record.
        let candidate_colors = candidate.map(|rec| Self::normalized_color_set(&rec.color_code));

        // One pass over the db, keeping only what ranking needs. Records are cloned after the
        // cap, not before - a SpoolRecord is a dozen heap allocations and only 3 survive.
        let mut product_match_count = 0;
        let mut picks: Vec<(CandidateReason, i32, String, SharedString)> = Vec::new();
        // Stock records are never link targets, but a stock holding this same filament is what
        // the "Add and Remove From Stock" option spends, so collect them in the same pass.
        let mut stock_match_count = 0;
        let mut stock_picks: Vec<(i32, String)> = Vec::new();
        if let Some(spools_db) = self.store.spools_db.get() {
            for rec in spools_db.records.borrow().values().map(|rec| &rec.data) {
                if rec.spools_count > 2 && rec.spools_count > 0 && Self::stock_holds_same_product(candidate, &candidate_colors, rec) { //once stocks to zero is merged in the first condition here should be rec.is_stock()  the > 0 should remaing even after
                    stock_match_count += 1;
                    stock_picks.push((rec.added_time.unwrap_or(i32::MIN), rec.id.clone()));
                }
                let is_match = rec.spools_count <= 1
                    && match (candidate, &candidate_colors) {
                        (Some(tag), Some(colors)) => Self::spools_are_same_product(tag, colors, rec),
                        _ => false,
                    };
                if is_match {
                    product_match_count += 1;
                }
                let reason = if is_match {
                    CandidateReason::MatchesTag
                } else if Some(&rec.id) == staged_id.as_ref() {
                    CandidateReason::LastScanned
                } else if Some(&rec.id) == recent_id.as_ref() {
                    CandidateReason::JustAdded
                } else if rec.spools_count <= 1 && !rec.has_valid_tag_id() {
                    CandidateReason::Untagged
                } else {
                    continue;
                };
                let blocked = Self::can_link_spool_to_tag(rec, tag_id);
                if !blocked.is_empty() && !reason.show_when_blocked() {
                    continue;
                }
                picks.push((reason, rec.added_time.unwrap_or(i32::MIN), rec.id.clone(), blocked));
            }
        }
        // Best reason first, newest first within a reason.
        picks.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
        // A run of product matches must not hide the spool the user just put on the reader, so
        // move the best context row into the last slot when the cap would otherwise drop it.
        if picks.len() > MAX_SPOOL_CANDIDATES
            && let Some(idx) = picks.iter().position(|(reason, ..)| reason.is_context())
            && idx >= MAX_SPOOL_CANDIDATES
        {
            let row = picks.remove(idx);
            picks.truncate(MAX_SPOOL_CANDIDATES - 1);
            picks.push(row);
        }
        picks.truncate(MAX_SPOOL_CANDIDATES);

        let shown_match_count = picks
            .iter()
            .filter(|(reason, ..)| *reason == CandidateReason::MatchesTag)
            .count() as i32;
        let out: Vec<crate::app::UiSpoolMatch> = picks
            .into_iter()
            .filter_map(|(reason, _, id, blocked)| {
                let rec = self.store.get_spool_by_id(&id)?;
                Some(self.spool_match_row(&rec, reason.label(), blocked))
            })
            .collect();
        // Newest stock first, same as the spool rows.
        stock_picks.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        stock_picks.truncate(MAX_STOCK_MATCHES);
        let stock_out: Vec<crate::app::UiStockMatch> = stock_picks
            .into_iter()
            .filter_map(|(_, id)| Some(Self::stock_match_row(&self.store.get_spool_by_id(&id)?)))
            .collect();
        LinkCandidates {
            rows: slint::ModelRc::new(slint::VecModel::from(out)),
            product_match_count,
            match_overflow: product_match_count - shown_match_count,
            stock_rows: slint::ModelRc::new(slint::VecModel::from(stock_out)),
            stock_match_count,
        }
    }

    /// A stock record holds the same product as `candidate` when their filament details agree.
    /// Without a candidate (a blank or unparsable tag) nothing matches.
    fn stock_holds_same_product(candidate: Option<&SpoolRecord>, candidate_colors: &Option<Vec<String>>, stock: &SpoolRecord) -> bool {
        match (candidate, candidate_colors) {
            (Some(reference), Some(colors)) => Self::spools_are_same_product(reference, colors, stock),
            _ => false,
        }
    }

    fn stock_match_row(rec: &SpoolRecord) -> crate::app::UiStockMatch {
        let subtype = if rec.material_subtype.is_empty() {
            String::new()
        } else {
            format!(" {}", rec.material_subtype)
        };
        crate::app::UiStockMatch {
            id: rec.id.to_shared_string(),
            line1: slint::format!(
                "#{} {} {}{} {}",
                rec.id, rec.brand, rec.material_type, subtype,
                Self::usable_color_name(rec).unwrap_or("")
            ),
            count: rec.spools_count,
        }
    }

    /// Stock records holding the same filament as `spool_id`, newest first, capped for the page.
    /// The spool itself is excluded - a record is never its own stock. Empty stocks are kept: the
    /// staging page is where the count is raised again.
    fn matching_stocks(&self, spool_id: &str) -> (Vec<crate::app::UiStockMatch>, i32) {
        let Some(reference) = self.store.get_spool_by_id(spool_id) else {
            return (Vec::new(), 0);
        };
        let reference_colors = Self::normalized_color_set(&reference.color_code);
        let mut total = 0;
        let mut picks: Vec<(i32, String)> = Vec::new();
        if let Some(spools_db) = self.store.spools_db.get() {
            for rec in spools_db.records.borrow().values().map(|rec| &rec.data) {
                if rec.id == reference.id || !rec.is_stock() {
                    continue;
                }
                if !Self::spools_are_same_product(&reference, &reference_colors, rec) {
                    continue;
                }
                total += 1;
                picks.push((rec.added_time.unwrap_or(i32::MIN), rec.id.clone()));
            }
        }
        picks.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        picks.truncate(MAX_STOCK_MATCHES);
        let rows = picks
            .into_iter()
            .filter_map(|(_, id)| Some(Self::stock_match_row(&self.store.get_spool_by_id(&id)?)))
            .collect();
        (rows, total)
    }

    fn ui_matching_stock_count(&self, spool_id: &str) -> i32 {
        self.matching_stocks(spool_id).1
    }

    fn ui_get_matching_stocks(&self, spool_id: &str) -> slint::ModelRc<crate::app::UiStockMatch> {
        slint::ModelRc::new(slint::VecModel::from(self.matching_stocks(spool_id).0))
    }

    fn spool_match_row(&self, rec: &SpoolRecord, reason: &str, blocked: SharedString) -> crate::app::UiSpoolMatch {
        let subtype = if rec.material_subtype.is_empty() {
            String::new()
        } else {
            format!(" {}", rec.material_subtype)
        };
        let colors = slint::ModelRc::from(Rc::new(slint::VecModel::from(
            Self::ui_colors_from_color_codes(&rec.color_code),
        )));
        crate::app::UiSpoolMatch {
            id: rec.id.to_shared_string(),
            line1: slint::format!(
                "#{} {} {}{} {}",
                rec.id, rec.brand, rec.material_type, subtype,
                Self::usable_color_name(rec).unwrap_or("")
            ),
            line2: slint::format!("{} · {}", self.format_remaining(rec), reason),
            colors,
            blocked_reason: blocked,
        }
    }

    /// "62% left" | "612g left" | "weight unknown"
    fn format_remaining(&self, rec: &SpoolRecord) -> slint::SharedString {
        use num_traits::Float;
        match (self.weight_left_spool(rec, None), rec.weight_advertised) {
            (Some(left), Some(adv)) if adv > 0 => {
                slint::format!("{}% left", ((left / adv as f32) * 100.0).round().clamp(0.0, 999.0) as i32)
            }
            (Some(left), _) => slint::format!("{}g left", left.round() as i32),
            (None, _) => "weight unknown".into(),
        }
    }

    fn ui_get_spool_record_display(&self, ui_spool_id: &SharedString) -> UiSpoolRecordDisplay {
        if ui_spool_id.is_empty() {
            return UiSpoolRecordDisplay::default();
        }
        let spool_rec = self.store.get_spool_by_id(ui_spool_id.as_str());
        if spool_rec.is_none() {
            return UiSpoolRecordDisplay::default();
        }
        let spool_rec = spool_rec.unwrap();

        let weight_left = self.weight_left_spool(&spool_rec, None);
        let weight_left = weight_left.map_or_else(String::new, |f| format!("{:.1}", f));
        let weight_left = weight_left.trim_end_matches('0').trim_end_matches('.');
        let weight_left = if weight_left.is_empty() {
            SharedString::new()
        } else {
            slint::format!("{}g", weight_left)
        };

        let color_code = spool_rec
            .color_code
            .iter()
            .map(String::as_str)
            .filter(|color| !color.is_empty())
            .collect::<Vec<_>>()
            .join(";");
        let record = UiSpoolRecord {
            added_full: spool_rec.added_full.unwrap_or_default(),
            // added_time: todo!(),
            brand: spool_rec.brand.into(),
            color_code: color_code.into(),
            color_name: spool_rec.color_name.into(),
            consumed_since_add: spool_rec.consumed_since_add,
            consumed_since_weight: spool_rec.consumed_since_weight,
            // encode_time: todo!(),
            ext_has_k: spool_rec.ext_has_k,
            id: spool_rec.id.into(),
            material_type: spool_rec.material_type.into(),
            material_subtype: spool_rec.material_subtype.into(),
            note: spool_rec.note.into(),
            slicer_filament: spool_rec.slicer_filament.into(),
            weight_advertised: spool_rec.weight_advertised.unwrap_or_default(),
            weight_core: spool_rec.weight_core.unwrap_or_default(),
            weight_current: spool_rec.weight_current.unwrap_or_default(),
            weight_new: spool_rec.weight_new.unwrap_or_default(),
            actual_location: spool_rec.actual_location.into(),
            assigned_location: spool_rec.assigned_location.to_shared_string(),
        };

        // Changed this (for now, on purpose, not filling in fields that aren't in the tag, to show the real tag information)
        let (slicer_filament_name, temp_min, temp_max) =
            if let Some(filament_info) = &self.get_filament_info(&record.slicer_filament, Some(&record.material_type)) {
                (
                    slint::format!(
                        "{}{}",
                        filament_info.slicer_name,
                        if filament_info.base_filament { " (base)" } else { "" }
                    ),
                    filament_info.nozzle_temp_low,
                    filament_info.nozzle_temp_high,
                )
            } else {
                Default::default()
            };

        let parsed_colors = Self::ui_colors_from_color_codes(&spool_rec.color_code);
        let color = parsed_colors.first().copied().unwrap_or_default();
        let colors_has_alpha = parsed_colors.iter().any(|color| color.alpha() < 255);
        let colors = slint::ModelRc::from(Rc::new(slint::VecModel::from(parsed_colors)));

        let actual_location = self.ui_format_spool_location(&record.actual_location);
        let assigned_location = self.ui_format_spool_location(&record.assigned_location);

        UiSpoolRecordDisplay {
            pa_line1: (if record.ext_has_k { "Configured" } else { "Not Configured" }).to_shared_string(),
            pa_line2: SharedString::new(),
            slicer_filament_name,
            spool_record: record,
            temp_min,
            temp_max,
            color,
            colors,
            colors_has_alpha,
            weight_left,
            actual_location,
            assigned_location,
            missing_empty_spool_weight: spool_rec.weight_core.is_none(),
        }
    }

    fn ui_format_spool_location(&self, location: &str) -> SharedString {
        if let Some((rack_id, rest)) = location.strip_prefix("#R:").and_then(|value| value.split_once('/'))
            && let Some(rack) = self.store.storage_config.borrow().rack_config.get(rack_id)
        {
            return slint::format!("{}/{rest}", rack.name);
        }
        location.strip_prefix('@').unwrap_or(location).to_shared_string()
    }

    fn tag_info_to_ui_spool_info_direct(&self, full_spool_rec: &Option<FullSpoolRecord>) -> Option<crate::app::UiSpoolRecordDisplay> {
        full_spool_rec
            .as_ref()
            .map(|full_spool_rec| self.ui_get_spool_record_display(&full_spool_rec.spool_rec.id.to_shared_string()))
    }

    fn weight_left_spool(&self, spool: &SpoolRecord, consumed_since_weight_override: Option<f32>) -> Option<f32> {
        let mut weight_left = None;
        let weight_current = spool.weight_current?;
        let consumed_since_weight = consumed_since_weight_override.unwrap_or(spool.consumed_since_weight);
        if let Some(weight_core) = spool.weight_core {
            let realtime_weight = (weight_current - weight_core) as f32 - consumed_since_weight;
            weight_left = Some(realtime_weight);
        } else if let (Some(weight_new), Some(weight_advertised)) = (spool.weight_new, spool.weight_advertised) {
            let realtime_weight = (weight_current - (weight_new - weight_advertised)) as f32 - consumed_since_weight;
            weight_left = Some(realtime_weight);
        }
        weight_left
    }

    fn display_filament_staging_direct(&self, finish_operation: bool, announce_scan: bool) {
        let filament_staging_borrow = self.filament_staging.borrow();
        if let Some(ui_spool_info) = self.tag_info_to_ui_spool_info_direct(filament_staging_borrow.full_spool_rec()) {
            let ui = self.ui_weak.clone();
            if *filament_staging_borrow.origin() == StagingOrigin::Scanned && announce_scan {
                let feedback = Self::ui_scan_auto_weigh_feedback(filament_staging_borrow.scan_auto_weigh.feedback(Instant::now().as_millis()));
                ui.unwrap()
                    .global::<crate::app::AppState>()
                    .invoke_read_tag_succeeded(ui_spool_info, finish_operation, feedback);
            } else if *filament_staging_borrow.origin() == StagingOrigin::Encoded && finish_operation {
                ui.unwrap()
                    .global::<crate::app::AppState>()
                    .invoke_update_spool_staging(ui_spool_info.clone(), crate::app::SpoolStagingState::Encoded);
            } else if *filament_staging_borrow.origin() == StagingOrigin::Unloaded && finish_operation {
                ui.unwrap().global::<crate::app::AppState>().invoke_tag_unloaded(ui_spool_info);
            } else {
                ui.unwrap()
                    .global::<crate::app::AppState>()
                    .invoke_update_spool_staging(ui_spool_info.clone(), crate::app::SpoolStagingState::Unchanged);
            }
        }
    }

    fn display_filament_staging(&self, notify_operation: bool) {
        self.display_filament_staging_direct(notify_operation, notify_operation);
    }

    fn dispatch_async_task(&self, async_task_request: AppAsyncTaskRequest) -> Result<(), String> {
        match self.app_async_tasks_channel.try_send(async_task_request.clone()) {
            Ok(_) => Ok(()),
            Err(err) => {
                error!("Error processing main app async task : {async_task_request:?} : {err:?}");
                Err(format!("Error dispathinc async task : {err:?}"))
            }
        }
    }

    pub fn remote_scale_device_name(&self) -> Option<&str> {
        self.remote_scale_device_name.as_deref()
    }

    pub fn cancel_scan_auto_weigh(&self) {
        self.filament_staging.borrow_mut().scan_auto_weigh.cancel();
    }

    fn ui_scan_auto_weigh_feedback(feedback: Feedback) -> crate::app::ScanAutoWeighFeedback {
        match feedback {
            Feedback::Idle => crate::app::ScanAutoWeighFeedback::default(),
            Feedback::Available(seconds) => crate::app::ScanAutoWeighFeedback { seconds_left: seconds as i32, ..Default::default() },
            Feedback::Triggered => crate::app::ScanAutoWeighFeedback { triggered: true, ..Default::default() },
            Feedback::Saving => crate::app::ScanAutoWeighFeedback { triggered: true, saving: true, ..Default::default() },
        }
    }

    fn start_scan_auto_weigh_settle_timer(&self, deadline_ms: u64) {
        let view_model = Rc::downgrade(self.view_model.as_ref().unwrap());
        let delay_ms = deadline_ms.saturating_sub(Instant::now().as_millis()) + 1;
        self.scan_auto_weigh_settle_timer.start(
            slint::TimerMode::SingleShot,
            core::time::Duration::from_millis(delay_ms),
            move || {
                if let Some(vm) = view_model.upgrade() {
                    let vm = vm.borrow();
                    let expired = vm.filament_staging.borrow_mut().scan_auto_weigh.expire_settling(Instant::now().as_millis());
                    if expired {
                        vm.ui_weak
                            .unwrap()
                            .global::<crate::app::AppState>()
                            .set_scan_auto_weigh_feedback(crate::app::ScanAutoWeighFeedback::default());
                        vm.message_box(
                            "Scan Auto Weigh Failed",
                            "Spool detected, but the weight did not stabilize.",
                            "",
                            crate::app::StatusType::Error,
                            -1,
                        );
                    }
                }
            },
        );
    }

    fn stage_scanned_spool(&self, spool_rec: SpoolRecord, tag_id: String) {
        {
            let mut staging = self.filament_staging.borrow_mut();
            let config = self.app_config.borrow();
            let settings = config.scan_auto_weigh_settings();
            staging.set_spool_record(spool_rec, StagingOrigin::Scanned);
            staging.set_scanned_tag_id(Some(tag_id));
            staging.scan_auto_weigh.arm(
                Instant::now().as_millis(),
                u64::from(settings.timeout_seconds) * 1000,
                [
                    config.local_scale_available() && settings.local_enabled,
                    config.remote_scale_available() && settings.remote_enabled(self.remote_scale_device_name()),
                ],
            );
        }
        self.display_filament_staging(true);
        let _ = self.dispatch_async_task(AppAsyncTaskRequest::SetStagingRecExt {});
    }

    fn update_spool_weight_from_button(&self, source: Option<ScaleSource>, scale_weight: ScaleWeight) -> Option<bool> {
        self.cancel_scan_auto_weigh();
        if self.filament_staging.borrow().full_spool_rec().is_some() {
            match scale_weight {
                ScaleWeight::Stable(weight) => {
                    if weight == 0 {
                        info!("User Error: Reqeust to store tag with no weight on scale");
                        self.message_box(
                            "Scale Notice",
                            "No Weight on Scale",
                            "Can't Update Spool Weight",
                            crate::app::StatusType::Error,
                            -1,
                        );
                        Some(false)
                    } else if let Some(spool_id) = self.filament_staging.borrow().spool_rec().map(|sr| sr.id.clone()) {
                        let _ = self.dispatch_async_task(AppAsyncTaskRequest::SetSpoolWeight {
                            spool_id,
                            weight_current: weight,
                            weight_new: -1,
                            final_step: false,
                            trigger: WeighTrigger::ScaleButton(source),
                        });
                        Some(true)
                    } else {
                        self.message_box(
                            "Staging Notice",
                            "No Spool in Staging\nCan't Update Spool Weight",
                            "See Documentation for More Details",
                            crate::app::StatusType::Error,
                            0,
                        );
                        Some(false)
                    }
                }
                ScaleWeight::Unstable(_) => {
                    info!("User Error: Reqeust to store tag with weight but scale weight is not stable");

                    self.message_box(
                        "Scale Notice",
                        "Weight on Scale Not Stable",
                        "Can't Update Spool Weight",
                        crate::app::StatusType::Error,
                        -1,
                    );
                    Some(false)
                    // TODO: notify on GUI and on Scale Led
                }
                ScaleWeight::Unknown => {
                    info!("Software Error: scale weight unknown after connect?");
                    self.message_box(
                        "Software Notice",
                        "Internal Software Error",
                        "Can't Update Spool Weight",
                        crate::app::StatusType::Error,
                        -1,
                    );
                    Some(false)
                }
            }
        } else {
            info!("User Error: Reqeust to store tag with weight but no tag information in staging");

            self.message_box(
                "Staging Notice",
                "No Spool in Staging\nCan't Update Spool Weight",
                "See Documentation for More Details",
                crate::app::StatusType::Error,
                -1,
            );
            Some(false)
            // TODO:  notify on GUI and on Scale Led
        }
    }

    async fn import_definition_tag_to_inventory_async(
        view_model: Rc<RefCell<ViewModel>>,
        tag_id: String,
        tag_definition_type: String,
        tag_definition_info: String,
        empty_spool_weight: i32,
        spool_is_full: bool,
        deduct_stock_id: String,
    ) {
        let empty_weight_override = (empty_spool_weight > 0).then_some(empty_spool_weight);
        let (spool_rec, origin_data) = match tag_definition_type.as_str() {
            SNAPMAKER_TAG_TYPE => {
                if let Ok(tag) = serde_json::from_str::<SnapmakerTag>(&tag_definition_info) {
                    if let Ok(mut spool) = view_model.borrow().snapmaker_spool_record(&tag) {
                        spool.added_full = Some(spool_is_full);
                        (Some(spool), Some(OriginData::SnapmakerTag { snapmaker_tag: tag }))
                    } else {
                        (None, None)
                    }
                } else {
                    (None, None)
                }
            }
            BAMBULAB_TAG_TYPE => {
                if let Ok(bambulab_tag) = serde_json::from_str::<BambuLabTag>(&tag_definition_info) {
                    let mut spool_rec = bambulab_tag.to_spool_rec();
                    spool_rec.added_full = Some(spool_is_full);
                    (Some(spool_rec), Some(OriginData::BambuLabTag { bambulab_tag }))
                } else {
                    (None, None)
                }
            }
            OPENPRINTTAG_TAG_TYPE => {
                if let Ok(openprinttag_tag) = serde_json::from_str::<OpenPrintTagTag>(&tag_definition_info) {
                    match openprinttag_tag.to_spool_rec(empty_weight_override) {
                        Ok(spool_rec) => (Some(spool_rec), Some(OriginData::OpenPrintTagTag { openprinttag_tag })),
                        Err(_err) => {
                            error!("Error parsing OpenPrintTag tag");
                            (None, None)
                        }
                    }
                } else {
                    (None, None)
                }
            }
            _ => {
                error!("Internal Error, unexpected tag definition type");
                (None, None)
            }
        };
        let store = view_model.borrow().store.clone();
        if let Some(mut new_spool_rec) = spool_rec {
            if !tag_id.is_empty() && store.get_spool_id_by_tag_id(&tag_id).is_none() {
                new_spool_rec.tag_id = vec![tag_id.clone()];
                new_spool_rec.tag_type = tag_definition_type.clone();
            }
            new_spool_rec.weight_core = empty_weight_override.or(new_spool_rec.weight_core);
            let new_spool_rec_ext = SpoolRecordExt {
                tag: None,
                k_info: None,
                origin_data,
            };


            let ui = view_model.borrow().ui_weak.unwrap();
            let ui_app_state = ui.global::<crate::app::AppState>();
            match store.add_spool(new_spool_rec, new_spool_rec_ext).await {
                Ok(new_spool_rec_id) => {
                    info!("Added new Bambulab Spool record number {new_spool_rec_id}");
                    view_model.borrow_mut().recently_added_spool_id = Some(new_spool_rec_id.clone());
                    if let Some(stored) = store.get_spool_by_id(&new_spool_rec_id) {
                        let vm = view_model.borrow();
                        vm.filament_staging.borrow_mut().set_spool_record(stored, StagingOrigin::Scanned);
                        vm.filament_staging.borrow_mut().set_scanned_tag_id(Some(tag_id.clone()));
                        vm.display_filament_staging(false);
                    }
                    // The spool came off the shelf, so the stock it came from is one lighter.
                    if !deduct_stock_id.is_empty() {
                        Self::apply_stock_delta(&store, &deduct_stock_id, -1).await;
                        Self::bump_stocks_revision(&view_model);
                    }
                    Self::set_staging_rec_ext_async(view_model.clone()).await;
                    ui_app_state.invoke_import_definition_tag_to_inventory_status("".into(), new_spool_rec_id.into());
                }
                Err(err) => {
                    error!("Failed to add bambulab spool record {err:?}");
                    ui_app_state.invoke_show_message_box(
                        "Critical Store Notice".into(),
                        "Failed to store information from tag".into(),
                        err.to_shared_string(),
                        crate::app::StatusType::Error,
                        -1,
                    );
                }
            };
        }
    }

    /// Adds `delta` to a stock record's count, clamped at 0. Returns the count it ended up at,
    /// or `None` when the record is missing, isn't stock, or the write failed.
    async fn apply_stock_delta(store: &Rc<Store>, stock_id: &str, delta: i32) -> Option<i32> {
        let mut stock_rec = store.get_spool_by_id(stock_id)?;
        if !stock_rec.is_stock() {
            error!("Refusing to change the count of {stock_id}: it isn't a stock record");
            return None;
        }
        let new_count = (stock_rec.spools_count + delta).max(0);
        if new_count == stock_rec.spools_count {
            return Some(new_count);
        }
        stock_rec.spools_count = new_count;
        // Legacy records identified stock by count alone, so stamp the flag before it can drop to 1.
        stock_rec.stock = Some(true);
        match store.update_spool(stock_rec, None).await {
            Ok(_) => Some(new_count),
            Err(err) => {
                error!("Failed to update stock {stock_id} count : {err:?}");
                None
            }
        }
    }

    /// Tells the stock bindings in the UI that the store changed under them.
    fn bump_stocks_revision(view_model: &Rc<RefCell<ViewModel>>) {
        let ui = view_model.borrow().ui_weak.unwrap();
        let ui_app_state = ui.global::<crate::app::AppState>();
        ui_app_state.set_stocks_revision(ui_app_state.get_stocks_revision() + 1);
    }

    async fn adjust_stock_count_async(view_model: Rc<RefCell<ViewModel>>, stock_id: String, delta: i32) {
        let store = view_model.borrow().store.clone();
        match Self::apply_stock_delta(&store, &stock_id, delta).await {
            Some(new_count) => {
                info!("Stock {stock_id} now holds {new_count} spools");
                Self::bump_stocks_revision(&view_model);
            }
            None => view_model.borrow().message_box(
                "Stock Notice",
                "Failed to change the stock count",
                "",
                crate::app::StatusType::Error,
                -1,
            ),
        }
    }

    async fn delete_stock_async(view_model: Rc<RefCell<ViewModel>>, stock_id: String) {
        let store = view_model.borrow().store.clone();
        if !store.get_spool_by_id(&stock_id).is_some_and(|rec| rec.is_stock()) {
            error!("Refusing to delete {stock_id}: it isn't a stock record");
            return;
        }
        match store.delete_spool(&stock_id).await {
            Ok(()) => {
                info!("Deleted stock record {stock_id}");
                Self::bump_stocks_revision(&view_model);
            }
            Err(err) => {
                error!("Failed to delete stock {stock_id} : {err:?}");
                view_model.borrow().message_box(
                    "Stock Notice",
                    "Failed to delete the stock record",
                    &err.to_string(),
                    crate::app::StatusType::Error,
                    -1,
                );
            }
        }
    }

    /// Copies the staged spool's filament details into a new stock record holding one spool.
    /// The stock starts out full at the label weight (falling back to the spool's new-spool weight
    /// when there is no label weight), and carries no tag and no actual location of its own.
    async fn create_stock_from_spool_async(view_model: Rc<RefCell<ViewModel>>, spool_id: String) {
        let store = view_model.borrow().store.clone();
        let Some(spool_rec) = store.get_spool_by_id(&spool_id) else {
            view_model.borrow().message_box(
                "Stock Notice",
                &format!("Spool {spool_id} not Found"),
                "",
                crate::app::StatusType::Error,
                -1,
            );
            return;
        };
        // Weights are gross (filament + core), so the label weight needs the core added back on.
        let full_weight = match spool_rec.weight_advertised.filter(|label| *label > 0) {
            Some(label_weight) => {
                let core_weight = spool_rec
                    .weight_core
                    .or_else(|| spool_rec.weight_new.map(|weight_new| weight_new - label_weight))
                    .unwrap_or(0);
                Some(label_weight + core_weight)
            }
            None => spool_rec.weight_new,
        };
        let stock_rec = SpoolRecord {
            id: String::new(),
            tag_id: Vec::new(),
            weight_new: full_weight,
            weight_current: full_weight,
            consumed_since_add: 0.0,
            consumed_since_weight: 0.0,
            added_time: None,
            encode_time: None,
            added_full: Some(true),
            ext_has_k: false,
            data_origin: String::new(),
            tag_type: String::new(),
            actual_location: String::new(),
            spools_count: 1,
            stock: Some(true),
            ..spool_rec
        };
        match store.add_spool(stock_rec, SpoolRecordExt::default()).await {
            Ok(new_stock_id) => {
                info!("Created stock record {new_stock_id} from spool {spool_id}");
                Self::bump_stocks_revision(&view_model);
                view_model.borrow().message_box(
                    "Stock Notice",
                    &format!("Created stock #{new_stock_id} from spool #{spool_id}"),
                    "",
                    crate::app::StatusType::Success,
                    -1,
                );
            }
            Err(err) => {
                error!("Failed to create stock from spool {spool_id} : {err:?}");
                view_model.borrow().message_box(
                    "Critical Store Notice",
                    "Failed to create the stock record",
                    &err.to_string(),
                    crate::app::StatusType::Error,
                    -1,
                );
            }
        }
    }



    /// Undo of `import_definition_tag_to_inventory_async`: Back on the pages that follow the
    /// import must leave no trace of the record it created. `delete_spool` also drops the
    /// tag-id index entries and the ext file, so the auto-linked tag becomes free again.
    async fn discard_imported_spool_async(view_model: Rc<RefCell<ViewModel>>, spool_id: String, restore_stock_id: String) {
        let store = view_model.borrow().store.clone();
        let ui = view_model.borrow().ui_weak.unwrap();
        let ui_app_state = ui.global::<crate::app::AppState>();
        match store.delete_spool(&spool_id).await {
            Ok(()) => {
                info!("Discarded imported spool record {spool_id}");
                {
                    let mut vm = view_model.borrow_mut();
                    if vm.recently_added_spool_id.as_deref() == Some(spool_id.as_str()) {
                        vm.recently_added_spool_id = None;
                    }
                    vm.filament_staging.borrow_mut().clear();
                }
                // The spool is gone, so the stock it was taken out of gets it back.
                if !restore_stock_id.is_empty() {
                    Self::apply_stock_delta(&store, &restore_stock_id, 1).await;
                    Self::bump_stocks_revision(&view_model);
                }
                ui_app_state.invoke_empty_spool_staging();
                ui_app_state.invoke_discard_imported_spool_status(SharedString::new());
            }
            Err(err) => {
                error!("Failed to discard imported spool {spool_id} : {err:?}");
                ui_app_state.invoke_discard_imported_spool_status(slint::format!("Couldn't undo: {err}"));
            }
        }
    }
    async fn link_tag_to_spool_id_async(
        view_model: Rc<RefCell<ViewModel>>,
        tag_id: String,
        tag_type: String,
        spool_id: String,
        mode: LinkTagMode,
        final_step: bool,
    ) {
        let store = view_model.borrow().store.clone();
        if let Some(mut spool_rec) = store.get_spool_by_id(&spool_id) {
            let ui = view_model.borrow().ui_weak.unwrap();
            let ui_app_state = ui.global::<crate::app::AppState>();

            if spool_rec.spools_count > 1 {
                ui_app_state.invoke_link_tag_to_spool_id_status("Can't link Stock".into());
                return;
            }

            match mode {
                LinkTagMode::ToUntaggedSpool => {
                    if spool_rec.has_valid_tag_id() {
                        ui_app_state.invoke_link_tag_to_spool_id_status("Spool Is Tagged".into());
                        return;
                    }
                }
                LinkTagMode::ToTaggedSpool => {
                    if !spool_rec.has_valid_tag_id() {
                        ui_app_state.invoke_link_tag_to_spool_id_status("Spool Is Not Tagged".into());
                        return;
                    }
                    if spool_rec.linked_tag_ids().any(|existing_tag_id| existing_tag_id == tag_id) {
                        ui_app_state.invoke_link_tag_to_spool_id_status("Tag Already Linked to Spool".into());
                        return;
                    }
                }
            }

            if let Some(existing_spool) = store.get_spool_by_hex_tag(&tag_id)
                && existing_spool.id != spool_id
            {
                ui_app_state.invoke_link_tag_to_spool_id_status(format!("Tag Already Linked to Spool {}", existing_spool.id).to_shared_string());
                return;
            }

            spool_rec.tag_id = match mode {
                LinkTagMode::ToUntaggedSpool => vec![tag_id.clone()],
                LinkTagMode::ToTaggedSpool => {
                    let mut tag_ids = spool_rec.tag_id;
                    tag_ids.push(tag_id.clone());
                    tag_ids
                }
            };
            spool_rec.tag_type = tag_type.clone();
            let store_res = store.update_spool(spool_rec.clone(), None).await;
            match store_res {
                Ok(_) => {
                    ui_app_state.invoke_link_tag_to_spool_id_status(SharedString::new());
                    view_model
                        .borrow()
                        .filament_staging
                        .borrow_mut()
                        .set_spool_record(spool_rec, StagingOrigin::Scanned);
                    view_model.borrow().filament_staging.borrow_mut().set_scanned_tag_id(Some(tag_id.clone()));
                    // Record the scan notice even if the linking wizard still has steps left.
                    view_model.borrow().display_filament_staging_direct(final_step, true);
                    Self::set_staging_rec_ext_async(view_model.clone()).await;
                }
                Err(err) => {
                    error!("Failed to link tag {tag_id} to spool_id {spool_id}: {err:?}");
                    ui_app_state.invoke_link_tag_to_spool_id_status(format!("Failed to link tag to spool {spool_id}: {err:?}").to_shared_string());
                }
            }
        } else {
            error!("Failed to link tag {tag_id} to spool_id {spool_id}: Spool Id not Found");
            let ui = view_model.borrow().ui_weak.unwrap();
            let ui_app_state = ui.global::<crate::app::AppState>();
            ui_app_state.invoke_link_tag_to_spool_id_status(format!("Spool Id {spool_id} Not Found").to_shared_string());
        }
    }

    async fn unlink_spool_tags_async(view_model: Rc<RefCell<ViewModel>>, spool_id: String, mode: UnlinkTagMode) {
        let (store, scanned_tag_id, ui) = {
            let view_model_borrow = view_model.borrow();
            (
                view_model_borrow.store.clone(),
                view_model_borrow.filament_staging.borrow().scanned_tag_id().map(ToString::to_string),
                view_model_borrow.ui_weak.unwrap(),
            )
        };
        let ui_app_state = ui.global::<crate::app::AppState>();
        // The new-tag-scan flow reports on its own page; the staging flow uses a message box.
        let specific_tag = matches!(mode, UnlinkTagMode::SpecificTag { .. });
        let report = |success: bool, message: String| {
            if specific_tag {
                ui_app_state.invoke_unlink_extra_tag_status(if success { SharedString::new() } else { message.to_shared_string() });
            } else {
                ui_app_state.invoke_unlink_spool_id_tags_status(spool_id.to_shared_string(), success, message.to_shared_string());
            }
        };
        if let Some(mut spool_rec) = store.get_spool_by_id(&spool_id) {
            let unlink_message = match &mode {
                UnlinkTagMode::AllTags => {
                    spool_rec.tag_id.clear();
                    spool_rec.tag_type = "".to_string();
                    spool_rec.encode_time = None;
                    format!("Spool {spool_id} Unlinked From All Tags")
                }
                UnlinkTagMode::ScannedTag | UnlinkTagMode::SpecificTag { .. } => {
                    let unlink_tag_id = match &mode {
                        UnlinkTagMode::SpecificTag { tag_id } => Some(tag_id.clone()),
                        _ => scanned_tag_id.clone(),
                    };
                    let Some(unlink_tag_id) = unlink_tag_id else {
                        report(false, "Unlink operation is no longer valid".to_string());
                        return;
                    };
                    // Removing a spool's only tag is what "Unlink All" is for.
                    if spool_rec.linked_tag_ids().count() <= 1 {
                        report(false, "No choice available: spool has one tag".to_string());
                        return;
                    }
                    let prev_len = spool_rec.tag_id.len();
                    spool_rec.tag_id.retain(|tag_id| tag_id != &unlink_tag_id);
                    if spool_rec.tag_id.len() == prev_len {
                        report(false, "Tag is not linked to this spool".to_string());
                        return;
                    }
                    format!("Spool {spool_id} Unlinked From Tag")
                }
            };
            match store.update_spool(spool_rec.clone(), None).await {
                Ok(_) => {
                    let filament_staging_rc = {
                        let view_model_borrow = view_model.borrow();
                        view_model_borrow.filament_staging.clone()
                    };
                    let mut filament_staging = filament_staging_rc.borrow_mut();
                    match &mode {
                        UnlinkTagMode::AllTags => {
                            filament_staging.clear();
                            drop(filament_staging);
                            ui_app_state.invoke_empty_spool_staging();
                        }
                        UnlinkTagMode::ScannedTag | UnlinkTagMode::SpecificTag { .. } => {
                            filament_staging.update_spool_rec_keep_rest(spool_rec);
                            // Only the scanned tag disappearing invalidates the staged scan.
                            let unlinked_scanned = match &mode {
                                UnlinkTagMode::SpecificTag { tag_id } => scanned_tag_id.as_deref() == Some(tag_id.as_str()),
                                _ => true,
                            };
                            if unlinked_scanned {
                                filament_staging.set_scanned_tag_id(None);
                            }
                            drop(filament_staging);
                            view_model.borrow().display_filament_staging(false);
                        }
                    }

                    report(true, unlink_message);
                }
                Err(err) => {
                    error!("Failed to unlink tags for spool_id {spool_id} ({mode:?}): {err:?}");
                    report(false, format!("Failed to unlink tags for spool {spool_id}: {err}"));
                }
            }
        } else {
            error!("Failed to unlink tags for spool_id {spool_id} ({mode:?}): Spool Id not found");
            report(false, format!("Spool Id {spool_id} Not Found"));
        }
    }
    async fn set_staging_rec_ext_async(view_model: Rc<RefCell<ViewModel>>) {
        let spool_id = {
            let view_model_borrow = view_model.borrow();
            let filament_staging = view_model_borrow.filament_staging.borrow();
            filament_staging.spool_rec().map(|spool_rec| spool_rec.id.clone())
        };
        if let Some(spool_id) = spool_id {
            let store = view_model.borrow().store.clone();
            if let Ok(spool_rec_ext) = store.get_spool_ext_by_id(&spool_id).await {
                let vm = view_model.borrow();
                let mut staging = vm.filament_staging.borrow_mut();
                if staging.spool_rec().is_some_and(|spool| spool.id == spool_id) {
                    staging.set_spool_record_ext(spool_rec_ext);
                    drop(staging);
                    vm.display_filament_staging(false);
                }
            }
        }
    }

    // A negative weight_new leaves the recorded full weight unchanged.
    async fn set_spool_weight_async(
        view_model: Rc<RefCell<ViewModel>>,
        spool_id: String,
        weight_current: i32,
        weight_new: i32,
        final_step: bool,
        trigger: WeighTrigger,
    ) {
        let store = view_model.borrow().store.clone();
        let mut previous = None;
        let saved = store
            .weigh_spool(&spool_id, weight_current, weight_new, || {
                // Read under the write lock, so undo restores exactly what this write replaces.
                previous = store.get_spool_by_id(&spool_id);
                let WeighTrigger::ScanAutoWeigh { pending, .. } = trigger else { return true };
                let vm = view_model.borrow();
                let ready = {
                    let mut staging = vm.filament_staging.borrow_mut();
                    staging.spool_rec().is_some_and(|spool_rec| spool_rec.id == spool_id)
                        && staging.scan_auto_weigh.take_ready(pending, Instant::now().as_millis())
                };
                if ready {
                    vm.ui_weak
                        .unwrap()
                        .global::<crate::app::AppState>()
                        .set_scan_auto_weigh_feedback(Self::ui_scan_auto_weigh_feedback(Feedback::Saving));
                }
                ready
            })
            .await;
        if let WeighTrigger::ScanAutoWeigh { pending, .. } = trigger {
            let vm = view_model.borrow();
            if vm.filament_staging.borrow_mut().scan_auto_weigh.finish_save(pending) {
                vm.ui_weak
                    .unwrap()
                    .global::<crate::app::AppState>()
                    .set_scan_auto_weigh_feedback(crate::app::ScanAutoWeighFeedback::default());
            }
        }
        match saved {
            Ok(Some(spool_rec)) => {
                let from_console = matches!(trigger, WeighTrigger::Console(_));
                let prev_weight = previous.as_ref().and_then(|spool| spool.weight_current).unwrap_or(-1);
                // The scale button and scan auto weigh commit with no confirmation, so keep what they overwrote.
                view_model.borrow_mut().weight_undo = previous.filter(|_| !from_console).map(|spool| WeightUndo {
                    spool_id: spool_id.clone(),
                    weight_current: spool.weight_current,
                    consumed_since_weight: spool.consumed_since_weight,
                });
                let vm = view_model.borrow();
                let still_staged = vm.filament_staging.borrow().spool_rec().is_some_and(|staged| staged.id == spool_id);
                if still_staged {
                    vm.filament_staging.borrow_mut().update_spool_rec_keep_rest(spool_rec);
                    vm.display_filament_staging(final_step);
                }
                let ui = vm.ui_weak.unwrap();
                let ui_app_state = ui.global::<crate::app::AppState>();
                let source = match trigger {
                    WeighTrigger::Console(source) | WeighTrigger::ScaleButton(source) => source,
                    WeighTrigger::ScanAutoWeigh { source, .. } => Some(source),
                };
                ui_app_state.invoke_updated_spool_weight(
                    spool_id.into(),
                    from_console,
                    source.is_some(),
                    Self::ui_scale_source(source.unwrap_or(ScaleSource::Local)),
                    prev_weight,
                    weight_current,
                );
            }
            Ok(None) => (),
            Err(err) => {
                error!("Failed to Update Spool {spool_id} Weight");
                view_model.borrow().message_box(
                    "Inventory Notice",
                    &format!("Failed to Update Spool {spool_id} Weight"),
                    &err.to_string(),
                    crate::app::StatusType::Error,
                    0,
                );
            }
        }
    }

    async fn confirm_suggested_storage(view_model: Rc<RefCell<ViewModel>>, spool_id: String, location: String) {
        let saved = if let Some(location) = ManagedLocation::parse(&location) {
            let store = view_model.borrow().store.clone();
            store.place_in_suggested_storage(&spool_id, location).await
        } else {
            Ok(None)
        };
        let vm = view_model.borrow();
        let error = match saved {
            Ok(Some(spool)) => {
                vm.refresh_staging_spool(spool);
                vm.message_box("Storage Notice", "Updated Spool's Actual Location", "", crate::app::StatusType::Success, -1);
                ""
            }
            Ok(None) => "This location is no longer available",
            Err(err) => {
                error!("Failed to save suggested storage location for spool {spool_id}: {err}");
                "Couldn't save the location"
            }
        };
        vm.ui_weak.unwrap().global::<crate::app::AppState>().invoke_storage_suggestion_finished(
            spool_id.into(), location.into(), error.into(),
        );
    }

    fn refresh_staging_spool(&self, spool: SpoolRecord) {
        let is_staged = self.filament_staging.borrow().spool_rec().is_some_and(|staged| staged.id == spool.id);
        if is_staged {
            self.filament_staging.borrow_mut().update_spool_rec_keep_rest(spool);
            self.display_filament_staging(false);
        }
    }

    /// Puts back what the last quick-weight update overwrote. Only that path records an undo.
    async fn undo_spool_weight_async(view_model: Rc<RefCell<ViewModel>>) {
        let Some(undo) = view_model.borrow_mut().weight_undo.take() else {
            return;
        };
        let store = view_model.borrow().store.clone();
        let Some(mut spool_rec) = store.get_spool_by_id(&undo.spool_id) else {
            error!("Failed to undo weight for spool {}: Spool Id not found", undo.spool_id);
            return;
        };
        spool_rec.weight_current = undo.weight_current;
        spool_rec.consumed_since_weight = undo.consumed_since_weight;
        match store.update_spool(spool_rec.clone(), None).await {
            Ok(_) => {
                let view_model_borrow = view_model.borrow();
                view_model_borrow.filament_staging.borrow_mut().update_spool_rec_keep_rest(spool_rec);
                view_model_borrow.display_filament_staging(false);
            }
            Err(err) => {
                error!("Failed to undo weight for spool {} : {err:?}", undo.spool_id);
                view_model.borrow().message_box(
                    "Inventory Notice",
                    &format!("Failed to Undo Spool {} Weight", undo.spool_id),
                    &err.to_string(),
                    crate::app::StatusType::Error,
                    0,
                );
            }
        }
    }

    async fn update_spool_rec_async(view_model: Rc<RefCell<ViewModel>>, spool_rec: Box<SpoolRecord>, message_box: Option<MessageBox>) {
        let store = view_model.borrow().store.clone();
        match store.update_spool(*spool_rec.clone(), None).await {
            Ok(_) => {
                let view_model_borrow = view_model.borrow();
                view_model_borrow.refresh_staging_spool(*spool_rec);
                if let Some(message_box) = message_box {
                    view_model_borrow.message_box(
                        &message_box.title,
                        &message_box.text,
                        &message_box.text2,
                        crate::app::StatusType::Success,
                        message_box.timeout,
                    );
                }
            }
            Err(_) => {
                let view_model_borrow = view_model.borrow();
                let ui = view_model_borrow.ui_weak.unwrap();
                let ui_app_state = ui.global::<crate::app::AppState>();
                info!("Error updating spool in store");

                ui_app_state.invoke_show_message_box(
                    "Critical Store Notice".into(),
                    "Error Updating Spool in Store".into(),
                    SharedString::new(),
                    crate::app::StatusType::Error,
                    -1,
                );
            }
        }
    }

    async fn configure_slot_with_spool_async(
        view_model: Rc<RefCell<ViewModel>>,
        printer_id: PrinterId,
        slot_id: SlotId,
        spool_id: String,
        only_spool_id: bool,
        reapply_only_if_current: bool,
    ) {
        let (manager_index, snapshot) = match view_model.borrow().printer_snapshot_by_id(&printer_id) {
            Some(snapshot) => snapshot,
            None => {
                error!(
                    "Printer {} not found when trying to configure slot {}",
                    printer_id.as_str(),
                    slot_id.as_str()
                );
                view_model.borrow().message_box(
                    "Configure Slot Notice",
                    &format!("Printer {} Not Found", printer_id.as_str()),
                    "",
                    crate::app::StatusType::Error,
                    0,
                );
                return;
            }
        };
        let capabilities = view_model
            .borrow()
            .printer_manager
            .borrow()
            .capabilities_at(manager_index)
            .unwrap_or_default();
        let full_slot_description = Self::slot_description_from_snapshot(&snapshot, slot_id.as_str());
        let ui = view_model.borrow().ui_weak.unwrap();
        let ui_app_state = ui.global::<crate::app::AppState>();

        if !snapshot.connected {
            ui_app_state.invoke_slot_operation_failed("Configure".into(), full_slot_description.into(), "Printer disconnected".into());
            return;
        }
        if !(capabilities.material_slot_assign && capabilities.material_slot_set_spool_id) {
            ui_app_state.invoke_slot_operation_failed("Configure".into(), full_slot_description.into(), "Material assignment unsupported".into());
            return;
        }

        let store = view_model.borrow().store.clone();
        if let Some(spool_rec) = store.get_spool_by_id(&spool_id) {
            let mut full_spool_rec = FullSpoolRecord {
                spool_rec,
                spool_rec_ext: SpoolRecordExt::default(),
            };
            if !only_spool_id && full_spool_rec.spool_rec.ext_has_k {
                match store.get_spool_ext_by_id(&spool_id).await {
                    Ok(spool_rec_ext) => {
                        full_spool_rec.spool_rec_ext = spool_rec_ext;
                    }
                    Err(err) => {
                        error!("Failed to load Spool {spool_id} Extended Info when configuring slot");
                        view_model.borrow().message_box(
                            "Configure Slot Notice",
                            &format!("Error Loading Spool {spool_id} Extended Info"),
                            &err.to_string(),
                            crate::app::StatusType::Error,
                            0,
                        );
                    }
                }
            }

            let dispatch_result = if let Some(filament_info) = view_model
                .borrow()
                .get_filament_info(&full_spool_rec.spool_rec.slicer_filament, Some(&full_spool_rec.spool_rec.material_type))
            {
                let mode = if only_spool_id {
                    SlotAssignMode::SpoolIdOnly
                } else {
                    SlotAssignMode::WritePrinterMaterial
                };
                let temps = FilamentTemps {
                    nozzle_min_c: Some(filament_info.nozzle_temp_low as u32),
                    nozzle_max_c: Some(filament_info.nozzle_temp_high as u32),
                };
                let vm = view_model.borrow();
                // The insertion event can only reapply the assignment it observed.
                if reapply_only_if_current && vm.assigned_slot_spool_id(&printer_id, &slot_id).as_deref() != Some(spool_id.as_str()) {
                    return;
                }
                vm.dispatch_slot_assignment(&printer_id, &slot_id, &full_spool_rec, temps, mode)
            } else {
                error!("Failed to resolve filament temps for spool {spool_id}");
                ui_app_state.invoke_slot_operation_failed(
                    "Configure".into(),
                    full_slot_description.into(),
                    slint::format!("Spool {spool_id} Missing Required Information"),
                );
                return;
            };
            match dispatch_result {
                Ok(displaced_spool_id) => {
                    let staged_spool = view_model.borrow().stage_replaced_slot_spool(&printer_id, displaced_spool_id.as_deref());
                    if !full_spool_rec.spool_rec.actual_location.is_empty() {
                        let mut spool_rec = Box::new(full_spool_rec.spool_rec.clone());
                        spool_rec.actual_location = String::new();
                        let _ = view_model.borrow().dispatch_async_task(AppAsyncTaskRequest::UpdateSpoolRec {
                            spool_rec,
                            message_box: None,
                        });
                    }
                    let selected_manager_index = {
                        let view_model_borrow = view_model.borrow();
                        view_model_borrow.selected_manager_index()
                    };
                    if selected_manager_index == Some(manager_index) {
                        view_model.borrow().update_slot_groups_from_selected_printer();
                    }
                    let target_printer_id = view_model.borrow().printer_id_for_manager_index(manager_index).unwrap_or_default();
                    ui_app_state.invoke_slot_update_succeeded(
                        "Configure".into(),
                        full_slot_description.into(),
                        slot_id.as_str().into(),
                        target_printer_id.into(),
                        staged_spool,
                    );
                }
                Err(err) => {
                    ui_app_state.invoke_slot_operation_failed("Configure".into(), full_slot_description.into(), slint::format!("{err:?}"))
                }
            }
        } else {
            error!("Spool {spool_id} not found when trying to configure slot {}", slot_id.as_str());
            ui_app_state.invoke_slot_operation_failed(
                "Configure".into(),
                full_slot_description.into(),
                format!("Spool {spool_id} Not Found").into(),
            );
        }
    }

    async fn configure_staging_to_slot_async(
        view_model: Rc<RefCell<ViewModel>>, printer_id: PrinterId, slot_id: SlotId, removed_spool_id: Option<&str>,
    ) {
        let (manager_index, snapshot) = match view_model.borrow().printer_snapshot_by_id(&printer_id) {
            Some(snapshot) => snapshot,
            None => {
                error!(
                    "Printer {} not found when trying to configure slot {} from staging",
                    printer_id.as_str(),
                    slot_id.as_str()
                );
                return;
            }
        };
        let capabilities = view_model
            .borrow()
            .printer_manager
            .borrow()
            .capabilities_at(manager_index)
            .unwrap_or_default();
        let full_slot_description = Self::slot_description_from_snapshot(&snapshot, slot_id.as_str());
        let ui = view_model.borrow().ui_weak.unwrap();
        let ui_app_state = ui.global::<crate::app::AppState>();

        if !snapshot.connected {
            ui_app_state.invoke_slot_operation_failed("Configure".into(), full_slot_description.into(), "Printer disconnected".into());
            return;
        }
        if !(capabilities.material_slot_assign && capabilities.material_slot_set_spool_id) {
            ui_app_state.invoke_slot_operation_failed("Configure".into(), full_slot_description.into(), "Material assignment unsupported".into());
            return;
        }

        let full_spool_rec = {
            let view_model_borrow = view_model.borrow();
            let filament_staging = view_model_borrow.filament_staging.borrow();
            let Some(full_spool_rec) = filament_staging.full_spool_rec().clone() else {
                return;
            };
            full_spool_rec
        };
        let filament_info = view_model
            .borrow()
            .get_filament_info(&full_spool_rec.spool_rec.slicer_filament, Some(&full_spool_rec.spool_rec.material_type));
        let Some(filament_info) = filament_info else {
            ui_app_state.invoke_slot_operation_failed(
                "Configure".into(),
                full_slot_description.into(),
                slint::format!("Spool {} Missing Required Information", full_spool_rec.spool_rec.id),
            );
            return;
        };

        let dispatch_result = view_model.borrow().dispatch_slot_assignment(
            &printer_id,
            &slot_id,
            &full_spool_rec,
            FilamentTemps {
                nozzle_min_c: Some(filament_info.nozzle_temp_low as u32),
                nozzle_max_c: Some(filament_info.nozzle_temp_high as u32),
            },
            SlotAssignMode::WritePrinterMaterial,
        );

        match dispatch_result {
            Ok(displaced_spool_id) => {
                if !full_spool_rec.spool_rec.actual_location.is_empty() {
                    let mut spool_rec = Box::new(full_spool_rec.spool_rec.clone());
                    spool_rec.actual_location = String::new();
                    let _ = view_model.borrow().dispatch_async_task(AppAsyncTaskRequest::UpdateSpoolRec {
                        spool_rec,
                        message_box: None,
                    });
                }
                let staged_spool = view_model.borrow().finish_staging_slot_assignment(&printer_id, displaced_spool_id.as_deref(), removed_spool_id);

                let selected_manager_index = {
                    let view_model_borrow = view_model.borrow();
                    view_model_borrow.selected_manager_index()
                };
                if selected_manager_index == Some(manager_index) {
                    view_model.borrow().update_slot_groups_from_selected_printer();
                }
                let target_printer_id = view_model.borrow().printer_id_for_manager_index(manager_index).unwrap_or_default();
                ui_app_state.invoke_slot_update_succeeded(
                    "Configure".into(),
                    full_slot_description.into(),
                    slot_id.as_str().into(),
                    target_printer_id.into(),
                    staged_spool,
                );
            }
            Err(err) => {
                ui_app_state.invoke_slot_operation_failed("Configure".into(), full_slot_description.into(), slint::format!("{err:?}"));
            }
        }
    }

    async fn handle_material_slot_presence_changed_async(
        view_model: Rc<RefCell<ViewModel>>,
        printer_id: PrinterId,
        changes: Vec<MaterialSlotPresenceChange>,
    ) {
        let mut insertions = changes.iter().filter(|change| change.change == MaterialSlotPresenceChangeKind::Inserted);
        if let Some(inserted_change) = insertions.next() && insertions.next().is_none()
            && inserted_change.load_token.is_none()
        {
            info!("Single slot {} is loading now", inserted_change.slot_id.as_str());
            if view_model.borrow().has_staged_spool() {
                Self::assign_staging_on_load(view_model.clone(), printer_id.clone(), inserted_change.slot_id.clone(), None).await;
            } else if let Some(spool_id) = &inserted_change.spool_id {
                Self::configure_slot_with_spool_async(
                    view_model.clone(),
                    printer_id.clone(),
                    inserted_change.slot_id.clone(),
                    spool_id.clone(),
                    false,
                    true,
                )
                .await;
            }
        }

        let removed_spool_id = changes
            .iter()
            .filter(|change| change.change == MaterialSlotPresenceChangeKind::Removed)
            .find_map(|change| change.spool_id.as_deref());
        if let Some(spool_id) = removed_spool_id
            && view_model.borrow().stage_unloaded_spool(spool_id)
        {
            Self::set_staging_rec_ext_async(view_model.clone()).await;
        }
    }

    fn has_staged_spool(&self) -> bool {
        !matches!(self.filament_staging.borrow().origin(), StagingOrigin::Unloaded | StagingOrigin::Empty)
    }

    async fn assign_staging_on_load(
        view_model: Rc<RefCell<ViewModel>>, printer_id: PrinterId, slot_id: SlotId, removed_spool_id: Option<&str>,
    ) {
        view_model.borrow().ui_weak.unwrap().global::<crate::app::AppState>().invoke_spool_loaded_when_staging_loaded();
        Self::configure_staging_to_slot_async(view_model, printer_id, slot_id, removed_spool_id).await;
    }

    pub fn get_spools_in_printers(&self) -> HashMap<String, String> {
        // spool_id,
        // location: A1 / B3 /... or Ext
        let mut locations = HashMap::new();
        let printer_manager = self.printer_manager.borrow();
        let num_of_printers = printer_manager.len();
        for printer_index in 0..num_of_printers {
            let Some(snapshot) = printer_manager.snapshot_at(printer_index) else {
                continue;
            };
            for slot in snapshot.slot_groups.iter().flat_map(|group| group.slots.iter()) {
                let Some(spool_id) = &slot.spool_id else {
                    continue;
                };
                let slot_name = if slot.short_name.is_empty() {
                    slot.display_name.as_str()
                } else {
                    slot.short_name.as_str()
                };
                if num_of_printers > 1 {
                    locations.insert(spool_id.clone(), format!("{} @ {}", slot_name, snapshot.name));
                } else {
                    locations.insert(spool_id.clone(), format!("{} @ Printer", slot_name));
                }
            }
        }
        locations
    }

    pub fn get_api_printer_slots(&self) -> ApiPrinterSlotsResponse {
        let printer_manager = self.printer_manager.borrow();
        let printers = (0..printer_manager.len())
            .filter_map(|printer_index| {
                let snapshot = printer_manager.snapshot_at(printer_index)?;
                let slot_groups = snapshot
                    .slot_groups
                    .iter()
                    .map(|group| ApiPrinterSlotGroup {
                        id: group.id.clone(),
                        native_id: group.native_id.clone(),
                        kind: group.kind,
                        slots: group
                            .slots
                            .iter()
                            .map(|slot| {
                                let spool = slot.spool_id.as_ref().and_then(|spool_id| self.store.get_spool_by_id(spool_id));
                                ApiPrinterSlot {
                                    id: slot.id.as_str().to_string(),
                                    native_id: slot.native_id.clone(),
                                    spool_id: slot.spool_id.clone(),
                                    spool_brand: spool.as_ref().map(|spool| spool.brand.clone()),
                                    spool_material_type: spool.as_ref().map(|spool| spool.material_type.clone()),
                                    spool_material_subtype: spool.as_ref().map(|spool| spool.material_subtype.clone()),
                                    spool_color_name: spool.as_ref().map(|spool| spool.color_name.clone()),
                                    weight_net: self.weight_left_snapshot(slot).filter(|weight| weight.is_finite()),
                                }
                            })
                            .collect(),
                    })
                    .collect();

                Some(ApiPrinterSlotsPrinter {
                    id: snapshot.id.0,
                    native_id: snapshot.native_id,
                    kind: snapshot.kind,
                    slot_groups,
                })
            })
            .collect();

        ApiPrinterSlotsResponse { printers }
    }

    pub fn get_printers_filament_pa(&self, filament_id: &str) -> Vec<(String, String, u32, Vec<BambuPressureAdvanceEntry>)> {
        let printer_manager = self.printer_manager.borrow();
        let mut printers = Vec::new();
        for printer_index in 0..printer_manager.len() {
            let Some(snapshot) = printer_manager.snapshot_at(printer_index) else {
                continue;
            };
            if snapshot.kind != printer_domain::PrinterDriverKind::Bambu {
                continue;
            }
            let entries = match printer_manager.query_driver_specific_at(
                printer_index,
                DriverSpecificQuery::Bambu(BambuDriverQuery::PressureAdvanceEntries {
                    filament_id: filament_id.to_string(),
                }),
            ) {
                Ok(DriverSpecificQueryResult::Bambu(BambuDriverQueryResult::PressureAdvanceEntries(entries))) => entries,
                Err(err) => {
                    error!("Failed to query Bambu pressure advance entries for {}: {err:?}", snapshot.native_id);
                    Vec::new()
                }
            };
            printers.push((snapshot.native_id, snapshot.name, snapshot.num_extruders, entries));
        }
        printers
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_calibration_to_printer(
        &self,
        printer_serial: &str,
        extruder_id: i32,
        nozzle_diameter: &str,
        nozzle_id: &str,
        filament_id: &str,
        setting_id: &str,
        k_value: &str,
        name: &str,
    ) -> Result<(), String> {
        let command = PrinterCommand::DriverSpecific(DriverSpecificCommand::Bambu(BambuDriverCommand::AddPressureAdvance(
            BambuAddPressureAdvance {
                extruder: extruder_id,
                diameter: nozzle_diameter.to_string(),
                nozzle_id: nozzle_id.to_string(),
                filament_id: filament_id.to_string(),
                setting_id: setting_id.to_string(),
                k_value: k_value.to_string(),
                name: name.to_string(),
            },
        )));
        let printer_id = {
            let printer_manager = self.printer_manager.borrow();
            (0..printer_manager.len()).find_map(|printer_index| {
                let snapshot = printer_manager.snapshot_at(printer_index)?;
                (snapshot.kind == printer_domain::PrinterDriverKind::Bambu && snapshot.native_id == printer_serial).then_some(snapshot.id)
            })
        }
        .ok_or_else(|| "Printer not found".to_string())?;

        self.printer_manager
            .borrow_mut()
            .dispatch_by_id(&printer_id, command)
            .map_err(|err| format!("{err:?}"))
    }

    pub fn update_firmware_versions(&self, fw: &[crate::app_ota::FirmwareInfo], updater: &crate::app_ota::UpdaterInfo) {
        let ui = self.ui_weak.unwrap();
        let ui_app_state: crate::app::AppState<'_> = ui.global::<crate::app::AppState>();
        let console_stable_info = fw
            .iter()
            .find(|fw| fw.product == AppOtaProduct::Console && fw.train == AppOtaTrain::Stable)
            .unwrap();
        let console_unstable_info = fw
            .iter()
            .find(|fw| fw.product == AppOtaProduct::Console && fw.train == AppOtaTrain::Unstable)
            .unwrap();
        let console_debug_info = fw
            .iter()
            .find(|fw| fw.product == AppOtaProduct::Console && fw.train == AppOtaTrain::Debug)
            .unwrap();
        let scale_stable_info = fw
            .iter()
            .find(|fw| fw.product == AppOtaProduct::Scale && fw.train == AppOtaTrain::Stable)
            .unwrap();
        let scale_unstable_info = fw
            .iter()
            .find(|fw| fw.product == AppOtaProduct::Scale && fw.train == AppOtaTrain::Unstable)
            .unwrap();
        let scale_debug_info = fw
            .iter()
            .find(|fw| fw.product == AppOtaProduct::Scale && fw.train == AppOtaTrain::Debug)
            .unwrap();
        let firmwares = crate::app::Firmwares {
            console_curr: self.framework.borrow_mut().settings.app_cargo_pkg_version.to_shared_string(),
            console_stable: console_stable_info.version.to_shared_string(),
            console_stable_newer: console_stable_info.newer,
            console_unstable: console_unstable_info.version.to_shared_string(),
            console_unstable_newer: console_unstable_info.newer,
            console_debug: console_debug_info.version.to_shared_string(),
            console_debug_newer: console_debug_info.newer,
            scale_curr: self.scale_version.clone().unwrap_or_default().to_shared_string(),
            scale_stable: scale_stable_info.version.to_shared_string(),
            scale_stable_newer: scale_version_is_newer(&scale_stable_info.version, self.scale_version.as_deref().unwrap_or_default()),
            scale_unstable: scale_unstable_info.version.to_shared_string(),
            scale_unstable_newer: scale_version_is_newer(&scale_unstable_info.version, self.scale_version.as_deref().unwrap_or_default()),
            scale_debug: scale_debug_info.version.to_shared_string(),
            scale_debug_newer: scale_debug_info.newer,
            updater_curr: if updater.managed {
                if updater.trusted && !updater.installed.is_empty() {
                    updater.installed.to_shared_string()
                } else {
                    "Untrusted".to_shared_string()
                }
            } else {
                "".to_shared_string()
            },
            updater_stable: if updater.managed {
                if updater.available.is_empty() {
                    "Unavailable".to_shared_string()
                } else {
                    updater.available.to_shared_string()
                }
            } else {
                "".to_shared_string()
            },
        };
        ui_app_state.invoke_notify_available_firmwares(firmwares);
    }
    pub fn get_printers_status(&self) -> Vec<PrinterInfo> {
        let mut printers_info = Vec::new();
        let snapshots = {
            let printer_manager = self.printer_manager.borrow();
            (0..printer_manager.len())
                .filter_map(|printer_index| {
                    let snapshot = printer_manager.snapshot_at(printer_index);
                    if snapshot.is_none() {
                        error!("Missing printer snapshot for printer index {printer_index}");
                    }
                    snapshot
                })
                .collect::<Vec<_>>()
        };

        for snapshot in snapshots {
            let native_id = snapshot.native_id.clone();

            let slots_sets = self.slot_sets_from_snapshot(&snapshot);
            let slot_set_display_groups = Self::slot_set_display_groups_from_snapshot(&snapshot);
            let internal_changer_count = snapshot
                .slot_groups
                .iter()
                .filter(|group| group.kind == printer_domain::SlotGroupKind::Mms)
                .count() as u32;

            let printer_info = PrinterInfo {
                printer_id: snapshot.id.0.clone(),
                printer_kind: snapshot.kind.clone(),
                printer_name: snapshot.name.clone(),
                printer_serial: native_id,
                connected: snapshot.connected,
                num_ams: Some(internal_changer_count),
                print_state: Self::print_state_from_snapshot(snapshot.print.state),
                progress_percent: snapshot.print.progress_percent.map(i32::from),
                remain_secs: snapshot.print.remaining_minutes.map(|v| (v.min(i32::MAX as u32 / 60) as i32) * 60),
                print_name: snapshot.print.job_name,
                layer: snapshot.print.current_layer.map(|v| v.min(i32::MAX as u32) as i32),
                num_layers: snapshot.print.total_layers.map(|v| v.min(i32::MAX as u32) as i32),
                print_stage: snapshot.print.stage_code,
                printer_activity: snapshot.printer_activity,
                print_error: snapshot.print_error_code,
                hms_errors: snapshot.system_error_codes,
                num_extruders: snapshot.num_extruders,
                slots_sets,
                slot_set_display_groups,
            };
            printers_info.push(printer_info);
        }
        printers_info
    }

    pub fn request_printer_command(&self, printer_id: &str, command: PrintControlCommand) -> Result<(), String> {
        let command = PrinterCommand::PrintControl(command);
        let printer_id = PrinterId::new(printer_id);

        self.printer_manager
            .borrow_mut()
            .dispatch_by_id(&printer_id, command)
            .map_err(|err| format!("{err:?}"))
    }

    fn handle_printer_event(&self, event: PrinterEvent) {
        let PrinterEvent { printer_id, kind } = event;
        match kind {
            PrinterEventKind::ConnectivityChanged { connected } => self.handle_printer_connectivity_changed(&printer_id, connected),
            PrinterEventKind::SnapshotChanged { change, snapshot } => self.handle_printer_snapshot_changed(&printer_id, &change, snapshot.as_ref()),
            PrinterEventKind::SlotTagScanned {
                slot_id,
                tag_id,
                only_spool_id,
            } => self.handle_slot_tag_scanned(&printer_id, &slot_id, &tag_id, only_spool_id),
            PrinterEventKind::MaterialSlotPresenceChanged { changes } => self.handle_material_slot_presence_changed(&printer_id, changes),
            PrinterEventKind::SlotStagingRequested { slot_id, token, removed_spool_id } => {
                if self.has_staged_spool() {
                    let _ = self.dispatch_async_task(AppAsyncTaskRequest::AssignStagingOnLoad { printer_id, slot_id, token, removed_spool_id });
                }
            }
            PrinterEventKind::SlotConfigurationFinished { slot_id, spool_id, displaced_spool_id, result } => {
                self.handle_slot_configuration_finished(&printer_id, &slot_id, &spool_id, displaced_spool_id.as_deref(), result);
            }
        }
    }

    fn handle_slot_configuration_finished(
        &self, printer_id: &PrinterId, slot_id: &SlotId, spool_id: &str, displaced_spool_id: Option<&str>,
        result: printer_domain::PrinterResult<SlotConfigurationOutcome>,
    ) {
        if result == Ok(SlotConfigurationOutcome::Unchanged) {
            return;
        }
        let Some((manager_index, snapshot)) = self.printer_snapshot_by_id(printer_id) else { return };
        let slot_description = Self::slot_description_from_snapshot(&snapshot, slot_id.as_str());
        let ui_handle = self.ui_weak.unwrap();
        let ui = ui_handle.global::<crate::app::AppState>();
        match result {
            Ok(outcome) => {
                let staged_spool = self.stage_replaced_slot_spool(printer_id, displaced_spool_id);
                if outcome == SlotConfigurationOutcome::SpoolAssigned
                    && let Some(mut spool) = self.store.get_spool_by_id(spool_id)
                    && !spool.actual_location.is_empty()
                {
                    spool.actual_location.clear();
                    let _ = self.dispatch_async_task(AppAsyncTaskRequest::UpdateSpoolRec { spool_rec: Box::new(spool), message_box: None });
                }
                if self.selected_manager_index() == Some(manager_index) {
                    self.update_slot_groups_from_snapshot(&snapshot);
                }
                let target_printer_id = self.printer_id_for_manager_index(manager_index).unwrap_or_default();
                ui.invoke_slot_update_succeeded(
                    "Configure".into(), slot_description.into(), slot_id.as_str().into(), target_printer_id.into(), staged_spool,
                );
            }
            Err(err) => {
                ui.invoke_slot_operation_failed("Configure".into(), slot_description.into(), slint::format!("{err:?}"));
            }
        }
    }

    fn handle_printer_snapshot_changed(&self, printer_id: &PrinterId, change: &PrinterChange, snapshot: &printer_domain::PrinterSnapshot) {
        if !matches!(change, PrinterChange::All | PrinterChange::Slots) {
            return;
        }

        let Some(manager_index) = self.printer_manager.borrow().index_by_id(printer_id) else {
            error!("Snapshot event for unknown printer {}", printer_id.as_str());
            return;
        };
        if self.selected_manager_index() != Some(manager_index) {
            return;
        }

        self.update_slot_groups_from_snapshot(snapshot);
    }

    fn handle_printer_connectivity_changed(&self, printer_id: &PrinterId, connected: bool) {
        let Some(manager_index) = self.printer_manager.borrow().index_by_id(printer_id) else {
            error!("Connectivity event for unknown printer {}", printer_id.as_str());
            return;
        };
        let Some(ui_index) = self.ui_index_for_manager_index(manager_index) else {
            error!("Connectivity event for printer without UI row {}", printer_id.as_str());
            return;
        };

        let ui_borrow = self.ui_weak.unwrap();
        let ui = ui_borrow.global::<crate::app::AppState>();
        let ui_printers = ui.get_available_printers();
        let Some(mut printer_row) = ui_printers.row_data(ui_index as usize) else {
            error!("Connectivity event for missing UI row {}", ui_index);
            return;
        };
        printer_row.connected = connected;
        ui_printers.set_row_data(ui_index as usize, printer_row);

        let printer_number = self
            .printer_manager
            .borrow()
            .printer_number_by_id(printer_id)
            .unwrap_or(manager_index + 1);

        if connected {
            term_info!(&"-".repeat(62));
            term_info!("Printer [{}] connected successfully", printer_number);
            term_info!(&"-".repeat(62));
        } else {
            term_info!("[{}] Printer disconnected", printer_number);
        }
    }

    fn handle_slot_tag_scanned(&self, printer_id: &PrinterId, slot_id: &SlotId, tag_id: &str, only_spool_id: bool) {
        let Some(manager_index) = self.printer_manager.borrow().index_by_id(printer_id) else {
            error!("Tag scan event for unknown printer {}", printer_id.as_str());
            return;
        };
        if let Some(spool_id) = self.store.get_spool_id_by_tag_id(tag_id) {
            let printer_number = self
                .printer_manager
                .borrow()
                .printer_number_at(manager_index)
                .unwrap_or(manager_index + 1);
            info!(
                "[{}] Tag is registered, setting slot's spool-id{}",
                printer_number,
                if only_spool_id { "" } else { " and configuring slot material/color/k" }
            );
            let _ = self.dispatch_async_task(AppAsyncTaskRequest::ConfigureSlotWithSpool {
                printer_id: printer_id.clone(),
                slot_id: slot_id.clone(),
                spool_id,
                only_spool_id,
            });
        }
    }

    fn handle_material_slot_presence_changed(&self, printer_id: &PrinterId, changes: Vec<MaterialSlotPresenceChange>) {
        let _ = self.dispatch_async_task(AppAsyncTaskRequest::HandleMaterialSlotPresenceChanged {
            printer_id: printer_id.clone(),
            changes,
        });
    }

    fn slot_sets_from_snapshot(&self, snapshot: &printer_domain::PrinterSnapshot) -> Vec<SlotSet> {
        snapshot
            .slot_groups
            .iter()
            .map(|group| SlotSet {
                id: group.id.clone(),
                kind: Self::legacy_slot_group_kind(group.kind),
                name: group.name.clone(),
                short_name: group.short_name.clone(),
                driver_info: group.driver_info.clone(),
                slots: group.slots.iter().map(|slot| self.slot_snapshot_str(slot)).collect(),
                temp: group.temperature_c,
                humidity: group.humidity_percent,
            })
            .collect()
    }

    fn slot_set_display_groups_from_snapshot(snapshot: &printer_domain::PrinterSnapshot) -> Vec<SlotSetDisplayGroup> {
        snapshot
            .slot_group_display_groups
            .iter()
            .map(|display_group| SlotSetDisplayGroup {
                id: display_group.id.clone(),
                name: display_group.name.clone(),
                short_name: display_group.short_name.clone(),
                slot_set_ids: display_group.slot_group_ids.clone(),
            })
            .collect()
    }

    fn legacy_slot_group_kind(kind: printer_domain::SlotGroupKind) -> SpoolsSlotsKind {
        match kind {
            printer_domain::SlotGroupKind::Mms => SpoolsSlotsKind::Ams,
            _ => SpoolsSlotsKind::Ext,
        }
    }

    fn slot_snapshot_str(&self, slot: &printer_domain::MaterialSlotSnapshot) -> String {
        let (material, color) = match &slot.filament {
            printer_domain::PrinterFilament::Known(filament_info) => (filament_info.material_type.as_str(), filament_info.color_codes.join(";")),
            printer_domain::PrinterFilament::Unknown => ("", String::new()),
        };
        format!(
            "{},{},{},{},{},{},{}",
            Self::legacy_slot_state(slot.state),
            material,
            color,
            slot.pressure_advance_value.as_str(),
            slot.spool_id.as_deref().unwrap_or(""),
            self.weight_display_snapshot(slot),
            i32::from(slot.used_in_print),
        )
    }

    fn legacy_slot_state(state: printer_domain::SlotState) -> &'static str {
        match state {
            printer_domain::SlotState::Unknown => "Unknown",
            printer_domain::SlotState::Empty => "Empty",
            printer_domain::SlotState::Occupied => "Spool",
            printer_domain::SlotState::Reading => "Reading",
            printer_domain::SlotState::Ready => "Ready",
            printer_domain::SlotState::InTool => "InTool",
            printer_domain::SlotState::Loading => "Loading",
            printer_domain::SlotState::Unloading => "Unloading",
            printer_domain::SlotState::Loaded => "Loaded",
            printer_domain::SlotState::Error => "Error",
        }
    }

    fn print_state_from_snapshot(state: printer_domain::PrintState) -> PrintState {
        match state {
            printer_domain::PrintState::Unknown => PrintState::Unknown,
            printer_domain::PrintState::Idle => PrintState::Idle,
            printer_domain::PrintState::Slicing => PrintState::Slicing,
            printer_domain::PrintState::Preparing => PrintState::Prepare,
            printer_domain::PrintState::Printing => PrintState::Running,
            printer_domain::PrintState::Paused => PrintState::Pause,
            printer_domain::PrintState::Finished => PrintState::Finish,
            printer_domain::PrintState::Failed => PrintState::Failed,
            printer_domain::PrintState::Canceled => PrintState::Canceled,
        }
    }

    fn weight_display_snapshot(&self, slot: &printer_domain::MaterialSlotSnapshot) -> String {
        if let Some(weight_left) = self.weight_left_snapshot(slot) {
            if slot.estimated_unconverted_g > 0.0 {
                format!("~{:.1}g", (weight_left - slot.estimated_unconverted_g).max(0.0))
            } else {
                format!("{:.1}g", weight_left)
            }
        } else if slot.consumed_since_load_g != 0.0 {
            format!("-{:.1}g", slot.consumed_since_load_g)
        } else {
            String::new()
        }
    }

    fn weight_left_snapshot(&self, slot: &printer_domain::MaterialSlotSnapshot) -> Option<f32> {
        let spool_id = slot.spool_id.as_ref()?;
        let spool = self.store.get_spool_by_id(spool_id)?;
        self.weight_left_spool(&spool, Some(slot.consumed_since_weight_g))
    }
}

impl printer_domain::PrinterObserver for ViewModel {
    fn on_printer_event(&mut self, event: PrinterEvent) {
        self.handle_printer_event(event);
    }
}

// TODO:
// Add support for technical PN532 severe errors reporting (when can't connect to device, etc.)
impl SpoolTagObserver for ViewModel {
    fn on_tag_status(&mut self, status: &Status) {
        if matches!(
            status,
            Status::FoundTagNowReading | Status::FoundTagNowWriting | Status::FoundTagNowErasing | Status::ReadSuccess(_)
        ) {
            self.cancel_scan_auto_weigh();
        }
        if !matches!(status, Status::Failure(spool_tag::Failure::TagReadFailure)) {
            // TagReadFailure separately without other events before could be just random error with PN532
            // and are ignored on the UI (since need an evenr prior to switch to read/write state, only then errors are considered)
            // So no point in turning on display
            // Might even make more sense to control undimming display from the slint code and not from here

            self.framework.borrow().undim_display();
        }
        let ui = self.ui_weak.clone();
        let ui_handle = ui.unwrap();
        let ui_app_state = ui_handle.global::<crate::app::AppState>();
        if matches!(status, Status::FoundTagNowReading) {
            ui_app_state.invoke_dismiss_message_box_on_activity();
        }
        if ui_app_state.get_control_state() == crate::app::ControlState::NewTagScan
            && ui_app_state.get_new_tag_scan_page() != crate::app::NewTagScanPage::LinkAnotherTag
            && matches!(
                status,
                Status::FoundTagNowReading | Status::ReadSuccess(_) | Status::Failure(spool_tag::Failure::TagReadFailure)
            )
        {
            // The wizard owns the current scan until it exits; only its final page takes another
            // tag (see try_handle_extra_tag_scan).
            return;
        }
        // let tag_timeout = self.app_config.borrow().tag_scan_timeout;
        match status {
            Status::FoundTagNowReading => {
                ui.unwrap().global::<crate::app::AppState>().invoke_read_tag_found();
            }
            Status::FoundTagNowWriting => {
                ui.unwrap().global::<crate::app::AppState>().invoke_encode_tag_found();
            }
            Status::FoundTagNowErasing => {
                ui.unwrap().global::<crate::app::AppState>().invoke_erase_tag_found();
            }
            Status::WriteSuccess(_encoded_descriptor, cookie) => {
                // This call is triggered by a call from either spool_tag or spool_scale, so they are already borrowed.
                // They internally handle the switch from write to read for themselves, but not for the other.
                // So here we use the try_borrow to check who needs extra notification to stop writing
                if let Ok(encode_cookie) = serde_json::from_str::<SpoolEncodeCookie>(cookie) {
                    if let Some(mut spool_rec) = self.store.get_spool_by_id(&encode_cookie.spool_rec_id).map(Box::new) {
                        spool_rec.encode_time = encode_cookie.encode_time;
                        let _ = self.dispatch_async_task(AppAsyncTaskRequest::UpdateSpoolRec {
                            spool_rec,
                            message_box: None,
                        });
                    }
                } else if let Ok(encode_cookie) = serde_json::from_str::<LocationEncodeCookie>(cookie) {
                    debug!(">>>> TODO: Store the tag into DB with Tag Id, descriptor: {_encoded_descriptor}");
                }
                if let Ok(spool_tag_borrow) = self.spool_tag_model.try_borrow() {
                    spool_tag_borrow.read_tag();
                }
                if let Ok(spool_scale_borrow) = self.spool_scale_model.try_borrow() {
                    let _ = spool_scale_borrow.read_tag();
                }
                ui.unwrap().global::<crate::app::AppState>().invoke_encoding_succeeded();
            }
            Status::EraseSuccess => {
                if let Ok(spool_tag_borrow) = self.spool_tag_model.try_borrow() {
                    spool_tag_borrow.read_tag();
                }
                if let Ok(spool_scale_borrow) = self.spool_scale_model.try_borrow() {
                    let _ = spool_scale_borrow.read_tag();
                }
                ui.unwrap().global::<crate::app::AppState>().invoke_erasing_succeeded();
            }
            Status::ReadSuccess(read_result) => match read_result {
                spool_tag::ReadResult::TagInStore { uid } => {
                    // Handling of tag in store, same as below
                    debug!("Scanned Tag which is in store");
                    let hex_tag = hex::encode_upper(uid);
                    if self.try_handle_extra_tag_scan(&hex_tag, None) {
                        return;
                    }
                    if let Some(spool_rec) = self.store.get_spool_by_hex_tag(&hex_tag) {
                        self.stage_scanned_spool(spool_rec, hex_tag);
                    } else {
                        error!("Tag scanned as in store, not found in store");
                    }
                }
                spool_tag::ReadResult::NDEF { uid, message } => {
                    let hex_tag = hex::encode_upper(uid);
                    // Parsed before the extra-tag check so a second tag can be compared with the
                    // spool it would join.
                    let open_print_tag = Self::parse_open_print_tag(&hex_tag, message.as_ref());
                    let open_print_tag_str = open_print_tag.as_ref().map(|tag| serde_json::to_string(tag).unwrap());
                    if self.try_handle_extra_tag_scan(&hex_tag, open_print_tag_str.as_deref().map(|info| (OPENPRINTTAG_TAG_TYPE, info))) {
                        return;
                    }
                    // Check if it is a known tag
                    if let Some(spool_rec) = self.store.get_spool_by_hex_tag(&hex_tag) {
                        debug!("Scanned Tag which is in store");
                        self.stage_scanned_spool(spool_rec, hex_tag);
                    } else if let (Some(open_print_tag), Some(open_print_tag_str)) = (open_print_tag, open_print_tag_str) {
                        info!("Scanned an OpenPrintTag tag");
                        let candidate = open_print_tag.to_spool_rec(None).ok();
                        let candidates = self.build_link_candidates(candidate.as_ref(), &hex_tag);
                        let ui = self.ui_weak.clone();
                        ui.unwrap().global::<crate::app::AppState>().invoke_new_definition_tag_scanned(
                            OPENPRINTTAG_TAG_TYPE.to_shared_string(),
                            hex_tag.into(),
                            open_print_tag_str.into(),
                            candidates.rows,
                            candidates.product_match_count,
                            candidates.match_overflow,
                            candidates.stock_rows,
                            candidates.stock_match_count,
                        );
                    } else {
                        // Unknown format, treat as an empty tag
                        let candidates = self.build_link_candidates(None, &hex_tag);
                        let ui = self.ui_weak.unwrap();
                        let ui_app_state = ui.global::<crate::app::AppState>();
                        ui_app_state.invoke_new_tag_scanned(hex_tag.to_shared_string(), candidates.rows);
                    }
                }
                spool_tag::ReadResult::BambulabTag { uid, data } => {
                    let hex_tag = hex::encode_upper(uid);
                    let bambu_tag = data.as_ref().map(|blocks| BambuLabTag::new(&hex_tag, blocks));
                    let bambu_tag_str = bambu_tag.as_ref().map(|tag| serde_json::to_string(tag).unwrap());
                    if self.try_handle_extra_tag_scan(&hex_tag, bambu_tag_str.as_deref().map(|info| (BAMBULAB_TAG_TYPE, info))) {
                        return;
                    }
                    if let Some(spool_rec) = self.store.get_spool_by_hex_tag(&hex_tag) {
                        self.stage_scanned_spool(spool_rec, hex_tag);
                    } else if let (Some(bambu_tag), Some(bambu_tag_str)) = (bambu_tag, bambu_tag_str) {
                        let candidate = bambu_tag.to_spool_rec();
                        let candidates = self.build_link_candidates(Some(&candidate), &hex_tag);
                        let ui = self.ui_weak.clone();
                        ui.unwrap().global::<crate::app::AppState>().invoke_new_definition_tag_scanned(
                            BAMBULAB_TAG_TYPE.to_shared_string(),
                            hex_tag.into(),
                            bambu_tag_str.into(),
                            candidates.rows,
                            candidates.product_match_count,
                            candidates.match_overflow,
                            candidates.stock_rows,
                            candidates.stock_match_count,
                        );
                    }
                }
                spool_tag::ReadResult::SnapmakerTag { uid, data } => {
                    let hex_tag = hex::encode_upper(uid);
                    let tag = SnapmakerTag::new(&hex_tag, data);
                    let tag_json = serde_json::to_string(&tag).ok();
                    if self.try_handle_extra_tag_scan(&hex_tag, tag_json.as_deref().map(|info| (SNAPMAKER_TAG_TYPE, info))) {
                        return;
                    }
                    if let Some(spool_rec) = self.store.get_spool_by_hex_tag(&hex_tag) {
                        self.stage_scanned_spool(spool_rec, hex_tag);
                    } else if let Some(tag_json) = tag_json {
                        let candidate = self.snapmaker_spool_record(&tag).ok();
                        let candidates = self.build_link_candidates(candidate.as_ref(), &hex_tag);
                        ui.unwrap().global::<crate::app::AppState>().invoke_new_definition_tag_scanned(
                            SNAPMAKER_TAG_TYPE.to_shared_string(),
                            hex_tag.into(),
                            tag_json.into(),
                            candidates.rows,
                            candidates.product_match_count,
                            candidates.match_overflow,
                            candidates.stock_rows,
                            candidates.stock_match_count,
                        );
                    }
                }
            },
            Status::Failure(spool_tag::Failure::TagWriteFailure(text_str)) => {
                ui.unwrap().global::<crate::app::AppState>().invoke_encoding_failure(text_str.into());
            }
            Status::Failure(spool_tag::Failure::TagEraseFailure(text_str)) => {
                ui.unwrap().global::<crate::app::AppState>().invoke_erasing_failure(text_str.into());
            }
            Status::Failure(spool_tag::Failure::TagReadFailure) => {
                ui.unwrap()
                    .global::<crate::app::AppState>()
                    .invoke_read_tag_failed(SharedString::from("Error: Failed to Scan Tag"));
            }
        }
    }

    fn on_pn532_status(&mut self, status: bool) {
        self.app_config.borrow_mut().report_pn532(status);
    }

    fn on_emulated_tag_read(&mut self) {
        info!("Emulated tag scanned");
        let ui = self.ui_weak.clone();
        ui.unwrap().global::<crate::app::AppState>().invoke_emulated_tag_scanned();
    }

    fn is_tag_in_store(&mut self, tag_id: &[u8]) -> bool {
        self.store.exists_tag_id(tag_id)
    }
}

impl FrameworkObserver for ViewModel {
    fn on_web_config_started(&self, key: &str, mode: WebConfigMode) {
        let mode = match mode {
            WebConfigMode::AP => crate::app::WebConfigState::StartedAP,
            WebConfigMode::STA => {
                if self.app_config.borrow().missing_configs(false) {
                    crate::app::WebConfigState::StartedSTADisplayed
                } else {
                    crate::app::WebConfigState::StartedSTA
                }
            }
        };
        self.ui_weak
            .unwrap()
            .global::<crate::app::FrameworkState>()
            .invoke_web_config_started(SharedString::from(key), mode);
    }

    fn on_web_config_stopped(&self) {
        self.ui_weak.unwrap().global::<crate::app::FrameworkState>().invoke_web_config_stopped();
    }
    fn on_wifi_sta_connected(&self) {
        self.app_config.borrow_mut().set_redirect_web_to_inventory();
        // self.framework.borrow().check_firmware_ota();
        self.ui_ota_check_firmwares();
    }

    fn on_wifi_sta_disconnected(&self) {
        info!("WiFi disconnected");
    }

    fn on_wifi_signal_changed(&mut self, signal: WifiSignalState) {
        if let WifiSignalState::Connected(strength) = signal
            && strength.bars <= 1
        {
            framework::warn!("Console WiFi signal low: {}/4 ({} dBm)", strength.bars, strength.rssi_dbm);
        }
        self.update_wifi_signal_pill(signal);
    }

    fn on_ota_start(&mut self) {
        self.ui_weak.unwrap().global::<crate::app::FrameworkState>().invoke_ota_started();
    }

    fn on_ota_status(&mut self, text: &str) {
        self.ui_weak
            .unwrap()
            .global::<crate::app::FrameworkState>()
            .invoke_ota_status(SharedString::from(text));
    }

    fn on_ota_completed(&mut self, text: &str) {
        self.ui_weak
            .unwrap()
            .global::<crate::app::FrameworkState>()
            .invoke_ota_completed(SharedString::from(text));
    }

    fn on_ota_failed(&mut self, text: &str) {
        self.ui_weak
            .unwrap()
            .global::<crate::app::FrameworkState>()
            .invoke_ota_failed(SharedString::from(text));
    }

    fn on_ota_version_available(&mut self, version: &str, newer: bool) {
        if newer {
            info!("OTA: New version {version}");
        } else {
            info!("OTA: Up to date with available version {version}");
        }
        self.ui_weak
            .unwrap()
            .global::<crate::app::FrameworkState>()
            .invoke_set_ota_info(crate::app::OtaInfo {
                version: version.to_shared_string(),
                newer,
            });
    }

    fn on_webapp_url_update(&self, ip_url: &str, name_url: Option<&str>, ssid: &str) {
        let final_url = if let Some(name_url) = name_url {
            &format!("{ip_url}/config\n{name_url}/config")
        } else {
            &format!("{ip_url}/config")
        };
        self.ui_weak
            .unwrap()
            .global::<crate::app::FrameworkState>()
            .invoke_set_web_config_url(final_url.to_shared_string(), SharedString::from(ssid));
    }

    fn on_initialization_completed(&self, status: bool) {
        if status {
            term_info!(&"-".repeat(62));
            term_info!("Initialization completed successfully");
            term_info!(&"-".repeat(62));
            self.ui_weak.unwrap().global::<crate::app::AppState>().invoke_initialization_completed();
        } else {
            // TODO: This event here goes to the AppState and not to Framework, think about that.
            self.ui_weak
                .unwrap()
                .global::<crate::app::AppState>()
                .invoke_boot_failed("Boot Failed\nScroll Up for Details".to_shared_string());
            term_info!(&"x".repeat(44));
            term_info!("Initialization failed - Review errors, fix, and restart");
            term_info!(&"x".repeat(44));
        }
    }
}

struct TerminalViewModel {
    ui_weak: slint::Weak<crate::app::AppWindow>,
    term_text: String,
}

impl TerminalObserver for TerminalViewModel {
    fn on_add_text(&mut self, text: &str) {
        self.term_text.push_str(text);
        let keep_from = self
            .term_text
            .match_indices('\n')
            .nth_back(50) // nth newline from the end
            .map(|(i, _)| i + 1) // start after it
            .unwrap_or(0);
        self.term_text.drain(..keep_from);

        self.ui_weak
            .unwrap()
            .global::<crate::app::FrameworkState>()
            .set_term_text(self.term_text.to_shared_string());
        self.ui_weak
            .unwrap()
            .global::<crate::app::FrameworkState>()
            .set_term_text_added(text.to_shared_string());
        // self.ui_weak
        //     .unwrap()
        //     .global::<crate::app::FrameworkState>()
        //     .invoke_add_term_text(text.to_shared_string());
    }
}

impl SpoolScaleObserver for ViewModel {
    fn on_scale_loaded(&mut self, source: ScaleSource, weight: i32, stable: bool) {
        info!("Scale loaded with {weight} g");
        self.framework.borrow().undim_display();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppState>()
            .invoke_spool_scale_loaded(Self::ui_scale_source(source), weight, stable);
        self.update_calibration_status_if_selected(source, ScaleStatus::Loaded);
    }

    fn on_scale_load_changed_stable(&mut self, source: ScaleSource, weight: i32) {
        debug!("Scale load changed to stable {weight}");
        self.framework.borrow().undim_display();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppState>()
            .invoke_spool_scale_load_changed(Self::ui_scale_source(source), weight, true);
        self.update_calibration_status_if_selected(source, ScaleStatus::Loaded);
    }

    fn on_scale_load_changed_unstable(&mut self, source: ScaleSource, weight: i32) {
        debug!("Scale load changed to unstable {weight}");
        self.framework.borrow().undim_display();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppState>()
            .invoke_spool_scale_load_changed(Self::ui_scale_source(source), weight, false);
        self.update_calibration_status_if_selected(source, ScaleStatus::Loaded);
    }

    fn on_scale_load_removed(&mut self, source: ScaleSource) {
        debug!("Scale load removed");
        self.framework.borrow().undim_display();
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppState>()
            .invoke_spool_scale_load_removed(Self::ui_scale_source(source));
        self.update_calibration_status_if_selected(source, ScaleStatus::Empty);
    }

    fn on_scale_source_unloaded(&mut self, source: ScaleSource) {
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppState>()
            .invoke_dismiss_message_box_on_unload(Self::ui_scale_source(source));
    }

    fn on_scale_raw_samples_avg(&mut self, source: ScaleSource, raw_data: i32) {
        let ui = self.ui_weak.unwrap();
        let ui_app_state = ui.global::<crate::app::AppState>();
        ui_app_state.invoke_spool_scale_raw_samples_avg(Self::ui_scale_source(source), raw_data);
        if ui_app_state.get_calibration_scale_source() == Self::ui_scale_source(source) {
            ui_app_state.set_calibration_scale_raw_data(raw_data);
        }
    }

    fn on_scale_connected(&mut self, source: ScaleSource) {
        debug!("Scale connected");
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppState>()
            .invoke_spool_scale_connected(Self::ui_scale_source(source));
        self.update_calibration_status_if_selected(source, ScaleStatus::Connected);
    }

    fn on_scale_disconnected(&mut self, source: ScaleSource) {
        debug!("Scale disconnected");
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppState>()
            .invoke_spool_scale_disconnected(Self::ui_scale_source(source));
        self.update_calibration_status_if_selected(source, ScaleStatus::Disconnected);
    }

    fn on_scale_uncalibrated(&mut self, source: ScaleSource) {
        debug!("Scale uncalibrated");
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppState>()
            .invoke_spool_scale_uncalibrated(Self::ui_scale_source(source));
        self.update_calibration_status_if_selected(source, ScaleStatus::Uncalibrated);
    }

    fn on_scale_unknown(&mut self, source: ScaleSource) {
        debug!("Scale unknown");
        self.ui_weak
            .unwrap()
            .global::<crate::app::AppState>()
            .invoke_spool_scale_unknown(Self::ui_scale_source(source));
        self.update_calibration_status_if_selected(source, ScaleStatus::Unknown);
    }

    fn on_scale_not_available(&mut self) {
        debug!("Scale not available");
        self.ui_weak.unwrap().global::<crate::app::AppState>().invoke_spool_scale_not_available();
    }

    fn on_scale_source_status(&mut self, source: ScaleSource, status: ScaleStatus) {
        self.update_calibration_status_if_selected(source, status);
        let ui = self.ui_weak.unwrap();
        let ui_app_state = ui.global::<crate::app::AppState>();
        match source {
            ScaleSource::Local => ui_app_state.set_local_scale_can_calibrate(status.can_calibrate()),
            ScaleSource::Remote => {
                ui_app_state.set_remote_scale_can_calibrate(status.can_calibrate());
                ui_app_state.set_remote_scale_calibration_disconnected(status == ScaleStatus::Disconnected);
            }
        }
    }

    fn on_scale_reading(&mut self, source: ScaleSource, reading: Reading) {
        let mut staging = self.filament_staging.borrow_mut();
        let previous_deadline = staging.scan_auto_weigh.settling_deadline_ms();
        let ready = staging.scan_auto_weigh.observe(source, reading, Instant::now().as_millis());
        if let Some(deadline) = staging.scan_auto_weigh.settling_deadline_ms()
            && previous_deadline != Some(deadline)
        {
            self.start_scan_auto_weigh_settle_timer(deadline);
        }
        if let Some(pending) = ready
            && let Some(spool_rec) = staging.spool_rec()
            && self
                .dispatch_async_task(AppAsyncTaskRequest::SetSpoolWeight {
                    spool_id: spool_rec.id.clone(),
                    weight_current: pending.weight,
                    weight_new: -1,
                    final_step: false,
                    trigger: WeighTrigger::ScanAutoWeigh { source, pending },
                })
                .is_err()
        {
            staging.scan_auto_weigh.cancel();
            drop(staging);
            self.message_box("Inventory Notice", "Could not save the spool weight", "Try Quick Weigh again.", crate::app::StatusType::Error, -1);
        }
    }

    fn on_remote_scale_name_changed(&mut self, name: Option<&str>) {
        self.remote_scale_device_name = name.map(ToString::to_string);
        self.filament_staging.borrow_mut().scan_auto_weigh.invalidate(ScaleSource::Remote);
    }

    fn on_scale_wifi_signal(&mut self, source: ScaleSource, signal: WifiSignal) {
        if source == ScaleSource::Remote {
            self.update_scale_wifi_signal_pill(signal);
        }
    }

    fn on_remote_scale_connected(&mut self) {
        self.scale_version = None;
        if let Ok(spool_scale_model) = self.spool_scale_model.try_borrow() {
            let _ = spool_scale_model.tags_in_store(self.store.tags_in_store());
        }
    }

    fn on_term_text(&mut self, text: &str) {
        let text = format!("\n[S] {text}");
        self._terminal_view_model.borrow_mut().on_add_text(&text);
        // self.ui_weak
        //     .unwrap()
        //     .global::<crate::app::FrameworkState>()
        //     .invoke_add_term_text(text.into());
    }

    fn on_tag_status(&mut self, status: &shared::spool_tag::Status) {
        SpoolTagObserver::on_tag_status(self, status);
    }

    fn on_pn532_status(&mut self, status: bool) {
        if status {
            term_info!("[S] Scale initialized the NFC module successfuly");
        } else {
            term_info!("[S] Warning: Scale failed to initialize the NFC module");
        }
    }

    fn on_button_pressed(&mut self, source: Option<ScaleSource>, scale_weight: ScaleWeight) -> Option<bool> {
        self.ui_weak.unwrap().global::<crate::app::AppState>().invoke_dismiss_message_box_on_activity();
        self.update_spool_weight_from_button(source, scale_weight)
    }

    fn on_scale_version(&mut self, scale_version: &str) {
        self.scale_version = Some(scale_version.to_string());
        let ui = self.ui_weak.unwrap();
        let app_state = ui.global::<crate::app::AppState>();
        let mut firmwares = app_state.get_firmwares();
        firmwares.scale_curr = scale_version.to_shared_string();
        firmwares.scale_stable_newer = scale_version_is_newer(firmwares.scale_stable.as_str(), scale_version);
        firmwares.scale_unstable_newer = scale_version_is_newer(firmwares.scale_unstable.as_str(), scale_version);
        app_state.set_firmwares(firmwares);
    }

    fn on_ota_progress_update(&mut self, update: shared::scale::OtaProgressUpdate) {
        match update {
            shared::scale::OtaProgressUpdate::Start => self.on_ota_start(),
            shared::scale::OtaProgressUpdate::Status { text } => self.on_ota_status(&text),
            shared::scale::OtaProgressUpdate::Failed { text } => self.on_ota_failed(&text),
            shared::scale::OtaProgressUpdate::Completed { text } => self.on_ota_completed(&text),
            shared::scale::OtaProgressUpdate::VersionAvailable { version, newer } => self.on_ota_version_available(&version, newer),
        }
    }
}

impl StoreObserver for ViewModel {
    fn on_tags_changed(&self) {
        let tags_in_store = self.store.tags_in_store();
        let _ = self.spool_scale_model.borrow().tags_in_store(tags_in_store);
    }

    fn on_store_error(&self, detail: &str) {
        self.message_box(
            "Data Store Error",
            "SD card issues, data store unavailable",
            detail,
            crate::app::StatusType::Error,
            -2,
        );
    }
}

fn get_brand_from_text(text: &str) -> Option<&'static str> {
    let text = text.to_lowercase();
    // prioritize start with
    for brand in FILAMENT_BRAND_NAMES.lines() {
        if brand.contains(',') {
            if let Some((keyword, brand)) = brand.split_once(',')
                && text.starts_with(&keyword.to_lowercase())
            {
                return Some(brand);
            }
        } else if text.starts_with(&brand.to_lowercase()) {
            return Some(brand);
        }
    }
    // if not found continue to contains
    for brand in FILAMENT_BRAND_NAMES.lines() {
        if brand.contains(',') {
            if let Some((keyword, brand)) = brand.split_once(',')
                && text.contains(&keyword.to_lowercase())
            {
                return Some(brand);
            }
        } else if text.contains(&brand.to_lowercase()) {
            return Some(brand);
        }
    }
    None
}

fn validate_persistent_printer_state_path(view_model: &Rc<RefCell<ViewModel>>, manager_index: usize, path: &str) -> Result<(), String> {
    if !path.starts_with("/state/") || path.contains("..") || path.contains("//") {
        return Err(format!("Invalid printer state path {path}"));
    }

    let duplicate = {
        let view_model_borrow = view_model.borrow();
        view_model_borrow
            .printer_manager
            .borrow()
            .persistent_state_paths()
            .into_iter()
            .find(|(other_index, _printer_id, other_path)| *other_index != manager_index && other_path == path)
    };
    if let Some((_other_index, other_printer_id, _path)) = duplicate {
        return Err(format!("Printer state path {path} is also used by {}", other_printer_id.as_str()));
    }

    Ok(())
}

fn bad_persistent_printer_state_path(path: &str) -> String {
    let last_slash = path.rfind('/').unwrap_or_default();
    if let Some(last_dot) = path.rfind('.')
        && last_dot > last_slash
    {
        return format!("{}.bad", &path[..last_dot]);
    }
    format!("{path}.bad")
}

async fn quarantine_bad_persistent_printer_state(framework: &Rc<RefCell<Framework>>, path: &str, state_str: &str) {
    let bad_path = bad_persistent_printer_state_path(path);
    let file_store = framework.borrow().file_store();
    let mut file_store = file_store.lock().await;
    match file_store.create_write_file_str(&bad_path, state_str).await {
        Ok(()) => {
            if let Err(err) = file_store.delete_file(path).await {
                error!("Failed to delete bad printer state file {path}: {err}");
            }
        }
        Err(err) => error!("Failed to write bad printer state backup {bad_path}: {err}"),
    }
}

async fn load_persistent_printer_state(
    framework: &Rc<RefCell<Framework>>,
    view_model: &Rc<RefCell<ViewModel>>,
    store: &Rc<Store>,
    manager_index: usize,
) -> Result<bool, printer_domain::PrinterPersistentStateLoadError> {
    let (printer_number, path, alternate) = {
        let view_model_borrow = view_model.borrow();
        let printer_manager = view_model_borrow.printer_manager.borrow();
        let Some(printer_number) = printer_manager.printer_number_at(manager_index) else {
            return Err(printer_domain::PrinterPersistentStateLoadError::Other(format!(
                "Unknown printer index {manager_index}"
            )));
        };
        let Some(path) = printer_manager.persistent_state_path_at(manager_index) else {
            return Ok(false);
        };
        let alternate = printer_manager.alternates_persistent_state_at(manager_index)
            .then(|| PrinterManager::alternate_persistent_state_path(&path));
        (printer_number, path, alternate)
    };
    validate_persistent_printer_state_path(view_model, manager_index, &path).map_err(printer_domain::PrinterPersistentStateLoadError::Other)?;

    if let Some(alternate) = alternate {
        validate_persistent_printer_state_path(view_model, manager_index, &alternate)
            .map_err(printer_domain::PrinterPersistentStateLoadError::Other)?;
        let mut copies = Vec::new();
        let mut invalid_copy = false;
        {
            let file_store = framework.borrow().file_store();
            let mut file_store = file_store.lock().await;
            for (parity, path) in [path, alternate].into_iter().enumerate() {
                if let Ok(contents) = file_store.read_file_str(&path).await {
                    match serde_json::from_str::<printer_domain::PrinterStateFile>(&contents) {
                        Ok(state) if state.revision % 2 == parity as u64 => copies.push((state.revision, contents)),
                        _ => {
                            #[cfg(feature = "u1_consumption_logs")]
                            framework::debug!("TEMP: U1 {printer_number} rejected state copy {path}");
                            warn!("[{printer_number}] Ignoring invalid printer state copy {path}");
                            invalid_copy = true;
                        }
                    }
                }
            }
        }
        copies.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        let mut load_error = None;
        for (_revision, contents) in copies {
            match view_model.borrow().printer_manager.borrow_mut().load_persistent_state_at(manager_index, &contents, store) {
                Ok(()) => {
                    #[cfg(feature = "u1_consumption_logs")]
                    framework::debug!("TEMP: U1 {printer_number} restored state revision {_revision}");
                    term_info!("[{printer_number}] Restored printer state from SDCard");
                    return Ok(true);
                }
                Err(err) => {
                    #[cfg(feature = "u1_consumption_logs")]
                    framework::debug!("TEMP: U1 {printer_number} could not restore state revision {_revision}: {err:?}");
                    load_error = Some(err);
                }
            }
        }
        return match load_error {
            Some(err) => Err(err),
            None if invalid_copy => Err(printer_domain::PrinterPersistentStateLoadError::Parse(
                format!("[{printer_number}] No valid printer state copy"),
            )),
            None => Ok(false),
        };
    }

    let mut err_str = String::new();
    for trial in 1..=3 {
        let state_str = {
            let file_store = framework.borrow().file_store();
            let mut file_store = file_store.lock().await;
            match file_store.read_file_str(&path).await {
                Ok(state_str) => state_str,
                Err(err) => {
                    term_error!(
                        "[{}] Can't read printer state file (ok, if first printer run) {} : {}",
                        printer_number,
                        path,
                        err
                    );
                    return Ok(false);
                }
            }
        };

        if state_str.trim().is_empty() {
            err_str = format!("[{}] Loaded empty state file {} in trial {}", printer_number, path, trial);
            term_error!("{}", err_str);
            Timer::after_millis(250).await;
            continue;
        }

        if let Err(err) = serde_json::from_str::<printer_domain::PrinterStateFile>(&state_str) {
            quarantine_bad_persistent_printer_state(framework, &path, &state_str).await;
            term_error!("[{}] Failed to parse printer state in file {} : {}", printer_number, path, err);
            error!("[{}] Printer state file content: {}", printer_number, state_str);
            return Err(printer_domain::PrinterPersistentStateLoadError::Parse(format!(
                "[{}] Failed to Parse Printer State",
                printer_number
            )));
        }

        view_model
            .borrow()
            .printer_manager
            .borrow_mut()
            .load_persistent_state_at(manager_index, &state_str, store)?;
        term_info!("[{}] Restored printer state from SDCard", printer_number);
        return Ok(true);
    }

    Err(printer_domain::PrinterPersistentStateLoadError::Other(err_str))
}

fn refresh_selected_printer_after_state_restore(view_model: &Rc<RefCell<ViewModel>>, manager_index: usize) {
    let selected_manager_index = {
        let view_model_borrow = view_model.borrow();
        view_model_borrow.selected_manager_index()
    };
    if selected_manager_index != Some(manager_index) {
        return;
    }

    view_model.borrow().update_slot_groups_from_selected_printer();
}

async fn restore_printer_runtime_states(framework: &Rc<RefCell<Framework>>, view_model: &Rc<RefCell<ViewModel>>, num_of_printers: usize) {
    for manager_index in 0..num_of_printers {
        let restore_future = {
            view_model
                .borrow()
                .printer_manager
                .borrow_mut()
                .prepare_runtime_state_restore_at(manager_index, framework.clone())
        };
        match restore_future {
            Ok(Some(restore_future)) => match restore_future.await {
                Ok(()) => refresh_selected_printer_after_state_restore(view_model, manager_index),
                Err(err) => view_model.borrow().message_box(
                    "Restore Running Print State Notice",
                    &err,
                    "Print Tracking Can't be Resumed",
                    crate::app::StatusType::Error,
                    0,
                ),
            },
            Ok(None) => {}
            Err(err) => error!("Error preparing printer runtime state restore: {err}"),
        }
    }
}

fn restore_persistent_printer_dirty_state(view_model: &Rc<RefCell<ViewModel>>, manager_index: usize) {
    if let Err(err) = view_model
        .borrow()
        .printer_manager
        .borrow_mut()
        .restore_persistent_state_after_failed_store_at(manager_index)
    {
        error!("Failed to restore printer dirty state after store failure: {err}");
    }
}

async fn store_persistent_printer_state(
    framework: &Rc<RefCell<Framework>>,
    view_model: &Rc<RefCell<ViewModel>>,
    manager_index: usize,
) -> Result<bool, String> {
    let payload = view_model
        .borrow()
        .printer_manager
        .borrow_mut()
        .prepare_persistent_state_store_at(manager_index)?;
    let Some(payload) = payload else {
        return Ok(false);
    };
    let printer_number = view_model
        .borrow()
        .printer_manager
        .borrow()
        .printer_number_at(manager_index)
        .unwrap_or(manager_index + 1);

    if let Err(err) = validate_persistent_printer_state_path(view_model, manager_index, &payload.path) {
        restore_persistent_printer_dirty_state(view_model, manager_index);
        return Err(err);
    }
    if payload.contents.trim().is_empty() {
        restore_persistent_printer_dirty_state(view_model, manager_index);
        return Err(format!("Printer state to store is empty for {}", payload.path));
    }

    info!("[{printer_number}] Storing printer state to {}", payload.path);
    let file_store = framework.borrow().file_store();
    let mut file_store = file_store.lock().await;
    match file_store.create_write_file_str(&payload.path, &payload.contents).await {
        Ok(_) => match file_store.read_file_str(&payload.path).await {
            Ok(verify_read_str) => {
                if verify_read_str == payload.contents {
                    info!("[{printer_number}] Store state verification passed for {}", payload.path);
                    view_model
                        .borrow()
                        .printer_manager
                        .borrow_mut()
                        .persistent_state_store_succeeded_at(manager_index)?;
                    Ok(true)
                } else {
                    restore_persistent_printer_dirty_state(view_model, manager_index);
                    error!(
                        "[{printer_number}] During store state verification read data differ from written data for {}",
                        payload.path
                    );
                    Err(String::from("Verification of state store failed"))
                }
            }
            Err(err) => {
                restore_persistent_printer_dirty_state(view_model, manager_index);
                error!("[{printer_number}] Failed to verify store printer restart state {} : {err}", payload.path);
                Err(format!("Error reading state store to verify : {err}"))
            }
        },
        Err(err) => {
            restore_persistent_printer_dirty_state(view_model, manager_index);
            error!("[{printer_number}] Failed to store printer restart state {} : {err}", payload.path);
            Err(format!("Error storing state : {err}"))
        }
    }
}

fn runtime_persistence_error_text(request_kind: PrinterRuntimePersistenceRequestKind) -> Option<&'static str> {
    match request_kind {
        PrinterRuntimePersistenceRequestKind::StorePrintProject => Some("SpoolEase Will Not be Able to Resume Tracking if Restarted"),
        PrinterRuntimePersistenceRequestKind::StoreConsumeIndex { .. } => {
            Some("If This Error Repeats, SpoolEase Will Not be Able to Resume Tracking if Restarted")
        }
        PrinterRuntimePersistenceRequestKind::DeletePrintProject => None,
    }
}

// #[embassy_executor::task] // up to two printers in parallel
pub async fn printers_scheduled_store_state_task(framework: Rc<RefCell<Framework>>, view_model: Rc<RefCell<ViewModel>>, store: Rc<Store>) {
    info!("store_state_task started");
    {
        let file_store = framework.borrow().file_store();
        let file_store = file_store.lock().await;
        if !file_store.card_installed {
            term_info!("SDCard not installed, won't restore state on restart");
            let view_model = view_model.borrow();
            let mut manager = view_model.printer_manager.borrow_mut();
            for index in 0..manager.len() {
                manager.persistent_state_restore_finished_at(index);
            }
            return;
        }
    }
    while !store.is_available() {
        Timer::after_millis(100).await;
    }
    Timer::after_millis(250).await;

    let num_of_printers = view_model.borrow().printer_manager.borrow().len();
    if num_of_printers == 0 {
        return;
    }

    term_info!("Restoring printer(s) state");
    for manager_index in 0..num_of_printers {
        match load_persistent_printer_state(&framework, &view_model, &store, manager_index).await {
            Ok(true) => refresh_selected_printer_after_state_restore(&view_model, manager_index),
            Ok(false) => {}
            Err(err) => {
                let (message, text2) = match err {
                    printer_domain::PrinterPersistentStateLoadError::Parse(message) => {
                        (message, "Just upgraded? That's probably Ok.\nMore information in the release notes.")
                    }
                    printer_domain::PrinterPersistentStateLoadError::Other(message) => (message, ""),
                };
                view_model
                    .borrow()
                    .message_box("Restore Print State Notice", &message, text2, crate::app::StatusType::Error, 0)
            }
        }
        view_model
            .borrow()
            .printer_manager
            .borrow_mut()
            .persistent_state_restore_finished_at(manager_index);
    }
    restore_printer_runtime_states(&framework, &view_model, num_of_printers).await;

    let mut printer_index = 0;
    let delay_time = max(1000u64, (3000 / num_of_printers) as u64); // want every printer to save every 3 seconds, and not all together
    let runtime_persistence_request_channel = view_model.borrow().runtime_persistence_request_channel.clone();
    let receiver = runtime_persistence_request_channel.receiver();
    loop {
        // Timer::after_millis(delay_time).await;
        match with_timeout(Duration::from_millis(delay_time), receiver.receive()).await {
            Ok(request) => {
                let request_kind = request.kind;
                let persistence_future = {
                    view_model
                        .borrow()
                        .printer_manager
                        .borrow_mut()
                        .prepare_runtime_persistence_request_by_id(&request.printer_id, framework.clone(), request_kind)
                };
                match persistence_future {
                    Ok(Some(persistence_future)) => {
                        if let Err(err) = persistence_future.await
                            && let Some(text2) = runtime_persistence_error_text(request_kind)
                        {
                            view_model
                                .borrow()
                                .message_box("Print Tracking Notice", &err, text2, crate::app::StatusType::Error, 0);
                        }
                    }
                    Ok(None) => {}
                    Err(err) => error!("Error preparing printer runtime persistence request: {err}"),
                }
            }
            Err(_) => {
                // Time expired
                if printer_index < num_of_printers {
                    let num_retries = 3;
                    for retry in 1..=num_retries {
                        match store_persistent_printer_state(&framework, &view_model, printer_index).await {
                            Ok(_) => break,
                            Err(err) => {
                                if retry == num_retries {
                                    view_model.borrow().message_box(
                                        "State Store Error",
                                        "Failed All Retries Storing State",
                                        "Please report on Github/Discord !!!",
                                        crate::app::StatusType::Error,
                                        0,
                                    );
                                    let printer_number = view_model
                                        .borrow()
                                        .printer_manager
                                        .borrow()
                                        .printer_number_at(printer_index)
                                        .unwrap_or(printer_index + 1);
                                    error!("[{printer_number}] Failed all retries trying to store printer restart state : {err}");
                                }
                            }
                        }
                    }
                }
                printer_index += 1;
                if printer_index >= num_of_printers {
                    printer_index = 0;
                }
            }
        }
    }
}

struct PendingPrinterConsumption {
    printer_id: PrinterId,
    slot_id: SlotId,
    spool_id: String,
    consumed_since_load_g: f32,
    consumed_since_load_saved_g: f32,
}

// #[embassy_executor::task]
pub async fn store_printers_consume(view_model: Rc<RefCell<ViewModel>>) {
    info!("store_printers_consume task started");
    let store = view_model.borrow().store.clone();
    Timer::after_secs(10).await;
    loop {
        if store.is_available() {
            break;
        }
        Timer::after_secs(1).await;
    }
    if !store.is_available() {
        warn!("Store is not available in store_printer_consume_task");
        return;
    }
    loop {
        let (pending_consumption, pending_spool_consumption) = {
            let view_model_borrow = view_model.borrow();
            let printer_manager = view_model_borrow.printer_manager.borrow();
            let slots = printer_manager.slot_consumption_snapshots()
                .flat_map(|snapshot_state| {
                    snapshot_state.with_snapshot(|snapshot| {
                        let printer_id = snapshot.id.clone();
                        snapshot
                            .slot_groups
                            .iter()
                            .flat_map(move |group| {
                                let printer_id = printer_id.clone();
                                group.slots.iter().filter_map(move |slot| {
                                    let spool_id = slot.spool_id.clone()?;
                                    if slot.consumed_since_load_g == 0.0 || slot.consumed_since_load_saved_g == slot.consumed_since_load_g {
                                        return None;
                                    }
                                    Some(PendingPrinterConsumption {
                                        printer_id: printer_id.clone(),
                                        slot_id: slot.id.clone(),
                                        spool_id,
                                        consumed_since_load_g: slot.consumed_since_load_g,
                                        consumed_since_load_saved_g: slot.consumed_since_load_saved_g,
                                    })
                                })
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect::<Vec<_>>();
            (slots, printer_manager.pending_spool_consumption())
        };

        for pending in pending_consumption {
            let store = view_model.borrow().store.clone();
            if let Some(mut spool_rec) = store.get_spool_by_id(&pending.spool_id) {
                let consumption_to_add_save = pending.consumed_since_load_g - pending.consumed_since_load_saved_g;
                spool_rec.consumed_since_add += consumption_to_add_save;
                spool_rec.consumed_since_weight += consumption_to_add_save;
                info!(
                    "Increase spool {} consumption by {:2}g to total so far {:2}g and since last weight to {:2}g",
                    pending.spool_id, consumption_to_add_save, spool_rec.consumed_since_add, spool_rec.consumed_since_weight
                );
                match store.update_spool(spool_rec, None).await {
                    Ok(_) => {
                        if let Err(err) = view_model.borrow().printer_manager.borrow_mut().acknowledge_slot_consumption_saved_by_id(
                            &pending.printer_id,
                            &pending.slot_id,
                            pending.consumed_since_load_g,
                        ) {
                            error!(
                                "Error acknowledging consumption for printer {} slot {}: {:?}",
                                pending.printer_id.as_str(),
                                pending.slot_id.as_str(),
                                err
                            );
                        }
                    }
                    Err(err) => {
                        error!("Error updating consumption of spool {} : {err}", pending.spool_id);
                    }
                }
            } else {
                error!("While updating consume data spool_id not found");
            }
        }
        for (printer_id, spool_id, grams) in pending_spool_consumption {
            let Some(mut spool_rec) = store.get_spool_by_id(&spool_id) else {
                #[cfg(feature = "u1_consumption_logs")]
                framework::debug!("TEMP: U1 {} spool {spool_id} not found; {:.3} g still pending", printer_id.as_str(), grams);
                warn!("Cannot save printer consumption: spool {spool_id} was not found");
                continue;
            };
            spool_rec.consumed_since_add += grams;
            spool_rec.consumed_since_weight += grams;
            match store.update_spool(spool_rec, None).await {
                Ok(_) => {
                    #[cfg(feature = "u1_consumption_logs")]
                    framework::debug!("TEMP: U1 {} saved {:.3} g to spool {spool_id}", printer_id.as_str(), grams);
                    view_model.borrow().printer_manager.borrow_mut().acknowledge_spool_consumption(&printer_id, &spool_id, grams);
                }
                Err(err) => {
                    #[cfg(feature = "u1_consumption_logs")]
                    framework::debug!("TEMP: U1 {} could not save {:.3} g to spool {spool_id}: {err}", printer_id.as_str(), grams);
                    error!("Error updating printer consumption of spool {spool_id}: {err}");
                }
            }
        }
        Timer::after_secs(1).await;
    }
}

#[derive(Debug, Clone)]
struct MessageBox {
    title: String,
    text: String,
    text2: String,
    timeout: i32,
}

#[derive(Debug, Clone, Copy)]
enum LinkTagMode {
    ToUntaggedSpool,
    ToTaggedSpool,
}

#[derive(Debug, Clone)]
enum UnlinkTagMode {
    AllTags,
    ScannedTag,
    /// One named tag, used to take back the extra tag linked on the new-roll page.
    SpecificTag {
        tag_id: String,
    },
}

#[derive(Debug, Clone, Copy)]
enum WeighTrigger {
    Console(Option<ScaleSource>),
    ScaleButton(Option<ScaleSource>),
    ScanAutoWeigh { source: ScaleSource, pending: PendingScanAutoWeigh },
}

#[derive(Debug, Clone)]
enum AppAsyncTaskRequest {
    LinkTagToSpool {
        tag_id: String,
        tag_type: String,
        spool_id: String,
        mode: LinkTagMode,
        final_step: bool,
    },
    UnLinkSpoolTags {
        spool_id: String,
        mode: UnlinkTagMode,
    },
    DiscardImportedSpool {
        spool_id: String,
        restore_stock_id: String,
    },
    SetStagingRecExt {},
    SetSpoolWeight {
        spool_id: String,
        weight_current: i32,
        weight_new: i32,
        final_step: bool,
        trigger: WeighTrigger,
    },
    UndoSpoolWeight,
    UpdateSpoolRec {
        spool_rec: Box<SpoolRecord>,
        message_box: Option<MessageBox>,
    },
    ConfirmSuggestedStorage { spool_id: String, location: String },
    ConfigureSlotWithSpool {
        printer_id: PrinterId,
        slot_id: SlotId,
        spool_id: String,
        only_spool_id: bool,
    },
    HandleMaterialSlotPresenceChanged {
        printer_id: PrinterId,
        changes: Vec<MaterialSlotPresenceChange>,
    },
    AssignStagingOnLoad {
        printer_id: PrinterId,
        slot_id: SlotId,
        token: SlotLoadToken,
        removed_spool_id: Option<String>,
    },
    ImportDefinitionTagToInventory {
        tag_id: String,
        tag_definition_type: String,
        tag_definition_info: String,
        empty_spool_weight: i32,
        spool_is_full: bool,
        /// Stock to take the imported spool out of. Empty leaves every stock alone.
        deduct_stock_id: String,
    },
    CreateStockFromSpool {
        spool_id: String,
    },
    AdjustStockCount {
        stock_id: String,
        delta: i32,
    },
    DeleteStock {
        stock_id: String,
    },
}

type AppAsyncTasksChannel = Channel<NoopRawMutex, AppAsyncTaskRequest, 10>;

pub async fn app_async_task(view_model: Rc<RefCell<ViewModel>>) {
    info!("Main application async task started");

    let store = view_model.borrow().store.clone();
    while !store.is_available() {
        Timer::after_millis(100).await;
    }

    let channel = {
        let view_model_borrow = view_model.borrow();
        view_model_borrow.app_async_tasks_channel.clone()
    };
    let requests = channel.receiver();

    loop {
        match requests.receive().await {
            AppAsyncTaskRequest::LinkTagToSpool {
                tag_id,
                tag_type,
                spool_id,
                mode,
                final_step,
            } => ViewModel::link_tag_to_spool_id_async(view_model.clone(), tag_id, tag_type, spool_id, mode, final_step).await,
            AppAsyncTaskRequest::UnLinkSpoolTags { spool_id, mode } => ViewModel::unlink_spool_tags_async(view_model.clone(), spool_id, mode).await,
            AppAsyncTaskRequest::DiscardImportedSpool { spool_id, restore_stock_id } => {
                ViewModel::discard_imported_spool_async(view_model.clone(), spool_id, restore_stock_id).await
            }
            AppAsyncTaskRequest::SetStagingRecExt { .. } => ViewModel::set_staging_rec_ext_async(view_model.clone()).await,
            AppAsyncTaskRequest::SetSpoolWeight {
                spool_id,
                weight_current,
                weight_new,
                final_step,
                trigger,
            } => ViewModel::set_spool_weight_async(view_model.clone(), spool_id, weight_current, weight_new, final_step, trigger).await,
            AppAsyncTaskRequest::UndoSpoolWeight => ViewModel::undo_spool_weight_async(view_model.clone()).await,
            AppAsyncTaskRequest::UpdateSpoolRec { spool_rec, message_box } => {
                ViewModel::update_spool_rec_async(view_model.clone(), spool_rec, message_box).await
            }
            AppAsyncTaskRequest::ConfirmSuggestedStorage { spool_id, location } => {
                ViewModel::confirm_suggested_storage(view_model.clone(), spool_id, location).await;
            }
            AppAsyncTaskRequest::ConfigureSlotWithSpool {
                printer_id,
                slot_id,
                spool_id,
                only_spool_id,
            } => ViewModel::configure_slot_with_spool_async(view_model.clone(), printer_id, slot_id, spool_id, only_spool_id, false).await,
            AppAsyncTaskRequest::HandleMaterialSlotPresenceChanged { printer_id, changes } => {
                ViewModel::handle_material_slot_presence_changed_async(view_model.clone(), printer_id, changes).await
            }
            AppAsyncTaskRequest::AssignStagingOnLoad { printer_id, slot_id, token, removed_spool_id } => {
                let use_staging = {
                    let vm = view_model.borrow();
                    vm.has_staged_spool() && vm.printer_manager.borrow().is_current_slot_load(&printer_id, &slot_id, token)
                };
                if use_staging {
                    ViewModel::assign_staging_on_load(view_model.clone(), printer_id, slot_id, removed_spool_id.as_deref()).await;
                }
            }
            AppAsyncTaskRequest::ImportDefinitionTagToInventory {
                tag_id,
                tag_definition_type,
                tag_definition_info,
                empty_spool_weight,
                spool_is_full,
                deduct_stock_id,
            } => {
                ViewModel::import_definition_tag_to_inventory_async(
                    view_model.clone(),
                    tag_id,
                    tag_definition_type,
                    tag_definition_info,
                    empty_spool_weight,
                    spool_is_full,
                    deduct_stock_id,
                )
                .await
            }
            AppAsyncTaskRequest::CreateStockFromSpool { spool_id } => ViewModel::create_stock_from_spool_async(view_model.clone(), spool_id).await,
            AppAsyncTaskRequest::AdjustStockCount { stock_id, delta } => ViewModel::adjust_stock_count_async(view_model.clone(), stock_id, delta).await,
            AppAsyncTaskRequest::DeleteStock { stock_id } => ViewModel::delete_stock_async(view_model.clone(), stock_id).await,
        }
    }
}
