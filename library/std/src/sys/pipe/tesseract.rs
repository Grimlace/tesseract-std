//! Pipes are channels: each write is a message (at most 32 KiB), a read
//! takes from the next message (keeping what doesn't fit for the next
//! read), and a closed writer ends the stream. Between processes, a
//! child's standard streams travel as startup handles (see
//! `sys::process` and `sys::stdio`).

use crate::fmt;
use crate::io::{self, BorrowedCursor, IoSlice, IoSliceMut};
use crate::sync::Mutex;
use crate::sys::ipc::{Channel, Handle};
use crate::time::Duration;
use tesseract_abi::{Status, signals};

/// Bytes per message.
const CHUNK: usize = 32 * 1024;

pub struct Pipe {
    ch: Channel,
    /// A message not read to its end, and how far it was read.
    pending: Mutex<(Vec<u8>, usize)>,
}

pub fn pipe() -> io::Result<(Pipe, Pipe)> {
    let (a, b) = Channel::create()?;
    Ok((Pipe::from_channel(a), Pipe::from_channel(b)))
}

impl Pipe {
    pub(crate) fn from_channel(ch: Channel) -> Pipe {
        Pipe { ch, pending: Mutex::new((Vec::new(), 0)) }
    }

    /// The channel's raw handle, given away (to a child).
    pub(crate) fn into_raw(self) -> u32 {
        self.ch.0.into_raw()
    }

    pub(crate) fn handle(&self) -> &Handle {
        &self.ch.0
    }

    /// Another end on the same channel (a duplicate of its handle), as a
    /// shell hands a child its copy. What one end has read and not
    /// returned yet stays with it.
    pub fn try_clone(&self) -> io::Result<Self> {
        use tesseract_abi::rights::{DUPLICATE, READ, TRANSFER, WAIT, WRITE};
        let rights = READ | WRITE | WAIT | TRANSFER | DUPLICATE;
        // SAFETY: duplicates our own handle.
        let raw = crate::sys::ipc::status(unsafe { crate::sys::syscall::call(tesseract_abi::Syscall::HandleDup, [self.ch.0.raw() as u64, rights as u64, 0, 0, 0, 0]) })
            .map_err(crate::sys::ipc::io_error)?;
        Ok(Pipe::from_channel(Channel(Handle::from_raw(raw as u32))))
    }

    /// Read what's there without waiting: `None` if nothing is yet.
    pub(crate) fn try_read(&self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        let mut pending = self.pending.lock().unwrap();
        if pending.1 >= pending.0.len() {
            match self.ch.try_recv() {
                Ok(mut m) => {
                    m.close_handles();
                    *pending = (crate::mem::take(&mut m.bytes), 0);
                }
                Err(Status::PeerClosed) => return Ok(Some(0)),
                Err(Status::ShouldWait) => return Ok(None),
                Err(s) => return Err(crate::sys::ipc::io_error(s)),
            }
        }
        let (data, at) = &mut *pending;
        let n = buf.len().min(data.len() - *at);
        buf[..n].copy_from_slice(&data[*at..*at + n]);
        *at += n;
        // An empty message isn't the end: read on.
        if n == 0 && !buf.is_empty() {
            drop(pending);
            return self.try_read(buf);
        }
        Ok(Some(n))
    }

    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if let Some(n) = self.try_read(buf)? {
                return Ok(n);
            }
            match self.ch.0.wait(signals::READABLE | signals::PEER_CLOSED, u64::MAX) {
                Ok(_) => {}
                Err(s) => return Err(crate::sys::ipc::io_error(s)),
            }
        }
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

    pub fn read_to_end(&self, buf: &mut Vec<u8>) -> io::Result<usize> {
        let start = buf.len();
        let mut chunk = vec![0u8; CHUNK];
        loop {
            let n = self.read(&mut chunk)?;
            if n == 0 {
                return Ok(buf.len() - start);
            }
            buf.extend_from_slice(&chunk[..n]);
        }
    }

    pub fn write(&self, buf: &[u8]) -> io::Result<usize> {
        let data = &buf[..buf.len().min(CHUNK)];
        if data.is_empty() {
            return Ok(0);
        }
        loop {
            match self.ch.send(data, &[]) {
                Ok(()) => return Ok(data.len()),
                // Full (there's no writable signal): a little later.
                Err(Status::ShouldWait) => crate::thread::sleep(Duration::from_millis(1)),
                Err(Status::PeerClosed) => return Err(io::const_error!(io::ErrorKind::BrokenPipe, "the reading end is closed")),
                Err(s) => return Err(crate::sys::ipc::io_error(s)),
            }
        }
    }

    pub fn write_vectored(&self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        crate::io::default_write_vectored(|b| self.write(b), bufs)
    }

    pub fn is_write_vectored(&self) -> bool {
        false
    }

    pub fn diverge(&self) -> ! {
        panic!("a pipe used where it can't be")
    }
}

impl fmt::Debug for Pipe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pipe").field("handle", &self.ch.0.raw()).finish()
    }
}

/// Read `a` and `b` to their ends at once (a child's stdout and stderr:
/// reading one to its end first could stall a child that fills the
/// other).
pub(crate) fn read2(a: Pipe, va: &mut Vec<u8>, b: Pipe, vb: &mut Vec<u8>) -> io::Result<()> {
    let mut buf = vec![0u8; CHUNK];
    let (mut a_done, mut b_done) = (false, false);
    while !a_done || !b_done {
        let mut progress = false;
        for (p, v, done) in [(&a, &mut *va, &mut a_done), (&b, &mut *vb, &mut b_done)] {
            if *done {
                continue;
            }
            match p.try_read(&mut buf)? {
                Some(0) => *done = true,
                Some(n) => {
                    v.extend_from_slice(&buf[..n]);
                    progress = true;
                }
                None => {}
            }
        }
        if !progress && (!a_done || !b_done) {
            let open: Vec<&Handle> = [(&a, a_done), (&b, b_done)].into_iter().filter(|(_, d)| !d).map(|(p, _)| p.handle()).collect();
            crate::sys::ipc::wait_any(&open, signals::READABLE | signals::PEER_CLOSED).map_err(crate::sys::ipc::io_error)?;
        }
    }
    Ok(())
}
