//! The audio plane's producer: an [`AudioTask`] sends what an
//! [`AudioSource`] yields to the session's sink, each packet as one
//! sample — tens of milliseconds of samples, stamped on the same clock as
//! the frames by the [`Timeline`]: the backend's raw stamps fitted against
//! the sample count, so the jitter averages out and the device's own rate
//! shows. Nothing is cut, aligned or padded here: the server places a
//! chunk by its stamp and splices by count, and hears a lost or dropped
//! chunk as the gap the stamps show. One task per audio stream, the
//! session's from its start to its end, draining on a thread of its own.

use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::clock::SessionClock;
use crate::packet::{Payload, Sent, StreamSink};
use crate::{CloseReason, SendError};

mod encode;
mod ring;
mod source;
mod timing;
pub use encode::{AudioEncoder, EncodeError, Pcm16, Pcm32};
pub use ring::{PushError, RingFeed, RingSource, depth, ring};
pub use source::{AudioFormat, AudioPacket, AudioSource, NextError};
use timing::Clock;

/// One packet the source yielded, once the loop is done with it. All
/// stamps on the session's clock ([`crate::Session::now`]).
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct CaptureRecord {
    /// The source's count, the payload's `seq` on the wire: a gap is
    /// packets that never reached the loop.
    pub seq: u64,
    /// Interleaved samples.
    pub samples: usize,
    /// Samples were lost before it, as the source flagged.
    pub discontinuity: bool,
    /// The source's stamp for its first sample.
    pub device_ns: i64,
    /// Where the timeline placed it: the stamp it goes out with.
    pub at_ns: i64,
    /// When the loop took it from the source.
    pub read_ns: i64,
    /// The device's rate off nominal, once the timeline has measured it;
    /// positive: fast.
    pub skew_ppm: Option<f64>,
    /// `None` when it was past the deadline when read: skipped unencoded.
    pub encoded: Option<EncodedRecord>,
}

/// What became of a packet the loop sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct EncodedRecord {
    /// When the encode ended, and the send started.
    pub encoded_ns: i64,
    pub sent: Sent,
}

/// Where an audio stream's loop reports, for hosts that record it.
/// Called on the loop's thread: a hook must not block; one with slow
/// work to do hands it off.
pub trait AudioHooks: Send + Sync {
    /// The loop is done with one packet. The packet that ends the loop (an
    /// encoder's refusal, a broken send) is not reported: the loop's error
    /// says it.
    fn on_capture(&self, _capture: &CaptureRecord) {}
}

/// A client that measures nothing.
impl AudioHooks for () {}

/// How long the drain waits on the source between looks at the cancel
/// token.
const WAIT: Duration = Duration::from_millis(10);

/// How long a packet's send may take before it is abandoned: a decision
/// period at the base model's cadence, by when the server has decided
/// without it.
pub(crate) const SEND_DEADLINE: Duration = Duration::from_millis(100);

/// Further from where the clock is, a stamp is not jitter: a hole (silence
/// a loopback delivered nothing for), or a step in the device's clock.
/// Inherited from the backends' snapping and loose; unmeasured.
const SNAP_THRESHOLD: Duration = Duration::from_millis(40);

/// One audio stream's work: place each packet the source yields on the
/// session's clock, lay out the codec and hand it to the sink, which
/// delivers it beside the next read, at most a decision period of audio
/// in flight.
pub struct AudioTask {
    source: Box<dyn AudioSource>,
    timeline: Timeline,
    encoder: Box<dyn AudioEncoder>,
    sink: Arc<dyn StreamSink>,
    hooks: Arc<dyn AudioHooks>,
    /// The session's clock: what a packet's stamp is put on as it is
    /// taken, and what the loop reads.
    clock: SessionClock,
    /// Packets skipped as stale so far, for the warning.
    stale: u64,
    /// The one buffer the source fills: the ring's depth, no packet is larger.
    samples: Box<[f32]>,
}

/// Why an audio loop stopped of itself.
#[derive(Debug)]
pub enum AudioError {
    /// The source ended, saying why.
    Source(anyhow::Error),
    /// The encoder refused packet `seq`: no later packet would fare
    /// better.
    Encode { seq: u64, error: EncodeError },
    /// A send found the connection over, and how it ended.
    Broken(CloseReason),
}

impl std::fmt::Display for AudioError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Source(e) if f.alternate() => write!(f, "{e:#}"),
            Self::Source(e) => write!(f, "{e}"),
            Self::Encode { seq, error } => write!(f, "packet {seq} did not encode: {error}"),
            Self::Broken(reason) => write!(f, "{reason}"),
        }
    }
}

impl std::error::Error for AudioError {}

impl AudioTask {
    /// A task over `source`, sending what `encoder` makes through `sink`,
    /// stamped on `clock`.
    pub fn new(
        source: Box<dyn AudioSource>,
        encoder: Box<dyn AudioEncoder>,
        sink: Arc<dyn StreamSink>,
        clock: SessionClock,
    ) -> Self {
        let format = source.format();
        Self {
            source,
            timeline: Timeline::new(format),
            encoder,
            sink,
            hooks: Arc::new(()),
            clock,
            stale: 0,
            samples: vec![0.0; depth(format)].into_boxed_slice(),
        }
    }

    pub fn with_hooks(mut self, hooks: Arc<dyn AudioHooks>) -> Self {
        self.hooks = hooks;
        self
    }

    /// Send each packet the source yields, to be delivered within
    /// [`SEND_DEADLINE`], until `cancel` fires (`Ok`, seen within
    /// [`WAIT`]). `Err` says why the loop stopped of itself
    /// ([`AudioError`]); it neither closes the connection nor cancels
    /// `cancel`. Under `cancel` nothing is a failure: a source that ends
    /// or a send that fails then is the stop's. Blocks: the caller's
    /// thread is the drain's.
    pub fn run(mut self, cancel: CancellationToken) -> Result<(), AudioError> {
        while !cancel.is_cancelled() {
            let packet = match self.source.next(WAIT, &mut self.samples) {
                // The source's stamp onto the session's clock.
                Ok(mut packet) => {
                    packet.at_ns = self.clock.of(packet.at_ns);
                    packet
                }
                Err(NextError::Empty) => continue,
                // A source can end in the read that teardown cancels
                // under: the cancel wins.
                Err(NextError::Closed(_)) if cancel.is_cancelled() => break,
                Err(NextError::Closed(e)) => return Err(AudioError::Source(e)),
            };
            let read_ns = self.clock.now();
            let samples = &self.samples[..packet.samples];
            let at_ns = self.timeline.place(&packet);
            let mut record = CaptureRecord {
                seq: packet.seq,
                samples: packet.samples,
                discontinuity: packet.discontinuity,
                device_ns: packet.at_ns,
                at_ns,
                read_ns,
                skew_ppm: self.timeline.skew_ppm(),
                encoded: None,
            };
            // Older than the deadline already: it would reach no decision in
            // time, and sent late it would move the lead up.
            if read_ns - packet.at_ns > SEND_DEADLINE.as_nanos() as i64 {
                self.stale += 1;
                if self.stale.is_power_of_two() {
                    log::warn!(
                        "audio: {} packets past the deadline on arrival so far, skipped",
                        self.stale
                    );
                }
                self.hooks.on_capture(&record);
                continue;
            }
            let data = match self.encoder.encode(samples) {
                Ok(data) => data,
                Err(_) if cancel.is_cancelled() => break,
                Err(error) => {
                    let seq = packet.seq;
                    return Err(AudioError::Encode { seq, error });
                }
            };
            let encoded_ns = self.clock.now();
            let payload = Payload {
                seq: packet.seq,
                at_ns,
                codec: self.encoder.codec(),
                data,
            };
            let sent = match self.sink.send(payload) {
                Ok(sent) => sent,
                Err(_) if cancel.is_cancelled() => break,
                Err(SendError::Broken(reason)) => return Err(AudioError::Broken(reason)),
            };
            record.encoded = Some(EncodedRecord { encoded_ns, sent });
            self.hooks.on_capture(&record);
        }
        Ok(())
    }
}

/// Where each packet falls on the session's clock: a [`Clock`] per
/// contiguous segment, fitting the packets' stamps against the sample
/// count; a
/// new segment, anchored on the packet's own stamp, after a discontinuity
/// or a stamp too far from where the clock is (a hole: the device delivers
/// nothing for silence; a step in its clock). The device's own rate shows
/// in the fit; exact stamps (a null sink's count) come through unchanged.
struct Timeline {
    format: AudioFormat,
    clock: Option<Clock>,
    /// The last packet's `seq`, for the gaps.
    last_seq: Option<u64>,
}

impl Timeline {
    fn new(format: AudioFormat) -> Self {
        Self {
            format,
            clock: None,
            last_seq: None,
        }
    }

    /// The device's rate off nominal, once the current segment has
    /// measured it.
    fn skew_ppm(&self) -> Option<f64> {
        self.clock.as_ref().and_then(|c| c.skew_ppm())
    }

    /// Where `packet`'s first sample falls, advancing the timeline past it.
    fn place(&mut self, packet: &AudioPacket) -> i64 {
        let channels = usize::from(self.format.channels).max(1);
        // A seq skipped: packets lost on the way — a hole in the samples
        // the count must not paper over.
        let skipped = self.last_seq.is_some_and(|last| packet.seq > last + 1);
        self.last_seq = Some(packet.seq);
        let frames = (packet.samples / channels) as u32;
        let off = self.clock.as_ref().map(|c| packet.at_ns - c.expected());
        if packet.discontinuity
            || skipped
            || off.is_none_or(|off| off.abs() > SNAP_THRESHOLD.as_nanos() as i64)
        {
            if let Some(off) = off {
                log::debug!(
                    "audio: {}; new segment",
                    if packet.discontinuity || skipped {
                        "samples lost".to_string()
                    } else {
                        format!("a {:+.3}s step in the stamps", off as f64 / 1e9)
                    }
                );
            }
            self.clock = Some(Clock::new(self.format.sample_rate, packet.at_ns));
        }
        let clock = self.clock.as_mut().expect("just made");
        let start = clock.now();
        if let Err(skew) = clock.advance(frames, Some(packet.at_ns)) {
            log::error!(
                "audio: stamps run {:+.2}% off the nominal rate; not a clock",
                skew * 100.0
            );
            // A fresh clock has no fit to object: it stamps this packet.
            let mut fresh = Clock::new(self.format.sample_rate, start);
            let _ = fresh.advance(frames, Some(packet.at_ns));
            *clock = fresh;
        }
        start
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SendError;
    use crate::packet::Sent;
    use policy_proto::NS_PER_MS;
    use std::sync::Mutex;

    const FORMAT: AudioFormat = AudioFormat {
        sample_rate: 1_000,
        channels: 1,
    };

    fn buffer(seq: u64, start_ms: i64, samples: usize) -> AudioPacket {
        AudioPacket {
            seq,
            at_ns: (1_000_000 + start_ms) * NS_PER_MS,
            discontinuity: false,
            samples,
        }
    }

    fn place(timeline: &mut Timeline, packet: &AudioPacket) -> i64 {
        timeline.place(packet)
    }

    /// A sink that takes everything.
    struct Discard;

    impl StreamSink for Discard {
        fn send(&self, payload: Payload) -> Result<Sent, SendError> {
            Ok(Sent {
                bytes: payload.data.len(),
            })
        }
    }

    fn task() -> AudioTask {
        AudioTask::new(
            Box::new(Ended),
            Box::new(Pcm16::default()),
            Arc::new(Discard),
            SessionClock::new(),
        )
    }

    /// Runs the loop on a thread, as the session does.
    fn run_on_a_thread(
        task: AudioTask,
        cancel: CancellationToken,
    ) -> std::thread::JoinHandle<Result<(), AudioError>> {
        std::thread::spawn(move || task.run(cancel))
    }

    /// One packet, fresh, then what `after` says at every read.
    struct OneThen<F: FnMut() -> NextError + Send>(bool, F);

    impl<F: FnMut() -> NextError + Send> AudioSource for OneThen<F> {
        fn format(&self) -> AudioFormat {
            FORMAT
        }

        fn next(&mut self, _wait: Duration, out: &mut [f32]) -> Result<AudioPacket, NextError> {
            if std::mem::replace(&mut self.0, true) {
                std::thread::sleep(Duration::from_millis(5));
                return Err((self.1)());
            }
            out[..10].fill(0.0);
            Ok(AudioPacket {
                seq: 0,
                at_ns: crate::clock::now_ns(),
                discontinuity: false,
                samples: 10,
            })
        }
    }

    /// A sink whose send finds the connection gone.
    struct Broken;

    impl StreamSink for Broken {
        fn send(&self, _: Payload) -> Result<Sent, SendError> {
            Err(SendError::Broken(CloseReason::Local))
        }
    }

    fn task_of(source: impl AudioSource + 'static, sink: impl StreamSink + 'static) -> AudioTask {
        AudioTask::new(
            Box::new(source),
            Box::new(Pcm16::default()),
            Arc::new(sink),
            SessionClock::new(),
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_source_that_ends_is_the_loops_error_unless_it_was_cancelled() {
        // Nobody cancelled: the source's end is said.
        let end = run_on_a_thread(task(), CancellationToken::new())
            .join()
            .unwrap();
        assert!(matches!(end, Err(AudioError::Source(_))), "{end:?}");
        // The owner cancels in the read the source ends in: the cancel wins.
        let cancel = CancellationToken::new();
        let ends_under = OneThen(true, {
            let cancel = cancel.clone();
            move || {
                cancel.cancel();
                NextError::Closed(anyhow::anyhow!("ended"))
            }
        });
        let end = run_on_a_thread(task_of(ends_under, Discard), cancel)
            .join()
            .unwrap();
        assert!(end.is_ok(), "{end:?}");
    }

    #[test]
    fn a_broken_send_ends_the_loop() {
        let source = OneThen(false, || NextError::Empty);
        let cancel = CancellationToken::new();
        let end = run_on_a_thread(task_of(source, Broken), cancel.clone())
            .join()
            .unwrap();
        assert!(
            matches!(end, Err(AudioError::Broken(CloseReason::Local))),
            "{end:?}"
        );
        // The loop stops itself: what else runs is its owner's to end.
        assert!(!cancel.is_cancelled());
    }

    /// A send that breaks under the owner's cancel is the stop's: no
    /// failure.
    #[test]
    fn a_broken_send_under_cancel_ends_the_loop_cleanly() {
        struct BrokenCancelling(CancellationToken);
        impl StreamSink for BrokenCancelling {
            fn send(&self, _: Payload) -> Result<Sent, SendError> {
                self.0.cancel();
                Err(SendError::Broken(CloseReason::Local))
            }
        }
        let cancel = CancellationToken::new();
        let source = OneThen(false, || NextError::Empty);
        let sink = BrokenCancelling(cancel.clone());
        let end = run_on_a_thread(task_of(source, sink), cancel)
            .join()
            .unwrap();
        assert!(end.is_ok(), "{end:?}");
    }

    /// An encoder that refuses every packet, after cancelling the token it
    /// was given, when it was given one.
    struct Refusing(Option<CancellationToken>);

    impl AudioEncoder for Refusing {
        fn codec(&self) -> policy_proto::Codec {
            policy_proto::Codec::Pcm16
        }

        fn encode(&mut self, _: &[f32]) -> Result<bytes::Bytes, EncodeError> {
            if let Some(cancel) = &self.0 {
                cancel.cancel();
            }
            Err(EncodeError("out of memory".into()))
        }
    }

    #[test]
    fn an_encoder_that_refuses_ends_the_loop_unless_it_was_cancelled() {
        let refused_under = |cancelling: Option<CancellationToken>, cancel: CancellationToken| {
            let task = AudioTask::new(
                Box::new(OneThen(false, || NextError::Empty)),
                Box::new(Refusing(cancelling)),
                Arc::new(Discard),
                SessionClock::new(),
            );
            run_on_a_thread(task, cancel).join().unwrap()
        };
        // Nobody cancelled: the encoder's refusal is said, with its packet.
        let end = refused_under(None, CancellationToken::new());
        assert!(
            matches!(&end, Err(AudioError::Encode { seq: 0, error }) if error.0 == "out of memory"),
            "{end:?}"
        );
        // The owner cancels during the encode that fails: the cancel wins.
        let cancel = CancellationToken::new();
        let end = refused_under(Some(cancel.clone()), cancel);
        assert!(end.is_ok(), "{end:?}");
    }

    /// A source that has ended.
    struct Ended;

    impl AudioSource for Ended {
        fn format(&self) -> AudioFormat {
            FORMAT
        }

        fn next(&mut self, _wait: Duration, _out: &mut [f32]) -> Result<AudioPacket, NextError> {
            Err(NextError::Closed(anyhow::anyhow!("ended")))
        }
    }

    /// A source yielding the packets given, then ended.
    struct Scripted(std::collections::VecDeque<AudioPacket>);

    impl AudioSource for Scripted {
        fn format(&self) -> AudioFormat {
            FORMAT
        }

        fn next(&mut self, _wait: Duration, out: &mut [f32]) -> Result<AudioPacket, NextError> {
            let packet = self
                .0
                .pop_front()
                .ok_or_else(|| NextError::Closed(anyhow::anyhow!("scripted")))?;
            out[..packet.samples].fill(0.25);
            Ok(packet)
        }
    }

    /// Keeps the records the task reports.
    #[derive(Default)]
    struct Recorded(Mutex<Vec<CaptureRecord>>);

    impl AudioHooks for Recorded {
        fn on_capture(&self, capture: &CaptureRecord) {
            self.0.lock().unwrap().push(*capture);
        }
    }

    /// A sink that keeps what it is sent.
    #[derive(Default)]
    struct Kept(Mutex<Vec<Payload>>);

    impl StreamSink for Kept {
        fn send(&self, payload: Payload) -> Result<Sent, SendError> {
            let bytes = payload.data.len();
            self.0.lock().unwrap().push(payload);
            Ok(Sent { bytes })
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_packet_past_the_deadline_is_placed_then_skipped() {
        let now = crate::clock::now_ns();
        let packet = |seq, at_ns| AudioPacket {
            seq,
            at_ns,
            discontinuity: false,
            samples: 10,
        };
        let source = Scripted(
            [
                packet(0, now - 2 * SEND_DEADLINE.as_nanos() as i64),
                packet(2, now),
            ]
            .into(),
        );
        let sink = Arc::new(Kept::default());
        let task = AudioTask::new(
            Box::new(source),
            Box::new(Pcm16::default()),
            sink.clone(),
            SessionClock::new(),
        );
        let recorded = Arc::new(Recorded::default());
        let task = task.with_hooks(recorded.clone());
        let drain = std::thread::spawn(move || task.run(CancellationToken::new()));
        assert!(drain.join().unwrap().is_err());
        let sent = sink.0.lock().unwrap();
        assert_eq!(sent.iter().map(|p| p.seq).collect::<Vec<_>>(), [2]);
        // Both recorded, the stale one unencoded.
        let records = recorded.0.lock().unwrap();
        let encoded: Vec<_> = records
            .iter()
            .map(|r| (r.seq, r.encoded.is_some()))
            .collect();
        assert_eq!(encoded, [(0, false), (2, true)]);
        assert_eq!(records[1].at_ns, sent[0].at_ns);
        assert_eq!(
            records[1].encoded.map(|e| e.sent.bytes),
            Some(sent[0].data.len())
        );
    }

    #[test]
    fn exact_stamps_come_through_the_timeline_unchanged() {
        let mut timeline = Timeline::new(FORMAT);
        for k in 0..400 {
            let packet = buffer(k, k as i64 * 10, 10);
            assert_eq!(place(&mut timeline, &packet), packet.at_ns);
        }
    }

    #[test]
    fn a_hole_in_the_stamps_restarts_at_the_packets_stamp() {
        let mut timeline = Timeline::new(FORMAT);
        place(&mut timeline, &buffer(0, 0, 10));
        // 2 s of silence the device delivered nothing for: not lost.
        let after = buffer(1, 2_000, 10);
        assert_eq!(place(&mut timeline, &after), after.at_ns);
    }

    #[test]
    fn a_seq_gap_starts_a_segment() {
        let mut timeline = Timeline::new(FORMAT);
        place(&mut timeline, &buffer(0, 0, 10));
        // Packets 1 and 2 never came: 20 ms of samples the count cannot
        // place, so the segment restarts on packet 3's own stamp rather
        // than slewing 20 ms toward it.
        let after = buffer(3, 30, 10);
        assert_eq!(place(&mut timeline, &after), after.at_ns);
        let mut flagged = buffer(6, 60, 10);
        flagged.discontinuity = true;
        assert_eq!(place(&mut timeline, &flagged), flagged.at_ns);
    }
}
