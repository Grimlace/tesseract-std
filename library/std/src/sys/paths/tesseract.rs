//! The working directory (the program's own, from its info block),
//! `PATH`-style lists (`:`-separated), and the usual places.

use crate::ffi::{OsStr, OsString};
use crate::path::{self, PathBuf};
use crate::sync::RwLock;
use crate::{fmt, io};

static CWD: RwLock<Option<String>> = RwLock::new(None);

/// The working directory, as an absolute path.
pub(crate) fn cwd() -> String {
    if let Some(c) = CWD.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
        return c.clone();
    }
    crate::sys::info::get().cwd.clone()
}

pub fn getcwd() -> io::Result<PathBuf> {
    Ok(PathBuf::from(cwd()))
}

pub fn chdir(p: &path::Path) -> io::Result<()> {
    let absolute = crate::sys::mounts::absolute_text(p)?;
    if !crate::fs::metadata(&absolute)?.is_dir() {
        return Err(io::const_error!(io::ErrorKind::NotADirectory, "not a directory"));
    }
    *CWD.write().unwrap_or_else(|e| e.into_inner()) = Some(absolute);
    Ok(())
}

pub struct SplitPaths<'a> {
    iter: crate::str::Split<'a, char>,
}

pub fn split_paths(unparsed: &OsStr) -> SplitPaths<'_> {
    SplitPaths { iter: unparsed.to_str().unwrap_or("").split(':') }
}

impl<'a> Iterator for SplitPaths<'a> {
    type Item = PathBuf;
    fn next(&mut self) -> Option<PathBuf> {
        self.iter.next().map(PathBuf::from)
    }
}

#[derive(Debug)]
pub struct JoinPathsError;

pub fn join_paths<I, T>(paths: I) -> Result<OsString, JoinPathsError>
where
    I: Iterator<Item = T>,
    T: AsRef<OsStr>,
{
    let mut joined = String::new();
    for (i, p) in paths.enumerate() {
        let p = p.as_ref().to_str().ok_or(JoinPathsError)?;
        if p.contains(':') {
            return Err(JoinPathsError);
        }
        if i > 0 {
            joined.push(':');
        }
        joined.push_str(p);
    }
    Ok(OsString::from(joined))
}

impl fmt::Display for JoinPathsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        "path segment contains separator `:`".fmt(f)
    }
}

impl crate::error::Error for JoinPathsError {}

pub fn current_exe() -> io::Result<PathBuf> {
    // Programs are boot modules by name for now, not files.
    crate::sys::unsupported()
}

pub fn temp_dir() -> PathBuf {
    crate::env::var_os("TMPDIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"))
}

pub fn home_dir() -> Option<PathBuf> {
    crate::env::var_os("HOME").map(PathBuf::from)
}
