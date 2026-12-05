//! What a stream task hands the wire: a [`Payload`] per sample, to a
//! [`StreamSink`] chosen by the session. The tasks know nothing of the
//! transport; the sink knows nothing of ticks or timelines, and decides
//! how a payload goes out. Today's sink puts a payload whole, as one
//! [`policy_proto::Packet`], on a QUIC uni stream of its own; a datagram
//! sink, fragmenting it, is the next.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use policy_proto::{PACKET_HEADER_LEN, Packet, StreamId};
use tokio::runtime::Handle;

use crate::{CloseReason, SendError};

/// One sample of a stream, as the task made it. The session stamps
/// `at_ns` on its clock: the tick's, or the first sample's placed by the
/// timeline; a host on the transport itself stamps as the wire wants.
pub use policy_proto::Payload;

/// What a sink put on the wire for one payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sent {
    /// The bytes written: the packet's header and the payload.
    pub bytes: usize,
}

/// Where a stream task sends: bound to its stream by the session. A send
/// returns once the payload is handed over, never waiting on the network,
/// so it never delays the next sample.
pub trait StreamSink: Send + Sync {
    /// Hand `payload` over to go out within the sink's deadline: a sample
    /// is worth what it says about now, and the next is fresher, so one
    /// that has not landed by then is abandoned. `Err` when the
    /// connection is over, with how it ended.
    fn send(&self, payload: Payload) -> Result<Sent, SendError>;
}

/// Today's sink: a payload becomes one packet of the bound stream on a
/// QUIC uni stream of its own (see `policy_proto`'s stream conventions),
/// delivered by a task on the runtime. The payload's stamp and buffer go
/// to the transport as they are.
pub(crate) struct QuicStreamSink {
    pub(crate) connection: quinn::Connection,
    pub(crate) runtime: Handle,
    pub(crate) stream: StreamId,
    /// How long a delivery has, from the send: the stream's, by modality
    /// ([`crate::SEND_FRAME_TIMEOUT`], [`crate::audio::SEND_DEADLINE`]).
    pub(crate) deadline: Duration,
    undelivered: Arc<Undelivered>,
}

/// A stream's samples not delivered so far, by why, for the warnings:
/// each said once per doubling, so a slow path or a refusing server shows
/// without flooding.
#[derive(Default)]
struct Undelivered {
    /// Abandoned at the deadline.
    late: AtomicU64,
    /// Stopped by the server before it had them whole.
    refused: AtomicU64,
    /// Failed on a connection that stands.
    failed: AtomicU64,
}

/// One more in `count`: its new total when that is a power of two.
fn doubled(count: &AtomicU64) -> Option<u64> {
    let count = count.fetch_add(1, Ordering::Relaxed) + 1;
    count.is_power_of_two().then_some(count)
}

impl QuicStreamSink {
    pub(crate) fn new(
        connection: quinn::Connection,
        runtime: Handle,
        stream: StreamId,
        deadline: Duration,
    ) -> Self {
        Self {
            connection,
            runtime,
            stream,
            deadline,
            undelivered: Arc::default(),
        }
    }
}

/// Deliver `packet` on a uni stream of `connection`'s own, acknowledged by
/// the server within `deadline`, the open (which waits on the server's
/// stream credit) included. One that is not has its stream reset, which
/// stops its retransmission and frees the stream, and is counted late. A
/// sample the server refuses is counted and dropped: a server that means
/// it closes the connection, which ends the session.
async fn deliver(
    connection: quinn::Connection,
    packet: Packet,
    deadline: Duration,
    undelivered: Arc<Undelivered>,
) {
    let id = packet.stream.0;
    let late = || {
        if let Some(n) = doubled(&undelivered.late) {
            log::warn!("{n} samples of stream {id} late so far, not delivered");
        }
    };
    let started = tokio::time::Instant::now();
    let mut stream = match tokio::time::timeout(deadline, connection.open_uni()).await {
        Ok(Ok(stream)) => stream,
        // The connection is over: the session hears it from its own end.
        Ok(Err(_)) => return,
        Err(_) => return late(),
    };
    let remaining = deadline.saturating_sub(started.elapsed());
    let header = packet.header();
    // A stream the server stopped before it had every byte and the FIN is
    // a sample it refused, said by the stop's code; a stop after it is not
    // seen.
    let refused = |e: quinn::WriteError| match e {
        quinn::WriteError::Stopped(code) => Ok(Some(code)),
        e => Err(Box::new(e) as Box<dyn std::error::Error + Send + Sync>),
    };
    let written = async {
        if let Err(e) = stream.write_all(&header).await {
            return refused(e);
        }
        if let Err(e) = stream.write_chunk(packet.data).await {
            return refused(e);
        }
        stream.finish()?;
        // Delivered once the server has acknowledged every byte and the FIN.
        Ok(stream.stopped().await?)
    };
    match tokio::time::timeout(remaining, written).await {
        Ok(Ok(None)) => {}
        Ok(Ok(Some(code))) => {
            if let Some(n) = doubled(&undelivered.refused) {
                log::warn!(
                    "{n} samples of stream {id} refused by the server so far (the last stopped with {code})"
                );
            }
        }
        Ok(Err(_)) if connection.close_reason().is_some() => {}
        Ok(Err(e)) => {
            if let Some(n) = doubled(&undelivered.failed) {
                log::warn!("{n} samples of stream {id} failed so far, the last: {e}");
            }
        }
        // Still ours: the reset reaches a sample the network is carrying.
        Err(_) => {
            stream.reset(0u32.into()).ok();
            late();
        }
    }
}

impl StreamSink for QuicStreamSink {
    fn send(&self, payload: Payload) -> Result<Sent, SendError> {
        if let Some(e) = self.connection.close_reason() {
            return Err(SendError::Broken(CloseReason::from_error(&e)));
        }
        let Payload {
            seq,
            at_ns,
            codec,
            data,
        } = payload;
        let bytes = PACKET_HEADER_LEN + data.len();
        let packet = Packet::whole(self.stream, codec, seq, at_ns, data);
        // The task holds the connection: a delivery in flight keeps it
        // open past the halves, for its deadline at most.
        self.runtime.spawn(deliver(
            self.connection.clone(),
            packet,
            self.deadline,
            Arc::clone(&self.undelivered),
        ));
        Ok(Sent { bytes })
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use policy_proto::Codec;

    use super::*;
    use crate::testing::connected;

    fn sink(connection: quinn::Connection, stream: StreamId) -> QuicStreamSink {
        QuicStreamSink::new(
            connection,
            Handle::current(),
            stream,
            Duration::from_secs(5),
        )
    }

    #[tokio::test]
    async fn a_payload_crosses_a_quic_stream_as_one_packet() {
        let (client, server) = connected().await;
        let payload = Payload {
            seq: 9,
            at_ns: 123_456,
            codec: Codec::H264,
            data: Bytes::from_static(b"frame"),
        };
        let sent = sink(client, StreamId(2)).send(payload).unwrap();
        assert_eq!(sent.bytes, PACKET_HEADER_LEN + 5);
        let mut stream = server.accept_uni().await.unwrap();
        assert_eq!(
            Packet::read(&mut stream, 1024).await.unwrap(),
            Packet::whole(
                StreamId(2),
                Codec::H264,
                9,
                123_456,
                Bytes::from_static(b"frame"),
            )
        );
    }

    /// The server stops a sample's stream part-way and keeps the
    /// connection: the sample is counted refused, and the stream's sends
    /// go on.
    #[tokio::test]
    async fn a_sample_the_server_stops_is_counted_refused_and_sends_go_on() {
        let (client, server) = connected().await;
        let sink = sink(client, StreamId(0));
        let payload = |len| Payload {
            seq: 0,
            at_ns: 0,
            codec: Codec::Rgb24,
            data: Bytes::from(vec![0u8; len]),
        };
        // More than one flight: the stop lands before the last byte.
        sink.send(payload(4 * 1024 * 1024)).unwrap();
        let mut stream = server.accept_uni().await.unwrap();
        Packet::read_header(&mut stream).await.unwrap();
        stream.stop(7u32.into()).unwrap();
        let refused = async {
            while sink.undelivered.refused.load(Ordering::Relaxed) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), refused)
            .await
            .expect("counted refused");
        assert!(sink.send(payload(1)).is_ok());
    }

    #[tokio::test]
    async fn a_send_on_a_closed_connection_is_broken_with_how_it_ended() {
        let (client, server) = connected().await;
        server.close(0u32.into(), b"bye");
        client.closed().await;
        let payload = Payload {
            seq: 0,
            at_ns: 0,
            codec: Codec::Rgb24,
            data: Bytes::from_static(b"x"),
        };
        let sent = sink(client, StreamId(0)).send(payload);
        assert!(
            matches!(&sent, Err(SendError::Broken(CloseReason::Peer { reason, .. })) if reason == "bye"),
            "{sent:?}"
        );
    }
}
