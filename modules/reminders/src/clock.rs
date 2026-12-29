//! What time it is. A test has a clock of its own.

use chrono::{DateTime, Duration, Local, LocalResult, NaiveDateTime, TimeZone, Utc};

/// All times are in milliseconds.
pub trait Clock: Send + Sync {
    /// Since 1970. It jumps when somebody sets the clock of the system.
    fn now(&self) -> i64;
    /// Since any moment. It never jumps, and goes on while the computer sleeps.
    fn ticks(&self) -> i64;
    /// What the clock on the wall shows at this time.
    fn local(&self, time: i64) -> NaiveDateTime;
    /// When the clock on the wall shows this.
    fn time(&self, local: NaiveDateTime) -> i64;
}

/// The clock of this computer.
pub struct System;

impl Clock for System {
    fn now(&self) -> i64 {
        Utc::now().timestamp_millis()
    }

    fn ticks(&self) -> i64 {
        ticks()
    }

    fn local(&self, time: i64) -> NaiveDateTime {
        DateTime::from_timestamp_millis(time)
            .unwrap_or_default()
            .with_timezone(&Local)
            .naive_local()
    }

    fn time(&self, local: NaiveDateTime) -> i64 {
        let find = |local| match Local.from_local_datetime(&local) {
            // An hour that comes twice in autumn counts the first time.
            LocalResult::Single(time) | LocalResult::Ambiguous(time, _) => Some(time),
            LocalResult::None => None,
        };
        // In spring an hour is left out, so what was meant for it comes right after.
        find(local)
            .or_else(|| find(local + Duration::hours(1)))
            .map_or_else(
                || local.and_utc().timestamp_millis(),
                |time| time.timestamp_millis(),
            )
    }
}

/// The clock of [`std::time::Instant`] stands still on a Mac that sleeps.
#[cfg(unix)]
fn ticks() -> i64 {
    #[cfg(target_vendor = "apple")]
    const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC_RAW;
    #[cfg(not(target_vendor = "apple"))]
    const CLOCK: libc::clockid_t = libc::CLOCK_BOOTTIME;
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // This clock always exists, and the pointer is valid.
    unsafe { libc::clock_gettime(CLOCK, &mut time) };
    time.tv_sec * 1000 + time.tv_nsec / 1_000_000
}

#[cfg(windows)]
fn ticks() -> i64 {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        safe fn GetTickCount64() -> u64;
    }
    GetTickCount64() as i64
}
