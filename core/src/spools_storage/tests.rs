use super::*;

fn rack([num_bays, num_shelves, num_positions, num_containers]: [i32; 4], container_capacity: i32) -> RackConfig {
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

fn find(usage: &StorageOccupancy) -> Option<String> {
    usage.find(None, &HashSet::new()).map(ManagedLocation::encode)
}

fn free(usage: &StorageOccupancy, location: &str) -> bool {
    usage.is_free(ManagedLocation::parse(location).unwrap())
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
    let mut usage = StorageOccupancy::new(&config);
    assert_eq!(find(&usage).as_deref(), Some("#R:1/S:1/P:1/C:1"));
    usage.add("#R:1/S:1/P:1/C:1", "", 1);
    assert_eq!(find(&usage).as_deref(), Some("#R:1/S:1/P:2/C:1"));
    let rack: RackConfig = serde_json::from_str(&json.replace('{', r#"{"container_capacity": 3,"#)).unwrap();
    assert_eq!(rack.container_capacity, 3);
    let mut usage = StorageOccupancy::new(&storage(rack));
    usage.add("#R:1/S:1/P:1/C:1", "", 1);
    assert_eq!(find(&usage).as_deref(), Some("#R:1/S:1/P:1/C:1"));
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
    let first = |dimensions, capacity| find(&StorageOccupancy::new(&storage(rack(dimensions, capacity))));
    assert_eq!(first([0, 0, 0, 0], 0), None);
    assert_eq!(first([0, 5, 0, 0], 0), None);
    assert_eq!(first([-1, 5, 2, 0], 0), None);
    assert_eq!(first([0, 0, 0, 3], -1), None);
    assert_eq!(first([0, 0, 0, 3], 0).as_deref(), Some("#R:1/C:1"));
    assert_eq!(first([0, 0, 0, 3], 1).as_deref(), Some("#R:1/C:1"));
    assert_eq!(first([0, 0, 2, 0], 0).as_deref(), Some("#R:1/P:1"));
}

#[test]
fn shelves_are_suggested_from_the_center_out() {
    for (count, expected) in [(5, &[3, 4, 2, 5, 1][..]), (6, &[4, 3, 5, 2, 6, 1][..])] {
        let config = storage(rack([0, count, 1, 0], 0));
        let usage = StorageOccupancy::new(&config);
        let mut excluded = HashSet::new();
        for (rank, shelf) in expected.iter().enumerate() {
            let spot = usage.find(None, &excluded).unwrap();
            assert_eq!(spot.encode(), format!("#R:1/S:{shelf}/P:1"));
            assert_eq!(shelf_rank(*shelf, count as u32), rank as u32);
            excluded.insert(spot);
        }
        assert_eq!(usage.find(None, &excluded), None);
    }
}

#[test]
fn capacity_counts_actual_and_reserved_but_deduplicates_the_same_place() {
    let config = storage(rack([1, 0, 1, 2], 3));
    let mut usage = StorageOccupancy::new(&config);
    // Omitted singleton and explicit 1 refer to the same physical location.
    usage.add("#R:1/C:1", "#R:1/B:1/P:1/C:1", 2);
    assert!(free(&usage, "#R:1/B:1/P:1/C:1"));
    usage.add("#R:1/B:1/P:1/C:1", "#R:1/B:1/P:1/C:2", 1);
    assert!(!free(&usage, "#R:1/B:1/P:1/C:1"));
    assert!(free(&usage, "#R:1/B:1/P:1/C:2"));
    usage.add("", "#R:1/B:1/P:1/C:2", 2);
    assert_eq!(find(&usage), None);
}

#[test]
fn broad_assignments_do_not_reserve_space_while_position_only_assignments_do() {
    let config = storage(rack([0, 1, 1, 2], 2));
    let mut usage = StorageOccupancy::new(&config);
    usage.add("", "#R:1/S:1", 10);
    usage.add("#R:1/S:1/P:1/C:1", "", 2);
    usage.add("", "#R:1/S:1/P:1", 1);
    assert_eq!(find(&usage).as_deref(), Some("#R:1/S:1/P:1/C:2"));
    usage.add("", "#R:1/S:1/P:1", 1);
    assert_eq!(find(&usage), None);
}

#[test]
fn own_exact_reservation_is_reused_only_at_its_own_spot() {
    let config = storage(rack([0, 0, 1, 2], 1));
    let mut usage = StorageOccupancy::new(&config);
    usage.add("", "#R:1/P:1", 1);
    usage.reserve_staged_assignment("#R:1/P:1/C:1");
    assert!(free(&usage, "#R:1/P:1/C:1"));
    assert!(!free(&usage, "#R:1/P:1/C:2"));
    usage.add("#R:1/P:1/C:1", "", 1);
    assert!(!free(&usage, "#R:1/P:1/C:1"));
}

#[test]
fn ambiguity_is_a_fallback_not_a_block() {
    let config = storage(rack([0, 3, 2, 0], 0));
    let mut usage = StorageOccupancy::new(&config);
    usage.add("#R:1/S:2", "", 1);
    assert_eq!(find(&usage).as_deref(), Some("#R:1/S:3/P:1"));
    for shelf in [1, 3] {
        for position in [1, 2] {
            usage.add(&format!("#R:1/S:{shelf}/P:{position}"), "", 1);
        }
    }
    assert_eq!(find(&usage).as_deref(), Some("#R:1/S:2/P:1"));
}

#[test]
fn center_shelf_beats_packing_and_packing_breaks_ties_within_a_shelf() {
    let config = storage(rack([0, 3, 2, 1], 2));
    let mut usage = StorageOccupancy::new(&config);
    usage.add("#R:1/S:3/P:2/C:1", "", 1);
    assert_eq!(find(&usage).as_deref(), Some("#R:1/S:2/P:1/C:1"));
    usage.add("#R:1/S:2/P:2/C:1", "", 1);
    assert_eq!(find(&usage).as_deref(), Some("#R:1/S:2/P:2/C:1"));
}

#[test]
fn alternatives_keep_scope_and_ignore_all_previous_suggestions() {
    let mut config = storage(rack([0, 0, 2, 0], 0));
    config.rack_config.insert("8".into(), rack([0, 0, 2, 0], 0));
    let usage = StorageOccupancy::new(&config);
    let mut excluded = HashSet::new();
    for expected in ["#R:1/P:1", "#R:1/P:2"] {
        let spot = usage.find(Some(1), &excluded).unwrap();
        assert_eq!(spot.encode(), expected);
        excluded.insert(spot);
    }
    assert_eq!(usage.find(Some(1), &excluded), None);
    assert_eq!(usage.find(None, &excluded).unwrap().encode(), "#R:8/P:1");
}

#[test]
fn irregular_placement_uses_branch_counts_actual_capacity_and_unavailability() {
    let mut rack = rack([0, 1, 3, 3], 2);
    rack.overrides = serde_json::from_str(
        r#"[
        {"level":"Shelf","at":{"shelf":1},"num_positions":2},
        {"level":"Container","at":{"shelf":1,"position":1,"container":1},"unavailable":true},
        {"level":"Container","at":{"shelf":1,"position":1,"container":2},"container_capacity":1},
        {"level":"Container","at":{"shelf":1,"position":1,"container":3},"container_capacity":4},
        {"level":"Position","at":{"shelf":1,"position":2},"num_containers":0}
    ]"#,
    )
    .unwrap();
    let config = storage(rack);
    let mut use_ = StorageOccupancy::new(&config);
    assert_eq!(find(&use_).as_deref(), Some("#R:1/S:1/P:1/C:2"));
    assert!(!free(&use_, "#R:1/S:1/P:1/C:1"));
    assert!(!free(&use_, "#R:1/S:1/P:3/C:1"));
    use_.add("#R:1/S:1/P:1/C:2", "", 1);
    use_.add("#R:1/S:1/P:1/C:3", "", 3);
    assert_eq!(find(&use_).as_deref(), Some("#R:1/S:1/P:1/C:3"));
    use_.add("", "#R:1/S:1/P:1", 1); // The usable containers have capacity 1 + 4, not 3 * 2.
    assert_eq!(find(&use_).as_deref(), Some("#R:1/S:1/P:2"));
    use_.add("#R:1/S:1/P:2", "", 1);
    assert_eq!(find(&use_), None);
}

#[test]
fn picker_keeps_the_only_usable_number_and_distinguishes_omitted_from_blocked() {
    let mut rack = rack([0, 3, 1, 1], 2);
    rack.overrides = serde_json::from_str(
        r#"[
        {"level":"Shelf","at":{"shelf":1},"unavailable":true},
        {"level":"Shelf","at":{"shelf":2},"unavailable":true},
        {"level":"Position","at":{"shelf":3,"position":1},"unavailable":true}
    ]"#,
    )
    .unwrap();
    assert_eq!(rack.picker_range([0; 4], 0), (0, 0, 0));
    assert_eq!(rack.picker_range([0; 4], 1), (3, 1, 3));
    assert_eq!(rack.picker_range([0, 3, 0, 0], 2), (1, 0, 0));
    assert!(!rack.picker_destination([0, 3, 0, 0]));
    assert!(!rack.picker_path_exists([0, 3, 1, 0]));
    let config = storage(rack);
    assert!(!config.allows_assigned_destination("#R:1/S:2"));
    assert!(!config.allows_assigned_destination("#R:1/S:3/P:1"));
    assert!(!config.allows_assigned_destination("#R:2"));
    assert!(config.allows_assigned_destination("Dry box"));
    assert_eq!(find(&StorageOccupancy::new(&config)), None);
}

#[test]
fn placement_keeps_branch_omissions_and_partial_addresses_distinct() {
    let mut rack = rack([2, 1, 1, 1], 2);
    rack.overrides = serde_json::from_str(
        r#"[
        {"level":"Bay","at":{"bay":1},"num_shelves":0,"num_positions":0},
        {"level":"Container","at":{"bay":1,"container":1},"container_capacity":1},
        {"level":"Position","at":{"bay":2,"shelf":1,"position":1},"num_containers":0}
    ]"#,
    )
    .unwrap();
    let mut usage = StorageOccupancy::new(&storage(rack));
    usage.add("#R:1/B:1", "", 1);
    assert_eq!(find(&usage).as_deref(), Some("#R:1/B:2/S:1/P:1"));
    usage.add("#R:1/B:2/S:1/P:1", "", 1);
    assert_eq!(find(&usage).as_deref(), Some("#R:1/B:1/C:1"));
    usage.add("#R:1/B:1/C:1", "", 1);
    assert_eq!(find(&usage), None);
}

#[test]
fn find_free_spot_skips_excluded_branches_and_leaves_them_selectable() {
    let mut rack = rack([0, 2, 2, 1], 3);
    rack.overrides = serde_json::from_str(
        r#"[
        {"level":"Shelf","at":{"shelf":2},"exclude_from_find_free_spot":true},
        {"level":"Position","at":{"shelf":2,"position":1},"container_capacity":2},
        {"level":"Position","at":{"shelf":1,"position":1},"exclude_from_find_free_spot":true}
    ]"#,
    )
    .unwrap();
    let config = storage(rack);
    assert!(config.allows_assigned_destination("#R:1/S:2/P:1/C:1"));
    let rack = config.rack(1).unwrap();
    assert_eq!(rack.picker_range([0; 4], 1), (2, 2, 0));
    assert!(rack.picker_destination([0, 1, 1, 1]));

    let mut usage = StorageOccupancy::new(&config);
    usage.add("#R:1/S:2/P:1/C:1", "", 1); // A partly filled excluded container must not win.
    usage.reserve_staged_assignment("#R:1/S:1/P:1/C:1");
    assert!(!free(&usage, "#R:1/S:2/P:1/C:1"));
    assert!(!free(&usage, "#R:1/S:1/P:1/C:1"));
    let suggested = usage.find(Some(1), &HashSet::new()).unwrap();
    assert_eq!(suggested.encode(), "#R:1/S:1/P:2/C:1");
    assert!(usage.find(Some(1), &HashSet::from([suggested])).is_none());
}

#[test]
fn excluded_containers_do_not_add_or_consume_capacity_for_suggestions() {
    let mut rack = rack([0, 0, 1, 2], 2);
    rack.overrides = serde_json::from_str(
        r#"[
        {"level":"Container","at":{"position":1,"container":1},"exclude_from_find_free_spot":true}
    ]"#,
    )
    .unwrap();
    let config = storage(rack);
    let mut usage = StorageOccupancy::new(&config);
    usage.add("#R:1/P:1/C:1", "", 2);
    usage.add("", "#R:1/P:1", 1);
    assert_eq!(find(&usage).as_deref(), Some("#R:1/P:1/C:2"));
    usage.add("", "#R:1/P:1", 1);
    assert_eq!(find(&usage), None);
}
