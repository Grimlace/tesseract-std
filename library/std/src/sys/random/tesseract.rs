//! Random bytes: the CPU's RDRAND, as the rng service seeds itself.
//!
//! Temporary: once std speaks to services, this asks `rng` (one generator
//! for the system, which also works where RDRAND doesn't, as under QEMU's
//! emulation). Until then, without RDRAND the bytes come from the cycle
//! counter, mixed: good for hash map keys, not for secrets.

use crate::sync::atomic::{AtomicU64, Ordering};

fn rdrand() -> Option<u64> {
    let leaf = crate::arch::x86_64::__cpuid(1);
    if leaf.ecx & (1 << 30) == 0 {
        return None;
    }
    for _ in 0..10 {
        let value: u64;
        let ok: u8;
        // SAFETY: RDRAND only writes the output register and the flags.
        unsafe {
            crate::arch::asm!("rdrand {v}", "setc {ok}", v = out(reg) value, ok = out(reg_byte) ok, options(nomem, nostack));
        }
        if ok == 1 {
            return Some(value);
        }
    }
    None
}

/// The cycle counter through SplitMix64, never the same value twice.
fn weak() -> u64 {
    static STATE: AtomicU64 = AtomicU64::new(0);
    // SAFETY: reads the time-stamp counter.
    let tsc = unsafe { crate::arch::x86_64::_rdtsc() };
    let mut z = STATE.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed).wrapping_add(tsc);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

pub fn fill_bytes(bytes: &mut [u8]) {
    for chunk in bytes.chunks_mut(8) {
        let v = rdrand().unwrap_or_else(weak).to_ne_bytes();
        chunk.copy_from_slice(&v[..chunk.len()]);
    }
}
