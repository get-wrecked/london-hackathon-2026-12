//! The audio plane's producer: an [`AudioTask`] sends what an
//! [`AudioSource`] yields to the session's sink, each packet as one
//! sample — tens of milliseconds of samples, stamped on the same clock as
//! the frames by the [`Timeline`]: the backend's raw stamps fitted against
//! the sample count, so the jitter averages out and the device's own rate
//! shows. Nothing is cut, aligned or padded here: the server places a
//! chunk by its stamp and splices by count, and hears a lost or dropped
//! chunk as the gap the stamps show. One task per audio stream, the
//! session's from the bind to the close, draining on a thread of its own.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use policy_proto::Codec;
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::PumpStats;
use crate::packet::{Payload, StreamSink, pcm_bytes};

mod ring;
mod source;
mod timing;
pub use ring::{PushError, RingFeed, RingSource, depth, ring};
pub use source::{AudioFormat, AudioPacket, AudioSource, NextError};
use timing::Clock;

/// How long the drain waits on the source between looks at the cancel
/// token.
const WAIT: Duration = Duration::from_millis(10);

/// How long a packet's send may take before it is abandoned: a decision
/// period at the base model's cadence, by when the server has decided
/// without it.
const SEND_DEADLINE: Duration = Duration::from_millis(100);

/// Further from where the clock is, a stamp is not jitter: a hole (silence
/// a loopback delivered nothing for), or a step in the device's clock.
/// Inherited from the backends' snapping and loose; unmeasured.
const SNAP_THRESHOLD: Duration = Duration::from_millis(40);

/// What an audio task has done so far, read from outside it.
#[derive(Clone)]
pub struct AudioStats(Arc<Mutex<PumpStats>>);

impl AudioStats {
    pub fn snapshot(&self) -> PumpStats {
        *self.0.lock().unwrap()
    }
}

/// One audio stream's work: place each packet the source yields on the
/// capture clock, lay out the codec and send it to the sink, each send
/// beside the next read, at most a decision period of audio in flight.
pub struct AudioTask {
    source: Box<dyn AudioSource>,
    timeline: Timeline,
    codec: Codec,
    sink: Arc<dyn StreamSink>,
    stats: AudioStats,
    /// The one buffer the source fills: the ring's depth, no packet is larger.
    samples: Box<[f32]>,
}

impl AudioTask {
    /// A task over `source`, which must yield `format`, the stream's,
    /// sending in `codec` through `sink`.
    pub fn new(
        source: Box<dyn AudioSource>,
        format: AudioFormat,
        codec: Codec,
        sink: Arc<dyn StreamSink>,
    ) -> Self {
        Self {
            source,
            timeline: Timeline::new(format),
            codec,
            sink,
            stats: AudioStats(Arc::new(Mutex::new(PumpStats::default()))),
            samples: vec![0.0; depth(format)].into_boxed_slice(),
        }
    }

    pub fn stats(&self) -> AudioStats {
        self.stats.clone()
    }

    /// `samples` as the payload that goes out, placed at `at_ns` on the
    /// capture clock.
    fn payload(&self, seq: u64, at_ns: i64, samples: &[f32]) -> Payload {
        Payload {
            seq,
            at_ns,
            codec: self.codec,
            data: pcm_bytes(self.codec, samples),
        }
    }

    /// Send each packet the source yields within [`SEND_DEADLINE`], the
    /// sends as tasks on `runtime`, until `cancel` fires (`Ok`, seen
    /// within [`WAIT`]) or the source ends (`Err`, saying why). A send that
    /// finds the connection gone cancels `cancel` itself. Blocks: the
    /// caller's thread is the drain's.
    pub fn run(self, cancel: CancellationToken, runtime: Handle) -> anyhow::Result<()> {
        let sends = TaskTracker::new();
        let result = self.drain(&cancel, &runtime, &sends);
        sends.close();
        runtime.block_on(sends.wait());
        result
    }

    fn drain(
        mut self,
        cancel: &CancellationToken,
        handle: &Handle,
        sends: &TaskTracker,
    ) -> anyhow::Result<()> {
        while !cancel.is_cancelled() {
            self.stats.0.lock().unwrap().dropped = self.source.dropped();
            let packet = match self.source.next(WAIT, &mut self.samples) {
                Ok(packet) => packet,
                Err(NextError::Empty) => continue,
                Err(NextError::Closed(e)) => return Err(e),
            };
            let samples = &self.samples[..packet.samples];
            let at_ns = self.timeline.place(&packet, &self.stats.0);
            // Older than the deadline already: it would reach no decision in
            // time, and sent late it would move the lead up.
            if crate::clock::now_ns() - packet.at_ns > SEND_DEADLINE.as_nanos() as i64 {
                let mut stats = self.stats.0.lock().unwrap();
                stats.stale += 1;
                if stats.stale.is_power_of_two() {
                    log::warn!(
                        "audio: {} packets past the deadline on arrival so far, skipped",
                        stats.stale
                    );
                }
                continue;
            }
            // A 16-bit codec clamps beyond full scale: counted, said once per doubling.
            if self.codec == Codec::Pcm16 {
                let clipped = beyond_full_scale(samples);
                if clipped > 0 {
                    let mut stats = self.stats.0.lock().unwrap();
                    let before = stats.clipped;
                    stats.clipped += clipped;
                    if before.checked_next_power_of_two()
                        != stats.clipped.checked_next_power_of_two()
                        || before == 0
                    {
                        log::warn!(
                            "audio: {} samples beyond full scale so far, clamped on the wire",
                            stats.clipped
                        );
                    }
                }
            }
            let payload = self.payload(packet.seq, at_ns, samples);
            let sink = Arc::clone(&self.sink);
            let stats = self.stats.clone();
            let cancel = cancel.clone();
            sends.spawn_on(
                async move {
                    let outcome = sink.send(payload, SEND_DEADLINE).await;
                    let mut stats = stats.0.lock().unwrap();
                    if let Err(e) = stats.record(outcome) {
                        // Said once, under the lock: the others fail with it.
                        if !cancel.is_cancelled() {
                            cancel.cancel();
                            log::warn!("audio: {e}");
                        }
                    }
                },
                handle,
            );
        }
        Ok(())
    }
}

/// Where each packet falls on the capture clock: a [`Clock`] per contiguous
/// segment, fitting the backend's raw stamps against the sample count; a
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

    /// Where `packet`'s first sample falls, advancing the timeline past it.
    fn place(&mut self, packet: &AudioPacket, stats: &Mutex<PumpStats>) -> i64 {
        let channels = usize::from(self.format.channels).max(1);
        // A seq skipped: packets lost on the way, with nothing lost at the
        // device — counted, and a hole in the samples the count must not
        // paper over.
        let skipped = self.last_seq.is_some_and(|last| packet.seq > last + 1);
        if skipped && !packet.discontinuity {
            stats.lock().unwrap().lost += packet.seq - self.last_seq.unwrap() - 1;
        }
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
        stats.lock().unwrap().audio_skew_ppm = clock.skew_ppm();
        start
    }
}

/// How many of `samples` a 16-bit codec would clamp: those beyond ±1.0.
fn beyond_full_scale(samples: &[f32]) -> u64 {
    samples.iter().filter(|s| s.abs() > 1.0).count() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SendError;
    use policy_proto::NS_PER_MS;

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

    fn place(timeline: &mut Timeline, packet: &AudioPacket, stats: &Mutex<PumpStats>) -> i64 {
        timeline.place(packet, stats)
    }

    fn stats() -> Mutex<PumpStats> {
        Mutex::new(PumpStats::default())
    }

    /// A sink that takes everything.
    struct Discard;

    #[async_trait::async_trait]
    impl StreamSink for Discard {
        async fn send(&self, payload: Payload, _deadline: Duration) -> Result<usize, SendError> {
            Ok(payload.data.len())
        }
    }

    fn task(codec: Codec) -> AudioTask {
        AudioTask::new(Box::new(Ended), FORMAT, codec, Arc::new(Discard))
    }

    #[test]
    fn a_payload_is_the_buffer_placed_on_the_capture_clock_in_the_codec() {
        let payload = task(Codec::Pcm16).payload(7, 1_000_000 * NS_PER_MS, &[0.5; 10]);
        assert_eq!(
            (payload.seq, payload.at_ns, payload.codec),
            (7, 1_000_000 * NS_PER_MS, Codec::Pcm16)
        );
        assert_eq!(payload.data, pcm_bytes(Codec::Pcm16, &[0.5; 10]));
    }

    /// A source that has ended.
    struct Ended;

    impl AudioSource for Ended {
        fn next(&mut self, _wait: Duration, _out: &mut [f32]) -> Result<AudioPacket, NextError> {
            Err(NextError::Closed(anyhow::anyhow!("ended")))
        }
    }

    /// A source yielding the packets given, then ended.
    struct Scripted(std::collections::VecDeque<AudioPacket>);

    impl AudioSource for Scripted {
        fn next(&mut self, _wait: Duration, out: &mut [f32]) -> Result<AudioPacket, NextError> {
            let packet = self
                .0
                .pop_front()
                .ok_or_else(|| NextError::Closed(anyhow::anyhow!("scripted")))?;
            out[..packet.samples].fill(0.25);
            Ok(packet)
        }
    }

    /// A sink that keeps what it is sent.
    #[derive(Default)]
    struct Kept(Mutex<Vec<Payload>>);

    #[async_trait::async_trait]
    impl StreamSink for Kept {
        async fn send(&self, payload: Payload, _deadline: Duration) -> Result<usize, SendError> {
            let len = payload.data.len();
            self.0.lock().unwrap().push(payload);
            Ok(len)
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
        // Seq 1 never comes: counted lost only if the stale seq 0 was placed.
        let source = Scripted(
            [
                packet(0, now - 2 * SEND_DEADLINE.as_nanos() as i64),
                packet(2, now),
            ]
            .into(),
        );
        let sink = Arc::new(Kept::default());
        let task = AudioTask::new(Box::new(source), FORMAT, Codec::Pcm16, sink.clone());
        let stats = task.stats();
        let runtime = Handle::current();
        let drain = std::thread::spawn(move || task.run(CancellationToken::new(), runtime));
        assert!(drain.join().unwrap().is_err());
        let sent = sink.0.lock().unwrap();
        assert_eq!(sent.iter().map(|p| p.seq).collect::<Vec<_>>(), [2]);
        let stats = stats.0.lock().unwrap();
        assert_eq!((stats.stale, stats.lost, stats.sent), (1, 1, 1));
    }

    #[test]
    fn exact_stamps_come_through_the_timeline_unchanged() {
        let mut timeline = Timeline::new(FORMAT);
        let stats = stats();
        for k in 0..400 {
            let packet = buffer(k, k as i64 * 10, 10);
            assert_eq!(place(&mut timeline, &packet, &stats), packet.at_ns);
        }
        assert_eq!(stats.lock().unwrap().lost, 0);
    }

    #[test]
    fn a_hole_in_the_stamps_restarts_at_the_packets_stamp() {
        let mut timeline = Timeline::new(FORMAT);
        let stats = stats();
        place(&mut timeline, &buffer(0, 0, 10), &stats);
        // 2 s of silence the device delivered nothing for: not lost.
        let after = buffer(1, 2_000, 10);
        assert_eq!(place(&mut timeline, &after, &stats), after.at_ns);
        assert_eq!(stats.lock().unwrap().lost, 0);
    }

    #[test]
    fn a_seq_gap_without_a_discontinuity_is_counted_lost_and_starts_a_segment() {
        let mut timeline = Timeline::new(FORMAT);
        let stats = stats();
        place(&mut timeline, &buffer(0, 0, 10), &stats);
        // Packets 1 and 2 never came: 20 ms of samples the count cannot
        // place, so the segment restarts on packet 3's own stamp rather
        // than slewing 20 ms toward it.
        let after = buffer(3, 30, 10);
        assert_eq!(place(&mut timeline, &after, &stats), after.at_ns);
        assert_eq!(stats.lock().unwrap().lost, 2);
        let mut flagged = buffer(6, 60, 10);
        flagged.discontinuity = true;
        assert_eq!(place(&mut timeline, &flagged, &stats), flagged.at_ns);
        assert_eq!(stats.lock().unwrap().lost, 2);
    }

    #[test]
    fn samples_beyond_full_scale_are_counted_not_the_rest() {
        assert_eq!(beyond_full_scale(&[0.0, 1.0, -1.0, 0.999]), 0);
        assert_eq!(beyond_full_scale(&[1.0001, -7.0, 0.5, f32::INFINITY]), 3);
    }
}
