//! The client's clock: the platform's monotonic clock, in nanoseconds,
//! as the platform's own APIs stamp in — the performance counter on
//! Windows, `CLOCK_MONOTONIC` on Linux, `mach_absolute_time` on macOS.
//! Every stamp a source gives is on it. The wire wants its stamps as
//! wall time ([`policy_proto::ns_since_epoch`]), so the records read as
//! such: the session's clock ([`SessionClock`]) is this one offset to
//! the Unix epoch by one pair of readings taken as the session starts.
//! The session puts a source's stamp on it as it takes it, and from
//! there reads time only on it ([`SessionClock::now`]): the ticks and
//! the waits, the steps' instants, every instant it reports. Nothing
//! that comes in is mapped. The offset is a constant, so the stamps keep
//! the monotonic clock's pace: the server
//! schedules on it and feeds past actions back on it, so it must not
//! step or slew with the wall clock.
//! The server never reads this clock; it estimates its offset from the
//! stamps. The transport ([`crate::transport`]) carries stamps as given: a
//! host driving it itself says what its stamps are on.

use std::time::SystemTime;

use policy_proto::ns_since_epoch;

/// Now, on the client's clock.
pub fn now_ns() -> i64 {
    #[cfg(windows)]
    {
        let mut ticks = 0;
        unsafe { windows::QueryPerformanceCounter(&mut ticks) };
        windows::counter_ns(ticks)
    }
    #[cfg(target_os = "linux")]
    {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        ts.tv_sec
            .saturating_mul(1_000_000_000)
            .saturating_add(ts.tv_nsec)
    }
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn mach_absolute_time() -> u64;
        }
        macos::host_ns(unsafe { mach_absolute_time() })
    }
}

/// A reading of the platform's clock in its own unit — performance-counter
/// ticks on Windows, `mach_absolute_time` ticks on macOS, nanoseconds on
/// Linux — as nanoseconds on the client's clock: what a host that holds
/// such a reading (a present's, a sample's) stamps with.
pub fn ns_of(reading: i64) -> i64 {
    #[cfg(windows)]
    {
        windows::counter_ns(reading)
    }
    #[cfg(target_os = "linux")]
    {
        reading
    }
    #[cfg(target_os = "macos")]
    {
        macos::host_ns(reading as u64)
    }
}

#[cfg(windows)]
mod windows {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub(super) fn QueryPerformanceCounter(count: *mut i64) -> i32;
        fn QueryPerformanceFrequency(frequency: *mut i64) -> i32;
    }

    /// `ticks` of the performance counter, in nanoseconds. The frequency
    /// is a constant the system keeps in a shared page: read each time,
    /// nothing to initialize.
    pub(super) fn counter_ns(ticks: i64) -> i64 {
        let mut frequency = 0i64;
        // Neither call fails on Windows XP or later.
        unsafe { QueryPerformanceFrequency(&mut frequency) };
        (ticks as i128 * 1_000_000_000 / frequency.max(1) as i128)
            .clamp(i64::MIN as i128, i64::MAX as i128) as i64
    }
}

#[cfg(target_os = "macos")]
mod macos {
    #[repr(C)]
    struct TimebaseInfo {
        numer: u32,
        denom: u32,
    }
    unsafe extern "C" {
        fn mach_timebase_info(info: *mut TimebaseInfo) -> i32;
    }

    /// `ticks` of `mach_absolute_time`, in nanoseconds. The timebase is a
    /// constant libsystem keeps at hand (a couple of nanoseconds to read):
    /// read each time, nothing to initialize.
    pub(super) fn host_ns(ticks: u64) -> i64 {
        let mut info = TimebaseInfo { numer: 0, denom: 0 };
        unsafe { mach_timebase_info(&mut info) };
        (ticks as i128 * info.numer.max(1) as i128 / info.denom.max(1) as i128)
            .clamp(i64::MIN as i128, i64::MAX as i128) as i64
    }
}

/// The session's clock: the client's clock at the wire's origin, the
/// Unix epoch, from one pair of readings taken as the session starts and
/// never refreshed, so it keeps the client's clock's pace. A source's
/// stamp comes onto it as the session takes it ([`Self::of`]), and the
/// session reads time with [`Self::now`].
#[derive(Clone, Copy, Debug)]
pub struct SessionClock {
    /// Nanoseconds since the Unix epoch less the clock's reading, at the pairing.
    unix_minus_clock: i64,
}

impl SessionClock {
    /// The pair, taken now.
    pub fn new() -> Self {
        let clock = now_ns();
        let unix = ns_since_epoch(SystemTime::now());
        Self {
            unix_minus_clock: unix - clock,
        }
    }

    /// A stamp on the client's clock, on the session's.
    pub fn of(&self, ns: i64) -> i64 {
        ns.saturating_add(self.unix_minus_clock)
    }

    /// Now, on the session's clock.
    pub fn now(&self) -> i64 {
        self.of(now_ns())
    }
}

impl Default for SessionClock {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_session_clock_reads_as_wall_time() {
        let clock = SessionClock::new();
        let wall = ns_since_epoch(SystemTime::now());
        assert!((clock.now() - wall).abs() < 50_000_000);
        let ns = now_ns();
        assert_eq!(clock.of(ns) - ns, clock.of(0));
    }

    #[test]
    fn the_clock_runs_at_the_wall_clocks_pace() {
        let (clock, wall) = (now_ns(), std::time::Instant::now());
        std::thread::sleep(std::time::Duration::from_millis(20));
        let ran = now_ns() - clock;
        let elapsed = wall.elapsed().as_nanos() as i64;
        assert!((ran - elapsed).abs() < 5_000_000, "{ran} vs {elapsed}");
    }

    #[test]
    fn a_reading_of_now_is_now() {
        #[cfg(windows)]
        let reading = {
            let mut ticks = 0;
            unsafe { windows::QueryPerformanceCounter(&mut ticks) };
            ticks
        };
        #[cfg(target_os = "linux")]
        let reading = now_ns();
        #[cfg(target_os = "macos")]
        let reading = {
            unsafe extern "C" {
                fn mach_absolute_time() -> u64;
            }
            unsafe { mach_absolute_time() as i64 }
        };
        assert!((now_ns() - ns_of(reading)).abs() < 1_000_000);
    }
}
