//! Files over the `files` service (`os:files/files.directory`), which is
//! path-based: a `File` is a path and a position, and every read and write
//! is a call naming the path. Paths resolve through the namespace's mounts
//! (`pal::tesseract::mounts`).
//!
//! Symbolic links are the service's: it follows them inside a mount (an
//! absolute target starts at the mount, so std adds and drops the mount's
//! name). Not here (yet): hard links, permissions beyond read-only,
//! setting times. Locks always succeed: the services don't lock.

use crate::ffi::OsString;
use crate::fmt;
use crate::fs::TryLockError;
use crate::io::{self, BorrowedCursor, IoSlice, IoSliceMut, SeekFrom};
use crate::path::{Path, PathBuf};
use crate::sync::atomic::{AtomicU64, Ordering};
pub use crate::sys::fs::common::Dir;
use crate::sys::ipc::{Reader, Reply};
use crate::sys::mounts::{Place, absolute_text, resolve};
use crate::sys::services::Service;
use crate::sys::time::SystemTime;
use crate::sys::unsupported;
use crate::time::Duration;

/// Bytes per read or write call (messages hold 64 KiB).
const CHUNK: usize = 60 * 1024;

// Methods of `os:files/files.directory`.
const LIST: u32 = 1;
const STAT: u32 = 2;
const READ: u32 = 3;
const WRITE: u32 = 4;
const REPLACE: u32 = 5;
const TRUNCATE: u32 = 6;
const MKDIR: u32 = 7;
const REMOVE: u32 = 8;
const RENAME: u32 = 9;
const SYMLINK: u32 = 13;
const READLINK: u32 = 14;
const LSTAT: u32 = 15;

fn fs_error(code: u32) -> io::Error {
    use io::ErrorKind::*;
    match code {
        0 => io::const_error!(NotFound, "no such file or directory"),
        1 => io::const_error!(AlreadyExists, "already exists"),
        2 => io::const_error!(NotADirectory, "not a directory"),
        3 => io::const_error!(IsADirectory, "is a directory"),
        4 => io::const_error!(DirectoryNotEmpty, "directory not empty"),
        5 => io::const_error!(InvalidFilename, "bad name"),
        6 => io::const_error!(StorageFull, "the disk is full"),
        7 => io::const_error!(FileTooLarge, "too large"),
        8 => io::const_error!(InvalidInput, "invalid request"),
        9 => io::const_error!(Other, "input/output error"),
        10 => io::const_error!(InvalidData, "the filesystem is corrupt"),
        11 => io::const_error!(ReadOnlyFilesystem, "read-only"),
        12 => io::const_error!(PermissionDenied, "denied"),
        _ => io::const_error!(Uncategorized, "unknown filesystem error"),
    }
}

fn above_error() -> io::Error {
    io::const_error!(io::ErrorKind::PermissionDenied, "above the directories this program was given: nothing can change here")
}

/// `result<_, fs-error>`.
fn unit(reply: Reply) -> io::Result<()> {
    let mut r = reply.reader();
    if r.tag()? { Err(fs_error(r.u32()?)) } else { Ok(()) }
}

/// `result<T, fs-error>`, `ok` read by `f`.
fn result<T>(reply: Reply, f: impl FnOnce(&mut Reader<'_>) -> io::Result<T>) -> io::Result<T> {
    let mut r = reply.reader();
    if r.tag()? { Err(fs_error(r.u32()?)) } else { f(&mut r) }
}

/// An `entry` record.
fn entry(r: &mut Reader<'_>) -> io::Result<(String, FileAttr)> {
    r.record(|r| {
        let name = r.string()?;
        let node = r.u32()?;
        let (dir, link) = (node == 1, node == 2);
        let size = r.u64()?;
        let (executable, created, modified) = r.record(|m| {
            let _kind = m.bytes()?;
            let _hidden = m.bool()?;
            let executable = m.bool()?;
            Ok((executable, m.u64()?, m.u64()?))
        })?;
        Ok((name, FileAttr { size, dir, link, executable, created, modified }))
    })
}

/// The entry at `rel` (`lstat`: a link itself, not what it names).
fn lstat_in(m: &Service, rel: &str) -> io::Result<FileAttr> {
    if rel.is_empty() {
        return stat_in(m, rel);
    }
    result(m.call(LSTAT, |w| w.str(rel))?, entry).map(|(_, a)| a)
}

fn stat_in(m: &Service, rel: &str) -> io::Result<FileAttr> {
    match result(m.call(STAT, |w| w.str(rel))?, entry) {
        Ok((_, attr)) => Ok(attr),
        // The mount itself: a directory if it lists.
        Err(e) if rel.is_empty() => match m.call(LIST, |w| w.str("")) {
            Ok(reply) => result(reply, |_| Ok(())).map(|()| FileAttr::dir()).map_err(|_| e),
            Err(_) => Err(e),
        },
        Err(e) => Err(e),
    }
}

#[derive(Clone)]
pub struct FileAttr {
    size: u64,
    dir: bool,
    link: bool,
    executable: bool,
    created: u64,
    modified: u64,
}

impl FileAttr {
    fn dir() -> FileAttr {
        FileAttr { size: 0, dir: true, link: false, executable: false, created: 0, modified: 0 }
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn perm(&self) -> FilePermissions {
        FilePermissions { readonly: false, executable: self.executable }
    }

    pub fn file_type(&self) -> FileType {
        FileType { dir: self.dir, link: self.link }
    }

    pub fn modified(&self) -> io::Result<SystemTime> {
        Ok(SystemTime::from_unix(Duration::from_nanos(self.modified)))
    }

    pub fn accessed(&self) -> io::Result<SystemTime> {
        self.modified()
    }

    pub fn created(&self) -> io::Result<SystemTime> {
        Ok(SystemTime::from_unix(Duration::from_nanos(self.created)))
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct FilePermissions {
    readonly: bool,
    executable: bool,
}

impl FilePermissions {
    pub fn readonly(&self) -> bool {
        self.readonly
    }

    pub fn set_readonly(&mut self, readonly: bool) {
        self.readonly = readonly;
    }
}

#[derive(Copy, Clone, Debug, Default)]
pub struct FileTimes {}

impl FileTimes {
    pub fn set_accessed(&mut self, _t: SystemTime) {}
    pub fn set_modified(&mut self, _t: SystemTime) {}
}

#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub struct FileType {
    dir: bool,
    link: bool,
}

impl FileType {
    pub fn is_dir(&self) -> bool {
        self.dir
    }

    pub fn is_file(&self) -> bool {
        !self.dir && !self.link
    }

    pub fn is_symlink(&self) -> bool {
        self.link
    }
}

pub struct ReadDir {
    entries: crate::vec::IntoIter<DirEntry>,
}

impl fmt::Debug for ReadDir {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReadDir").finish_non_exhaustive()
    }
}

impl Iterator for ReadDir {
    type Item = io::Result<DirEntry>;

    fn next(&mut self) -> Option<io::Result<DirEntry>> {
        self.entries.next().map(Ok)
    }
}

pub struct DirEntry {
    dir: PathBuf,
    name: String,
    attr: FileAttr,
}

impl DirEntry {
    pub fn path(&self) -> PathBuf {
        self.dir.join(&self.name)
    }

    pub fn file_name(&self) -> OsString {
        OsString::from(&self.name)
    }

    pub fn metadata(&self) -> io::Result<FileAttr> {
        Ok(self.attr.clone())
    }

    pub fn file_type(&self) -> io::Result<FileType> {
        Ok(self.attr.file_type())
    }
}

#[derive(Clone, Debug)]
pub struct OpenOptions {
    read: bool,
    write: bool,
    append: bool,
    truncate: bool,
    create: bool,
    create_new: bool,
}

impl OpenOptions {
    pub fn new() -> OpenOptions {
        OpenOptions { read: false, write: false, append: false, truncate: false, create: false, create_new: false }
    }

    pub fn read(&mut self, read: bool) {
        self.read = read;
    }
    pub fn write(&mut self, write: bool) {
        self.write = write;
    }
    pub fn append(&mut self, append: bool) {
        self.append = append;
    }
    pub fn truncate(&mut self, truncate: bool) {
        self.truncate = truncate;
    }
    pub fn create(&mut self, create: bool) {
        self.create = create;
    }
    pub fn create_new(&mut self, create_new: bool) {
        self.create_new = create_new;
    }
}

pub struct File {
    /// `None`: a directory above the mounts, opened to look at.
    mount: Option<&'static Service>,
    rel: String,
    /// The path as opened, for `Debug`.
    path: String,
    pos: AtomicU64,
    append: bool,
    dir: bool,
}

impl File {
    pub fn open(path: &Path, opts: &OpenOptions) -> io::Result<File> {
        let writing = opts.write || opts.append;
        if !opts.read && !writing {
            return Err(io::const_error!(io::ErrorKind::InvalidInput, "open for neither reading nor writing"));
        }
        if (opts.truncate && opts.append) || ((opts.truncate || opts.create || opts.create_new) && !writing) {
            return Err(io::const_error!(io::ErrorKind::InvalidInput, "invalid combination of open options"));
        }
        let abs = absolute_text(path)?;
        let place = match resolve(&abs) {
            // Not under any mount: nothing can be made there.
            Err(e) if writing && e.kind() == io::ErrorKind::NotFound => return Err(above_error()),
            other => other?,
        };
        let (m, rel) = match place {
            Place::Above(_) if writing => return Err(above_error()),
            Place::Above(_) => return Ok(File { mount: None, rel: String::new(), path: abs, pos: AtomicU64::new(0), append: false, dir: true }),
            Place::In(m, rel) => (m, rel),
        };
        let dir = match stat_in(m, &rel) {
            Ok(attr) => {
                if opts.create_new {
                    return Err(io::const_error!(io::ErrorKind::AlreadyExists, "already exists"));
                }
                if attr.dir && writing {
                    return Err(io::const_error!(io::ErrorKind::IsADirectory, "is a directory"));
                }
                if opts.truncate && !attr.dir && attr.size > 0 {
                    unit(m.call(TRUNCATE, |w| {
                        w.str(&rel);
                        w.u64(0);
                    })?)?;
                }
                attr.dir
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound && (opts.create || opts.create_new) => {
                unit(m.call(REPLACE, |w| {
                    w.str(&rel);
                    w.bytes(&[]);
                })?)?;
                false
            }
            Err(e) => return Err(e),
        };
        Ok(File { mount: Some(m), rel, path: abs, pos: AtomicU64::new(0), append: opts.append, dir })
    }

    fn mount(&self) -> io::Result<&'static Service> {
        self.mount.ok_or_else(above_error)
    }

    pub fn file_attr(&self) -> io::Result<FileAttr> {
        match self.mount {
            Some(m) => stat_in(m, &self.rel),
            None => Ok(FileAttr::dir()),
        }
    }

    pub fn fsync(&self) -> io::Result<()> {
        // Every write is committed by the time the service answers.
        Ok(())
    }

    pub fn datasync(&self) -> io::Result<()> {
        Ok(())
    }

    pub fn lock(&self) -> io::Result<()> {
        Ok(())
    }

    pub fn lock_shared(&self) -> io::Result<()> {
        Ok(())
    }

    pub fn try_lock(&self) -> Result<(), TryLockError> {
        Ok(())
    }

    pub fn try_lock_shared(&self) -> Result<(), TryLockError> {
        Ok(())
    }

    pub fn unlock(&self) -> io::Result<()> {
        Ok(())
    }

    pub fn truncate(&self, size: u64) -> io::Result<()> {
        unit(self.mount()?.call(TRUNCATE, |w| {
            w.str(&self.rel);
            w.u64(size);
        })?)
    }

    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_into(buf.len(), |data| buf[..data.len()].copy_from_slice(data))
    }

    /// Read up to `room` bytes at the position, handing them to `put`.
    fn read_into(&self, room: usize, put: impl FnOnce(&[u8])) -> io::Result<usize> {
        if self.dir {
            return Err(io::const_error!(io::ErrorKind::IsADirectory, "is a directory"));
        }
        let want = room.min(CHUNK);
        if want == 0 {
            return Ok(0);
        }
        let pos = self.pos.load(Ordering::Relaxed);
        let reply = self.mount()?.call(READ, |w| {
            w.str(&self.rel);
            w.u64(pos);
            w.u32(want as u32);
        })?;
        let n = result(reply, |r| {
            let data = r.bytes()?;
            let n = data.len().min(want);
            put(&data[..n]);
            Ok(n)
        })?;
        self.pos.store(pos + n as u64, Ordering::Relaxed);
        Ok(n)
    }

    pub fn read_vectored(&self, bufs: &mut [IoSliceMut<'_>]) -> io::Result<usize> {
        crate::io::default_read_vectored(|buf| self.read(buf), bufs)
    }

    pub fn is_read_vectored(&self) -> bool {
        false
    }

    /// Into the cursor as it is: initializing it first, as the default
    /// does, would zero all of a big `fs::read`'s buffer on every call.
    pub fn read_buf(&self, mut cursor: BorrowedCursor<'_>) -> io::Result<()> {
        self.read_into(cursor.capacity(), |data| cursor.append(data)).map(drop)
    }

    pub fn write(&self, buf: &[u8]) -> io::Result<usize> {
        if self.dir {
            return Err(io::const_error!(io::ErrorKind::IsADirectory, "is a directory"));
        }
        let m = self.mount()?;
        let data = &buf[..buf.len().min(CHUNK)];
        let pos = if self.append { stat_in(m, &self.rel)?.size } else { self.pos.load(Ordering::Relaxed) };
        unit(m.call(WRITE, |w| {
            w.str(&self.rel);
            w.u64(pos);
            w.bytes(data);
        })?)?;
        self.pos.store(pos + data.len() as u64, Ordering::Relaxed);
        Ok(data.len())
    }

    pub fn write_vectored(&self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        crate::io::default_write_vectored(|buf| self.write(buf), bufs)
    }

    pub fn is_write_vectored(&self) -> bool {
        false
    }

    pub fn flush(&self) -> io::Result<()> {
        Ok(())
    }

    pub fn seek(&self, pos: SeekFrom) -> io::Result<u64> {
        let base = match pos {
            SeekFrom::Start(n) => {
                self.pos.store(n, Ordering::Relaxed);
                return Ok(n);
            }
            SeekFrom::Current(_) => self.pos.load(Ordering::Relaxed),
            SeekFrom::End(_) => self.file_attr()?.size,
        };
        let delta = match pos {
            SeekFrom::Current(d) | SeekFrom::End(d) => d,
            SeekFrom::Start(_) => 0,
        };
        let new = base.checked_add_signed(delta).ok_or(io::const_error!(io::ErrorKind::InvalidInput, "seek before the start"))?;
        self.pos.store(new, Ordering::Relaxed);
        Ok(new)
    }

    pub fn size(&self) -> Option<io::Result<u64>> {
        Some(self.file_attr().map(|a| a.size))
    }

    pub fn tell(&self) -> io::Result<u64> {
        Ok(self.pos.load(Ordering::Relaxed))
    }

    pub fn duplicate(&self) -> io::Result<File> {
        Ok(File {
            mount: self.mount,
            rel: self.rel.clone(),
            path: self.path.clone(),
            pos: AtomicU64::new(self.pos.load(Ordering::Relaxed)),
            append: self.append,
            dir: self.dir,
        })
    }

    pub fn set_permissions(&self, _perm: FilePermissions) -> io::Result<()> {
        unsupported()
    }

    pub fn set_times(&self, _times: FileTimes) -> io::Result<()> {
        unsupported()
    }
}

impl fmt::Debug for File {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("File").field("path", &self.path).finish()
    }
}

#[derive(Debug)]
pub struct DirBuilder {}

impl DirBuilder {
    pub fn new() -> DirBuilder {
        DirBuilder {}
    }

    pub fn mkdir(&self, p: &Path) -> io::Result<()> {
        match resolve(&absolute_text(p)?)? {
            Place::In(_, rel) if rel.is_empty() => Err(io::const_error!(io::ErrorKind::AlreadyExists, "already exists")),
            Place::In(m, rel) => unit(m.call(MKDIR, |w| w.str(&rel))?),
            Place::Above(_) => Err(io::const_error!(io::ErrorKind::AlreadyExists, "already exists")),
        }
    }
}

pub fn readdir(p: &Path) -> io::Result<ReadDir> {
    let entries = match resolve(&absolute_text(p)?)? {
        Place::In(m, rel) => result(m.call(LIST, |w| w.str(&rel))?, |r| r.list(entry))?,
        Place::Above(names) => names.into_iter().map(|n| (n, FileAttr::dir())).collect(),
    };
    let dir = p.to_path_buf();
    Ok(ReadDir { entries: entries.into_iter().map(|(name, attr)| DirEntry { dir: dir.clone(), name, attr }).collect::<Vec<_>>().into_iter() })
}

fn inside(p: &Path) -> io::Result<(&'static Service, String)> {
    match resolve(&absolute_text(p)?)? {
        Place::In(_, rel) if rel.is_empty() => Err(above_error()),
        Place::In(m, rel) => Ok((m, rel)),
        Place::Above(_) => Err(above_error()),
    }
}

fn remove(p: &Path, want_dir: bool, recursive: bool) -> io::Result<()> {
    let (m, rel) = inside(p)?;
    // The link itself, not what it names.
    let attr = lstat_in(m, &rel)?;
    match (attr.dir, want_dir) {
        (true, false) => return Err(io::const_error!(io::ErrorKind::IsADirectory, "is a directory")),
        (false, true) => return Err(io::const_error!(io::ErrorKind::NotADirectory, "not a directory")),
        _ => {}
    }
    unit(m.call(REMOVE, |w| {
        w.str(&rel);
        w.bool(recursive);
    })?)
}

pub fn unlink(p: &Path) -> io::Result<()> {
    remove(p, false, false)
}

pub fn rename(old: &Path, new: &Path) -> io::Result<()> {
    let (a, from) = inside(old)?;
    let (b, to) = inside(new)?;
    if !crate::ptr::eq(a, b) {
        return Err(io::const_error!(io::ErrorKind::CrossesDevices, "rename across directories this program was given apart"));
    }
    unit(a.call(RENAME, |w| {
        w.str(&from);
        w.str(&to);
    })?)
}

pub fn set_perm(_p: &Path, _perm: FilePermissions) -> io::Result<()> {
    unsupported()
}

pub fn set_times(_p: &Path, _times: FileTimes) -> io::Result<()> {
    unsupported()
}

pub fn set_times_nofollow(_p: &Path, _times: FileTimes) -> io::Result<()> {
    unsupported()
}

pub fn rmdir(p: &Path) -> io::Result<()> {
    remove(p, true, false)
}

pub fn remove_dir_all(p: &Path) -> io::Result<()> {
    remove(p, true, true)
}

pub fn exists(p: &Path) -> io::Result<bool> {
    match stat(p) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub fn readlink(p: &Path) -> io::Result<PathBuf> {
    let (m, rel) = inside(p)?;
    let target = result(m.call(READLINK, |w| w.str(&rel))?, |r| r.string())
        .map_err(|e| if e.kind() == io::ErrorKind::InvalidInput { io::const_error!(io::ErrorKind::InvalidInput, "not a symbolic link") } else { e })?;
    // Absolute targets start at the mount.
    Ok(PathBuf::from(match target.strip_prefix('/') {
        Some(rest) if m.name() == "/" => format!("/{rest}"),
        Some(rest) => format!("{}/{rest}", m.name()),
        None => target,
    }))
}

pub fn symlink(original: &Path, link: &Path) -> io::Result<()> {
    let (m, rel) = inside(link)?;
    let target = original.to_str().ok_or(io::const_error!(io::ErrorKind::InvalidInput, "path isn't UTF-8"))?;
    // An absolute target names a path in the program's tree: as the
    // service counts it, from the mount (it can't point into another).
    let target = if target.starts_with('/') {
        let abs = absolute_text(original)?;
        match resolve(&abs)? {
            Place::In(t, rest) if crate::ptr::eq(t, m) => format!("/{rest}"),
            _ => return Err(io::const_error!(io::ErrorKind::CrossesDevices, "a link can't point into another directory this program was given")),
        }
    } else {
        String::from(target)
    };
    unit(m.call(SYMLINK, |w| {
        w.str(&rel);
        w.str(&target);
    })?)
}

pub fn link(_src: &Path, _dst: &Path) -> io::Result<()> {
    unsupported()
}

pub fn stat(p: &Path) -> io::Result<FileAttr> {
    match resolve(&absolute_text(p)?)? {
        Place::In(m, rel) => stat_in(m, &rel),
        Place::Above(_) => Ok(FileAttr::dir()),
    }
}

pub fn lstat(p: &Path) -> io::Result<FileAttr> {
    match resolve(&absolute_text(p)?)? {
        Place::In(m, rel) => lstat_in(m, &rel),
        Place::Above(_) => Ok(FileAttr::dir()),
    }
}

/// The absolute path, `.` and `..` gone and every link followed, name by
/// name (at most 40 links).
pub fn canonicalize(p: &Path) -> io::Result<PathBuf> {
    let mut path = absolute_text(p)?;
    let mut links = 0;
    'again: loop {
        let parts: Vec<String> = path.split('/').filter(|s| !s.is_empty()).map(String::from).collect();
        let mut done = String::new();
        for (i, part) in parts.iter().enumerate() {
            let here = format!("{done}/{part}");
            if lstat(Path::new(&here))?.link {
                links += 1;
                if links > 40 {
                    return Err(io::const_error!(io::ErrorKind::FilesystemLoop, "too many links"));
                }
                let target = readlink(Path::new(&here))?;
                let target = target.to_str().unwrap_or("");
                let rest = parts[i + 1..].join("/");
                let next = if target.starts_with('/') { format!("{target}/{rest}") } else { format!("{done}/{target}/{rest}") };
                path = absolute_text(Path::new(&next))?;
                continue 'again;
            }
            done = here;
        }
        return Ok(PathBuf::from(if done.is_empty() { String::from("/") } else { done }));
    }
}

pub fn copy(from: &Path, to: &Path) -> io::Result<u64> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    let src = File::open(from, &opts)?;
    if src.dir {
        return Err(io::const_error!(io::ErrorKind::IsADirectory, "is a directory"));
    }
    let mut opts = OpenOptions::new();
    opts.write(true);
    opts.create(true);
    opts.truncate(true);
    let dst = File::open(to, &opts)?;
    let mut buf = vec![0u8; CHUNK];
    let mut total = 0;
    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            return Ok(total);
        }
        let mut done = 0;
        while done < n {
            done += dst.write(&buf[done..n])?;
        }
        total += n as u64;
    }
}
