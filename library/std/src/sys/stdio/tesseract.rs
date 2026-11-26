//! Standard output and error go to the kernel log, one entry a line (the
//! log adds the program's name). Standard input is empty for now.

use crate::io::{self, BorrowedCursor};
use crate::sys::pal::syscall::call;
use tesseract_abi::Syscall;
use tesseract_abi::limits::MAX_LOG_WRITE;

pub struct Stdin;
pub struct Stdout;
pub struct Stderr;

impl Stdin {
    pub const fn new() -> Stdin {
        Stdin
    }
}

impl io::Read for Stdin {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Ok(0)
    }

    fn read_buf(&mut self, _cursor: BorrowedCursor<'_>) -> io::Result<()> {
        Ok(())
    }
}

fn log(text: &str) {
    // SAFETY: the kernel copies the text out.
    unsafe { call(Syscall::LogWrite, [text.as_ptr() as u64, text.len() as u64, 0, 0, 0, 0]) };
}

/// Write what of `buf` makes whole UTF-8 text (invalid bytes as U+FFFD);
/// an unfinished character at the end is left for the next write.
fn write(buf: &[u8]) -> io::Result<usize> {
    let buf = &buf[..buf.len().min(MAX_LOG_WRITE)];
    match crate::str::from_utf8(buf) {
        Ok(text) => {
            log(text);
            Ok(buf.len())
        }
        Err(e) => {
            let valid = e.valid_up_to();
            // SAFETY: `from_utf8` checked these bytes.
            let text = unsafe { crate::str::from_utf8_unchecked(&buf[..valid]) };
            match e.error_len() {
                // Cut off at the end: the rest comes with the next write,
                // unless nothing came before it.
                None if valid > 0 => {
                    log(text);
                    Ok(valid)
                }
                None => {
                    log("\u{FFFD}");
                    Ok(buf.len())
                }
                Some(bad) => {
                    if valid > 0 {
                        log(text);
                    }
                    log("\u{FFFD}");
                    Ok(valid + bad)
                }
            }
        }
    }
}

impl Stdout {
    pub const fn new() -> Stdout {
        Stdout
    }
}

impl io::Write for Stdout {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Stderr {
    pub const fn new() -> Stderr {
        Stderr
    }
}

impl io::Write for Stderr {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub const STDIN_BUF_SIZE: usize = crate::sys::io::DEFAULT_BUF_SIZE;

pub fn is_ebadf(_err: &io::Error) -> bool {
    false
}

pub fn panic_output() -> Option<impl io::Write> {
    Some(Stderr::new())
}
