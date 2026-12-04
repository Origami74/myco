//! The owner's side: [`Hub`], its clients and their ports.

use std::collections::HashMap;
use std::io;
use std::net::Ipv6Addr;
use std::ops::RangeInclusive;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak};

use super::pipe::{self, PumpHandle};
use super::{BoxFuture, Control, Grant, Request, Response};
use crate::control::StatusCache;
use crate::names::Registration;
use crate::netstack::{Egress, Netstack};
use crate::tun::Firewall;
use crate::LocalIdentity;

/// How the owner resolves a client's npub: the mesh address, and whether the
/// node was taught it. `None` for what is not an npub. [`Hub::new`] uses
/// [`crate::names::resolve`], the node's own responder.
pub type Resolver =
    Arc<dyn Fn(String) -> BoxFuture<'static, Option<(Ipv6Addr, Registration)>> + Send + Sync>;

/// How the hub divides the port space. [`ShareConfig::default`] fills it in.
#[derive(Clone, Debug)]
pub struct ShareConfig {
    /// Ports dial blocks are cut from. Below the kernel's ephemeral range
    /// (32768–60999) and the owner's netstack's (61001–65535).
    pub pool: RangeInclusive<u16>,
    /// Ports per client block: how many dials (and random UDP ports) one
    /// client can hold at once.
    pub block: u16,
    /// Ports a client may ask to listen on. Must not overlap [`Self::pool`]
    /// (a port in both is refused).
    pub listen: RangeInclusive<u16>,
    /// Most listen ports one client may hold.
    pub max_listen: usize,
    /// Most clients at once.
    pub max_clients: usize,
    /// Ports never handed out, in a block or to listen on: the ones the
    /// owner serves (Myco's link service, 4873). The owner's netstack's own
    /// listeners and UDP ports are never handed out either, reserved or not.
    pub reserved: Vec<u16>,
    /// Packets waiting for one client; more are dropped.
    pub queue: usize,
}

impl Default for ShareConfig {
    fn default() -> Self {
        Self {
            pool: 16384..=32767,
            block: 256,
            listen: 1024..=16383,
            max_listen: 8,
            max_clients: 16,
            reserved: Vec::new(),
            queue: 512,
        }
    }
}

/// See the [module docs](super). Cheap to clone; clones share one hub.
#[derive(Clone)]
pub struct Hub {
    inner: Arc<Inner>,
}

struct Inner {
    identity: LocalIdentity,
    config: ShareConfig,
    egress: Egress,
    table: RwLock<Table>,
    next_id: AtomicU64,
    resolver: RwLock<Resolver>,
    status: RwLock<Option<StatusCache>>,
    owner: RwLock<Option<Netstack>>,
    rejected: AtomicUsize,
    overflowed: AtomicUsize,
}

#[derive(Default)]
struct Table {
    clients: HashMap<u64, Entry>,
    /// Which client holds each block of the pool.
    blocks: Vec<Option<u64>>,
    /// Which client listens on each granted port.
    listening: HashMap<u16, u64>,
}

struct Entry {
    tx: SyncSender<Vec<u8>>,
    firewall: Firewall,
    block: RangeInclusive<u16>,
    listen: Vec<u16>,
    _pump: PumpHandle,
}

/// A client the owner has just attached: what to hand it, and the owner's
/// end of its control channel.
pub struct Attached {
    /// Its identity and ports.
    pub grant: Grant,
    /// The client's end of its packet pipe. Hand it over (on Android, as a
    /// `ParcelFileDescriptor`) and close it here.
    pub fd: OwnedFd,
    /// Answers its requests. Dropping the last clone disconnects it.
    pub handle: ClientHandle,
}

impl Hub {
    /// A hub for clients on `identity` (the node's), sending their packets to
    /// `egress` (the node's app-owned TUN; must not block).
    pub fn new(identity: LocalIdentity, config: ShareConfig, egress: Egress) -> Self {
        let blocks = if config.block == 0 {
            0
        } else {
            (usize::from(*config.pool.end()) + 1).saturating_sub(usize::from(*config.pool.start()))
                / usize::from(config.block)
        };
        let resolver: Resolver = Arc::new(|npub: String| {
            Box::pin(async move { crate::names::resolve(&format!("{npub}.fips")).await })
        });
        Self {
            inner: Arc::new(Inner {
                identity,
                config,
                egress,
                table: RwLock::new(Table {
                    blocks: vec![None; blocks],
                    ..Table::default()
                }),
                next_id: AtomicU64::new(1),
                resolver: RwLock::new(resolver),
                status: RwLock::new(None),
                owner: RwLock::new(None),
                rejected: AtomicUsize::new(0),
                overflowed: AtomicUsize::new(0),
            }),
        }
    }

    /// The owner's own netstack, whose ports are never handed out.
    pub fn set_owner_stack(&self, stack: Netstack) {
        *self.inner.owner.write().unwrap_or_else(|e| e.into_inner()) = Some(stack);
    }

    /// Where [`Request::Status`] is answered from.
    pub fn set_status(&self, status: StatusCache) {
        *self.inner.status.write().unwrap_or_else(|e| e.into_inner()) = Some(status);
    }

    /// Resolve npubs some other way than the node's responder (tests).
    pub fn set_resolver(&self, resolver: Resolver) {
        *self
            .inner
            .resolver
            .write()
            .unwrap_or_else(|e| e.into_inner()) = resolver;
    }

    /// The identity every client shares today.
    pub fn identity(&self) -> &LocalIdentity {
        &self.inner.identity
    }

    /// Clients attached now.
    pub fn clients(&self) -> usize {
        self.inner.read().clients.len()
    }

    /// Packets from clients dropped for a source they may not use, or a
    /// kind of packet they may not send.
    pub fn rejected(&self) -> usize {
        self.inner.rejected.load(Ordering::Relaxed)
    }

    /// Packets for clients dropped because their queue was full.
    pub fn overflowed(&self) -> usize {
        self.inner.overflowed.load(Ordering::Relaxed)
    }

    /// Attach a client: a block of ports, a pipe, and a handle for its
    /// requests. Fails with [`io::ErrorKind::OutOfMemory`] at
    /// [`ShareConfig::max_clients`], and [`io::ErrorKind::AddrNotAvailable`]
    /// with no free block.
    pub fn attach(&self) -> io::Result<Attached> {
        let inner = &self.inner;
        let (ours, theirs) = pipe::packet_pair()?;
        let id = inner.next_id.fetch_add(1, Ordering::Relaxed);
        let mut table = inner.write();
        if table.clients.len() >= inner.config.max_clients {
            return Err(io::Error::new(
                io::ErrorKind::OutOfMemory,
                "too many clients on this node",
            ));
        }
        let index = (0..table.blocks.len())
            .find(|&i| table.blocks[i].is_none() && inner.block_free(&inner.block_at(i)))
            .ok_or_else(|| io::Error::new(io::ErrorKind::AddrNotAvailable, "no free port block"))?;
        let block = inner.block_at(index);
        let (tx, rx) = sync_channel(inner.config.queue.max(1));
        let (rx_hub, closed_hub) = (Arc::downgrade(inner), Arc::downgrade(inner));
        let pump = pipe::spawn(
            "fips-share",
            ours,
            move |packet| {
                if let Some(inner) = rx_hub.upgrade() {
                    inner.client_sent(id, packet);
                }
            },
            rx,
            move || {
                if let Some(inner) = closed_hub.upgrade() {
                    tracing::info!(client = id, "share client closed its pipe");
                    inner.release(id);
                }
            },
        )?;
        table.blocks[index] = Some(id);
        table.clients.insert(
            id,
            Entry {
                tx,
                firewall: Firewall::new(),
                block: block.clone(),
                listen: Vec::new(),
                _pump: pump,
            },
        );
        drop(table);
        tracing::info!(client = id, ?block, "share client attached");
        Ok(Attached {
            grant: Grant {
                identity: inner.identity.clone(),
                block,
                listen: Vec::new(),
            },
            fd: theirs,
            handle: ClientHandle {
                inner: Arc::new(HandleInner {
                    hub: Arc::downgrade(inner),
                    id,
                }),
            },
        })
    }

    /// Take an inbound packet from the node if it is a client's; hand it back
    /// if not, for the system TUN. Offer it only what the owner's netstack did
    /// not [claim](Netstack::claims). Never blocks.
    pub fn offer(&self, packet: Vec<u8>) -> Result<(), Vec<u8>> {
        self.inner.offer(packet)
    }
}

impl Inner {
    fn read(&self) -> RwLockReadGuard<'_, Table> {
        self.table.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> RwLockWriteGuard<'_, Table> {
        self.table.write().unwrap_or_else(|e| e.into_inner())
    }

    fn block_at(&self, index: usize) -> RangeInclusive<u16> {
        let start = *self.config.pool.start() + (index as u16) * self.config.block;
        start..=start + (self.config.block - 1)
    }

    /// The pool's block for `port`, if it is in one.
    fn block_of(&self, port: u16) -> Option<usize> {
        if self.config.block == 0 || !self.config.pool.contains(&port) {
            return None;
        }
        Some(usize::from(
            (port - *self.config.pool.start()) / self.config.block,
        ))
    }

    fn owner_holds(&self, port: u16) -> bool {
        self.owner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|stack| stack.holds_port(port))
    }

    /// No reserved or owner-held port in `block`.
    fn block_free(&self, block: &RangeInclusive<u16>) -> bool {
        !self.config.reserved.iter().any(|p| block.contains(p))
            && !block.clone().any(|p| self.owner_holds(p))
    }

    /// The client that holds `port`, by block or by listen grant.
    fn holder(&self, table: &Table, port: u16) -> Option<u64> {
        match self.block_of(port) {
            Some(i) => table.blocks.get(i).copied().flatten(),
            None => table.listening.get(&port).copied(),
        }
    }

    /// client → node, if the client may send it.
    fn client_sent(&self, id: u64, packet: Vec<u8>) {
        let table = self.read();
        let Some(entry) = table.clients.get(&id) else {
            return;
        };
        if !self.may_send(entry, &packet) {
            self.rejected.fetch_add(1, Ordering::Relaxed);
            return;
        }
        entry.firewall.note_outbound(&packet);
        drop(table);
        (self.egress)(packet);
    }

    /// From the shared address, to the mesh, from one of the client's own
    /// ports: TCP, UDP, or a ping.
    fn may_send(&self, entry: &Entry, packet: &[u8]) -> bool {
        if packet.len() < 48 || packet[0] >> 4 != 6 {
            return false;
        }
        if packet[8..24] != self.identity.addr().octets() || packet[24] != 0xfd {
            return false;
        }
        match packet[6] {
            6 | 17 => {
                let sport = u16::from_be_bytes([packet[40], packet[41]]);
                entry.block.contains(&sport) || entry.listen.contains(&sport)
            }
            58 => packet[40] == 128,
            _ => false,
        }
    }

    fn offer(&self, packet: Vec<u8>) -> Result<(), Vec<u8>> {
        if packet.len() < 48
            || packet[0] >> 4 != 6
            || packet[24..40] != self.identity.addr().octets()
        {
            return Err(packet);
        }
        let table = self.read();
        match packet[6] {
            6 | 17 => {
                let dport = u16::from_be_bytes([packet[42], packet[43]]);
                let Some(entry) = self
                    .holder(&table, dport)
                    .and_then(|id| table.clients.get(&id))
                else {
                    return Err(packet);
                };
                // The port is the client's, so no one else's: a packet its
                // firewall refuses is dropped here.
                if entry.firewall.allow_inbound(&packet) {
                    self.deliver(entry, packet);
                }
                Ok(())
            }
            // Echo replies and errors go to the client whose flow they are
            // about; its firewall knows. Echo requests are the owner's.
            58 if packet[40] != 128 => {
                match table
                    .clients
                    .values()
                    .find(|e| e.firewall.allow_inbound(&packet))
                {
                    Some(entry) => {
                        self.deliver(entry, packet);
                        Ok(())
                    }
                    None => Err(packet),
                }
            }
            _ => Err(packet),
        }
    }

    fn deliver(&self, entry: &Entry, packet: Vec<u8>) {
        match entry.tx.try_send(packet) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.overflowed.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Forget a client and free its ports. Its pump stops with the entry.
    fn release(&self, id: u64) {
        let mut table = self.write();
        let Some(entry) = table.clients.remove(&id) else {
            return;
        };
        for slot in table.blocks.iter_mut() {
            if *slot == Some(id) {
                *slot = None;
            }
        }
        table.listening.retain(|_, holder| *holder != id);
        drop(table);
        drop(entry);
        tracing::info!(client = id, "share client released");
    }

    fn listen(&self, id: u64, port: u16) -> Response {
        use io::ErrorKind::*;
        if port < 1024 || !self.config.listen.contains(&port) || self.block_of(port).is_some() {
            return Response::error(
                PermissionDenied,
                format!(
                    "port {port} is outside the listen range {:?}",
                    self.config.listen
                ),
            );
        }
        if self.config.reserved.contains(&port) || self.owner_holds(port) {
            return Response::error(AddrInUse, format!("port {port} is the owner's"));
        }
        let mut table = self.write();
        match table.listening.get(&port) {
            Some(holder) if *holder == id => return Response::Listening { port },
            Some(_) => return Response::error(AddrInUse, format!("port {port} is taken")),
            None => {}
        }
        let max = self.config.max_listen;
        let Some(entry) = table.clients.get_mut(&id) else {
            return Response::error(NotConnected, "client is not attached");
        };
        if entry.listen.len() >= max {
            return Response::error(OutOfMemory, format!("at most {max} listen ports"));
        }
        entry.listen.push(port);
        entry.firewall.set_allowed_ports(&entry.listen);
        table.listening.insert(port, id);
        Response::Listening { port }
    }

    fn unlisten(&self, id: u64, port: u16) -> Response {
        let mut table = self.write();
        if table.listening.get(&port) == Some(&id) {
            table.listening.remove(&port);
            if let Some(entry) = table.clients.get_mut(&id) {
                entry.listen.retain(|p| *p != port);
                entry.firewall.set_allowed_ports(&entry.listen);
            }
        }
        Response::Unlistened { port }
    }

    async fn handle(&self, id: u64, request: Request) -> Response {
        use io::ErrorKind::*;
        if !self.read().clients.contains_key(&id) {
            return Response::error(NotConnected, "client is not attached");
        }
        match request {
            Request::Resolve { npub } => {
                let resolver = self
                    .resolver
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                match resolver(npub).await {
                    None => Response::error(InvalidInput, "not an npub"),
                    Some((_, Registration::NoResponder)) => {
                        Response::error(NotConnected, crate::names::NotReady.to_string())
                    }
                    Some((addr, registration)) => Response::Resolved {
                        addr,
                        registered: registration == Registration::Registered,
                    },
                }
            }
            Request::Listen { port } => self.listen(id, port),
            Request::Unlisten { port } => self.unlisten(id, port),
            Request::Status => {
                let status = self.status.read().unwrap_or_else(|e| e.into_inner());
                match status.as_ref() {
                    Some(cache) => Response::Status((*cache.snapshot()).clone()),
                    None => Response::error(NotConnected, "no status feed"),
                }
            }
        }
    }
}

/// The owner's end of one client's control channel. Cheap to clone; the
/// client is disconnected when the last clone is dropped, or at once by
/// [`Self::disconnect`].
#[derive(Clone)]
pub struct ClientHandle {
    inner: Arc<HandleInner>,
}

struct HandleInner {
    hub: Weak<Inner>,
    id: u64,
}

impl Drop for HandleInner {
    fn drop(&mut self) {
        if let Some(hub) = self.hub.upgrade() {
            hub.release(self.id);
        }
    }
}

impl ClientHandle {
    /// The client's number on this hub, for logs.
    pub fn id(&self) -> u64 {
        self.inner.id
    }

    /// Whether the client is still attached.
    pub fn is_attached(&self) -> bool {
        self.inner
            .hub
            .upgrade()
            .is_some_and(|hub| hub.read().clients.contains_key(&self.inner.id))
    }

    /// The client's ports as they stand.
    pub fn grant(&self) -> Option<Grant> {
        let hub = self.inner.hub.upgrade()?;
        let table = hub.read();
        let entry = table.clients.get(&self.inner.id)?;
        Some(Grant {
            identity: hub.identity.clone(),
            block: entry.block.clone(),
            listen: entry.listen.clone(),
        })
    }

    /// Release the client's ports and close its pipe now.
    pub fn disconnect(&self) {
        if let Some(hub) = self.inner.hub.upgrade() {
            hub.release(self.inner.id);
        }
    }

    /// Answer one request.
    pub async fn handle(&self, request: Request) -> Response {
        match self.inner.hub.upgrade() {
            Some(hub) => hub.handle(self.inner.id, request).await,
            None => Response::error(io::ErrorKind::NotConnected, "the node is gone"),
        }
    }

    /// Answer one request in its JSON form ([`Request::to_json`]), in the
    /// JSON form of the response.
    pub async fn handle_json(&self, request: &str) -> String {
        match Request::from_json(request) {
            Ok(request) => self.handle(request).await.to_json(),
            Err(e) => Response::error(e.kind(), e.to_string()).to_json(),
        }
    }
}

impl Control for ClientHandle {
    fn call(&self, request: Request) -> BoxFuture<'_, io::Result<Response>> {
        Box::pin(async move { Ok(self.handle(request).await) })
    }
}
