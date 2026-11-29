use std::cell::Cell;

fn n(byte: u8) -> NeighborhoodId {
    NeighborhoodId([byte; 32])
}

fn scopes(
    rows: &[(String, Vec<NeighborhoodId>)],
) -> BTreeMap<String, BTreeMap<NeighborhoodId, Held>> {
    rows.iter()
        .map(|(key, ns)| (key.clone(), ns.iter().map(|n| (*n, ())).collect()))
        .collect()
}

#[test]
fn queued_neighborhoods_share_one_scope_scan() {
    let rows: Vec<_> = (0..256u16)
        .map(|i| (format!("{i:064x}"), vec![n((i % 32) as u8)]))
        .collect();
    let table = scopes(&rows);
    let visits = Cell::new(0);
    let queued = (0..32).map(n).collect();
    let keeps = run_keeps(queued, &table, &visits);
    assert_eq!(keeps.len(), 32);
    assert!(keeps.values().all(|ids| ids.len() == 8));
    println!(
        "scope row visits: {} for {} rows and 32 queued neighborhoods",
        visits.get(),
        table.len()
    );
    assert_eq!(
        visits.get(),
        table.len(),
        "queued neighborhoods must share one scope scan"
    );
}

#[test]
fn keep_sets_preserve_empty_shared_invalid_blob_and_unqueued_scopes() {
    let shared = "ab".repeat(32);
    let own = "CD".repeat(32);
    let table = scopes(&[
        (shared, vec![n(1), n(2), n(9)]),
        (own, vec![n(2)]),
        ("ef".repeat(32), vec![n(9)]),
        ("blob:0123".into(), vec![n(1), n(2), n(3)]),
        ("invalid".into(), vec![n(1)]),
        ("00".repeat(31), vec![n(2)]),
        ("00".repeat(33), vec![n(2)]),
        ("zz".repeat(32), vec![n(3)]),
        ("01".repeat(32), vec![]),
    ]);
    let keeps = run_keeps([n(1), n(2), n(3), n(4)].into(), &table, &Cell::new(0));
    assert_eq!(keeps.len(), 4);
    assert_eq!(keeps[&n(1)], HashSet::from([[0xab; 32]]));
    assert_eq!(keeps[&n(2)], HashSet::from([[0xab; 32], [0xcd; 32]]));
    assert!(keeps[&n(3)].is_empty());
    assert!(keeps[&n(4)].is_empty());
    assert!(!keeps.contains_key(&n(9)));
}

#[test]
fn no_queued_neighborhoods_do_not_scan_scope_rows() {
    let table = scopes(&[("ab".repeat(32), vec![n(1)])]);
    let visits = Cell::new(0);
    assert!(run_keeps(HashSet::new(), &table, &visits).is_empty());
    assert_eq!(visits.get(), 0);
}
