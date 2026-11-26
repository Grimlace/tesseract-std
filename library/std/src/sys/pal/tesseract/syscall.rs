//! The `syscall` instruction (x86_64; the convention in `tesseract_abi`).

use tesseract_abi::Syscall;

/// Make syscall `number` with up to six arguments; returns `rax`.
///
/// # Safety
/// The kernel validates arguments, so a bad pointer gets an error instead
/// of memory corruption; but some calls (`thread_exit`) don't return, and
/// memory calls change what addresses are valid.
#[inline]
pub unsafe fn raw(number: u64, args: [u64; 6]) -> i64 {
    let ret: i64;
    // SAFETY: rcx and r11 are clobbered, everything else is preserved.
    unsafe {
        crate::arch::asm!(
            "syscall",
            inlateout("rax") number as i64 => ret,
            in("rdi") args[0],
            in("rsi") args[1],
            in("rdx") args[2],
            in("r10") args[3],
            in("r8") args[4],
            in("r9") args[5],
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    ret
}

/// [`raw`] by name.
///
/// # Safety
/// As for [`raw`].
#[inline]
pub unsafe fn call(number: Syscall, args: [u64; 6]) -> i64 {
    unsafe { raw(number as u64, args) }
}
