//! Two stacks wired back to back, standing in for two nodes and the mesh
//! between them.

use super::*;
use std::sync::atomic::AtomicU64;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const A: Ipv6Addr = Ipv6Addr::new(0xfd01, 0, 0, 0, 0, 0, 0, 1);
const B: Ipv6Addr = Ipv6Addr::new(0xfd02, 0, 0, 0, 0, 0, 0, 2);

/// FIPS's effective IPv6 MTU on a 1280-byte transport.
const MTU: usize = 1203;

/// The test stacks' shape: the defaults, at [`MTU`].
fn config(addr: Ipv6Addr) -> Config {
    Config {
        mtu: MTU,
        ..Config::new(addr)
    }
}

/// A stack whose packets go into a channel, and that channel.
fn stack(addr: Ipv6Addr) -> (Netstack, tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>) {
    stack_with(config(addr))
}

fn stack_with(config: Config) -> (Netstack, tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let stack = Netstack::start(
        config,
        Box::new(move |p| {
            let _ = tx.send(p);
        }),
        &tokio::runtime::Handle::current(),
    );
    (stack, rx)
}

/// Two stacks, each one's packets offered to the other. `lose` decides, by
/// packet number across both directions, which never arrive.
fn pair(lose: fn(u64) -> bool) -> (Netstack, Netstack) {
    pair_with(config(A), config(B), lose)
}

fn pair_with(a: Config, b: Config, lose: fn(u64) -> bool) -> (Netstack, Netstack) {
    let (a, from_a) = stack_with(a);
    let (b, from_b) = stack_with(b);
    let sent = Arc::new(AtomicU64::new(0));
    for (mut from, to) in [(from_a, b.clone()), (from_b, a.clone())] {
        let sent = sent.clone();
        tokio::spawn(async move {
            while let Some(packet) = from.recv().await {
                if !lose(sent.fetch_add(1, Ordering::Relaxed)) {
                    let _ = to.offer(packet);
                }
            }
        });
    }
    (a, b)
}

fn lossless(_: u64) -> bool {
    false
}

fn at(addr: Ipv6Addr, port: u16) -> SocketAddrV6 {
    SocketAddrV6::new(addr, port, 0, 0)
}

/// The identity a test stack runs on: its own address, under a made-up npub.
/// Leaked, so a dial inside `join!` can borrow it for as long as it runs.
fn me(stack: &Netstack) -> &'static LocalIdentity {
    Box::leak(Box::new(LocalIdentity::from_parts(
        "npub1test",
        stack.addr(),
    )))
}

const WAIT: Duration = Duration::from_secs(10);

/// Poll the actual driver, not a model of its scheduling policy. `start` uses
/// an undriven runtime so this is the only driver of each stack.
fn observed_driver(stack: &Netstack) -> (Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    use std::future::Future;
    let polls = Arc::new(AtomicUsize::new(0));
    let observed = polls.clone();
    let mut driver = Box::pin(drive(stack.shared.clone()));
    let task = tokio::spawn(poll_fn(move |cx| {
        observed.fetch_add(1, Ordering::Relaxed);
        driver.as_mut().poll(cx)
    }));
    (polls, task)
}

#[test]
fn established_idle_drivers_wait_for_work_not_one_second_ticks() {
    let dormant = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        let a_to_b = Arc::new(Mutex::new(None::<Netstack>));
        let b_to_a = Arc::new(Mutex::new(None::<Netstack>));
        let a = Netstack::start(
            config(A),
            Box::new({
                let to = a_to_b.clone();
                move |p| {
                    to.lock().unwrap().as_ref().unwrap().offer(p).unwrap();
                }
            }),
            dormant.handle(),
        );
        let b = Netstack::start(
            config(B),
            Box::new({
                let to = b_to_a.clone();
                move |p| {
                    to.lock().unwrap().as_ref().unwrap().offer(p).unwrap();
                }
            }),
            dormant.handle(),
        );
        *a_to_b.lock().unwrap() = Some(b.clone());
        *b_to_a.lock().unwrap() = Some(a.clone());
        let (a_polls, a_driver) = observed_driver(&a);
        let (b_polls, b_driver) = observed_driver(&b);
        let listener = b.bind(me(&b), 4870).unwrap();
        let (client, accepted) = tokio::join!(a.connect(me(&a), at(B, 4870)), listener.accept());
        let mut client = client.unwrap();
        let (mut server, _) = accepted.unwrap();
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        let before = (
            a_polls.load(Ordering::Relaxed),
            b_polls.load(Ordering::Relaxed),
        );
        for _ in 0..5 {
            tokio::time::advance(Duration::from_secs(1)).await;
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
        }
        let after = (
            a_polls.load(Ordering::Relaxed),
            b_polls.load(Ordering::Relaxed),
        );
        println!("established idle driver polls: before={before:?}, after 5s={after:?}");
        assert_eq!(
            after, before,
            "established idle TCP must not poll once per second"
        );
        // Both local writes and peer ingress must interrupt the long sleep.
        tokio::time::timeout(Duration::from_millis(250), async {
            client.write_all(b"ping").await.unwrap();
            let mut buf = [0; 4];
            server.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"ping");
            server.write_all(b"pong").await.unwrap();
            client.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"pong");
        })
        .await
        .expect("notification failed to wake a connected idle driver");
        drop(client);
        drop(server);
        drop(listener);
        *a_to_b.lock().unwrap() = None;
        *b_to_a.lock().unwrap() = None;
        drop(a);
        drop(b);
        a_driver.await.unwrap();
        b_driver.await.unwrap();
    });
}

#[tokio::test]
async fn close_linger_backstop_sends_reset_before_freeing_socket() {
    use std::sync::atomic::AtomicBool;
    let cut = Arc::new(AtomicBool::new(false));
    let (a, mut from_a) = stack(A);
    let (b, mut from_b) = stack(B);
    let (resets, mut reset_rx) = tokio::sync::mpsc::unbounded_channel();
    let forward_a = tokio::spawn({
        let b = b.clone();
        let cut = cut.clone();
        async move {
            while let Some(packet) = from_a.recv().await {
                if packet.get(53).is_some_and(|flags| flags & 0x04 != 0) {
                    resets.send(()).unwrap();
                }
                if !cut.load(Ordering::Relaxed) {
                    b.offer(packet).unwrap();
                }
            }
        }
    });
    let forward_b = tokio::spawn({
        let a = a.clone();
        let cut = cut.clone();
        async move {
            while let Some(packet) = from_b.recv().await {
                if !cut.load(Ordering::Relaxed) {
                    a.offer(packet).unwrap();
                }
            }
        }
    });
    let listener = b.bind(me(&b), 4870).unwrap();
    let (client, accepted) = tokio::join!(a.connect(me(&a), at(B, 4870)), listener.accept());
    let client = client.unwrap();
    let (_server, _) = accepted.unwrap();
    let handle = client.handle;
    cut.store(true, Ordering::Relaxed);
    drop(client);
    // Age only our wrapper's linger clock: smoltcp's retransmission deadline
    // remains real. Its next timer cannot replace this separate backstop.
    {
        let mut state = a.shared.lock();
        let (_, since) = state
            .closing
            .iter_mut()
            .find(|(h, _)| *h == handle)
            .unwrap();
        *since = std::time::Instant::now() - CLOSE_LINGER + Duration::from_millis(100);
    }
    tokio::time::timeout(Duration::from_millis(1500), async {
        reset_rx
            .recv()
            .await
            .expect("linger must emit the queued reset");
        while a.socket_count() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("linger backstop must reset and free the socket within one tick");
    forward_a.abort();
    forward_b.abort();
}

#[tokio::test]
async fn listener_backlog_refills_after_last_close_without_ingress() {
    let (a, mut from_a) = stack(A);
    let (b, mut from_b) = stack_with(Config {
        max_sockets: 2,
        dial_reserve: 1,
        backlog: 1,
        ..config(B)
    });
    let forward_a = tokio::spawn({
        let b = b.clone();
        async move {
            while let Some(packet) = from_a.recv().await {
                b.offer(packet).unwrap();
            }
        }
    });
    let forward_b = tokio::spawn({
        let a = a.clone();
        async move {
            while let Some(packet) = from_b.recv().await {
                a.offer(packet).unwrap();
            }
        }
    });
    let listener = b.bind(me(&b), 4870).unwrap();
    let (client, accepted) = tokio::time::timeout(WAIT, async {
        tokio::join!(a.connect(me(&a), at(B, 4870)), listener.accept())
    })
    .await
    .unwrap();
    let _client = client.unwrap();
    let (server, _) = accepted.unwrap();
    {
        let state = b.shared.lock();
        assert_eq!(
            state.count,
            state.limits.max_sockets - state.limits.dial_reserve
        );
        assert!(state.listeners[&4870].backlog.is_empty());
    }
    // No packet may supply a coincidental wake after the final reclaim.
    forward_a.abort();
    forward_b.abort();
    assert!(forward_a.await.unwrap_err().is_cancelled());
    assert!(forward_b.await.unwrap_err().is_cancelled());
    drop(server);
    {
        let mut state = b.shared.lock();
        assert_eq!(state.closing.len(), 1);
        // Advance only the wrapper's linger age, not smoltcp's TCP clock.
        state.closing[0].1 = std::time::Instant::now() - CLOSE_LINGER - Duration::from_secs(1);
    }
    tokio::time::timeout(Duration::from_millis(1500), async {
        while !b.shared.lock().closing.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the final closing socket must be reclaimed");
    // Allow even the former one-second housekeeping interval, with no ingress
    // or API calls that notify the driver. Observing state does not wake it.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let state = b.shared.lock();
    let backlog = &state.listeners[&4870].backlog;
    println!(
        "after final close without ingress: count={}, backlog={}",
        state.count,
        backlog.len()
    );
    assert_eq!(
        backlog.len(),
        state.limits.backlog,
        "reclaimed listener capacity must restore the backlog without ingress"
    );
    for &handle in backlog {
        assert_eq!(
            state.sockets.get::<tcp::Socket>(handle).state(),
            tcp::State::Listen
        );
    }
    assert_eq!(state.count, 1, "the dial reserve must remain unused");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_accept_and_talk_both_ways() {
    let (a, b) = pair(lossless);
    let listener = b.bind(me(&b), 4870).unwrap();
    let (client, accepted) = tokio::join!(
        tokio::time::timeout(WAIT, a.connect(me(&a), at(B, 4870))),
        tokio::time::timeout(WAIT, listener.accept()),
    );
    let mut client = client.unwrap().unwrap();
    let (mut server, peer) = accepted.unwrap().unwrap();
    assert_eq!(*peer.ip(), A);
    assert!(a.config_ephemeral().contains(&peer.port()));
    assert_eq!(client.peer_addr(), Some(at(B, 4870)));

    client.write_all(b"ping").await.unwrap();
    let mut buf = [0u8; 4];
    server.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"ping");

    server.write_all(b"pong").await.unwrap();
    client.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"pong");
}

/// Bulk data in one direction, in segments the MTU bounds, arrives whole and
/// in order — and still does when one packet in a hundred is lost.
///
/// Loss is slow to recover from: smoltcp has no SACK and a 1 s floor on its
/// retransmission timeout, so 1 MB takes ~3 s at 1% loss and ~70 s at 5%
/// (against ~60 ms with none).
async fn transfer(lose: fn(u64) -> bool) {
    let (a, b) = pair(lose);
    let listener = b.bind(me(&b), 24243).unwrap();
    let data: Vec<u8> = (0..1_000_000u32).map(|i| (i * 7 % 251) as u8).collect();
    let expected = data.clone();
    let reader = tokio::spawn(async move {
        let (mut server, _) = listener.accept().await.unwrap();
        let mut got = Vec::new();
        server.read_to_end(&mut got).await.unwrap();
        got
    });
    let mut client = tokio::time::timeout(WAIT, a.connect(me(&a), at(B, 24243)))
        .await
        .unwrap()
        .unwrap();
    client.write_all(&data).await.unwrap();
    client.shutdown().await.unwrap();
    let got = tokio::time::timeout(Duration::from_secs(60), reader)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.len(), expected.len());
    assert!(got == expected, "bytes differ");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bulk_transfer_arrives_whole() {
    transfer(lossless).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bulk_transfer_survives_loss() {
    transfer(|n| n % 100 == 7).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_reads_as_end_of_stream_and_frees_the_sockets() {
    let (a, b) = pair(lossless);
    let listener = b.bind(me(&b), 4873).unwrap();
    let (a_base, b_base) = (a.socket_count(), b.socket_count());
    let (client, accepted) = tokio::join!(a.connect(me(&a), at(B, 4873)), listener.accept());
    let mut client = client.unwrap();
    let (mut server, _) = accepted.unwrap();

    client.write_all(b"bye").await.unwrap();
    drop(client);
    let mut got = Vec::new();
    tokio::time::timeout(WAIT, server.read_to_end(&mut got))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got, b"bye");
    drop(server);

    // Both ends finish the close and give their sockets back; the listener
    // keeps its backlog topped up to where it was.
    tokio::time::timeout(WAIT, async {
        while a.socket_count() != a_base || b.socket_count() != b_base {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("sockets were not freed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn many_connections_at_once() {
    let (a, b) = pair(lossless);
    let listener = b.bind(me(&b), 4870).unwrap();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut buf = [0u8; 8];
                stream.read_exact(&mut buf).await.unwrap();
                stream.write_all(&buf).await.unwrap();
            });
        }
    });
    let clients = (0..32u64).map(|i| {
        let a = a.clone();
        tokio::spawn(async move {
            let mut stream = a.connect(me(&a), at(B, 4870)).await.unwrap();
            stream.write_all(&i.to_be_bytes()).await.unwrap();
            let mut buf = [0u8; 8];
            stream.read_exact(&mut buf).await.unwrap();
            assert_eq!(u64::from_be_bytes(buf), i);
        })
    });
    for client in clients {
        tokio::time::timeout(WAIT, client).await.unwrap().unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_port_nobody_listens_on_is_not_claimed() {
    let (a, b) = pair(lossless);
    // B claims nothing on 9999, so A's SYN is handed back to the embedder
    // (and here, dropped): the dial is left to its timeout.
    let dial =
        tokio::time::timeout(Duration::from_millis(300), a.connect(me(&a), at(B, 9999))).await;
    assert!(dial.is_err(), "dial should not have finished");
    let _ = b;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_listener_per_port_until_dropped() {
    let (a, _b) = pair(lossless);
    let first = a.bind(me(&a), 4870).unwrap();
    assert_eq!(
        a.bind(me(&a), 4870).unwrap_err().kind(),
        io::ErrorKind::AddrInUse
    );
    assert_eq!(first.local_addr(), at(A, 4870));
    drop(first);
    a.bind(me(&a), 4870).unwrap();
    // The ephemeral range is the dialler's.
    assert_eq!(
        a.bind(me(&a), 61001).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claims_only_its_own_tcp() {
    let (a, _b) = pair(lossless);
    let _listener = a.bind(me(&a), 4870).unwrap();
    let packet = |dst: Ipv6Addr, next_header: u8, port: u16| {
        let mut p = vec![0u8; 60];
        p[0] = 0x60;
        p[6] = next_header;
        p[24..40].copy_from_slice(&dst.octets());
        p[42..44].copy_from_slice(&port.to_be_bytes());
        p
    };
    assert!(a.claims(&packet(A, 6, 4870)));
    assert!(
        !a.claims(&packet(A, 6, 61234)),
        "ephemeral port no dial holds"
    );
    assert!(!a.claims(&packet(A, 6, 8080)), "port nobody holds");
    assert!(!a.claims(&packet(B, 6, 4870)), "someone else's address");
    assert!(!a.claims(&packet(A, 17, 4870)), "UDP");
    assert!(!a.claims(&packet(A, 6, 4870)[..43]), "truncated");
    assert_eq!(a.offer(packet(A, 17, 4870)).unwrap_err().len(), 60);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_the_stack_ends_its_streams() {
    let (a, b) = pair(lossless);
    let listener = b.bind(me(&b), 4870).unwrap();
    let (client, accepted) = tokio::join!(a.connect(me(&a), at(B, 4870)), listener.accept());
    let mut client = client.unwrap();
    let _server = accepted.unwrap();
    // The forwarders hold clones of both stacks, so dropping ours would not
    // stop A; stop it the way its last owner would.
    a.shared.lock().shut = true;
    a.shared.wake.notify_one();
    let mut buf = [0u8; 1];
    let read = tokio::time::timeout(WAIT, client.read(&mut buf))
        .await
        .unwrap();
    assert!(read.is_err());
}

impl Netstack {
    fn config_ephemeral(&self) -> RangeInclusive<u16> {
        self.shared.ephemeral.clone()
    }
}

// --- holding up against peers ---

const X: Ipv6Addr = Ipv6Addr::new(0xfd03, 0, 0, 0, 0, 0, 0, 3);

/// B listens; A and X reach it, and B's replies reach A only: X sends its
/// first `syns` packets (its SYNs) and is never heard from again.
fn with_a_vanishing_peer(b: Config, syns: u64) -> (Netstack, Netstack, Netstack) {
    let (a, mut from_a) = stack(A);
    let (b, mut from_b) = stack_with(b);
    let (x, mut from_x) = stack(X);
    let to_b = b.clone();
    tokio::spawn(async move {
        while let Some(p) = from_a.recv().await {
            let _ = to_b.offer(p);
        }
    });
    let to_b = b.clone();
    tokio::spawn(async move {
        let mut n = 0;
        while let Some(p) = from_x.recv().await {
            n += 1;
            if n <= syns {
                let _ = to_b.offer(p);
            }
        }
    });
    let to_a = a.clone();
    tokio::spawn(async move {
        while let Some(p) = from_b.recv().await {
            if p[24..40] == A.octets() {
                let _ = to_a.offer(p);
            }
        }
    });
    (a, b, x)
}

/// Eight handshakes left hanging fill a listener's backlog; they time out and
/// the listener takes connections again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stalled_handshakes_time_out() {
    let b = Config {
        handshake_timeout: Duration::from_millis(500),
        per_peer: 100,
        ..config(B)
    };
    let (a, b, x) = with_a_vanishing_peer(b, 8);
    let listener = b.bind(me(&b), 4873).unwrap();
    tokio::spawn(async move { while listener.accept().await.is_ok() {} });
    for _ in 0..8 {
        let x = x.clone();
        tokio::spawn(async move {
            let _ = x.connect(me(&x), at(B, 4873)).await;
        });
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    // Full of X's half-open handshakes: A is turned away for now…
    let early = a.connect(me(&a), at(B, 4873)).await;
    assert_eq!(early.unwrap_err().kind(), io::ErrorKind::ConnectionRefused);
    // …but not for good.
    tokio::time::sleep(Duration::from_secs(2)).await;
    tokio::time::timeout(WAIT, a.connect(me(&a), at(B, 4873)))
        .await
        .unwrap()
        .expect("the listener should accept again");
}

/// A peer may hold only its share: its handshakes past it are dropped, so
/// the backlog stays open to everyone else.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_peer_cannot_fill_a_backlog() {
    let b = Config {
        per_peer: 3,
        ..config(B)
    };
    let (a, b, x) = with_a_vanishing_peer(b, 8);
    let listener = b.bind(me(&b), 4873).unwrap();
    tokio::spawn(async move { while listener.accept().await.is_ok() {} });
    for _ in 0..8 {
        let x = x.clone();
        tokio::spawn(async move {
            let _ = x.connect(me(&x), at(B, 4873)).await;
        });
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    tokio::time::timeout(WAIT, a.connect(me(&a), at(B, 4873)))
        .await
        .unwrap()
        .expect("A should still get in");
}

/// One peer opening connection after connection stops at its share, and the
/// stack can still dial out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_peer_cannot_take_every_socket() {
    let b = Config {
        per_peer: 16,
        connect_timeout: Duration::from_millis(500),
        ..config(B)
    };
    let (a, b) = pair_with(config(A), b, lossless);
    let listener = b.bind(me(&b), 4870).unwrap();
    let held = Arc::new(Mutex::new(Vec::new()));
    let keep = held.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            keep.lock().unwrap().push(s);
        }
    });
    let mut mine = Vec::new();
    for _ in 0..64 {
        match a.connect(me(&a), at(B, 4870)).await {
            Ok(s) => mine.push(s),
            Err(_) => break,
        }
    }
    assert_eq!(mine.len(), 16, "A's share");
    let _back = a.bind(me(&a), 9).unwrap();
    tokio::time::timeout(WAIT, b.connect(me(&b), at(A, 9)))
        .await
        .unwrap()
        .expect("B can still dial out");
}

/// Listeners never take the sockets kept for dials, however many peers
/// connect.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listeners_leave_the_dial_reserve() {
    let b = Config {
        max_sockets: 20,
        dial_reserve: 4,
        per_peer: 100,
        ..config(B)
    };
    let (a, b) = pair_with(config(A), b, lossless);
    let listener = b.bind(me(&b), 4870).unwrap();
    let held = Arc::new(Mutex::new(Vec::new()));
    let keep = held.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            keep.lock().unwrap().push(s);
        }
    });
    let mut mine = Vec::new();
    while let Ok(Ok(s)) =
        tokio::time::timeout(Duration::from_millis(500), a.connect(me(&a), at(B, 4870))).await
    {
        mine.push(s);
    }
    assert!(
        b.socket_count() <= 16,
        "listeners held {}",
        b.socket_count()
    );
    let _back = a.bind(me(&a), 9).unwrap();
    tokio::time::timeout(WAIT, b.connect(me(&b), at(A, 9)))
        .await
        .unwrap()
        .expect("the reserve is there for B's own dial");
}

/// A dial nobody answers ends at the connect timeout and frees its socket.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dial_nobody_answers_times_out() {
    let (a, _nowhere) = stack_with(Config {
        connect_timeout: Duration::from_millis(300),
        ..config(A)
    });
    let err = tokio::time::timeout(WAIT, a.connect(me(&a), at(B, 80)))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    tokio::time::timeout(WAIT, async {
        while a.socket_count() != 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the dial's socket was not freed");
}

/// What the node sends back for a packet it has no route for: ICMPv6 type 1,
/// from its own address, quoting the packet.
fn no_route_for(packet: &[u8]) -> Vec<u8> {
    let mut icmp = vec![0u8; 48];
    icmp[0] = 0x60;
    let len = (8 + packet.len()) as u16;
    icmp[4..6].copy_from_slice(&len.to_be_bytes());
    icmp[6] = 58;
    icmp[7] = 64;
    icmp[8..24].copy_from_slice(&A.octets());
    icmp[24..40].copy_from_slice(&A.octets());
    icmp[40] = 1;
    icmp.extend_from_slice(packet);
    icmp
}

/// With a limit of one, the node's "destination unreachable" ends a dial at
/// once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_route_ends_a_dial_at_once() {
    let (a, mut out) = stack_with(Config {
        no_route_limit: 1,
        ..config(A)
    });
    let dial = tokio::spawn({
        let a = a.clone();
        async move { a.connect(me(&a), at(B, 4870)).await }
    });
    let syn = out.recv().await.unwrap();
    let icmp = no_route_for(&syn);
    assert!(a.claims(&icmp));
    a.offer(icmp).unwrap();
    let err = tokio::time::timeout(Duration::from_secs(1), dial)
        .await
        .expect("the dial should end at once")
        .unwrap()
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::HostUnreachable);
}

/// By default a dial outlasts its first "destination unreachable" answers —
/// the node may learn the route a moment after the first SYN — and ends at
/// the limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dial_rides_out_its_first_no_routes() {
    let (a, mut out) = stack(A);
    let limit = Config::new(A).no_route_limit;
    assert!(limit > 1);
    let mut dial = tokio::spawn({
        let a = a.clone();
        async move { a.connect(me(&a), at(B, 4870)).await }
    });
    let syn = out.recv().await.unwrap();
    for _ in 1..limit {
        a.offer(no_route_for(&syn)).unwrap();
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut dial)
            .await
            .is_err(),
        "the dial ended before its limit"
    );
    a.offer(no_route_for(&syn)).unwrap();
    let err = tokio::time::timeout(Duration::from_secs(1), dial)
        .await
        .expect("the dial should end at its limit")
        .unwrap()
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::HostUnreachable);
}

/// A dial claims its own flow only: packets from another peer to its port,
/// and "destination unreachable" about another peer, are the embedder's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dial_claims_only_its_own_flow() {
    let (a, mut out) = stack(A);
    let _dial = tokio::spawn({
        let a = a.clone();
        async move { a.connect(me(&a), at(B, 4870)).await }
    });
    let syn = out.recv().await.unwrap();
    let port = u16::from_be_bytes([syn[40], syn[41]]);
    let from = |src: Ipv6Addr| {
        let mut p = vec![0u8; 60];
        p[0] = 0x60;
        p[6] = 6;
        p[8..24].copy_from_slice(&src.octets());
        p[24..40].copy_from_slice(&A.octets());
        p[40..42].copy_from_slice(&4870u16.to_be_bytes());
        p[42..44].copy_from_slice(&port.to_be_bytes());
        p
    };
    assert!(a.claims(&from(B)));
    assert!(!a.claims(&from(X)), "another peer on the dial's port");
    let mut elsewhere = syn.clone();
    elsewhere[24..40].copy_from_slice(&X.octets());
    assert!(a.claims(&no_route_for(&syn)));
    assert!(!a.claims(&no_route_for(&elsewhere)));
}

// --- ping ---

/// A ping to a stack that answers comes back, and leaves no socket behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ping_comes_back() {
    let (a, _b) = pair(lossless);
    let rtt = a.ping(me(&a), B, WAIT).await.unwrap();
    assert!(rtt < WAIT);
    assert_eq!(a.socket_count(), 0);
}

/// A stack told not to answer pings does not: the ping times out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stack_can_keep_quiet() {
    let (a, _b) = pair_with(
        config(A),
        Config {
            answer_pings: false,
            ..config(B)
        },
        lossless,
    );
    let err = a
        .ping(me(&a), B, Duration::from_millis(300))
        .await
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    assert_eq!(a.socket_count(), 0);
}

/// The node's "destination unreachable" for a ping ends it at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_route_ends_a_ping() {
    let (a, mut out) = stack(A);
    let ping = tokio::spawn({
        let a = a.clone();
        async move { a.ping(me(&a), B, WAIT).await }
    });
    let request = out.recv().await.unwrap();
    let icmp = no_route_for(&request);
    assert!(a.claims(&icmp));
    a.offer(icmp).unwrap();
    let err = tokio::time::timeout(Duration::from_secs(1), ping)
        .await
        .expect("the ping should end at once")
        .unwrap()
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::HostUnreachable);
    // Nobody is pinging now, so the same answer is not the stack's.
    assert!(!a.claims(&no_route_for(&request)));
}

static CUT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// An open connection whose peer goes silent is reset, and its socket freed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_peer_is_let_go() {
    let short = |c: Config| Config {
        keep_alive: Duration::from_millis(200),
        dead_peer_timeout: Duration::from_secs(1),
        ..c
    };
    let (a, b) = pair_with(short(config(A)), short(config(B)), |_| {
        CUT.load(Ordering::Relaxed)
    });
    let listener = b.bind(me(&b), 4870).unwrap();
    let (client, accepted) = tokio::join!(a.connect(me(&a), at(B, 4870)), listener.accept());
    let mut client = client.unwrap();
    let (_server, _) = accepted.unwrap();
    let before = a.socket_count();
    CUT.store(true, Ordering::Relaxed);
    let mut buf = [0u8; 1];
    let read = tokio::time::timeout(Duration::from_secs(5), client.read(&mut buf))
        .await
        .expect("the connection should be reset");
    assert!(matches!(read, Ok(0) | Err(_)));
    drop(client);
    tokio::time::timeout(WAIT, async {
        while a.socket_count() >= before {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the socket was not freed");
}

#[tokio::test]
async fn udp_datagrams_cross_between_two_stacks() {
    let (a, b) = pair(lossless);
    let sa = a.bind_udp(me(&a), 0).unwrap();
    let sb = b.bind_udp(me(&b), 4000).unwrap();
    assert_eq!(sb.local_addr(), at(B, 4000));
    assert!(a.shared.ephemeral.contains(&sa.local_addr().port()));

    sa.send_to(b"ping", at(B, 4000)).unwrap();
    let (got, from) = tokio::time::timeout(WAIT, sb.recv_from())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got, b"ping");
    assert_eq!(from, sa.local_addr());

    // The largest datagram that fits one minimum-MTU packet travels whole.
    let big = vec![7u8; UDP_MAX_PAYLOAD];
    sb.send_to(&big, from).unwrap();
    let (got, _) = tokio::time::timeout(WAIT, sa.recv_from())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got, big);
    // One byte more is refused: FIPS would answer it with a Packet Too Big
    // this stack never reads, and nothing here fragments.
    let err = sb
        .send_to(&vec![7u8; UDP_MAX_PAYLOAD + 1], from)
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
}

#[tokio::test]
async fn udp_to_an_unbound_port_is_not_claimed_and_ports_free_on_drop() {
    let (a, b) = stack_pair_raw();
    let sa = a.bind_udp(me(&a), 5000).unwrap();
    assert!(a.bind_udp(me(&a), 5000).is_err(), "one socket per port");
    let packet = udp::tests_packet(at(B, 9), at(A, 5001), b"x");
    assert!(!a.claims(&packet), "nothing on 5001");
    let packet = udp::tests_packet(at(B, 9), at(A, 5000), b"x");
    assert!(a.claims(&packet));
    drop(sa);
    assert!(!a.claims(&packet), "freed with the socket");
    assert!(a.bind_udp(me(&a), 5000).is_ok());
    drop(b);
}

#[tokio::test]
async fn udp_reaches_mesh_addresses_only() {
    let (a, _b) = stack_pair_raw();
    let s = a.bind_udp(me(&a), 0).unwrap();
    let err = s
        .send_to(b"x", "[2001:db8::1]:3478".parse().unwrap())
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NetworkUnreachable);
}

#[tokio::test]
async fn a_full_udp_inbox_drops_rather_than_grows() {
    let (a, _rx) = stack(A);
    let s = a.bind_udp(me(&a), 6000).unwrap();
    for i in 0..UDP_QUEUE + 10 {
        let p = udp::tests_packet(at(B, 1), at(A, 6000), &[i as u8]);
        assert!(a.offer(p).is_ok());
    }
    assert_eq!(a.dropped(), 10);
    for i in 0..UDP_QUEUE {
        let (got, _) = s.recv_from().await.unwrap();
        assert_eq!(got, vec![i as u8]);
    }
}

#[tokio::test]
async fn a_udp_inbox_is_capped_in_bytes_too() {
    let (a, _rx) = stack(A);
    let s = a.bind_udp(me(&a), 6050).unwrap();
    let fits = UDP_QUEUE_BYTES / UDP_MAX_PAYLOAD;
    assert!(fits < UDP_QUEUE, "the byte cap binds first");
    for i in 0..fits + 3 {
        let p = udp::tests_packet(at(B, 1), at(A, 6050), &vec![i as u8; UDP_MAX_PAYLOAD]);
        assert!(a.offer(p).is_ok());
    }
    assert_eq!(a.dropped(), 3, "the newest past the cap are dropped");
    for i in 0..fits {
        let (got, _) = s.recv_from().await.unwrap();
        assert_eq!(got[0], i as u8);
    }
    // Reading frees the room.
    let p = udp::tests_packet(at(B, 1), at(A, 6050), &vec![9u8; UDP_MAX_PAYLOAD]);
    assert!(a.offer(p).is_ok());
    assert_eq!(a.dropped(), 3);
    assert_eq!(s.recv_from().await.unwrap().0[0], 9);
}

#[tokio::test]
async fn ephemeral_udp_ports_are_not_handed_out_in_order() {
    let (a, _rx) = stack(A);
    let sockets: Vec<_> = (0..16).map(|_| a.bind_udp(me(&a), 0).unwrap()).collect();
    let ports: Vec<u16> = sockets.iter().map(|s| s.local_addr().port()).collect();
    assert!(ports.iter().all(|p| a.shared.ephemeral.contains(p)));
    let distinct: HashSet<u16> = ports.iter().copied().collect();
    assert_eq!(distinct.len(), ports.len(), "no port handed out twice");
    let sequential = ports.windows(2).all(|w| w[1] == w[0].wrapping_add(1));
    assert!(!sequential, "ports {ports:?} follow one another");
}

#[tokio::test]
async fn a_random_udp_port_skips_bound_ones_and_runs_out_cleanly() {
    let (a, _rx) = stack_with(Config {
        ephemeral: 62000..=62003,
        ..config(A)
    });
    let held = a.bind_udp(me(&a), 62001).unwrap();
    let picked: HashSet<u16> = (0..3)
        .map(|_| a.bind_udp(me(&a), 0).unwrap())
        .map(|s| {
            let port = s.local_addr().port();
            std::mem::forget(s);
            port
        })
        .collect();
    assert_eq!(picked, HashSet::from([62000, 62002, 62003]));
    let err = a.bind_udp(me(&a), 0).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
    drop(held);
}

#[tokio::test]
async fn a_udp_reader_learns_the_stack_stopped() {
    let (a, _rx) = stack(A);
    let s = a.bind_udp(me(&a), 6100).unwrap();
    let reader = tokio::spawn(async move {
        let got = s.recv_from().await;
        (got.map(|_| ()).map_err(|e| e.kind()), s)
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!reader.is_finished(), "nothing to read yet");
    drop(a);
    let (got, s) = tokio::time::timeout(WAIT, reader).await.unwrap().unwrap();
    assert_eq!(got, Err(io::ErrorKind::NotConnected));
    let sent = s.send_to(b"x", at(B, 1));
    assert_eq!(sent.unwrap_err().kind(), io::ErrorKind::NotConnected);
}

/// Two stacks not wired to each other.
fn stack_pair_raw() -> (Netstack, Netstack) {
    let (a, _) = stack(A);
    let (b, _) = stack(B);
    (a, b)
}

/// The stack's own identity opens sockets; any other is refused, by every
/// call that listens or dials, with an error naming the address it runs on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_stacks_own_identity_opens_sockets() {
    let (a, b) = pair(lossless);
    let listener = b.bind(me(&b), 4870).unwrap();
    let (client, accepted) = tokio::join!(a.connect(me(&a), at(B, 4870)), listener.accept());
    // Held open: a dropped socket closes asynchronously, which would race the
    // socket count below.
    let _client = client.unwrap();
    let _accepted = accepted.unwrap();
    let _udp = a.bind_udp(me(&a), 0).unwrap();
    let sockets = a.socket_count();

    // B's identity on A's stack: the npub does not matter, the address does.
    let stranger = me(&b);
    let refused = |e: io::Error| {
        assert_eq!(e.kind(), io::ErrorKind::AddrNotAvailable);
        assert!(e.to_string().contains(&A.to_string()), "{e}");
    };
    refused(a.bind(stranger, 4871).unwrap_err());
    refused(a.connect(stranger, at(B, 4870)).await.unwrap_err());
    refused(a.bind_udp(stranger, 0).unwrap_err());
    refused(a.ping(stranger, B, WAIT).await.unwrap_err());
    assert_eq!(a.socket_count(), sockets, "a refused call takes no socket");
}
