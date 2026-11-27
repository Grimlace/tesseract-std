//! Tesseract-specific: what a program starts with, its namespace, and the
//! raw kernel interface (for runtimes like the OS's `rt`, which build
//! their own handles and protocols on top).

#![unstable(feature = "tesseract_os", issue = "none")]

use crate::sync::atomic::Ordering;
use crate::sys::{STARTUP, STARTUP_COUNT};

/// How many startup handles this program got.
pub fn startup_handle_count() -> usize {
    STARTUP_COUNT.load(Ordering::Relaxed) as usize
}

/// Take startup handle `index` (0-based, in the order the creator passed
/// them): its raw value. Each can be taken once.
pub fn take_startup_handle(index: usize) -> Option<u32> {
    if index >= startup_handle_count() {
        return None;
    }
    let bit = 1 << index;
    (STARTUP.fetch_and(!bit, Ordering::Relaxed) & bit != 0).then(|| index as u32 + 1)
}

/// A new connection to the service `name` in this program's namespace:
/// a raw channel handle, the caller's to close.
pub fn open_service(name: &str) -> crate::io::Result<u32> {
    crate::sys::services::open(name).map(|c| c.0.into_raw())
}

/// The names in this program's namespace.
pub fn service_names() -> crate::io::Result<Vec<crate::string::String>> {
    crate::sys::services::names()
}

/// Make syscall `number` with up to six arguments; returns the raw result
/// (a non-negative value, or a negative status).
///
/// # Safety
/// The kernel checks every argument, but some calls end the thread or
/// change which memory is mapped.
pub unsafe fn syscall(number: u64, args: [u64; 6]) -> i64 {
    unsafe { crate::sys::syscall::raw(number, args) }
}
