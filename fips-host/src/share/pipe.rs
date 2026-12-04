//! The packet pipe between an owner and one client: a Unix socketpair that
//! keeps message boundaries, one IPv6 packet per message, and the two native
//! threads that move packets across one end of it.
//!
//! On Linux and Android the pair is `SOCK_SEQPACKET`: ordered, reliable, and
//! a closed peer reads as end of file. macOS has no `SOCK_SEQPACKET` for Unix
//! sockets, so there (host tests and desktop builds) it is `SOCK_DGRAM`, where
//! a closed peer reads as `ECONNRESET`. Both read as "the other side is gone".
//!
//! Both ends are non-blocking. The reader polls with a timeout so it notices
//! a stop; the writer drops a packet it cannot write within
//! [`WRITE_WAIT_MS`], as a full link drops it anyway. So a peer that stops
//! reading costs its own writer thread a few milliseconds per packet and
//! nothing else.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;

/// How often a waiting thread looks at its stop flag.
const POLL_MS: i32 = 250;

/// How long a write may wait for room before its packet is dropped.
pub(crate) const WRITE_WAIT_MS: i32 = 50;

/// Largest message read. The pipe carries mesh packets of at most a node's
/// IPv6 MTU; anything longer is truncated by the kernel and then dropped.
const READ_BUF: usize = 2048;

/// Socket buffer each end asks for, so a burst does not stall on the
/// platform's small default for datagram sockets.
const SOCK_BUF: libc::c_int = 256 * 1024;

/// A connected pair of packet sockets: `(owner's end, client's end)`. Both
/// non-blocking and close-on-exec.
pub fn packet_pair() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let kind = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let kind = libc::SOCK_DGRAM;
    // SAFETY: `fds` has room for the two descriptors socketpair writes.
    if unsafe { libc::socketpair(libc::AF_UNIX, kind, 0, fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: socketpair succeeded, so both are fresh descriptors we own.
    let (a, b) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for fd in [&a, &b] {
        prepare(fd.as_raw_fd())?;
    }
    Ok((a, b))
}

/// Make an end of a pipe ready for [`spawn`]: non-blocking, close-on-exec,
/// generous buffers, and no `SIGPIPE` where the platform has the option. Also
/// for an fd that arrived from elsewhere (a client's end, over Binder).
pub fn prepare(fd: RawFd) -> io::Result<()> {
    // SAFETY: plain fcntl/setsockopt calls on a descriptor the caller owns.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        for opt in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
            // Best effort: the kernel caps it, and a smaller buffer only
            // means more drops under load.
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                opt,
                (&SOCK_BUF as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        {
            let on: libc::c_int = 1;
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&on as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
const SEND_FLAGS: libc::c_int = libc::MSG_NOSIGNAL;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const SEND_FLAGS: libc::c_int = 0;

/// What one poll found.
enum Ready {
    Yes,
    Timeout,
    /// The descriptor reports an error or hang-up.
    Gone,
}

fn wait(fd: RawFd, events: libc::c_short, timeout_ms: i32) -> Ready {
    let mut pfd = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    // SAFETY: one valid pollfd.
    let n = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if n == 0 {
        return Ready::Timeout;
    }
    if n < 0 {
        return if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            Ready::Timeout
        } else {
            Ready::Gone
        };
    }
    if pfd.revents & events != 0 {
        Ready::Yes
    } else if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
        Ready::Gone
    } else {
        Ready::Timeout
    }
}

/// Send one packet, waiting up to [`WRITE_WAIT_MS`] for room. `Ok(false)`:
/// dropped for lack of room. `Err`: the other side is gone.
pub(crate) fn send(fd: RawFd, packet: &[u8]) -> io::Result<bool> {
    let mut waited = false;
    loop {
        // SAFETY: `packet` is valid for its length.
        let n = unsafe { libc::send(fd, packet.as_ptr().cast(), packet.len(), SEND_FLAGS) };
        if n >= 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) => continue,
            // A datagram socket on macOS reports a full peer as ENOBUFS and
            // may poll writable regardless: wait once, by the clock.
            Some(libc::EAGAIN) | Some(libc::ENOBUFS) if !waited => {
                waited = true;
                if err.raw_os_error() == Some(libc::ENOBUFS) {
                    std::thread::sleep(Duration::from_millis(WRITE_WAIT_MS as u64));
                } else if let Ready::Gone = wait(fd, libc::POLLOUT, WRITE_WAIT_MS) {
                    return Err(io::Error::from(io::ErrorKind::BrokenPipe));
                }
            }
            Some(libc::EAGAIN) | Some(libc::ENOBUFS) => return Ok(false),
            // Too big for the socket: this packet, not the pipe.
            Some(libc::EMSGSIZE) => return Ok(false),
            _ => return Err(err),
        }
    }
}

/// Moves packets across one end of a pipe until stopped or the other side
/// goes: a reader thread hands each packet read to `inbound`; a writer
/// thread writes what arrives on `outbound`. `closed` runs once, when the
/// reader ends for any reason other than [`PumpHandle::stop`].
pub(crate) struct PumpHandle {
    stop: Arc<AtomicBool>,
}

impl PumpHandle {
    /// Ask both threads to end; they do within [`POLL_MS`].
    pub(crate) fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

impl Drop for PumpHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(crate) fn spawn(
    name: &str,
    fd: OwnedFd,
    inbound: impl Fn(Vec<u8>) + Send + 'static,
    outbound: Receiver<Vec<u8>>,
    closed: impl FnOnce() + Send + 'static,
) -> io::Result<PumpHandle> {
    let fd = Arc::new(fd);
    let stop = Arc::new(AtomicBool::new(false));
    {
        let (fd, stop) = (fd.clone(), stop.clone());
        std::thread::Builder::new()
            .name(format!("{name}-rx"))
            .spawn(move || {
                read_loop(fd.as_raw_fd(), &stop, inbound);
                let stopped = stop.swap(true, Ordering::SeqCst);
                if !stopped {
                    closed();
                }
            })?;
    }
    {
        let (fd, stop) = (fd.clone(), stop.clone());
        std::thread::Builder::new()
            .name(format!("{name}-tx"))
            .spawn(move || write_loop(fd.as_raw_fd(), &stop, outbound))?;
    }
    Ok(PumpHandle { stop })
}

fn read_loop(fd: RawFd, stop: &AtomicBool, inbound: impl Fn(Vec<u8>)) {
    let mut buf = vec![0u8; READ_BUF];
    while !stop.load(Ordering::SeqCst) {
        match wait(fd, libc::POLLIN, POLL_MS) {
            Ready::Timeout => continue,
            Ready::Gone => return,
            Ready::Yes => {}
        }
        loop {
            // SAFETY: `buf` is valid for its length.
            let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
            if n > 0 {
                let n = n as usize;
                if n < buf.len() {
                    inbound(buf[..n].to_vec());
                }
                continue;
            }
            if n == 0 {
                return; // end of file: the other side closed
            }
            match io::Error::last_os_error().raw_os_error() {
                Some(libc::EAGAIN) => break,
                Some(libc::EINTR) => continue,
                _ => return,
            }
        }
    }
}

fn write_loop(fd: RawFd, stop: &AtomicBool, outbound: Receiver<Vec<u8>>) {
    while !stop.load(Ordering::SeqCst) {
        match outbound.recv_timeout(Duration::from_millis(POLL_MS as u64)) {
            Ok(packet) => {
                if send(fd, &packet).is_err() {
                    // The reader sees the same and reports it.
                    return;
                }
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}
