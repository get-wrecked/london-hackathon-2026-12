//! Lockstep: a session whose world advances only as the model decides, for
//! a host that can step its world a fixed tick at a time (a game on the
//! arcade SDK that declares `InitRequest.lockstep`). The server serves in
//! lockstep too: each decision waits for its window's frames, however long
//! they take, and the world waits for the decision.
//!
//! The session keeps a sim clock: frame `i` of the video stream is the
//! world `i` stream periods after the first frame, a whole number of ticks
//! each ([`ticks_per_frame`]), on the capture clock from the session's
//! start, and is sent once the world has ticked that far. After
//! each window's anchor frame the loop waits for the decision on it, and
//! places its states on the sim clock, from the anchor's stamp and the
//! model's delay, exactly as a paced session places them on the wall clock.
//! Each tick starts with what is due by its start, realized through the
//! sink; [`LockstepWorld::end_tick`] marks where one tick's actions end and
//! the next's begin.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::SendError;
use crate::input::ActionScheduler;
use crate::packet::StreamSink;
use crate::session::ActionsReceiver;
use crate::video::{H264Encoder, VideoFrame, VideoStats, encode_and_send};

/// How long a frame has to reach the server. The server waits for it, so
/// only a broken path takes this long.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

/// A world that steps a tick at a time.
pub trait LockstepWorld: Send + 'static {
    /// The actions realized through the session's sink since the last call
    /// are applied at the start of a tick of their own, the next to run.
    fn end_tick(&mut self);

    /// Run the ticks ended since the last step, at least one, and answer
    /// with the frame after the last of them, at the stream's format. An
    /// `Err` ends the session.
    fn step(&mut self) -> impl Future<Output = Result<VideoFrame, String>> + Send;
}

/// The sim clock: where the world is after `ticks` ticks past the first
/// frame's, `tick_hz` of them a second.
pub(crate) fn sim_ns(ticks: u64, tick_hz: u32) -> i64 {
    (i128::from(ticks) * 1_000_000_000 / i128::from(tick_hz)) as i64
}

/// The ticks between two frames of a stream of `rate` frames a second;
/// `None` unless they are a whole number, so that every frame is the world
/// exactly a period on from the last.
pub(crate) fn ticks_per_frame(tick_hz: u32, rate: u32) -> Option<u64> {
    (tick_hz != 0 && tick_hz.is_multiple_of(rate)).then(|| u64::from(tick_hz / rate))
}

/// Everything one lockstep loop runs on, from the session.
pub(crate) struct Lockstep<W> {
    pub world: W,
    pub tick_hz: u32,
    pub scheduler: ActionScheduler,
    pub steps: ActionsReceiver,
    pub sink: Arc<dyn StreamSink>,
    pub codec: policy_proto::Codec,
    pub encoder: Option<Arc<H264Encoder>>,
    pub ticks_per_frame: u64,
    /// Frames a decision's window holds: each `frames_per_decision`-th frame
    /// is an anchor, which waits for its decision.
    pub frames_per_decision: u64,
    pub stats: VideoStats,
    pub cancel: CancellationToken,
}

impl<W: LockstepWorld> Lockstep<W> {
    /// Step the world frame by frame and decision by decision until the
    /// connection ends (`Ok`) or the world fails (`Err`, which ends the
    /// session).
    pub(crate) async fn run(mut self) -> Result<(), String> {
        let origin = crate::clock::now_ns();
        let mut ticked = 0u64;
        for index in 0u64.. {
            let target = index * self.ticks_per_frame;
            // The first frame is one tick on, so it is the world's own
            // rather than whatever it showed before.
            if index == 0 {
                self.world.end_tick();
            }
            while ticked < target {
                self.scheduler
                    .advance_to(origin + sim_ns(ticked, self.tick_hz));
                self.world.end_tick();
                ticked += 1;
            }
            let frame = tokio::select! {
                _ = self.cancel.cancelled() => return Ok(()),
                frame = self.world.step() => frame?,
            };
            let at_ns = origin + sim_ns(target, self.tick_hz);
            if !self.send(index, at_ns, frame).await? {
                return Ok(());
            }
            if (index + 1) % self.frames_per_decision != 0 {
                continue;
            }
            // The anchor: the world waits for its decision.
            loop {
                let msg = tokio::select! {
                    _ = self.cancel.cancelled() => return Ok(()),
                    msg = self.steps.next() => msg,
                };
                let Some(msg) = msg else {
                    self.scheduler.abandon();
                    return Ok(());
                };
                let anchor = msg.anchor;
                self.scheduler.schedule_at(msg, at_ns);
                if anchor >= index {
                    break;
                }
            }
        }
        Ok(())
    }

    /// Encode and send frame `index`, stamped `at_ns`; `Ok(false)` once the
    /// connection is gone. The server waits for every frame, so one that
    /// did not go out is an `Err`: no decision would follow it.
    async fn send(&mut self, index: u64, at_ns: i64, frame: VideoFrame) -> Result<bool, String> {
        let sent = encode_and_send(
            index,
            at_ns,
            frame,
            Arc::clone(&self.sink),
            self.codec,
            self.encoder.clone(),
            SEND_TIMEOUT,
            None,
        )
        .await;
        let Some(outcome) = sent else {
            return Err(format!("frame {index} did not encode"));
        };
        let late = matches!(outcome, Err(SendError::Late));
        match self.stats.record(outcome) {
            Ok(()) if late => Err(format!(
                "frame {index} was not sent within {SEND_TIMEOUT:?}"
            )),
            Ok(()) => Ok(true),
            Err(e) => {
                log::info!("lockstep: {e}");
                Ok(false)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_is_a_whole_number_of_ticks() {
        assert_eq!(ticks_per_frame(60, 20), Some(3));
        assert_eq!(ticks_per_frame(60, 60), Some(1));
        assert_eq!(ticks_per_frame(60, 24), None);
        assert_eq!(ticks_per_frame(10, 20), None, "a frame with no tick");
        assert_eq!(ticks_per_frame(0, 20), None);
        // A frame's stamp is its tick's instant, for a period that is no
        // whole number of nanoseconds too.
        assert_eq!(sim_ns(3, 60), 50_000_000);
        assert_eq!(sim_ns(1, 60), 16_666_666);
    }
}
