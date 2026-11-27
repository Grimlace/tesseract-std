//! What a program is started with besides handles: its arguments,
//! environment and working directory, in the info block its creator
//! passed to `process_create` (read with `process_info`). std defines the
//! format, in the OS's wire encoding: `list<string>` arguments,
//! `list<tuple<string, string>>` variables, the directory as a `string`.
//! A program started without one (by init, the kernel) has no arguments,
//! no variables, and `/` as its directory.

use super::ipc::{Reader, Writer};
use super::syscall::call;
use crate::sync::OnceLock;
use tesseract_abi::Syscall;

pub struct Info {
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: String,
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
        w.buf
    }

    fn decode(bytes: &[u8]) -> Option<Info> {
        let mut r = Reader::new(bytes, &[]);
        let args = r.list(|r| r.string()).ok()?;
        let env = r.list(|r| Ok((r.string()?, r.string()?))).ok()?;
        let cwd = r.string().ok()?;
        Some(Info { args, env, cwd })
    }
}

/// The block this program was started with.
pub fn get() -> &'static Info {
    static INFO: OnceLock<Info> = OnceLock::new();
    INFO.get_or_init(|| {
        let empty = || Info { args: Vec::new(), env: Vec::new(), cwd: String::from("/") };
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
