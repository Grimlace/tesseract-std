//! Futexes: the kernel's `futex_wait` and `futex_wake`, which std's locks,
//! condition variables, `Once` and thread parking are built on.

use super::syscall::call;
use crate::sync::atomic::Atomic;
use crate::time::Duration;
use tesseract_abi::{Status, Syscall};

/// An atomic for use as a futex that is at least 32-bits but may be larger
pub type Futex = Atomic<Primitive>;
/// Must be the underlying type of Futex
pub type Primitive = u32;

/// An atomic for use as a futex that is at least 8-bits but may be larger.
pub type SmallFutex = Atomic<SmallPrimitive>;
/// Must be the underlying type of SmallFutex
pub type SmallPrimitive = u32;

/// Milliseconds for the kernel, rounded up (`u64::MAX`: no limit).
pub(crate) fn timeout_ms(timeout: Option<Duration>) -> u64 {
    match timeout {
        None => u64::MAX,
        Some(d) => {
            let ms = d.as_millis() + (d.subsec_nanos() % 1_000_000 != 0) as u128;
            u64::try_from(ms).unwrap_or(u64::MAX - 1).min(u64::MAX - 1)
        }
    }
}

/// Sleep while `futex` holds `expected`, until woken or `timeout`. False
/// if the timeout passed.
pub fn futex_wait(futex: &Atomic<u32>, expected: u32, timeout: Option<Duration>) -> bool {
    // The kernel counts in timer ticks, which can run ahead of the clock
    // (under emulation they arrive in bursts): a timeout is over when the
    // clock says so.
    let deadline = timeout.and_then(|t| crate::time::Instant::now().checked_add(t));
    let mut left = timeout;
    loop {
        // SAFETY: the kernel only reads the word.
        let r = unsafe { call(Syscall::FutexWait, [futex.as_ptr() as u64, expected as u64, timeout_ms(left), 0, 0, 0]) };
        if r != Status::TimedOut as i64 {
            return true;
        }
        match deadline.map(|d| d.saturating_duration_since(crate::time::Instant::now())) {
            Some(rest) if !rest.is_zero() => left = Some(rest),
            _ => return false,
        }
    }
}

/// Wake one waiter; whether there was one.
#[inline]
pub fn futex_wake(futex: &Atomic<u32>) -> bool {
    // SAFETY: as above.
    unsafe { call(Syscall::FutexWake, [futex.as_ptr() as u64, 1, 0, 0, 0, 0]) > 0 }
}

#[inline]
pub fn futex_wake_all(futex: &Atomic<u32>) {
    // SAFETY: as above.
    unsafe { call(Syscall::FutexWake, [futex.as_ptr() as u64, u64::MAX, 0, 0, 0, 0]) };
}
