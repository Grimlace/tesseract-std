//! `Instant` is the kernel's clock (nanoseconds since boot). `SystemTime`
//! is the wall clock from the `clock` service (`os:clock/clock.wall`):
//! asked once, then carried forward by the kernel's clock, and asked again
//! every minute (to follow its corrections, network time). Without a clock
//! service, it counts from boot as if boot were the epoch.

use crate::sync::Mutex;
use crate::sys::pal::syscall::call;
use crate::sys::services::Service;
use crate::time::Duration;
use tesseract_abi::Syscall;

static CLOCK: Service = Service::new("clock");

/// The wall clock's reading and when it was taken (since boot); or when
/// asking failed.
enum Base {
    Unknown,
    At { unix: Duration, boot: Duration },
    Failed { boot: Duration },
}

static BASE: Mutex<Base> = Mutex::new(Base::Unknown);

/// How long a reading (or a failure) is trusted.
const REFRESH: Duration = Duration::from_secs(60);

fn ask_clock() -> Option<Duration> {
    let reply = CLOCK.call(1, |_| {}).ok()?;
    reply
        .reader()
        .record(|r| {
            let seconds = r.u64()? as i64;
            let nanos = r.u32()?;
            Ok(u64::try_from(seconds).ok().map(|s| Duration::new(s, nanos)))
        })
        .ok()
        .flatten()
}

/// Unix time now, by the clock service.
fn wall() -> Option<Duration> {
    let now = since_boot();
    let mut base = BASE.lock().unwrap_or_else(|e| e.into_inner());
    let fresh = match *base {
        Base::At { boot, .. } | Base::Failed { boot } => now.saturating_sub(boot) < REFRESH,
        Base::Unknown => false,
    };
    if !fresh {
        let before = since_boot();
        *base = match ask_clock() {
            // Half the round trip each way.
            Some(unix) => Base::At { unix, boot: before + (since_boot() - before) / 2 },
            None => match *base {
                // Keep a reading that has only aged.
                Base::At { unix, boot } => Base::At { unix, boot },
                _ => Base::Failed { boot: now },
            },
        };
    }
    match *base {
        Base::At { unix, boot } => Some(unix + now.saturating_sub(boot)),
        _ => None,
    }
}

#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub struct Instant(Duration);

#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub struct SystemTime(Duration);

pub const UNIX_EPOCH: SystemTime = SystemTime(Duration::from_secs(0));

fn since_boot() -> Duration {
    // SAFETY: no arguments.
    Duration::from_nanos(unsafe { call(Syscall::ClockRead, [0; 6]) } as u64)
}

impl Instant {
    pub fn now() -> Instant {
        Instant(since_boot())
    }

    pub fn checked_sub_instant(&self, other: &Instant) -> Option<Duration> {
        self.0.checked_sub(other.0)
    }

    pub fn checked_add_duration(&self, other: &Duration) -> Option<Instant> {
        Some(Instant(self.0.checked_add(*other)?))
    }

    pub fn checked_sub_duration(&self, other: &Duration) -> Option<Instant> {
        Some(Instant(self.0.checked_sub(*other)?))
    }
}

impl SystemTime {
    pub const MAX: SystemTime = SystemTime(Duration::MAX);

    pub const MIN: SystemTime = SystemTime(Duration::ZERO);

    pub fn now() -> SystemTime {
        SystemTime(wall().unwrap_or_else(since_boot))
    }

    /// A Unix time (since 1970).
    pub(crate) fn from_unix(d: Duration) -> SystemTime {
        SystemTime(d)
    }

    pub fn sub_time(&self, other: &SystemTime) -> Result<Duration, Duration> {
        self.0.checked_sub(other.0).ok_or_else(|| other.0 - self.0)
    }

    pub fn checked_add_duration(&self, other: &Duration) -> Option<SystemTime> {
        Some(SystemTime(self.0.checked_add(*other)?))
    }

    pub fn checked_sub_duration(&self, other: &Duration) -> Option<SystemTime> {
        Some(SystemTime(self.0.checked_sub(*other)?))
    }
}
