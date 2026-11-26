//! std on Tesseract, checked from the inside: what works so far. Exits
//! with the number of failed checks (the kernel test `std_works` runs it).

use std::collections::HashMap;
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

    println!("{} checks failed", failed);
    std::process::exit(failed);
}
