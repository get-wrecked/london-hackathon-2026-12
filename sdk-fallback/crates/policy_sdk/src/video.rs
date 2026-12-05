//! The video plane's producer: a [`VideoTask`] samples a [`VideoSource`]
//! at the ticks of a grid a period apart, numbers and stamps each capture
//! by its tick, encodes it in the stream's codec and
//! sends it to the session's sink, the encode and send on the runtime
//! so the next tick is never late for them; the lead the decisions' word
//! asks ([`crate::lead`]) reaches the loop on a watch, read before each
//! wait, and it moves its ticks by it. One loop per video stream, on a
//! thread of its own, the session's from the bind to the close.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use policy_proto::Codec;
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::lead::Ticks;
use crate::packet::{Payload, StreamSink};
use crate::{PumpStats, SendError};

mod failures;
mod pacing;
mod source;
use failures::CaptureFailures;
use pacing::Pacer;
pub use source::{GrabError, LatestFrame, VideoFormat, VideoFrame, VideoSource};

/// The video task's measurements of one capture attempt, in signed
/// milliseconds where they are spans from the tick.
#[derive(Debug, Clone, Copy, Default)]
pub struct CaptureReport {
    /// The tick's number: a tick that yielded no frame leaves a gap, and
    /// the frame goes out under it.
    pub tick: u64,
    /// The tick, on the capture clock (`crate::clock::now_ns`): the
    /// stamp the frame goes out with.
    pub tick_ns: i64,
    /// How long the read took.
    pub elapsed: Duration,
    /// The tick to the end of the wait for it.
    pub wake_ms: f64,
    /// The tick to the start of the read.
    pub acquired_ms: f64,
    /// With a frame, its age at the tick: the tick less the frame's
    /// `at_ns` (negative: presented after the tick, within the read).
    pub age_ms: f64,
    /// With a frame, the ticks since the last one that yielded none: the
    /// gap to its index. Zero for an attempt that yielded none.
    pub missed_ticks: u64,
}

/// The video task's measurement points, for callers that record them.
pub trait CaptureHooks: Send + Sync {
    /// One capture attempt finished, yielding `frame` (`None` when the
    /// source had nothing: a lost device, a resolution change).
    fn on_capture(&self, _frame: Option<&VideoFrame>, _report: &CaptureReport) {}
    /// The lead policy moved the ticks: they lead by `lead_ns`.
    fn on_lead(&self, _lead_ns: i64) {}
}

/// A client that measures nothing.
impl CaptureHooks for () {}

/// The H.264 quantiser (0–51) frames go out at unless the task is told
/// otherwise; six steps halve the bytes. 26 is some 16 KB a frame at
/// 512×288.
pub const DEFAULT_H264_QP: u8 = 26;

/// What a video task has done so far, read from outside it.
#[derive(Clone)]
pub struct VideoStats(Arc<Mutex<PumpStats>>);

impl VideoStats {
    pub fn snapshot(&self) -> PumpStats {
        *self.0.lock().unwrap()
    }

    pub(crate) fn new() -> Self {
        Self(Arc::new(Mutex::new(PumpStats::default())))
    }

    /// Count one send's outcome; a [`SendError::Broken`] is the caller's.
    pub(crate) fn record(&self, outcome: Result<usize, SendError>) -> Result<(), SendError> {
        self.0.lock().unwrap().record(outcome)
    }
}

/// One video stream's work: sample the source at the ticks of a grid a
/// period apart, number and stamp each capture by its tick, encode it in
/// the stream's codec and send it to the sink; move the ticks by the lead
/// the decisions' word asks. Each encode and send runs as a task of its
/// own on the runtime, at most a deadline's worth in flight, so a slow
/// encode or a stalled send costs that frame, never the next tick. Failed
/// grabs are retried within a budget; a spent budget, or a fatal source,
/// ends the loop.
pub struct VideoTask {
    source: Box<dyn VideoSource>,
    /// The stream's: a frame in any other is a failed grab.
    format: VideoFormat,
    period: Duration,
    codec: Codec,
    sink: Arc<dyn StreamSink>,
    pacer: Pacer,
    failures: CaptureFailures,
    /// Ticks missed since the last frame, across failed attempts.
    missed: u64,
    hooks: Arc<dyn CaptureHooks>,
    /// The lead to tick with, as the lead loop moves it.
    lead: watch::Receiver<i64>,
    /// Where the ticks taken and the frames sent are recorded, for judging
    /// the decisions.
    ticks: Ticks,
    /// The quantiser frames are encoded at when the codec is H.264.
    h264_qp: u8,
    stats: VideoStats,
}

impl VideoTask {
    /// A task sampling `source` every `period`, its frames in `format`,
    /// sending them in `codec` through `sink`, its ticks led by `lead` as
    /// it moves and recorded through `ticks`.
    pub fn new(
        source: Box<dyn VideoSource>,
        format: VideoFormat,
        period: Duration,
        codec: Codec,
        sink: Arc<dyn StreamSink>,
        lead: watch::Receiver<i64>,
        ticks: Ticks,
    ) -> Self {
        log::info!("Capture period: {period:?}");
        let mut pacer = Pacer::new(period);
        pacer.set_lead(*lead.borrow());
        Self {
            source,
            format,
            period,
            codec,
            sink,
            pacer,
            failures: CaptureFailures::new(CaptureFailures::LIMIT),
            missed: 0,
            hooks: Arc::new(()),
            lead,
            ticks,
            h264_qp: DEFAULT_H264_QP,
            stats: VideoStats(Arc::new(Mutex::new(PumpStats::default()))),
        }
    }

    pub fn with_hooks(mut self, hooks: Arc<dyn CaptureHooks>) -> Self {
        self.hooks = hooks;
        self
    }

    /// Encode at quantiser `qp` (0–51) when the codec is H.264.
    pub fn with_h264_qp(mut self, qp: u8) -> Self {
        self.h264_qp = qp.min(51);
        self
    }

    pub fn stats(&self) -> VideoStats {
        self.stats.clone()
    }

    /// Failed grabs end the loop once they span `limit`.
    #[cfg(test)]
    fn with_failure_limit(mut self, limit: Duration) -> Self {
        self.failures = CaptureFailures::new(limit);
        self
    }

    /// Sample, encode and send — each frame to be delivered within
    /// `deadline` ([`crate::SEND_FRAME_TIMEOUT`] for a client streaming its
    /// display), the encodes and sends as tasks on `runtime` — until
    /// `cancel` fires (`Ok`), seen at the next tick; a send that finds the
    /// connection gone cancels it itself. Blocks: the caller's thread is
    /// the loop's.
    /// `Err` is the source: gone, or failed for longer than the budget. The
    /// owner must reopen its capture before binding it to a new session;
    /// redialling alone cannot recover it.
    pub fn run(
        mut self,
        cancel: CancellationToken,
        deadline: Duration,
        runtime: Handle,
    ) -> anyhow::Result<()> {
        // The encoder is the task's: made for the stream's geometry at the
        // quantiser set now, gone with it, and remade after a panic under
        // its lock.
        let encoder = H264Encoder::for_stream(
            self.codec,
            self.format,
            1.0 / self.period.as_secs_f64(),
            self.h264_qp,
        )
        .map_err(anyhow::Error::msg)?;
        // Each send is its own task; the loop waits on the source alone.
        let sends = TaskTracker::new();
        let result = loop {
            if cancel.is_cancelled() {
                break Ok(());
            }
            // A lead moved since the last wait moves the pending tick: one
            // moved into the past is taken at once.
            if self.lead.has_changed().unwrap_or(false) {
                let lead = *self.lead.borrow_and_update();
                self.pacer.set_lead(lead);
                self.hooks.on_lead(lead);
            }
            let woke = self.pacer.wait(&cancel);
            if cancel.is_cancelled() {
                break Ok(());
            }
            let captured = self.capture_once(woke);
            // A source can fail in the read that teardown cancels under:
            // the cancel wins.
            if cancel.is_cancelled() {
                break Ok(());
            }
            let captured = match captured {
                Ok(captured) => captured,
                Err(e) => break Err(e),
            };
            let Some((report, frame)) = captured else {
                // A failed read (DXGI_ERROR_ACCESS_LOST after a resolution
                // change, say) returns at once; the next tick paces the retry.
                continue;
            };
            let send = encode_and_send(
                report.tick,
                report.tick_ns,
                frame,
                Arc::clone(&self.sink),
                self.codec,
                encoder.clone(),
                deadline,
                Some(self.ticks.clone()),
            );
            let stats = self.stats.clone();
            let cancel = cancel.clone();
            sends.spawn_on(
                async move {
                    let Some(outcome) = send.await else { return };
                    let late = matches!(outcome, Err(SendError::Late));
                    let mut stats = stats.0.lock().unwrap();
                    if let Err(e) = stats.record(outcome) {
                        // Said once, under the lock: the others fail with it.
                        if !cancel.is_cancelled() {
                            cancel.cancel();
                            log::warn!("video: {e}");
                        }
                    }
                    // Said once per doubling: a slow encoder or path shows, without flooding.
                    if late && stats.late.is_power_of_two() {
                        log::warn!("video: {} frames late so far, not delivered", stats.late);
                    }
                },
                &runtime,
            );
        };
        sends.close();
        runtime.block_on(sends.wait());
        result
    }

    /// Captures for the tick the read falls in, the wait for it having
    /// ended at `woke`.
    fn capture_once(&mut self, woke: i64) -> anyhow::Result<Option<(CaptureReport, VideoFrame)>> {
        // The wait is not in this measurement.
        let start = crate::clock::now_ns();
        let started = Instant::now();
        let grabbed = self.source.grab();
        let elapsed = started.elapsed();
        let tick = self.pacer.take(woke, start);
        let timestamp = tick.at;
        self.ticks.tick(timestamp, self.pacer.lead());
        #[cfg(feature = "tracy")]
        if let Some(client) = tracy_client::Client::running() {
            client.plot(
                tracy_client::plot_name!("capture.missed_ticks"),
                tick.missed as f64,
            );
            client.plot(
                tracy_client::plot_name!("capture.wake_ms"),
                since_ms(tick.at, tick.woke),
            );
        }
        self.missed = self.missed.saturating_add(tick.missed);
        // A frame in another format is a failed grab: the source was made
        // for the stream's.
        let grabbed = grabbed.and_then(|frame| {
            if frame.format() == self.format {
                Ok(frame)
            } else {
                Err(GrabError::Failed(anyhow::anyhow!(
                    "a {}x{} frame for a {}x{} stream",
                    frame.width,
                    frame.height,
                    self.format.width,
                    self.format.height
                )))
            }
        });
        let grabbed = match grabbed {
            Ok(frame) => {
                self.failures.reset();
                Some(frame)
            }
            Err(GrabError::Failed(error)) => {
                self.failures.failed(error, Instant::now())?;
                None
            }
            Err(GrabError::Unavailable(_)) => {
                self.failures.unavailable(Instant::now());
                None
            }
            Err(GrabError::Fatal(error)) => return Err(error),
        };
        let mut report = CaptureReport {
            tick: tick.index,
            tick_ns: timestamp,
            elapsed,
            wake_ms: since_ms(tick.at, tick.woke),
            acquired_ms: since_ms(tick.at, start),
            age_ms: 0.0,
            missed_ticks: 0,
        };
        let frame = match grabbed {
            Some(frame) => {
                report.missed_ticks = std::mem::take(&mut self.missed);
                report.age_ms = (timestamp - frame.at_ns) as f64 / 1e6;
                Some(frame)
            }
            None => {
                // The tick went by without a frame.
                self.missed += 1;
                None
            }
        };
        #[cfg(feature = "tracy")]
        if let (Some(client), Some(_)) = (tracy_client::Client::running(), &frame) {
            client.plot(
                tracy_client::plot_name!("capture.observation_age_ms"),
                (crate::clock::now_ns() - timestamp) as f64 / 1e6,
            );
        }
        self.hooks.on_capture(frame.as_ref(), &report);
        Ok(frame.map(|frame| (report, frame)))
    }
}

/// Encode `frame`, sampled at tick `index` stamped `at_ns`, in the
/// stream's codec and send it, all within `deadline`: an encode that takes
/// the whole budget makes the frame late, and one past it before it
/// encodes is not encoded. `None` when it did not encode (logged; nothing
/// was sent, so nothing is counted). `ticks` hears of a frame sent, where a
/// lead loop judges the decisions by it.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn encode_and_send(
    index: u64,
    at_ns: i64,
    frame: VideoFrame,
    sink: Arc<dyn StreamSink>,
    codec: Codec,
    encoder: Option<Arc<H264Encoder>>,
    deadline: Duration,
    ticks: Option<Ticks>,
) -> Option<Result<usize, SendError>> {
    let started = tokio::time::Instant::now();
    let data = match codec {
        Codec::Rgb24 => Ok(frame.data.clone()),
        // Encoding is milliseconds of CPU: off the runtime's threads.
        Codec::H264 => {
            let Some(encoder) = encoder else {
                log::warn!("frame {index} not sent: no H.264 encoder");
                return None;
            };
            match tokio::task::spawn_blocking(move || {
                // Queued past the budget: not worth the encode.
                if started.elapsed() >= deadline {
                    return Ok(None);
                }
                // A panic under the lock left the encoder suspect: it
                // is remade, and the lock unpoisoned, so the frames after
                // take it as usual.
                let mut guard = match encoder.encoder.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => {
                        encoder.encoder.clear_poison();
                        let mut guard = poisoned.into_inner();
                        *guard = None;
                        guard
                    }
                };
                if started.elapsed() >= deadline {
                    return Ok(None);
                }
                if guard.is_none() {
                    *guard = Some(h264_encoder(encoder.params)?);
                }
                encode_h264(&frame, guard.as_mut().expect("just made")).map(Some)
            })
            .await
            {
                Ok(Ok(Some(data))) => Ok(Bytes::from(data)),
                Ok(Ok(None)) => return Some(Err(SendError::Late)),
                Ok(Err(e)) => Err(e),
                Err(e) => {
                    log::warn!("frame {index}: encode task failed: {e}");
                    return None;
                }
            }
        }
        other => {
            log::warn!("frame {index} not sent: {other} is no video codec");
            return None;
        }
    };
    match data {
        Ok(data) => {
            let remaining = deadline.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Some(Err(SendError::Late));
            }
            let payload = Payload {
                seq: index,
                at_ns,
                codec,
                data,
            };
            // Recorded as sent only now: a frame the encode lost, or
            // the budget threw away, was never sent, and its window
            // says nothing of the lead. A send that misses its deadline
            // was sent: that lateness is the path's.
            if let Some(ticks) = ticks {
                ticks.sent(at_ns);
            }
            Some(sink.send(payload, remaining).await)
        }
        Err(e) => {
            log::warn!("frame {index} not sent: {e}");
            None
        }
    }
}

/// What an H.264 encoder is made for.
#[derive(Clone, Copy)]
struct H264Params {
    width: u32,
    height: u32,
    qp: u8,
    rate: f64,
}

/// A task's encoder, remade from its parameters when a panic under the
/// lock has left it suspect.
pub(crate) struct H264Encoder {
    params: H264Params,
    encoder: Mutex<Option<openh264::encoder::Encoder>>,
}

impl H264Encoder {
    /// The encoder a stream sent in `codec` takes: one for H.264, made for
    /// `format` at `rate` frames a second and quantiser `qp`; none otherwise.
    pub(crate) fn for_stream(
        codec: Codec,
        format: VideoFormat,
        rate: f64,
        qp: u8,
    ) -> Result<Option<Arc<Self>>, String> {
        if codec != Codec::H264 {
            return Ok(None);
        }
        let params = H264Params {
            width: format.width,
            height: format.height,
            qp,
            rate,
        };
        Ok(Some(Arc::new(Self {
            params,
            encoder: Mutex::new(Some(h264_encoder(params)?)),
        })))
    }
}

/// An H.264 encoder for `width`×`height` pictures at quantiser `qp`,
/// `rate` of them a second: every one an IDR with its parameter sets, the
/// quantiser pinned so the bytes follow the picture, not a target.
fn h264_encoder(params: H264Params) -> Result<openh264::encoder::Encoder, String> {
    let H264Params {
        width,
        height,
        qp,
        rate,
    } = params;
    use openh264::encoder::{
        BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, QpRange, RateControlMode,
        SpsPpsStrategy, UsageType,
    };
    // 4:2:0 chroma has one sample per two pixels each way.
    if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
        return Err(format!("H.264 takes even dimensions, not {width}x{height}"));
    }
    let qp = qp.min(51);
    let config = EncoderConfig::new()
        .usage_type(UsageType::ScreenContentRealTime)
        // Rate control only to honour the quantiser: the target is never
        // the limit.
        .rate_control_mode(RateControlMode::Bitrate)
        .bitrate(BitRate::from_bps(50_000_000))
        .qp(QpRange::new(qp, qp))
        .max_frame_rate(FrameRate::from_hz(rate.clamp(1.0, 240.0) as f32))
        .intra_frame_period(IntraFramePeriod::from_num_frames(1))
        .sps_pps_strategy(SpsPpsStrategy::ConstantId)
        .skip_frames(false)
        // Neither applies to screen content; OpenH264 would turn them off
        // itself, with a warning.
        .adaptive_quantization(false)
        .background_detection(false);
    let mut encoder = Encoder::with_api_config(openh264::OpenH264API::from_source(), config)
        .map_err(|e| format!("making the H.264 encoder: {e}"))?;
    // OpenH264 prints its parameter validation to stderr as it initialises
    // on the first frame — among it that a bitrate target without frame
    // skipping is no target, which is the point here — and the crate
    // quietens the trace only after. Quieten it first; the trace options
    // are the ones the encoder takes before initialising.
    let mut quiet = openh264_sys2::WELS_LOG_QUIET as std::ffi::c_int;
    // SAFETY: the trace level is not a parameter the encoder relies on, and
    // `quiet` outlives the call, which copies it.
    unsafe {
        encoder.raw_api().set_option(
            openh264_sys2::ENCODER_OPTION_TRACE_LEVEL,
            (&raw mut quiet).cast(),
        );
    }
    Ok(encoder)
}

/// `frame`'s pixels as one H.264 access unit, an IDR picture with its
/// parameter sets, decodable on its own.
fn encode_h264(
    frame: &VideoFrame,
    encoder: &mut openh264::encoder::Encoder,
) -> Result<Vec<u8>, String> {
    use openh264::formats::{RgbSliceU8, YUVBuffer};
    let dimensions = (frame.width as usize, frame.height as usize);
    if !frame.width.is_multiple_of(2) || !frame.height.is_multiple_of(2) {
        return Err(format!(
            "H.264 takes even dimensions, not {}x{}",
            frame.width, frame.height
        ));
    }
    if frame.data.len() != dimensions.0 * dimensions.1 * 3 {
        return Err(format!(
            "{} bytes for {}x{} RGB8",
            frame.data.len(),
            frame.width,
            frame.height
        ));
    }
    let yuv = YUVBuffer::from_rgb8_source(RgbSliceU8::new(&frame.data[..], dimensions));
    // Every frame an IDR: the stream has no past to lose.
    encoder.force_intra_frame();
    let encoded = encoder
        .encode(&yuv)
        .map_err(|e| format!("encoding H.264: {e}"))?;
    Ok(encoded.to_vec())
}

/// `to` relative to `from`, both on the client's clock, in signed
/// milliseconds.
fn since_ms(from: i64, to: i64) -> f64 {
    (to - from) as f64 / 1e6
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lead::LeadLoop;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const FORMAT: VideoFormat = VideoFormat {
        width: 1,
        height: 1,
    };
    const DEADLINE: Duration = Duration::from_millis(50);

    fn pixel() -> VideoFrame {
        VideoFrame {
            width: 1,
            height: 1,
            data: vec![0; 3].into(),
            at_ns: crate::clock::now_ns(),
        }
    }

    /// Reads at once; counts the reads.
    struct FastBackend {
        calls: Arc<AtomicUsize>,
        /// Every read fails this way.
        failure: Option<fn() -> GrabError>,
        cancel_on_capture: Option<CancellationToken>,
    }

    impl VideoSource for FastBackend {
        fn grab(&mut self) -> Result<VideoFrame, GrabError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if let Some(cancel) = &self.cancel_on_capture {
                cancel.cancel();
            }
            if let Some(failure) = self.failure {
                return Err(failure());
            }
            Ok(pixel())
        }
    }

    /// A sink that keeps what it is sent and wakes whoever waits for it.
    #[derive(Default)]
    struct Recording {
        packets: std::sync::Mutex<Vec<Payload>>,
        arrived: tokio::sync::Notify,
    }

    impl Recording {
        /// Waits until `n` packets have arrived, returning them.
        async fn wait_for(&self, n: usize) -> Vec<Payload> {
            loop {
                let packets = self.packets.lock().unwrap().clone();
                if packets.len() >= n {
                    return packets;
                }
                self.arrived.notified().await;
            }
        }
    }

    #[async_trait::async_trait]
    impl StreamSink for Recording {
        async fn send(&self, payload: Payload, _deadline: Duration) -> Result<usize, SendError> {
            let len = payload.data.len();
            self.packets.lock().unwrap().push(payload);
            self.arrived.notify_waiters();
            Ok(len)
        }
    }

    /// A sink whose every send finds the connection gone.
    struct Broken;

    #[async_trait::async_trait]
    impl StreamSink for Broken {
        async fn send(&self, _: Payload, _: Duration) -> Result<usize, SendError> {
            Err(SendError::Broken("closed".into()))
        }
    }

    fn task(
        source: Box<dyn VideoSource>,
        period: Duration,
        leads: Arc<LeadLoop>,
        sink: Arc<Recording>,
    ) -> VideoTask {
        VideoTask::new(
            source,
            FORMAT,
            period,
            Codec::Rgb24,
            sink,
            leads.lead(),
            leads.ticks(),
        )
    }

    /// A lead loop asking nothing.
    fn leads() -> Arc<LeadLoop> {
        struct Still;
        impl crate::lead::LeadPolicy for Still {
            fn observe(&mut self, _: &[Option<i64>], _: i64, _: i64) -> i64 {
                0
            }
        }
        Arc::new(LeadLoop::new(Box::new(Still), crate::clock::Offset::new()))
    }

    fn fast(calls: &Arc<AtomicUsize>, failure: Option<fn() -> GrabError>) -> Box<dyn VideoSource> {
        Box::new(FastBackend {
            calls: calls.clone(),
            failure,
            cancel_on_capture: None,
        })
    }

    #[test]
    fn every_h264_frame_decodes_on_its_own_to_the_captures_size() {
        use openh264::decoder::{Decoder, DecoderConfig, Flush};
        use openh264::formats::YUVSource;
        let (width, height) = (64, 48);
        let frame = |shade: u8| VideoFrame {
            width,
            height,
            // A gradient with an edge: something to encode.
            data: (0..(width * height) as usize)
                .flat_map(|i| {
                    let (x, y) = (i % width as usize, i / width as usize);
                    [(x * 4) as u8, (y * 5) as u8, if x > 32 { shade } else { 0 }]
                })
                .collect::<Vec<u8>>()
                .into(),
            at_ns: 0,
        };
        let params = |width, height, qp| H264Params {
            width,
            height,
            qp,
            rate: 20.0,
        };
        assert!(
            h264_encoder(params(63, 48, 26)).is_err(),
            "odd dimensions are refused"
        );
        let mut encoder = h264_encoder(params(width, height, 26)).unwrap();
        let first = encode_h264(&frame(200), &mut encoder).unwrap();
        let second = encode_h264(&frame(20), &mut encoder).unwrap();
        assert!(first.len() < frame(200).data.len() / 2, "{}", first.len());
        // A quantiser six higher halves the bytes, roughly.
        let mut coarse = h264_encoder(params(width, height, 32)).unwrap();
        let smaller = encode_h264(&frame(200), &mut coarse).unwrap();
        assert!(
            smaller.len() < first.len() * 3 / 4,
            "{} vs {}",
            smaller.len(),
            first.len()
        );
        // Each frame decodes with a decoder that never saw the other.
        for (encoded, shade) in [(&first, 200u8), (&second, 20u8)] {
            let config = DecoderConfig::new().flush_after_decode(Flush::Flush);
            let mut decoder =
                Decoder::with_api_config(openh264::OpenH264API::from_source(), config).unwrap();
            let picture = decoder.decode(encoded).unwrap().expect("a picture");
            assert_eq!(picture.dimensions(), (width as usize, height as usize));
            let mut rgb = vec![0u8; (width * height * 3) as usize];
            picture.write_rgb8(&mut rgb);
            // The edge's blue survives the compression, coarsely.
            let right = rgb[(10 * width as usize + 50) * 3 + 2];
            let left = rgb[(10 * width as usize + 10) * 3 + 2];
            assert!(
                right.abs_diff(shade) < 40 && left < 40,
                "{left} {right} for {shade}"
            );
        }
    }

    fn period(hz: f64) -> Duration {
        Duration::from_secs_f64(1.0 / hz)
    }

    /// Records the leads the task reports, and each frame's index with the
    /// ticks missed before it.
    #[derive(Default)]
    struct Recorded {
        leads: std::sync::Mutex<Vec<i64>>,
        frames: std::sync::Mutex<Vec<(u64, u64)>>,
    }

    impl CaptureHooks for Recorded {
        fn on_capture(&self, frame: Option<&VideoFrame>, report: &CaptureReport) {
            if frame.is_some() {
                self.frames
                    .lock()
                    .unwrap()
                    .push((report.tick, report.missed_ticks));
            }
        }
        fn on_lead(&self, lead_ns: i64) {
            self.leads.lock().unwrap().push(lead_ns);
        }
    }

    /// Runs the loop on a thread, as the session does, its sends on the
    /// test's runtime; joined for its outcome.
    fn run(
        task: VideoTask,
        cancel: CancellationToken,
    ) -> std::thread::JoinHandle<anyhow::Result<()>> {
        let runtime = Handle::current();
        std::thread::spawn(move || task.run(cancel, DEADLINE, runtime))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_broken_send_ends_the_loop() {
        let calls = Arc::new(AtomicUsize::new(0));
        let cancel = CancellationToken::new();
        let leads = leads();
        let task = VideoTask::new(
            fast(&calls, None),
            FORMAT,
            period(1000.0),
            Codec::Rgb24,
            Arc::new(Broken),
            leads.lead(),
            leads.ticks(),
        );
        run(task, cancel.clone()).join().unwrap().unwrap();
        assert!(cancel.is_cancelled());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_observation_moves_the_ticks_by_the_lead_the_policy_asks() {
        let calls = Arc::new(AtomicUsize::new(0));
        let leads = Arc::new(LeadLoop::new(
            Box::new(crate::lead::QuantileLead::default()),
            crate::clock::Offset::new(),
        ));
        let sink = Arc::new(Recording::default());
        let recorded = Arc::new(Recorded::default());
        let task = task(
            fast(&calls, None),
            period(50.0),
            leads.clone(),
            sink.clone(),
        )
        .with_hooks(recorded.clone());
        let cancel = CancellationToken::new();
        let loop_ = run(task, cancel.clone());
        let first = sink.wait_for(1).await[0].at_ns;
        // The first observation seeds the lead: no slack against a 4 ms
        // margin puts the lead at 4 ms, and a tick after the next comes
        // that much sooner than its grid: the loop reads the lead before
        // each wait.
        leads.watch_video(policy_proto::StreamId(0));
        leads.ticks().sent(first);
        leads.observe(
            &policy_proto::ActionsMsg {
                states: Vec::new(),
                anchor: 0,
                anchor_at: leads.offset().to_wire(first),
                slack: vec![Some(0)],
            },
            50_000_000,
            100_000_000,
        );
        let packets = sink.wait_for(4).await;
        cancel.cancel();
        loop_.join().unwrap().unwrap();
        assert_eq!(recorded.leads.lock().unwrap().as_slice(), [4_000_000]);
        // Every step is whole periods, a tick skipped under load being
        // two; the one the lead landed on is the lead short of that.
        let steps: Vec<i64> = packets
            .windows(2)
            .map(|w| w[1].at_ns - w[0].at_ns)
            .collect();
        let short = |step: i64| (step + 4_000_000) % 20_000_000 == 0;
        assert_eq!(
            steps.iter().filter(|&&step| short(step)).count(),
            1,
            "one step a lead short of the grid in {steps:?}"
        );
        assert!(
            steps
                .iter()
                .all(|&step| step % 20_000_000 == 0 || short(step)),
            "{steps:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn samples_at_the_rate_without_an_extra_sdk_rate_limit() {
        let calls = Arc::new(AtomicUsize::new(0));
        let sink = Arc::new(Recording::default());
        let task = task(fast(&calls, None), period(100.0), leads(), sink.clone());
        let cancel = CancellationToken::new();
        let loop_ = run(task, cancel.clone());
        // At the ticks 10, 20, ..., 80 ms: a read per tick, each frame
        // numbered by its tick, a tick skipped under load leaving a gap
        // in the numbers, never a second read for one tick.
        let started = Instant::now();
        let packets = sink.wait_for(8).await;
        let took = started.elapsed();
        cancel.cancel();
        loop_.join().unwrap().unwrap();
        let reads = calls.load(Ordering::Relaxed);
        assert!(
            reads >= packets.len(),
            "{reads} reads for {} frames",
            packets.len()
        );
        assert!(
            packets.windows(2).all(|w| w[1].seq > w[0].seq),
            "{:?}",
            packets.iter().map(|p| p.seq).collect::<Vec<_>>()
        );
        assert!(
            packets.last().unwrap().seq as usize >= packets.len() - 1,
            "{} for {} frames",
            packets.last().unwrap().seq,
            packets.len()
        );
        // No limiter below the rate: eight frames well within a second.
        assert!(took < Duration::from_secs(1), "{took:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_fatal_source_ends_the_loop_at_once() {
        let calls = Arc::new(AtomicUsize::new(0));
        let failure = || GrabError::Fatal(anyhow::anyhow!("capture worker stopped"));
        let task = task(
            fast(&calls, Some(failure)),
            period(200.0),
            leads(),
            Arc::default(),
        );
        let error = run(task, CancellationToken::new())
            .join()
            .unwrap()
            .unwrap_err();
        assert_eq!(error.to_string(), "capture worker stopped");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failed_attempts_end_the_loop_once_the_budget_is_spent() {
        let calls = Arc::new(AtomicUsize::new(0));
        let failure = || GrabError::Failed(anyhow::anyhow!("persistent BadDrawable"));
        // Ticks 10 ms apart: five failures span 40 ms, the budget's 30.
        let task = task(
            fast(&calls, Some(failure)),
            period(100.0),
            leads(),
            Arc::default(),
        )
        .with_failure_limit(Duration::from_millis(30));
        let error = run(task, CancellationToken::new())
            .join()
            .unwrap()
            .unwrap_err();
        assert_eq!(calls.load(Ordering::Relaxed), 5);
        let message = format!("{error:#}");
        assert!(message.contains("persistent BadDrawable"), "{message}");
        // Not the seconds: the span is the wall clock's, longer under load.
        assert!(
            message.contains("5 consecutive attempts over "),
            "{message}"
        );
    }

    #[test]
    fn a_frame_in_another_format_is_a_failed_grab() {
        struct Wrong;
        impl VideoSource for Wrong {
            fn grab(&mut self) -> Result<VideoFrame, GrabError> {
                Ok(VideoFrame {
                    width: 2,
                    height: 2,
                    data: vec![0; 12].into(),
                    at_ns: 0,
                })
            }
        }
        let mut task = task(Box::new(Wrong), period(100.0), leads(), Arc::default())
            .with_failure_limit(Duration::ZERO);
        // Four failed reads are retried; the fifth spends the budget.
        for _ in 0..4 {
            assert!(task.capture_once(crate::clock::now_ns()).unwrap().is_none());
        }
        let error = task.capture_once(crate::clock::now_ns()).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("a 2x2 frame for a 1x1 stream"),
            "{message}"
        );
    }

    #[test]
    fn an_unavailable_target_is_waited_for() {
        let calls = Arc::new(AtomicUsize::new(0));
        let failure = || GrabError::Unavailable("no window matches class:cs2".into());
        let mut task = task(
            fast(&calls, Some(failure)),
            period(100.0),
            leads(),
            Arc::default(),
        )
        .with_failure_limit(Duration::ZERO);
        // Never an attempt against the budget, however long.
        for _ in 0..100 {
            assert!(task.capture_once(crate::clock::now_ns()).unwrap().is_none());
        }
        assert_eq!(calls.load(Ordering::Relaxed), 100);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancellation_wins_over_a_capture_error_in_the_same_read() {
        let cancel = CancellationToken::new();
        let source = Box::new(FastBackend {
            calls: Arc::new(AtomicUsize::new(0)),
            failure: Some(|| GrabError::Fatal(anyhow::anyhow!("capture finished during teardown"))),
            cancel_on_capture: Some(cancel.clone()),
        });
        let sink = Arc::new(Recording::default());
        let task = task(source, period(200.0), leads(), sink.clone());
        run(task, cancel).join().unwrap().unwrap();
        assert!(sink.packets.lock().unwrap().is_empty());
    }

    /// Fails its first read, then reads at once.
    struct FailsOnce {
        failed: bool,
    }

    impl VideoSource for FailsOnce {
        fn grab(&mut self) -> Result<VideoFrame, GrabError> {
            if !std::mem::replace(&mut self.failed, true) {
                return Err(GrabError::Failed(anyhow::anyhow!("once")));
            }
            Ok(pixel())
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_tick_read_without_a_frame_is_a_missed_tick() {
        let sink = Arc::new(Recording::default());
        let recorded = Arc::new(Recorded::default());
        let task = task(
            Box::new(FailsOnce { failed: false }),
            period(50.0),
            leads(),
            sink.clone(),
        )
        .with_hooks(recorded.clone());
        let cancel = CancellationToken::new();
        let loop_ = run(task, cancel.clone());
        sink.wait_for(1).await;
        cancel.cancel();
        loop_.join().unwrap().unwrap();
        // Tick 0 failed, so the first frame is a later tick's, its gap the
        // ticks since: one, or more if the sleep's slop under load skipped
        // some.
        let first = sink.packets.lock().unwrap()[0].seq;
        assert!(first >= 1, "{first}");
        assert_eq!(recorded.frames.lock().unwrap().as_slice(), [(first, first)]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_loop_reads_nothing() {
        let calls = Arc::new(AtomicUsize::new(0));
        let cancel = CancellationToken::new();
        cancel.cancel();
        let failure = || GrabError::Fatal(anyhow::anyhow!("cancelled source must not capture"));
        let task = task(
            fast(&calls, Some(failure)),
            period(200.0),
            leads(),
            Arc::default(),
        );
        run(task, cancel).join().unwrap().unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 0, "capture was attempted");
    }
}
