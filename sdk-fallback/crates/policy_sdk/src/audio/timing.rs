//! The audio timeline's clock: the sample count fitted against the raw
//! stamps the backend gives its buffers (the device's, in nanoseconds on
//! the capture clock), and each buffer's stamp taken from the fit.
//!
//! The device's timestamps jitter by milliseconds and its crystal runs its
//! own rate, so neither they nor the sample count at the nominal rate stamp
//! well alone. The line's slope is the device's rate, its value a frame's
//! position with the jitter averaged out. A [`Clock`] covers one contiguous
//! segment: frames abut at the fitted rate, slewed toward the line. The
//! timeline decides when a segment ends and starts the next clock.

use std::collections::VecDeque;
use std::time::Duration;

/// `y = intercept + slope · x`.
#[derive(Clone, Copy)]
struct Line {
    intercept: f64,
    slope: f64,
}

impl Line {
    fn at(&self, x: f64) -> f64 {
        self.intercept + self.slope * x
    }
}

/// The clock of one contiguous segment of frames.
pub struct Clock {
    nominal_slope: f64,
    min_span_samples: u64,
    /// Over (samples before the frame, its timestamp).
    regression: Regression,
    samples: u64,
    /// Where the next sample falls.
    next: i64,
}

impl Clock {
    /// The slope's statistical error falls as `T^-1.5` (±3 ms jitter at
    /// 100 frames/s: ~20 ppm at 10 s, ~1 ppm at 60 s); the crystal wanders
    /// ~1 ppm/°C, under a ppm per minute. The two cross at a minute.
    const WINDOW: Duration = Duration::from_secs(60);
    /// A slope over less is mostly jitter.
    const MIN_SPAN: Duration = Duration::from_secs(2);
    /// A skew beyond this is no crystal's.
    const MAX_SKEW: f64 = 0.005;
    /// Of a frame's length; inaudible, closes 5 ms per second.
    const SLEW_FRACTION: f64 = 0.005;

    /// `anchor` is where the first frame starts.
    pub fn new(rate: u32, anchor: i64) -> Self {
        let rate = f64::from(rate);
        Self {
            nominal_slope: 1e9 / rate,
            min_span_samples: (Self::MIN_SPAN.as_secs_f64() * rate).round() as u64,
            regression: Regression::new((Self::WINDOW.as_secs_f64() * rate).round() as u64),
            samples: 0,
            next: anchor,
        }
    }

    /// Where the next frame starts.
    pub fn now(&self) -> i64 {
        self.next
    }

    /// Where the device should timestamp the next frame: the line's
    /// prediction once there is one, free of the slew still correcting an
    /// anchor's error; `now()` before.
    pub fn expected(&self) -> i64 {
        match self.stable_fit() {
            Some(line) => line.at(self.samples as f64).round() as i64,
            None => self.next,
        }
    }

    /// Past a frame of `samples`, with `captured_at`, the device's timestamp
    /// for its first sample, when it gave a valid one. `Err`, a skew no
    /// crystal has, is final: the frame is not stamped, the clock is to be
    /// replaced.
    pub fn advance(&mut self, samples: u32, captured_at: Option<i64>) -> Result<(), f64> {
        if let Some(captured_at) = captured_at {
            self.regression.push(self.samples, captured_at);
        }
        // At the line's rate, slewed toward it, once there is one; nominal
        // until then.
        let (mut slope, mut target) = (self.nominal_slope, None);
        if let Some(line) = self.stable_fit() {
            let skew = self.skew(line.slope);
            if skew.abs() > Self::MAX_SKEW {
                return Err(skew);
            }
            slope = line.slope;
            target = Some(line.at(self.samples as f64).round() as i64);
        }
        let mut length = f64::from(samples) * slope;
        // Slew: stretch or squeeze the frame by at most a fraction toward
        // where the line puts the next sample, so the timeline follows the
        // fit without ever stepping.
        if let Some(target) = target {
            let most = length * Self::SLEW_FRACTION;
            length += ((target - self.next) as f64).clamp(-most, most);
        }
        self.samples += u64::from(samples);
        self.next += length.round() as i64;
        Ok(())
    }

    /// The device's rate off nominal; positive: fast. `None` until the
    /// points span enough to estimate it.
    pub fn skew_ppm(&self) -> Option<f64> {
        let Line { slope, .. } = self.stable_fit()?;
        Some(self.skew(slope) * 1e6)
    }

    /// The regression's line once its points span enough to estimate the
    /// skew.
    fn stable_fit(&self) -> Option<Line> {
        if self.regression.span() < self.min_span_samples {
            return None;
        }
        self.regression.fit()
    }

    /// The device's rate off nominal, as a fraction; positive: fast.
    fn skew(&self, slope: f64) -> f64 {
        self.nominal_slope / slope - 1.0
    }
}

/// Least squares over the points of the last `window` in `x`, from running
/// sums kept exactly.
struct Regression {
    window: u64,
    points: VecDeque<(u64, i64)>,
    sum_x: i128,
    sum_y: i128,
    sum_xx: i128,
    sum_xy: i128,
}

impl Regression {
    fn new(window: u64) -> Self {
        Self {
            window,
            points: VecDeque::new(),
            sum_x: 0,
            sum_y: 0,
            sum_xx: 0,
            sum_xy: 0,
        }
    }

    fn push(&mut self, x: u64, y: i64) {
        self.points.push_back((x, y));
        self.add((x, y), 1);
        while self
            .points
            .front()
            .is_some_and(|&(oldest, _)| oldest + self.window < x)
        {
            let point = self.points.pop_front().unwrap();
            self.add(point, -1);
        }
    }

    fn add(&mut self, (x, y): (u64, i64), sign: i128) {
        let (x, y) = (x as i128, y as i128);
        self.sum_x += sign * x;
        self.sum_y += sign * y;
        self.sum_xx += sign * x * x;
        self.sum_xy += sign * x * y;
    }

    /// From the oldest point to the newest, in `x`.
    fn span(&self) -> u64 {
        match (self.points.front(), self.points.back()) {
            (Some(&(first, _)), Some(&(last, _))) => last - first,
            _ => 0,
        }
    }

    /// `None` with fewer than two points.
    fn fit(&self) -> Option<Line> {
        let n = self.points.len() as i128;
        let den = n * self.sum_xx - self.sum_x * self.sum_x;
        if den == 0 {
            return None;
        }
        let slope = (n * self.sum_xy - self.sum_x * self.sum_y) as f64 / den as f64;
        // Means first: a timestamp's magnitude (QPC since boot) would cost
        // the sum its nanoseconds in f64.
        let intercept = (self.sum_y / n) as f64 - slope * (self.sum_x as f64 / n as f64);
        Some(Line { intercept, slope })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 32_000;
    const FRAMES: u32 = 320; // 10 ms

    /// A device delivering `FRAMES` samples per frame at `RATE × (1 + ppm)`,
    /// captured_at the reference clock with uniform jitter of ±`jitter_secs`.
    struct Device {
        ppm: f64,
        jitter_secs: f64,
        seed: u64,
        samples: u64,
    }

    impl Device {
        fn new(ppm: f64, jitter_secs: f64) -> Self {
            Self {
                ppm,
                jitter_secs,
                seed: 0x9E37_79B9_7F4A_7C15,
                samples: 0,
            }
        }

        fn true_rate(&self) -> f64 {
            f64::from(RATE) * (1.0 + self.ppm * 1e-6)
        }

        /// The exact time sample `samples` was captured, in seconds.
        fn true_time(&self, samples: u64) -> f64 {
            samples as f64 / self.true_rate()
        }

        fn uniform(&mut self) -> f64 {
            self.seed = self
                .seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.seed >> 11) as f64 / (1u64 << 53) as f64
        }

        /// The next frame's timestamp, and the exact time of its first sample.
        fn next(&mut self) -> (i64, f64) {
            let exact = self.true_time(self.samples);
            let jitter = (self.uniform() * 2.0 - 1.0) * self.jitter_secs;
            self.samples += u64::from(FRAMES);
            (((exact + jitter) * 1e9).round() as i64, exact)
        }

        /// A clock anchored on the next frame, which it has advanced past.
        fn clock(&mut self) -> Clock {
            let (captured_at, _) = self.next();
            let mut c = Clock::new(RATE, captured_at);
            c.advance(FRAMES, Some(captured_at)).unwrap();
            c
        }
    }

    /// Advance past one frame: its start and its end.
    fn stamp(c: &mut Clock, captured_at: Option<i64>) -> (i64, i64) {
        let start = c.now();
        c.advance(FRAMES, captured_at).unwrap();
        (start, c.now())
    }

    fn secs(ns: i64) -> f64 {
        ns as f64 / 1e9
    }

    #[test]
    fn a_line_is_fitted_exactly() {
        let mut c = Clock::new(RATE, 0);
        for k in 0..400u64 {
            c.regression
                .push(k * 320, (k as f64 * 10_000_000.0 * 1.0001).round() as i64);
        }
        let line = c.regression.fit().unwrap();
        assert!((line.slope - 10_000_000.0 * 1.0001 / 320.0).abs() < 1e-4);
        assert!((line.at(320_000.0) - 1000.0 * 10_000_000.0 * 1.0001).abs() < 100.0);
        assert!((c.skew_ppm().unwrap() + 100.0).abs() < 0.1); // slower than nominal
    }

    #[test]
    fn too_short_a_span_is_no_estimate() {
        let mut c = Clock::new(RATE, 0);
        for k in 0..10u64 {
            c.regression.push(k * 320, k as i64 * 10_000_000);
        }
        assert!(c.skew_ppm().is_none());
        let mut c = Clock::new(RATE, 0);
        for k in 0..100u64 {
            c.regression.push(k * 32, k as i64 * 1_000_000); // 100 ms of samples
        }
        assert!(c.skew_ppm().is_none());
    }

    #[test]
    fn a_slope_no_crystal_has_is_a_final_error() {
        let mut device = Device::new(0.0, 0.0);
        let mut c = device.clock();
        for _ in 0..1000 {
            let (captured_at, _) = device.next();
            stamp(&mut c, Some(captured_at));
        }
        assert!(c.skew_ppm().is_some());
        // A timestamp ten seconds ahead: no crystal does that.
        let (captured_at, _) = device.next();
        let off = c
            .advance(FRAMES, Some(captured_at + 10_000_000_000))
            .unwrap_err();
        assert!(off.abs() > Clock::MAX_SKEW, "{off}");
    }

    #[test]
    fn the_window_forgets_the_past() {
        let mut c = Clock::new(RATE, 0);
        c.regression = Regression::new(10 * u64::from(RATE));
        for k in 0..2000u64 {
            c.regression.push(k * 320, k as i64 * 10_000_000);
        }
        assert!(c.skew_ppm().unwrap().abs() < 0.01);
        // The device speeds up by 200 ppm; once the window holds only the new
        // rate, the fit says so.
        let last = 2000 * 320;
        let base = 2000i64 * 10_000_000;
        for k in 0..2000u64 {
            c.regression.push(
                last + k * 320,
                base + (k as f64 * 10_000_000.0 / 1.0002).round() as i64,
            );
        }
        assert!((c.skew_ppm().unwrap() - 200.0).abs() < 1.0);
        assert!(c.regression.points.len() <= 1001);
    }

    #[test]
    fn a_drifting_jittery_device_is_stamped_smoothly_and_on_time() {
        let mut device = Device::new(80.0, 0.003);
        let mut c = device.clock();
        let mut prev_end = c.now();
        let mut worst_after_settling = 0.0f64;
        for k in 0..30_000u64 {
            let (captured_at, exact) = device.next();
            let (start, end) = stamp(&mut c, Some(captured_at));
            assert_eq!(start, prev_end, "frame {k}: frames abut exactly");
            prev_end = end;
            let exact_end = exact + f64::from(FRAMES) / device.true_rate();
            let error = (secs(end) - exact_end).abs();
            if k > 3_000 {
                worst_after_settling = worst_after_settling.max(error);
            }
        }
        assert!(
            worst_after_settling < 0.002,
            "stamps drift: {worst_after_settling:.4}s off"
        );
        let ppm = c.skew_ppm().unwrap();
        assert!((ppm - 80.0).abs() < 10.0, "measured {ppm:.1} ppm");
    }

    #[test]
    fn without_the_fit_the_nominal_rate_would_drift_off() {
        // What the fit is for: at the nominal rate a device 80 ppm fast
        // falls 24 ms behind in five minutes.
        let device = Device::new(80.0, 0.0);
        let samples = 30_000 * u64::from(FRAMES);
        let nominal = samples as f64 / f64::from(RATE);
        assert!((nominal - device.true_time(samples)) > 0.02);
    }

    #[test]
    fn an_anchors_error_is_slewed_away_not_stepped() {
        let mut device = Device::new(0.0, 0.0);
        // The anchor is one sample of the jitter: 5 ms late. Until there is
        // a line the error stays; then it is slewed out, never stepped.
        let (captured_at, _) = device.next();
        let mut c = Clock::new(RATE, captured_at + 5_000_000);
        c.advance(FRAMES, Some(captured_at)).unwrap();
        let mut end = c.now();
        let mut errors = Vec::new();
        for _ in 0..400u64 {
            let (captured_at, exact) = device.next();
            let (start, next_end) = stamp(&mut c, Some(captured_at));
            assert_eq!(start, end, "the timeline never steps");
            end = next_end;
            errors.push(secs(start) - exact);
        }
        assert!(
            errors[199] > 0.0049,
            "still the anchor's error at 2 s: {:.4}",
            errors[199]
        );
        assert!(
            errors[399].abs() < 0.0005,
            "not converged 2 s later: {:.4}",
            errors[399]
        );
        assert!(
            errors.iter().all(|e| *e <= errors[0] + 1e-6),
            "never further off than the first stamp"
        );
    }

    #[test]
    fn expected_is_the_lines_prediction_not_the_slewing_timeline() {
        let mut device = Device::new(0.0, 0.0);
        let (captured_at, _) = device.next();
        let mut c = Clock::new(RATE, captured_at + 5_000_000);
        c.advance(FRAMES, Some(captured_at)).unwrap();
        for _ in 0..200 {
            let (captured_at, _) = device.next();
            stamp(&mut c, Some(captured_at));
        }
        // Two seconds in: the timeline still carries the anchor's 5 ms, the
        // line's prediction does not.
        let (_, exact) = device.next();
        assert!((secs(c.now()) - exact) > 0.0045);
        assert!((secs(c.expected()) - exact).abs() < 0.0001);
    }

    #[test]
    fn a_new_clock_learns_the_rate_before_drift_shows() {
        // Two seconds at the nominal rate are 240 µs of error at 120 ppm,
        // slewed away as the readings come; from then on the fitted rate.
        let mut device = Device::new(120.0, 0.0);
        let mut c = device.clock();
        let mut worst = 0.0f64;
        for _ in 0..1000 {
            let (captured_at, exact) = device.next();
            let (start, _) = stamp(&mut c, Some(captured_at));
            worst = worst.max((secs(start) - exact).abs());
        }
        assert!(worst < 0.0005, "worst {worst:.6}s");
        let (captured_at, exact) = device.next();
        assert!((secs(stamp(&mut c, Some(captured_at)).0) - exact).abs() < 1e-5);
    }

    #[test]
    fn a_long_run_without_timestamps_keeps_the_line_until_the_next_one() {
        let mut device = Device::new(80.0, 0.003);
        let mut c = device.clock();
        for _ in 0..1000 {
            let (captured_at, _) = device.next();
            stamp(&mut c, Some(captured_at));
        }
        // Seventy seconds with no timestamp: the line stands, the stamps
        // ride it.
        for _ in 0..7000 {
            device.next();
            stamp(&mut c, None);
        }
        assert!(c.skew_ppm().is_some());
        // The next timestamp empties the window behind it: no line until
        // the new points span enough.
        let (captured_at, _) = device.next();
        stamp(&mut c, Some(captured_at));
        assert_eq!(c.regression.points.len(), 1);
        assert!(c.skew_ppm().is_none());
        for _ in 0..300 {
            let (captured_at, _) = device.next();
            stamp(&mut c, Some(captured_at));
        }
        assert!(c.skew_ppm().is_some());
    }

    #[test]
    fn frames_without_a_reading_ride_the_fitted_rate() {
        let mut device = Device::new(80.0, 0.0);
        let mut c = device.clock();
        for _ in 0..1000 {
            let (captured_at, _) = device.next();
            stamp(&mut c, Some(captured_at));
        }
        let mut end = c.now();
        for _ in 0..1000 {
            let (_, exact) = device.next();
            let (start, next_end) = stamp(&mut c, None);
            assert_eq!(start, end);
            end = next_end;
            let exact_end = exact + f64::from(FRAMES) / device.true_rate();
            assert!((secs(next_end) - exact_end).abs() < 0.001);
        }
    }
}
