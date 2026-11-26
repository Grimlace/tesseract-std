//! `process::exit` while other threads run, for the kernel test
//! `std_works`: one spins without making a syscall, one waits forever on a
//! lock. The process must still end, with the code given (7).

use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

fn main() {
    let spinner = thread::spawn(|| {
        let mut x = 0u64;
        loop {
            x = std::hint::black_box(x.wrapping_add(1));
        }
    });
    let pair = Arc::new((Mutex::new(()), Condvar::new()));
    let p = pair.clone();
    let waiter = thread::spawn(move || {
        let guard = p.0.lock().unwrap();
        let _never = p.1.wait(guard);
    });
    thread::sleep(Duration::from_millis(50));
    println!("exiting with threads still running");
    std::mem::forget((spinner, waiter));
    std::process::exit(7);
}
