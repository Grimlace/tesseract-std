//! Environment variables: the program's own copy, starting from its info
//! block (`pal::tesseract::info`). Children get it through `Command`.

pub use super::common::Env;
use crate::ffi::{OsStr, OsString};
use crate::io;
use crate::sync::RwLock;

static VARS: RwLock<Option<Vec<(String, String)>>> = RwLock::new(None);

fn with<R>(f: impl FnOnce(&mut Vec<(String, String)>) -> R) -> R {
    let mut vars = VARS.write().unwrap_or_else(|e| e.into_inner());
    f(vars.get_or_insert_with(|| crate::sys::info::get().env.clone()))
}

fn text(s: &OsStr) -> io::Result<&str> {
    s.to_str().ok_or(io::const_error!(io::ErrorKind::InvalidInput, "not UTF-8"))
}

pub fn env() -> Env {
    Env::new(with(|v| v.iter().map(|(k, v)| (OsString::from(k), OsString::from(v))).collect()))
}

pub fn getenv(key: &OsStr) -> Option<OsString> {
    let key = key.to_str()?;
    with(|v| v.iter().find(|(k, _)| k == key).map(|(_, v)| OsString::from(v)))
}

pub unsafe fn setenv(key: &OsStr, val: &OsStr) -> io::Result<()> {
    let (key, val) = (text(key)?, text(val)?);
    with(|v| match v.iter_mut().find(|(k, _)| k == key) {
        Some((_, old)) => *old = String::from(val),
        None => v.push((String::from(key), String::from(val))),
    });
    Ok(())
}

pub unsafe fn unsetenv(key: &OsStr) -> io::Result<()> {
    let key = text(key)?;
    with(|v| v.retain(|(k, _)| k != key));
    Ok(())
}
