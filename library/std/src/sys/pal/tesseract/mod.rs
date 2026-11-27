//! Tesseract: the platform layer under `std`.
//!
//! Everything here is a syscall (numbers and statuses from the OS's `abi`
//! crate, built into std as `tesseract_abi`) or a call to a service over a
//! channel. There is no libc and no file descriptor: a program starts with
//! its startup handles and a namespace (`abi`'s "Program entry state"),
//! which `std::os::tesseract` hands out.

#![forbid(unsafe_op_in_unsafe_fn)]

pub mod futex;
pub mod info;
pub mod ipc;
pub mod mounts;
pub mod services;
pub mod syscall;
pub mod tls;

use crate::io;
use crate::sync::atomic::{AtomicU32, Ordering};
use tesseract_abi::{Status, Syscall};

/// Startup handles not taken yet: bit `i` stands for handle `i + 1`.
pub(crate) static STARTUP: AtomicU32 = AtomicU32::new(0);
pub(crate) static STARTUP_COUNT: AtomicU32 = AtomicU32::new(0);
/// The namespace channel (0: none), until taken.
pub(crate) static NAMESPACE: AtomicU32 = AtomicU32::new(0);

/// The ELF entry point: the kernel calls it with the number of startup
/// handles and the namespace handle. Runs the program's `main` (which
/// rustc generates around the user's) and exits with its result.
#[cfg(not(test))]
#[unsafe(no_mangle)]
pub extern "C" fn _start(startup_handles: u64, namespace: u64) -> ! {
    let count = startup_handles.min(tesseract_abi::limits::MAX_STARTUP_HANDLES as u64) as u32;
    STARTUP_COUNT.store(count, Ordering::Relaxed);
    STARTUP.store(((1u64 << count) - 1) as u32, Ordering::Relaxed);
    NAMESPACE.store(namespace as u32, Ordering::Relaxed);
    // The main thread's thread-local variables.
    match tls::Block::new() {
        // SAFETY: a block for this thread, kept for the program's life.
        Some(block) => unsafe {
            syscall::call(Syscall::ThreadSetPointer, [block.pointer as u64, 0, 0, 0, 0, 0]);
            crate::mem::forget(block);
        },
        None => exit(134),
    }
    // The standard streams' handles are std's, not the program's to take.
    crate::sys::stdio::init();
    unsafe extern "C" {
        fn main(argc: isize, argv: *const *const u8) -> i32;
    }
    // SAFETY: rustc defines `main` for every binary crate.
    let code = unsafe { main(0, crate::ptr::null()) };
    exit(code)
}

/// End the program: every thread.
pub fn exit(code: i32) -> ! {
    crate::sys::stdio::flush_stderr();
    // SAFETY: `process_exit` takes a plain number and never returns.
    unsafe { syscall::call(Syscall::ProcessExit, [code as i64 as u64, 0, 0, 0, 0, 0]) };
    loop {
        crate::hint::spin_loop();
    }
}

// SAFETY: must be called only once during runtime initialization.
// NOTE: `_start` sets things up before `main`.
pub unsafe fn init(_argc: isize, _argv: *const *const u8, _sigpipe: u8) {}

// SAFETY: must be called only once during runtime cleanup.
pub unsafe fn cleanup() {}

pub fn unsupported<T>() -> io::Result<T> {
    Err(unsupported_err())
}

pub fn unsupported_err() -> io::Error {
    io::Error::UNSUPPORTED_PLATFORM
}

pub fn abort_internal() -> ! {
    // The same code as a panic in the OS's own runtime.
    exit(134)
}

/// A syscall status as an `io::Error` (its code is the status, negative).
pub fn status_error(status: Status) -> io::Error {
    io::Error::from_raw_os_error(status as i64 as i32)
}

/// A raw syscall result: the value, or the error.
pub fn cvt(raw: i64) -> io::Result<u64> {
    if raw >= 0 {
        Ok(raw as u64)
    } else {
        Err(status_error(Status::from_raw(raw).unwrap_or(Status::InvalidArgs)))
    }
}
