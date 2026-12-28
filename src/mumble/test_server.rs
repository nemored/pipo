//! A fake Mumble server (TLS, length-prefixed protobuf) that a test drives by
//! hand, plus helpers to build a `Mumble` transport pointed at it.

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

use protobuf::Message as ProtobufMessage;
use rcgen::{generate_simple_self_signed, CertifiedKey};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::broadcast,
    time::{self, Duration},
};
use tokio_rustls::{
    rustls::{
        self,
        pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
        server::{ClientHello, ResolvesServerCert},
        sign, ServerConfig,
    },
    server::TlsStream,
    TlsAcceptor,
};

use super::{build_packet, mumble, Mumble};
use crate::{test_support::TestDb, Message};

pub(super) const TRANSPORT_ID: usize = 3;
pub(super) const WAIT: Duration = Duration::from_secs(10);

pub(super) const VERSION: u16 = 0;
pub(super) const AUTHENTICATE: u16 = 2;
pub(super) const PING: u16 = 3;
pub(super) const REJECT: u16 = 4;
pub(super) const SERVER_SYNC: u16 = 5;
pub(super) const CHANNEL_REMOVE: u16 = 6;
pub(super) const CHANNEL_STATE: u16 = 7;
pub(super) const USER_REMOVE: u16 = 8;
pub(super) const USER_STATE: u16 = 9;
pub(super) const TEXT_MESSAGE: u16 = 11;

pub(super) fn channel_state(id: u32, name: &str) -> mumble::ChannelState {
    let mut channel = mumble::ChannelState::new();
    channel.set_channel_id(id);
    channel.set_name(name.to_string());
    channel
}

pub(super) fn user_state(session: u32, name: &str) -> mumble::UserState {
    let mut user = mumble::UserState::new();
    user.set_session(session);
    user.set_name(name.to_string());
    user
}

pub(super) fn text_message(actor: u32, channel_id: u32, body: &str) -> mumble::TextMessage {
    let mut message = mumble::TextMessage::new();
    message.set_actor(actor);
    message.channel_id = vec![channel_id];
    message.set_message(body.to_string());
    message
}

/// A `Text` bus message as another transport would send it.
pub(super) fn bus_text(sender: usize, username: &str, body: &str, is_edit: bool) -> Message {
    Message::Text {
        sender,
        pipo_id: 1,
        transport: "irc".to_string(),
        username: username.to_string(),
        avatar_url: None,
        thread: None,
        message: Some(body.to_string()),
        attachments: None,
        is_edit,
        irc_flag: false,
    }
}

/// A transport with one mapping, channel `general` <-> bus `main`.
pub(super) struct Fixture {
    pub mumble: Mumble,
    pub bus: broadcast::Sender<Message>,
    pub db: TestDb,
    pub pipo_id: Arc<Mutex<i64>>,
}

pub(super) async fn fixture(
    server: String,
    password: Option<&str>,
    server_cert: Option<String>,
) -> Fixture {
    let db = TestDb::new().await;
    let (bus, _) = broadcast::channel(16);
    let pipo_id = Arc::new(Mutex::new(1));
    let mumble = Mumble::new(
        TRANSPORT_ID,
        Arc::new(server),
        Arc::new(password.map(str::to_string)),
        Arc::new("pipo".to_string()),
        Arc::new(None),
        Arc::new(server_cert),
        None,
        &HashMap::from([("main".to_string(), bus.clone())]),
        &HashMap::from([(
            Arc::new("general".to_string()),
            Arc::new("main".to_string()),
        )]),
        &HashMap::new(),
        pipo_id.clone(),
        db.pool.clone(),
    )
    .await
    .unwrap();
    Fixture {
        mumble,
        bus,
        db,
        pipo_id,
    }
}

/// A self-signed certificate written to disk in the DER form `server_cert`
/// expects. The file is removed on drop.
pub(super) struct TestCert {
    pub der: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
    pub path: PathBuf,
}

impl TestCert {
    pub fn new() -> TestCert {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let CertifiedKey { cert, signing_key } =
            generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let path = std::env::temp_dir().join(format!(
            "pipo-test-{}-{}.der",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::write(&path, cert.der()).unwrap();
        TestCert {
            der: cert.der().clone(),
            key: PrivatePkcs8KeyDer::from(signing_key.serialize_der()),
            path,
        }
    }

    pub fn key_der(&self) -> PrivatePkcs8KeyDer<'static> {
        self.key.clone_key()
    }

    pub fn path_string(&self) -> String {
        self.path.to_str().unwrap().to_string()
    }
}

impl Drop for TestCert {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Serves whatever it is given, without checking that the key fits the
/// certificate, so a test can play an impostor.
#[derive(Debug)]
struct Unchecked(Arc<sign::CertifiedKey>);

impl ResolvesServerCert for Unchecked {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<sign::CertifiedKey>> {
        Some(self.0.clone())
    }
}

pub(super) struct FakeServer {
    pub addr: SocketAddr,
    pub cert: TestCert,
    listener: TcpListener,
    acceptor: TlsAcceptor,
}

impl FakeServer {
    pub async fn start() -> FakeServer {
        let cert = TestCert::new();
        let key = PrivateKeyDer::from(cert.key.clone_key());
        FakeServer::serving(cert, key).await
    }

    /// Present `cert` while signing the handshake with `key`.
    pub async fn serving(cert: TestCert, key: PrivateKeyDer<'static>) -> FakeServer {
        FakeServer::speaking(rustls::ALL_VERSIONS, cert, key).await
    }

    /// Like `serving`, limited to the given TLS versions.
    pub async fn speaking(
        versions: &[&'static rustls::SupportedProtocolVersion],
        cert: TestCert,
        key: PrivateKeyDer<'static>,
    ) -> FakeServer {
        let builder = ServerConfig::builder_with_protocol_versions(versions);
        let key = builder
            .crypto_provider()
            .key_provider
            .load_private_key(key)
            .unwrap();
        let certified = sign::CertifiedKey::new(vec![cert.der.clone()], key);
        let config: rustls::ServerConfig = builder
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(Unchecked(Arc::new(certified))));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        FakeServer {
            addr: listener.local_addr().unwrap(),
            cert,
            listener,
            acceptor: TlsAcceptor::from(Arc::new(config)),
        }
    }

    /// A transport that pins this server's certificate.
    pub async fn client(&self, password: Option<&str>) -> Fixture {
        fixture(
            self.addr.to_string(),
            password,
            Some(self.cert.path_string()),
        )
        .await
    }

    /// Accept one TCP connection and attempt the TLS handshake.
    pub async fn try_accept(&self) -> std::io::Result<Session> {
        let (sock, _) = time::timeout(WAIT, self.listener.accept())
            .await
            .expect("no connection from the transport")?;
        let stream = time::timeout(WAIT, self.acceptor.accept(sock))
            .await
            .expect("TLS handshake stalled")?;
        Ok(Session { stream })
    }

    pub async fn accept(&self) -> Session {
        self.try_accept().await.expect("TLS handshake failed")
    }
}

/// The server's end of one connection.
pub(super) struct Session {
    stream: TlsStream<TcpStream>,
}

impl Session {
    /// The next frame from the client, as (type, payload).
    pub async fn read_frame(&mut self) -> (u16, Vec<u8>) {
        time::timeout(WAIT, async {
            let typ = self.stream.read_u16().await.expect("connection ended");
            let len = self.stream.read_u32().await.unwrap() as usize;
            assert!(len <= super::MAX_PAYLOAD, "bogus frame length {}", len);
            let mut payload = vec![0; len];
            self.stream.read_exact(&mut payload).await.unwrap();
            (typ, payload)
        })
        .await
        .expect("timed out waiting for a frame")
    }

    /// The next frame, which must be of type `typ`; pings are skipped.
    pub async fn expect<M: ProtobufMessage>(&mut self, typ: u16) -> M {
        // One deadline for the whole wait: the transport's pings arrive often
        // enough to keep restarting the timeout on each single read.
        time::timeout(WAIT, async {
            loop {
                let (got, payload) = self.read_frame().await;
                if got == PING && typ != PING {
                    continue;
                }
                assert_eq!(got, typ, "unexpected frame type");
                return M::parse_from_bytes(&payload).unwrap();
            }
        })
        .await
        .expect("timed out waiting for a frame")
    }

    pub async fn send_raw(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).await.unwrap();
        self.stream.flush().await.unwrap();
    }

    pub async fn send<M: ProtobufMessage>(&mut self, typ: u16, message: &M) {
        self.send_raw(&build_packet(typ, message).unwrap()).await;
    }

    /// Consume the client's opening Version and Authenticate frames.
    pub async fn read_login(&mut self) -> (mumble::Version, mumble::Authenticate) {
        (self.expect(VERSION).await, self.expect(AUTHENTICATE).await)
    }

    /// Log the client in to a server with channel `general` (id 1) and users
    /// `pipo` (session 7) and `alice` (session 8). Returns the UserState the
    /// client answers ServerSync with, by which time it has handled it all.
    pub async fn sync(&mut self) -> mumble::UserState {
        self.read_login().await;
        self.send(CHANNEL_STATE, &channel_state(1, "general")).await;
        self.send(USER_STATE, &user_state(7, "pipo")).await;
        self.send(USER_STATE, &user_state(8, "alice")).await;
        self.send(SERVER_SYNC, &mumble::ServerSync::new()).await;
        self.expect(USER_STATE).await
    }

    pub async fn close(mut self) {
        let _ = self.stream.shutdown().await;
    }
}
