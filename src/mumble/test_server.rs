//! A real Murmur (`mumble-server`) run for one test, a second client to observe
//! the transport through it, and helpers to build a `Mumble` transport.
//!
//! Murmur must be installed (`apt install mumble-server`). Set `MURMUR_BIN` if
//! it is not on `PATH` under that name.

use std::{
    collections::HashMap,
    fs::File,
    net::TcpListener,
    os::unix::fs::MetadataExt,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

use protobuf::Message as ProtobufMessage;
use rcgen::{generate_simple_self_signed, CertifiedKey};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{broadcast, mpsc},
    time::{self, Duration, Instant},
};
use tokio_rustls::{
    rustls::{
        pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName},
        ClientConfig,
    },
    TlsConnector,
};

use super::{build_packet, cert_verifier::MumbleCertVerifier, mumble, Mumble};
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
pub(super) const USER_STATS: u16 = 22;

const SUPERUSER_PASSWORD: &str = "superuser-test-password";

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
        false,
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

fn temp_path(name: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    std::env::temp_dir().join(format!(
        "pipo-test-{}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst),
        name
    ))
}

/// A self-signed certificate written to disk in the DER form `server_cert`
/// expects. The file is removed on drop.
pub(super) struct TestCert {
    pub der: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
    cert_pem: String,
    key_pem: String,
    pub path: PathBuf,
}

impl TestCert {
    pub fn new() -> TestCert {
        let CertifiedKey { cert, signing_key } =
            generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let path = temp_path("cert.der");
        std::fs::write(&path, cert.der()).unwrap();
        TestCert {
            der: cert.der().clone(),
            key: PrivatePkcs8KeyDer::from(signing_key.serialize_der()),
            cert_pem: cert.pem(),
            key_pem: signing_key.serialize_pem(),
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

/// For testing what gets logged: run the calling test again in a child process
/// and return its stderr. In that child this returns `None`, and the test goes
/// on to run its scenario.
pub(super) async fn stderr_of_rerun(test: &str) -> Option<String> {
    const SCENARIO: &str = "PIPO_TEST_SCENARIO";
    if std::env::var(SCENARIO).as_deref() == Ok(test) {
        return None;
    }
    let child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture"])
        .env(SCENARIO, test)
        .kill_on_drop(true)
        .output();
    let output = time::timeout(Duration::from_secs(60), child)
        .await
        .expect("the scenario hung")
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "the scenario for {} did not run cleanly:\n{}\n{}",
        test,
        stdout,
        stderr
    );
    Some(stderr)
}

/// A running Murmur with a channel `general`. Killed and cleaned up on drop.
pub(super) struct Murmur {
    pub addr: String,
    pub cert: TestCert,
    /// The ID Murmur gave `general`.
    pub general: u32,
    password: Option<String>,
    dir: PathBuf,
    child: Option<Child>,
}

impl Murmur {
    pub async fn start() -> Murmur {
        Murmur::configured(None, 30).await
    }

    /// `password` is the server password; `timeout` is how many seconds Murmur
    /// waits for a ping before dropping a client.
    pub async fn configured(password: Option<&str>, timeout: u32) -> Murmur {
        Murmur::launch(password, timeout, 1024 * 1024).await
    }

    /// A server that refuses text messages longer than `limit` bytes.
    pub async fn limiting_messages_to(limit: usize) -> Murmur {
        Murmur::launch(None, 30, limit).await
    }

    async fn launch(password: Option<&str>, timeout: u32, message_limit: usize) -> Murmur {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let dir = temp_path("murmur");
        std::fs::create_dir(&dir).unwrap();
        let cert = TestCert::new();
        std::fs::write(dir.join("cert.pem"), &cert.cert_pem).unwrap();
        std::fs::write(dir.join("key.pem"), &cert.key_pem).unwrap();
        let dir_name = dir.display();
        // Run as root (some containers), Murmur would switch to its service
        // account, which cannot open the files in `dir`.
        let uname = match std::fs::metadata("/proc/self") {
            Ok(me) if me.uid() == 0 => "uname=root\n",
            _ => "",
        };
        std::fs::write(
            dir.join("murmur.ini"),
            format!(
                "{uname}\
                 database={dir_name}/murmur.sqlite\n\
                 host=127.0.0.1\n\
                 port={port}\n\
                 serverpassword={password}\n\
                 sslCert={dir_name}/cert.pem\n\
                 sslKey={dir_name}/key.pem\n\
                 timeout={timeout}\n\
                 textmessagelength={message_limit}\n\
                 imagemessagelength={message_limit}\n\
                 messageburst=1000\n\
                 messagelimit=1000\n\
                 autobanAttempts=0\n\
                 bonjour=false\n\
                 ice=\n",
                password = password.unwrap_or(""),
            ),
        )
        .unwrap();

        let mut murmur = Murmur {
            addr: format!("127.0.0.1:{}", port),
            cert,
            general: 0,
            password: password.map(str::to_string),
            dir,
            child: None,
        };
        let status = murmur
            .command()
            .args(["-supw", SUPERUSER_PASSWORD])
            .status()
            .expect("could not run Murmur; install mumble-server or set MURMUR_BIN");
        assert!(status.success(), "{}", murmur.log());
        murmur.restart().await;
        murmur.general = murmur.create_channel("general").await;
        murmur
    }

    fn command(&self) -> Command {
        let binary = std::env::var("MURMUR_BIN").unwrap_or_else(|_| "mumble-server".to_string());
        let log = File::options()
            .create(true)
            .append(true)
            .open(self.dir.join("murmur.log"))
            .unwrap();
        let mut command = Command::new(binary);
        command
            .arg("-ini")
            .arg(self.dir.join("murmur.ini"))
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log));
        command
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("murmur.log")).unwrap_or_default()
    }

    /// Freeze the server, so that it stops reading from its sockets.
    pub fn pause(&self) {
        self.signal("-STOP");
    }

    pub fn resume(&self) {
        self.signal("-CONT");
    }

    fn signal(&self, signal: &str) {
        let pid = self.child.as_ref().expect("Murmur is not running").id();
        let status = Command::new("kill")
            .args([signal, &pid.to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    }

    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// (Re)start on the same port, database and certificate.
    pub async fn restart(&mut self) {
        self.stop();
        self.child = Some(self.command().arg("-fg").spawn().unwrap());
        let deadline = Instant::now() + WAIT;
        while TcpStream::connect(&self.addr).await.is_err() {
            assert!(
                Instant::now() < deadline,
                "Murmur did not start:\n{}",
                self.log()
            );
            time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub async fn create_channel(&self, name: &str) -> u32 {
        let mut admin = self.login("SuperUser", Some(SUPERUSER_PASSWORD)).await;
        let mut channel = mumble::ChannelState::new();
        channel.set_parent(0);
        channel.set_name(name.to_string());
        admin.send(CHANNEL_STATE, &channel).await;
        loop {
            let created: mumble::ChannelState = admin.expect(CHANNEL_STATE).await;
            if created.name() == name {
                return created.channel_id();
            }
        }
    }

    /// A transport that pins this server's certificate.
    pub async fn client(&self) -> Fixture {
        fixture(
            self.addr.clone(),
            self.password.as_deref(),
            Some(self.cert.path_string()),
        )
        .await
    }

    /// Another user, logged in and placed in the root channel.
    pub async fn peer(&self, name: &str) -> Peer {
        self.login(name, self.password.as_deref()).await
    }

    /// A user with the rights to ask about other users.
    pub async fn admin(&self) -> Peer {
        self.login("SuperUser", Some(SUPERUSER_PASSWORD)).await
    }

    async fn login(&self, name: &str, password: Option<&str>) -> Peer {
        let config = ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(MumbleCertVerifier::new(
                self.cert.der.clone(),
            )))
            .with_no_client_auth();
        let socket = TcpStream::connect(&self.addr).await.unwrap();
        let stream = TlsConnector::from(Arc::new(config))
            .connect(ServerName::try_from("localhost").unwrap(), socket)
            .await
            .unwrap();
        let (mut reader, writer) = tokio::io::split(stream);

        // Read in a task so that a timed out wait never loses half a frame.
        let (frames_tx, frames) = mpsc::unbounded_channel();
        let reading = tokio::spawn(async move {
            while let Ok(typ) = reader.read_u16().await {
                let Ok(len) = reader.read_u32().await else {
                    break;
                };
                let mut payload = vec![0; len as usize];
                if reader.read_exact(&mut payload).await.is_err() {
                    break;
                }
                if frames_tx.send((typ, payload)).is_err() {
                    break;
                }
            }
        });
        let mut peer = Peer {
            writer,
            frames,
            reading,
            session: 0,
            users: HashMap::new(),
        };

        let mut version = mumble::Version::new();
        version.set_version(super::MUMBLE_VERSION);
        peer.send(VERSION, &version).await;
        let mut auth = mumble::Authenticate::new();
        auth.set_username(name.to_string());
        if let Some(password) = password {
            auth.set_password(password.to_string());
        }
        peer.send(AUTHENTICATE, &auth).await;
        let sync: mumble::ServerSync = peer.expect(SERVER_SYNC).await;
        peer.session = sync.session();
        peer
    }
}

impl Drop for Murmur {
    fn drop(&mut self) {
        self.stop();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A second Mumble client, seeing what any user of the server would see.
pub(super) struct Peer {
    writer: tokio::io::WriteHalf<tokio_rustls::client::TlsStream<TcpStream>>,
    frames: mpsc::UnboundedReceiver<(u16, Vec<u8>)>,
    reading: tokio::task::JoinHandle<()>,
    pub session: u32,
    /// Every UserState seen so far, by session, in the order received.
    users: HashMap<u32, Vec<mumble::UserState>>,
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.reading.abort();
    }
}

impl Peer {
    pub async fn send<M: ProtobufMessage>(&mut self, typ: u16, message: &M) {
        let packet = build_packet(typ, message).unwrap();
        self.writer.write_all(&packet).await.unwrap();
        self.writer.flush().await.unwrap();
    }

    async fn next_frame(&mut self) -> (u16, Vec<u8>) {
        let (typ, payload) = self.frames.recv().await.expect("Murmur hung up");
        assert_ne!(typ, REJECT, "Murmur rejected the peer");
        if typ == USER_STATE {
            let user = mumble::UserState::parse_from_bytes(&payload).unwrap();
            self.users.entry(user.session()).or_default().push(user);
        }
        (typ, payload)
    }

    /// The next message of type `typ`; anything else is passed over.
    pub async fn expect<M: ProtobufMessage>(&mut self, typ: u16) -> M {
        time::timeout(WAIT, async {
            loop {
                let (got, payload) = self.next_frame().await;
                if got == typ {
                    return M::parse_from_bytes(&payload).unwrap();
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for message type {}", typ))
    }

    /// Wait for a user named `name` to have sent a state matching `matches`,
    /// and return their session.
    pub async fn wait_for_user(
        &mut self,
        name: &str,
        matches: impl Fn(&mumble::UserState) -> bool,
    ) -> u32 {
        time::timeout(WAIT, async {
            loop {
                let found = self.users.iter().find(|(_, states)| {
                    states.iter().any(|s| s.name() == name) && states.iter().any(&matches)
                });
                if let Some((session, _)) = found {
                    return *session;
                }
                self.next_frame().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for user {}", name))
    }

    /// Every UserState received so far about `session`.
    pub fn states_of(&self, session: u32) -> &[mumble::UserState] {
        self.users.get(&session).map_or(&[], Vec::as_slice)
    }

    pub async fn join(&mut self, channel_id: u32) {
        let mut state = mumble::UserState::new();
        state.set_session(self.session);
        state.set_channel_id(channel_id);
        self.send(USER_STATE, &state).await;
        loop {
            let seen: mumble::UserState = self.expect(USER_STATE).await;
            if seen.session() == self.session && seen.channel_id() == channel_id {
                return;
            }
        }
    }
}
