//! Starting programs. A program is a boot module, by name, for now
//! (`process_create`; the store comes later): `Command::new("std-test")`,
//! or a path whose last part is the name. The child gets its arguments,
//! environment and working directory in its info block
//! (`pal::tesseract::info`), and a share of this program's namespace
//! (`share`), so it sees what this one sees. Its standard streams are
//! this one's (a pipe of ours is shared with it), nothing, or pipes
//! (channels), passed as its startup handles; the info block says which.

use super::env::{CommandEnv, CommandEnvs, CommandResolvedEnvs};
pub use crate::ffi::OsString as EnvKey;
use crate::ffi::{OsStr, OsString};
use crate::num::NonZero;
use crate::path::Path;
use crate::process::StdioPipes;
use crate::sys::fs::File;
use crate::sys::ipc::{Handle, status};
use crate::sys::syscall::call;
use crate::{fmt, io};
use tesseract_abi::{ExitInfo, Status, Syscall, signals};

////////////////////////////////////////////////////////////////////////////////
// Command
////////////////////////////////////////////////////////////////////////////////

pub struct Command {
    program: OsString,
    args: Vec<OsString>,
    env: CommandEnv,

    cwd: Option<OsString>,
    stdin: Option<Stdio>,
    stdout: Option<Stdio>,
    stderr: Option<Stdio>,
}

#[derive(Debug)]
pub enum Stdio {
    Inherit,
    Null,
    MakePipe,
    ParentStdout,
    ParentStderr,
    /// A pipe end of ours, given to the child.
    Pipe(ChildPipe),
    #[allow(dead_code)] // This variant exists only for the Debug impl
    InheritFile(File),
}

impl Command {
    pub fn new(program: &OsStr) -> Command {
        Command {
            program: program.to_owned(),
            args: vec![program.to_owned()],
            env: Default::default(),
            cwd: None,
            stdin: None,
            stdout: None,
            stderr: None,
        }
    }

    pub fn arg(&mut self, arg: &OsStr) {
        self.args.push(arg.to_owned());
    }

    pub fn env_mut(&mut self) -> &mut CommandEnv {
        &mut self.env
    }

    pub fn cwd(&mut self, dir: &OsStr) {
        self.cwd = Some(dir.to_owned());
    }

    pub fn stdin(&mut self, stdin: Stdio) {
        self.stdin = Some(stdin);
    }

    pub fn stdout(&mut self, stdout: Stdio) {
        self.stdout = Some(stdout);
    }

    pub fn stderr(&mut self, stderr: Stdio) {
        self.stderr = Some(stderr);
    }

    pub fn get_program(&self) -> &OsStr {
        &self.program
    }

    pub fn get_args(&self) -> CommandArgs<'_> {
        let mut iter = self.args.iter();
        iter.next();
        CommandArgs { iter }
    }

    pub fn get_envs(&self) -> CommandEnvs<'_> {
        self.env.iter()
    }

    pub fn get_env_clear(&self) -> bool {
        self.env.does_clear()
    }

    pub fn get_resolved_envs(&self) -> CommandResolvedEnvs {
        CommandResolvedEnvs::new(self.env.capture())
    }

    pub fn get_current_dir(&self) -> Option<&Path> {
        self.cwd.as_ref().map(|cs| Path::new(cs))
    }

    pub fn spawn(
        &mut self,
        default: Stdio,
        needs_stdin: bool,
    ) -> io::Result<(Process, StdioPipes)> {
        use crate::sys::info::{STDIO_HANDLE, STDIO_LOG, STDIO_NULL};
        use crate::sys::stdio::{Route, routes};
        // The child's streams: codes for its info block, the handles it
        // gets (startup handles), the pipe ends we keep.
        let mut codes = [STDIO_LOG; 3];
        let mut handles: Vec<Handle> = Vec::new();
        let mut ours: [Option<ChildPipe>; 3] = [None, None, None];
        // Threads copying between files and the child (waited for with it).
        let mut copies = Vec::new();
        let streams = [self.stdin.take(), self.stdout.take(), self.stderr.take()];
        for (i, s) in streams.into_iter().enumerate() {
            let s = s.unwrap_or(match &default {
                // `output()`: no stdin unless asked for.
                Stdio::MakePipe if i == 0 && !needs_stdin => Stdio::Null,
                Stdio::MakePipe => Stdio::MakePipe,
                Stdio::Null => Stdio::Null,
                _ => Stdio::Inherit,
            });
            let ours_of = |j: usize, handles: &mut Vec<Handle>| -> io::Result<u32> {
                Ok(match &routes()[j] {
                    Route::Log => STDIO_LOG,
                    Route::Null => STDIO_NULL,
                    Route::Pipe(p) => {
                        let rights = tesseract_abi::rights::READ | tesseract_abi::rights::WRITE | tesseract_abi::rights::WAIT | tesseract_abi::rights::TRANSFER;
                        // SAFETY: a duplicate of our own handle.
                        let dup = status(unsafe { call(Syscall::HandleDup, [p.handle().raw() as u64, rights as u64, 0, 0, 0, 0]) }).map_err(crate::sys::ipc::io_error)?;
                        handles.push(Handle::from_raw(dup as u32));
                        STDIO_HANDLE + handles.len() as u32 - 1
                    }
                })
            };
            codes[i] = match s {
                Stdio::Inherit => ours_of(i, &mut handles)?,
                Stdio::ParentStdout => ours_of(1, &mut handles)?,
                Stdio::ParentStderr => ours_of(2, &mut handles)?,
                Stdio::Null => STDIO_NULL,
                Stdio::MakePipe => {
                    let (mine, theirs) = crate::sys::ipc::Channel::create()?;
                    ours[i] = Some(ChildPipe::from_channel(mine));
                    handles.push(theirs.0);
                    STDIO_HANDLE + handles.len() as u32 - 1
                }
                Stdio::Pipe(p) => {
                    handles.push(Handle::from_raw(p.into_raw()));
                    STDIO_HANDLE + handles.len() as u32 - 1
                }
                // A file: a pipe to the child, and a thread here copying
                // between it and the file (stdin: the file in; stdout,
                // stderr: out to the file). It ends when the child closes
                // its end.
                Stdio::InheritFile(file) => {
                    let (mine, theirs) = crate::sys::ipc::Channel::create()?;
                    let pipe = ChildPipe::from_channel(mine);
                    let to_child = i == 0;
                    let copy = crate::thread::Builder::new()
                        .name("std: a child's file".into())
                        .spawn(move || {
                            let mut buf = vec![0u8; 32 * 1024];
                            loop {
                                let (from, to): (&dyn Fn(&mut [u8]) -> io::Result<usize>, &dyn Fn(&[u8]) -> io::Result<usize>) =
                                    if to_child { (&|b| file.read(b), &|b| pipe.write(b)) } else { (&|b| pipe.read(b), &|b| file.write(b)) };
                                let n = match from(&mut buf) {
                                    Ok(0) | Err(_) => return,
                                    Ok(n) => n,
                                };
                                let mut done = 0;
                                while done < n {
                                    match to(&buf[done..n]) {
                                        Ok(0) | Err(_) => return,
                                        Ok(w) => done += w,
                                    }
                                }
                            }
                        })?;
                    copies.push(copy);
                    handles.push(theirs.0);
                    STDIO_HANDLE + handles.len() as u32 - 1
                }
            };
        }
        let text = |s: &OsStr| s.to_str().map(String::from).ok_or(io::const_error!(io::ErrorKind::InvalidInput, "not UTF-8"));
        let program = text(&self.program)?;
        // A path names the program by its last part.
        let name = program.rsplit('/').next().unwrap_or(&program);
        let cwd = match &self.cwd {
            Some(dir) => crate::sys::mounts::absolute_text(Path::new(dir))?,
            None => crate::sys::paths::cwd(),
        };
        let info = crate::sys::info::Info {
            args: self.args.iter().map(|a| text(a)).collect::<io::Result<_>>()?,
            env: self.env.capture().iter().map(|(k, v)| Ok((text(k)?, text(v)?))).collect::<io::Result<_>>()?,
            cwd,
            stdio: codes,
        }
        .encode();
        let raw: Vec<u32> = handles.iter().map(|h| h.raw()).collect();
        let block = [info.as_ptr() as u64, info.len() as u64];
        // What this program sees, if its namespace can share itself.
        let namespace = crate::sys::services::share().ok().map(|c| c.0.into_raw()).unwrap_or(0);
        // SAFETY: the kernel reads the name and the info block; the
        // namespace handle moves to the child.
        let r = status(unsafe {
            call(Syscall::ProcessCreate, [name.as_ptr() as u64, name.len() as u64, raw.as_ptr() as u64, raw.len() as u64, namespace as u64, &raw const block as u64])
        });
        match r {
            Ok(h) => {
                // They moved to the child.
                handles.into_iter().for_each(|h| drop(h.into_raw()));
                let [stdin, stdout, stderr] = ours;
                Ok((Process { handle: Handle::from_raw(h as u32), status: None, copies }, StdioPipes { stdin, stdout, stderr }))
            }
            Err(s) => {
                if namespace != 0 {
                    drop(Handle::from_raw(namespace));
                }
                Err(match s {
                    Status::InvalidArgs => io::const_error!(io::ErrorKind::NotFound, "no program by that name"),
                    s => crate::sys::ipc::io_error(s),
                })
            }
        }
    }
}

impl From<ChildPipe> for Stdio {
    fn from(pipe: ChildPipe) -> Stdio {
        Stdio::Pipe(pipe)
    }
}

impl From<io::Stdout> for Stdio {
    fn from(_: io::Stdout) -> Stdio {
        Stdio::ParentStdout
    }
}

impl From<io::Stderr> for Stdio {
    fn from(_: io::Stderr) -> Stdio {
        Stdio::ParentStderr
    }
}

impl From<File> for Stdio {
    fn from(file: File) -> Stdio {
        Stdio::InheritFile(file)
    }
}

impl fmt::Debug for Command {
    // show all attributes
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if f.alternate() {
            let mut debug_command = f.debug_struct("Command");
            debug_command.field("program", &self.program).field("args", &self.args);
            if !self.env.is_unchanged() {
                debug_command.field("env", &self.env);
            }

            if self.cwd.is_some() {
                debug_command.field("cwd", &self.cwd);
            }

            if self.stdin.is_some() {
                debug_command.field("stdin", &self.stdin);
            }
            if self.stdout.is_some() {
                debug_command.field("stdout", &self.stdout);
            }
            if self.stderr.is_some() {
                debug_command.field("stderr", &self.stderr);
            }

            debug_command.finish()
        } else {
            if let Some(ref cwd) = self.cwd {
                write!(f, "cd {cwd:?} && ")?;
            }
            if self.env.does_clear() {
                write!(f, "env -i ")?;
                // Altered env vars will be printed next, that should exactly work as expected.
            } else {
                // Removed env vars need the command to be wrapped in `env`.
                let mut any_removed = false;
                for (key, value_opt) in self.get_envs() {
                    if value_opt.is_none() {
                        if !any_removed {
                            write!(f, "env ")?;
                            any_removed = true;
                        }
                        write!(f, "-u {} ", key.to_string_lossy())?;
                    }
                }
            }
            // Altered env vars can just be added in front of the program.
            for (key, value_opt) in self.get_envs() {
                if let Some(value) = value_opt {
                    write!(f, "{}={value:?} ", key.to_string_lossy())?;
                }
            }
            if self.program != self.args[0] {
                write!(f, "[{:?}] ", self.program)?;
            }
            write!(f, "{:?}", self.args[0])?;

            for arg in &self.args[1..] {
                write!(f, " {:?}", arg)?;
            }
            Ok(())
        }
    }
}

/// How a child ended: its exit code, or killed by the kernel (a fault).
#[derive(PartialEq, Eq, Clone, Copy, Debug, Default)]
pub struct ExitStatus {
    code: i64,
    killed: bool,
}

impl ExitStatus {
    pub fn exit_ok(&self) -> Result<(), ExitStatusError> {
        if self.code == 0 && !self.killed { Ok(()) } else { Err(ExitStatusError(*self)) }
    }

    pub fn code(&self) -> Option<i32> {
        (!self.killed).then_some(self.code as i32)
    }
}

impl fmt::Display for ExitStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.killed { write!(f, "killed") } else { write!(f, "exit status: {}", self.code) }
    }
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub struct ExitStatusError(ExitStatus);

impl Into<ExitStatus> for ExitStatusError {
    fn into(self) -> ExitStatus {
        self.0
    }
}

impl ExitStatusError {
    pub fn code(self) -> Option<NonZero<i32>> {
        self.0.code().and_then(NonZero::new)
    }
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub struct ExitCode(u8);

impl ExitCode {
    pub const SUCCESS: ExitCode = ExitCode(0);
    pub const FAILURE: ExitCode = ExitCode(1);

    pub fn as_i32(&self) -> i32 {
        self.0 as i32
    }
}

impl From<u8> for ExitCode {
    fn from(code: u8) -> Self {
        Self(code)
    }
}

pub struct Process {
    handle: Handle,
    status: Option<ExitStatus>,
    /// Threads copying a file to or from the child: done once it is, so
    /// what it wrote is in the file when waiting returns.
    copies: Vec<crate::thread::JoinHandle<()>>,
}

impl Process {
    /// The child's handle in this program (processes have no global ids).
    pub fn id(&self) -> u32 {
        self.handle.raw()
    }

    pub fn kill(&mut self) -> io::Result<()> {
        // SAFETY: a plain handle.
        status(unsafe { call(Syscall::ProcessKill, [self.handle.raw() as u64, 0, 0, 0, 0, 0]) }).map(drop).map_err(crate::sys::ipc::io_error)
    }

    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        loop {
            if let Some(s) = self.try_wait()? {
                return Ok(s);
            }
            self.handle.wait(signals::TERMINATED, u64::MAX).map_err(crate::sys::ipc::io_error)?;
        }
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(s) = self.status {
            return Ok(Some(s));
        }
        let mut info = ExitInfo::default();
        // SAFETY: the kernel writes one `ExitInfo`.
        match status(unsafe { call(Syscall::ProcessStatus, [self.handle.raw() as u64, &raw mut info as u64, 0, 0, 0, 0]) }) {
            Ok(_) => {
                // A fault, or `kill`.
                let s = ExitStatus { code: info.code, killed: info.how != ExitInfo::EXITED };
                self.status = Some(s);
                for copy in self.copies.drain(..) {
                    let _ = copy.join();
                }
                Ok(Some(s))
            }
            Err(Status::ShouldWait) => Ok(None),
            Err(s) => Err(crate::sys::ipc::io_error(s)),
        }
    }
}

pub struct CommandArgs<'a> {
    iter: crate::slice::Iter<'a, OsString>,
}

impl<'a> Iterator for CommandArgs<'a> {
    type Item = &'a OsStr;
    fn next(&mut self) -> Option<&'a OsStr> {
        self.iter.next().map(|os| &**os)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.iter.size_hint()
    }
}

impl<'a> ExactSizeIterator for CommandArgs<'a> {
    fn len(&self) -> usize {
        self.iter.len()
    }
    fn is_empty(&self) -> bool {
        self.iter.is_empty()
    }
}

impl<'a> fmt::Debug for CommandArgs<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter.clone()).finish()
    }
}

pub type ChildPipe = crate::sys::pipe::Pipe;

pub fn read_output(out: ChildPipe, stdout: &mut Vec<u8>, err: ChildPipe, stderr: &mut Vec<u8>) -> io::Result<()> {
    crate::sys::pipe::read2(out, stdout, err, stderr)
}

/// Processes have no global ids; 0 for every one.
pub fn getpid() -> u32 {
    0
}
