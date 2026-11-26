//! OS errors are syscall statuses (negative `tesseract_abi::Status`
//! values). There's no `errno`: every call returns its own status.

use crate::io;
use tesseract_abi::Status;

pub fn errno() -> io::RawOsError {
    0
}

pub fn is_interrupted(_code: io::RawOsError) -> bool {
    // No signals.
    false
}

pub fn decode_error_kind(code: io::RawOsError) -> io::ErrorKind {
    use io::ErrorKind::*;
    match Status::from_raw(code as i64) {
        Some(Status::BadHandle | Status::InvalidArgs) => InvalidInput,
        Some(Status::AccessDenied) => PermissionDenied,
        Some(Status::ShouldWait) => WouldBlock,
        Some(Status::PeerClosed | Status::Lost) => BrokenPipe,
        Some(Status::NoMemory) => OutOfMemory,
        Some(Status::LimitExceeded) => QuotaExceeded,
        Some(Status::OutOfRange) => InvalidInput,
        Some(Status::TimedOut) => TimedOut,
        Some(Status::NotSupported) => Unsupported,
        Some(Status::Busy) => ResourceBusy,
        _ => Uncategorized,
    }
}

pub fn error_string(code: io::RawOsError) -> String {
    match Status::from_raw(code as i64) {
        Some(status) => format!("{status:?}"),
        None => format!("unknown status {code}"),
    }
}
