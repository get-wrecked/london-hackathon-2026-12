//! A QUIC connection to itself, for the tests.

use std::sync::Arc;

/// A server endpoint on the loopback and a client connected to it: the
/// client's connection, then the server's.
pub(crate) async fn connected() -> (quinn::Connection, quinn::Connection) {
    use quinn::rustls::pki_types::PrivatePkcs8KeyDer;
    let certified =
        rcgen::generate_simple_self_signed(vec![policy_proto::TLS_SERVER_NAME.into()]).unwrap();
    let cert = certified.cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der());
    let server_config =
        quinn::ServerConfig::with_single_cert(vec![cert.clone()], key.into()).unwrap();
    let server = quinn::Endpoint::server(server_config, "127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = server.local_addr().unwrap();
    let mut roots = quinn::rustls::RootCertStore::empty();
    roots.add(cert).unwrap();
    let mut client = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    client.set_default_client_config(
        quinn::ClientConfig::with_root_certificates(Arc::new(roots)).unwrap(),
    );
    let dial = client.connect(addr, policy_proto::TLS_SERVER_NAME).unwrap();
    let (dialed, accepted) = tokio::join!(dial, async {
        server.accept().await.unwrap().await.unwrap()
    });
    // The endpoints live as long as a connection holds them.
    std::mem::forget((client, server));
    (dialed.unwrap(), accepted)
}
