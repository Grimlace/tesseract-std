//! std on Tesseract, checked from the inside: what works so far. Exits
//! with the number of failed checks (the kernel test `std_works` runs it).
//! Threads are checked on every CPU the machine has.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex, RwLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

fn main() {
    let mut failed = 0;
    let mut check = |name: &str, ok: bool| {
        if !ok {
            eprintln!("FAILED: {name}");
            failed += 1;
        }
    };
    println!("hello from std");

    let v: Vec<u64> = (0..100_000).collect();
    check("a Vec", v.iter().sum::<u64>() == 4_999_950_000);
    let big = vec![7u8; 64 << 20];
    check("a big allocation", big.len() == 64 << 20 && big[(64 << 20) - 1] == 7);
    drop(big);
    let mut words = HashMap::new();
    for w in "the quick brown fox jumps over the lazy dog the end".split(' ') {
        *words.entry(w).or_insert(0) += 1;
    }
    check("a HashMap", words["the"] == 3 && words.len() == 9);
    check("format!", format!("{:>5}|{:x}|{:.2}", "ab", 255, 1.0 / 3.0) == "   ab|ff|0.33");
    let s: String = std::iter::repeat("é").take(1000).collect();
    check("a String", s.chars().count() == 1000 && s.len() == 2000);

    let start = Instant::now();
    let mut spins = 0u64;
    while start.elapsed() < Duration::from_millis(20) {
        spins += 1;
    }
    check("Instant moves", spins > 0 && start.elapsed() >= Duration::from_millis(20));

    let r = std::panic::catch_unwind(|| 1);
    check("catch_unwind without a panic", r.ok() == Some(1));
    check("an OS error has a kind", std::io::Error::from_raw_os_error(-9).kind() == std::io::ErrorKind::TimedOut);

    threads(&mut check);

    println!("{} checks failed", failed);
    std::process::exit(failed);
}

fn threads(check: &mut impl FnMut(&str, bool)) {
    let cpus = thread::available_parallelism().map(|n| n.get()).unwrap_or(0);
    println!("{cpus} CPUs");
    check("available_parallelism", cpus >= 1);

    // Many threads adding up, under a Mutex and with atomics.
    let total = Arc::new(Mutex::new(0u64));
    let counter = Arc::new(AtomicU64::new(0));
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let (total, counter) = (total.clone(), counter.clone());
            thread::spawn(move || {
                for _ in 0..10_000 {
                    *total.lock().unwrap() += 1;
                    counter.fetch_add(1, Ordering::Relaxed);
                }
                i * 2
            })
        })
        .collect();
    let results: Vec<u64> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    check("threads return their results", results == (0..8).map(|i| i * 2).collect::<Vec<_>>());
    check("a Mutex under contention", *total.lock().unwrap() == 80_000);
    check("atomics across threads", counter.load(Ordering::Relaxed) == 80_000);

    // Each thread has its own thread-locals, initial values and all.
    thread_local! {
        static MINE: Cell<u64> = const { Cell::new(7) };
        static NAME: std::cell::RefCell<String> = std::cell::RefCell::new(String::from("unset"));
    }
    MINE.with(|m| m.set(1));
    let seen: Vec<(u64, String)> = (0..4)
        .map(|i| {
            thread::spawn(move || {
                let first = MINE.with(|m| m.get());
                MINE.with(|m| m.set(100 + i));
                NAME.with(|n| *n.borrow_mut() = format!("t{i}"));
                thread::yield_now();
                (first * 1000 + MINE.with(|m| m.get()), NAME.with(|n| n.borrow().clone()))
            })
        })
        .map(|h| h.join().unwrap())
        .collect();
    check("thread_local! starts fresh in each thread", seen.iter().enumerate().all(|(i, (v, n))| *v == 7000 + 100 + i as u64 && *n == format!("t{i}")));
    check("…and the main thread keeps its own", MINE.with(|m| m.get()) == 1);

    // Thread-local destructors run when a thread ends.
    static DROPPED: AtomicUsize = AtomicUsize::new(0);
    struct Noisy;
    impl Drop for Noisy {
        fn drop(&mut self) {
            DROPPED.fetch_add(1, Ordering::SeqCst);
        }
    }
    thread_local! { static NOISY: Noisy = const { Noisy }; }
    thread::spawn(|| NOISY.with(|_| ())).join().unwrap();
    check("thread-local destructors run", DROPPED.load(Ordering::SeqCst) == 1);

    // Channels, a Condvar, a Barrier, an RwLock, scoped threads.
    let (tx, rx) = mpsc::channel();
    for i in 0..4 {
        let tx = tx.clone();
        thread::spawn(move || {
            for j in 0..100 {
                tx.send(i * 100 + j).unwrap();
            }
        });
    }
    drop(tx);
    let mut got: Vec<u32> = rx.iter().collect();
    got.sort();
    check("mpsc from detached threads", got == (0..400).collect::<Vec<_>>());

    let pair = Arc::new((Mutex::new(false), Condvar::new()));
    let p2 = pair.clone();
    let waiter = thread::spawn(move || {
        let (lock, cv) = &*p2;
        let mut ready = lock.lock().unwrap();
        while !*ready {
            ready = cv.wait(ready).unwrap();
        }
        true
    });
    thread::sleep(Duration::from_millis(30));
    *pair.0.lock().unwrap() = true;
    pair.1.notify_all();
    check("a Condvar wakes its waiter", waiter.join().unwrap());

    let (lock, cv) = (Mutex::new(()), Condvar::new());
    let start = Instant::now();
    let (_guard, timeout) = cv.wait_timeout(lock.lock().unwrap(), Duration::from_millis(50)).unwrap();
    check("Condvar::wait_timeout times out", timeout.timed_out() && start.elapsed() >= Duration::from_millis(50));

    let barrier = Arc::new(Barrier::new(4));
    let leaders: usize = (0..4)
        .map(|_| {
            let b = barrier.clone();
            thread::spawn(move || b.wait().is_leader() as usize)
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|h| h.join().unwrap())
        .sum();
    check("a Barrier has one leader", leaders == 1);

    let table = RwLock::new(vec![1, 2, 3]);
    let sums: Vec<i32> = thread::scope(|s| {
        let readers: Vec<_> = (0..3).map(|_| s.spawn(|| table.read().unwrap().iter().sum::<i32>())).collect();
        readers.into_iter().map(|h| h.join().unwrap()).collect()
    });
    table.write().unwrap().push(4);
    check("scoped threads and an RwLock", sums == [6, 6, 6] && table.read().unwrap().len() == 4);

    let start = Instant::now();
    thread::sleep(Duration::from_millis(40));
    let slept = start.elapsed();
    check("thread::sleep sleeps", slept >= Duration::from_millis(40) && slept < Duration::from_millis(500));

    let parked = thread::spawn(|| {
        thread::park();
        5
    });
    thread::sleep(Duration::from_millis(10));
    parked.thread().unpark();
    check("park and unpark", parked.join().unwrap() == 5);

    // Many short threads: their stacks are given back, so this doesn't
    // run out of memory or threads (256 at once at most).
    for _ in 0..300 {
        thread::spawn(|| ()).join().unwrap();
    }
    for _ in 0..300 {
        drop(thread::spawn(|| ()));
    }
    check("hundreds of threads come and go", thread::spawn(|| 1).join().unwrap() == 1);

    // A named thread with a small stack.
    let named = thread::Builder::new().name("worker".into()).stack_size(64 << 10).spawn(|| thread::current().name().map(String::from)).unwrap();
    check("a named thread", named.join().unwrap().as_deref() == Some("worker"));
}
