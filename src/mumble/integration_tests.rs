//! Integration tests: the real transport talking to a real Murmur.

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
/// for testing the outbound path by itself, and a peer in that channel.
async fn connected(server: &Murmur) -> (Fixture, Peer) {
    let mut peer = server.peer("alice").await;
    peer.join(server.general).await;
    let mut fx = server.client().await;
    fx.mumble.connect().await.unwrap();
    fx.mumble.actor_id = Some(peer.wait_for_user("pipo", |_| true).await);
    fx.mumble
        .channels
        .get_mut(&"general".to_string())
        .unwrap()
        .0 = Some(Arc::new(channel_state(server.general, "general")));
    (fx, peer)
}

/// Wait until the transport has finished joining, as another user sees it.
async fn joined(peer: &mut Peer) -> u32 {
    peer.wait_for_user("pipo", |s| s.self_deaf()).await
}

async fn next_bus_message(bus: &mut broadcast::Receiver<Message>) -> Message {
    time::timeout(WAIT, bus.recv())
        .await
        .expect("nothing arrived on the bus")
        .unwrap()
}

#[tokio::test]
async fn logs_in_under_its_nickname_with_the_password() {
    let server = Murmur::configured(Some("sekrit"), 30).await;
    let mut admin = server.admin().await;
    let _running = Running::start(server.client().await.mumble);

    let session = admin.wait_for_user("pipo", |_| true).await;
    let mut request = crate::protos::Mumble::UserStats::new();
    request.set_session(session);
    admin.send(USER_STATS, &request).await;
    let stats: mumble::UserStats = admin.expect(USER_STATS).await;

    assert_eq!(stats.version.release(), "PIPO");
}

#[tokio::test]
async fn pings_often_enough_to_stay_connected() {
    let server = Murmur::configured(None, 15).await;
    let running = Running::start(server.client().await.mumble);

    time::sleep(Duration::from_secs(25)).await;

    assert!(!running.0.is_finished(), "{}", running.error().await);
    server
        .peer("alice")
        .await
        .wait_for_user("pipo", |_| true)
        .await;
}

#[tokio::test]
async fn mutes_deafens_and_listens_after_server_sync() {
    let server = Murmur::start().await;
    let mut peer = server.peer("alice").await;
    let _running = Running::start(server.client().await.mumble);

    joined(&mut peer).await;

    peer.wait_for_user("pipo", |s| s.self_mute() && s.self_deaf())
        .await;
    let general = server.general;
    peer.wait_for_user("pipo", |s| s.listening_channel_add.contains(&general))
        .await;
}

#[tokio::test]
async fn text_from_the_bus_is_formatted_and_escaped() {
    let server = Murmur::start().await;
    let (mut fx, mut peer) = connected(&server).await;

    fx.mumble
        .handle_pipo_message("general", bus_text(0, "<bob>", "1 < 2 & 3", false))
        .await
        .unwrap();

    let sent: mumble::TextMessage = peer.expect(TEXT_MESSAGE).await;
    assert_eq!(Some(sent.actor()), fx.mumble.actor_id);
    assert_eq!(sent.channel_id, [server.general]);
    assert_eq!(
        sent.message(),
        "I!<font color=\"#3ae\"><b>&lt;bob&gt;</b></font>: 1 &lt; 2 &amp; 3"
    );
}

#[tokio::test]
async fn edits_from_the_bus_are_marked() {
    let server = Murmur::start().await;
    let (mut fx, mut peer) = connected(&server).await;

    fx.mumble
        .handle_pipo_message("general", bus_text(0, "bob", "fixed", true))
        .await
        .unwrap();

    let sent: mumble::TextMessage = peer.expect(TEXT_MESSAGE).await;
    assert!(sent.message().ends_with(": <b>EDIT:</b> fixed"));
}

#[tokio::test]
async fn actions_from_the_bus_are_formatted() {
    let server = Murmur::start().await;
    let (mut fx, mut peer) = connected(&server).await;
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

    let sent: mumble::TextMessage = peer.expect(TEXT_MESSAGE).await;
    assert_eq!(
        sent.message(),
        "<i>*I!<font color=\"#3ae\"><b>bob</b></font> waves</i>"
    );
}

#[tokio::test]
async fn own_and_unsupported_bus_messages_send_nothing() {
    let server = Murmur::start().await;
    let (mut fx, mut peer) = connected(&server).await;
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

    // The first message the peer gets is the sentinel.
    let sent: mumble::TextMessage = peer.expect(TEXT_MESSAGE).await;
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
async fn relays_mumble_text_to_the_bus() {
    let server = Murmur::start().await;
    let mut peer = server.peer("alice").await;
    let fx = server.client().await;
    let mut bus = fx.bus.subscribe();
    let _running = Running::start(fx.mumble);
    joined(&mut peer).await;

    peer.send(
        TEXT_MESSAGE,
        &text_message(peer.session, server.general, "hello"),
    )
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
async fn relays_bus_text_to_mumble() {
    let server = Murmur::start().await;
    let mut peer = server.peer("alice").await;
    peer.join(server.general).await;
    let fx = server.client().await;
    let bus = fx.bus.clone();
    let _running = Running::start(fx.mumble);
    joined(&mut peer).await;

    bus.send(bus_text(0, "bob", "hello", false)).unwrap();

    let sent: mumble::TextMessage = peer.expect(TEXT_MESSAGE).await;
    assert_eq!(sent.channel_id, [server.general]);
    assert!(sent.message().ends_with(": hello"));
}

#[tokio::test]
async fn line_breaks_from_the_bus_are_kept() {
    let server = Murmur::start().await;
    let (mut fx, mut peer) = connected(&server).await;
    let action = Message::Action {
        sender: 0,
        pipo_id: 1,
        transport: "irc".to_string(),
        username: "bob".to_string(),
        avatar_url: None,
        thread: None,
        message: Some("waves\nbows".to_string()),
        attachments: None,
        is_edit: false,
        irc_flag: false,
    };

    fx.mumble
        .handle_pipo_message("general", bus_text(0, "bob", "one\ntwo\r\n<three>", false))
        .await
        .unwrap();
    let sent: mumble::TextMessage = peer.expect(TEXT_MESSAGE).await;
    assert!(
        sent.message()
            .ends_with(": one<br />two<br />&lt;three&gt;"),
        "{}",
        sent.message()
    );

    fx.mumble
        .handle_pipo_message("general", action)
        .await
        .unwrap();
    let sent: mumble::TextMessage = peer.expect(TEXT_MESSAGE).await;
    assert!(
        sent.message().ends_with("waves<br />bows</i>"),
        "{}",
        sent.message()
    );
}

/// A mapped channel that appears after login must be listened to as well.
#[tokio::test]
async fn listens_to_a_channel_recreated_after_server_sync() {
    let server = Murmur::start().await;
    let mut admin = server.admin().await;
    let mut peer = server.peer("alice").await;
    let fx = server.client().await;
    let mut bus = fx.bus.subscribe();
    let _running = Running::start(fx.mumble);
    joined(&mut peer).await;
    let old = server.general;
    peer.wait_for_user("pipo", |s| s.listening_channel_add.contains(&old))
        .await;

    let mut remove = crate::protos::Mumble::ChannelRemove::new();
    remove.set_channel_id(old);
    admin.send(CHANNEL_REMOVE, &remove).await;
    // Murmur reuses IDs; take the old one so the new channel is told apart.
    server.create_channel("filler").await;
    let new = server.create_channel("general").await;
    assert_ne!(new, old);

    peer.wait_for_user("pipo", |s| s.listening_channel_add.contains(&new))
        .await;
    peer.send(
        TEXT_MESSAGE,
        &text_message(peer.session, new, "hello again"),
    )
    .await;
    let Message::Text { message, .. } = next_bus_message(&mut bus).await else {
        panic!("expected a Text message");
    };
    assert_eq!(message.as_deref(), Some("hello again"));
}

#[tokio::test]
async fn large_outgoing_message_arrives_intact() {
    let server = Murmur::start().await;
    let (mut fx, mut peer) = connected(&server).await;
    let body = "x".repeat(256 * 1024);
    let message = bus_text(0, "bob", &body, false);

    let (sent, received) = tokio::join!(
        fx.mumble.handle_pipo_message("general", message),
        peer.expect::<mumble::TextMessage>(TEXT_MESSAGE),
    );

    sent.unwrap();
    assert!(received.message().ends_with(&body));
    // The stream must still be in step afterwards.
    fx.mumble.send_ping().await.unwrap();
    fx.mumble
        .handle_pipo_message("general", bus_text(0, "bob", "after", false))
        .await
        .unwrap();
    let next: mumble::TextMessage = peer.expect(TEXT_MESSAGE).await;
    assert!(next.message().ends_with("after"));
}

/// Send `message` while the server is not reading, so that the socket fills and
/// a write can only take part of it, then check it arrives whole.
async fn send_while_the_server_stalls(message: Message, ending: &str) {
    let server = Murmur::limiting_messages_to(8_000_000).await;
    let (mut fx, mut peer) = connected(&server).await;

    server.pause();
    let (sent, ()) = tokio::join!(
        time::timeout(WAIT, fx.mumble.handle_pipo_message("general", message)),
        async {
            time::sleep(Duration::from_secs(1)).await;
            server.resume();
        }
    );
    sent.expect("sending hung").unwrap();

    let received: mumble::TextMessage = peer.expect(TEXT_MESSAGE).await;
    assert!(received.message().ends_with(ending));
    // The padding is there once, not restarted part way through.
    assert_eq!(received.message().matches("I!<font").count(), 1);
    assert!(received.message().len() < 7_001_000);
}

#[tokio::test]
async fn text_survives_a_partial_write() {
    let body = "x".repeat(7_000_000) + "END";
    send_while_the_server_stalls(bus_text(0, "bob", &body, false), "xEND").await;
}

#[tokio::test]
async fn an_action_survives_a_partial_write() {
    let action = Message::Action {
        sender: 0,
        pipo_id: 1,
        transport: "irc".to_string(),
        username: "bob".to_string(),
        avatar_url: None,
        thread: None,
        message: Some("x".repeat(7_000_000) + "END"),
        attachments: None,
        is_edit: false,
        irc_flag: false,
    };
    send_while_the_server_stalls(action, "xEND</i>").await;
}

#[tokio::test]
async fn a_message_the_server_refuses_as_too_long_is_logged() {
    let test = "mumble::integration_tests::a_message_the_server_refuses_as_too_long_is_logged";
    if let Some(stderr) = stderr_of_rerun(test).await {
        let log = stderr.to_lowercase();
        assert!(
            log.contains("toolong") || log.contains("too long"),
            "nothing about the refusal was logged; stderr was:\n{}",
            stderr
        );
        return;
    }

    let server = Murmur::limiting_messages_to(100).await;
    let mut peer = server.peer("alice").await;
    peer.join(server.general).await;
    let fx = server.client().await;
    let bus = fx.bus.clone();
    let running = Running::start(fx.mumble);
    joined(&mut peer).await;

    bus.send(bus_text(0, "bob", &"x".repeat(500), false))
        .unwrap();
    bus.send(bus_text(0, "bob", "ok", false)).unwrap();

    // Only the short one gets through, so the long one was refused.
    let sent: mumble::TextMessage = peer.expect(TEXT_MESSAGE).await;
    assert!(sent.message().ends_with(": ok"));
    // Give the transport time to read the refusal, and check it survives it.
    time::sleep(Duration::from_millis(500)).await;
    assert!(!running.0.is_finished(), "{}", running.error().await);
}

#[tokio::test]
async fn muting_itself_does_not_touch_other_users() {
    let server = Murmur::start().await;
    let mut peer = server.peer("alice").await;
    let _running = Running::start(server.client().await.mumble);

    let pipo = joined(&mut peer).await;

    // The change is about pipo (`session`) and was made by pipo (`actor`).
    let muted = peer
        .states_of(pipo)
        .iter()
        .find(|s| s.self_mute())
        .expect("pipo never muted itself");
    assert_eq!((muted.session(), muted.actor()), (pipo, pipo));
    assert!(!peer
        .states_of(peer.session)
        .iter()
        .any(|s| s.self_mute() || s.self_deaf()));
}

#[tokio::test]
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
    let server = Murmur::start().await;
    let other = TestCert::new();
    let fx = fixture(server.addr.clone(), None, Some(other.path_string())).await;

    let error = Running::start(fx.mumble).error().await;

    assert!(error.contains("does not match"), "{}", error);
}

#[tokio::test]
async fn a_self_signed_certificate_is_refused_unless_pinned() {
    let server = Murmur::start().await;
    let fx = fixture(server.addr.clone(), None, None).await;

    let error = Running::start(fx.mumble).error().await;

    assert!(error.contains("invalid peer certificate"), "{}", error);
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

#[tokio::test]
async fn refuses_a_self_signed_certificate_by_default() {
    let server = Murmur::start().await;
    let mut fx = fixture(server.addr.clone(), None, None).await;

    let error = format!("{:#}", fx.mumble.connect().await.unwrap_err());

    assert!(error.contains("invalid peer certificate"), "{}", error);
}

#[tokio::test]
async fn connects_to_a_self_signed_server_when_allowed() {
    let server = Murmur::start().await;
    let mut peer = server.peer("alice").await;
    let mut fx = fixture(server.addr.clone(), None, None).await;
    fx.mumble.allow_self_signed_cert = true;

    let _running = Running::start(fx.mumble);

    joined(&mut peer).await;
}

#[tokio::test]
async fn a_pinned_certificate_is_still_enforced_when_self_signed_is_allowed() {
    let server = Murmur::start().await;
    let other = TestCert::new();
    let mut fx = fixture(server.addr.clone(), None, Some(other.path_string())).await;
    fx.mumble.allow_self_signed_cert = true;

    let error = format!("{:#}", fx.mumble.connect().await.unwrap_err());

    assert!(error.contains("does not match certificate"), "{}", error);
}
