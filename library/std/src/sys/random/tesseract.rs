//! Random bytes from the `rng` service (`os:rng/rng.generator`): one
//! generator for the system, which also works where the CPU's RDRAND
//! doesn't (QEMU's emulation). Without the service: RDRAND, else the cycle
//! counter, mixed (good for hash map keys, not for secrets).

use crate::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use crate::sys::services::Service;

static RNG: Service = Service::new("rng");
/// Set once asking failed: don't ask again.
static NO_SERVICE: AtomicBool = AtomicBool::new(false);

/// Fill `bytes` from the service, 4096 at a time; false if it can't.
fn from_service(bytes: &mut [u8]) -> bool {
    if NO_SERVICE.load(Ordering::Relaxed) {
        return false;
    }
    for chunk in bytes.chunks_mut(4096) {
        let ok = RNG.call(2, |w| w.u32(chunk.len() as u32)).ok().and_then(|reply| {
            let mut r = reply.reader();
            if r.tag().ok()? {
                return None;
            }
            let data = r.bytes().ok()?;
            (data.len() == chunk.len()).then(|| chunk.copy_from_slice(data))
        });
        if ok.is_none() {
            NO_SERVICE.store(true, Ordering::Relaxed);
            return false;
        }
    }
    true
}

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
    if from_service(bytes) {
        return;
    }
    for chunk in bytes.chunks_mut(8) {
        let v = rdrand().unwrap_or_else(weak).to_ne_bytes();
        chunk.copy_from_slice(&v[..chunk.len()]);
    }
}
