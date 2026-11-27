//! The arguments from the program's info block (`pal::tesseract::info`).

pub use super::common::Args;
use crate::ffi::OsString;

pub fn args() -> Args {
    Args::new(crate::sys::info::get().args.iter().map(OsString::from).collect())
}
