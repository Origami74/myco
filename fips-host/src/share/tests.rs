//! Two apps on one node, in process: an owner's hub and netstack, clients on
//! socketpairs, and a remote node's netstack as the mesh beyond.

use super::*;
use crate::names::Registration;
use crate::netstack::{Config, Netstack};
use std::net::SocketAddrV6;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// The node's (shared) address, and a remote node's.
const H: Ipv6Addr = Ipv6Addr::new(0xfd01, 0, 0, 0, 0, 0, 0, 1);
const R: Ipv6Addr = Ipv6Addr::new(0xfd02, 0, 0, 0, 0, 0, 0, 2);
const REMOTE_NPUB: &str = "npub1remote";
const WAIT: Duration = Duration::from_secs(10);

struct World {
    hub: Hub,
    owner: Netstack,
    remote: Netstack,
    /// Packets nobody on the device claimed: the system TUN's.
    leftovers: Arc<Mutex<Vec<Vec<u8>>>>,
    /// Packets the hub sent towards the node.
    from_clients: Arc<AtomicUsize>,
    /// npubs the owner was asked to resolve.
    resolved: Arc<Mutex<Vec<String>>>,
}

fn remote_id() -> LocalIdentity {
    LocalIdentity::from_parts(REMOTE_NPUB, R)
}

fn world(config: ShareConfig) -> World {
    let rt = tokio::runtime::Handle::current();
    let (to_remote, mut to_remote_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let (to_node, mut to_node_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let owner = {
        let to_remote = to_remote.clone();
        Netstack::start(
            Config::new(H),
            Box::new(move |p| {
                let _ = to_remote.send(p);
            }),
            &rt,
        )
    };
    let from_clients = Arc::new(AtomicUsize::new(0));
    let hub = {
        let counted = from_clients.clone();
        Hub::new(
            LocalIdentity::from_parts("npub1shared", H),
            config,
            Box::new(move |p| {
                counted.fetch_add(1, Ordering::SeqCst);
                let _ = to_remote.send(p);
            }),
        )
    };
    hub.set_owner_stack(owner.clone());
    let resolved = Arc::new(Mutex::new(Vec::new()));
    {
        let resolved = resolved.clone();
        hub.set_resolver(Arc::new(move |npub: String| {
            resolved.lock().unwrap().push(npub.clone());
            Box::pin(async move {
                match npub.as_str() {
                    REMOTE_NPUB => Some((R, Registration::Registered)),
                    "npub1asleep" => Some((R, Registration::NoResponder)),
                    _ => None,
                }
            })
        }));
    }
    let remote = Netstack::start(
        Config::new(R),
        Box::new(move |p| {
            let _ = to_node.send(p);
        }),
        &rt,
    );
    {
        let remote = remote.clone();
        tokio::spawn(async move {
            while let Some(p) = to_remote_rx.recv().await {
                if p.len() >= 40 && p[24..40] == R.octets() {
                    let _ = remote.offer(p);
                }
            }
        });
    }
    let leftovers = Arc::new(Mutex::new(Vec::new()));
    {
        // The bridge's order: the owner's netstack, then the hub, then the TUN.
        let (owner, hub, leftovers) = (owner.clone(), hub.clone(), leftovers.clone());
        tokio::spawn(async move {
            while let Some(p) = to_node_rx.recv().await {
                let Err(p) = owner.offer(p) else { continue };
                let Err(p) = hub.offer(p) else { continue };
                leftovers.lock().unwrap().push(p);
            }
        });
    }
    World {
        hub,
        owner,
        remote,
        leftovers,
        from_clients,
        resolved,
    }
}

/// A client app on the world's hub, its control channel the hub's handle
/// carried as JSON, as it would be across apps.
fn client(world: &World) -> (Client, ClientHandle) {
    let attached = world.hub.attach().expect("attach");
    let handle = attached.handle.clone();
    let control = {
        let handle = attached.handle;
        JsonControl(move |request: String| {
            let handle = handle.clone();
            async move { Ok(handle.handle_json(&request).await) }
        })
    };
    let client = Client::start(
        attached.grant,
        attached.fd,
        Arc::new(control),
        &tokio::runtime::Handle::current(),
    )
    .expect("client");
    (client, handle)
}

/// Serve line echo on the remote's `port`: each line comes back prefixed
/// with the port the caller dialled from.
fn echo_server(world: &World, port: u16) {
    let listener = world.remote.bind(&remote_id(), port).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, peer)) = listener.accept().await {
            tokio::spawn(async move {
                let (r, mut w) = tokio::io::split(stream);
                let mut lines = BufReader::new(r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let reply = format!("{} {line}\n", peer.port());
                    if w.write_all(reply.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
}

/// One line to `stream`, and the reply.
async fn exchange<S>(stream: S, line: &str) -> String
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (r, mut w) = tokio::io::split(stream);
    w.write_all(format!("{line}\n").as_bytes()).await.unwrap();
    let mut reply = String::new();
    tokio::time::timeout(WAIT, BufReader::new(r).read_line(&mut reply))
        .await
        .expect("a reply in time")
        .unwrap();
    reply.trim_end().to_string()
}

/// A UDP packet with no checksum: the hub reads headers, nothing more.
fn udp(src: SocketAddrV6, dst: SocketAddrV6, payload: &[u8]) -> Vec<u8> {
    let len = 8 + payload.len();
    let mut p = vec![0u8; 40 + len];
    p[0] = 0x60;
    p[4..6].copy_from_slice(&(len as u16).to_be_bytes());
    p[6] = 17;
    p[7] = 64;
    p[8..24].copy_from_slice(&src.ip().octets());
    p[24..40].copy_from_slice(&dst.ip().octets());
    p[40..42].copy_from_slice(&src.port().to_be_bytes());
    p[42..44].copy_from_slice(&dst.port().to_be_bytes());
    p[44..46].copy_from_slice(&(len as u16).to_be_bytes());
    p[48..].copy_from_slice(payload);
    p
}

fn at(addr: Ipv6Addr, port: u16) -> SocketAddrV6 {
    SocketAddrV6::new(addr, port, 0, 0)
}

async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < WAIT, "timed out waiting: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_apps_dial_through_one_node_and_get_their_own_replies() {
    let world = world(ShareConfig::default());
    echo_server(&world, 7000);
    let (a, _ha) = client(&world);
    let (b, _hb) = client(&world);
    assert_eq!(a.identity().addr(), H);
    assert_eq!(b.identity(), a.identity(), "one identity for all, for now");
    assert_ne!(a.block(), b.block());

    let (sa, sb) = tokio::join!(a.connect(REMOTE_NPUB, 7000), b.connect(REMOTE_NPUB, 7000));
    let owner_me = LocalIdentity::from_parts("npub1shared", H);
    let so = world.owner.connect(&owner_me, at(R, 7000)).await.unwrap();
    let (ra, rb, ro) = tokio::join!(
        exchange(sa.unwrap(), "from a"),
        exchange(sb.unwrap(), "from b"),
        exchange(so, "from owner"),
    );
    let port = |reply: &str| reply.split(' ').next().unwrap().parse::<u16>().unwrap();
    assert!(
        ra.ends_with("from a") && a.block().contains(&port(&ra)),
        "{ra}"
    );
    assert!(
        rb.ends_with("from b") && b.block().contains(&port(&rb)),
        "{rb}"
    );
    assert!(ro.ends_with("from owner") && port(&ro) > 61000, "{ro}");
    // Both names went through the owner.
    assert_eq!(*world.resolved.lock().unwrap(), vec![REMOTE_NPUB; 2]);
    assert_eq!(world.hub.rejected(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_to_a_listen_port_reaches_that_app_only() {
    let world = world(ShareConfig {
        reserved: vec![4873],
        ..ShareConfig::default()
    });
    let owner_me = LocalIdentity::from_parts("npub1shared", H);
    let _owners = world.owner.bind(&owner_me, 6000).unwrap();
    let (a, _ha) = client(&world);
    let (b, _hb) = client(&world);
    let la = a.listen(5000).await.unwrap();
    let lb = b.listen(5001).await.unwrap();

    // What the owner keeps, and what another app holds, are refused.
    let refused = |r: io::Result<crate::netstack::TcpListener>| r.unwrap_err().kind();
    assert_eq!(refused(b.listen(5000).await), io::ErrorKind::AddrInUse);
    assert_eq!(refused(b.listen(4873).await), io::ErrorKind::AddrInUse);
    assert_eq!(refused(b.listen(6000).await), io::ErrorKind::AddrInUse);
    assert_eq!(
        refused(b.listen(20000).await),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(refused(b.listen(80).await), io::ErrorKind::PermissionDenied);

    let remote = world.remote.clone();
    let dial = |port| {
        let remote = remote.clone();
        async move { remote.connect(&remote_id(), at(H, port)).await.unwrap() }
    };
    let (to_a, accepted_a) = tokio::join!(dial(5000), la.accept());
    let (to_b, accepted_b) = tokio::join!(dial(5001), lb.accept());
    let (mut accepted_a, mut accepted_b) = (accepted_a.unwrap().0, accepted_b.unwrap().0);
    let (mut to_a, mut to_b) = (to_a, to_b);
    to_a.write_all(b"for a").await.unwrap();
    to_b.write_all(b"for b").await.unwrap();
    let mut buf = [0u8; 5];
    tokio::io::AsyncReadExt::read_exact(&mut accepted_a, &mut buf)
        .await
        .unwrap();
    assert_eq!(&buf, b"for a");
    tokio::io::AsyncReadExt::read_exact(&mut accepted_b, &mut buf)
        .await
        .unwrap();
    assert_eq!(&buf, b"for b");

    // A port no app was granted is not theirs: it falls through to the TUN.
    let stray = udp(at(R, 9), at(H, 5002), b"x");
    assert_eq!(world.hub.offer(stray.clone()), Err(stray));
    let sender = world.remote.bind_udp(&remote_id(), 9).unwrap();
    sender.send_to(b"anyone?", at(H, 5002)).unwrap();
    eventually("the stray datagram at the TUN", || {
        world
            .leftovers
            .lock()
            .unwrap()
            .iter()
            .any(|p| p[42..44] == 5002u16.to_be_bytes())
    })
    .await;
    // A port in an app's block with no flow open there: its firewall drops
    // it, and it is not handed to the TUN either.
    let unsolicited = udp(at(R, 9), at(H, *a.block().start()), b"x");
    assert_eq!(world.hub.offer(unsolicited), Ok(()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spoofed_sources_are_dropped() {
    let world = world(ShareConfig::default());
    let (a, _ha) = client(&world);
    let raw = world.hub.attach().unwrap();
    let mine = *raw.grant.block.start();
    let fd = raw.fd.as_raw_fd();
    pipe::prepare(fd).unwrap();
    let to = at(R, 9);
    // Another app's port.
    assert!(pipe::send(fd, &udp(at(H, *a.block().start()), to, b"1")).unwrap());
    // A foreign address.
    let foreign = Ipv6Addr::new(0xfd09, 0, 0, 0, 0, 0, 0, 9);
    assert!(pipe::send(fd, &udp(at(foreign, mine), to, b"2")).unwrap());
    // Off the mesh.
    let public = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1);
    assert!(pipe::send(fd, &udp(at(H, mine), at(public, 9), b"3")).unwrap());
    // Its own port: through.
    assert!(pipe::send(fd, &udp(at(H, mine), to, b"4")).unwrap());
    eventually("the good packet", || {
        world.from_clients.load(Ordering::SeqCst) == 1
    })
    .await;
    eventually("three rejections", || world.hub.rejected() == 3).await;
    drop(raw.handle);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_app_that_stops_reading_slows_nobody() {
    let world = world(ShareConfig {
        queue: 64,
        ..ShareConfig::default()
    });
    echo_server(&world, 7000);
    // An app that opens a flow and then never reads its pipe again.
    let stuck = world.hub.attach().unwrap();
    let port = *stuck.grant.block.start();
    pipe::prepare(stuck.fd.as_raw_fd()).unwrap();
    assert!(pipe::send(stuck.fd.as_raw_fd(), &udp(at(H, port), at(R, 9), b"hi")).unwrap());
    eventually("its flow", || {
        world.from_clients.load(Ordering::SeqCst) == 1
    })
    .await;

    let flood = udp(at(R, 9), at(H, port), &[0u8; 1000]);
    let start = Instant::now();
    for _ in 0..5000 {
        assert_eq!(world.hub.offer(flood.clone()), Ok(()));
    }
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "offering took {:?}",
        start.elapsed()
    );
    assert!(world.hub.overflowed() > 0);

    let (a, _ha) = client(&world);
    let stream = a.connect(REMOTE_NPUB, 7000).await.unwrap();
    assert!(exchange(stream, "still here").await.ends_with("still here"));
    drop(stuck);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leaving_releases_ports() {
    let world = world(ShareConfig {
        max_clients: 2,
        ..ShareConfig::default()
    });
    let (a, ha) = client(&world);
    let (_b, _hb) = client(&world);
    let a_block = a.block();
    let _la = a.listen(5000).await.unwrap();
    assert_eq!(
        world.hub.attach().err().map(|e| e.kind()),
        Some(io::ErrorKind::OutOfMemory)
    );

    // The owner lets it go.
    ha.disconnect();
    assert!(!ha.is_attached());
    eventually("a's pipe to close", || a.is_closed()).await;
    let (c, _hc) = client(&world);
    assert_eq!(c.block(), a_block, "its block is free again");
    let _lc = c.listen(5000).await.expect("and its listen port");
    drop((a, _la));

    // The app goes: closing its end of the pipe is enough.
    drop((c, _lc, _hc));
    eventually("c released", || world.hub.clients() == 1).await;
    let d = world.hub.attach().unwrap();
    let d_handle = d.handle.clone();
    drop(d.fd); // the app's end, closed without a word
    eventually("d released on its pipe closing", || !d_handle.is_attached()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn names_are_resolved_by_the_owner() {
    let world = world(ShareConfig::default());
    let (a, _ha) = client(&world);
    assert_eq!(a.resolve(REMOTE_NPUB).await.unwrap(), R);
    assert_eq!(
        a.resolve("npub1notakey").await.unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        a.resolve("npub1asleep").await.unwrap_err().kind(),
        io::ErrorKind::NotConnected
    );
    assert_eq!(
        *world.resolved.lock().unwrap(),
        vec![REMOTE_NPUB, "npub1notakey", "npub1asleep"]
    );
    // No status feed yet, then one.
    assert_eq!(
        a.status().await.unwrap_err().kind(),
        io::ErrorKind::NotConnected
    );
    world.hub.set_status(crate::control::StatusCache::new());
    assert_eq!(a.status().await.unwrap(), Status::default());
}

#[test]
fn messages_survive_their_json_form() {
    for request in [
        Request::Resolve {
            npub: "npub1x".into(),
        },
        Request::Listen { port: 5000 },
        Request::Unlisten { port: 5000 },
        Request::Status,
    ] {
        assert_eq!(Request::from_json(&request.to_json()).unwrap(), request);
    }
    for response in [
        Response::Resolved {
            addr: R,
            registered: true,
        },
        Response::Listening { port: 1 },
        Response::Unlistened { port: 2 },
        Response::Status(Status {
            peers: vec![PeerView {
                npub: "npub1p".into(),
                node_addr_hex: "ab".into(),
                connected: true,
                transport: "ble".into(),
                srtt_ms: Some(12.5),
                display_name: "npub1p…".into(),
                last_seen_ms: 7,
                ..PeerView::default()
            }],
            error: Some("slow".into()),
            consecutive_failures: 2,
            ..Status::default()
        }),
        Response::error(io::ErrorKind::AddrInUse, "taken"),
    ] {
        assert_eq!(Response::from_json(&response.to_json()).unwrap(), response);
    }
    let grant = Grant {
        identity: LocalIdentity::from_parts("npub1me", H),
        block: 16384..=16639,
        listen: vec![5000],
    };
    assert_eq!(Grant::from_json(&grant.to_json()).unwrap(), grant);
    assert!(Request::from_json("{\"op\":\"rm -rf\"}").is_err());
}

/// Through the system-TUN bridge: the hub takes its apps' packets after the
/// netstack, and the TUN still gets the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_bridge_hands_the_hub_its_apps_packets() {
    let bridge = crate::tun::Bridge::new(crate::tun::NoHooks);
    let hub = {
        let bridge = bridge.clone();
        Hub::new(
            LocalIdentity::from_parts("npub1shared", H),
            ShareConfig::default(),
            Box::new(move |p| {
                bridge.to_mesh(p);
            }),
        )
    };
    assert!(bridge.set_share(hub.clone()));
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
    let (in_tx, in_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    bridge.install(out_tx, in_rx, 1143);

    let app = hub.attach().unwrap();
    let fd = app.fd.as_raw_fd();
    pipe::prepare(fd).unwrap();
    let port = *app.grant.block.start();
    let out = udp(at(H, port), at(R, 9), b"ping");
    assert!(pipe::send(fd, &out).unwrap());
    let sent = tokio::time::timeout(WAIT, out_rx.recv()).await.unwrap();
    assert_eq!(sent, Some(out));

    in_tx.send(udp(at(R, 9), at(H, port), b"pong")).unwrap();
    let mut buf = [0u8; 2048];
    let start = Instant::now();
    let n = loop {
        let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n > 0 {
            break n as usize;
        }
        assert!(start.elapsed() < WAIT, "no reply through the bridge");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(&buf[48..n], b"pong");
}
