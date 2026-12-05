//! The reliable transport: the dial and handshake of the realtime one
//! ([`super::connect`]), then nothing lost in either direction. A
//! [`Sender`] whose send returns once the server has the whole sample,
//! and a [`Receiver`] that reads every step, in order. For a host whose
//! world waits on the model: it must be served by a server that sends its
//! steps this way. The two are matched out of band; the connection does
//! not say which the server is, and a host on the wrong transport sees no
//! step.

use std::error::Error;

use bytes::{Buf, BytesMut};
use policy_proto::{PACKET_HEADER_LEN, Packet, ProtoError, StreamId};

pub use super::RecvError;
use super::{SessionSpec, Step, handshake};
use crate::SendError;
use crate::packet::Payload;
use crate::session::{CloseReason, ConnectError, Target};

/// A bound on a step's length prefix, to tell a broken stream from a
/// step: the server's own cap is far under it.
const STEP_FRAME_CAP: usize = 1024 * 1024;

/// One session, connected: what the server declared, and the two halves
/// of the connection.
pub struct Connection {
    pub spec: SessionSpec,
    pub sender: Sender,
    pub receiver: Receiver,
}

/// Dial `target` once and complete the handshake, as [`super::connect`]
/// does, for the reliable transport's two halves.
pub async fn connect(target: &Target) -> Result<Connection, ConnectError> {
    let (spec, connection) = handshake(target).await?;
    Ok(Connection {
        spec,
        sender: Sender {
            connection: connection.clone(),
        },
        receiver: Receiver::over(connection),
    })
}

/// The sending half: samples out, each delivered, and the close. Cheap to
/// clone; the connection ends when the last clone and the [`Receiver`]
/// are gone, closed by the transport with no reason.
#[derive(Clone)]
pub struct Sender {
    connection: quinn::Connection,
}

impl Sender {
    /// Deliver `payload` on `stream`, as one packet on a QUIC stream of
    /// its own: returns once the server has acknowledged all of it, with
    /// its size on the wire. There is no deadline: one is the caller's,
    /// and a send that is dropped resets its stream, so the server never
    /// takes a cut sample for a whole one.
    pub async fn send(&self, stream: StreamId, payload: Payload) -> Result<usize, SendError> {
        let broken =
            |what: &str, e: &dyn Error| SendError::broken(&self.connection, format!("{what}: {e}"));
        let Payload {
            seq,
            at_ns,
            codec,
            data,
        } = payload;
        let packet = Packet::whole(stream, codec, seq, at_ns, data);
        let bytes = PACKET_HEADER_LEN + packet.data.len();
        let opened = self.connection.open_uni().await;
        let mut sending = Sending(Some(
            opened.map_err(|e| broken("failed to open a sample stream", &e))?,
        ));
        let out = sending.0.as_mut().expect("just opened");
        out.write_all(&packet.header())
            .await
            .map_err(|e| broken("failed to send the sample", &e))?;
        out.write_chunk(packet.data)
            .await
            .map_err(|e| broken("failed to send the sample", &e))?;
        out.finish()
            .map_err(|e| broken("failed to send the sample", &e))?;
        // Delivered once the server has acknowledged every byte and the
        // FIN. A stream the server stopped is a sample it refused: its
        // connection ends with it.
        match out.stopped().await {
            Ok(None) => {}
            Ok(Some(code)) => {
                return Err(SendError::broken(
                    &self.connection,
                    format!("the server refused the sample (stream stopped with {code})"),
                ));
            }
            Err(e) => return Err(broken("failed to send the sample", &e)),
        }
        sending.0 = None;
        Ok(bytes)
    }

    /// Close the connection with an application reason
    /// ([`policy_proto::close`]), ending the session.
    pub fn close(&self, reason: &[u8]) {
        self.connection.close(0u32.into(), reason);
    }

    /// How the connection ended, `None` while it stands.
    pub fn close_reason(&self) -> Option<CloseReason> {
        self.connection
            .close_reason()
            .as_ref()
            .map(CloseReason::from_error)
    }

    /// Resolves once the connection has closed, by either side, with how.
    pub async fn closed(&self) -> CloseReason {
        CloseReason::from_error(&self.connection.closed().await)
    }
}

/// A sample's stream while it is being sent: reset if the send is given
/// up, since a stream that is only dropped is finished where it stands.
struct Sending(Option<quinn::SendStream>);

impl Drop for Sending {
    fn drop(&mut self) {
        if let Some(stream) = &mut self.0 {
            stream.reset(0u32.into()).ok();
        }
    }
}

/// The receiving half: the model's steps, every one and in order, read
/// off the one stream the server sends them on — not `Clone`, and read
/// through `&mut`: two readers would split the steps between them.
pub struct Receiver {
    connection: quinn::Connection,
    /// The server's stream, once it has opened it, with its first step.
    stream: Option<quinn::RecvStream>,
    /// What has been read of the next step's frame.
    frame: BytesMut,
}

impl Receiver {
    fn over(connection: quinn::Connection) -> Self {
        Self {
            connection,
            stream: None,
            frame: BytesMut::new(),
        }
    }

    /// The next step: a 4-byte big-endian length, then that many bytes of
    /// the step. A wait that is dropped (a timeout's, a `select!`'s) loses
    /// nothing: what was read of a frame is kept for the next call.
    pub async fn recv(&mut self) -> Result<Step, RecvError> {
        let closed = |e: &quinn::ConnectionError| RecvError::Closed(CloseReason::from_error(e));
        let broken = |what: &str| RecvError::Protocol(ProtoError::Io(std::io::Error::other(what)));
        loop {
            if let Some(msg) = self.framed()? {
                return Ok(Step {
                    anchor: msg.anchor,
                    anchor_at: msg.anchor_at,
                    slack: msg.slack,
                    states: msg.states,
                });
            }
            let stream = match &mut self.stream {
                Some(stream) => stream,
                None => {
                    let accepted = self.connection.accept_uni().await;
                    self.stream.insert(accepted.map_err(|e| closed(&e))?)
                }
            };
            match stream.read_chunk(usize::MAX, true).await {
                Ok(Some(chunk)) => self.frame.extend_from_slice(&chunk.bytes),
                Ok(None) => return Err(broken("the server ended the steps' stream")),
                Err(quinn::ReadError::ConnectionLost(e)) => return Err(closed(&e)),
                Err(e) => return Err(broken(&format!("the steps' stream failed: {e}"))),
            }
        }
    }

    /// The step at the front of what has been read, once it is all there.
    fn framed(&mut self) -> Result<Option<policy_proto::ActionsMsg>, RecvError> {
        let Some(len) = self.frame.first_chunk::<4>() else {
            return Ok(None);
        };
        let len = u32::from_be_bytes(*len);
        if len as usize > STEP_FRAME_CAP {
            return Err(RecvError::Protocol(ProtoError::TooLarge(len)));
        }
        if self.frame.len() < 4 + len as usize {
            return Ok(None);
        }
        // A frame that does not decode stays at the front: the steps end
        // there, whatever follows it.
        let step =
            policy_proto::decode(&self.frame[4..4 + len as usize]).map_err(RecvError::Protocol)?;
        self.frame.advance(4 + len as usize);
        Ok(Some(step))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use policy_proto::{ActionsMsg, Codec, ControlState, DeviceState};

    use super::*;
    use crate::testing::connected;

    fn step(anchor: u64, states: u32) -> ActionsMsg {
        ActionsMsg {
            states: (0..states)
                .map(|i| ControlState {
                    offset_ms: i,
                    devices: vec![DeviceState {
                        buttons: vec![0x07001a],
                        axes: vec![],
                    }],
                })
                .collect(),
            anchor,
            anchor_at: 0,
            slack: vec![],
        }
    }

    /// A step as the server frames it.
    fn framed(msg: &ActionsMsg) -> Vec<u8> {
        let body = policy_proto::encode(msg).unwrap();
        let mut frame = (body.len() as u32).to_be_bytes().to_vec();
        frame.extend(body);
        frame
    }

    /// The next step, or why not; panics on a wait past five seconds.
    async fn recv(receiver: &mut Receiver) -> Result<Step, RecvError> {
        tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .expect("no step and no end")
    }

    #[tokio::test]
    async fn steps_come_whole_and_in_order_however_the_stream_cuts_them() {
        let (client, server) = connected().await;
        let mut receiver = Receiver::over(client);
        let mut out = server.open_uni().await.unwrap();
        // A wait dropped while a frame is half read loses none of it.
        async fn nothing_yet(receiver: &mut Receiver) {
            let waited = tokio::time::timeout(Duration::from_millis(20), receiver.recv());
            assert!(waited.await.is_err());
        }
        // Two steps, the second more than a datagram carries, cut mid
        // length, mid step, and across the two.
        let mut bytes = framed(&step(1, 1));
        bytes.extend(framed(&step(2, 400)));
        let across = bytes.len() - 100;
        out.write_all(&bytes[..2]).await.unwrap();
        nothing_yet(&mut receiver).await;
        out.write_all(&bytes[2..9]).await.unwrap();
        nothing_yet(&mut receiver).await;
        out.write_all(&bytes[9..across]).await.unwrap();
        assert_eq!(recv(&mut receiver).await.unwrap().anchor, 1);
        nothing_yet(&mut receiver).await;
        out.write_all(&bytes[across..]).await.unwrap();
        let second = recv(&mut receiver).await.unwrap();
        assert_eq!((second.anchor, second.states.len()), (2, 400));
    }

    #[tokio::test]
    async fn a_step_that_does_not_decode_ends_the_steps() {
        let (client, server) = connected().await;
        let mut receiver = Receiver::over(client);
        let mut out = server.open_uni().await.unwrap();
        let mut not_a_step = policy_proto::encode(&step(1, 1)).unwrap();
        not_a_step.push(0);
        let mut frame = (not_a_step.len() as u32).to_be_bytes().to_vec();
        frame.extend(not_a_step);
        // A good step behind it is never reached.
        frame.extend(framed(&step(2, 1)));
        out.write_all(&frame).await.unwrap();
        for _ in 0..2 {
            assert!(matches!(
                recv(&mut receiver).await,
                Err(RecvError::Protocol(ProtoError::TrailingBytes(1)))
            ));
        }
    }

    #[tokio::test]
    async fn a_stream_that_ends_breaks_the_steps() {
        let (client, server) = connected().await;
        let mut receiver = Receiver::over(client);
        let mut out = server.open_uni().await.unwrap();
        out.write_all(&framed(&step(1, 1))).await.unwrap();
        assert_eq!(recv(&mut receiver).await.unwrap().anchor, 1);
        out.finish().unwrap();
        assert!(matches!(
            recv(&mut receiver).await,
            Err(RecvError::Protocol(ProtoError::Io(_)))
        ));
    }

    #[tokio::test]
    async fn the_servers_close_ends_the_steps_with_its_reason() {
        let (client, server) = connected().await;
        let mut receiver = Receiver::over(client);
        server.close(0u32.into(), b"late");
        let Err(RecvError::Closed(reason)) = recv(&mut receiver).await else {
            panic!("a step, or a broken stream");
        };
        assert_eq!(
            reason,
            CloseReason::Peer {
                code: 0,
                reason: "late".into()
            }
        );
    }

    #[tokio::test]
    async fn a_send_returns_once_the_server_has_the_whole_sample() {
        let (client, server) = connected().await;
        let sender = Sender { connection: client };
        let data = bytes::Bytes::from(vec![7u8; 300_000]);
        let payload = Payload {
            seq: 3,
            at_ns: 11,
            codec: Codec::Rgb24,
            data: data.clone(),
        };
        let reading = tokio::spawn(async move {
            let mut stream = server.accept_uni().await.unwrap();
            let header = Packet::read_header(&mut stream).await.unwrap();
            let body = stream.read_to_end(usize::MAX).await.unwrap();
            // The connection stands until the send has its answer.
            (header.seq, header.at, body, server)
        });
        let sent = tokio::time::timeout(Duration::from_secs(5), sender.send(StreamId(0), payload))
            .await
            .expect("delivered within five seconds")
            .unwrap();
        assert_eq!(sent, PACKET_HEADER_LEN + data.len());
        let (seq, at, body, _server) = reading.await.unwrap();
        assert_eq!((seq, at, body.len()), (3, 11, data.len()));
    }

    #[tokio::test]
    async fn a_sample_the_server_stops_is_not_delivered() {
        let (client, server) = connected().await;
        let sender = Sender { connection: client };
        let payload = Payload {
            seq: 0,
            at_ns: 0,
            codec: Codec::Rgb24,
            data: bytes::Bytes::from(vec![0u8; 300_000]),
        };
        let refusing = tokio::spawn(async move {
            let mut stream = server.accept_uni().await.unwrap();
            Packet::read_header(&mut stream).await.unwrap();
            stream.stop(7u32.into()).unwrap();
            // The connection stands until the send has its answer.
            server
        });
        let sent = tokio::time::timeout(Duration::from_secs(5), sender.send(StreamId(0), payload))
            .await
            .expect("an answer within five seconds");
        assert!(matches!(sent, Err(SendError::Broken(_))), "{sent:?}");
        drop(refusing.await.unwrap());
    }

    #[tokio::test]
    async fn a_send_given_up_resets_its_stream() {
        let (client, server) = connected().await;
        let sender = Sender { connection: client };
        let payload = Payload {
            seq: 0,
            at_ns: 0,
            codec: Codec::Rgb24,
            // More than the server's stream window: the send cannot
            // complete while the server reads nothing.
            data: bytes::Bytes::from(vec![0u8; 4 * 1024 * 1024]),
        };
        let given_up = tokio::time::timeout(
            Duration::from_millis(100),
            sender.send(StreamId(0), payload),
        );
        assert!(given_up.await.is_err());
        let mut stream = server.accept_uni().await.unwrap();
        let read = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(usize::MAX))
            .await
            .expect("the stream ends within five seconds");
        assert!(read.is_err(), "a cut sample read as a whole one");
    }
}
