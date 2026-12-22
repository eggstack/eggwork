//! Temporary exact-source EggFetch client qualification. The server is a
//! loopback test peer with a hybrid-only TLS 1.3 policy and required mTLS.
use eggwork_client::{ClientError, NodeClient};
use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
use rustls::{
    RootCertStore, ServerConfig, ServerConnection, StreamOwned, pki_types::PrivatePkcs8KeyDer,
};
use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    sync::Arc,
    time::{Duration, Instant},
};

#[tokio::test(flavor = "current_thread")]
async fn default_node_client_negotiates_hybrid_with_verified_mtls_identity() {
    // Preserve the process's existing classical provider. The actual EggFetch
    // client must choose hybrid independently, not rely on the ambient default.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(vec!["eggwork fixture CA".into()]).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let server_key = KeyPair::generate().unwrap();
    let server_cert = CertificateParams::new(vec!["localhost".into()])
        .unwrap()
        .signed_by(&server_key, &ca, &ca_key)
        .unwrap();
    let client_key = KeyPair::generate().unwrap();
    let client_cert = CertificateParams::new(vec!["controller".into()])
        .unwrap()
        .signed_by(&client_key, &ca, &ca_key)
        .unwrap();

    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768];
    let provider = Arc::new(provider);
    let mut roots = RootCertStore::empty();
    roots.add(ca.der().clone()).unwrap();
    let client_verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
        Arc::new(roots),
        provider.clone(),
    )
    .build()
    .unwrap();
    let server_config = Arc::new(
        ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_client_cert_verifier(client_verifier)
            .with_single_cert(
                vec![server_cert.der().clone()],
                PrivatePkcs8KeyDer::from(server_key.serialize_der()).into(),
            )
            .unwrap(),
    );

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let expected_client = client_cert.der().clone();
    let peer = std::thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(10);
        let tcp = loop {
            match listener.accept() {
                Ok((tcp, _)) => break tcp,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < until, "client never connected");
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("loopback peer accept: {error}"),
            }
        };
        tcp.set_nonblocking(false).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        tcp.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut stream = StreamOwned::new(ServerConnection::new(server_config).unwrap(), tcp);
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            assert!(request.len() < 4096);
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
        }
        assert!(request.starts_with(b"GET /v1/status HTTP/1.1\r\n"));
        assert_eq!(stream.conn.peer_certificates().unwrap()[0], expected_client);
        stream
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
        stream.flush().unwrap();
    });

    let temp = tempfile::tempdir().unwrap();
    let root_path = temp.path().join("ca.pem");
    let cert_path = temp.path().join("client.pem");
    let key_path = temp.path().join("client-key.pem");
    fs::write(&root_path, ca.pem()).unwrap();
    fs::write(&cert_path, client_cert.pem()).unwrap();
    fs::write(&key_path, client_key.serialize_pem()).unwrap();
    let client = NodeClient::from_pem_files(
        format!("https://localhost:{port}"),
        root_path,
        cert_path,
        key_path,
    )
    .unwrap();
    let result = client.status().await;
    peer.join().unwrap();
    assert!(matches!(result, Err(ClientError::Api { status: 403, .. })));
}
