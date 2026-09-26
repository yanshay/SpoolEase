use core::{cell::RefCell, net::Ipv4Addr as CoreIpv4Addr, str::FromStr};

use alloc::{
    boxed::Box,
    format,
    rc::Rc,
    string::{String, ToString},
    vec::Vec,
};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use derivative::Derivative;
use embassy_net::Ipv4Address;
use hashbrown::HashMap;
use serde::{Deserialize, Deserializer, Serializer};

use framework::prelude::*;
use shared::gcode_analysis_task::Fetch3mf;
use shared::load_cell::LoadCellCalibrationConfig;

use crate::certgen::{self, CertificateValidity, DEFAULT_CA_SUBJECT};
use crate::printer::{PrinterDriverKind, PrinterId};
use crate::types::FilamentSupInfo;
use crate::utils::sha256_hex;

pub const SPOOLS_CATALOG: &str = include_str!("../data/Spool-Core-Weights.csv");
pub const BASE_FILAMENTS: &str = include_str!("../data/base-filaments-index.csv");
pub const BAMBU_COLOR_NAMES: &str = include_str!("../data/bambu-color-names.csv");
pub const SNAPMAKER_COLOR_NAMES: &str = include_str!("../data/snapmaker-color-names.csv");
pub const FILAMENT_BRAND_NAMES: &str = include_str!("../data/filament-brands.csv");
pub const MATERIALS: &str = include_str!("../data/materials.csv");
const PRINTER_CONFIG_KEY: &str = "_printer_"; // for backwards compatibility
const PRINTERS_CONFIG_KEY: &str = "_printers_";
const DEFAULT_PRINTER_CONFIG_KEY: &str = "_default_printer_";
const SCALE_CONFIG_KEY: &str = "_scale_"; // for backwards compatibility
const LOCAL_SCALE_CALIBRATION_CONFIG_KEY: &str = "_local_scale_calibration_";

// const PREVIOUSLY_USED_CORES_CONFIG_KEY: &str = "prev_cores";
const USER_CORES_CONFIG_KEY: &str = "user_cores";
const CUSTOM_FILAMENTS_CONFIG_KEY: &str = "custom_filaments";
const AI_PROVIDERS_CONFIG_KEY: &str = "ai_providers";
const API_TOKENS_CONFIG_KEY: &str = "api_tokens";
const DEVICE_CERTIFICATE_CONFIG_KEY: &str = "device_certificate";
const BACKUP_CONFIG_KEY: &str = "backup_config";
const BACKUP_STATUS_KEY: &str = "backup_status";
const FEATURE_SETTINGS_KEY: &str = "feature_settings";
const SIDE_SLOT_GROUPS_CONFIG_KEY: &str = "side_slot_groups";

pub const API_TOKEN_NAME_MAX_LEN: usize = 32;
const API_TOKEN_PREFIX: &str = "spe_api_v1";
const API_TOKEN_ID_BYTES: usize = 8;
const API_TOKEN_SECRET_BYTES: usize = 32;
const DEVICE_CERTIFICATE_SAN_MAX_COUNT: usize = 16;
const DEVICE_CERTIFICATE_SAN_MAX_LEN: usize = 253;
const DEFAULT_BACKUP_REQUIRED_INTERVAL_SECONDS: u32 = 7 * 24 * 60 * 60;

fn default_backup_required_interval_seconds() -> u32 {
    DEFAULT_BACKUP_REQUIRED_INTERVAL_SECONDS
}

#[derive(serde::Deserialize, serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct BackupConfig {
    #[serde(default = "default_backup_required_interval_seconds")]
    pub required_interval_seconds: u32,
}

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            required_interval_seconds: DEFAULT_BACKUP_REQUIRED_INTERVAL_SECONDS,
        }
    }
}

#[derive(Clone, Deserialize, Serialize, Default)]
#[serde(default)]
struct FeatureSettings {
    scan_auto_weigh: ScanAutoWeighSettings,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct ScanAutoWeighSettings {
    pub timeout_seconds: u16,
    pub local_enabled: bool,
    enabled_remote_names: Vec<String>,
}

impl Default for ScanAutoWeighSettings {
    fn default() -> Self {
        Self {
            timeout_seconds: 5,
            local_enabled: false,
            enabled_remote_names: Vec::new(),
        }
    }
}

impl ScanAutoWeighSettings {
    pub fn valid_timeout(seconds: u16) -> bool {
        (1..=30).contains(&seconds)
    }

    pub fn remote_enabled(&self, name: Option<&str>) -> bool {
        name.is_some_and(|name| self.enabled_remote_names.iter().any(|enabled| enabled == name))
    }

    pub fn set_remote_enabled(&mut self, name: String, enabled: bool) {
        if enabled {
            if !self.remote_enabled(Some(&name)) {
                self.enabled_remote_names.push(name);
            }
        } else {
            self.enabled_remote_names.retain(|enabled| *enabled != name);
        }
    }
}

#[derive(serde::Deserialize, serde::Serialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct BackupStatus {
    #[serde(default)]
    pub last_backup_date_time: Option<i64>,
}

#[derive(serde::Deserialize, serde::Serialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct SideSlotGroupSelection {
    pub displayed_group_id: String,
    #[serde(default)]
    pub last_external_group_id: String,
}

#[derive(serde::Deserialize, serde::Serialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct ApiTokensConfig {
    #[serde(default)]
    tokens: Vec<ApiTokenRecord>,
}

#[derive(serde::Deserialize, serde::Serialize, Debug, Clone, PartialEq, Eq)]
struct ApiTokenRecord {
    id: String,
    name: String,
    token_hash: String,
    created_at: i32,
}

#[derive(serde::Deserialize, serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct ApiTokenMetadata {
    pub id: String,
    pub name: String,
    pub created_at: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedApiToken {
    pub token: String,
    pub metadata: ApiTokenMetadata,
}

impl From<&ApiTokenRecord> for ApiTokenMetadata {
    fn from(v: &ApiTokenRecord) -> Self {
        Self {
            id: v.id.clone(),
            name: v.name.clone(),
            created_at: v.created_at,
        }
    }
}

fn random_base64url<const N: usize>() -> Result<String, String> {
    let mut bytes = [0u8; N];
    getrandom::getrandom(&mut bytes).map_err(|e| format!("Random token generation failed: {e:?}"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

#[derive(serde::Deserialize, serde::Serialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceCertificateConfig {
    pub enabled: bool,
    pub custom: Option<StoredDeviceCertificate>,
}

#[derive(serde::Deserialize, serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct StoredDeviceCertificate {
    pub ca_subject: String,
    pub ca_key_pem: String,
    pub ca_cert_pem: String,
    pub leaf_key_pem: String,
    pub leaf_cert_pem: String,
    pub sans: Vec<String>,
    pub created_at: i32,
    pub ca_expires_at: i32,
    pub leaf_expires_at: i32,
}

#[derive(serde::Deserialize, serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct DeviceCertificateStatus {
    pub enabled: bool,
    pub active_custom: bool,
    pub restart_required: bool,
    pub custom_certificate_available: bool,
    pub sans: Vec<String>,
    pub created_at: Option<i32>,
    pub ca_expires_at: Option<i32>,
    pub leaf_expires_at: Option<i32>,
}

pub struct DeviceCertificateGenerationRequest {
    pub sans: Vec<String>,
    pub created_at: i32,
    pub ca_not_before: String,
    pub ca_not_after: String,
    pub ca_expires_at: i32,
    pub leaf_not_before: String,
    pub leaf_not_after: String,
    pub leaf_expires_at: i32,
}

pub struct DeviceCertificateLeafRequest {
    pub sans: Vec<String>,
    pub created_at: i32,
    pub leaf_not_before: String,
    pub leaf_not_after: String,
    pub leaf_expires_at: i32,
}

fn leak_nul_terminated(value: &str) -> &'static str {
    let mut value = value.to_string();
    if !value.ends_with('\0') {
        value.push('\0');
    }
    Box::leak(value.into_boxed_str())
}

fn certificate_chain_pem(leaf_cert_pem: &str, ca_cert_pem: &str) -> String {
    let mut chain = leaf_cert_pem.to_string();
    if !chain.ends_with('\n') {
        chain.push('\n');
    }
    chain.push_str(ca_cert_pem);
    chain
}

fn last_certificate_pem(certificate_chain_pem: &str) -> Option<String> {
    const CERT_BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const CERT_END: &str = "-----END CERTIFICATE-----";

    let end = certificate_chain_pem.rfind(CERT_END)? + CERT_END.len();
    let start = certificate_chain_pem[..end].rfind(CERT_BEGIN)?;
    let mut certificate = certificate_chain_pem[start..end].to_string();
    certificate.push('\n');
    Some(certificate)
}

fn normalize_certificate_sans(sans: Vec<String>) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for san in sans {
        let san = san.trim().to_ascii_lowercase();
        if san.is_empty() || out.iter().any(|existing| existing == &san) {
            continue;
        }
        if out.len() >= DEVICE_CERTIFICATE_SAN_MAX_COUNT {
            return Err(format!("Certificate can include up to {DEVICE_CERTIFICATE_SAN_MAX_COUNT} names/IPs"));
        }
        if !is_valid_certificate_san(&san) {
            return Err(format!("Invalid certificate name/IP: {san}"));
        }
        out.push(san);
    }

    if out.is_empty() {
        return Err("At least one certificate name or IP is required".to_string());
    }
    Ok(out)
}

fn is_valid_certificate_san(value: &str) -> bool {
    if value.len() > DEVICE_CERTIFICATE_SAN_MAX_LEN || value.as_bytes().contains(&0) {
        return false;
    }
    if CoreIpv4Addr::from_str(value).is_ok() {
        return true;
    }
    value.split('.').all(|part| {
        !part.is_empty()
            && part.len() <= 63
            && !part.starts_with('-')
            && !part.ends_with('-')
            && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

fn leaf_subject_from_sans(sans: &[String]) -> String {
    format!("CN={}", sans.first().map(String::as_str).unwrap_or("SpoolEase"))
}

#[derive(serde::Deserialize, serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub enum AiProviderId {
    OpenAi,
}

#[derive(serde::Deserialize, serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct AiProviderCredential {
    pub provider: AiProviderId,
    pub api_key: String,
}

#[derive(serde::Deserialize, serde::Serialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct AiProvidersConfig {
    #[serde(default)]
    pub providers: Vec<AiProviderCredential>,
}

fn serialize_option_ipv4<S>(ip: &Option<Ipv4Address>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match ip {
        Some(ip_addr) => {
            let ip_str = ip_addr.to_string(); // Convert Ipv4Addr to a string (e.g., "192.168.0.1")
            serializer.serialize_some(&ip_str)
        }
        None => serializer.serialize_none(),
    }
}

fn deserialize_option_ipv4<'de, D>(deserializer: D) -> Result<Option<Ipv4Address>, D::Error>
where
    D: Deserializer<'de>,
{
    // Deserialize as Option<&str> to avoid needing String::deserialize
    let ip_str: Option<&str> = Deserialize::deserialize(deserializer)?;

    match ip_str {
        Some(ip) => ip
            .parse::<Ipv4Address>()
            .map(Some)
            .map_err(|_| serde::de::Error::invalid_value(serde::de::Unexpected::Str(ip), &"a valid IPv4 address string")),
        None => Ok(None),
    }
}

fn default_true() -> bool {
    true
}

fn default_false() -> bool {
    false
}

pub fn default_printer_driver_kind() -> PrinterDriverKind {
    PrinterDriverKind::Bambu
}

use serde::Serialize;

#[derive(Debug, Serialize, Deserialize, PartialEq, Clone, Copy, Default)]
pub enum PrinterMode {
    #[default]
    Auto,
    DevOrOldFirmware,
    Cloud,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Clone, Copy, Default)]
pub enum UseAmsScan {
    SpoolIdAndConfigure,
    SpoolId,
    #[default]
    Disabled,
}

// These struct is first and foremost for persistent configuration
// Changing it should be well dealt with including upgrade
#[derive(serde::Deserialize, serde::Serialize, PartialEq, Debug, Clone, Default)]
pub struct PrinterConfig {
    pub name: Option<String>,
    #[serde(default)]
    pub stage_replaced_spools: ReplacedSpoolStaging,
    #[serde(flatten)]
    pub driver: PrinterDriverConfig,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq, Clone, Copy, Default)]
pub enum ReplacedSpoolStaging {
    #[default]
    UseDefault,
    On,
    Off,
}

impl PrinterConfig {
    pub fn bambu(name: Option<String>, config: BambuPrinterConfig) -> Self {
        Self {
            name,
            stage_replaced_spools: ReplacedSpoolStaging::UseDefault,
            driver: PrinterDriverConfig::Bambu(config),
        }
    }

    pub fn fake(name: Option<String>, config: FakePrinterConfig) -> Self {
        Self {
            name,
            stage_replaced_spools: ReplacedSpoolStaging::UseDefault,
            driver: PrinterDriverConfig::Fake(config),
        }
    }

    pub fn snapmaker_u1(name: Option<String>, config: SnapmakerU1PrinterConfig) -> Self {
        Self {
            name,
            stage_replaced_spools: ReplacedSpoolStaging::UseDefault,
            driver: PrinterDriverConfig::SnapmakerU1(config),
        }
    }

    #[allow(dead_code)]
    pub fn driver_kind(&self) -> PrinterDriverKind {
        match &self.driver {
            PrinterDriverConfig::Bambu(_) => PrinterDriverKind::Bambu,
            PrinterDriverConfig::Fake(_) => PrinterDriverKind::Fake,
            PrinterDriverConfig::SnapmakerU1(_) => PrinterDriverKind::SnapmakerU1,
        }
    }

    pub fn printer_id(&self) -> Result<PrinterId, String> {
        match &self.driver {
            PrinterDriverConfig::Bambu(config) => config.printer_id(),
            PrinterDriverConfig::Fake(config) => config.printer_id(),
            PrinterDriverConfig::SnapmakerU1(config) => config.printer_id(),
        }
    }

    #[allow(dead_code)]
    pub fn fake_config(&self) -> Option<&FakePrinterConfig> {
        match &self.driver {
            PrinterDriverConfig::Fake(config) => Some(config),
            _ => None,
        }
    }
}

#[derive(serde::Deserialize, serde::Serialize, PartialEq, Debug, Clone)]
#[serde(tag = "driver_kind", content = "driver_config")]
pub enum PrinterDriverConfig {
    Bambu(BambuPrinterConfig),
    Fake(FakePrinterConfig),
    SnapmakerU1(SnapmakerU1PrinterConfig),
}

impl Default for PrinterDriverConfig {
    fn default() -> Self {
        Self::Bambu(BambuPrinterConfig::default())
    }
}

#[derive(serde::Deserialize, serde::Serialize, PartialEq, Debug, Clone, Derivative)]
#[derivative(Default)]
pub struct BambuPrinterConfig {
    #[serde(default, serialize_with = "serialize_option_ipv4", deserialize_with = "deserialize_option_ipv4")]
    pub ip: Option<Ipv4Address>,
    pub serial: Option<String>,
    pub access_code: Option<String>,
    pub log_filter: Option<log::LevelFilter>,
    #[derivative(Default(value = "false"))]
    #[serde(default = "default_false")]
    pub auto_restore_k: bool,
    #[derivative(Default(value = "true"))]
    #[serde(default = "default_true")]
    pub track_print_consume: bool,
    #[serde(default)]
    pub fetch_3mf: Fetch3mf,
    #[derivative(Default(value = "false"))]
    #[serde(default = "default_false")]
    pub ignore_certificates: bool,
    #[derivative(Default(value = "PrinterMode::Auto"))]
    #[serde(default)]
    pub printer_mode: PrinterMode,
    #[derivative(Default(value = "UseAmsScan::Disabled"))]
    #[serde(default)]
    pub use_ams_scan: UseAmsScan,
}

impl BambuPrinterConfig {
    pub fn printer_id_for_serial(serial: &str) -> PrinterId {
        PrinterId::new(format!("bambu_printer_{serial}"))
    }

    pub fn printer_id(&self) -> Result<PrinterId, String> {
        self.serial
            .as_deref()
            .map(Self::printer_id_for_serial)
            .ok_or_else(|| "Missing Bambu printer serial".to_string())
    }
}

#[derive(serde::Deserialize, serde::Serialize, PartialEq, Debug, Clone, Default)]
pub struct SnapmakerU1PrinterConfig {
    #[serde(default, serialize_with = "serialize_option_ipv4", deserialize_with = "deserialize_option_ipv4")]
    pub ip: Option<Ipv4Address>,
    pub serial: Option<String>,
    pub api_key: Option<String>,
    pub log_filter: Option<log::LevelFilter>,
}

impl SnapmakerU1PrinterConfig {
    pub fn printer_id_for_serial(serial: &str) -> PrinterId {
        PrinterId::new(format!("snapmaker_u1_printer_{serial}"))
    }

    pub fn printer_id(&self) -> Result<PrinterId, String> {
        self.serial
            .as_deref()
            .map(str::trim)
            .filter(|serial| !serial.is_empty())
            .map(Self::printer_id_for_serial)
            .ok_or_else(|| "Missing Snapmaker U1 printer serial".to_string())
    }
}

fn default_fake_slot_count() -> u8 {
    4
}

#[derive(serde::Deserialize, serde::Serialize, PartialEq, Debug, Clone, Derivative)]
#[derivative(Default)]
pub struct FakePrinterConfig {
    pub unique_id: String,
    #[derivative(Default(value = "4"))]
    #[serde(default = "default_fake_slot_count")]
    pub slot_count: u8,
}

impl FakePrinterConfig {
    pub fn configured_display_name(name: &Option<String>) -> String {
        name.as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("Unspecified")
            .to_string()
    }

    pub fn printer_id_for_unique_id(unique_id: &str) -> PrinterId {
        PrinterId::new(format!("fake_printer_{unique_id}"))
    }

    pub fn printer_id(&self) -> Result<PrinterId, String> {
        if self.unique_id.trim().is_empty() {
            Err("Missing fake printer unique ID".to_string())
        } else {
            Ok(Self::printer_id_for_unique_id(self.unique_id.trim()))
        }
    }
}

#[derive(serde::Deserialize)]
struct LegacyPrinterConfig {
    #[serde(default = "default_printer_driver_kind")]
    driver_kind: PrinterDriverKind,
    #[serde(default, deserialize_with = "deserialize_option_ipv4")]
    ip: Option<Ipv4Address>,
    name: Option<String>,
    serial: Option<String>,
    access_code: Option<String>,
    log_filter: Option<log::LevelFilter>,
    #[serde(default = "default_false")]
    auto_restore_k: bool,
    #[serde(default = "default_true")]
    track_print_consume: bool,
    #[serde(default)]
    fetch_3mf: Fetch3mf,
    #[serde(default = "default_false")]
    ignore_certificates: bool,
    #[serde(default)]
    printer_mode: PrinterMode,
    #[serde(default)]
    use_ams_scan: UseAmsScan,
}

impl From<LegacyPrinterConfig> for PrinterConfig {
    fn from(v: LegacyPrinterConfig) -> Self {
        match v.driver_kind {
            PrinterDriverKind::Bambu | PrinterDriverKind::Unknown => Self::bambu(
                v.name,
                BambuPrinterConfig {
                    ip: v.ip,
                    serial: v.serial,
                    access_code: v.access_code,
                    log_filter: v.log_filter,
                    auto_restore_k: v.auto_restore_k,
                    track_print_consume: v.track_print_consume,
                    fetch_3mf: v.fetch_3mf,
                    ignore_certificates: v.ignore_certificates,
                    printer_mode: v.printer_mode,
                    use_ams_scan: v.use_ams_scan,
                },
            ),
            PrinterDriverKind::Fake => Self::fake(v.name, FakePrinterConfig::default()),
            PrinterDriverKind::SnapmakerU1 => Self::snapmaker_u1(
                v.name,
                SnapmakerU1PrinterConfig {
                    ip: v.ip,
                    serial: v.serial,
                    log_filter: v.log_filter,
                    ..Default::default()
                },
            ),
        }
    }
}

#[derive(serde::Deserialize)]
struct LegacyPrintersConfig {
    printers: Vec<LegacyPrinterConfig>,
}

impl From<LegacyPrintersConfig> for PrintersConfig {
    fn from(v: LegacyPrintersConfig) -> Self {
        Self {
            printers: v.printers.into_iter().map(PrinterConfig::from).collect(),
            ..Default::default()
        }
    }
}

#[derive(serde::Deserialize, serde::Serialize, Default)]
pub struct PrintersConfig {
    pub printers: Vec<PrinterConfig>,
    pub stage_replaced_spools_default: Option<bool>,
}

impl PrintersConfig {
    pub fn printer_by_id(&self, id: &PrinterId) -> Option<&PrinterConfig> {
        self.printers.iter().find(|printer| printer.printer_id().as_ref() == Ok(id))
    }

    pub fn default_stage_replaced_spools(&self) -> bool {
        self.stage_replaced_spools_default.unwrap_or(false)
    }

    pub fn stage_replaced_spools_enabled(&self, id: &PrinterId) -> bool {
        match self.printer_by_id(id).map(|printer| printer.stage_replaced_spools).unwrap_or_default() {
            ReplacedSpoolStaging::UseDefault => self.default_stage_replaced_spools(),
            ReplacedSpoolStaging::On => true,
            ReplacedSpoolStaging::Off => false,
        }
    }
}
#[derive(serde::Deserialize, serde::Serialize, Default)]
pub struct DefaultPrinterConfig {
    pub printer_id: Option<String>,
}

#[derive(serde::Deserialize)]
struct StoredDefaultPrinterConfig {
    printer_id: Option<String>,
    serial: Option<String>,
}

impl From<StoredDefaultPrinterConfig> for DefaultPrinterConfig {
    fn from(v: StoredDefaultPrinterConfig) -> Self {
        Self {
            printer_id: v
                .printer_id
                .or_else(|| v.serial.map(|serial| BambuPrinterConfig::printer_id_for_serial(&serial).0)),
        }
    }
}

#[derive(serde::Deserialize, serde::Serialize, Default, PartialEq, Debug, Clone)]
pub enum ScaleSourceConfig {
    #[default]
    Local,
    Remote,
}

#[derive(serde::Deserialize, serde::Serialize, Default, PartialEq, Debug, Clone)]
pub struct ScaleConfig {
    pub available: bool,
    #[serde(default)]
    pub local_scale_available: bool,
    #[serde(default)]
    pub preferred_scale_source: ScaleSourceConfig,
    pub name: Option<String>,
    #[serde(serialize_with = "serialize_option_ipv4", deserialize_with = "deserialize_option_ipv4")]
    pub ip: Option<Ipv4Address>,
    pub key: Option<String>,
}

pub struct AppConfig {
    pub framework: Rc<RefCell<Framework>>,
    // configured are what configured
    pub configured_printers: PrintersConfig,
    pub configured_default_printer: DefaultPrinterConfig,
    pub configured_scale: Option<ScaleConfig>,
    pub configured_local_scale_calibration: Option<LoadCellCalibrationConfig>,
    pub scale_encryption_key: &'static RefCell<Vec<u8>>,

    config_processed_ok: Option<bool>,
    pn532_ok: Option<bool>,
    pub user_cores: Option<String>,
    pub user_cores_changed_by_web_config: bool,
    // pub previously_used_cores: Option<String>,
    pub custom_filaments: Option<String>,
    pub ai_providers_config: AiProvidersConfig,
    pub api_tokens_config: ApiTokensConfig,
    pub device_certificate_config: DeviceCertificateConfig,
    pub backup_config: BackupConfig,
    pub backup_status: BackupStatus,
    feature_settings: FeatureSettings,
    pub side_slot_groups: HashMap<String, SideSlotGroupSelection>,
    active_device_certificate_hash: Option<String>,
    pub root_redirect: String,
}

impl AppConfig {
    pub fn filament_info(&self, search_code: &str, material: Option<&str>) -> Option<FilamentSupInfo> {
        fn find(list: &str, code: &str, base: bool, from_material: bool) -> Option<FilamentSupInfo> {
            list.lines().find_map(|line| {
                let mut fields = line.split(',');
                let id = fields.next()?;
                let name = fields.next()?;
                let low = fields.next()?;
                let high = fields.next()?;
                (id == code).then(|| FilamentSupInfo {
                    origin_is_material: from_material,
                    base_filament: base,
                    slicer_name: if name.starts_with('"') && name.ends_with('"') && name.len() >= 2 {
                        name[1..name.len() - 1].replace("\"\"", "\"")
                    } else {
                        name.to_string()
                    },
                    slicer_code: id.to_string(),
                    nozzle_temp_low: low.parse().unwrap_or_default(),
                    nozzle_temp_high: high.parse().unwrap_or_default(),
                })
            })
        }

        find(BASE_FILAMENTS, search_code, true, false)
            .or_else(|| find(self.custom_filaments.as_deref().unwrap_or_default(), search_code, false, false))
            .or_else(|| {
                let material = material?;
                let code = MATERIALS.lines().skip(1).find_map(|line| {
                    let mut fields = line.split(',');
                    if fields.next()? != material {
                        return None;
                    }
                    let id = fields.next()?;
                    fields.next()?.parse::<u32>().ok()?;
                    fields.next()?.parse::<u32>().ok()?;
                    Some(id)
                })?;
                find(BASE_FILAMENTS, code, true, true)
            })
    }

    #[allow(dead_code)]
    pub fn missing_configs(&self, log: bool) -> bool {
        if self.configured_printers.printers.is_empty() {
            term_info!("No printers configured");
            return false;
        }

        let mut has_printers = false;
        let mut missing = true;
        let mut partial_missing = false;
        for printer in &self.configured_printers.printers {
            has_printers = true;
            match &printer.driver {
                PrinterDriverConfig::Bambu(bambu_config) => {
                    if bambu_config.serial.is_some() && bambu_config.access_code.is_some() {
                        missing = false;
                    }
                    if bambu_config.serial.is_none() || bambu_config.access_code.is_none() {
                        partial_missing = true;
                    }
                }
                PrinterDriverConfig::Fake(fake_config) => {
                    if fake_config.printer_id().is_ok() {
                        missing = false;
                    } else {
                        partial_missing = true;
                    }
                }
                PrinterDriverConfig::SnapmakerU1(config) => {
                    if config.printer_id().is_ok() {
                        missing = false;
                    } else {
                        partial_missing = true;
                    }
                }
            }
        }
        if !has_printers {
            return false;
        }
        if log {
            if missing {
                term_error!("Missing printer(s) information");
            } else if partial_missing {
                term_error!("At least one printer has incomplete configuration");
            }
        }

        missing
    }

    pub fn new(framework: Rc<RefCell<Framework>>) -> Self {
        Self {
            framework,
            configured_printers: PrintersConfig::default(),
            configured_default_printer: DefaultPrinterConfig { printer_id: None },
            configured_scale: None,
            configured_local_scale_calibration: None,
            scale_encryption_key: crate::mk_static!(RefCell<Vec<u8>>, RefCell::new(alloc::vec![])),

            config_processed_ok: None,
            pn532_ok: None,
            user_cores: None,
            user_cores_changed_by_web_config: false,
            // previously_used_cores: None,
            custom_filaments: None,
            ai_providers_config: AiProvidersConfig::default(),
            api_tokens_config: ApiTokensConfig::default(),
            device_certificate_config: DeviceCertificateConfig::default(),
            backup_config: BackupConfig::default(),
            backup_status: BackupStatus::default(),
            feature_settings: FeatureSettings::default(),
            side_slot_groups: HashMap::new(),
            active_device_certificate_hash: None,
            root_redirect: "/config".to_string(),
        }
    }

    // A function to parse the TOML-like string and populate the structure
    pub fn load_config_flash_then_toml(&mut self, toml_str: &str) -> Result<(), String> {
        // Load printers configurtion
        let config = self.framework.borrow_mut().fetch(String::from(PRINTERS_CONFIG_KEY));
        if let Ok(Some(printers_store)) = config {
            if let Ok(printers_config) = serde_json::from_str::<PrintersConfig>(&printers_store) {
                self.configured_printers = printers_config;
                let config = self.framework.borrow_mut().fetch(String::from(DEFAULT_PRINTER_CONFIG_KEY));
                if let Ok(Some(default_printer_store)) = config
                    && let Ok(default_printer_config) = serde_json::from_str::<StoredDefaultPrinterConfig>(&default_printer_store)
                {
                    self.configured_default_printer = default_printer_config.into();
                }
            } else if let Ok(legacy_printers_config) = serde_json::from_str::<LegacyPrintersConfig>(&printers_store) {
                self.configured_printers = legacy_printers_config.into();
            }
        } else {
            // backwards compatibility with a single printer
            let config = self.framework.borrow_mut().fetch(String::from(PRINTER_CONFIG_KEY));
            if let Ok(Some(printer_store)) = config
                && let Ok(printer_config) = serde_json::from_str::<LegacyPrinterConfig>(&printer_store)
            {
                let printer_config = PrinterConfig::from(printer_config);
                self.configured_default_printer.printer_id = printer_config.printer_id().ok().map(|printer_id| printer_id.0);
                self.configured_printers.printers.push(printer_config);
            }
        }
        let config = self.framework.borrow_mut().fetch(String::from(DEFAULT_PRINTER_CONFIG_KEY));
        if let Ok(Some(default_printer_store)) = config
            && let Ok(printers_config) = serde_json::from_str::<StoredDefaultPrinterConfig>(&default_printer_store)
        {
            self.configured_default_printer = printers_config.into();
        }
        // Load core weights configuration

        // let config = self.framework.borrow_mut().fetch(String::from(PREVIOUSLY_USED_CORES_CONFIG_KEY));
        // if let Ok(previously_used_cores) = config {
        //     self.previously_used_cores = previously_used_cores;
        // }

        let config = self.framework.borrow_mut().fetch(String::from(USER_CORES_CONFIG_KEY));
        if let Ok(user_cores) = config {
            self.user_cores = user_cores;
        }

        let config = self.framework.borrow_mut().fetch(String::from(CUSTOM_FILAMENTS_CONFIG_KEY));
        if let Ok(custom_filaments) = config {
            self.custom_filaments = custom_filaments;
        }

        let config = self.framework.borrow_mut().fetch(String::from(AI_PROVIDERS_CONFIG_KEY));
        if let Ok(Some(ai_providers_store)) = config
            && let Ok(ai_providers_config) = serde_json::from_str::<AiProvidersConfig>(&ai_providers_store)
        {
            self.ai_providers_config = ai_providers_config;
        }

        let config = self.framework.borrow_mut().fetch(String::from(API_TOKENS_CONFIG_KEY));
        if let Ok(Some(api_tokens_store)) = config
            && let Ok(api_tokens_config) = serde_json::from_str::<ApiTokensConfig>(&api_tokens_store)
        {
            self.api_tokens_config = api_tokens_config;
        }

        let config = self.framework.borrow_mut().fetch(String::from(DEVICE_CERTIFICATE_CONFIG_KEY));
        if let Ok(Some(device_certificate_store)) = config
            && let Ok(device_certificate_config) = serde_json::from_str::<DeviceCertificateConfig>(&device_certificate_store)
        {
            self.device_certificate_config = device_certificate_config;
        }

        let config = self.framework.borrow_mut().fetch(String::from(BACKUP_CONFIG_KEY));
        if let Ok(Some(backup_config_store)) = config
            && let Ok(backup_config) = serde_json::from_str::<BackupConfig>(&backup_config_store)
            && backup_config.required_interval_seconds > 0
        {
            self.backup_config = backup_config;
        }

        let config = self.framework.borrow_mut().fetch(String::from(BACKUP_STATUS_KEY));
        if let Ok(Some(backup_status_store)) = config
            && let Ok(backup_status) = serde_json::from_str::<BackupStatus>(&backup_status_store)
        {
            self.backup_status = backup_status;
        }

        let config = self.framework.borrow_mut().fetch(String::from(SCALE_CONFIG_KEY));
        if let Ok(Some(scale_store)) = config
            && let Ok(scale_config) = serde_json::from_str::<ScaleConfig>(&scale_store)
        {
            self.configured_scale = Some(scale_config);
            self.update_scale_encryption_key();
        }

        let config = self.framework.borrow_mut().fetch(String::from(FEATURE_SETTINGS_KEY));
        if let Ok(Some(settings_store)) = config
            && let Ok(settings) = serde_json::from_str::<FeatureSettings>(&settings_store)
            && ScanAutoWeighSettings::valid_timeout(settings.scan_auto_weigh.timeout_seconds)
        {
            self.feature_settings = settings;
        }

        let config = self.framework.borrow_mut().fetch(String::from(LOCAL_SCALE_CALIBRATION_CONFIG_KEY));
        if let Ok(Some(calibration_store)) = config
            && let Ok(calibration_config) = serde_json::from_str::<LoadCellCalibrationConfig>(&calibration_store)
        {
            self.configured_local_scale_calibration = Some(calibration_config);
        }

        let config = self.framework.borrow_mut().fetch(String::from(SIDE_SLOT_GROUPS_CONFIG_KEY));
        if let Ok(Some(side_slot_groups_store)) = config
            && let Ok(side_slot_groups) = serde_json::from_str::<HashMap<String, SideSlotGroupSelection>>(&side_slot_groups_store)
        {
            self.side_slot_groups = side_slot_groups;
        }

        let mut section = String::from("");

        let mut parse_errors = false;
        let mut toml_printer_name = None;
        let mut toml_bambu_config = BambuPrinterConfig::default();
        let mut toml_has_printer_config = false;

        for (line_num, line) in toml_str.lines().enumerate() {
            // Trim whitespace and ignore empty lines or comments
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with("[") && line.ends_with("]") {
                section = String::from(&line[1..line.len() - 1]);
                continue;
            }

            // Check if the line contains a key-value pair
            if let Some((key, value)) = line.split_once('=') {
                // Trim key and value to remove any surrounding whitespace
                let key = key.trim();
                let value = value.trim().trim_matches('"'); // Remove surrounding quotes if present

                // Match the key and assign the value to the corresponding field
                let expanded_key = format!("{}_{}", &section, &key);
                match expanded_key.as_str() {
                    "printer_ip" => {
                        if let Ok(addr) = Ipv4Address::from_str(value) {
                            toml_bambu_config.ip = Some(addr);
                            toml_has_printer_config = true;
                        } else {
                            parse_errors = true;
                            term_error!("config file format error at printer ip");
                        }
                    }
                    "printer_name" => {
                        toml_printer_name = Some(String::from(value));
                        toml_has_printer_config = true;
                    }
                    "printer_serial" => {
                        toml_bambu_config.serial = Some(String::from(value));
                        toml_has_printer_config = true;
                    }
                    "printer_access_code" => {
                        toml_bambu_config.access_code = Some(String::from(value));
                        toml_has_printer_config = true;
                    }
                    _ => {
                        // allow unknown configs, ignore them
                    }
                }
            } else {
                term_error!("Warning: configuration line {} syntax error: {} in section {}", line_num, line, section);
                // treat as warning, don't fail load because of that
            }

            // TODO: add error handling with notification on missing mandatory selfs
            if parse_errors {
                self.config_processed_ok = Some(false);
                return Err(String::from("Parse Error"));
            }
        }
        if toml_has_printer_config {
            self.configured_printers
                .printers
                .push(PrinterConfig::bambu(toml_printer_name, toml_bambu_config));
        }

        // If after all, no printer configured, fill in an empty printer config
        // if self.configured_printers.printers.is_empty() {
        //     self.configured_printers.printers.push(PrinterConfig::default());
        // }

        self.config_processed_ok = Some(true);
        Ok(())
    }

    pub fn report_pn532(&mut self, status: bool) {
        self.pn532_ok = Some(status);
    }

    pub fn initialization_ok(&self, log: bool) -> Option<bool> {
        #[cfg(feature = "wt32-sc01-plus")]
        {
            // separate treatment for pn532 for easier board dependency
            if !self.pn532_ok? {
                return None;
            }
        }

        Some(self.framework.borrow().initialization_ok() && matches!(self.config_processed_ok, Some(true)) && !self.missing_configs(log))
    }

    #[allow(dead_code)]
    pub fn boot_completed(&self) -> bool {
        self.framework.borrow().boot_completed() && matches!(self.initialization_ok(false), Some(true))
    }

    pub fn set_printers_config(
        &mut self,
        printers_config: PrintersConfig,
        default_printer_config: DefaultPrinterConfig,
    ) -> Result<(), sequential_storage::Error<esp_storage::FlashStorageError>> {
        let printers_store = serde_json::to_string(&printers_config).unwrap();
        self.framework.borrow().store(String::from(PRINTERS_CONFIG_KEY), printers_store)?;
        let default_printer_store = serde_json::to_string(&default_printer_config).unwrap();
        self.framework
            .borrow()
            .store(String::from(DEFAULT_PRINTER_CONFIG_KEY), default_printer_store)?;
        self.configured_printers = printers_config;
        self.configured_default_printer = default_printer_config;
        Ok(())
    }

    pub fn set_scale_config(&mut self, mut scale_config: ScaleConfig) -> Result<(), sequential_storage::Error<esp_storage::FlashStorageError>> {
        scale_config.preferred_scale_source = if scale_config.local_scale_available && scale_config.available {
            scale_config.preferred_scale_source
        } else if scale_config.local_scale_available {
            ScaleSourceConfig::Local
        } else if scale_config.available {
            ScaleSourceConfig::Remote
        } else {
            ScaleSourceConfig::Local
        };

        if !scale_config.local_scale_available {
            self.clear_local_scale_calibration_config()?;
        }

        if !scale_config.available && !scale_config.local_scale_available && scale_config.name.is_none() && scale_config.ip.is_none() {
            self.framework.borrow().remove(SCALE_CONFIG_KEY.to_string())?;
            self.configured_scale = None;
        } else {
            let scale_store = serde_json::to_string(&scale_config).unwrap();
            self.framework.borrow().store(String::from(SCALE_CONFIG_KEY), scale_store)?;
            self.configured_scale = Some(scale_config);
        }
        self.update_scale_encryption_key();
        Ok(())
    }

    pub fn scan_auto_weigh_settings(&self) -> &ScanAutoWeighSettings {
        &self.feature_settings.scan_auto_weigh
    }

    pub fn set_scan_auto_weigh_settings(&mut self, scan_auto_weigh: ScanAutoWeighSettings) -> Result<(), String> {
        if !ScanAutoWeighSettings::valid_timeout(scan_auto_weigh.timeout_seconds) {
            return Err("Scan Auto Weigh timeout must be between 1 and 30 seconds.".into());
        }
        let mut settings = self.feature_settings.clone();
        settings.scan_auto_weigh = scan_auto_weigh;
        let serialized = serde_json::to_string(&settings).map_err(|err| format!("Could not encode feature settings: {err}"))?;
        self.framework
            .borrow()
            .store(String::from(FEATURE_SETTINGS_KEY), serialized)
            .map_err(|err| format!("Could not save feature settings: {err:?}"))?;
        self.feature_settings = settings;
        Ok(())
    }

    pub fn clear_local_scale_calibration_config(&mut self) -> Result<(), sequential_storage::Error<esp_storage::FlashStorageError>> {
        self.framework.borrow().remove(LOCAL_SCALE_CALIBRATION_CONFIG_KEY.to_string())?;
        self.configured_local_scale_calibration = None;
        Ok(())
    }

    pub fn set_local_scale_calibration_config(
        &mut self,
        zero_loadcell: i32,
        calib_weight: i32,
        calib_loadcell: i32,
    ) -> Result<(), sequential_storage::Error<esp_storage::FlashStorageError>> {
        let calibration_config = LoadCellCalibrationConfig {
            zero_loadcell,
            calib_weight,
            calib_loadcell,
        };
        let calibration_store = serde_json::to_string(&calibration_config).unwrap();
        self.framework
            .borrow()
            .store(String::from(LOCAL_SCALE_CALIBRATION_CONFIG_KEY), calibration_store)?;
        self.configured_local_scale_calibration = Some(calibration_config);
        Ok(())
    }

    pub fn update_scale_encryption_key(&mut self) {
        if let Some(configured_scale) = &self.configured_scale
            && let Some(scale_security_key) = &configured_scale.key
        {
            let encryption_key = self.framework.borrow().derive_encryption_key(scale_security_key);
            self.scale_encryption_key.replace(encryption_key);
            return;
        }
        self.scale_encryption_key.replace(alloc::vec![]);
    }

    // pub fn set_previously_used_cores(
    //     &mut self,
    //     previously_used_cores: Option<String>,
    // ) -> Result<(), sequential_storage::Error<esp_storage::FlashStorageError>> {
    //     if previously_used_cores.is_some() {
    //         self.framework.borrow().store(
    //             PREVIOUSLY_USED_CORES_CONFIG_KEY.to_string(),
    //             previously_used_cores.as_ref().unwrap().clone(),
    //         )?;
    //     } else {
    //         self.framework.borrow().remove(PREVIOUSLY_USED_CORES_CONFIG_KEY.to_string())?;
    //     }
    //     self.previously_used_cores = previously_used_cores;
    //     Ok(())
    // }

    pub fn set_user_cores(&mut self, user_cores: Option<String>) -> Result<(), sequential_storage::Error<esp_storage::FlashStorageError>> {
        if let Some(user_cores) = &user_cores {
            self.framework.borrow().store(USER_CORES_CONFIG_KEY.to_string(), user_cores.clone())?;
        } else {
            self.framework.borrow().remove(USER_CORES_CONFIG_KEY.to_string())?;
        }
        self.user_cores = user_cores;
        self.user_cores_changed_by_web_config = true;
        Ok(())
    }

    pub fn set_filaments(&mut self, custom_filaments: Option<String>) -> Result<(), sequential_storage::Error<esp_storage::FlashStorageError>> {
        let custom_filaments = custom_filaments.and_then(|custom_filaments| {
            let custom_filaments = custom_filaments.trim().replace("\r\n", "\n").replace("\n", "\r\n");
            if custom_filaments.is_empty() { None } else { Some(custom_filaments) }
        });

        if let Some(custom_filaments) = &custom_filaments {
            let mut skip_store = false;
            if let Some(curr_custom_filaments) = &self.custom_filaments
                && curr_custom_filaments == custom_filaments
            {
                skip_store = true; // no change, better skip writing to flash
            }
            if !skip_store {
                self.framework
                    .borrow()
                    .store(CUSTOM_FILAMENTS_CONFIG_KEY.to_string(), custom_filaments.clone())?;
            }
        } else {
            self.framework.borrow().remove(CUSTOM_FILAMENTS_CONFIG_KEY.to_string())?;
        }
        self.custom_filaments = custom_filaments;
        Ok(())
    }

    fn persist_ai_providers_config(
        &self,
        ai_providers_config: &AiProvidersConfig,
    ) -> Result<(), sequential_storage::Error<esp_storage::FlashStorageError>> {
        if ai_providers_config.providers.is_empty() {
            self.framework.borrow().remove(AI_PROVIDERS_CONFIG_KEY.to_string())?;
        } else {
            let ai_providers_store = serde_json::to_string(ai_providers_config).unwrap();
            self.framework.borrow().store(AI_PROVIDERS_CONFIG_KEY.to_string(), ai_providers_store)?;
        }
        Ok(())
    }

    pub fn set_ai_provider_api_key(
        &mut self,
        provider: AiProviderId,
        api_key: String,
    ) -> Result<(), sequential_storage::Error<esp_storage::FlashStorageError>> {
        let normalized_api_key = api_key.trim().to_string();
        if normalized_api_key.is_empty() {
            return self.delete_ai_provider_api_key(provider);
        }

        let mut next_ai_providers_config = self.ai_providers_config.clone();
        if let Some(existing_provider) = self
            .ai_providers_config
            .providers
            .iter()
            .find(|existing_provider| existing_provider.provider == provider)
        {
            if existing_provider.api_key == normalized_api_key {
                return Ok(());
            }
            next_ai_providers_config
                .providers
                .iter_mut()
                .find(|next_provider| next_provider.provider == provider)
                .unwrap()
                .api_key = normalized_api_key;
        } else {
            next_ai_providers_config.providers.push(AiProviderCredential {
                provider,
                api_key: normalized_api_key,
            });
        }

        self.persist_ai_providers_config(&next_ai_providers_config)?;
        self.ai_providers_config = next_ai_providers_config;
        Ok(())
    }

    pub fn get_ai_provider_api_key(&self, provider: &AiProviderId) -> Option<String> {
        self.ai_providers_config
            .providers
            .iter()
            .find(|existing_provider| &existing_provider.provider == provider)
            .map(|existing_provider| existing_provider.api_key.clone())
    }

    pub fn delete_ai_provider_api_key(&mut self, provider: AiProviderId) -> Result<(), sequential_storage::Error<esp_storage::FlashStorageError>> {
        let mut next_ai_providers_config = self.ai_providers_config.clone();
        let orig_num_providers = next_ai_providers_config.providers.len();
        next_ai_providers_config
            .providers
            .retain(|existing_provider| existing_provider.provider != provider);
        if next_ai_providers_config.providers.len() == orig_num_providers {
            return Ok(());
        }

        self.persist_ai_providers_config(&next_ai_providers_config)?;
        self.ai_providers_config = next_ai_providers_config;
        Ok(())
    }

    pub fn ai_provider_key_availability(&self) -> Vec<AiProviderAvailability> {
        [AiProviderId::OpenAi]
            .into_iter()
            .map(|provider| AiProviderAvailability {
                key_available: self.get_ai_provider_api_key(&provider).is_some(),
                provider,
            })
            .collect()
    }

    fn persist_api_tokens_config(
        &self,
        api_tokens_config: &ApiTokensConfig,
    ) -> Result<(), sequential_storage::Error<esp_storage::FlashStorageError>> {
        if api_tokens_config.tokens.is_empty() {
            self.framework.borrow().remove(API_TOKENS_CONFIG_KEY.to_string())?;
        } else {
            let api_tokens_store = serde_json::to_string(api_tokens_config).unwrap();
            self.framework.borrow().store(API_TOKENS_CONFIG_KEY.to_string(), api_tokens_store)?;
        }
        Ok(())
    }

    pub fn list_api_tokens(&self) -> Vec<ApiTokenMetadata> {
        self.api_tokens_config.tokens.iter().map(ApiTokenMetadata::from).collect()
    }

    pub fn create_api_token(&mut self, name: String, created_at: i32) -> Result<GeneratedApiToken, String> {
        let name = name.trim().to_string();
        if name.is_empty() {
            return Err("API token name is required".to_string());
        }
        if name.chars().count() > API_TOKEN_NAME_MAX_LEN {
            return Err(format!("API token name must be {API_TOKEN_NAME_MAX_LEN} characters or less"));
        }

        for _ in 0..8 {
            let id = random_base64url::<API_TOKEN_ID_BYTES>()?;
            if self.api_tokens_config.tokens.iter().any(|token| token.id == id) {
                continue;
            }

            let secret = random_base64url::<API_TOKEN_SECRET_BYTES>()?;
            let token = format!("{API_TOKEN_PREFIX}.{id}.{secret}");
            let record = ApiTokenRecord {
                id,
                name: name.clone(),
                token_hash: sha256_hex(token.as_bytes()),
                created_at,
            };
            let metadata = ApiTokenMetadata::from(&record);

            let mut next_api_tokens_config = self.api_tokens_config.clone();
            next_api_tokens_config.tokens.push(record);
            self.persist_api_tokens_config(&next_api_tokens_config)
                .map_err(|e| format!("Failed to store API token: {e:?}"))?;
            self.api_tokens_config = next_api_tokens_config;

            return Ok(GeneratedApiToken { token, metadata });
        }

        Err("Failed to generate a unique API token ID".to_string())
    }

    pub fn delete_api_token(&mut self, id: String) -> Result<bool, String> {
        let id = id.trim();
        if id.is_empty() {
            return Ok(false);
        }

        let mut next_api_tokens_config = self.api_tokens_config.clone();
        let orig_num_tokens = next_api_tokens_config.tokens.len();
        next_api_tokens_config.tokens.retain(|token| token.id != id);
        if next_api_tokens_config.tokens.len() == orig_num_tokens {
            return Ok(false);
        }

        self.persist_api_tokens_config(&next_api_tokens_config)
            .map_err(|e| format!("Failed to delete API token: {e:?}"))?;
        self.api_tokens_config = next_api_tokens_config;
        Ok(true)
    }

    pub fn verify_api_token(&self, token: &str) -> Option<String> {
        let token = token.trim();
        let mut parts = token.split('.');
        let prefix = parts.next()?;
        let id = parts.next()?;
        let secret = parts.next()?;
        if parts.next().is_some() || prefix != API_TOKEN_PREFIX || id.is_empty() || secret.is_empty() {
            return None;
        }

        let presented_hash = sha256_hex(token.as_bytes());
        self.api_tokens_config
            .tokens
            .iter()
            .find(|stored_token| stored_token.id == id && stored_token.token_hash == presented_hash)
            .map(|stored_token| stored_token.name.clone())
    }

    fn persist_device_certificate_config(
        &self,
        device_certificate_config: &DeviceCertificateConfig,
    ) -> Result<(), sequential_storage::Error<esp_storage::FlashStorageError>> {
        if *device_certificate_config == DeviceCertificateConfig::default() {
            self.framework.borrow().remove(DEVICE_CERTIFICATE_CONFIG_KEY.to_string())?;
        } else {
            let store = serde_json::to_string(device_certificate_config).unwrap();
            self.framework.borrow().store(DEVICE_CERTIFICATE_CONFIG_KEY.to_string(), store)?;
        }
        Ok(())
    }

    fn persist_backup_config(&self, backup_config: &BackupConfig) -> Result<(), sequential_storage::Error<esp_storage::FlashStorageError>> {
        if *backup_config == BackupConfig::default() {
            self.framework.borrow().remove(BACKUP_CONFIG_KEY.to_string())?;
        } else {
            let store = serde_json::to_string(backup_config).unwrap();
            self.framework.borrow().store(BACKUP_CONFIG_KEY.to_string(), store)?;
        }
        Ok(())
    }

    fn persist_backup_status(&self, backup_status: &BackupStatus) -> Result<(), sequential_storage::Error<esp_storage::FlashStorageError>> {
        if *backup_status == BackupStatus::default() {
            self.framework.borrow().remove(BACKUP_STATUS_KEY.to_string())?;
        } else {
            let store = serde_json::to_string(backup_status).unwrap();
            self.framework.borrow().store(BACKUP_STATUS_KEY.to_string(), store)?;
        }
        Ok(())
    }

    pub fn side_slot_group_selection(&self, printer_id: &str) -> Option<&SideSlotGroupSelection> {
        self.side_slot_groups.get(printer_id)
    }

    pub fn set_side_slot_group_selection(
        &mut self,
        printer_id: String,
        selection: SideSlotGroupSelection,
    ) -> Result<(), sequential_storage::Error<esp_storage::FlashStorageError>> {
        if self.side_slot_groups.get(&printer_id) == Some(&selection) {
            return Ok(());
        }

        let mut next = self.side_slot_groups.clone();
        next.insert(printer_id, selection);
        let store = serde_json::to_string(&next).unwrap();
        self.framework.borrow().store(SIDE_SLOT_GROUPS_CONFIG_KEY.to_string(), store)?;
        self.side_slot_groups = next;
        Ok(())
    }

    pub fn set_backup_config(&mut self, backup_config: BackupConfig) -> Result<(), String> {
        if backup_config.required_interval_seconds == 0 {
            return Err("Backup interval must be greater than zero".to_string());
        }

        self.persist_backup_config(&backup_config)
            .map_err(|e| format!("Failed to store backup configuration: {e:?}"))?;
        self.backup_config = backup_config;
        Ok(())
    }

    pub fn mark_backup_completed(&mut self, date_time: i64) -> Result<(), String> {
        if date_time <= 0 {
            return Err("Backup completion date must be greater than zero".to_string());
        }

        let mut next_backup_status = self.backup_status.clone();
        next_backup_status.last_backup_date_time = Some(date_time);
        self.persist_backup_status(&next_backup_status)
            .map_err(|e| format!("Failed to store backup status: {e:?}"))?;
        self.backup_status = next_backup_status;
        Ok(())
    }

    pub fn reset_backup_status(&mut self) -> Result<(), String> {
        let next_backup_status = BackupStatus::default();
        self.persist_backup_status(&next_backup_status)
            .map_err(|e| format!("Failed to reset backup status: {e:?}"))?;
        self.backup_status = next_backup_status;
        Ok(())
    }

    pub fn api_tls_certificate_and_key(&mut self, default_cert: &'static str, default_key: &'static str) -> (&'static str, &'static str) {
        if self.device_certificate_config.enabled
            && let Some(custom) = &self.device_certificate_config.custom
        {
            let cert_chain = certificate_chain_pem(&custom.leaf_cert_pem, &custom.ca_cert_pem);
            self.active_device_certificate_hash = Some(sha256_hex(cert_chain.as_bytes()));
            return (leak_nul_terminated(&cert_chain), leak_nul_terminated(&custom.leaf_key_pem));
        }

        self.active_device_certificate_hash = None;
        (default_cert, default_key)
    }

    pub fn device_certificate_status(&self) -> DeviceCertificateStatus {
        let custom = self.device_certificate_config.custom.as_ref();
        let configured_hash = if self.device_certificate_config.enabled {
            custom.map(|custom| sha256_hex(certificate_chain_pem(&custom.leaf_cert_pem, &custom.ca_cert_pem).as_bytes()))
        } else {
            None
        };

        DeviceCertificateStatus {
            enabled: self.device_certificate_config.enabled,
            active_custom: self.active_device_certificate_hash.is_some(),
            restart_required: configured_hash != self.active_device_certificate_hash,
            custom_certificate_available: custom.is_some(),
            sans: custom.map(|custom| custom.sans.clone()).unwrap_or_default(),
            created_at: custom.map(|custom| custom.created_at),
            ca_expires_at: custom.map(|custom| custom.ca_expires_at),
            leaf_expires_at: custom.map(|custom| custom.leaf_expires_at),
        }
    }

    pub fn device_name(&self) -> Option<String> {
        self.framework.borrow().device_name.clone()
    }

    pub fn device_ip(&self) -> Option<String> {
        self.framework
            .borrow()
            .stack
            .config_v4()
            .map(|config| config.address.address().to_string())
    }

    pub fn create_device_certificate(&mut self, request: DeviceCertificateGenerationRequest) -> Result<(), String> {
        let sans = normalize_certificate_sans(request.sans)?;
        let leaf_subject = leaf_subject_from_sans(&sans);
        let generated = certgen::generate_ca_and_leaf(
            DEFAULT_CA_SUBJECT,
            &CertificateValidity {
                not_before: &request.ca_not_before,
                not_after: &request.ca_not_after,
            },
            &leaf_subject,
            &CertificateValidity {
                not_before: &request.leaf_not_before,
                not_after: &request.leaf_not_after,
            },
            &sans,
        )
        .map_err(|e| format!("Failed to create certificate: {e}"))?;

        let next_device_certificate_config = DeviceCertificateConfig {
            enabled: true,
            custom: Some(StoredDeviceCertificate {
                ca_subject: DEFAULT_CA_SUBJECT.to_string(),
                ca_key_pem: generated.ca_key_pem,
                ca_cert_pem: generated.ca_cert_pem,
                leaf_key_pem: generated.leaf_key_pem,
                leaf_cert_pem: generated.leaf_cert_pem,
                sans,
                created_at: request.created_at,
                ca_expires_at: request.ca_expires_at,
                leaf_expires_at: request.leaf_expires_at,
            }),
        };
        self.persist_device_certificate_config(&next_device_certificate_config)
            .map_err(|e| format!("Failed to store certificate: {e:?}"))?;
        self.device_certificate_config = next_device_certificate_config;
        Ok(())
    }

    pub fn update_device_certificate_leaf(&mut self, request: DeviceCertificateLeafRequest) -> Result<(), String> {
        let sans = normalize_certificate_sans(request.sans)?;
        let custom = self
            .device_certificate_config
            .custom
            .as_ref()
            .ok_or_else(|| "Create a custom certificate before updating names/IPs".to_string())?;
        let leaf_subject = leaf_subject_from_sans(&sans);
        let leaf = certgen::issue_leaf_from_existing_ca(
            &custom.ca_key_pem,
            &custom.ca_subject,
            &leaf_subject,
            &CertificateValidity {
                not_before: &request.leaf_not_before,
                not_after: &request.leaf_not_after,
            },
            &sans,
        )
        .map_err(|e| format!("Failed to update certificate: {e}"))?;

        let mut next_custom = custom.clone();
        next_custom.leaf_key_pem = leaf.leaf_key_pem;
        next_custom.leaf_cert_pem = leaf.leaf_cert_pem;
        next_custom.sans = sans;
        next_custom.created_at = request.created_at;
        next_custom.leaf_expires_at = request.leaf_expires_at;

        let next_device_certificate_config = DeviceCertificateConfig {
            enabled: true,
            custom: Some(next_custom),
        };
        self.persist_device_certificate_config(&next_device_certificate_config)
            .map_err(|e| format!("Failed to store certificate: {e:?}"))?;
        self.device_certificate_config = next_device_certificate_config;
        Ok(())
    }

    pub fn set_device_certificate_enabled(&mut self, enabled: bool) -> Result<(), String> {
        if enabled && self.device_certificate_config.custom.is_none() {
            return Err("Create a custom certificate before switching to it".to_string());
        }
        let mut next_device_certificate_config = self.device_certificate_config.clone();
        next_device_certificate_config.enabled = enabled;
        self.persist_device_certificate_config(&next_device_certificate_config)
            .map_err(|e| format!("Failed to update certificate mode: {e:?}"))?;
        self.device_certificate_config = next_device_certificate_config;
        Ok(())
    }

    pub fn delete_device_certificate(&mut self) -> Result<(), String> {
        let next_device_certificate_config = DeviceCertificateConfig::default();
        self.persist_device_certificate_config(&next_device_certificate_config)
            .map_err(|e| format!("Failed to delete certificate: {e:?}"))?;
        self.device_certificate_config = next_device_certificate_config;
        Ok(())
    }

    pub fn device_ca_cert_pem(&self, default_certificate_chain_pem: &str) -> Option<String> {
        if self.device_certificate_config.enabled
            && let Some(custom) = &self.device_certificate_config.custom
        {
            return Some(custom.ca_cert_pem.clone());
        }

        last_certificate_pem(default_certificate_chain_pem)
    }

    pub fn _set_redirect_web_to_config(&mut self) {
        self.root_redirect = "/config".to_string();
    }

    pub fn set_redirect_web_to_inventory(&mut self) {
        self.root_redirect = "/inventory".to_string();
    }

    #[allow(dead_code)]
    pub fn is_scale_available(&self) -> bool {
        self.remote_scale_available() || self.local_scale_available()
    }

    pub fn remote_scale_available(&self) -> bool {
        self.configured_scale.as_ref().map(|scale_config| scale_config.available).unwrap_or(false)
    }

    pub fn local_scale_available(&self) -> bool {
        self.configured_scale
            .as_ref()
            .map(|scale_config| scale_config.local_scale_available)
            .unwrap_or(false)
    }

    pub fn show_scale_source_selection(&self) -> bool {
        self.remote_scale_available() && self.local_scale_available()
    }

    pub fn preferred_scale_source(&self) -> ScaleSourceConfig {
        if self.show_scale_source_selection() {
            self.configured_scale
                .as_ref()
                .map(|scale_config| scale_config.preferred_scale_source.clone())
                .unwrap_or_default()
        } else if self.local_scale_available() {
            ScaleSourceConfig::Local
        } else {
            ScaleSourceConfig::Remote
        }
    }
}

#[derive(serde::Deserialize, serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct AiProviderAvailability {
    pub provider: AiProviderId,
    pub key_available: bool,
}
