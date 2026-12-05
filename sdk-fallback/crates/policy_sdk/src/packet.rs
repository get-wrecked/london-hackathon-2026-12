//! What a stream task hands the wire: a [`Packet`] per sample, to a
//! [`StreamSink`] chosen by the session. The tasks know nothing of the
//! transport; the sink knows nothing of ticks or timelines. Today's sink
//! maps a packet onto one QUIC uni stream, as `policy_proto` frames it; a
//! datagram sink is the next.

use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use policy_proto::{Codec, Sample, StreamId};

use crate::SendError;

/// One sample of a stream, as the task made it: `seq` its position (the
/// tick for video, with a gap per tick missed; the packet count for audio),
/// `at_ns` its instant on the capture clock (the tick's; the first sample's
/// placed by the timeline), `data` in `codec`, set by whoever encoded.
#[derive(Debug, Clone)]
pub struct Payload {
    pub seq: u64,
    pub at_ns: i64,
    pub codec: Codec,
    pub data: Bytes,
}

/// One wire unit, as a sink cuts it from a payload: the whole payload or
/// one fragment of it, under the stream it belongs to, with the payload's
/// position, instant and codec repeated on every fragment so each stands
/// alone. The datagram sink's; the stream sink sends payloads whole.
#[derive(Debug, Clone)]
pub struct Packet {
    pub stream_id: StreamId,
    pub payload_type: Codec,
    pub frag_index: u8,
    pub frag_count: u8,
    pub seq: u64,
    pub at_ns: i64,
    pub data: Bytes,
}

/// Where a stream task sends: bound to its stream by the session. Sends
/// run beside the task, each its own, so one that waits never delays the
/// next sample.
#[async_trait]
pub trait StreamSink: Send + Sync {
    /// Deliver `payload` within `deadline`; `Ok` carries its size on the
    /// wire. Past the deadline the send is abandoned ([`SendError::Late`]):
    /// a sample is worth what it says about now, and the next is fresher.
    /// The deadline is also the only bound on what is in flight — as many
    /// sends as start within one — which a sink may want to cap explicitly
    /// one day, refusing a send while too many are pending.
    async fn send(&self, payload: Payload, deadline: Duration) -> Result<usize, SendError>;
}

/// Today's sink: a payload becomes one `policy_proto` sample of the bound
/// stream on a QUIC uni stream of its own (see `policy_proto`'s stream
/// conventions), stamped through the session's wire offset.
pub(crate) struct QuicStreamSink {
    pub(crate) connection: quinn::Connection,
    pub(crate) stream: StreamId,
    pub(crate) offset: crate::clock::Offset,
}

impl QuicStreamSink {
    /// Send `sample` as stream `id`'s, to be delivered — acknowledged by
    /// the server — within `deadline`, the open (which waits on the
    /// server's stream credit) included. One that is not has its stream
    /// reset, which stops its retransmission and frees the stream, and is
    /// dropped ([`SendError::Late`]). `Ok` carries the sample's framed size.
    async fn send_sample(
        &self,
        id: StreamId,
        sample: &Sample,
        deadline: Duration,
    ) -> Result<usize, SendError> {
        let started = tokio::time::Instant::now();
        let mut stream = match tokio::time::timeout(deadline, self.connection.open_uni()).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(e)) => {
                return Err(SendError::Broken(format!(
                    "failed to open a sample stream: {e}"
                )));
            }
            Err(_) => return Err(SendError::Late),
        };
        let remaining = deadline.saturating_sub(started.elapsed());
        let deliver = async {
            id.write(&mut stream).await?;
            let bytes = policy_proto::write_framed(
                &mut stream,
                sample,
                policy_proto::MAX_FRAME_MESSAGE_SIZE,
            )
            .await?;
            stream.finish().map_err(std::io::Error::other)?;
            // Delivered once the server has acknowledged every byte and the FIN.
            stream.stopped().await.map_err(std::io::Error::other)?;
            Ok::<_, policy_proto::ProtoError>(bytes)
        };
        match tokio::time::timeout(remaining, deliver).await {
            Ok(Ok(bytes)) => Ok(bytes),
            Ok(Err(e)) => Err(SendError::Broken(format!("failed to send the sample: {e}"))),
            // Still ours: the reset reaches a frame the network is carrying.
            Err(_) => {
                stream.reset(0u32.into()).ok();
                Err(SendError::Late)
            }
        }
    }
}

#[async_trait]
impl StreamSink for QuicStreamSink {
    async fn send(&self, payload: Payload, deadline: Duration) -> Result<usize, SendError> {
        let Payload {
            seq,
            at_ns,
            codec,
            data,
        } = payload;
        let timestamp = self.offset.to_wire(at_ns);
        use policy_proto::Sample;
        let sample = match codec.modality() {
            policy_proto::ModalityKind::Video => Sample::VideoFrame(policy_proto::Frame {
                index: seq,
                timestamp,
                codec,
                data: data.to_vec(),
            }),
            policy_proto::ModalityKind::Audio => Sample::Audio(policy_proto::AudioChunk {
                index: seq,
                timestamp,
                codec,
                samples: pcm_samples(codec, &data),
            }),
        };
        self.send_sample(self.stream, &sample, deadline).await
    }
}

/// Full scale of a 16-bit sample, as `policy_proto` quantises.
const PCM16_SCALE: f32 = 32767.0;

/// `samples` as the bytes `codec` sends them: little-endian `f32` for
/// [`Codec::Pcm32`], little-endian `i16` for [`Codec::Pcm16`], what is
/// beyond full scale clamped.
pub fn pcm_bytes(codec: Codec, samples: &[f32]) -> Bytes {
    match codec {
        Codec::Pcm16 => samples
            .iter()
            .flat_map(|&s| ((s.clamp(-1.0, 1.0) * PCM16_SCALE).round() as i16).to_le_bytes())
            .collect(),
        _ => samples.iter().flat_map(|s| s.to_le_bytes()).collect(),
    }
}

/// [`pcm_bytes`] back, for the sample the stream sink builds.
fn pcm_samples(codec: Codec, bytes: &[u8]) -> Vec<f32> {
    match codec {
        Codec::Pcm16 => bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| f32::from(i16::from_le_bytes(*b)) / PCM16_SCALE)
            .collect(),
        _ => bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm32_bytes_round_trip() {
        let samples = [0.0, 0.5, -0.25, 1.5];
        assert_eq!(
            pcm_samples(Codec::Pcm32, &pcm_bytes(Codec::Pcm32, &samples)),
            samples
        );
    }

    #[test]
    fn pcm16_bytes_quantise_and_clamp_as_the_wire_does() {
        let bytes = pcm_bytes(Codec::Pcm16, &[0.0, 1.0, -1.0, 1.5, 0.5]);
        assert_eq!(bytes.len(), 10);
        let back = pcm_samples(Codec::Pcm16, &bytes);
        assert_eq!(back[0], 0.0);
        assert_eq!(back[1], 1.0);
        assert_eq!(back[2], -1.0);
        assert_eq!(back[3], 1.0);
        assert!((back[4] - 0.5).abs() < 1.0 / PCM16_SCALE);
    }
}
