//! The sample plane's wire unit: one [`Packet`] per client-opened uni
//! stream — its header, the payload bytes untouched, then FIN — and, one
//! day, per datagram, where a payload too large for one is cut into
//! fragments that each carry the header. The header is fixed-layout,
//! big-endian, [`PACKET_HEADER_LEN`] bytes:
//!
//! | bytes | field |
//! |-------|-------|
//! | 0     | the [`StreamId`] |
//! | 1     | the [`Codec`], as its wire byte |
//! | 2–3   | `frag_index`: `u16` |
//! | 4–5   | `frag_count`: `u16` |
//! | 6–13  | `seq`: `u64` |
//! | 14–21 | `at`: `i64` |
//!
//! No length word: on a stream the FIN bounds the payload, under the
//! modality's cap; in a datagram, the datagram does. No bincode either:
//! the payload is the codec's bytes as the sender had them, so a sender
//! writes the header and hands the payload's buffer to the transport.

use bytes::Bytes;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::{Codec, ProtoError, StreamId};

pub const PACKET_HEADER_LEN: usize = 22;

/// One sample of a stream, whole, between whoever encoded it and the
/// wire: `seq` its position (a frame's tick, with a gap per tick missed;
/// an audio capture's count), `at_ns` its instant on the client's clock,
/// in nanoseconds since the Unix epoch ([`crate::ns_since_epoch`]),
/// `data` in `codec`. A transport carries it as one [`Packet`], or as
/// several.
#[derive(Debug, Clone)]
pub struct Payload {
    pub seq: u64,
    pub at_ns: i64,
    pub codec: Codec,
    pub data: Bytes,
}

/// One sample of a stream, or one fragment of it, as it crosses the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub stream: StreamId,
    /// How `data` holds the sample: one of the codecs the stream offers.
    pub codec: Codec,
    /// This fragment's place among `frag_count`: a whole payload is 0 of 1,
    /// which is all a stream carries.
    pub frag_index: u16,
    pub frag_count: u16,
    /// The sample's position: a frame's tick ([`crate::Frame::index`]), an
    /// audio capture's count ([`crate::AudioChunk::index`]).
    pub seq: u64,
    /// The sample's instant on the client's clock, in nanoseconds since
    /// the Unix epoch ([`crate::ns_since_epoch`]).
    pub at: i64,
    pub data: Bytes,
}

impl Packet {
    /// `data` whole, as the one packet of a sample of `stream`.
    pub fn whole(stream: StreamId, codec: Codec, seq: u64, at: i64, data: Bytes) -> Self {
        Self {
            stream,
            codec,
            frag_index: 0,
            frag_count: 1,
            seq,
            at,
            data,
        }
    }

    /// The header's bytes.
    pub fn header(&self) -> [u8; PACKET_HEADER_LEN] {
        let mut h = [0u8; PACKET_HEADER_LEN];
        h[0] = self.stream.0;
        h[1] = self.codec as u8;
        h[2..4].copy_from_slice(&self.frag_index.to_be_bytes());
        h[4..6].copy_from_slice(&self.frag_count.to_be_bytes());
        h[6..14].copy_from_slice(&self.seq.to_be_bytes());
        h[14..22].copy_from_slice(&self.at.to_be_bytes());
        h
    }

    /// The packet a header describes, its payload still empty. A codec byte
    /// the protocol does not know, a fragment count of zero or an index
    /// past the count are refused by name.
    pub fn from_header(h: &[u8; PACKET_HEADER_LEN]) -> Result<Self, ProtoError> {
        let codec = Codec::from_u8(h[1]).ok_or(ProtoError::UnknownCodec(h[1]))?;
        let frag_index = u16::from_be_bytes([h[2], h[3]]);
        let frag_count = u16::from_be_bytes([h[4], h[5]]);
        if frag_count == 0 || frag_index >= frag_count {
            return Err(ProtoError::BadFragment {
                index: frag_index,
                count: frag_count,
            });
        }
        Ok(Self {
            stream: StreamId(h[0]),
            codec,
            frag_index,
            frag_count,
            seq: u64::from_be_bytes(h[6..14].try_into().expect("8 bytes")),
            at: i64::from_be_bytes(h[14..22].try_into().expect("8 bytes")),
            data: Bytes::new(),
        })
    }

    /// Write the packet: header, then payload. `Ok` carries the bytes
    /// written. A transport that takes the payload's buffer as is (quinn's
    /// `write_chunk`) writes [`Self::header`] itself instead.
    pub async fn write<W: AsyncWrite + Unpin>(&self, writer: &mut W) -> Result<usize, ProtoError> {
        writer.write_all(&self.header()).await?;
        writer.write_all(&self.data).await?;
        writer.flush().await?;
        Ok(PACKET_HEADER_LEN + self.data.len())
    }

    /// Read the one packet a stream carries: its header, then the payload
    /// ([`Self::read_header`], then [`Self::read_payload`]).
    pub async fn read<R: AsyncRead + Unpin>(reader: &mut R, cap: u32) -> Result<Self, ProtoError> {
        Self::read_header(reader)
            .await?
            .read_payload(reader, cap)
            .await
    }

    /// The header off a stream, its payload still to read: enough to route
    /// the packet by its stream. An io error, EOF inside the header
    /// included, means the stream is gone.
    pub async fn read_header<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Self, ProtoError> {
        let mut header = [0u8; PACKET_HEADER_LEN];
        reader.read_exact(&mut header).await?;
        Self::from_header(&header)
    }

    /// The payload after the header, up to the stream's end, at most `cap`
    /// bytes ([`ProtoError::TooLarge`] past it). A fragment is refused: a
    /// stream carries a payload whole ([`ProtoError::BadFragment`]).
    pub async fn read_payload<R: AsyncRead + Unpin>(
        mut self,
        reader: &mut R,
        cap: u32,
    ) -> Result<Self, ProtoError> {
        if self.frag_count != 1 {
            return Err(ProtoError::BadFragment {
                index: self.frag_index,
                count: self.frag_count,
            });
        }
        // Grow into the payload: the cap is a bound to check against, not
        // a size to reserve, and `Bytes` keeps whatever is reserved for the
        // sample's life.
        let mut data = Vec::new();
        reader
            .take(u64::from(cap) + 1)
            .read_to_end(&mut data)
            .await?;
        if data.len() > cap as usize {
            return Err(ProtoError::TooLarge(cap.saturating_add(1)));
        }
        self.data = Bytes::from(data);
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet() -> Packet {
        Packet::whole(
            StreamId(3),
            Codec::H264,
            0x0102_0304_0506_0708,
            -5,
            Bytes::from_static(b"hello"),
        )
    }

    #[tokio::test]
    async fn a_packet_round_trips_with_every_field() {
        for (codec, data) in [
            (Codec::Rgb24, vec![1, 2, 3]),
            (Codec::H264, vec![0, 0, 0, 1]),
            (Codec::Pcm32, vec![0; 8]),
            (Codec::Pcm16, vec![]),
        ] {
            let sent = Packet::whole(
                StreamId(7),
                codec,
                42,
                1_700_000_000_000_000_000,
                data.into(),
            );
            let mut wire = Vec::new();
            let written = sent.write(&mut wire).await.unwrap();
            assert_eq!(written, wire.len());
            assert_eq!(wire.len(), PACKET_HEADER_LEN + sent.data.len());
            let read = Packet::read(&mut wire.as_slice(), 1024).await.unwrap();
            assert_eq!(read, sent);
        }
    }

    #[test]
    fn the_header_is_the_documented_layout() {
        let h = packet().header();
        assert_eq!(&h[0..2], &[3, Codec::H264 as u8]);
        assert_eq!(&h[2..6], &[0, 0, 0, 1]);
        assert_eq!(&h[6..14], &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(&h[14..22], &(-5i64).to_be_bytes());
        assert_eq!(Codec::from_u8(h[1]), Some(Codec::H264));
    }

    #[test]
    fn a_header_names_what_it_refuses() {
        let mut h = packet().header();
        h[1] = 0xff;
        assert!(matches!(
            Packet::from_header(&h),
            Err(ProtoError::UnknownCodec(0xff))
        ));
        let mut h = packet().header();
        h[4..6].copy_from_slice(&0u16.to_be_bytes());
        assert!(matches!(
            Packet::from_header(&h),
            Err(ProtoError::BadFragment { index: 0, count: 0 })
        ));
        let mut h = packet().header();
        h[2..4].copy_from_slice(&2u16.to_be_bytes());
        h[4..6].copy_from_slice(&2u16.to_be_bytes());
        assert!(matches!(
            Packet::from_header(&h),
            Err(ProtoError::BadFragment { index: 2, count: 2 })
        ));
    }

    #[tokio::test]
    async fn a_stream_carries_a_payload_whole_and_under_its_cap() {
        let mut fragment = packet();
        fragment.frag_count = 2;
        let mut wire = Vec::new();
        fragment.write(&mut wire).await.unwrap();
        assert!(matches!(
            Packet::read(&mut wire.as_slice(), 1024).await,
            Err(ProtoError::BadFragment { index: 0, count: 2 })
        ));
        let mut wire = Vec::new();
        packet().write(&mut wire).await.unwrap();
        assert!(matches!(
            Packet::read(&mut wire.as_slice(), 4).await,
            Err(ProtoError::TooLarge(5))
        ));
        assert!(matches!(
            Packet::read(&mut wire[..10].as_ref(), 1024).await,
            Err(ProtoError::Io(_))
        ));
    }
}
