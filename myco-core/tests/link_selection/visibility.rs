use super::*;
use crate::extensions::{MYCO_RELEASE, NAPPLET_UPDATES, NSITE_UPDATES};
use crate::link::selection_regression::{carrying_fixture, fixture, measured};
use nostr::{EventBuilder, Keys, Kind};

fn kept(n: NeighborhoodId, kind: u16) -> Kept {
    Kept {
        n,
        event: EventBuilder::new(Kind::from(kind), "event")
            .sign_with_keys(&Keys::generate())
            .unwrap(),
        provenance: Provenance::mine(0),
        from: None,
        again: false,
    }
}
fn neighbors(count: usize, bytes: usize, n: NeighborhoodId) -> Neighbors {
    Neighbors {
        links: Some(carrying_fixture(count, bytes, n)),
        records: vec![Record::new(n, "test", false)],
    }
}

#[test]
fn visibility_does_not_snapshot_even_matching_links() {
    let n = NeighborhoodId::from_name("visibility");
    let event = kept(n, 1);
    let lookup = |count, bytes| {
        let host = neighbors(count, bytes, n);
        let (allowed, hit) = measured(|| host.link_may_see("link-0", n, &event));
        let (allowed_missing, miss) = measured(|| host.link_may_see("missing", n, &event));
        assert!(allowed);
        assert!(!allowed_missing);
        // Record-free hosts isolate the link predicate: no downstream policy
        // allocations can hide a snapshot of an otherwise matching link.
        let host = Neighbors {
            records: Vec::new(),
            ..host
        };
        let (allowed_no_record, no_record) = measured(|| host.link_may_see("link-0", n, &event));
        assert!(!allowed_no_record);
        eprintln!("visibility: {count} carrying offers ({bytes} bytes each): hit={hit:?}, miss={miss:?}, no-record={no_record:?}");
        (hit, miss, no_record)
    };
    let small = lookup(1, 16);
    let large = lookup(128, 16 * 1024);
    assert_eq!(
        small, large,
        "visibility must not clone even links carrying n"
    );
    assert_eq!(large.1, (0, 0), "unknown link allocates nothing");
    assert_eq!(large.2, (0, 0), "membership predicate allocates nothing");
}

#[test]
fn extracted_visibility_preserves_provenance_membership_and_policy() {
    let n = NeighborhoodId::from_name("visibility");
    let other = NeighborhoodId::from_name("other");
    let mut host = neighbors(2, 32, n);
    let mut event = kept(n, 1);
    assert!(host.link_may_see("link-0", n, &event));
    event.provenance = Provenance::pulled();
    assert!(!host.link_may_see("link-0", n, &event));
    event.provenance = Provenance::pushed(0, true);
    assert!(!host.link_may_see("link-0", n, &event));
    event.provenance = Provenance::pushed(1, false);
    assert!(!host.link_may_see("link-0", n, &event));
    event.provenance = Provenance::pushed(1, true);
    assert!(host.link_may_see("link-0", n, &event));
    event.from = Some("link-0".into());
    assert!(!host.link_may_see("link-0", n, &event));
    assert!(host.link_may_see("link-1", n, &event));
    event.from = None;
    assert!(!host.link_may_see("missing", n, &event));
    assert!(!host.link_may_see("link-0", other, &event));
    event.n = other;
    assert!(!host.link_may_see("link-0", n, &event));
    event.n = n;
    host.links = None;
    assert!(!host.link_may_see("link-0", n, &event));
    host.links = Some(fixture(2, 32));
    assert!(
        !host.link_may_see("link-0", n, &event),
        "existing link does not carry n"
    );
    host.links = Some(carrying_fixture(2, 32, n));
    host.records[0].id = other;
    assert!(
        !host.link_may_see("link-0", n, &event),
        "no neighborhood record"
    );
    host.records[0].id = n;
    host.records[0].muted.insert(event.event.pubkey.to_hex());
    assert!(!host.link_may_see("link-0", n, &event));
    host.records[0].muted.clear();
    assert!(host.link_may_see("link-0", n, &event));

    for (extension, kinds) in [
        (
            NAPPLET_UPDATES,
            [crate::runtime::KIND_ROOT, crate::runtime::KIND_NAMED],
        ),
        (
            NSITE_UPDATES,
            [crate::nsite::KIND_ROOT, crate::nsite::KIND_NAMED],
        ),
        (MYCO_RELEASE, [30063, 3063]),
    ] {
        for kind in kinds {
            let update = kept(n, kind);
            assert!(host.link_may_see("link-0", n, &update));
            host.records[0].policy.get_off.insert(extension.into());
            assert!(
                host.link_may_see("link-0", n, &update),
                "get-off is independent of share"
            );
            host.records[0].policy.share_off.insert(extension.into());
            assert!(!host.link_may_see("link-0", n, &update));
            assert!(
                host.link_may_see("link-0", n, &event),
                "ordinary events unaffected"
            );
            host.records[0].policy.share_off.clear();
            host.records[0].policy.get_off.clear();
        }
    }
}
