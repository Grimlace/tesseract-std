//! Where paths go. A namespace entry named like a path (`/data`, `/app`)
//! is a directory, served by `files` (the WebAssembly host's rule, too):
//! `/data/notes.txt` is `notes.txt` on the `/data` connection. The
//! longest mount that contains a path serves it; above the mounts is a
//! tree of their names, which can be listed but not changed.

use super::services::Service;
use crate::io;
use crate::path::{Component, Path};
use crate::sync::OnceLock;

/// Mounts, longest name first.
fn mounts() -> &'static [Service] {
    static MOUNTS: OnceLock<Vec<Service>> = OnceLock::new();
    MOUNTS.get_or_init(|| {
        let mut names: Vec<String> = super::services::names().unwrap_or_default().into_iter().filter(|n| n.starts_with('/')).collect();
        names.sort_by_key(|n| crate::cmp::Reverse(n.len()));
        names.into_iter().map(Service::named).collect()
    })
}

/// `p` as an absolute path without `.`, `..` or repeated `/`, from the
/// working directory if it's relative.
pub fn absolute_text(p: &Path) -> io::Result<String> {
    let text = p.to_str().ok_or(io::const_error!(io::ErrorKind::InvalidInput, "path isn't UTF-8"))?;
    let mut parts: Vec<String> = Vec::new();
    if !text.starts_with('/') {
        parts.extend(crate::sys::paths::cwd().split('/').filter(|s| !s.is_empty()).map(String::from));
    }
    for c in Path::new(text).components() {
        match c {
            Component::Normal(n) => parts.push(String::from(n.to_str().unwrap_or(""))),
            Component::ParentDir => {
                parts.pop();
            }
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    let mut out = String::new();
    for part in &parts {
        out.push('/');
        out.push_str(part);
    }
    if out.is_empty() {
        out.push('/');
    }
    Ok(out)
}

pub enum Place {
    /// Inside a mount: its connection, and the path relative to it.
    In(&'static Service, String),
    /// Above the mounts: the names under this point.
    Above(Vec<String>),
}

/// Who serves the absolute path `abs`.
pub fn resolve(abs: &str) -> io::Result<Place> {
    for m in mounts() {
        let name = m.name();
        if name == "/" {
            return Ok(Place::In(m, String::from(&abs[1..])));
        }
        if abs == name {
            return Ok(Place::In(m, String::new()));
        }
        if let Some(rest) = abs.strip_prefix(name).and_then(|r| r.strip_prefix('/')) {
            return Ok(Place::In(m, String::from(rest)));
        }
    }
    // Above the mounts: the next part of each mount under `abs`.
    let prefix = if abs == "/" { String::from("/") } else { format!("{abs}/") };
    let mut children: Vec<String> = mounts()
        .iter()
        .filter_map(|m| m.name().strip_prefix(prefix.as_str()))
        .map(|rest| String::from(rest.split('/').next().unwrap_or(rest)))
        .collect();
    children.sort();
    children.dedup();
    if children.is_empty() && abs != "/" {
        return Err(io::const_error!(io::ErrorKind::NotFound, "no such file or directory (not under any directory this program was given)"));
    }
    Ok(Place::Above(children))
}
