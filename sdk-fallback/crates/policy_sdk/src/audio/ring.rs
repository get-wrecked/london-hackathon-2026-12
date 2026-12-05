//! The SDK's audio source: a ring the device's callback pushes into. Two
//! lock-free SPSC queues, one of sample bytes and one of packet headers, so
//! a push is one copy of the API's buffer with no allocation and no lock,
//! which a real-time callback requires; the drain polls.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};

use super::{AudioFormat, AudioPacket, AudioSource, NextError};

/// How much audio the ring holds: the FFI's queue today, well past a stall.
const DEPTH: Duration = Duration::from_millis(640);

/// Under the smallest packet any API delivers: what sizes the header ring.
const MIN_PACKET: Duration = Duration::from_micros(500);

/// How long the drain sleeps between looks: the timer's floor.
const POLL: Duration = Duration::from_millis(1);

#[derive(Clone, Copy)]
enum Header {
    Packet(AudioPacket),
    /// The feed's last word, behind its last packet: nothing more will come.
    Ended,
}

struct Shared {
    /// The drain is gone: pushes are refused.
    closed: AtomicBool,
    /// Packets refused for lack of room.
    dropped: AtomicU64,
}

/// Why a push took nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushError {
    /// No room: the packet is dropped and counted; its `seq` still advances.
    Full,
    /// The session has ended.
    Closed,
}

/// The ring's producer, the device callback's: one per ring, `Send`,
/// not `Clone`. Dropped, it ends the source.
pub struct RingFeed {
    samples: HeapProd<u8>,
    headers: HeapProd<Header>,
    frame_bytes: usize,
    seq: u64,
    shared: Arc<Shared>,
}

/// The ring's consumer: what the session drains. Dropped, it closes the
/// ring to the feed.
pub struct RingSource {
    samples: HeapCons<u8>,
    headers: HeapCons<Header>,
    shared: Arc<Shared>,
}

/// How many interleaved samples a ring in `format` holds: no packet out of
/// it is larger.
pub fn depth(format: AudioFormat) -> usize {
    let frames = (DEPTH.as_secs_f64() * f64::from(format.sample_rate)).ceil() as usize;
    (frames * usize::from(format.channels.max(1))).max(1)
}

/// A ring in `format`, the stream's: the source to bind, the feed to push
/// through. Nothing allocates after this.
pub fn ring(format: AudioFormat) -> (RingSource, RingFeed) {
    // One header slot beyond the packets: the end's.
    let headers = (DEPTH.as_nanos() / MIN_PACKET.as_nanos()) as usize + 1;
    let (samples_in, samples_out) = HeapRb::<u8>::new(depth(format) * 4).split();
    let (headers_in, headers_out) = HeapRb::<Header>::new(headers.max(2)).split();
    let shared = Arc::new(Shared {
        closed: AtomicBool::new(false),
        dropped: AtomicU64::new(0),
    });
    (
        RingSource {
            samples: samples_out,
            headers: headers_out,
            shared: Arc::clone(&shared),
        },
        RingFeed {
            samples: samples_in,
            headers: headers_in,
            frame_bytes: usize::from(format.channels.max(1)) * 4,
            seq: 0,
            shared,
        },
    )
}

impl RingFeed {
    /// Offer one packet: `samples` the bytes of interleaved `f32` in the
    /// stream's format, native-endian, whole frames, the API's buffer as
    /// lent, copied before this returns; `at_ns` when its first sample was
    /// captured; `discontinuity` when samples were lost before it. Taken
    /// whole or refused whole. Never blocks, never allocates, takes no lock.
    pub fn push(
        &mut self,
        at_ns: i64,
        discontinuity: bool,
        samples: &[u8],
    ) -> Result<(), PushError> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err(PushError::Closed);
        }
        debug_assert_eq!(samples.len() % self.frame_bytes, 0, "a partial frame");
        let samples = &samples[..samples.len() - samples.len() % self.frame_bytes];
        let seq = self.seq;
        self.seq += 1;
        // One header slot stays for the last word.
        if self.samples.vacant_len() < samples.len() || self.headers.vacant_len() <= 1 {
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            return Err(PushError::Full);
        }
        // The samples first, then the header: the drain pops the header first.
        let written = self.samples.push_slice(samples);
        debug_assert_eq!(written, samples.len());
        let _ = self.headers.try_push(Header::Packet(AudioPacket {
            seq,
            at_ns,
            discontinuity,
            samples: samples.len() / 4,
        }));
        Ok(())
    }
}

impl Drop for RingFeed {
    fn drop(&mut self) {
        let _ = self.headers.try_push(Header::Ended);
    }
}

impl AudioSource for RingSource {
    fn next(&mut self, wait: Duration, out: &mut [f32]) -> Result<AudioPacket, NextError> {
        let deadline = Instant::now() + wait;
        loop {
            match self.headers.try_pop() {
                Some(Header::Packet(packet)) => {
                    if packet.samples > out.len() {
                        return Err(NextError::Closed(anyhow::anyhow!(
                            "a packet of {} samples for a buffer of {}; the ring holds {}",
                            packet.samples,
                            out.len(),
                            self.samples.capacity().get() / 4
                        )));
                    }
                    let read = self
                        .samples
                        .pop_slice(bytemuck::cast_slice_mut(&mut out[..packet.samples]));
                    debug_assert_eq!(read, packet.samples * 4);
                    return Ok(packet);
                }
                Some(Header::Ended) => {
                    return Err(NextError::Closed(anyhow::anyhow!(
                        "the audio feed was dropped"
                    )));
                }
                None => {}
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(NextError::Empty);
            }
            std::thread::sleep(POLL.min(deadline - now));
        }
    }

    fn dropped(&self) -> u64 {
        self.shared.dropped.load(Ordering::Relaxed)
    }
}

impl Drop for RingSource {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FORMAT: AudioFormat = AudioFormat {
        sample_rate: 1_000,
        channels: 2,
    };

    fn packet(seq: u64, frames: usize) -> Vec<f32> {
        (0..frames * 2)
            .map(|i| seq as f32 + i as f32 / 1e3)
            .collect()
    }

    fn push(
        feed: &mut RingFeed,
        at_ns: i64,
        discontinuity: bool,
        samples: &[f32],
    ) -> Result<(), PushError> {
        feed.push(at_ns, discontinuity, bytemuck::cast_slice(samples))
    }

    fn out() -> Vec<f32> {
        vec![0.0; depth(FORMAT)]
    }

    #[test]
    fn packets_come_out_as_they_went_in() {
        let (mut source, mut feed) = ring(FORMAT);
        for seq in 0..3 {
            push(&mut feed, seq as i64 * 10, seq == 1, &packet(seq, 7)).unwrap();
        }
        let mut out = out();
        for seq in 0..3 {
            let p = source.next(Duration::ZERO, &mut out).unwrap();
            assert_eq!(
                (p.seq, p.at_ns, p.discontinuity, p.samples),
                (seq, seq as i64 * 10, seq == 1, 14)
            );
            assert_eq!(out[..14], packet(seq, 7));
        }
        assert!(matches!(
            source.next(Duration::ZERO, &mut out),
            Err(NextError::Empty)
        ));
    }

    #[test]
    fn a_packet_with_no_room_is_dropped_whole_and_its_seq_advances() {
        let (mut source, mut feed) = ring(FORMAT);
        // 640 ms at 1 kHz stereo is 1280 samples of room.
        push(&mut feed, 0, false, &packet(0, 600)).unwrap();
        assert_eq!(
            push(&mut feed, 1, false, &packet(1, 100)),
            Err(PushError::Full)
        );
        push(&mut feed, 2, false, &packet(2, 10)).unwrap();
        assert_eq!(source.dropped(), 1);
        let mut out = out();
        let p = source.next(Duration::ZERO, &mut out).unwrap();
        assert_eq!((p.seq, p.samples), (0, 1200));
        let p = source.next(Duration::ZERO, &mut out).unwrap();
        assert_eq!((p.seq, p.samples), (2, 20));
    }

    #[test]
    fn the_header_ring_holds_its_count_of_packets_and_the_end() {
        let (mut source, mut feed) = ring(FORMAT);
        // 640 ms of 0.5 ms packets, empty so the samples never bind.
        for _ in 0..1280 {
            push(&mut feed, 0, false, &[]).unwrap();
        }
        assert_eq!(push(&mut feed, 0, false, &[]), Err(PushError::Full));
        drop(feed);
        let mut out = out();
        for _ in 0..1280 {
            assert!(source.next(Duration::ZERO, &mut out).is_ok());
        }
        assert!(matches!(
            source.next(Duration::ZERO, &mut out),
            Err(NextError::Closed(_))
        ));
    }

    #[test]
    fn the_ring_wraps_without_mixing_packets() {
        let (mut source, mut feed) = ring(FORMAT);
        let mut out = out();
        // 500 frames in, 500 out, many times over a 640-frame ring.
        for seq in 0..50u64 {
            push(&mut feed, 0, false, &packet(seq, 500)).unwrap();
            let p = source.next(Duration::ZERO, &mut out).unwrap();
            assert_eq!((p.seq, p.samples), (seq, 1000));
            assert_eq!(out[..1000], packet(seq, 500));
        }
    }

    #[test]
    fn a_buffer_too_small_for_the_packet_ends_the_source() {
        let (mut source, mut feed) = ring(FORMAT);
        push(&mut feed, 0, false, &packet(0, 7)).unwrap();
        let mut out = [0.0; 4];
        assert!(matches!(
            source.next(Duration::ZERO, &mut out),
            Err(NextError::Closed(_))
        ));
    }

    #[test]
    fn the_feed_dropped_ends_the_source_after_what_it_left() {
        let (mut source, mut feed) = ring(FORMAT);
        push(&mut feed, 0, false, &packet(0, 4)).unwrap();
        drop(feed);
        let mut out = out();
        assert!(source.next(Duration::ZERO, &mut out).is_ok());
        assert!(matches!(
            source.next(Duration::ZERO, &mut out),
            Err(NextError::Closed(_))
        ));
    }

    #[test]
    fn the_source_dropped_closes_the_feed() {
        let (source, mut feed) = ring(FORMAT);
        drop(source);
        assert_eq!(
            push(&mut feed, 0, false, &packet(0, 4)),
            Err(PushError::Closed)
        );
    }

    #[test]
    fn nothing_pushed_is_lost_at_the_feeds_end_across_threads() {
        let (mut source, mut feed) = ring(FORMAT);
        let producer = std::thread::spawn(move || {
            for seq in 0..1_000u64 {
                let _ = push(&mut feed, seq as i64, false, &packet(seq, 3));
            }
        });
        let mut out = out();
        let mut taken = 0u64;
        loop {
            match source.next(Duration::from_millis(50), &mut out) {
                Ok(_) => taken += 1,
                Err(NextError::Empty) => continue,
                Err(NextError::Closed(_)) => break,
            }
        }
        producer.join().unwrap();
        assert_eq!(taken + source.dropped(), 1_000);
    }

    #[test]
    fn next_waits_its_wait_when_nothing_comes() {
        let (mut source, _feed) = ring(FORMAT);
        let mut out = out();
        let started = Instant::now();
        assert!(matches!(
            source.next(Duration::from_millis(5), &mut out),
            Err(NextError::Empty)
        ));
        assert!(started.elapsed() >= Duration::from_millis(5));
    }
}
