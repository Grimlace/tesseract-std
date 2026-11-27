//! Talking to services: kernel handles and channels, the OS's wire
//! encoding (`types/core/src/wire.rs`), and calls in its protocol
//! (`types/core/src/protocol.rs`), written out by hand: std can't depend
//! on the OS's own crates. Every message is a 16-byte header (method,
//! request id, kind, flags), then the arguments or the result. Records
//! and variant payloads carry their byte length, enums are a `u32`,
//! `option`/`result` a tag byte, strings and lists a `u32` count.

use super::syscall::call;
use crate::cell::Cell;
use crate::io;
use crate::sync::atomic::{AtomicU32, Ordering};
use tesseract_abi::{PortPacket, Status, Syscall, signals};

pub fn status(raw: i64) -> Result<u64, Status> {
    if raw >= 0 { Ok(raw as u64) } else { Err(Status::from_raw(raw).unwrap_or(Status::InvalidArgs)) }
}

pub fn io_error(s: Status) -> io::Error {
    super::status_error(s)
}

/// A handle we own: closed when dropped.
#[derive(Debug)]
pub struct Handle(u32);

impl Handle {
    pub fn from_raw(raw: u32) -> Handle {
        Handle(raw)
    }

    pub fn raw(&self) -> u32 {
        self.0
    }

    pub fn into_raw(self) -> u32 {
        let raw = self.0;
        crate::mem::forget(self);
        raw
    }

    /// Wait until the object asserts one of `mask`, up to `timeout_ms`
    /// (`u64::MAX`: forever): the signals it had.
    pub fn wait(&self, mask: u32, timeout_ms: u64) -> Result<u32, Status> {
        thread_local! {
            static PORT: Cell<u32> = const { Cell::new(0) };
        }
        let port = PORT.with(|p| {
            if p.get() == 0 {
                // SAFETY: makes a port.
                if let Ok(h) = status(unsafe { call(Syscall::PortCreate, [0; 6]) }) {
                    p.set(h as u32);
                }
            }
            p.get()
        });
        if port == 0 {
            return Err(Status::NoMemory);
        }
        // SAFETY: plain values.
        status(unsafe { call(Syscall::PortBind, [port as u64, self.0 as u64, mask as u64, 0, 0, 0]) })?;
        let mut packet = PortPacket { key: 0, signals: 0, _reserved: 0 };
        // SAFETY: the kernel writes one packet.
        let r = status(unsafe { call(Syscall::PortWait, [port as u64, &raw mut packet as u64, timeout_ms, 0, 0, 0]) });
        if r.is_err() {
            // Drop a binding left armed, so a later packet can't confuse
            // the next wait on this port.
            // SAFETY: as above, polling.
            while unsafe { call(Syscall::PortWait, [port as u64, &raw mut packet as u64, 0, 0, 0, 0]) } >= 0 {}
        }
        r.map(|_| packet.signals)
    }
}

/// Wait until any of `handles` asserts one of `mask` (forever).
pub fn wait_any(handles: &[&Handle], mask: u32) -> Result<(), Status> {
    // SAFETY: makes a port, ours until dropped below.
    let port = Handle(status(unsafe { call(Syscall::PortCreate, [0; 6]) })? as u32);
    for (i, h) in handles.iter().enumerate() {
        // SAFETY: plain values.
        status(unsafe { call(Syscall::PortBind, [port.0 as u64, h.0 as u64, mask as u64, i as u64, 0, 0]) })?;
    }
    let mut packet = PortPacket { key: 0, signals: 0, _reserved: 0 };
    // SAFETY: the kernel writes one packet.
    status(unsafe { call(Syscall::PortWait, [port.0 as u64, &raw mut packet as u64, u64::MAX, 0, 0, 0]) }).map(drop)
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: our handle.
        unsafe { call(Syscall::HandleDrop, [self.0 as u64, 0, 0, 0, 0, 0]) };
    }
}

/// A received message.
#[derive(Default)]
pub struct Message {
    pub bytes: Vec<u8>,
    pub handles: Vec<u32>,
}

impl Message {
    /// Close the handles nobody took.
    pub fn close_handles(&mut self) {
        for h in self.handles.drain(..) {
            drop(Handle(h));
        }
    }
}

#[derive(Debug)]
pub struct Channel(pub Handle);

impl Channel {
    pub fn create() -> io::Result<(Channel, Channel)> {
        let mut ends = [0u32; 2];
        // SAFETY: the kernel writes two handles.
        status(unsafe { call(Syscall::ChannelCreate, [ends.as_mut_ptr() as u64, 0, 0, 0, 0, 0]) }).map_err(io_error)?;
        Ok((Channel(Handle(ends[0])), Channel(Handle(ends[1]))))
    }

    pub fn send(&self, bytes: &[u8], handles: &[u32]) -> Result<(), Status> {
        // SAFETY: the kernel reads both.
        status(unsafe { call(Syscall::ChannelSend, [self.0.0 as u64, bytes.as_ptr() as u64, bytes.len() as u64, handles.as_ptr() as u64, handles.len() as u64, 0]) }).map(drop)
    }

    /// The next message, without waiting (`ShouldWait`, or `PeerClosed`
    /// once the queue is empty and the peer gone).
    pub fn try_recv(&self) -> Result<Message, Status> {
        let mut m = Message { bytes: vec![0; 4096], handles: vec![0; 8] };
        loop {
            let mut actual = [0u32; 2];
            // SAFETY: the kernel writes into the buffers, at most their sizes.
            let r = unsafe {
                call(Syscall::ChannelRecv, [self.0.0 as u64, m.bytes.as_mut_ptr() as u64, m.bytes.len() as u64, m.handles.as_mut_ptr() as u64, m.handles.len() as u64, actual.as_mut_ptr() as u64])
            };
            match status(r) {
                Ok(_) => {
                    m.bytes.truncate(actual[0] as usize);
                    m.handles.truncate(actual[1] as usize);
                    return Ok(m);
                }
                Err(Status::OutOfRange) => {
                    m.bytes.resize((actual[0] as usize).max(m.bytes.len()), 0);
                    m.handles.resize((actual[1] as usize).max(m.handles.len()), 0);
                }
                Err(s) => return Err(s),
            }
        }
    }

    /// The next message, waiting up to `timeout_ms`.
    pub fn recv(&self, timeout_ms: u64) -> Result<Message, Status> {
        loop {
            match self.try_recv() {
                Err(Status::ShouldWait) => {
                    self.0.wait(signals::READABLE | signals::PEER_CLOSED, timeout_ms)?;
                }
                other => return other,
            }
        }
    }

    /// Send a call and take the reply.
    pub fn call(&self, bytes: &[u8], handles: &[u32], timeout_ms: u64) -> Result<Message, Status> {
        let mut m = Message { bytes: vec![0; 4096], handles: vec![0; 8] };
        let mut actual = [0u32; 2];
        let args = tesseract_abi::CallArgs {
            bytes: bytes.as_ptr() as u64,
            len: bytes.len() as u64,
            handles: handles.as_ptr() as u64,
            handle_count: handles.len() as u64,
            recv_bytes: m.bytes.as_mut_ptr() as u64,
            recv_cap: m.bytes.len() as u64,
            recv_handles: m.handles.as_mut_ptr() as u64,
            recv_handle_cap: m.handles.len() as u64,
            actual: actual.as_mut_ptr() as u64,
            timeout_ms,
        };
        // SAFETY: every pointer in `args` is valid for its length.
        match status(unsafe { call(Syscall::ChannelCall, [self.0.0 as u64, &raw const args as u64, 0, 0, 0, 0]) }) {
            Ok(_) => {
                m.bytes.truncate(actual[0] as usize);
                m.handles.truncate(actual[1] as usize);
                Ok(m)
            }
            // The reply didn't fit: it's still queued.
            Err(Status::OutOfRange) if actual[0] > 0 => self.try_recv(),
            Err(s) => Err(s),
        }
    }
}

// ---------------------------------------------------------------------------
// The wire encoding

#[derive(Default)]
pub struct Writer {
    pub buf: Vec<u8>,
    pub handles: Vec<u32>,
}

impl Writer {
    pub fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    pub fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub fn bool(&mut self, v: bool) {
        self.u8(v as u8);
    }
    pub fn bytes(&mut self, b: &[u8]) {
        self.u32(b.len() as u32);
        self.buf.extend_from_slice(b);
    }
    pub fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }
    /// A handle: it moves with the message.
    pub fn handle(&mut self, raw: u32) {
        self.u32(self.handles.len() as u32);
        self.handles.push(raw);
    }
    /// A record (or variant payload): its fields, after their length.
    pub fn record(&mut self, fields: impl FnOnce(&mut Writer)) {
        let at = self.buf.len();
        self.u32(0);
        fields(self);
        let len = (self.buf.len() - at - 4) as u32;
        self.buf[at..at + 4].copy_from_slice(&len.to_le_bytes());
    }
}

fn bad() -> io::Error {
    io::const_error!(io::ErrorKind::InvalidData, "a service's answer didn't decode")
}

pub struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
    handles: &'a [u32],
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8], handles: &'a [u32]) -> Reader<'a> {
        Reader { data, pos: 0, handles }
    }
    pub fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let end = self.pos.checked_add(n).filter(|&e| e <= self.data.len()).ok_or_else(bad)?;
        let s = &self.data[self.pos..end];
        self.pos = end;
        Ok(s)
    }
    pub fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    pub fn u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    pub fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub fn bool(&mut self) -> io::Result<bool> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(bad()),
        }
    }
    /// An `option`/`result` tag: false for none/ok.
    pub fn tag(&mut self) -> io::Result<bool> {
        self.bool()
    }
    pub fn bytes(&mut self) -> io::Result<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }
    pub fn string(&mut self) -> io::Result<String> {
        crate::str::from_utf8(self.bytes()?).map(String::from).map_err(|_| bad())
    }
    pub fn list<T>(&mut self, mut each: impl FnMut(&mut Reader<'a>) -> io::Result<T>) -> io::Result<Vec<T>> {
        let n = self.u32()? as usize;
        let mut v = Vec::with_capacity(n.min(self.data.len() - self.pos));
        for _ in 0..n {
            v.push(each(self)?);
        }
        Ok(v)
    }
    /// A handle (its raw value); the caller owns it now.
    pub fn handle(&mut self) -> io::Result<u32> {
        let i = self.u32()? as usize;
        self.handles.get(i).copied().ok_or_else(bad)
    }
    /// A record: `fields` reads what it knows; the rest is skipped (a newer
    /// service may send more).
    pub fn record<T>(&mut self, fields: impl FnOnce(&mut Reader<'a>) -> io::Result<T>) -> io::Result<T> {
        let n = self.u32()? as usize;
        let body = self.take(n)?;
        fields(&mut Reader { data: body, pos: 0, handles: self.handles })
    }
}

// ---------------------------------------------------------------------------
// Calls

static REQUESTS: AtomicU32 = AtomicU32::new(0);

/// A reply: its message, and where the result starts.
pub struct Reply {
    pub message: Message,
}

impl Reply {
    pub fn reader(&self) -> Reader<'_> {
        let mut r = Reader::new(&self.message.bytes, &self.message.handles);
        r.pos = 16;
        r
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        // Handles a caller took were moved out of the list.
        self.message.close_handles();
    }
}

/// Call `method` on `channel` with the arguments `args` writes.
pub fn rpc(channel: &Channel, method: u32, timeout_ms: u64, args: impl FnOnce(&mut Writer)) -> Result<Reply, Status> {
    let request = REQUESTS.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    let mut w = Writer::default();
    w.u32(method);
    w.u32(request);
    w.u8(0); // a request
    w.u8(0);
    w.buf.extend_from_slice(&[0; 6]);
    args(&mut w);
    let message = channel.call(&w.buf, &w.handles, timeout_ms)?;
    let reply = Reply { message };
    let b = &reply.message.bytes;
    if b.len() < 16 {
        return Err(Status::InvalidArgs);
    }
    let (m, kind) = (u32::from_le_bytes(b[0..4].try_into().unwrap()), b[8]);
    // Kind 1 is a reply; 2 an error below the protocol (unknown method,
    // bad request).
    if m != method || kind != 1 {
        return Err(if kind == 2 { Status::NotSupported } else { Status::InvalidArgs });
    }
    Ok(reply)
}

/// Take handle `raw` out of a reply's list, so dropping the reply leaves
/// it open.
pub fn keep(reply: &mut Reply, raw: u32) -> Handle {
    reply.message.handles.retain(|&h| h != raw);
    Handle(raw)
}
