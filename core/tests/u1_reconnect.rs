extern crate alloc;

// Host tests use the production accounting code with only the slot fields it
// needs. The full console binary targets the ESP32 and is checked separately.
mod app_config {
    pub const MATERIALS: &str = include_str!("../data/materials.csv");
}

#[derive(Default)]
struct FilamentInfo {
    material_type: String,
    material_subtype: String,
    brand: String,
    color_codes: Vec<String>,
}

#[derive(Default)]
enum PrinterFilament {
    #[default]
    Unknown,
    Known(FilamentInfo),
}

#[derive(Default)]
struct MaterialSlotSnapshot {
    filament: PrinterFilament,
    spool_id: Option<String>,
    consumed_since_load_g: f32,
    consumed_since_load_saved_g: f32,
    consumed_since_weight_g: f32,
    estimated_unconverted_g: f32,
}

impl MaterialSlotSnapshot {
    fn assign_spool_id(&mut self, id: String) {
        self.spool_id = Some(id);
    }

    fn clear_spool_id(&mut self) {
        self.spool_id = None;
    }
}

#[path = "../src/printer/snapmaker_usage.rs"]
#[allow(dead_code)]
mod snapmaker_usage;

use snapmaker_usage::{LoadIdentity, U1Usage, queue_debit};

#[test]
fn offline_replacement_keeps_old_debit_and_does_not_transfer_usage() {
    let mut usage = U1Usage::default();
    let mut slot = MaterialSlotSnapshot::default();
    let load = &mut usage.loads[0];
    load.assign(&mut slot, "spool-a".into(), 0.0, "PLA", "");
    load.observe(100.0, true);
    load.peak_time = Some(20.0);
    let grams = load.count(&mut slot, 10.0, Some(0.05));
    queue_debit(&mut usage.pending_g, &slot, grams);
    let original = LoadIdentity::new(&slot, Some("tag-a".into()));

    let skip = load.reset_if_replaced(&mut slot, &original, Some("tag-b"));
    assert_eq!(skip, Some("RFID changed"));
    assert_eq!(slot.spool_id, None);
    assert_eq!(load.peak_mm, None);
    assert_eq!(load.peak_time, None);

    let grams = load.assign(&mut slot, "spool-b".into(), 2.0, "PLA", "");
    queue_debit(&mut usage.pending_g, &slot, grams);
    let current = LoadIdentity::new(&slot, Some("tag-b".into()));
    assert!(!original.same_load(&current));
    assert_eq!(load.observe(150.0, true), 0.0);
    assert_eq!(slot.consumed_since_load_g, 0.0);
    assert_eq!(slot.consumed_since_weight_g, 2.0);
    assert_eq!(usage.pending_g.get("spool-a"), Some(&0.5));
    assert!(!usage.pending_g.contains_key("spool-b"));
}

#[test]
fn same_tag_retains_the_usage_anchor() {
    let mut usage = U1Usage::default();
    let mut slot = MaterialSlotSnapshot::default();
    let load = &mut usage.loads[0];
    load.assign(&mut slot, "spool-a".into(), 0.0, "PLA", "");
    load.observe(100.0, true);
    load.peak_time = Some(20.0);
    let original = LoadIdentity::new(&slot, Some("tag-a".into()));

    assert_eq!(load.reset_if_replaced(&mut slot, &original, Some("tag-a")), None);
    assert_eq!(load.peak_mm, Some(100.0));
    assert_eq!(load.peak_time, Some(20.0));
    assert!(original.same_load(&LoadIdentity::new(&slot, Some("tag-a".into()))));
}

#[test]
fn changed_material_without_an_identity_resets_the_old_load() {
    let mut usage = U1Usage::default();
    let load = &mut usage.loads[0];
    let mut slot = MaterialSlotSnapshot {
        filament: PrinterFilament::Known(FilamentInfo { material_type: "PLA".into(), ..Default::default() }),
        ..Default::default()
    };
    load.observe(100.0, true);
    let original = LoadIdentity::new(&slot, None);
    slot.filament = PrinterFilament::Known(FilamentInfo { material_type: "PETG".into(), ..Default::default() });

    assert_eq!(load.reset_if_replaced(&mut slot, &original, None), Some("unidentified load settings changed"));
    assert_eq!(load.peak_mm, None);
}
