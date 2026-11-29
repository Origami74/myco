//! Real runtime/nostr integration; scripted host, not the device backend.
use async_trait::async_trait;
use myco_napplet_runtime::dispatch::NapContext;
use myco_napplet_runtime::nap::neighbor::{
    route, Feed, NeighborData, NeighborError, NeighborHost, NeighborInfo, Neighborhood,
};
use myco_napplet_runtime::session::{NappletIdentity, Session};
use myco_napplet_runtime::testing::test_context;
use nostr::{Event, EventBuilder, Filter, Keys, Kind, Timestamp};
use std::sync::{Arc, Mutex};

struct HeldHost {
    batches: Vec<(String, Result<Vec<Event>, NeighborError>)>,
    calls: Mutex<Vec<(NappletIdentity, String, Vec<Filter>)>>,
}
#[async_trait]
impl NeighborData for HeldHost {
    async fn held(
        &self,
        who: &NappletIdentity,
        address: &str,
        filters: Vec<Filter>,
    ) -> Result<Vec<Event>, NeighborError> {
        self.calls
            .lock()
            .unwrap()
            .push((who.clone(), address.into(), filters));
        self.batches
            .iter()
            .find(|(a, _)| a == address)
            .unwrap()
            .1
            .clone()
    }
    async fn subscribe(
        &self,
        _: &NappletIdentity,
        _: &str,
        _: Vec<Filter>,
    ) -> Result<Feed, NeighborError> {
        panic!("one-off read must call held, not subscribe")
    }
}
#[async_trait]
impl NeighborHost for HeldHost {
    async fn info(&self) -> NeighborInfo {
        NeighborInfo::default()
    }
    async fn list(&self, _: &NappletIdentity) -> Vec<Neighborhood> {
        vec![]
    }
}
fn setup(
    batches: Vec<(&str, Result<Vec<Event>, NeighborError>)>,
    grant: bool,
) -> (NapContext, Session, Arc<HeldHost>) {
    let (mut ctx, _) = test_context();
    let host = Arc::new(HeldHost {
        batches: batches.into_iter().map(|(a, b)| (a.into(), b)).collect(),
        calls: Mutex::default(),
    });
    ctx.neighbor = host.clone();
    let mut s = Session::new(
        NappletIdentity::new("read", "aggregate"),
        if grant { vec!["neighbor"] } else { vec![] },
    );
    s.on_ready();
    (ctx, s, host)
}
fn event(content: &str, kind: Kind) -> Event {
    EventBuilder::new(kind, content)
        .custom_created_at(Timestamp::from(100))
        .sign_with_keys(&Keys::generate())
        .unwrap()
}
fn addresses() -> Vec<String> {
    vec!["neighborhood://a".into(), "neighborhood://b".into()]
}
#[tokio::test]
async fn duplicates_within_and_across_addresses_keep_first_seen_order_and_payload() {
    let a = event("first", Kind::TextNote);
    let b = event("second", Kind::TextNote);
    let c = event("third", Kind::TextNote);
    // Same ID but altered payload deliberately models an untrusted host; the
    // route dedups by ID, not whole-event equality, retaining the first copy.
    let mut later = a.clone();
    later.content = "later copy".into();
    let (ctx, s, host) = setup(
        vec![
            (
                "neighborhood://a",
                Ok(vec![a.clone(), a.clone(), b.clone()]),
            ),
            ("neighborhood://b", Ok(vec![b.clone(), later, c.clone()])),
        ],
        true,
    );
    let filters = [Filter::new()];
    assert_eq!(
        route::read(&ctx, &s, &addresses(), &filters).await.unwrap(),
        vec![a.clone(), b, c]
    );
    {
        let calls = host.calls.lock().unwrap();
        assert_eq!(
            calls.iter().map(|c| c.1.clone()).collect::<Vec<_>>(),
            addresses()
        );
        assert!(calls
            .iter()
            .all(|(who, _, f)| who == s.identity() && f == &filters));
    }
    // Admission is local to each invocation.
    assert_eq!(
        route::read(&ctx, &s, &addresses(), &filters).await.unwrap()[0],
        a
    );
}
#[tokio::test]
async fn filtering_precedes_admission_and_filters_are_or_combined() {
    let a = event("accepted", Kind::TextNote);
    let b = event("metadata", Kind::Metadata);
    let c = event("rejected", Kind::Custom(42));
    let mut rejected_copy = a.clone();
    rejected_copy.kind = Kind::Custom(42);
    let (ctx, s, _) = setup(
        vec![
            ("neighborhood://a", Ok(vec![rejected_copy, c, a.clone()])),
            ("neighborhood://b", Ok(vec![b.clone(), a.clone()])),
        ],
        true,
    );
    let filters = [
        Filter::new().kind(Kind::TextNote),
        Filter::new().kind(Kind::Metadata),
    ];
    assert_eq!(
        route::read(&ctx, &s, &addresses(), &filters).await.unwrap(),
        vec![a, b]
    );
    assert!(route::read(&ctx, &s, &addresses(), &[])
        .await
        .unwrap()
        .is_empty());
}
#[tokio::test]
async fn without_grant_no_host_call_even_for_empty_addresses() {
    let (ctx, s, host) = setup(vec![], false);
    for addrs in [vec![], addresses()] {
        assert_eq!(
            route::read(&ctx, &s, &addrs, &[Filter::new()])
                .await
                .unwrap_err(),
            NeighborError::Denied
        );
    }
    assert!(host.calls.lock().unwrap().is_empty());
}
#[tokio::test]
async fn later_errors_refuse_the_whole_read_and_stop_further_addresses() {
    for error in [
        NeighborError::NotFound,
        NeighborError::Denied,
        NeighborError::Unsupported,
    ] {
        let (ctx, s, host) = setup(
            vec![
                ("neighborhood://a", Ok(vec![event("held", Kind::TextNote)])),
                ("neighborhood://b", Err(error)),
            ],
            true,
        );
        let mut addrs = addresses();
        addrs.push("never-called".into());
        assert_eq!(
            route::read(&ctx, &s, &addrs, &[Filter::new()])
                .await
                .unwrap_err(),
            error
        );
        assert_eq!(host.calls.lock().unwrap().len(), 2);
    }
}
#[tokio::test]
async fn empty_success_paths_and_repeated_addresses() {
    let (ctx, s, host) = setup(
        vec![
            ("neighborhood://a", Ok(vec![])),
            ("neighborhood://b", Ok(vec![])),
        ],
        true,
    );
    assert!(route::read(&ctx, &s, &[], &[Filter::new()])
        .await
        .unwrap()
        .is_empty());
    assert!(host.calls.lock().unwrap().is_empty());
    let mut addrs = addresses();
    addrs.push(addrs[0].clone());
    assert!(route::read(&ctx, &s, &addrs, &[Filter::new()])
        .await
        .unwrap()
        .is_empty());
    assert_eq!(host.calls.lock().unwrap().len(), 3);
}
