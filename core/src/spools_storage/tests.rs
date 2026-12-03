use super::*;

fn rack([num_bays, num_shelves, num_positions, num_containers]: Slot, container_capacity: i32) -> RackConfig {
    RackConfig {
        name: "Rack".into(),
        num_bays,
        num_shelves,
        num_positions,
        num_containers,
        container_capacity,
        bay_numbering_order: BayNumOrder::LeftToRight,
        shelf_numbering_order: ShelfNumOrder::TopDown,
        position_numbering_order: PosNumOrder::LeftToRight,
        container_numbering_order: ContainerNumOrder::Unordered,
        overrides: Vec::new(),
    }
}

fn storage(rack: RackConfig) -> StorageConfig {
    StorageConfig {
        rack_config: [("1".into(), rack)].into_iter().collect(),
    }
}

fn find(usage: &StorageOccupancy, config: &StorageConfig) -> Option<String> {
    usage.find(config, None, &HashSet::new()).map(ManagedLocation::encode)
}

fn free(usage: &StorageOccupancy, config: &StorageConfig, location: &str) -> bool {
    usage.is_free(config, ManagedLocation::parse(location).unwrap())
}

#[test]
fn old_rack_configs_default_to_one_spool_per_container() {
    let json = r#"{
        "name": "Rack", "num_bays": 0, "num_shelves": 1, "num_positions": 2,
        "num_containers": 1, "bay_numbering_order": "LeftToRight",
        "shelf_numbering_order": "TopDown", "position_numbering_order": "LeftToRight",
        "container_numbering_order": "Unordered"
    }"#;
    let rack: RackConfig = serde_json::from_str(json).unwrap();
    assert_eq!(rack.container_capacity, 0);
    let config = storage(rack);
    let mut usage = StorageOccupancy::default();
    assert_eq!(find(&usage, &config).as_deref(), Some("#R:1/S:1/P:1/C:1"));
    usage.add(&config, "#R:1/S:1/P:1/C:1", "", 1);
    assert_eq!(find(&usage, &config).as_deref(), Some("#R:1/S:1/P:2/C:1"));
    let rack: RackConfig = serde_json::from_str(&json.replace('{', r#"{"container_capacity": 3,"#)).unwrap();
    assert_eq!(rack.container_capacity, 3);
    assert_eq!(find(&usage, &storage(rack)).as_deref(), Some("#R:1/S:1/P:1/C:1"));
}

#[test]
fn zero_override_count_omits_a_level_without_overriding_capacity() {
    let value = serde_json::json!({
        "level": "Shelf",
        "at": { "shelf": 4 },
        "num_positions": 0,
        "num_containers": 0
    });
    let rule: LayoutOverride = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(serde_json::to_value(rule).unwrap(), value);
    assert!(serde_json::from_str::<LayoutOverride>(r#"{"level":"Shelf","at":{"shelf":4},"container_capacity":0}"#).is_err());
    assert!(serde_json::from_str::<LayoutOverride>(r#"{"level":"Shelf","at":{"shelf":4},"num_positions":-1}"#).is_err());
}

#[test]
fn eligibility_needs_an_exact_numbered_position_or_container() {
    let usage = StorageOccupancy::default();
    assert_eq!(find(&usage, &storage(rack([0, 0, 0, 0], 0))), None);
    assert_eq!(find(&usage, &storage(rack([0, 5, 0, 0], 0))), None);
    assert_eq!(find(&usage, &storage(rack([-1, 5, 2, 0], 0))), None);
    assert_eq!(find(&usage, &storage(rack([0, 0, 0, 3], -1))), None);
    assert_eq!(find(&usage, &storage(rack([0, 0, 0, 3], 0))).as_deref(), Some("#R:1/C:1"));
    assert_eq!(find(&usage, &storage(rack([0, 0, 0, 3], 1))).as_deref(), Some("#R:1/C:1"));
    assert_eq!(find(&usage, &storage(rack([0, 0, 2, 0], 0))).as_deref(), Some("#R:1/P:1"));
}

#[test]
fn shelves_are_suggested_from_the_center_out() {
    for (count, expected) in [(5, &[3, 4, 2, 5, 1][..]), (6, &[4, 3, 5, 2, 6, 1][..])] {
        let config = storage(rack([0, count, 1, 0], 0));
        let usage = StorageOccupancy::default();
        let mut excluded = HashSet::new();
        for (rank, shelf) in expected.iter().enumerate() {
            let spot = usage.find(&config, None, &excluded).unwrap();
            assert_eq!(spot.encode(), format!("#R:1/S:{shelf}/P:1"));
            assert_eq!(shelf_rank(*shelf, count), rank as u32);
            excluded.insert(spot);
        }
        assert_eq!(usage.find(&config, None, &excluded), None);
    }
}

#[test]
fn capacity_counts_actual_and_reserved_but_deduplicates_the_same_place() {
    let config = storage(rack([1, 0, 1, 2], 3));
    let mut usage = StorageOccupancy::default();
    // Omitted singleton and explicit 1 refer to the same physical location.
    usage.add(&config, "#R:1/C:1", "#R:1/B:1/P:1/C:1", 2);
    assert!(free(&usage, &config, "#R:1/B:1/P:1/C:1"));
    usage.add(&config, "#R:1/B:1/P:1/C:1", "#R:1/B:1/P:1/C:2", 1);
    assert!(!free(&usage, &config, "#R:1/B:1/P:1/C:1"));
    assert!(free(&usage, &config, "#R:1/B:1/P:1/C:2"));
    usage.add(&config, "", "#R:1/B:1/P:1/C:2", 2);
    assert_eq!(find(&usage, &config), None);
}

#[test]
fn broad_assignments_do_not_reserve_space_while_position_only_assignments_do() {
    let config = storage(rack([0, 1, 1, 2], 2));
    let mut usage = StorageOccupancy::default();
    usage.add(&config, "", "#R:1/S:1", 10);
    usage.add(&config, "#R:1/S:1/P:1/C:1", "", 2);
    usage.add(&config, "", "#R:1/S:1/P:1", 1);
    assert_eq!(find(&usage, &config).as_deref(), Some("#R:1/S:1/P:1/C:2"));
    usage.add(&config, "", "#R:1/S:1/P:1", 1);
    assert_eq!(find(&usage, &config), None);
}

#[test]
fn own_exact_reservation_is_reused_only_at_its_own_spot() {
    let config = storage(rack([0, 0, 1, 2], 1));
    let mut usage = StorageOccupancy::default();
    usage.add(&config, "", "#R:1/P:1", 1);
    usage.reserve_staged_assignment(&config, "#R:1/P:1/C:1");
    assert!(free(&usage, &config, "#R:1/P:1/C:1"));
    assert!(!free(&usage, &config, "#R:1/P:1/C:2"));
    usage.add(&config, "#R:1/P:1/C:1", "", 1);
    assert!(!free(&usage, &config, "#R:1/P:1/C:1"));
}

#[test]
fn ambiguity_is_a_fallback_not_a_block() {
    let config = storage(rack([0, 3, 2, 0], 0));
    let mut usage = StorageOccupancy::default();
    usage.add(&config, "#R:1/S:2", "", 1);
    assert_eq!(find(&usage, &config).as_deref(), Some("#R:1/S:3/P:1"));
    for shelf in [1, 3] {
        for position in [1, 2] {
            usage.add(&config, &format!("#R:1/S:{shelf}/P:{position}"), "", 1);
        }
    }
    assert_eq!(find(&usage, &config).as_deref(), Some("#R:1/S:2/P:1"));
}

#[test]
fn center_shelf_beats_packing_and_packing_breaks_ties_within_a_shelf() {
    let config = storage(rack([0, 3, 2, 1], 2));
    let mut usage = StorageOccupancy::default();
    usage.add(&config, "#R:1/S:3/P:2/C:1", "", 1);
    assert_eq!(find(&usage, &config).as_deref(), Some("#R:1/S:2/P:1/C:1"));
    usage.add(&config, "#R:1/S:2/P:2/C:1", "", 1);
    assert_eq!(find(&usage, &config).as_deref(), Some("#R:1/S:2/P:2/C:1"));
}

#[test]
fn alternatives_keep_scope_and_ignore_all_previous_suggestions() {
    let mut config = storage(rack([0, 0, 2, 0], 0));
    config.rack_config.insert("8".into(), rack([0, 0, 2, 0], 0));
    let usage = StorageOccupancy::default();
    let mut excluded = HashSet::new();
    for expected in ["#R:1/P:1", "#R:1/P:2"] {
        let spot = usage.find(&config, Some(1), &excluded).unwrap();
        assert_eq!(spot.encode(), expected);
        excluded.insert(spot);
    }
    assert_eq!(usage.find(&config, Some(1), &excluded), None);
    assert_eq!(usage.find(&config, None, &excluded).unwrap().encode(), "#R:8/P:1");
}
