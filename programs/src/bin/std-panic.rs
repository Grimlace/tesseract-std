//! Panics, for the kernel test `std_works`: the message must reach the log
//! and the program must end with the abort code (134).

fn main() {
    let numbers: Vec<u32> = Vec::new();
    let _ = numbers.iter().max().expect("no numbers to take the largest of");
}
