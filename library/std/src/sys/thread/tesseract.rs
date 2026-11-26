//! Threads: `thread_create` with a stack (below it a guard page) and a TLS
//! block of ours. The kernel clears the thread's *exit word* when it has
//! ended, so a joiner (or, for detached threads, the next spawn) knows the
//! stack and block are free to go.

use crate::ffi::CStr;
use crate::io;
use crate::mem::ManuallyDrop;
use crate::num::NonZero;
use crate::sync::Mutex;
use crate::sync::atomic::{AtomicU32, Ordering};
use crate::sys::futex::{futex_wait, timeout_ms};
use crate::sys::syscall::call;
use crate::sys::tls::Block;
use crate::sys::{cvt, futex};
use crate::thread::ThreadInit;
use crate::time::{Duration, Instant};
use tesseract_abi::{Syscall, vm};

/// Stacks are committed when made: 2 MiB, like other platforms' default.
pub const DEFAULT_MIN_STACK_SIZE: usize = 2 << 20;
const PAGE: usize = 4096;

/// What a thread runs on, freed once its exit word is 0.
struct Resources {
    stack: usize,
    stack_size: usize,
    tls: Block,
    exit: Box<AtomicU32>,
}

// SAFETY: plain memory, handed from thread to thread.
unsafe impl Send for Resources {}

impl Resources {
    fn ended(&self) -> bool {
        self.exit.load(Ordering::Acquire) == 0
    }

    /// Free everything. The thread must have ended.
    unsafe fn free(self) {
        // SAFETY: our reservation, unused since the thread ended.
        unsafe {
            call(Syscall::VmFree, [self.stack as u64, self.stack_size as u64, 0, 0, 0, 0]);
            self.tls.free();
        }
    }
}

/// Detached threads' resources, until they've ended.
static DETACHED: Mutex<Vec<Resources>> = Mutex::new(Vec::new());

/// Free what detached threads that have ended left.
fn reap() {
    let Ok(mut d) = DETACHED.try_lock() else { return };
    let mut i = 0;
    while i < d.len() {
        if d[i].ended() {
            // SAFETY: it ended.
            unsafe { d.swap_remove(i).free() };
        } else {
            i += 1;
        }
    }
}

pub struct Thread {
    res: ManuallyDrop<Resources>,
}

unsafe impl Send for Thread {}
unsafe impl Sync for Thread {}

impl Thread {
    pub unsafe fn new(stack: usize, init: Box<ThreadInit>) -> io::Result<Thread> {
        reap();
        let stack_size = stack.max(PAGE * 4).next_multiple_of(PAGE);
        // A guard page below the stack: running off the end faults.
        let total = stack_size + PAGE;
        // SAFETY: reserves fresh address space.
        let base = cvt(unsafe { call(Syscall::VmAllocate, [total as u64, 0, 0, 0, 0, 0]) })? as usize;
        let unwind = |e: io::Error| {
            // SAFETY: the reservation made just above.
            unsafe { call(Syscall::VmFree, [base as u64, total as u64, 0, 0, 0, 0]) };
            e
        };
        // SAFETY: inside our reservation.
        cvt(unsafe { call(Syscall::VmProtect, [(base + PAGE) as u64, stack_size as u64, (vm::READ | vm::WRITE) as u64, 0, 0, 0]) }).map_err(unwind)?;
        let Some(tls) = Block::new() else {
            return Err(unwind(io::const_error!(io::ErrorKind::OutOfMemory, "no memory for thread-local storage")));
        };
        let exit = Box::new(AtomicU32::new(1));
        let arg = Box::into_raw(init);
        // SAFETY: the stack and block are ours and stay until the exit
        // word clears; `thread_start` takes over `arg`.
        let r = unsafe {
            call(Syscall::ThreadCreate, [thread_start as usize as u64, (base + total) as u64, arg as u64, tls.pointer as u64, exit.as_ptr() as u64, 0])
        };
        if let Err(e) = cvt(r) {
            // SAFETY: the thread never started: nothing else has these.
            unsafe {
                drop(Box::from_raw(arg));
                tls.free();
            }
            return Err(unwind(e));
        }
        return Ok(Thread { res: ManuallyDrop::new(Resources { stack: base, stack_size: total, tls, exit }) });

        extern "C" fn thread_start(arg: usize) -> ! {
            // SAFETY: the box `new` leaked for this thread.
            let init = unsafe { Box::from_raw(arg as *mut ThreadInit) };
            let rust_start = init.init();
            rust_start();
            // std is the only runtime here: it runs the destructors.
            unsafe { crate::sys::thread_local::destructors::run() };
            crate::rt::thread_cleanup();
            // SAFETY: ends only this thread.
            unsafe { call(Syscall::ThreadExit, [0; 6]) };
            unreachable!()
        }
    }

    pub fn join(self) {
        let mut this = ManuallyDrop::new(self);
        // SAFETY: taken once; `this` isn't dropped.
        let res = unsafe { ManuallyDrop::take(&mut this.res) };
        loop {
            let v = res.exit.load(Ordering::Acquire);
            if v == 0 {
                break;
            }
            futex_wait(&res.exit, v, None);
        }
        // SAFETY: it ended.
        unsafe { res.free() };
    }
}

impl Drop for Thread {
    /// Detach: free it later, once it ends.
    fn drop(&mut self) {
        // SAFETY: dropped once.
        let res = unsafe { ManuallyDrop::take(&mut self.res) };
        DETACHED.lock().unwrap_or_else(|e| e.into_inner()).push(res);
    }
}

pub fn set_name(_name: &CStr) {
    // Names live in std's own thread handle; the kernel has none yet.
}

pub fn current_os_id() -> Option<u64> {
    None
}

pub fn available_parallelism() -> io::Result<NonZero<usize>> {
    // SAFETY: no arguments.
    let n = cvt(unsafe { call(Syscall::CpuCount, [0; 6]) })?;
    NonZero::new(n as usize).ok_or(io::Error::UNKNOWN_THREAD_COUNT)
}

pub fn yield_now() {
    // SAFETY: no arguments.
    unsafe { call(Syscall::ThreadYield, [0; 6]) };
}

pub fn sleep(dur: Duration) {
    if let Some(deadline) = Instant::now().checked_add(dur) {
        sleep_until(deadline);
    } else {
        // Forever.
        let word = futex::Futex::new(0);
        loop {
            futex_wait(&word, 0, None);
        }
    }
}

pub fn sleep_until(deadline: Instant) {
    // A word nobody wakes: the wait ends with its timeout.
    let word = futex::Futex::new(0);
    loop {
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let ms = timeout_ms(Some(deadline - now));
        // SAFETY: the kernel only reads the word.
        unsafe { call(Syscall::FutexWait, [word.as_ptr() as u64, 0, ms, 0, 0, 0]) };
    }
}
