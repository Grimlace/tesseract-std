//! Tesseract-specific: what a program starts with, and the raw kernel
//! interface (for runtimes like the OS's `rt`, which build their own
//! handles and protocols on top).

#![unstable(feature = "tesseract_os", issue = "none")]

use crate::sync::atomic::Ordering;
use crate::sys::{NAMESPACE, STARTUP, STARTUP_COUNT};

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

/// Take the namespace channel (its raw handle), if the program has one and
/// it's not taken yet.
pub fn take_namespace() -> Option<u32> {
    match NAMESPACE.swap(0, Ordering::Relaxed) {
        0 => None,
        h => Some(h),
    }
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
