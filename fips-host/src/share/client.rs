//! The client's side: a [`Netstack`] over the pipe the owner handed it.

use std::io;
use std::net::{Ipv6Addr, SocketAddrV6};
use std::ops::RangeInclusive;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::Arc;

use super::pipe::{self, PumpHandle};
use super::{Control, Grant, Request, Response};
use crate::control::Status;
use crate::netstack::{Config, Netstack, TcpListener, TcpStream, UdpSocket};
use crate::LocalIdentity;

/// Packets waiting to be written to the pipe; more are dropped (TCP sends
/// them again).
const QUEUE: usize = 1024;

/// An app on another app's node. Its sockets act for [`Self::identity`],
/// take their local ports from the owner's grant, and reach the mesh through
/// the owner. Dropping it closes the pipe, and the owner releases its ports.
pub struct Client {
    stack: Netstack,
    identity: LocalIdentity,
    block: RangeInclusive<u16>,
    control: Arc<dyn Control>,
    closed: Arc<AtomicBool>,
    _pump: PumpHandle,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("identity", &self.identity)
            .field("block", &self.block)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// Start a client on the owner's `grant` and the pipe `fd` it handed
    /// over, asking `control` for names, ports and status. The netstack runs
    /// on `handle`'s runtime with its defaults, but dials from the grant's
    /// block.
    pub fn start(
        grant: Grant,
        fd: OwnedFd,
        control: Arc<dyn Control>,
        handle: &tokio::runtime::Handle,
    ) -> io::Result<Self> {
        let config = Config {
            ephemeral: grant.block.clone(),
            ..Config::new(grant.identity.addr())
        };
        Self::start_with(grant, fd, control, config, handle)
    }

    /// [`Self::start`] with the netstack's shape given. Its address and
    /// ephemeral range are the grant's, whatever `config` says.
    pub fn start_with(
        grant: Grant,
        fd: OwnedFd,
        control: Arc<dyn Control>,
        mut config: Config,
        handle: &tokio::runtime::Handle,
    ) -> io::Result<Self> {
        pipe::prepare(fd.as_raw_fd())?;
        config.addr = grant.identity.addr();
        config.ephemeral = grant.block.clone();
        let (tx, rx) = sync_channel::<Vec<u8>>(QUEUE);
        let stack = Netstack::start(
            config,
            Box::new(move |packet| {
                let _ = tx.try_send(packet);
            }),
            handle,
        );
        let closed = Arc::new(AtomicBool::new(false));
        let pump = {
            let stack = stack.clone();
            let closed = closed.clone();
            pipe::spawn(
                "fips-client",
                fd,
                move |packet| {
                    let _ = stack.offer(packet);
                },
                rx,
                move || {
                    tracing::info!("the node's owner closed the pipe");
                    closed.store(true, Ordering::SeqCst);
                },
            )?
        };
        Ok(Self {
            stack,
            identity: grant.identity,
            block: grant.block,
            control,
            closed,
            _pump: pump,
        })
    }

    /// Who this client is on the mesh.
    pub fn identity(&self) -> &LocalIdentity {
        &self.identity
    }

    /// The netstack, for anything the calls below do not cover. Its sockets
    /// must be opened as [`Self::identity`].
    pub fn stack(&self) -> &Netstack {
        &self.stack
    }

    /// The ports dials come from.
    pub fn block(&self) -> RangeInclusive<u16> {
        self.block.clone()
    }

    /// Whether the owner has closed the pipe (stopped, or let this client go).
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    async fn ask(&self, request: Request) -> io::Result<Response> {
        self.control.call(request).await?.into_result()
    }

    /// The mesh address of `npub`, which the owner has registered with its
    /// node so a dial finds a route.
    pub async fn resolve(&self, npub: &str) -> io::Result<Ipv6Addr> {
        match self
            .ask(Request::Resolve {
                npub: npub.to_string(),
            })
            .await?
        {
            Response::Resolved { addr, .. } => Ok(addr),
            other => Err(unexpected(other)),
        }
    }

    /// A TCP connection to `port` on the node `npub`, resolved through the
    /// owner.
    pub async fn connect(&self, npub: &str, port: u16) -> io::Result<TcpStream> {
        let addr = self.resolve(npub).await?;
        self.stack
            .connect(&self.identity, SocketAddrV6::new(addr, port, 0, 0))
            .await
    }

    /// Ask the owner for `port`, then listen on it.
    pub async fn listen(&self, port: u16) -> io::Result<TcpListener> {
        self.grant_port(port).await?;
        self.stack.bind(&self.identity, port)
    }

    /// A UDP socket: on a random port of the block for `0`, else on `port`
    /// once the owner has granted it.
    pub async fn bind_udp(&self, port: u16) -> io::Result<UdpSocket> {
        if port != 0 && !self.block.contains(&port) {
            self.grant_port(port).await?;
        }
        self.stack.bind_udp(&self.identity, port)
    }

    /// Give back a port [`Self::listen`] or [`Self::bind_udp`] was granted.
    /// Drop its sockets first.
    pub async fn unlisten(&self, port: u16) -> io::Result<()> {
        self.ask(Request::Unlisten { port }).await.map(drop)
    }

    /// The owner's node's status.
    pub async fn status(&self) -> io::Result<Status> {
        match self.ask(Request::Status).await? {
            Response::Status(status) => Ok(status),
            other => Err(unexpected(other)),
        }
    }

    async fn grant_port(&self, port: u16) -> io::Result<()> {
        match self.ask(Request::Listen { port }).await? {
            Response::Listening { .. } => Ok(()),
            other => Err(unexpected(other)),
        }
    }
}

fn unexpected(response: Response) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("unexpected answer from the node's owner: {response:?}"),
    )
}
