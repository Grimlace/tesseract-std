//! The process's namespace (`os:namespace/namespace.directory`): how std
//! reaches services. Opened on first use from the handle the program
//! started with. Each service std uses (`files` mounts, `net`, `clock`,
//! `rng`) gets one connection, opened on first use and shared by the
//! process's threads (calls are one at a time on it).

use super::ipc::{Channel, Handle, Reply, keep, rpc};
use crate::borrow::Cow;
use crate::io;
use crate::sync::Mutex;
use crate::sync::atomic::Ordering;
use tesseract_abi::Status;

/// Calls wait at most this long: a service that hangs fails the call.
pub const TIMEOUT_MS: u64 = 60_000;

static NAMESPACE: Mutex<Option<Channel>> = Mutex::new(None);

fn namespace_call<T>(method: u32, args: impl FnOnce(&mut super::ipc::Writer), result: impl FnOnce(&mut Reply) -> io::Result<T>) -> io::Result<T> {
    let mut ns = NAMESPACE.lock().unwrap_or_else(|e| e.into_inner());
    if ns.is_none() {
        let raw = super::NAMESPACE.swap(0, Ordering::Relaxed);
        if raw == 0 {
            return Err(io::const_error!(io::ErrorKind::NotFound, "this program has no namespace"));
        }
        *ns = Some(Channel(Handle::from_raw(raw)));
    }
    let mut reply = rpc(ns.as_ref().unwrap(), method, TIMEOUT_MS, args).map_err(super::ipc::io_error)?;
    result(&mut reply)
}

fn open_error(code: u32) -> io::Error {
    match code {
        0 => io::const_error!(io::ErrorKind::NotFound, "no service by that name in the namespace"),
        1 => io::const_error!(io::ErrorKind::PermissionDenied, "the namespace may not open that"),
        _ => io::const_error!(io::ErrorKind::ResourceBusy, "the service can't take a connection now"),
    }
}

/// `result<channel, open-error>` from `reply`.
fn channel_result(reply: &mut Reply) -> io::Result<Channel> {
    let mut r = reply.reader();
    if r.tag()? {
        return Err(open_error(r.u32()?));
    }
    let raw = r.handle()?;
    Ok(Channel(keep(reply, raw)))
}

/// A new connection to the service `name`.
pub fn open(name: &str) -> io::Result<Channel> {
    namespace_call(1, |w| w.str(name), channel_result)
}

/// The names in the namespace.
pub fn names() -> io::Result<Vec<String>> {
    namespace_call(2, |_| {}, |reply| reply.reader().list(|r| r.string()))
}

/// Another connection to this namespace, for a child process.
pub fn share() -> io::Result<Channel> {
    namespace_call(3, |_| {}, channel_result)
}

/// One service, connected on first use (again after it went away).
pub struct Service {
    name: Cow<'static, str>,
    conn: Mutex<Option<Channel>>,
}

impl Service {
    pub const fn new(name: &'static str) -> Service {
        Service { name: Cow::Borrowed(name), conn: Mutex::new(None) }
    }

    /// A mount, or any service named at run time.
    pub fn named(name: String) -> Service {
        Service { name: Cow::Owned(name), conn: Mutex::new(None) }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Call `method`; one retry on a fresh connection if the old one is
    /// gone (the service restarted).
    pub fn call(&self, method: u32, args: impl Fn(&mut super::ipc::Writer)) -> io::Result<Reply> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        for attempt in 0..2 {
            if conn.is_none() {
                *conn = Some(open(&self.name)?);
            }
            match rpc(conn.as_ref().unwrap(), method, TIMEOUT_MS, &args) {
                Ok(reply) => return Ok(reply),
                Err(Status::PeerClosed | Status::Lost) if attempt == 0 => *conn = None,
                Err(s) => return Err(super::ipc::io_error(s)),
            }
        }
        unreachable!()
    }

    /// Whether the namespace has this service (connecting if not yet).
    pub fn present(&self) -> bool {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        if conn.is_none() {
            *conn = open(&self.name).ok();
        }
        conn.is_some()
    }
}
