//! Integration tests: the real transport talking TLS to a fake Mumble server.

use tokio_rustls::rustls::pki_types::PrivateKeyDer;

use super::test_server::*;
use super::*;

/// Run the transport in the background; aborted when dropped.
struct Running(tokio::task::JoinHandle<anyhow::Result<()>>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Running {
    fn start(mut mumble: Mumble) -> Running {
        Running(tokio::spawn(async move { mumble.run().await }))
    }

    /// The error `run()` ends with. Panics if `run()` itself panicked.
    async fn error(mut self) -> String {
        let result = time::timeout(WAIT, &mut self.0)
            .await
            .expect("run() should return")
            .expect("run() panicked");
        format!("{:#}", result.unwrap_err())
    }
}

/// A connected transport that already knows its own session and the channel,
/// for testing the outbound path by itself.
async fn connected(server: &FakeServer) -> (Fixture, Session) {
    let mut fx = server.client(None).await;
    let (connected, mut session) = tokio::join!(fx.mumble.connect(), server.accept());
    connected.unwrap();
    session.read_login().await;
    fx.mumble.actor_id = Some(7);
    fx.mumble
        .channels
        .get_mut(&"general".to_string())
        .unwrap()
        .0 = Some(Arc::new(channel_state(1, "general")));
    (fx, session)
}

async fn next_bus_message(bus: &mut broadcast::Receiver<Message>) -> Message {
    time::timeout(WAIT, bus.recv())
        .await
        .expect("nothing arrived on the bus")
        .unwrap()
}

#[tokio::test]
async fn logs_in_with_version_and_credentials() {
    let server = FakeServer::start().await;
    let _running = Running::start(server.client(Some("sekrit")).await.mumble);
    let mut session = server.accept().await;

    let (version, auth) = session.read_login().await;

    assert_eq!(version.version(), MUMBLE_VERSION);
    assert_eq!(version.release(), "PIPO");
    assert_eq!(auth.username(), "pipo");
    assert_eq!(auth.password(), "sekrit");
}

#[tokio::test]
async fn omits_the_password_when_none_is_configured() {
    let server = FakeServer::start().await;
    let _running = Running::start(server.client(None).await.mumble);
    let mut session = server.accept().await;

    let (_, auth) = session.read_login().await;

    assert!(!auth.has_password());
}

#[tokio::test]
async fn pings_the_server_once_connected() {
    let server = FakeServer::start().await;
    let _running = Running::start(server.client(None).await.mumble);
    let mut session = server.accept().await;
    session.read_login().await;

    session.expect::<mumble::Ping>(PING).await;
}

#[tokio::test]
async fn mutes_and_deafens_itself_after_server_sync() {
    let server = FakeServer::start().await;
    let _running = Running::start(server.client(None).await.mumble);
    let mut session = server.accept().await;

    let state = session.sync().await;

    assert_eq!(state.actor(), 7);
    assert!(state.self_mute());
    assert!(state.self_deaf());
}

#[tokio::test]
async fn several_frames_in_one_read_are_all_handled() {
    let server = FakeServer::start().await;
    let _running = Running::start(server.client(None).await.mumble);
    let mut session = server.accept().await;
    session.read_login().await;

    let mut bytes = build_packet(USER_STATE, &user_state(7, "pipo")).unwrap();
    bytes.extend(build_packet(SERVER_SYNC, &mumble::ServerSync::new()).unwrap());
    session.send_raw(&bytes).await;

    session.expect::<mumble::UserState>(USER_STATE).await;
}

#[tokio::test]
async fn text_from_the_bus_is_formatted_and_escaped() {
    let server = FakeServer::start().await;
    let (mut fx, mut session) = connected(&server).await;

    fx.mumble
        .handle_pipo_message("general", bus_text(0, "<bob>", "1 < 2 & 3", false))
        .await
        .unwrap();

    let sent: mumble::TextMessage = session.expect(TEXT_MESSAGE).await;
    assert_eq!(sent.actor(), 7);
    assert_eq!(sent.channel_id, [1]);
    assert_eq!(
        sent.message(),
        "I!<font color=\"#3ae\"><b>&lt;bob&gt;</b></font>: 1 &lt; 2 &amp; 3"
    );
}

#[tokio::test]
async fn edits_from_the_bus_are_marked() {
    let server = FakeServer::start().await;
    let (mut fx, mut session) = connected(&server).await;

    fx.mumble
        .handle_pipo_message("general", bus_text(0, "bob", "fixed", true))
        .await
        .unwrap();

    let sent: mumble::TextMessage = session.expect(TEXT_MESSAGE).await;
    assert!(sent.message().ends_with(": <b>EDIT:</b> fixed"));
}

#[tokio::test]
async fn actions_from_the_bus_are_formatted() {
    let server = FakeServer::start().await;
    let (mut fx, mut session) = connected(&server).await;
    let action = Message::Action {
        sender: 0,
        pipo_id: 1,
        transport: "irc".to_string(),
        username: "bob".to_string(),
        avatar_url: None,
        thread: None,
        message: Some("waves".to_string()),
        attachments: None,
        is_edit: false,
        irc_flag: false,
    };

    fx.mumble
        .handle_pipo_message("general", action)
        .await
        .unwrap();

    let sent: mumble::TextMessage = session.expect(TEXT_MESSAGE).await;
    assert_eq!(
        sent.message(),
        "<i>*I!<font color=\"#3ae\"><b>bob</b></font> waves</i>"
    );
}

#[tokio::test]
async fn own_and_unsupported_bus_messages_send_nothing() {
    let server = FakeServer::start().await;
    let (mut fx, mut session) = connected(&server).await;
    let ignored = [
        bus_text(TRANSPORT_ID, "bob", "my own echo", false),
        Message::Bot {
            sender: 0,
            pipo_id: 1,
            transport: "irc".to_string(),
            message: Some("beep".to_string()),
            attachments: None,
            is_edit: false,
        },
        Message::Delete {
            sender: 0,
            pipo_id: 1,
            transport: "irc".to_string(),
        },
    ];
    for message in ignored {
        fx.mumble
            .handle_pipo_message("general", message)
            .await
            .unwrap();
    }
    fx.mumble
        .handle_pipo_message("general", bus_text(0, "bob", "sentinel", false))
        .await
        .unwrap();

    // The first thing on the wire is the sentinel.
    let sent: mumble::TextMessage = session.expect(TEXT_MESSAGE).await;
    assert!(sent.message().ends_with("sentinel"));
}

#[tokio::test]
async fn sending_fails_without_a_session_or_channel_id() {
    let mut fx = fixture("127.0.0.1:1".to_string(), None, None).await;

    let error = fx
        .mumble
        .handle_pipo_message("general", bus_text(0, "bob", "hi", false))
        .await
        .unwrap_err();
    assert!(format!("{:#}", error).contains("actor ID"), "{:#}", error);

    fx.mumble.actor_id = Some(7);
    let error = fx
        .mumble
        .handle_pipo_message("general", bus_text(0, "bob", "hi", false))
        .await
        .unwrap_err();
    assert!(format!("{:#}", error).contains("channel ID"), "{:#}", error);
}

#[tokio::test]
#[ignore = "known bug: ChannelState is never stored, so nothing is relayed to the bus"]
async fn relays_mumble_text_to_the_bus() {
    let server = FakeServer::start().await;
    let fx = server.client(None).await;
    let mut bus = fx.bus.subscribe();
    let _running = Running::start(fx.mumble);
    let mut session = server.accept().await;
    let state = session.sync().await;
    assert_eq!(state.listening_channel_add, [1]);

    session
        .send(TEXT_MESSAGE, &text_message(8, 1, "hello"))
        .await;

    let Message::Text {
        username, message, ..
    } = next_bus_message(&mut bus).await
    else {
        panic!("expected a Text message");
    };
    assert_eq!(username, "alice");
    assert_eq!(message.as_deref(), Some("hello"));
}

#[tokio::test]
#[ignore = "known bug: ChannelState is never stored, so bus messages have no destination"]
async fn relays_bus_text_to_mumble() {
    let server = FakeServer::start().await;
    let fx = server.client(None).await;
    let bus = fx.bus.clone();
    let _running = Running::start(fx.mumble);
    let mut session = server.accept().await;
    session.sync().await;

    bus.send(bus_text(0, "bob", "hello", false)).unwrap();

    let sent: mumble::TextMessage = session.expect(TEXT_MESSAGE).await;
    assert_eq!(sent.channel_id, [1]);
    assert!(sent.message().ends_with(": hello"));
}

/// Send one frame in two writes, split after `at` bytes, then check the
/// transport acted on it.
async fn split_frame_is_reassembled(at: usize) {
    let server = FakeServer::start().await;
    let running = Running::start(server.client(None).await.mumble);
    let mut session = server.accept().await;
    session.read_login().await;
    session.send(USER_STATE, &user_state(7, "pipo")).await;

    let frame = build_packet(SERVER_SYNC, &{
        let mut sync = mumble::ServerSync::new();
        sync.set_welcome_text("welcome".repeat(20));
        sync
    })
    .unwrap();
    session.send_raw(&frame[..at]).await;
    time::sleep(Duration::from_millis(200)).await;
    if running.0.is_finished() {
        panic!(
            "transport died on a partial frame: {}",
            running.error().await
        );
    }
    session.send_raw(&frame[at..]).await;

    session.expect::<mumble::UserState>(USER_STATE).await;
}

#[tokio::test]
#[ignore = "known bug: run() panics when a frame spans two reads"]
async fn frame_split_in_the_payload_is_reassembled() {
    split_frame_is_reassembled(20).await;
}

#[tokio::test]
#[ignore = "known bug: run() panics when a header spans two reads"]
async fn frame_split_in_the_header_is_reassembled() {
    split_frame_is_reassembled(3).await;
}

#[tokio::test]
async fn large_outgoing_message_arrives_intact() {
    let server = FakeServer::start().await;
    let (mut fx, mut session) = connected(&server).await;
    let body = "x".repeat(256 * 1024);
    let message = bus_text(0, "bob", &body, false);

    let (sent, received) = tokio::join!(
        fx.mumble.handle_pipo_message("general", message),
        session.expect::<mumble::TextMessage>(TEXT_MESSAGE),
    );

    sent.unwrap();
    assert!(received.message().ends_with(&body));
    // The stream must still be in step afterwards.
    fx.mumble.send_ping().await.unwrap();
    assert_eq!(session.read_frame().await.0, PING);
}

#[tokio::test]
#[ignore = "known bug: a server without a port is dialled as-is instead of on 64738"]
async fn port_defaults_to_64738() {
    let mut fx = fixture("127.0.0.1".to_string(), None, None).await;

    // Whether or not anything listens there, the address must be usable.
    if let Err(error) = fx.mumble.connect().await {
        let error = format!("{:#}", error);
        assert!(!error.contains("invalid socket address"), "{}", error);
    }
}

#[tokio::test]
async fn a_different_certificate_is_refused() {
    let server = FakeServer::start().await;
    let other = TestCert::new();
    let fx = fixture(server.addr.to_string(), None, Some(other.path_string())).await;
    let running = Running::start(fx.mumble);

    assert!(server.try_accept().await.is_err());
    let error = running.error().await;
    assert!(error.contains("does not match"), "{}", error);
}

#[tokio::test]
async fn a_self_signed_certificate_is_refused_unless_pinned() {
    let server = FakeServer::start().await;
    let fx = fixture(server.addr.to_string(), None, None).await;
    let running = Running::start(fx.mumble);

    assert!(server.try_accept().await.is_err());
    let error = running.error().await;
    assert!(error.contains("invalid peer certificate"), "{}", error);
}

/// The pinned certificate is public, so presenting it proves nothing: the
/// server must also sign the handshake with the matching key.
async fn assert_impostor_is_refused(version: &'static rustls::SupportedProtocolVersion) {
    let cert = TestCert::new();
    let other_key = rcgen::KeyPair::generate().unwrap();
    let impostor = FakeServer::speaking(
        &[version],
        cert,
        PrivateKeyDer::try_from(other_key.serialize_der()).unwrap(),
    )
    .await;
    let running = Running::start(impostor.client(None).await.mumble);

    assert!(
        impostor.try_accept().await.is_err(),
        "the transport completed a handshake with an impostor"
    );
    let error = running.error().await;
    assert!(error.contains("BadSignature"), "{}", error);
}

#[tokio::test]
async fn the_pinned_certificate_without_its_key_is_refused_over_tls13() {
    assert_impostor_is_refused(&rustls::version::TLS13).await;
}

#[tokio::test]
async fn the_pinned_certificate_without_its_key_is_refused_over_tls12() {
    assert_impostor_is_refused(&rustls::version::TLS12).await;
}

#[tokio::test]
async fn the_pinned_certificate_is_accepted_over_tls12() {
    let cert = TestCert::new();
    let key = PrivateKeyDer::from(cert.key_der());
    let server = FakeServer::speaking(&[&rustls::version::TLS12], cert, key).await;
    let _running = Running::start(server.client(None).await.mumble);

    assert!(server.try_accept().await.is_ok());
}

#[tokio::test]
async fn a_missing_certificate_file_is_an_error() {
    let fx = fixture(
        "127.0.0.1:1".to_string(),
        None,
        Some("/nonexistent/pipo.der".to_string()),
    )
    .await;

    let error = Running::start(fx.mumble).error().await;

    assert!(error.contains("Failed to connect"), "{}", error);
}
