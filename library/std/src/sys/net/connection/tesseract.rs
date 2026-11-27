//! Sockets over the `net` service (`os:net/net.network`). There are no
//! sockets in the kernel: a TCP connection is a channel carrying its
//! bytes (in messages of any size), a listener a channel of accepted
//! connections (a `peer` record and the connection's channel each), a UDP
//! socket a channel of `datagram` records. `net` checks each program's
//! grants; std just asks.
//!
//! Not here: the local address of a connection (the service doesn't say),
//! half-closing (shutting down writing closes the whole connection),
//! socket options beyond timeouts and non-blocking mode.

use crate::fmt;
use crate::io::{self, BorrowedCursor, IoSlice, IoSliceMut};
use crate::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, ToSocketAddrs};
use crate::sync::Mutex;
use crate::sync::atomic::{AtomicBool, Ordering};
use crate::sys::ipc::{Channel, Handle, Reader, Reply, Writer, keep};
use crate::sys::services::Service;
use crate::sys::unsupported;
use crate::time::{Duration, Instant};
use tesseract_abi::{Status, signals};

static NET: Service = Service::new("net");

// Methods of `os:net/net.network`.
const LOOKUP: u32 = 2;
const CONNECT: u32 = 3;
const UDP: u32 = 5;
const LISTEN: u32 = 6;

/// Bytes per message sent on a connection.
const CHUNK: usize = 32 * 1024;

fn net_error(code: u32) -> io::Error {
    use io::ErrorKind::*;
    match code {
        0 => io::const_error!(NetworkDown, "no network"),
        1 => io::const_error!(NotFound, "the name doesn't resolve"),
        2 => io::const_error!(ConnectionRefused, "connection refused"),
        3 => io::const_error!(HostUnreachable, "unreachable"),
        4 => io::const_error!(TimedOut, "timed out"),
        5 => io::const_error!(InvalidInput, "invalid name or address"),
        6 => io::const_error!(PermissionDenied, "this program may not do that"),
        7 => io::const_error!(QuotaExceeded, "too many connections"),
        8 => io::const_error!(AddrInUse, "the port is taken"),
        _ => io::const_error!(Uncategorized, "unknown network error"),
    }
}

fn status_error(s: Status) -> io::Error {
    match s {
        Status::PeerClosed => io::const_error!(io::ErrorKind::BrokenPipe, "the connection is closed"),
        Status::TimedOut => io::const_error!(io::ErrorKind::TimedOut, "timed out"),
        s => crate::sys::ipc::io_error(s),
    }
}

/// `result<T, net-error>` from a reply.
fn result<T>(reply: Reply, f: impl FnOnce(&mut Reader<'_>) -> io::Result<T>) -> io::Result<(T, Reply)> {
    let mut r = reply.reader();
    if r.tag()? {
        return Err(net_error(r.u32()?));
    }
    let v = f(&mut r)?;
    Ok((v, reply))
}

/// A channel from a reply (its handle at `raw`).
fn channel_from(mut reply: Reply, raw: u32) -> Channel {
    Channel(keep(&mut reply, raw))
}

fn timeout_ms(t: Option<Duration>) -> u64 {
    crate::sys::futex::timeout_ms(t)
}

fn parse_ip(s: &str) -> io::Result<IpAddr> {
    s.parse().map_err(|_| io::const_error!(io::ErrorKind::InvalidData, "the network service sent a bad address"))
}

fn ip_text(addr: &SocketAddr) -> String {
    addr.ip().to_string()
}

/// Wait for a message on `ch` (honoring non-blocking mode and a timeout).
fn next_message(ch: &Channel, nonblocking: bool, timeout: Option<Duration>) -> io::Result<Option<crate::sys::ipc::Message>> {
    // The kernel counts waits in ticks and may end one early: the deadline
    // is checked here.
    let deadline = timeout.and_then(|t| Instant::now().checked_add(t));
    loop {
        match ch.try_recv() {
            Ok(m) => return Ok(Some(m)),
            Err(Status::PeerClosed) => return Ok(None),
            Err(Status::ShouldWait) if nonblocking => return Err(io::const_error!(io::ErrorKind::WouldBlock, "nothing to read yet")),
            Err(Status::ShouldWait) => {
                let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
                if left == Some(Duration::ZERO) {
                    return Err(io::const_error!(io::ErrorKind::TimedOut, "timed out"));
                }
                match ch.0.wait(signals::READABLE | signals::PEER_CLOSED, timeout_ms(left)) {
                    Ok(_) | Err(Status::TimedOut) => {}
                    Err(s) => return Err(status_error(s)),
                }
            }
            Err(s) => return Err(status_error(s)),
        }
    }
}

/// Send one message, waiting while the queue is full (there's no
/// writable signal: sleep a little and retry).
fn send_message(ch: &Channel, bytes: &[u8], nonblocking: bool, timeout: Option<Duration>) -> io::Result<()> {
    let start = Instant::now();
    loop {
        match ch.send(bytes, &[]) {
            Ok(()) => return Ok(()),
            Err(Status::ShouldWait) if nonblocking => return Err(io::const_error!(io::ErrorKind::WouldBlock, "the connection's queue is full")),
            Err(Status::ShouldWait) => {
                if timeout.is_some_and(|t| start.elapsed() >= t) {
                    return Err(io::const_error!(io::ErrorKind::TimedOut, "timed out"));
                }
                crate::thread::sleep(Duration::from_millis(1));
            }
            Err(s) => return Err(status_error(s)),
        }
    }
}

struct Options {
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
}

pub struct TcpStream {
    /// Closed early by `shutdown` (then `closed`), else when dropped.
    ch: crate::mem::ManuallyDrop<Channel>,
    closed: AtomicBool,
    peer: SocketAddr,
    /// Bytes of a message not read yet, from where.
    pending: Mutex<(Vec<u8>, usize)>,
    options: Mutex<Options>,
    nonblocking: AtomicBool,
    read_closed: AtomicBool,
    /// A write found the other side gone (it said all it had and closed).
    peer_gone: AtomicBool,
}

impl TcpStream {
    fn connect_one(addr: &SocketAddr) -> io::Result<TcpStream> {
        let reply = NET.call(CONNECT, |w| {
            w.str(&ip_text(addr));
            w.u16(addr.port());
        })?;
        let (raw, reply) = result(reply, |r| r.handle())?;
        Ok(TcpStream::from_channel(channel_from(reply, raw), *addr))
    }

    fn from_channel(ch: Channel, peer: SocketAddr) -> TcpStream {
        TcpStream {
            ch: crate::mem::ManuallyDrop::new(ch),
            closed: AtomicBool::new(false),
            peer,
            pending: Mutex::new((Vec::new(), 0)),
            options: Mutex::new(Options { read_timeout: None, write_timeout: None }),
            nonblocking: AtomicBool::new(false),
            read_closed: AtomicBool::new(false),
            peer_gone: AtomicBool::new(false),
        }
    }

    pub fn connect<A: ToSocketAddrs>(addr: A) -> io::Result<TcpStream> {
        super::each_addr(addr, TcpStream::connect_one)
    }

    pub fn connect_timeout(addr: &SocketAddr, _timeout: Duration) -> io::Result<TcpStream> {
        // The service times connections out itself.
        TcpStream::connect_one(addr)
    }

    pub fn set_read_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        if t == Some(Duration::ZERO) {
            return Err(io::Error::ZERO_TIMEOUT);
        }
        self.options.lock().unwrap().read_timeout = t;
        Ok(())
    }

    pub fn set_write_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        if t == Some(Duration::ZERO) {
            return Err(io::Error::ZERO_TIMEOUT);
        }
        self.options.lock().unwrap().write_timeout = t;
        Ok(())
    }

    pub fn read_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(self.options.lock().unwrap().read_timeout)
    }

    pub fn write_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(self.options.lock().unwrap().write_timeout)
    }

    fn read_inner(&self, buf: &mut [u8], consume: bool) -> io::Result<usize> {
        if self.read_closed.load(Ordering::Relaxed) || self.closed.load(Ordering::Relaxed) || buf.is_empty() {
            return Ok(0);
        }
        let mut pending = self.pending.lock().unwrap();
        if pending.1 >= pending.0.len() {
            let timeout = self.options.lock().unwrap().read_timeout;
            match next_message(&self.ch, self.nonblocking.load(Ordering::Relaxed), timeout)? {
                Some(mut m) => {
                    m.close_handles();
                    *pending = (crate::mem::take(&mut m.bytes), 0);
                }
                // The other side closed: the end of the stream.
                None => return Ok(0),
            }
        }
        let (data, at) = &mut *pending;
        let n = buf.len().min(data.len() - *at);
        buf[..n].copy_from_slice(&data[*at..*at + n]);
        if consume {
            *at += n;
        }
        Ok(n)
    }

    pub fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_inner(buf, false)
    }

    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_inner(buf, true)
    }

    pub fn read_buf(&self, cursor: BorrowedCursor<'_>) -> io::Result<()> {
        crate::io::default_read_buf(|buf| self.read(buf), cursor)
    }

    pub fn read_vectored(&self, bufs: &mut [IoSliceMut<'_>]) -> io::Result<usize> {
        crate::io::default_read_vectored(|b| self.read(b), bufs)
    }

    pub fn is_read_vectored(&self) -> bool {
        false
    }

    pub fn write(&self, buf: &[u8]) -> io::Result<usize> {
        let data = &buf[..buf.len().min(CHUNK)];
        if data.is_empty() {
            return Ok(0);
        }
        if self.closed.load(Ordering::Relaxed) {
            return Err(io::const_error!(io::ErrorKind::BrokenPipe, "the connection was shut down"));
        }
        let timeout = self.options.lock().unwrap().write_timeout;
        match send_message(&self.ch, data, self.nonblocking.load(Ordering::Relaxed), timeout) {
            // The other side closed (net closes the channel after its last
            // bytes). As in TCP, writing after that works once, the bytes
            // lost, and fails after; what it sent can still be read.
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe && !self.peer_gone.swap(true, Ordering::Relaxed) => Ok(data.len()),
            Err(e) => Err(e),
            Ok(()) => Ok(data.len()),
        }
    }

    pub fn write_vectored(&self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        crate::io::default_write_vectored(|b| self.write(b), bufs)
    }

    pub fn is_write_vectored(&self) -> bool {
        false
    }

    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.peer)
    }

    pub fn socket_addr(&self) -> io::Result<SocketAddr> {
        unsupported()
    }

    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        match how {
            Shutdown::Read => self.read_closed.store(true, Ordering::Relaxed),
            // No half-close: closing for writing closes the connection.
            Shutdown::Write | Shutdown::Both => {
                if !self.closed.swap(true, Ordering::AcqRel) {
                    // Closing our end closes the connection. A call still
                    // using the handle in another thread fails cleanly
                    // (handles carry a generation).
                    // SAFETY: our handle, closed once (`closed`).
                    unsafe { crate::sys::syscall::call(tesseract_abi::Syscall::HandleDrop, [self.ch.0.raw() as u64, 0, 0, 0, 0, 0]) };
                }
            }
        }
        Ok(())
    }

    pub fn duplicate(&self) -> io::Result<TcpStream> {
        unsupported()
    }

    pub fn set_linger(&self, _: Option<Duration>) -> io::Result<()> {
        unsupported()
    }

    pub fn linger(&self) -> io::Result<Option<Duration>> {
        Ok(None)
    }

    pub fn set_keepalive(&self, _: bool) -> io::Result<()> {
        unsupported()
    }

    pub fn keepalive(&self) -> io::Result<bool> {
        Ok(false)
    }

    pub fn set_nodelay(&self, _: bool) -> io::Result<()> {
        // The service never delays (no Nagle).
        Ok(())
    }

    pub fn nodelay(&self) -> io::Result<bool> {
        Ok(true)
    }

    pub fn set_ttl(&self, _: u32) -> io::Result<()> {
        unsupported()
    }

    pub fn ttl(&self) -> io::Result<u32> {
        unsupported()
    }

    pub fn take_error(&self) -> io::Result<Option<io::Error>> {
        Ok(None)
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.nonblocking.store(nonblocking, Ordering::Relaxed);
        Ok(())
    }
}

impl Drop for TcpStream {
    fn drop(&mut self) {
        if !*self.closed.get_mut() {
            // SAFETY: dropped once, here.
            unsafe { crate::mem::ManuallyDrop::drop(&mut self.ch) };
        }
    }
}

impl fmt::Debug for TcpStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TcpStream").field("peer", &self.peer).finish()
    }
}

/// A `peer` record: an address and a port.
fn peer(r: &mut Reader<'_>) -> io::Result<SocketAddr> {
    r.record(|r| {
        let ip = parse_ip(&r.string()?)?;
        Ok(SocketAddr::new(ip, r.u16()?))
    })
}

pub struct TcpListener {
    ch: Channel,
    local: SocketAddr,
    nonblocking: AtomicBool,
}

impl TcpListener {
    pub fn bind<A: ToSocketAddrs>(addr: A) -> io::Result<TcpListener> {
        super::each_addr(addr, |addr| {
            let reply = NET.call(LISTEN, |w| w.u16(addr.port()))?;
            let (raw, reply) = result(reply, |r| r.handle())?;
            Ok(TcpListener { ch: channel_from(reply, raw), local: *addr, nonblocking: AtomicBool::new(false) })
        })
    }

    pub fn socket_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local)
    }

    pub fn accept(&self) -> io::Result<(TcpStream, SocketAddr)> {
        let Some(mut m) = next_message(&self.ch, self.nonblocking.load(Ordering::Relaxed), None)? else {
            return Err(io::const_error!(io::ErrorKind::NotConnected, "the listener was closed"));
        };
        let from = peer(&mut Reader::new(&m.bytes, &m.handles));
        let raw = m.handles.first().copied();
        m.handles.clear();
        let ch = Channel(Handle::from_raw(raw.ok_or(io::const_error!(io::ErrorKind::InvalidData, "an accepted connection came without its channel"))?));
        let from = from?;
        Ok((TcpStream::from_channel(ch, from), from))
    }

    pub fn duplicate(&self) -> io::Result<TcpListener> {
        unsupported()
    }

    pub fn set_ttl(&self, _: u32) -> io::Result<()> {
        unsupported()
    }

    pub fn ttl(&self) -> io::Result<u32> {
        unsupported()
    }

    pub fn set_only_v6(&self, _: bool) -> io::Result<()> {
        unsupported()
    }

    pub fn only_v6(&self) -> io::Result<bool> {
        Ok(false)
    }

    pub fn take_error(&self) -> io::Result<Option<io::Error>> {
        Ok(None)
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.nonblocking.store(nonblocking, Ordering::Relaxed);
        Ok(())
    }
}

impl fmt::Debug for TcpListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TcpListener").field("local", &self.local).finish()
    }
}

pub struct UdpSocket {
    ch: Channel,
    local: SocketAddr,
    connected: Mutex<Option<SocketAddr>>,
    /// A datagram looked at (`peek`) but not taken.
    peeked: Mutex<Option<(Vec<u8>, SocketAddr)>>,
    options: Mutex<Options>,
    nonblocking: AtomicBool,
}

impl UdpSocket {
    pub fn bind<A: ToSocketAddrs>(addr: A) -> io::Result<UdpSocket> {
        super::each_addr(addr, |addr| {
            let reply = NET.call(UDP, |w| w.u16(addr.port()))?;
            let ((raw, port), reply) = result(reply, |r| Ok((r.handle()?, r.u16()?)))?;
            Ok(UdpSocket {
                ch: channel_from(reply, raw),
                local: SocketAddr::new(addr.ip(), port),
                connected: Mutex::new(None),
                peeked: Mutex::new(None),
                options: Mutex::new(Options { read_timeout: None, write_timeout: None }),
                nonblocking: AtomicBool::new(false),
            })
        })
    }

    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.connected.lock().unwrap().ok_or(io::const_error!(io::ErrorKind::NotConnected, "not connected"))
    }

    pub fn socket_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local)
    }

    /// The next datagram (from `peeked` first); kept there if `peek`.
    fn next(&self, peek: bool) -> io::Result<(Vec<u8>, SocketAddr)> {
        let mut peeked = self.peeked.lock().unwrap();
        loop {
            let d = match peeked.take() {
                Some(d) => d,
                None => {
                    let timeout = self.options.lock().unwrap().read_timeout;
                    let Some(mut m) = next_message(&self.ch, self.nonblocking.load(Ordering::Relaxed), timeout)? else {
                        return Err(io::const_error!(io::ErrorKind::NotConnected, "the socket was closed"));
                    };
                    m.close_handles();
                    Reader::new(&m.bytes, &[]).record(|r| {
                        let ip = parse_ip(&r.string()?)?;
                        let port = r.u16()?;
                        Ok((r.bytes()?.to_vec(), SocketAddr::new(ip, port)))
                    })?
                }
            };
            // A connected socket only takes datagrams from its peer.
            if self.connected.lock().unwrap().is_some_and(|c| c != d.1) {
                continue;
            }
            if peek {
                *peeked = Some(d.clone());
            }
            return Ok(d);
        }
    }

    fn take_into(&self, buf: &mut [u8], peek: bool) -> io::Result<(usize, SocketAddr)> {
        let (data, from) = self.next(peek)?;
        let n = data.len().min(buf.len());
        buf[..n].copy_from_slice(&data[..n]);
        Ok((n, from))
    }

    pub fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        self.take_into(buf, false)
    }

    pub fn peek_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        self.take_into(buf, true)
    }

    pub fn send_to(&self, buf: &[u8], addr: &SocketAddr) -> io::Result<usize> {
        let mut w = Writer::default();
        w.record(|w| {
            w.str(&ip_text(addr));
            w.u16(addr.port());
            w.bytes(buf);
        });
        let timeout = self.options.lock().unwrap().write_timeout;
        send_message(&self.ch, &w.buf, self.nonblocking.load(Ordering::Relaxed), timeout)?;
        Ok(buf.len())
    }

    pub fn duplicate(&self) -> io::Result<UdpSocket> {
        unsupported()
    }

    pub fn set_read_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        if t == Some(Duration::ZERO) {
            return Err(io::Error::ZERO_TIMEOUT);
        }
        self.options.lock().unwrap().read_timeout = t;
        Ok(())
    }

    pub fn set_write_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        if t == Some(Duration::ZERO) {
            return Err(io::Error::ZERO_TIMEOUT);
        }
        self.options.lock().unwrap().write_timeout = t;
        Ok(())
    }

    pub fn read_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(self.options.lock().unwrap().read_timeout)
    }

    pub fn write_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(self.options.lock().unwrap().write_timeout)
    }

    pub fn set_broadcast(&self, _: bool) -> io::Result<()> {
        unsupported()
    }

    pub fn broadcast(&self) -> io::Result<bool> {
        Ok(false)
    }

    pub fn set_multicast_loop_v4(&self, _: bool) -> io::Result<()> {
        unsupported()
    }

    pub fn multicast_loop_v4(&self) -> io::Result<bool> {
        unsupported()
    }

    pub fn set_multicast_ttl_v4(&self, _: u32) -> io::Result<()> {
        unsupported()
    }

    pub fn multicast_ttl_v4(&self) -> io::Result<u32> {
        unsupported()
    }

    pub fn set_multicast_loop_v6(&self, _: bool) -> io::Result<()> {
        unsupported()
    }

    pub fn multicast_loop_v6(&self) -> io::Result<bool> {
        unsupported()
    }

    pub fn join_multicast_v4(&self, _: &Ipv4Addr, _: &Ipv4Addr) -> io::Result<()> {
        unsupported()
    }

    pub fn join_multicast_v6(&self, _: &Ipv6Addr, _: u32) -> io::Result<()> {
        unsupported()
    }

    pub fn leave_multicast_v4(&self, _: &Ipv4Addr, _: &Ipv4Addr) -> io::Result<()> {
        unsupported()
    }

    pub fn leave_multicast_v6(&self, _: &Ipv6Addr, _: u32) -> io::Result<()> {
        unsupported()
    }

    pub fn set_ttl(&self, _: u32) -> io::Result<()> {
        unsupported()
    }

    pub fn ttl(&self) -> io::Result<u32> {
        unsupported()
    }

    pub fn take_error(&self) -> io::Result<Option<io::Error>> {
        Ok(None)
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.nonblocking.store(nonblocking, Ordering::Relaxed);
        Ok(())
    }

    pub fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.peer_addr()?;
        self.recv_from(buf).map(|(n, _)| n)
    }

    pub fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.peer_addr()?;
        self.peek_from(buf).map(|(n, _)| n)
    }

    pub fn send(&self, buf: &[u8]) -> io::Result<usize> {
        let to = self.peer_addr()?;
        self.send_to(buf, &to)
    }

    pub fn connect<A: ToSocketAddrs>(&self, addr: A) -> io::Result<()> {
        let to = addr.to_socket_addrs()?.next().ok_or(io::Error::NO_ADDRESSES)?;
        *self.connected.lock().unwrap() = Some(to);
        Ok(())
    }
}

impl fmt::Debug for UdpSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UdpSocket").field("local", &self.local).finish()
    }
}

pub struct LookupHost {
    addrs: crate::vec::IntoIter<SocketAddr>,
}

impl Iterator for LookupHost {
    type Item = SocketAddr;
    fn next(&mut self) -> Option<SocketAddr> {
        self.addrs.next()
    }
}

pub fn lookup_host(host: &str, port: u16) -> io::Result<LookupHost> {
    let reply = NET.call(LOOKUP, |w| w.str(host))?;
    let (names, _) = result(reply, |r| r.list(|r| r.string()))?;
    let addrs: Vec<SocketAddr> = names.iter().filter_map(|n| n.parse::<IpAddr>().ok()).map(|ip| SocketAddr::new(ip, port)).collect();
    Ok(LookupHost { addrs: addrs.into_iter() })
}
