//! Integration tests for native TURN-over-TLS (`turns:`, RFC 8656 / RFC 7350),
//! multi-port listeners (e.g., `5349` + `443`), zero-downtime certificate hot-reload,
//! and reusable async stream framing (`rtci_turn::server::tls`).

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::BytesMut;
use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, PKCS_ECDSA_P256_SHA256};
use rtci_turn::client::{Client, ClientConfig, Event as ClientEvent};
use rtci_turn::rest::rest_password;
use rtci_turn::server::{
    AlpnDemux, Credentials, FiveTuple, HTTP11_ALPN, MAX_STREAM_FRAME, Output, PeerPolicy, RelayId,
    ReloadableCertResolver, Server, ServerConfig, SniCertResolver, TURN_TLS_ALPN, TlsServerConfig,
    TransportProtocol, TurnStreamEvent, TurnTlsHandle, TurnTlsListeners, accept_with_alpn_dispatch,
    default_rustls_crypto_provider, read_turn_frame, spawn_turn_stream,
};
use rustls::RootCertStore;
use rustls::pki_types::{CertificateDer, ServerName};
use sansio::Protocol;
use shared::{TransportContext, TransportMessage};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;

const TEST_SECRET: &[u8] = b"turn-tls-integration-secret";
const TEST_REALM: &str = "turn.test";

struct GeneratedCert {
    cert_pem: String,
    key_pem: String,
    cert_der: Vec<u8>,
}

fn generate_self_signed_cert(common_name: &str, san_dns: &str) -> GeneratedCert {
    let mut params = CertificateParams::new(vec![san_dns.to_owned(), "localhost".to_owned()])
        .expect("cert params");
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, common_name);
    params.distinguished_name = dn;
    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).expect("ecdsa keypair");
    let cert = params.self_signed(&key_pair).expect("self-signed cert");
    GeneratedCert {
        cert_pem: cert.pem(),
        key_pem: key_pair.serialize_pem(),
        cert_der: cert.der().to_vec(),
    }
}

struct TempCertDir {
    dir: PathBuf,
    cert_path: PathBuf,
    key_path: PathBuf,
}

impl TempCertDir {
    fn new(tag: &str, cert: &GeneratedCert) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("unix time")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rtci-turn-tls-test-{tag}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let cert_path = dir.join("fullchain.pem");
        let key_path = dir.join("privkey.pem");
        std::fs::write(&cert_path, &cert.cert_pem).expect("write cert");
        std::fs::write(&key_path, &cert.key_pem).expect("write key");
        Self {
            dir,
            cert_path,
            key_path,
        }
    }

    fn overwrite(&self, cert: &GeneratedCert) {
        std::fs::write(&self.cert_path, &cert.cert_pem).expect("overwrite cert");
        std::fs::write(&self.key_path, &cert.key_pem).expect("overwrite key");
    }

    fn cert_path(&self) -> &Path {
        &self.cert_path
    }

    fn key_path(&self) -> &Path {
        &self.key_path
    }
}

impl Drop for TempCertDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn tls_client_connector(trusted_certs_der: &[&[u8]]) -> TlsConnector {
    let mut roots = RootCertStore::empty();
    for der in trusted_certs_der {
        roots
            .add(CertificateDer::from((*der).to_vec()))
            .expect("add root cert");
    }
    let provider = default_rustls_crypto_provider().expect("rustls crypto provider");
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("tls versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![TURN_TLS_ALPN.to_vec()];
    TlsConnector::from(Arc::new(cfg))
}

fn rest_credentials(user: &str) -> (String, String) {
    let expiry = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("unix time")
        .as_secs()
        + 3600;
    let username = format!("{expiry}:{user}");
    let provider = rtci_turn::crypto::default_provider().expect("rtci-turn crypto provider");
    let password_bytes =
        rest_password(TEST_SECRET, &username, provider.crypto()).expect("rest password");
    let password = String::from_utf8(password_bytes.as_ref().to_vec()).expect("utf8 password");
    (username, password)
}

struct RunningTlsTurnServer {
    tls_addrs: Vec<SocketAddr>,
    tls_handle: TurnTlsHandle,
    loop_task: JoinHandle<()>,
}

impl RunningTlsTurnServer {
    async fn start(tls_cfg: TlsServerConfig) -> Self {
        let listeners = TurnTlsListeners::bind(tls_cfg)
            .await
            .expect("bind TLS TURN listeners");
        let tls_addrs = listeners.local_addrs();

        let provider = rtci_turn::crypto::default_provider().expect("rtci-turn crypto provider");
        // Allow loopback peers so our local UDP echo peer can test Send/Data/ChannelData
        // without touching any external network.
        let policy = PeerPolicy::permissive();
        let server_cfg = ServerConfig {
            realm: TEST_REALM.to_owned(),
            credentials: Credentials::new().with_rest_secret(TEST_SECRET.to_vec()),
            relay_ipv4: true,
            relay_ipv6: false,
            own_addresses: tls_addrs.clone(),
            peer_policy: policy,
            ..Default::default()
        };
        let mut server = Server::new(server_cfg, provider, Instant::now(), SystemTime::now())
            .expect("create TURN server");

        let (stream_tx, mut stream_rx) = mpsc::channel::<TurnStreamEvent>(1024);
        let tls_handle = listeners.spawn(stream_tx);

        let loop_task = tokio::spawn(async move {
            let (peer_tx, mut peer_rx) = mpsc::channel::<(RelayId, SocketAddr, Vec<u8>)>(1024);
            let mut writers: HashMap<FiveTuple, mpsc::Sender<Vec<u8>>> = HashMap::new();
            let mut relays: HashMap<RelayId, (Arc<UdpSocket>, JoinHandle<()>)> = HashMap::new();

            loop {
                let timeout_fut = async {
                    match server.poll_timeout() {
                        Some(deadline) => {
                            tokio::time::sleep_until(tokio::time::Instant::from_std(deadline))
                                .await;
                        }
                        None => std::future::pending::<()>().await,
                    }
                };

                tokio::select! {
                    ev = stream_rx.recv() => {
                        let Some(ev) = ev else { break; };
                        let now = Instant::now();
                        server.set_unix_time(now, SystemTime::now());
                        match ev {
                            TurnStreamEvent::Opened { tuple, outbound_tx } => {
                                writers.insert(tuple, outbound_tx);
                            }
                            TurnStreamEvent::Frame { tuple, data } => {
                                server.handle_client(now, tuple, &data);
                            }
                            TurnStreamEvent::Closed { tuple } => {
                                writers.remove(&tuple);
                                server.client_closed(tuple);
                            }
                        }
                    }
                    Some((relay, peer, data)) = peer_rx.recv() => {
                        let now = Instant::now();
                        server.set_unix_time(now, SystemTime::now());
                        server.handle_peer(now, relay, peer, &data);
                    }
                    _ = timeout_fut => {
                        let now = Instant::now();
                        server.set_unix_time(now, SystemTime::now());
                        server.handle_timeout(now);
                    }
                }

                while let Some(out) = server.poll_output() {
                    match out {
                        Output::ToClient { tuple, data } => {
                            if let Some(wtx) = writers.get(&tuple)
                                && wtx.try_send(data).is_err()
                            {
                                writers.remove(&tuple);
                                server.client_closed(tuple);
                            }
                        }
                        Output::ToPeer { relay, peer, data }
                        | Output::ToPeerDontFragment { relay, peer, data } => {
                            if let Some((sock, _)) = relays.get(&relay) {
                                let _ = sock.send_to(&data, peer).await;
                            }
                        }
                        Output::OpenRelay { relay, .. } => {
                            let now = Instant::now();
                            let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
                            match UdpSocket::bind(bind_addr).await {
                                Ok(sock) => {
                                    let local = sock.local_addr().expect("relay local_addr");
                                    let sock = Arc::new(sock);
                                    let r_sock = Arc::clone(&sock);
                                    let r_tx = peer_tx.clone();
                                    let reader = tokio::spawn(async move {
                                        let mut buf = vec![0u8; 65_536];
                                        while let Ok((n, peer)) = r_sock.recv_from(&mut buf).await {
                                            if r_tx
                                                .send((relay, peer, buf[..n].to_vec()))
                                                .await
                                                .is_err()
                                            {
                                                break;
                                            }
                                        }
                                    });
                                    relays.insert(relay, (sock, reader));
                                    server.relay_opened(now, relay, Some(local));
                                }
                                Err(_) => {
                                    server.relay_opened(now, relay, None);
                                }
                            }
                        }
                        Output::CloseRelay { relay } => {
                            if let Some((_, reader)) = relays.remove(&relay) {
                                reader.abort();
                            }
                        }
                        _ => {}
                    }
                }
            }

            for (_, (_, reader)) in relays {
                reader.abort();
            }
        });

        Self {
            tls_addrs,
            tls_handle,
            loop_task,
        }
    }

    fn shutdown(self) {
        self.tls_handle.shutdown();
        self.loop_task.abort();
    }
}

/// Helper wrapping a sans-I/O `rtci_turn::client::Client` driven over any `AsyncRead + AsyncWrite`
/// (including `tokio_rustls::client::TlsStream<TcpStream>`).
struct AsyncTurnClient<S> {
    client: Client,
    stream: S,
    local_addr: SocketAddr,
    server_addr: SocketAddr,
    acc: Vec<u8>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncTurnClient<S> {
    fn new(stream: S, local_addr: SocketAddr, server_addr: SocketAddr, user: &str) -> Self {
        let (username, password) = rest_credentials(user);
        let provider = rtci_turn::crypto::default_provider().expect("rtci-turn crypto provider");
        let cfg = ClientConfig {
            turn_serv_addr: server_addr.to_string(),
            local_addr,
            transport_protocol: TransportProtocol::TCP,
            username,
            password,
            realm: TEST_REALM.to_owned(),
            ..Default::default()
        };
        let client = Client::new(cfg, provider).expect("create TURN client");
        Self {
            client,
            stream,
            local_addr,
            server_addr,
            acc: Vec::with_capacity(4096),
        }
    }

    async fn flush_writes(&mut self) {
        while let Some(msg) = self.client.poll_write() {
            self.stream
                .write_all(&msg.message)
                .await
                .expect("write frame to TLS stream");
        }
        self.stream.flush().await.expect("flush TLS stream");
    }

    async fn read_one_and_feed(&mut self, timeout: Duration) {
        let frame = read_turn_frame(&mut self.stream, &mut self.acc, MAX_STREAM_FRAME, timeout)
            .await
            .expect("read TURN frame over TLS")
            .expect("unexpected EOF on TURN TLS stream");

        let msg = TransportMessage {
            now: Instant::now(),
            transport: TransportContext {
                local_addr: self.local_addr,
                peer_addr: self.server_addr,
                transport_protocol: TransportProtocol::TCP,
                ecn: None,
            },
            message: BytesMut::from(frame.as_slice()),
        };
        self.client
            .handle_read(msg)
            .expect("TURN client handle_read");
    }

    async fn pump_until<T>(&mut self, mut pred: impl FnMut(&ClientEvent) -> Option<T>) -> T {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            self.flush_writes().await;
            while let Some(ev) = self.client.poll_event() {
                if let Some(val) = pred(&ev) {
                    return val;
                }
            }

            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for expected TURN client event over TLS"
            );
            self.read_one_and_feed(remaining).await;
        }
    }

    async fn allocate(&mut self) -> SocketAddr {
        let tid = self
            .client
            .allocate(Instant::now())
            .expect("start allocate");
        self.pump_until(|ev| match ev {
            ClientEvent::AllocateResponse(id, addr) if *id == tid => Some(*addr),
            ClientEvent::AllocateError(_, err) => panic!("TURN Allocate failed over TLS: {err}"),
            _ => None,
        })
        .await
    }

    async fn refresh(&mut self) {
        self.client
            .refresh_allocations(Instant::now())
            .expect("start refresh");
        self.flush_writes().await;
        // Read the Refresh success response off the TLS wire and feed it back into the client.
        self.read_one_and_feed(Duration::from_secs(5)).await;
        while let Some(ev) = self.client.poll_event() {
            if let ClientEvent::RefreshError(_, err) = ev {
                panic!("TURN Refresh failed over TLS: {err}");
            }
            if let ClientEvent::AllocationLost(addr, err) = ev {
                panic!("TURN allocation {addr} lost during Refresh: {err}");
            }
        }
    }

    async fn create_permission(&mut self, relayed: SocketAddr, peer: SocketAddr) {
        self.client
            .relay(relayed)
            .expect("relay")
            .create_permission(Instant::now(), peer)
            .expect("start create_permission");
        self.pump_until(|ev| match ev {
            ClientEvent::CreatePermissionResponse(_, addr) if *addr == peer => Some(()),
            ClientEvent::CreatePermissionError(_, err) => {
                panic!("TURN CreatePermission failed over TLS: {err}")
            }
            _ => None,
        })
        .await;
    }

    async fn bind_channel(&mut self, relayed: SocketAddr, peer: SocketAddr) {
        self.client
            .relay(relayed)
            .expect("relay")
            .bind_channel(Instant::now(), peer)
            .expect("start bind_channel");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            self.flush_writes().await;
            while let Some(ev) = self.client.poll_event() {
                if let ClientEvent::ChannelBindError(_, _, err) = ev {
                    panic!("TURN ChannelBind failed over TLS: {err}");
                }
            }
            if self
                .client
                .relay(relayed)
                .expect("relay")
                .channel_ready(Instant::now(), peer)
            {
                return;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for TURN ChannelBind over TLS"
            );
            self.read_one_and_feed(remaining).await;
        }
    }

    async fn send_and_recv(
        &mut self,
        relayed: SocketAddr,
        peer: SocketAddr,
        payload: &[u8],
    ) -> (Option<u16>, Vec<u8>) {
        self.client
            .relay(relayed)
            .expect("relay")
            .send_to(Instant::now(), payload, peer)
            .expect("send_to");
        self.pump_until(|ev| match ev {
            ClientEvent::DataIndicationOrChannelData(ch, from, data) if *from == peer => {
                Some((ch.map(|c| c.0), data.to_vec()))
            }
            _ => None,
        })
        .await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_tls_allocate_refresh_send_and_channel_data_multi_port() {
    let cert = generate_self_signed_cert("turn-us.test", "turn-us.test");
    let cert_dir = TempCertDir::new("multi-port", &cert);

    // Bind two TLS ports simultaneously (simulating 5349 + 443).
    let tls_cfg = TlsServerConfig::new(cert_dir.cert_path(), cert_dir.key_path())
        .with_bind_addrs([
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        ])
        .with_cert_reload_interval(None)
        .with_reload_on_sighup(false);

    let srv = RunningTlsTurnServer::start(tls_cfg).await;
    assert_eq!(srv.tls_addrs.len(), 2);
    assert_ne!(srv.tls_addrs[0].port(), srv.tls_addrs[1].port());

    let connector = tls_client_connector(&[&cert.cert_der]);

    // Spawn a local UDP echo peer socket to verify full bidirectional Send/Data & ChannelData.
    let peer_sock = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .expect("bind echo peer");
    let peer_addr = peer_sock.local_addr().expect("peer addr");
    let peer_task = tokio::spawn(async move {
        let mut buf = vec![0u8; 4096];
        while let Ok((n, from)) = peer_sock.recv_from(&mut buf).await {
            let mut reply = b"echo:".to_vec();
            reply.extend_from_slice(&buf[..n]);
            let _ = peer_sock.send_to(&reply, from).await;
        }
    });

    // 1. Connect on TLS listener #1 (e.g. 5349), verify ALPN `stun.turn`, run full TURN flow.
    let tcp1 = TcpStream::connect(srv.tls_addrs[0])
        .await
        .expect("connect tls port 1");
    let local1 = tcp1.local_addr().expect("local1");
    let tls1 = connector
        .connect(ServerName::try_from("turn-us.test").unwrap(), tcp1)
        .await
        .expect("tls handshake port 1");
    assert_eq!(
        tls1.get_ref().1.alpn_protocol(),
        Some(TURN_TLS_ALPN),
        "expected RFC 7350 ALPN `stun.turn`"
    );

    let mut client1 = AsyncTurnClient::new(tls1, local1, srv.tls_addrs[0], "alice");
    let relayed_addr = client1.allocate().await;
    assert!(relayed_addr.port() > 0);

    // Refresh allocation over TLS.
    client1.refresh().await;

    // CreatePermission + Send / Data indication over TLS.
    client1.create_permission(relayed_addr, peer_addr).await;
    let (_ch, send_reply) = client1
        .send_and_recv(relayed_addr, peer_addr, b"hello-over-turns")
        .await;
    assert_eq!(send_reply, b"echo:hello-over-turns");

    // ChannelBind + ChannelData with non-4-byte-aligned payload (19 bytes) to verify RFC 8656
    // section 12.5 stream padding in both directions.
    client1.bind_channel(relayed_addr, peer_addr).await;
    let (ch_num, ch_reply) = client1
        .send_and_recv(relayed_addr, peer_addr, b"19-byte-channel-msg")
        .await;
    assert!(ch_num.is_some(), "expected ChannelData delivery over TLS");
    assert_eq!(ch_reply, b"echo:19-byte-channel-msg");

    // 2. Connect a second client on TLS listener #2 (e.g. 443) and complete Allocate.
    let tcp2 = TcpStream::connect(srv.tls_addrs[1])
        .await
        .expect("connect tls port 2");
    let local2 = tcp2.local_addr().expect("local2");
    let tls2 = connector
        .connect(ServerName::try_from("turn-us.test").unwrap(), tcp2)
        .await
        .expect("tls handshake port 2");
    let mut client2 = AsyncTurnClient::new(tls2, local2, srv.tls_addrs[1], "bob");
    let relayed_addr_2 = client2.allocate().await;
    assert!(relayed_addr_2.port() > 0);
    assert_ne!(relayed_addr, relayed_addr_2);

    peer_task.abort();
    srv.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_tls_zero_downtime_certificate_hot_reload() {
    let cert_a = generate_self_signed_cert("turn-a.test", "turn.test");
    // Distinct common name & fresh keypair -> distinct DER & PEM length.
    let cert_b = generate_self_signed_cert("turn-b-rotated-cert.test", "turn.test");
    assert_ne!(cert_a.cert_der, cert_b.cert_der);

    let cert_dir = TempCertDir::new("hot-reload", &cert_a);

    let tls_cfg = TlsServerConfig::new(cert_dir.cert_path(), cert_dir.key_path())
        .with_bind_addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .with_cert_reload_interval(Some(Duration::from_millis(50)))
        .with_reload_on_sighup(false);

    let srv = RunningTlsTurnServer::start(tls_cfg).await;
    let tls_addr = srv.tls_addrs[0];

    let connector = tls_client_connector(&[&cert_a.cert_der, &cert_b.cert_der]);

    // Echo peer for checking live allocation survival across cert rotation.
    let peer_sock = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .expect("bind echo peer");
    let peer_addr = peer_sock.local_addr().expect("peer addr");
    let peer_task = tokio::spawn(async move {
        let mut buf = vec![0u8; 4096];
        while let Ok((n, from)) = peer_sock.recv_from(&mut buf).await {
            let _ = peer_sock.send_to(&buf[..n], from).await;
        }
    });

    // 1. Client 1 connects before rotation -> receives Cert A and opens a live allocation.
    let tcp1 = TcpStream::connect(tls_addr).await.expect("connect c1");
    let local1 = tcp1.local_addr().expect("local1");
    let tls1 = connector
        .connect(ServerName::try_from("turn.test").unwrap(), tcp1)
        .await
        .expect("tls handshake c1");
    let presented_1 = tls1
        .get_ref()
        .1
        .peer_certificates()
        .expect("peer certs")
        .first()
        .expect("leaf cert")
        .as_ref()
        .to_vec();
    assert_eq!(presented_1, cert_a.cert_der, "expected initial Cert A");

    let mut client1 = AsyncTurnClient::new(tls1, local1, tls_addr, "alice-pre-reload");
    let relayed_1 = client1.allocate().await;
    client1.create_permission(relayed_1, peer_addr).await;

    // 2. Corrupt PEM on disk temporarily -> reload fails safely & keeps Cert A active.
    std::fs::write(cert_dir.cert_path(), b"not valid pem").expect("write corrupt pem");
    assert!(srv.tls_handle.reload_cert().is_err());
    assert_eq!(
        srv.tls_handle.resolver().current_leaf_cert_der(),
        cert_a.cert_der,
        "corrupt PEM must never replace the active valid certificate"
    );

    // 3. Replace PEM cert + key on disk with Cert B and let the mtime watcher auto-reload it.
    cert_dir.overwrite(&cert_b);
    let reload_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if srv.tls_handle.resolver().current_leaf_cert_der() == cert_b.cert_der {
            break;
        }
        assert!(
            tokio::time::Instant::now() < reload_deadline,
            "timed out waiting for automatic mtime certificate hot-reload"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // 4. Client 2 (fresh TLS client with no cached resumption ticket) connects after rotation ->
    //    receives Cert B cleanly!
    let connector2 = tls_client_connector(&[&cert_a.cert_der, &cert_b.cert_der]);
    let tcp2 = TcpStream::connect(tls_addr).await.expect("connect c2");
    let local2 = tcp2.local_addr().expect("local2");
    let tls2 = connector2
        .connect(ServerName::try_from("turn.test").unwrap(), tcp2)
        .await
        .expect("tls handshake c2");
    let presented_2 = tls2
        .get_ref()
        .1
        .peer_certificates()
        .expect("peer certs")
        .first()
        .expect("leaf cert")
        .as_ref()
        .to_vec();
    assert_eq!(
        presented_2, cert_b.cert_der,
        "new connection must see rotated Cert B"
    );
    let mut client2 = AsyncTurnClient::new(tls2, local2, tls_addr, "bob-post-reload");
    let _ = client2.allocate().await;

    // 5. Zero-downtime proof: Client 1's pre-reload TLS session & allocation stay alive!
    client1.refresh().await;
    let (_, echoed) = client1
        .send_and_recv(relayed_1, peer_addr, b"survived-cert-rotation")
        .await;
    assert_eq!(echoed, b"survived-cert-rotation");

    peer_task.abort();
    srv.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_stream_framing_reusable_over_plaintext_tcp() {
    // Verifies `spawn_turn_stream` works identically over plaintext `TcpStream` (including
    // coalesced frames and 4-byte-padded ChannelData), so `rmd-turn-edge` can share one framing
    // implementation across TCP and TLS.
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .expect("bind tcp");
    let server_addr = listener.local_addr().expect("addr");

    let (events_tx, mut events_rx) = mpsc::channel::<TurnStreamEvent>(32);

    let accept_task = tokio::spawn(async move {
        let (stream, client_addr) = listener.accept().await.expect("accept");
        let tuple = FiveTuple {
            client: client_addr,
            server: server_addr,
            protocol: TransportProtocol::TCP,
        };
        let (out_tx, _handle) =
            spawn_turn_stream(stream, tuple, events_tx, 32, Duration::from_secs(5));
        out_tx
    });

    let mut client_sock = TcpStream::connect(server_addr).await.expect("connect");
    let out_tx = accept_task.await.expect("accept task");

    // Build two coalesced ChannelData frames (channel 0x4000, len=5 -> padded to 8 bytes total=12;
    // channel 0x4001, len=4 -> padded to 4 bytes total=8) and send them split across two writes.
    let frame1: Vec<u8> = vec![
        0x40, 0x00, 0x00, 0x05, b'h', b'e', b'l', b'l', b'o', 0x00, 0x00, 0x00,
    ];
    let frame2: Vec<u8> = vec![0x40, 0x01, 0x00, 0x04, b'p', b'i', b'n', b'g'];
    let mut wire = Vec::new();
    wire.extend_from_slice(&frame1);
    wire.extend_from_slice(&frame2);

    // Split mid-header to verify partial reassembly.
    client_sock
        .write_all(&wire[..7])
        .await
        .expect("write part 1");
    client_sock.flush().await.expect("flush 1");
    client_sock
        .write_all(&wire[7..])
        .await
        .expect("write part 2");
    client_sock.flush().await.expect("flush 2");

    let TurnStreamEvent::Frame { data: got1, .. } = events_rx.recv().await.expect("frame1") else {
        panic!("expected Frame 1");
    };
    let TurnStreamEvent::Frame { data: got2, .. } = events_rx.recv().await.expect("frame2") else {
        panic!("expected Frame 2");
    };
    assert_eq!(got1, frame1);
    assert_eq!(got2, frame2);

    // Verify outbound write path.
    out_tx.send(frame2.clone()).await.expect("send outbound");
    let mut acc = Vec::new();
    let echoed = read_turn_frame(
        &mut client_sock,
        &mut acc,
        MAX_STREAM_FRAME,
        Duration::from_secs(5),
    )
    .await
    .expect("read outbound")
    .expect("outbound frame");
    assert_eq!(echoed, frame2);

    // Closing the client socket emits `TurnStreamEvent::Closed`.
    drop(client_sock);
    assert!(matches!(
        events_rx.recv().await,
        Some(TurnStreamEvent::Closed { .. })
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_tls_enforces_max_connections_and_releases_permits() {
    let cert = generate_self_signed_cert("turn.test", "turn.test");
    let cert_dir = TempCertDir::new("max-conns", &cert);

    let tls_cfg = TlsServerConfig::new(cert_dir.cert_path(), cert_dir.key_path())
        .with_bind_addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .with_cert_reload_interval(None)
        .with_reload_on_sighup(false)
        .with_max_connections(2)
        .with_handshake_rate_limit(100, 100);
    assert_eq!(tls_cfg.max_connections(), 2);
    assert_eq!(tls_cfg.handshake_rate_limit(), (100, 100));

    let listeners = TurnTlsListeners::bind(tls_cfg).await.expect("bind");
    let tls_addr = listeners.local_addrs()[0];
    let (events_tx, mut events_rx) = mpsc::channel::<TurnStreamEvent>(64);
    let handle = listeners.spawn(events_tx);

    let connector = tls_client_connector(&[&cert.cert_der]);

    // First 2 TLS connections fill max_connections = 2.
    let tcp1 = TcpStream::connect(tls_addr).await.expect("connect 1");
    let tls1 = connector
        .connect(ServerName::try_from("turn.test").unwrap(), tcp1)
        .await
        .expect("handshake 1");
    assert!(matches!(
        events_rx.recv().await,
        Some(TurnStreamEvent::Opened { .. })
    ));

    let tcp2 = TcpStream::connect(tls_addr).await.expect("connect 2");
    let _tls2 = connector
        .connect(ServerName::try_from("turn.test").unwrap(), tcp2)
        .await
        .expect("handshake 2");
    assert!(matches!(
        events_rx.recv().await,
        Some(TurnStreamEvent::Opened { .. })
    ));

    // 3rd concurrent connection is rejected immediately because both semaphore permits are held.
    let tcp3 = TcpStream::connect(tls_addr).await.expect("connect 3");
    let res3 = tokio::time::timeout(
        Duration::from_secs(2),
        connector.connect(ServerName::try_from("turn.test").unwrap(), tcp3),
    )
    .await
    .expect("3rd handshake attempt must not hang");
    assert!(
        res3.is_err(),
        "3rd connection must be rejected when max_connections=2"
    );

    // Closing connection 1 frees a semaphore permit so a new client can connect.
    drop(tls1);
    let closed_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let ev = tokio::time::timeout_at(closed_deadline, events_rx.recv())
            .await
            .expect("waiting for Closed event")
            .expect("channel open");
        if matches!(ev, TurnStreamEvent::Closed { .. }) {
            break;
        }
    }
    // Give the spawned task a moment to drop its OwnedSemaphorePermit after sending Closed.
    tokio::time::sleep(Duration::from_millis(25)).await;

    let tcp4 = TcpStream::connect(tls_addr).await.expect("connect 4");
    let _tls4 = connector
        .connect(ServerName::try_from("turn.test").unwrap(), tcp4)
        .await
        .expect("4th connection must succeed after permit release");

    handle.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_tls_enforces_handshake_timeout_and_releases_permit() {
    use tokio::io::AsyncReadExt as _;

    let cert = generate_self_signed_cert("turn.test", "turn.test");
    let cert_dir = TempCertDir::new("hs-timeout", &cert);

    let tls_cfg = TlsServerConfig::new(cert_dir.cert_path(), cert_dir.key_path())
        .with_bind_addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .with_cert_reload_interval(None)
        .with_reload_on_sighup(false)
        .with_max_connections(1)
        .with_handshake_timeout(Duration::from_millis(150))
        .with_handshake_rate_limit(100, 100);

    let listeners = TurnTlsListeners::bind(tls_cfg).await.expect("bind");
    let tls_addr = listeners.local_addrs()[0];
    let (events_tx, mut events_rx) = mpsc::channel::<TurnStreamEvent>(16);
    let handle = listeners.spawn(events_tx);

    // Connect raw TCP and stall (never send ClientHello). Server must close after ~150 ms.
    let mut stalled = TcpStream::connect(tls_addr).await.expect("connect stalled");
    let mut buf = [0u8; 64];
    let read_res = tokio::time::timeout(Duration::from_secs(2), stalled.read(&mut buf))
        .await
        .expect("server must close stalled TLS handshake before 2s");
    assert!(
        matches!(read_res, Ok(0) | Err(_)),
        "expected EOF or reset after handshake timeout, got {read_res:?}"
    );
    drop(stalled);

    // Permit must have been released so a legitimate TLS client succeeds immediately.
    tokio::time::sleep(Duration::from_millis(25)).await;
    let connector = tls_client_connector(&[&cert.cert_der]);
    let tcp = TcpStream::connect(tls_addr).await.expect("connect valid");
    let _tls = connector
        .connect(ServerName::try_from("turn.test").unwrap(), tcp)
        .await
        .expect("valid TLS handshake must succeed after stalled client timed out");
    assert!(matches!(
        events_rx.recv().await,
        Some(TurnStreamEvent::Opened { .. })
    ));

    handle.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_tls_enforces_per_source_handshake_rate_limit() {
    let cert = generate_self_signed_cert("turn.test", "turn.test");
    let cert_dir = TempCertDir::new("hs-ratelimit", &cert);

    let tls_cfg = TlsServerConfig::new(cert_dir.cert_path(), cert_dir.key_path())
        .with_bind_addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .with_cert_reload_interval(None)
        .with_reload_on_sighup(false)
        .with_max_connections(16)
        .with_handshake_rate_limit(2, 0);

    let listeners = TurnTlsListeners::bind(tls_cfg).await.expect("bind");
    let tls_addr = listeners.local_addrs()[0];
    let (events_tx, _events_rx) = mpsc::channel::<TurnStreamEvent>(16);
    let handle = listeners.spawn(events_tx);

    let connector = tls_client_connector(&[&cert.cert_der]);
    for i in 0..2 {
        let tcp = TcpStream::connect(tls_addr).await.expect("connect");
        let _tls = connector
            .connect(ServerName::try_from("turn.test").unwrap(), tcp)
            .await
            .unwrap_or_else(|e| panic!("handshake {i} within burst should succeed: {e}"));
    }

    // 3rd handshake from the same loopback source exceeds burst=2, rate=0 and is dropped.
    let tcp3 = TcpStream::connect(tls_addr).await.expect("connect 3");
    let res3 = tokio::time::timeout(
        Duration::from_secs(2),
        connector.connect(ServerName::try_from("turn.test").unwrap(), tcp3),
    )
    .await
    .expect("rate-limited handshake must not hang");
    assert!(
        res3.is_err(),
        "3rd handshake from same source must be rate-limited"
    );

    handle.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sni_cert_resolver_exact_wildcard_and_default_fallback() {
    let default_cert = generate_self_signed_cert("default.turn.test", "default.turn.test");
    let exact_cert = generate_self_signed_cert("alpha.example.com", "alpha.example.com");
    let wildcard_cert = generate_self_signed_cert("*.example.com", "*.example.com");

    let default_dir = TempCertDir::new("sni-default", &default_cert);
    let exact_dir = TempCertDir::new("sni-exact", &exact_cert);
    let wildcard_dir = TempCertDir::new("sni-wild", &wildcard_cert);

    let provider = default_rustls_crypto_provider().expect("rustls crypto provider");
    let default_res = Arc::new(
        ReloadableCertResolver::from_pem_files(
            default_dir.cert_path(),
            default_dir.key_path(),
            Arc::clone(&provider),
        )
        .expect("load default"),
    );
    let exact_res = Arc::new(
        ReloadableCertResolver::from_pem_files(
            exact_dir.cert_path(),
            exact_dir.key_path(),
            Arc::clone(&provider),
        )
        .expect("load exact"),
    );
    let wild_res = Arc::new(
        ReloadableCertResolver::from_pem_files(
            wildcard_dir.cert_path(),
            wildcard_dir.key_path(),
            Arc::clone(&provider),
        )
        .expect("load wildcard"),
    );

    let sni = Arc::new(
        SniCertResolver::new(Arc::clone(&default_res))
            .with_host("Alpha.Example.COM", Arc::clone(&exact_res))
            .with_host("*.EXAMPLE.com", Arc::clone(&wild_res)),
    );

    // Direct resolution checks (case-insensitive exact > wildcard > default, no multi-level wildcard).
    assert_eq!(
        sni.resolve_hostname(Some("ALPHA.example.com"))
            .current_leaf_cert_der(),
        exact_cert.cert_der
    );
    assert_eq!(
        sni.resolve_hostname(Some("beta.example.com"))
            .current_leaf_cert_der(),
        wildcard_cert.cert_der
    );
    assert_eq!(
        sni.resolve_hostname(Some("deep.beta.example.com"))
            .current_leaf_cert_der(),
        default_cert.cert_der
    );
    assert_eq!(
        sni.resolve_hostname(Some("example.com"))
            .current_leaf_cert_der(),
        default_cert.cert_der
    );
    assert_eq!(
        sni.resolve_hostname(None).current_leaf_cert_der(),
        default_cert.cert_der
    );

    // Live TLS handshakes verifying the negotiated server leaf cert matches SNI.
    let demux = AlpnDemux::for_port_443(sni, provider, Duration::from_secs(5)).expect("alpn demux");
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .expect("bind");
    let addr = listener.local_addr().unwrap();

    let server_demux = demux.clone();
    let srv_task = tokio::spawn(async move {
        for _ in 0..3 {
            let (tcp, _) = listener.accept().await.expect("accept");
            let _ = server_demux.accept(tcp).await.expect("tls accept");
        }
    });

    let cases: [(&str, &[u8]); 3] = [
        ("alpha.example.com", &exact_cert.cert_der),
        ("beta.example.com", &wildcard_cert.cert_der),
        ("default.turn.test", &default_cert.cert_der),
    ];
    for (host, expected_der) in cases {
        let connector = tls_client_connector(&[expected_der]);
        let tcp = TcpStream::connect(addr).await.expect("connect");
        let tls = connector
            .connect(ServerName::try_from(host.to_owned()).unwrap(), tcp)
            .await
            .unwrap_or_else(|e| panic!("SNI handshake for {host} failed: {e}"));
        let peer_certs = tls.get_ref().1.peer_certificates().expect("peer certs");
        assert_eq!(peer_certs[0].as_ref(), expected_der);
    }
    srv_task.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn port_443_alpn_demux_routes_turn_vs_http11() {
    use tokio::io::AsyncReadExt;

    let cert = generate_self_signed_cert("turn.test", "turn.test");
    let cert_dir = TempCertDir::new("alpn-demux", &cert);
    let provider = default_rustls_crypto_provider().expect("rustls provider");
    let resolver = Arc::new(
        ReloadableCertResolver::from_pem_files(
            cert_dir.cert_path(),
            cert_dir.key_path(),
            Arc::clone(&provider),
        )
        .expect("load cert"),
    );
    let demux = Arc::new(
        AlpnDemux::for_port_443(resolver, Arc::clone(&provider), Duration::from_secs(5))
            .expect("for_port_443"),
    );

    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .expect("bind");
    let server_addr = listener.local_addr().unwrap();

    let (turn_tx, mut turn_rx) = mpsc::channel::<TurnStreamEvent>(16);
    let (http_tx, mut http_rx) = mpsc::channel::<(Option<Vec<u8>>, Vec<u8>)>(16);

    let srv_demux = Arc::clone(&demux);
    let srv_task = tokio::spawn(async move {
        for _ in 0..2 {
            let (tcp, client_addr) = listener.accept().await.expect("accept");
            let d = Arc::clone(&srv_demux);
            let t_tx = turn_tx.clone();
            let h_tx = http_tx.clone();
            tokio::spawn(async move {
                let tuple = FiveTuple {
                    client: client_addr,
                    server: server_addr,
                    protocol: TransportProtocol::TCP,
                };
                let _ = accept_with_alpn_dispatch(
                    &d,
                    tcp,
                    tuple,
                    t_tx,
                    16,
                    Duration::from_secs(5),
                    move |alpn, mut stream, _peer| async move {
                        let mut buf = vec![0u8; 64];
                        let n = stream.read(&mut buf).await.unwrap_or(0);
                        buf.truncate(n);
                        let _ = stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK")
                            .await;
                        let _ = stream.flush().await;
                        let _ = h_tx.send((alpn, buf)).await;
                    },
                )
                .await;
            });
        }
    });

    // Connection 1: ALPN = "stun.turn" -> routed straight to `turn_rx`!
    {
        let connector = tls_client_connector(&[&cert.cert_der]);
        let tcp = TcpStream::connect(server_addr).await.expect("connect turn");
        let mut tls = connector
            .connect(ServerName::try_from("turn.test").unwrap(), tcp)
            .await
            .expect("turn tls handshake");
        assert_eq!(tls.get_ref().1.alpn_protocol(), Some(TURN_TLS_ALPN));
        // Send a minimal valid 20-byte STUN Binding request so `drive_turn_stream` emits Frame.
        let mut stun_req = [0u8; 20];
        stun_req[0..2].copy_from_slice(&0x0001u16.to_be_bytes());
        stun_req[4..8].copy_from_slice(&0x2112_A442u32.to_be_bytes());
        tls.write_all(&stun_req).await.unwrap();
        tls.flush().await.unwrap();

        assert!(matches!(
            turn_rx.recv().await,
            Some(TurnStreamEvent::Opened { .. })
        ));
        match turn_rx.recv().await {
            Some(TurnStreamEvent::Frame { data, .. }) => assert_eq!(data, stun_req),
            other => panic!("expected TURN Frame event, got {other:?}"),
        }
    }

    // Connection 2: ALPN = "http/1.1" -> dispatched to the non-TURN HTTPS callback!
    {
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(cert.cert_der.clone()))
            .unwrap();
        let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        cfg.alpn_protocols = vec![HTTP11_ALPN.to_vec()];
        let connector = TlsConnector::from(Arc::new(cfg));

        let tcp = TcpStream::connect(server_addr).await.expect("connect http");
        let mut tls = connector
            .connect(ServerName::try_from("turn.test").unwrap(), tcp)
            .await
            .expect("http tls handshake");
        assert_eq!(tls.get_ref().1.alpn_protocol(), Some(HTTP11_ALPN));
        tls.write_all(b"GET /health HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        tls.flush().await.unwrap();

        let mut resp = vec![0u8; 64];
        let n = tls.read(&mut resp).await.unwrap();
        assert!(std::str::from_utf8(&resp[..n]).unwrap().contains("200 OK"));

        let (alpn, req_bytes) = http_rx.recv().await.expect("http handler called");
        assert_eq!(alpn.as_deref(), Some(HTTP11_ALPN));
        assert_eq!(req_bytes, b"GET /health HTTP/1.1\r\n\r\n");
    }

    srv_task.await.unwrap();
}
