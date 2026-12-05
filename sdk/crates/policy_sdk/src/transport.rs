//! The realtime transport: [`connect`] dials, pins, presents the token
//! and reads the server's `Ready`, then hands back [`Connection`]: the
//! [`SessionSpec`] the server declared, a [`Sender`] that puts payloads
//! on the wire, a [`Receiver`] that reads the model's steps off it.
//! Nothing here paces, encodes or realizes: that is [`crate::Session`]'s,
//! or the host's own. [`reliable`] is the other transport, on the same
//! dial and handshake, for a host that must lose nothing.

pub mod reliable;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use log::info;
use policy_proto::{ControlState, DeviceSpec, ModalityKind, ProtoError, StreamId};
use tokio::runtime::Handle;

use crate::SendError;
use crate::packet::{Payload, QuicStreamSink, Sent, StreamSink};
use crate::session::{CloseReason, ConnectError, Target, handshake_failed, pinned_client_config};

/// A connection's endpoint, one per dial. Configless: the trust set is
/// per-dial (each [`Target`] carries the certificate to pin), so `connect`
/// passes its own pinned config.
fn make_client_endpoint() -> Result<quinn::Endpoint, Box<dyn std::error::Error + Send + Sync>> {
    Ok(quinn::Endpoint::client("0.0.0.0:0".parse()?)?)
}

/// What the server declared at `Ready`: the model, its sample streams,
/// its grids and its output devices.
#[derive(Debug, Clone)]
pub struct SessionSpec {
    pub model_id: String,
    pub streams: policy_proto::StreamTable,
    /// The spacing of a step's states.
    pub action_period: Duration,
    /// The spacing of the model's decisions.
    pub decision_period: Duration,
    /// A decision's actions start this long after its anchor's capture.
    pub delay: Duration,
    /// What a state's entries name by index.
    pub devices: Vec<DeviceSpec>,
}

impl SessionSpec {
    /// The period of the stream decisions anchor on, the table's first.
    pub fn pacing_period(&self) -> Duration {
        self.streams
            .streams()
            .first()
            .map_or(self.decision_period, |s| s.period())
    }
}

/// One session, connected: what the server declared, and the two halves
/// of the connection.
pub struct Connection {
    pub spec: SessionSpec,
    pub sender: Sender,
    pub receiver: Receiver,
}

/// Dial `target` once and complete the handshake, for either transport:
/// connect, pinning the target's certificate and validating the
/// protocol's fixed TLS name, present the token as the `Handshake` on the
/// control stream, and wait for the server's `Ready`. A dial that fails is
/// [`ConnectError::Unreachable`]; dialling again is the host's, which
/// knows its deadline. Runs on the current runtime, which the session's
/// tasks then share.
async fn handshake(target: &Target) -> Result<(SessionSpec, quinn::Connection), ConnectError> {
    // The endpoint's handle is not kept: quinn drives an endpoint for as
    // long as a connection of it stands, handles or none.
    let endpoint = make_client_endpoint().map_err(|e| ConnectError::Endpoint(e.to_string()))?;
    let pin =
        pinned_client_config(&target.cert_pem).map_err(|e| ConnectError::Grant(e.to_string()))?;
    let sockaddr: std::net::SocketAddr = target
        .addr
        .parse()
        .map_err(|e| ConnectError::Grant(format!("address {:?}: {e}", target.addr)))?;
    let connection = endpoint
        .connect_with(pin, sockaddr, policy_proto::TLS_SERVER_NAME)
        .map_err(|e| ConnectError::Endpoint(e.to_string()))?
        .await
        .map_err(|error| ConnectError::Unreachable {
            addr: target.addr.clone(),
            error,
        })?;
    info!(
        "Connected to policy server: {:?}",
        connection.remote_address()
    );

    let (mut control_send, mut control_recv) = connection
        .open_bi()
        .await
        .map_err(|e| handshake_failed(&connection, ProtoError::Io(std::io::Error::other(e))))?;
    let handshake = policy_proto::ControlMessage::Handshake {
        token: target.token.clone(),
    };
    policy_proto::write_message(&mut control_send, &handshake)
        .await
        .map_err(|e| handshake_failed(&connection, e))?;

    let ready = tokio::time::timeout(
        Duration::from_secs(30),
        policy_proto::read_message(&mut control_recv),
    )
    .await
    .map_err(|_| ConnectError::Timeout)?
    .map_err(|e| handshake_failed(&connection, e))?;
    let policy_proto::ControlMessage::Ready {
        model_id,
        streams,
        action_every_ms,
        decision_every_ms,
        delay_ms,
        devices,
    } = ready
    else {
        return Err(ConnectError::Unexpected(format!("{ready:?}")));
    };
    streams.check_offer().map_err(ConnectError::Offer)?;
    policy_proto::DeviceSpec::check_table(&devices).map_err(ConnectError::Offer)?;
    let action_period = Duration::from_millis(u64::from(action_every_ms));
    if !crate::input::fits_lerp_interval(action_period) {
        return Err(ConnectError::Unexpected(format!(
            "an action period of {action_every_ms} ms, not a multiple of {:?}",
            crate::input::MOUSE_LERP_INTERVAL
        )));
    }
    info!(
        "Policy server ready: model {model_id}, streams {:?}",
        streams.streams()
    );
    let spec = SessionSpec {
        model_id,
        streams,
        action_period,
        decision_period: Duration::from_millis(u64::from(decision_every_ms)),
        delay: Duration::from_millis(u64::from(delay_ms)),
        devices,
    };
    Ok((spec, connection))
}

/// Dial `target` once and complete the handshake ([`handshake`]'s), for
/// the realtime transport's two halves.
pub async fn connect(target: &Target) -> Result<Connection, ConnectError> {
    let (spec, connection) = handshake(target).await?;
    let shared = Arc::new(Shared {
        connection: connection.clone(),
        runtime: Handle::current(),
        sinks: Mutex::default(),
    });
    let sender = Sender(shared);
    let receiver = Receiver { connection };
    Ok(Connection {
        spec,
        sender,
        receiver,
    })
}

/// What the halves share: the connection and the sinks.
struct Shared {
    connection: quinn::Connection,
    runtime: Handle,
    /// Per stream, its sink.
    sinks: Mutex<BTreeMap<StreamId, Arc<QuicStreamSink>>>,
}

/// The sending half: payloads out, the close. Cheap to clone;
/// the connection ends when the last clone and the [`Receiver`] are gone
/// and the deliveries in flight have landed or timed out, closed by the
/// transport with no reason.
#[derive(Clone)]
pub struct Sender(Arc<Shared>);

impl Sender {
    /// Hand `payload` over to go out on `stream` within its modality's
    /// deadline ([`crate::SEND_FRAME_TIMEOUT`] for video,
    /// `audio::SEND_DEADLINE` for audio): returns once it is handed over,
    /// with what was written, never waiting on the network. `Err` when
    /// the connection is over. Nothing is checked: a stream off the
    /// table, or a codec the server does not take on it, is the server's
    /// to refuse, by closing the connection as a protocol error.
    pub fn send(&self, stream: StreamId, payload: Payload) -> Result<Sent, SendError> {
        self.sink(stream, payload.codec.modality()).send(payload)
    }

    /// The sink of `stream`, carrying `kind`: a payload becomes one packet
    /// on a uni stream of its own, with the modality's deadline. One per
    /// stream, made on first use.
    pub(crate) fn sink(&self, stream: StreamId, kind: ModalityKind) -> Arc<dyn StreamSink> {
        let deadline = match kind {
            ModalityKind::Audio => crate::audio::SEND_DEADLINE,
            ModalityKind::Video => crate::SEND_FRAME_TIMEOUT,
        };
        let mut sinks = self.0.sinks.lock().unwrap();
        let sink = sinks.entry(stream).or_insert_with(|| {
            Arc::new(QuicStreamSink::new(
                self.0.connection.clone(),
                self.0.runtime.clone(),
                stream,
                deadline,
            ))
        });
        Arc::clone(sink) as Arc<dyn StreamSink>
    }

    /// Close the connection with an application reason
    /// ([`policy_proto::close`]), ending the session.
    pub fn close(&self, reason: &[u8]) {
        self.0.connection.close(0u32.into(), reason);
    }

    pub fn is_closed(&self) -> bool {
        self.0.connection.close_reason().is_some()
    }

    /// How the connection ended, `None` while it stands.
    pub fn close_reason(&self) -> Option<CloseReason> {
        self.0
            .connection
            .close_reason()
            .as_ref()
            .map(CloseReason::from_error)
    }

    /// Resolves once the connection has closed, by either side, with how.
    pub async fn closed(&self) -> CloseReason {
        CloseReason::from_error(&self.0.connection.closed().await)
    }
}

/// One of the model's steps, as the connection yields it: the window it
/// read, by its anchor, and the states to realize from `anchor_at` plus
/// the model's delay. `anchor_at` is as the wire carries it
/// ([`policy_proto::ns_since_epoch`]); a [`crate::Session`] places its
/// steps on that clock ([`crate::clock::SessionClock`]).
#[derive(Debug, Clone)]
pub struct Step {
    pub anchor: u64,
    pub anchor_at: i64,
    /// Per stream, the decision's word on the client's pacing
    /// ([`policy_proto::ActionsMsg::slack`]).
    pub slack: Vec<Option<i32>>,
    pub states: Vec<ControlState>,
}

/// The receiving half: the model's steps, read off the connection by
/// whoever holds it, one at a time — not `Clone`, and read through
/// `&mut`: two readers would split the steps between them. The connection
/// stands while either half does.
pub struct Receiver {
    connection: quinn::Connection,
}

#[cfg(test)]
impl Connection {
    /// A connection declared `spec` over `connection`, on this runtime.
    pub(crate) fn over(spec: SessionSpec, connection: quinn::Connection) -> Self {
        let shared = Arc::new(Shared {
            connection: connection.clone(),
            runtime: Handle::current(),
            sinks: Mutex::default(),
        });
        Self {
            spec,
            sender: Sender(shared),
            receiver: Receiver { connection },
        }
    }
}

impl Receiver {
    /// A receiver of `connection`'s steps.
    #[cfg(test)]
    pub(crate) fn over(connection: quinn::Connection) -> Self {
        Self { connection }
    }

    /// The next step off the connection, one per datagram (see
    /// `policy_proto`'s conventions): a lost step holds no other, and
    /// steps come as they arrive, so applying them in step order is the
    /// reader's. An error once the connection is over, saying how it
    /// ended, or for a datagram that is not a step. A wait that is
    /// dropped (a timeout's, a `select!`'s) takes nothing off the
    /// connection. Steps nobody reads wait in the connection's receive
    /// buffer, the oldest dropped for the newest once it is full.
    pub async fn recv(&mut self) -> Result<Step, RecvError> {
        let datagram = self
            .connection
            .read_datagram()
            .await
            .map_err(|e| RecvError::Closed(CloseReason::from_error(&e)))?;
        let msg = policy_proto::decode::<policy_proto::ActionsMsg>(&datagram)
            .map_err(RecvError::Protocol)?;
        Ok(Step {
            anchor: msg.anchor,
            anchor_at: msg.anchor_at,
            slack: msg.slack,
            states: msg.states,
        })
    }
}

/// Why a receiver gave no step.
#[derive(Debug)]
pub enum RecvError {
    /// The connection is over, and how it ended.
    Closed(CloseReason),
    /// What the server sent is not a step: a datagram that does not
    /// decode, or on the reliable transport a stream that ended or was
    /// reset, or a frame past the cap. The server broke the protocol: a
    /// session ends on it, closing with
    /// [`policy_proto::close::PROTOCOL_ERROR`]; a host that reads the
    /// receiver itself closes the connection itself.
    Protocol(policy_proto::ProtoError),
}

impl std::fmt::Display for RecvError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RecvError::Closed(reason) => write!(f, "{reason}"),
            RecvError::Protocol(e) => write!(f, "what the server sent is not a step: {e}"),
        }
    }
}

impl std::error::Error for RecvError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::connected;

    /// The next step, or how the connection ended; panics on a wait past
    /// five seconds.
    async fn recv(receiver: &mut Receiver) -> Result<Step, RecvError> {
        tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .expect("no step and no close")
    }

    async fn recv_step(receiver: &mut Receiver) -> Step {
        recv(receiver).await.expect("the connection is over")
    }

    fn step(anchor: u64) -> Vec<u8> {
        policy_proto::encode(&policy_proto::ActionsMsg {
            states: vec![ControlState {
                offset_ms: 0,
                devices: vec![policy_proto::DeviceState::default()],
            }],
            anchor,
            anchor_at: 0,
            slack: vec![Some(0)],
        })
        .unwrap()
    }

    fn send_step(server: &quinn::Connection, anchor: u64) {
        server.send_datagram(step(anchor).into()).unwrap();
    }

    #[tokio::test]
    async fn steps_come_one_per_datagram_and_what_is_no_step_is_an_error() {
        let (client, server) = connected().await;
        let mut receiver = Receiver::over(client);
        let mut not_a_step = step(2);
        not_a_step.push(0);
        send_step(&server, 1);
        server.send_datagram(not_a_step.into()).unwrap();
        send_step(&server, 3);
        let (mut anchors, mut broken) = (Vec::new(), 0);
        for _ in 0..3 {
            match recv(&mut receiver).await {
                Ok(step) => anchors.push(step.anchor),
                Err(RecvError::Protocol(_)) => broken += 1,
                Err(e) => panic!("{e}"),
            }
        }
        anchors.sort_unstable();
        assert_eq!((anchors, broken), (vec![1, 3], 1));
    }

    #[tokio::test]
    async fn a_wait_that_times_out_loses_no_step() {
        let (client, server) = connected().await;
        let mut receiver = Receiver::over(client);
        let wait = tokio::time::timeout(Duration::from_millis(20), receiver.recv());
        assert!(wait.await.is_err());
        send_step(&server, 7);
        assert_eq!(recv_step(&mut receiver).await.anchor, 7);
    }

    #[tokio::test]
    async fn the_connection_stands_while_the_receiver_does_and_ends_with_it() {
        let (client, server) = connected().await;
        let sender = Sender(Arc::new(Shared {
            connection: client.clone(),
            runtime: Handle::current(),
            sinks: Mutex::default(),
        }));
        let mut receiver = Receiver::over(client);
        drop(sender);
        send_step(&server, 3);
        assert_eq!(recv_step(&mut receiver).await.anchor, 3);
        drop(receiver);
        let end = tokio::time::timeout(Duration::from_secs(5), server.closed())
            .await
            .expect("the last handle gone, the connection ends");
        match end {
            quinn::ConnectionError::ApplicationClosed(close) => {
                assert_eq!(close.error_code, 0u32.into());
                assert!(close.reason.is_empty());
            }
            other => panic!("{other}"),
        }
    }

    #[tokio::test]
    async fn the_servers_close_ends_the_steps() {
        let (client, server) = connected().await;
        let mut receiver = Receiver::over(client);
        server.close(0u32.into(), b"bye");
        let end = recv(&mut receiver).await.unwrap_err();
        let reason = "bye".to_owned();
        assert!(
            matches!(&end, RecvError::Closed(CloseReason::Peer { code: 0, reason: r }) if *r == reason),
            "{end}"
        );
    }
}
