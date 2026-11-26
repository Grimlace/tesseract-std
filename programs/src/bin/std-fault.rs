//! A thread that faults, for the kernel test `std_works`: the whole
//! process must die (killed), though the main thread waits forever.

use std::thread;

fn main() {
    thread::spawn(|| {
        // SAFETY: none: this faults on purpose.
        unsafe { std::ptr::write_volatile(std::ptr::null_mut::<u64>(), 1) };
    });
    loop {
        thread::park();
    }
}
