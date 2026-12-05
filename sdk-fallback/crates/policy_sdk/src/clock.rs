//! The client's clock: the platform's monotonic clock, in nanoseconds,
//! as the platform's own APIs stamp in — the performance counter on
//! Windows, `CLOCK_MONOTONIC` on Linux, `mach_absolute_time` on macOS.
//! Every stamp a source gives is on it, everything inside the session
//! computes on it, and a wait is the difference to now. On the wire it is
//! `ClientNs`: the same clock, offset to the Unix epoch by one pair of
//! readings taken as the session connects ([`Offset`]), so the stamps
//! read as wall time in the records. Every stamp that goes out — frames,
//! audio, the realized states — crosses the offset on its way, and every
//! stamp that comes in (a step's anchor) crosses it back. The offset is a
//! constant, so the stamps keep the monotonic clock's pace: the server
//! schedules on it and feeds past actions back on it, so it must not step
//! or slew with the wall clock. The server never reads this clock; it
//! estimates its offset from the stamps.

use std::time::SystemTime;

use policy_proto::ClientNs;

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

/// The wire's offset: the Unix epoch's place on the client's clock, from
/// one pair of readings taken as the session connects and never
/// refreshed, so the wire keeps the clock's pace.
#[derive(Clone, Copy, Debug)]
pub struct Offset {
    /// Nanoseconds since the Unix epoch less the clock's reading, at the pairing.
    unix_minus_clock: i128,
}

impl Offset {
    /// The pair, taken now.
    pub fn new() -> Self {
        let clock = now_ns();
        let unix = ClientNs::from_system_time(SystemTime::now()).0;
        Self {
            unix_minus_clock: i128::from(unix) - i128::from(clock),
        }
    }

    /// A stamp as it goes on the wire.
    pub fn to_wire(&self, ns: i64) -> ClientNs {
        ClientNs((self.unix_minus_clock + i128::from(ns)).clamp(0, i128::from(u64::MAX)) as u64)
    }

    /// A wire stamp back on the client's clock.
    pub fn from_wire(&self, at: ClientNs) -> i64 {
        (i128::from(at.0) - self.unix_minus_clock).clamp(i128::from(i64::MIN), i128::from(i64::MAX))
            as i64
    }
}

impl Default for Offset {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wire_stamp_round_trips() {
        let offset = Offset::new();
        for ns in [0, 1, 1_000_000_000, now_ns()] {
            assert_eq!(offset.from_wire(offset.to_wire(ns)), ns);
        }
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
