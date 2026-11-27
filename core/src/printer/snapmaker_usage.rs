use alloc::{collections::BTreeMap, string::String};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{MaterialSlotSnapshot, PrinterFilament};
use crate::app_config::MATERIALS;

pub(super) const EXTRUDERS: [&str; 4] = ["extruder", "extruder1", "extruder2", "extruder3"];
const GRAMS_PER_MM_PER_DENSITY: f32 = core::f32::consts::PI * 1.75 * 1.75 / 4000.0;
const PLA_GRAMS_PER_MM: f32 = 1.24 * GRAMS_PER_MM_PER_DENSITY;

#[derive(Clone, Copy, Deserialize, Serialize)]
pub(super) struct U1Session {
    pub boot: f64,
    pub pid: u64,
    pub clock_offset: f64,
    pub eventtime: f64,
}

impl U1Session {
    pub fn discontinuity(self, next: Self) -> Option<&'static str> {
        if (self.boot - next.boot).abs() > 10.0 {
            Some("printer boot changed")
        } else if self.pid != next.pid {
            Some("Klipper PID changed")
        } else if next.eventtime < self.eventtime {
            Some("printer timestamp went backward")
        } else if (self.clock_offset - next.clock_offset).abs() > 1.0 {
            Some("motion clock offset changed")
        } else {
            None
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct LoadIdentity {
    tag: Option<String>,
    spool: Option<String>,
    material: Option<(String, String, String, alloc::vec::Vec<String>)>,
}

impl LoadIdentity {
    pub fn new(slot: &MaterialSlotSnapshot, tag: Option<String>) -> Self {
        let material = match &slot.filament {
            PrinterFilament::Known(f) => Some((f.material_type.clone(), f.material_subtype.clone(), f.brand.clone(), f.color_codes.clone())),
            _ => None,
        };
        Self { tag, spool: slot.spool_id.clone(), material }
    }

    // A fresh conflicting tag overrides a retained assignment. A matching tag
    // can identify a previously unassigned load that has now been assigned.
    pub fn same_load(&self, next: &Self) -> bool {
        if let (Some(a), Some(b)) = (&self.tag, &next.tag) {
            return a == b;
        }
        if self.spool.is_some() || next.spool.is_some() {
            return self.spool == next.spool;
        }
        self.tag.is_none() && next.tag.is_none() && self.material.is_some() && self.material == next.material
    }

    pub fn identifies_spool(&self, spool_id: &str, tag: Option<&str>) -> bool {
        if let Some((old, new)) = self.tag.as_deref().zip(tag) {
            old == new
        } else {
            self.spool.as_deref() == Some(spool_id)
        }
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct PrintConversion {
    filename: String,
    start: f64,
    time_not_printing: f64,
    profile: usize,
    rate: f32,
}

impl PrintConversion {
    pub fn new(status: &Value, head: usize, eventtime: f64) -> Option<Self> {
        let (filename, start, time_not_printing) = print_timing(status, eventtime)?;
        let (profile, rate) = print_profile(status, head)?;
        Some(Self { filename: filename.into(), start, time_not_printing, profile, rate })
    }

    pub fn rate_for_gap(&self, status: &Value, head: usize, eventtime: f64) -> Option<f32> {
        let (filename, start, time_not_printing) = print_timing(status, eventtime)?;
        let map = status.pointer("/print_task_config/extruder_map_table")?.as_array()?;
        (filename == self.filename && (start - self.start).abs() <= 1.0
            && (time_not_printing - self.time_not_printing).abs() <= 1.0
            && map.get(self.profile)?.as_u64() == Some(head as u64)
            && print_profile(status, head) == Some((self.profile, self.rate)))
            .then_some(self.rate)
    }
}

fn print_timing(status: &Value, eventtime: f64) -> Option<(&str, f64, f64)> {
    let stats = status.get("print_stats")?;
    if stats.get("state")?.as_str()? != "printing" {
        return None;
    }
    let total = stats.get("total_duration")?.as_f64()?;
    let printing = stats.get("print_duration")?.as_f64()?;
    (printing > 0.0 && total >= printing)
        .then_some((stats.get("filename")?.as_str()?, eventtime - total, total - printing))
}

#[derive(Default, Deserialize, Serialize)]
pub(super) struct U1LoadUsage {
    pub peak_mm: Option<f64>,
    #[serde(default)]
    pub peak_time: Option<f64>,
    #[serde(default)]
    pub identity: Option<LoadIdentity>,
    #[serde(default)]
    pub print_conversion: Option<PrintConversion>,
    spool_rate: Option<f32>,
    unassigned_g: f32,
    unconverted_mm: f32,
    #[cfg(feature = "u1_consumption_logs")]
    #[serde(skip)]
    pub last_conversion: Option<(&'static str, f32)>,
}

impl U1LoadUsage {
    pub fn reset_if_replaced(
        &mut self, slot: &mut MaterialSlotSnapshot, original: &LoadIdentity, tag: Option<&str>,
    ) -> Option<&'static str> {
        let reason = if original.tag.as_deref().zip(tag).is_some_and(|(a, b)| a != b) {
            "RFID changed"
        } else if original.spool.is_none() && slot.spool_id.is_none() && original.tag.is_none() && tag.is_none()
            && matches!((&original.material, &slot.filament), (Some((material, subtype, brand, colors)), PrinterFilament::Known(current)) if
                material != &current.material_type || subtype != &current.material_subtype || brand != &current.brand || colors != &current.color_codes)
        {
            "unidentified load settings changed"
        } else {
            return None;
        };
        self.clear(slot);
        Some(reason)
    }

    pub fn observe(&mut self, e: f64, has_filament: bool) -> f32 {
        let old = self.peak_mm;
        if old.is_none_or(|value| e > value) {
            self.peak_mm = Some(e);
        }
        if !has_filament {
            return 0.0;
        }
        old.map_or(0.0, |value| (e - value).max(0.0) as f32)
    }

    pub fn count(&mut self, slot: &mut MaterialSlotSnapshot, mm: f32, print_rate: Option<f32>) -> f32 {
        let material_rate = self.spool_rate.or_else(|| slot_material_rate(slot));
        let mut grams = self.resolve_estimate(slot);
        #[cfg(feature = "u1_consumption_logs")]
        if mm > 0.0 {
            self.last_conversion = Some(if let Some(rate) = print_rate {
                ("Orca", rate)
            } else if let Some(rate) = material_rate {
                ("material table", rate)
            } else {
                ("PLA estimate", PLA_GRAMS_PER_MM)
            });
        }
        match print_rate.or(material_rate) {
            Some(rate) => {
                let converted = mm * rate;
                slot.consumed_since_load_g += converted;
                grams += converted;
            }
            None => {
                self.unconverted_mm += mm;
                let estimate = self.unconverted_mm * PLA_GRAMS_PER_MM;
                slot.consumed_since_load_g += estimate - slot.estimated_unconverted_g;
                slot.estimated_unconverted_g = estimate;
            }
        }
        if slot.spool_id.is_some() {
            slot.consumed_since_weight_g += grams;
            grams
        } else {
            self.unassigned_g += grams;
            0.0
        }
    }

    fn resolve_estimate(&mut self, slot: &mut MaterialSlotSnapshot) -> f32 {
        let Some(rate) = self.spool_rate.or_else(|| slot_material_rate(slot)) else { return 0.0 };
        let grams = core::mem::take(&mut self.unconverted_mm) * rate;
        slot.consumed_since_load_g += grams - core::mem::take(&mut slot.estimated_unconverted_g);
        grams
    }

    pub fn assign(&mut self, slot: &mut MaterialSlotSnapshot, id: String, weight_g: f32, material: &str, subtype: &str) -> f32 {
        if slot.spool_id.as_deref() == Some(id.as_str()) {
            self.spool_rate = material_rate(material, subtype);
            return self.count(slot, 0.0, None);
        }
        if slot.spool_id.is_some() {
            // The old spool's confirmed debits already belong to it. Don't transfer the old load.
            self.clear(slot);
        }
        self.spool_rate = material_rate(material, subtype);
        slot.assign_spool_id(id);
        if let Some(identity) = &mut self.identity {
            identity.spool = slot.spool_id.clone();
        }
        let grams = core::mem::take(&mut self.unassigned_g) + self.resolve_estimate(slot);
        slot.consumed_since_weight_g = weight_g + grams;
        grams
    }

    pub fn unassign(&mut self, slot: &mut MaterialSlotSnapshot) {
        if slot.spool_id.is_some() {
            // Keep the displayed load total, but don't transfer already-attributed grams later.
            self.spool_rate = None;
            slot.clear_spool_id();
            if let Some(identity) = &mut self.identity {
                identity.spool = None;
            }
            slot.consumed_since_weight_g = 0.0;
        }
    }

    pub fn clear(&mut self, slot: &mut MaterialSlotSnapshot) {
        *self = Self::default();
        slot.clear_spool_id();
        slot.consumed_since_load_g = 0.0;
        slot.consumed_since_load_saved_g = 0.0;
        slot.consumed_since_weight_g = 0.0;
        slot.estimated_unconverted_g = 0.0;
    }
}

#[derive(Default, Deserialize, Serialize)]
pub(super) struct U1Usage {
    pub loads: [U1LoadUsage; 4],
    #[serde(default)]
    pub session: Option<U1Session>,
    // Keep confirmed debits even after a slot is cleared or reassigned.
    pub pending_g: BTreeMap<String, f32>,
}

pub(super) fn queue_debit(pending: &mut BTreeMap<String, f32>, slot: &MaterialSlotSnapshot, grams: f32) {
    if grams > 0.0 && let Some(spool_id) = slot.spool_id.as_ref() {
        if let Some(queued) = pending.get_mut(spool_id) {
            *queued += grams;
        } else {
            pending.insert(spool_id.clone(), grams);
        }
    }
}

fn density_rate(material: &str) -> Option<f32> {
    if material.trim().is_empty() {
        return None;
    }
    MATERIALS.lines().skip(1).find_map(|line| {
        let mut cols = line.split(',');
        if !cols.next()?.eq_ignore_ascii_case(material.trim()) {
            return None;
        }
        let density: f32 = cols.nth(3)?.trim().parse().ok()?;
        (density.is_finite() && density > 0.0).then_some(density * GRAMS_PER_MM_PER_DENSITY)
    })
}

fn material_rate(material: &str, subtype: &str) -> Option<f32> {
    density_rate(subtype).or_else(|| density_rate(material))
}

fn slot_material_rate(slot: &MaterialSlotSnapshot) -> Option<f32> {
    if let PrinterFilament::Known(info) = &slot.filament {
        material_rate(&info.material_type, &info.material_subtype)
    } else {
        None
    }
}

pub(super) fn print_rate(status: &Value, head: usize) -> Option<f32> {
    print_profile(status, head).map(|(_, rate)| rate)
}

fn print_profile(status: &Value, head: usize) -> Option<(usize, f32)> {
    if !matches!(status.pointer("/print_stats/state").and_then(Value::as_str), Some("printing" | "paused")) {
        return None;
    }
    let meta = status.get("u1_print_metadata")?;
    if meta.get("filename")?.as_str()? != status.pointer("/print_stats/filename")?.as_str()? {
        return None;
    }
    let weights = meta.get("filament_weight")?.as_array()?;
    let lengths = meta.get("filament_used_mm")?.as_array()?;
    let map = status.pointer("/print_task_config/extruder_map_table")?.as_array()?;
    if weights.len() != lengths.len() || map.len() < weights.len() {
        return None;
    }
    let mut rate = None;
    for (index, (weight, length)) in weights.iter().zip(lengths).enumerate() {
        if map[index].as_u64() != Some(head as u64) {
            continue;
        }
        let (weight, length) = (weight.as_f64()?, length.as_f64()?);
        if weight == 0.0 && length == 0.0 {
            continue; // U1 mapping can contain unused logical entries pointing at this head.
        }
        let value = (weight / length) as f32;
        if weight <= 0.0 || length <= 0.0 || !value.is_finite() || value <= 0.0 || rate.is_some() {
            return None;
        }
        rate = Some((index, value));
    }
    rate
}
