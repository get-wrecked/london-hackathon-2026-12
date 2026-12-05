//! The video plane's producer: a [`VideoTask`] samples a [`VideoSource`]
//! at the ticks of a grid a period apart, numbers and stamps each capture
//! by its tick, encodes it in the stream's codec and hands it to the
//! session's sink, which never waits on the network; the lead the decisions' word
//! asks ([`crate::lead`]) reaches the loop on a watch, read before each
//! wait, and it moves its ticks by it. One loop per video stream, on a
//! thread of its own, the session's from its start to its end.

use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use policy_proto::Codec;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::clock::SessionClock;
use crate::lead::Ticks;
use crate::packet::{Payload, Sent, StreamSink};
use crate::{CloseReason, SendError};

mod failures;
mod pacing;
mod source;
use failures::CaptureFailures;
use pacing::Pacer;
pub use source::{GrabError, LatestFrame, VideoFormat, VideoFrame, VideoSource};

/// One attempted tick, once the loop is done with it: when the grab
/// started and, when the source had a frame, what became of it. All
/// stamps on the session's clock ([`crate::Session::now`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct CaptureRecord {
    /// The tick's number, the frame's `seq` on the wire.
    pub tick: u64,
    /// The tick: the stamp the frame goes out with.
    pub tick_ns: i64,
    /// Ticks that went by unattempted before this one, the loop late.
    pub skipped: u64,
    pub grab_started_ns: i64,
    /// `None` when the source had no frame: a lost device, a resolution
    /// change.
    pub frame: Option<FrameRecord>,
}

/// What became of a captured frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct FrameRecord {
    /// The source's stamp for the image.
    pub presented_ns: i64,
    /// When the encode ended, and the send started.
    pub encoded_ns: i64,
    /// `None` when the encode spent the budget
    /// ([`crate::SEND_FRAME_TIMEOUT`]): the frame was dropped unsent.
    pub sent: Option<Sent>,
}

/// Where a video stream's loop reports, for hosts that record it.
/// Called on the loop's thread: a hook must not block; one with slow
/// work to do hands it off.
pub trait VideoHooks: Send + Sync {
    /// The loop is done with one tick. The tick that ends the loop (a
    /// fatal source, a spent failure budget, an encoder's refusal, a
    /// broken send) is not reported: the loop's error says it.
    fn on_capture(&self, _capture: &CaptureRecord) {}
}

/// A client that measures nothing.
impl VideoHooks for () {}

/// The H.264 quantiser (0–51) frames go out at; six steps halve the
/// bytes. 26 is some 16 KB a frame at 512×288.
const H264_QP: u8 = 26;

/// One video stream's work: sample the source at the ticks of a grid a
/// period apart, number and stamp each capture by its tick, encode it in
/// the stream's codec and send it to the sink; move the ticks by the lead
/// the decisions' word asks. The loop encodes and sends on its own
/// thread; the sink delivers on the runtime, so a stalled delivery costs
/// that frame, never the next tick. Failed grabs are retried within a
/// budget; a spent budget, or a fatal source, ends the loop.
pub struct VideoTask {
    source: Box<dyn VideoSource>,
    /// The stream's: a frame in any other is a failed grab.
    format: VideoFormat,
    encoder: Box<dyn VideoEncoder>,
    sink: Arc<dyn StreamSink>,
    pacer: Pacer,
    failures: CaptureFailures,
    hooks: Arc<dyn VideoHooks>,
    /// The lead to tick with, as the lead loop moves it.
    lead: watch::Receiver<i64>,
    /// Where the ticks taken and the frames sent are recorded, for judging
    /// the decisions.
    ticks: Ticks,
    /// The session's clock: what a frame's stamp is put on as it is
    /// taken, and what the loop reads.
    clock: SessionClock,
    /// Frames dropped unsent so far, for the warning.
    late: u64,
}

/// Why a video loop stopped of itself.
#[derive(Debug)]
pub enum VideoError {
    /// The source is gone, or failed for longer than the budget. The
    /// owner must reopen its capture before binding it to a new session;
    /// redialling alone cannot recover it.
    Source(anyhow::Error),
    /// The encoder refused the frame of `tick`, in the stream's format:
    /// no later frame would fare better.
    Encode { tick: u64, error: EncodeError },
    /// A send found the connection over, and how it ended.
    Broken(CloseReason),
}

impl std::fmt::Display for VideoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Source(e) if f.alternate() => write!(f, "{e:#}"),
            Self::Source(e) => write!(f, "{e}"),
            Self::Encode { tick, error } => write!(f, "frame {tick} did not encode: {error}"),
            Self::Broken(reason) => write!(f, "{reason}"),
        }
    }
}

impl std::error::Error for VideoError {}

impl VideoTask {
    /// A task sampling `source` every `period`, sending its frames as
    /// `encoder` makes them through `sink`, its ticks led by `lead` as it
    /// moves and recorded through `ticks`, stamped on `clock`.
    pub fn new(
        source: Box<dyn VideoSource>,
        period: Duration,
        encoder: Box<dyn VideoEncoder>,
        sink: Arc<dyn StreamSink>,
        lead: watch::Receiver<i64>,
        ticks: Ticks,
        clock: SessionClock,
    ) -> Self {
        log::info!("Capture period: {period:?}");
        let format = source.format();
        let mut pacer = Pacer::new(period, clock);
        pacer.set_lead(*lead.borrow());
        Self {
            source,
            format,
            encoder,
            sink,
            pacer,
            failures: CaptureFailures::new(CaptureFailures::LIMIT),
            hooks: Arc::new(()),
            lead,
            ticks,
            clock,
            late: 0,
        }
    }

    pub fn with_hooks(mut self, hooks: Arc<dyn VideoHooks>) -> Self {
        self.hooks = hooks;
        self
    }

    /// Failed grabs end the loop once they span `limit`.
    #[cfg(test)]
    fn with_failure_limit(mut self, limit: Duration) -> Self {
        self.failures = CaptureFailures::new(limit);
        self
    }

    /// Sample, encode and send until `cancel` fires (`Ok`), seen at the
    /// next tick. A frame whose encode ends later than
    /// [`crate::SEND_FRAME_TIMEOUT`] after its grab is dropped unsent; the
    /// sink gives the send as long again to be delivered. Blocks: the
    /// caller's thread is the loop's.
    /// `Err` says why the loop stopped of itself ([`VideoError`]); it
    /// neither closes the connection nor cancels `cancel`. Under `cancel`
    /// nothing is a failure: a read, an encode or a send that fails then
    /// is the stop's.
    pub fn run(mut self, cancel: CancellationToken) -> Result<(), VideoError> {
        let codec = self.encoder.codec();
        loop {
            if cancel.is_cancelled() {
                return Ok(());
            }
            // A lead moved since the last wait moves the pending tick: one
            // moved into the past is taken at once.
            if self.lead.has_changed().unwrap_or(false) {
                let lead = *self.lead.borrow_and_update();
                self.pacer.set_lead(lead);
            }
            let woke = self.pacer.wait(&cancel);
            if cancel.is_cancelled() {
                return Ok(());
            }
            let captured = self.capture_once(woke);
            // A source can fail in the read that teardown cancels under:
            // the cancel wins.
            if cancel.is_cancelled() {
                return Ok(());
            }
            let (mut record, frame) = captured.map_err(VideoError::Source)?;
            let Some(frame) = frame else {
                // A failed read (DXGI_ERROR_ACCESS_LOST after a resolution
                // change, say) returns at once; the next tick paces the retry.
                self.hooks.on_capture(&record);
                continue;
            };
            // The budget runs from the grab: an encode that takes it all
            // makes the frame late.
            let started = Instant::now();
            // The frame is of the stream's format, so a refusal is the
            // encoder's and would repeat every tick.
            let data = match self.encoder.encode(&frame) {
                Ok(data) => data,
                // As after the grab: the cancel wins.
                Err(_) if cancel.is_cancelled() => return Ok(()),
                Err(error) => {
                    let tick = record.tick;
                    return Err(VideoError::Encode { tick, error });
                }
            };
            let encoded_ns = self.clock.now();
            let sent = send_frame(
                record.tick,
                record.tick_ns,
                data,
                self.sink.as_ref(),
                codec,
                started,
                Some(&self.ticks),
            );
            let sent = match sent {
                Ok(sent) => sent,
                Err(_) if cancel.is_cancelled() => return Ok(()),
                Err(SendError::Broken(reason)) => return Err(VideoError::Broken(reason)),
            };
            if sent.is_none() {
                self.late += 1;
                // Said once per doubling: a slow encoder shows, without flooding.
                if self.late.is_power_of_two() {
                    log::warn!("video: {} frames late so far, not sent", self.late);
                }
            }
            record.frame = Some(FrameRecord {
                presented_ns: frame.at_ns,
                encoded_ns,
                sent,
            });
            self.hooks.on_capture(&record);
        }
    }

    /// Captures for the tick the read falls in, the wait for it having
    /// ended at `woke`.
    /// Its record has no frame yet: the loop adds what became of it.
    fn capture_once(&mut self, woke: i64) -> anyhow::Result<(CaptureRecord, Option<VideoFrame>)> {
        // The wait is not in this measurement.
        let start = self.clock.now();
        // The source's stamp onto the session's clock: the one place
        // another clock comes in.
        let grabbed = self.source.grab().map(|mut frame| {
            frame.at_ns = self.clock.of(frame.at_ns);
            frame
        });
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
        let record = CaptureRecord {
            tick: tick.index,
            tick_ns: timestamp,
            skipped: tick.missed,
            grab_started_ns: start,
            frame: None,
        };
        #[cfg(feature = "tracy")]
        if let (Some(client), Some(_)) = (tracy_client::Client::running(), &grabbed) {
            client.plot(
                tracy_client::plot_name!("capture.observation_age_ms"),
                (self.clock.now() - timestamp) as f64 / 1e6,
            );
        }
        Ok((record, grabbed))
    }
}

/// Send `data`, frame `index` stamped `at_ns` encoded in `codec`, unless
/// the encode since `started` took the whole budget
/// ([`crate::SEND_FRAME_TIMEOUT`]): that frame is late before it is sent
/// (`Ok(None)`). `ticks` hears of a frame sent, where a lead loop judges
/// the decisions by it.
pub(crate) fn send_frame(
    index: u64,
    at_ns: i64,
    data: Bytes,
    sink: &dyn StreamSink,
    codec: Codec,
    started: Instant,
    ticks: Option<&Ticks>,
) -> Result<Option<Sent>, SendError> {
    if started.elapsed() >= crate::SEND_FRAME_TIMEOUT {
        return Ok(None);
    }
    let payload = Payload {
        seq: index,
        at_ns,
        codec,
        data,
    };
    // Recorded as sent only now: a frame the encode lost, or the budget
    // threw away, was never sent, and its window says nothing of the
    // lead. A delivery that misses its deadline was sent: that lateness
    // is the path's.
    if let Some(ticks) = ticks {
        ticks.sent(at_ns);
    }
    sink.send(payload).map(Some)
}

/// What makes a video stream's payloads out of its frames: one per bound
/// stream, called on the loop's thread for each frame, in order. The
/// SDK's own are [`Rgb24`] and [`H264Encoder`]; a host brings any other,
/// in a codec the stream offers.
pub trait VideoEncoder: Send {
    /// The codec the bytes are in.
    fn codec(&self) -> Codec;
    /// `frame`, RGB8, as one payload's bytes: the codec's form on the
    /// wire, as [`Codec`] documents it.
    fn encode(&mut self, frame: &VideoFrame) -> Result<Bytes, EncodeError>;
}

/// Frames as they are: [`Codec::Rgb24`].
pub struct Rgb24;

impl VideoEncoder for Rgb24 {
    fn codec(&self) -> Codec {
        Codec::Rgb24
    }

    fn encode(&mut self, frame: &VideoFrame) -> Result<Bytes, EncodeError> {
        Ok(frame.data.clone())
    }
}

/// Why a frame was not encoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncodeError {
    /// H.264's 4:2:0 chroma has one sample per two pixels each way: a
    /// frame with an odd side has no whole picture to code.
    OddGeometry { width: u32, height: u32 },
    /// The frame's bytes are not `width × height × 3`.
    Size { width: u32, height: u32, len: usize },
    /// What the encoder reported.
    Encoder(String),
}

impl std::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OddGeometry { width, height } => {
                write!(f, "H.264 takes even dimensions, not {width}x{height}")
            }
            Self::Size { width, height, len } => {
                write!(f, "{len} bytes for {width}x{height} RGB8")
            }
            Self::Encoder(why) => write!(f, "the encoder failed: {why}"),
        }
    }
}

impl std::error::Error for EncodeError {}

/// An H.264 encoder: every frame an IDR with its parameter sets, at a
/// pinned quantiser, none ever skipped. Takes the frames of one stream,
/// all of its geometry: the encoder sizes itself from the first.
pub struct H264Encoder {
    encoder: openh264::encoder::Encoder,
}

impl H264Encoder {
    /// An encoder at the crate's quantiser.
    pub fn new() -> Result<Self, EncodeError> {
        Ok(Self {
            encoder: h264_encoder(H264_QP)?,
        })
    }
}

impl VideoEncoder for H264Encoder {
    fn codec(&self) -> Codec {
        Codec::H264
    }

    /// `frame`, RGB8, as one access unit: an IDR picture with its
    /// parameter sets, decodable on its own. Milliseconds of CPU.
    fn encode(&mut self, frame: &VideoFrame) -> Result<Bytes, EncodeError> {
        use openh264::formats::{RgbSliceU8, YUVBuffer};
        let (width, height) = (frame.width, frame.height);
        let dimensions = (width as usize, height as usize);
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(EncodeError::OddGeometry { width, height });
        }
        // openh264 asserts the size itself: a frame it would panic on is
        // refused here, one too big to count included.
        let size = dimensions
            .0
            .checked_mul(dimensions.1)
            .and_then(|pixels| pixels.checked_mul(3));
        if size != Some(frame.data.len()) {
            return Err(EncodeError::Size {
                width,
                height,
                len: frame.data.len(),
            });
        }
        let yuv = YUVBuffer::from_rgb8_source(RgbSliceU8::new(&frame.data[..], dimensions));
        // Every frame an IDR: the stream has no past to lose.
        self.encoder.force_intra_frame();
        let encoded = self
            .encoder
            .encode(&yuv)
            .map_err(|e| EncodeError::Encoder(e.to_string()))?;
        Ok(Bytes::from(encoded.to_vec()))
    }
}

/// An H.264 encoder at quantiser `qp`: every frame an IDR with its
/// parameter sets, the quantiser pinned so the bytes follow the picture,
/// not a target. Sized by its first frame.
fn h264_encoder(qp: u8) -> Result<openh264::encoder::Encoder, EncodeError> {
    use openh264::encoder::{
        BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, QpRange, RateControlMode,
        SpsPpsStrategy, UsageType,
    };
    let qp = qp.min(51);
    let config = EncoderConfig::new()
        .usage_type(UsageType::ScreenContentRealTime)
        // Rate control only to honour the quantiser: the target is never
        // the limit, and the frame rate it is spread over, which the pacer
        // decides, leaves no trace in the bytes.
        .rate_control_mode(RateControlMode::Bitrate)
        .bitrate(BitRate::from_bps(50_000_000))
        .qp(QpRange::new(qp, qp))
        .max_frame_rate(FrameRate::from_hz(60.0))
        .intra_frame_period(IntraFramePeriod::from_num_frames(1))
        .sps_pps_strategy(SpsPpsStrategy::ConstantId)
        .skip_frames(false)
        // Neither applies to screen content; OpenH264 would turn them off
        // itself, with a warning.
        .adaptive_quantization(false)
        .background_detection(false);
    let mut encoder = Encoder::with_api_config(openh264::OpenH264API::from_source(), config)
        .map_err(|e| EncodeError::Encoder(format!("making the H.264 encoder: {e}")))?;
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

/// `to` relative to `from`, both on the session's clock, in signed
/// milliseconds.
#[cfg(feature = "tracy")]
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

    /// A frame H.264 cannot code is refused: an odd side, or bytes that
    /// are not its size.
    #[test]
    fn a_frame_h264_cannot_code_is_refused() {
        let mut encoder = H264Encoder::new().unwrap();
        let odd = VideoFrame {
            width: 15,
            height: 16,
            data: Bytes::from(vec![0u8; 15 * 16 * 3]),
            at_ns: 0,
        };
        assert_eq!(
            encoder.encode(&odd).unwrap_err(),
            EncodeError::OddGeometry {
                width: 15,
                height: 16
            }
        );
        let short = VideoFrame {
            width: 16,
            height: 16,
            data: Bytes::from(vec![0u8; 16 * 16 * 2]),
            at_ns: 0,
        };
        assert_eq!(
            encoder.encode(&short).unwrap_err(),
            EncodeError::Size {
                width: 16,
                height: 16,
                len: 16 * 16 * 2
            }
        );
        let uncountable = VideoFrame {
            width: u32::MAX - 1,
            height: u32::MAX - 1,
            data: Bytes::new(),
            at_ns: 0,
        };
        assert_eq!(
            encoder.encode(&uncountable).unwrap_err(),
            EncodeError::Size {
                width: u32::MAX - 1,
                height: u32::MAX - 1,
                len: 0
            }
        );
    }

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
        fn format(&self) -> VideoFormat {
            FORMAT
        }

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

    impl StreamSink for Recording {
        fn send(&self, payload: Payload) -> Result<Sent, SendError> {
            let bytes = payload.data.len();
            self.packets.lock().unwrap().push(payload);
            self.arrived.notify_waiters();
            Ok(Sent { bytes })
        }
    }

    /// A frame whose budget the encode used up is late before the send:
    /// nothing reaches the sink, and no frame is recorded as sent.
    #[test]
    fn a_frame_whose_budget_the_encode_spent_is_late() {
        let leads = leads();
        let sink = Recording::default();
        let started = Instant::now() - crate::SEND_FRAME_TIMEOUT;
        let outcome = send_frame(
            7,
            123,
            Bytes::from_static(&[0, 0, 0]),
            &sink,
            Codec::Rgb24,
            started,
            Some(&leads.ticks()),
        );
        assert!(matches!(outcome, Ok(None)), "{outcome:?}");
        assert!(sink.packets.lock().unwrap().is_empty());
        assert!(!leads.was_sent(123));
    }

    /// A frame whose encode left budget reaches the sink, and is recorded
    /// as sent at its tick.
    #[test]
    fn a_frame_with_budget_left_is_sent() {
        let leads = leads();
        let sink = Recording::default();
        let started = Instant::now() - Duration::from_millis(20);
        let outcome = send_frame(
            7,
            123,
            Bytes::from_static(&[0, 0, 0]),
            &sink,
            Codec::Rgb24,
            started,
            Some(&leads.ticks()),
        );
        assert_eq!(outcome.unwrap(), Some(Sent { bytes: 3 }));
        let packets = sink.packets.lock().unwrap();
        assert_eq!(
            (packets[0].seq, packets[0].at_ns, packets[0].codec),
            (7, 123, Codec::Rgb24)
        );
        assert!(leads.was_sent(123));
    }

    /// A sink whose every send finds the connection gone.
    struct Broken;

    impl StreamSink for Broken {
        fn send(&self, _: Payload) -> Result<Sent, SendError> {
            Err(SendError::Broken(CloseReason::Local))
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
            period,
            Box::new(Rgb24),
            sink,
            leads.lead(),
            leads.ticks(),
            SessionClock::new(),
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
        Arc::new(LeadLoop::new(Box::new(Still)))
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
        let at = |qp| H264Encoder {
            encoder: h264_encoder(qp).unwrap(),
        };
        let mut encoder = at(26);
        let first = encoder.encode(&frame(200)).unwrap();
        let second = encoder.encode(&frame(20)).unwrap();
        assert!(first.len() < frame(200).data.len() / 2, "{}", first.len());
        // A quantiser six higher halves the bytes, roughly.
        let mut coarse = at(32);
        let smaller = coarse.encode(&frame(200)).unwrap();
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

    /// Keeps the records the task reports.
    #[derive(Default)]
    struct Recorded(std::sync::Mutex<Vec<CaptureRecord>>);

    impl VideoHooks for Recorded {
        fn on_capture(&self, capture: &CaptureRecord) {
            self.0.lock().unwrap().push(*capture);
        }
    }

    /// Runs the loop on a thread, as the session does; joined for its
    /// outcome.
    fn run(
        task: VideoTask,
        cancel: CancellationToken,
    ) -> std::thread::JoinHandle<Result<(), VideoError>> {
        std::thread::spawn(move || task.run(cancel))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_broken_send_ends_the_loop() {
        let calls = Arc::new(AtomicUsize::new(0));
        let cancel = CancellationToken::new();
        let leads = leads();
        let task = VideoTask::new(
            fast(&calls, None),
            period(1000.0),
            Box::new(Rgb24),
            Arc::new(Broken),
            leads.lead(),
            leads.ticks(),
            SessionClock::new(),
        );
        let end = run(task, cancel.clone()).join().unwrap();
        assert!(matches!(end, Err(VideoError::Broken(CloseReason::Local))));
        // The loop stops itself: what else runs is its owner's to end.
        assert!(!cancel.is_cancelled());
    }

    /// A send that breaks under the owner's cancel is the stop's: no
    /// failure.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_broken_send_under_cancel_ends_the_loop_cleanly() {
        struct BrokenCancelling(CancellationToken);
        impl StreamSink for BrokenCancelling {
            fn send(&self, _: Payload) -> Result<Sent, SendError> {
                self.0.cancel();
                Err(SendError::Broken(CloseReason::Local))
            }
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let cancel = CancellationToken::new();
        let leads = leads();
        let task = VideoTask::new(
            fast(&calls, None),
            period(1000.0),
            Box::new(Rgb24),
            Arc::new(BrokenCancelling(cancel.clone())),
            leads.lead(),
            leads.ticks(),
            SessionClock::new(),
        );
        let end = run(task, cancel).join().unwrap();
        assert!(end.is_ok(), "{end:?}");
    }

    /// An encoder that refuses every frame, after cancelling the token it
    /// was given, when it was given one.
    struct Refusing(Option<CancellationToken>);

    impl VideoEncoder for Refusing {
        fn codec(&self) -> Codec {
            Codec::Rgb24
        }

        fn encode(&mut self, frame: &VideoFrame) -> Result<Bytes, EncodeError> {
            if let Some(cancel) = &self.0 {
                cancel.cancel();
            }
            Err(EncodeError::Size {
                width: frame.width,
                height: frame.height,
                len: 0,
            })
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_encoder_that_refuses_ends_the_loop_unless_it_was_cancelled() {
        let refused_under = |cancelling: Option<CancellationToken>, cancel: CancellationToken| {
            let calls = Arc::new(AtomicUsize::new(0));
            let leads = leads();
            let task = VideoTask::new(
                fast(&calls, None),
                period(1000.0),
                Box::new(Refusing(cancelling)),
                Arc::new(Recording::default()),
                leads.lead(),
                leads.ticks(),
                SessionClock::new(),
            );
            run(task, cancel).join().unwrap()
        };
        // Nobody cancelled: the encoder's refusal is said, with its tick.
        let end = refused_under(None, CancellationToken::new());
        assert!(matches!(end, Err(VideoError::Encode { .. })), "{end:?}");
        // The owner cancels during the encode that fails: the cancel wins.
        let cancel = CancellationToken::new();
        let end = refused_under(Some(cancel.clone()), cancel);
        assert!(end.is_ok(), "{end:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_observation_moves_the_ticks_by_the_lead_the_policy_asks() {
        let calls = Arc::new(AtomicUsize::new(0));
        let leads = Arc::new(LeadLoop::new(
            Box::new(crate::lead::QuantileLead::default()),
        ));
        let sink = Arc::new(Recording::default());
        let task = task(
            fast(&calls, None),
            period(50.0),
            leads.clone(),
            sink.clone(),
        );
        let cancel = CancellationToken::new();
        let loop_ = run(task, cancel.clone());
        let first = sink.wait_for(1).await[0].at_ns;
        // The first observation seeds the lead: no slack against a 4 ms
        // margin puts the lead at 4 ms, and a tick after the next comes
        // that much sooner than its grid: the loop reads the lead before
        // each wait.
        leads.watch_video(policy_proto::StreamId(0));
        leads.ticks().sent(first);
        leads
            .observe(
                &crate::transport::Step {
                    states: Vec::new(),
                    anchor: 0,
                    anchor_at: first,
                    slack: vec![Some(0)],
                },
                50_000_000,
                100_000_000,
            )
            .unwrap();
        let packets = sink.wait_for(4).await;
        cancel.cancel();
        loop_.join().unwrap().unwrap();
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

    /// An encoder refusing a frame of the stream's format ends the loop:
    /// no later frame would fare better.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_encoder_refusing_a_frame_ends_the_loop() {
        struct Refusing;
        impl VideoEncoder for Refusing {
            fn codec(&self) -> Codec {
                Codec::Rgb24
            }
            fn encode(&mut self, _: &VideoFrame) -> Result<Bytes, EncodeError> {
                Err(EncodeError::Encoder("out of memory".into()))
            }
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let leads = leads();
        let task = VideoTask::new(
            fast(&calls, None),
            period(200.0),
            Box::new(Refusing),
            Arc::new(Recording::default()),
            leads.lead(),
            leads.ticks(),
            SessionClock::new(),
        );
        let error = run(task, CancellationToken::new())
            .join()
            .unwrap()
            .unwrap_err();
        // Not the tick: a late first read takes a later one.
        let message = error.to_string();
        assert!(
            message.ends_with("did not encode: the encoder failed: out of memory"),
            "{message}"
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failed_attempts_end_the_loop_once_the_budget_is_spent() {
        let calls = Arc::new(AtomicUsize::new(0));
        let failure = || GrabError::Failed(anyhow::anyhow!("persistent BadDrawable"));
        // Ticks 10 ms apart: five failures span 40 ms, the budget's 30;
        // more under load, when the span of five falls short.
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
        let calls = calls.load(Ordering::Relaxed);
        assert!(calls >= 5, "{calls}");
        let message = format!("{error:#}");
        assert!(message.contains("persistent BadDrawable"), "{message}");
        // Not the seconds: the span is the wall clock's, longer under load.
        assert!(
            message.contains(&format!("{calls} consecutive attempts over ")),
            "{message}"
        );
    }

    #[test]
    fn a_frame_in_another_format_is_a_failed_grab() {
        struct Wrong;
        impl VideoSource for Wrong {
            fn format(&self) -> VideoFormat {
                FORMAT
            }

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
            assert!(task.capture_once(task.clock.now()).unwrap().1.is_none());
        }
        let error = task.capture_once(task.clock.now()).unwrap_err();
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
            assert!(task.capture_once(task.clock.now()).unwrap().1.is_none());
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
        fn format(&self) -> VideoFormat {
            FORMAT
        }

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
        // Tick 0 failed: recorded without a frame. The first frame is a
        // later tick's, recorded as sent.
        let first = sink.packets.lock().unwrap()[0].clone();
        let records = recorded.0.lock().unwrap();
        assert_eq!(records[0].frame, None);
        assert!(first.seq >= 1, "{}", first.seq);
        let sent = records.iter().find(|r| r.tick == first.seq).unwrap();
        let frame = sent.frame.expect("the frame");
        assert_eq!(sent.tick_ns, first.at_ns);
        assert!(sent.grab_started_ns <= frame.encoded_ns);
        assert_eq!(frame.sent.map(|s| s.bytes), Some(first.data.len()));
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
