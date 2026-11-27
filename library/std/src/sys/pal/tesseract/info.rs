//! What a program is started with besides handles: its arguments,
//! environment and working directory, in the info block its creator
//! passed to `process_create` (read with `process_info`). std defines the
//! format, in the OS's wire encoding: `list<string>` arguments,
//! `list<tuple<string, string>>` variables, the directory as a `string`,
//! then three `u32`s for stdin, stdout and stderr (`STDIO_*`; left out by
//! older writers: the log).
//! A program started without one (by init, the kernel) has no arguments,
//! no variables, and `/` as its directory.

use super::ipc::{Reader, Writer};
use super::syscall::call;
use crate::sync::OnceLock;
use tesseract_abi::Syscall;

/// A standard stream goes to the log (stdout, stderr) or is empty (stdin).
pub const STDIO_LOG: u32 = 0;
/// Nothing: writes vanish, reads end at once.
pub const STDIO_NULL: u32 = 1;
/// `STDIO_HANDLE + i`: startup handle `i`, a channel (a pipe).
pub const STDIO_HANDLE: u32 = 2;

pub struct Info {
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: String,
    /// stdin, stdout, stderr: `STDIO_*`.
    pub stdio: [u32; 3],
}

impl Info {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u32(self.args.len() as u32);
        for a in &self.args {
            w.str(a);
        }
        w.u32(self.env.len() as u32);
        for (k, v) in &self.env {
            w.str(k);
            w.str(v);
        }
        w.str(&self.cwd);
        for s in self.stdio {
            w.u32(s);
        }
        w.buf
    }

    fn decode(bytes: &[u8]) -> Option<Info> {
        let mut r = Reader::new(bytes, &[]);
        let args = r.list(|r| r.string()).ok()?;
        let env = r.list(|r| Ok((r.string()?, r.string()?))).ok()?;
        let cwd = r.string().ok()?;
        let mut stdio = [STDIO_LOG; 3];
        for s in &mut stdio {
            *s = r.u32().unwrap_or(STDIO_LOG);
        }
        Some(Info { args, env, cwd, stdio })
    }
}

/// The block this program was started with.
pub fn get() -> &'static Info {
    static INFO: OnceLock<Info> = OnceLock::new();
    INFO.get_or_init(|| {
        let empty = || Info { args: Vec::new(), env: Vec::new(), cwd: String::from("/"), stdio: [STDIO_LOG; 3] };
        // SAFETY: asks for the length only.
        let len = unsafe { call(Syscall::ProcessInfo, [0, 0, 0, 0, 0, 0]) };
        if len <= 0 {
            return empty();
        }
        let mut buf = vec![0u8; len as usize];
        // SAFETY: the kernel writes at most `len` bytes.
        unsafe { call(Syscall::ProcessInfo, [buf.as_mut_ptr() as u64, len as u64, 0, 0, 0, 0]) };
        Info::decode(&buf).unwrap_or_else(empty)
    })
}
