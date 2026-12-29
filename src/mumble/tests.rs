//! Unit tests: framing helpers, certificate pinning and the handlers for
//! server messages, with no network involved.

use tokio_rustls::rustls::{
    client::danger::ServerCertVerifier,
    pki_types::{CertificateDer, ServerName, UnixTime},
};

use super::test_server::*;
use super::*;

/// A transport that is never connected.
async fn offline() -> Fixture {
    fixture("127.0.0.1:1".to_string(), None, None).await
}

async fn feed<M: ProtobufMessage>(
    mumble: &mut Mumble,
    typ: u16,
    message: &M,
) -> anyhow::Result<()> {
    let packet = build_packet(typ, message).unwrap();
    mumble.handle_protobuf_message(&packet).await
}

/// Make channel `general` (id 1) and user `alice` (session 8) known, without
/// going through the ChannelState handler.
fn know_general_and_alice(mumble: &mut Mumble) {
    mumble
        .channel_ids
        .insert(1, Arc::new(channel_state(1, "general")));
    mumble.users.insert(8, user_state(8, "alice"));
}

#[test]
fn build_packet_prefixes_big_endian_type_and_length() {
    let message = text_message(7, 1, &"x".repeat(300));
    let packet = build_packet(TEXT_MESSAGE, &message).unwrap();

    assert_eq!(read_be_u16(&packet[..2]), TEXT_MESSAGE);
    assert_eq!(read_be_u32(&packet[2..6]) as usize, packet.len() - 6);
    assert_eq!(
        mumble::TextMessage::parse_from_bytes(&packet[6..]).unwrap(),
        message
    );
}

#[test]
fn payload_discriminants_match_the_protocol() {
    assert_eq!(Payload::Ping as u16, PING);
    assert_eq!(Payload::UserState as u16, USER_STATE);
    assert_eq!(Payload::TextMessage as u16, TEXT_MESSAGE);
    assert_eq!(Payload::SuggestConfig as u16, 25);
}

#[test]
fn integers_are_read_big_endian_from_the_front() {
    assert_eq!(read_be_u16(&[0x01, 0x02, 0xff]), 0x0102);
    assert_eq!(read_be_u32(&[0x01, 0x02, 0x03, 0x04, 0xff]), 0x0102_0304);
}

#[test]
fn pinned_verifier_accepts_only_the_pinned_certificate() {
    let pinned = CertificateDer::from(vec![1, 2, 3]);
    let other = CertificateDer::from(vec![1, 2, 4]);
    let verifier = MumbleCertVerifier::new(pinned.clone());
    let name = ServerName::try_from("localhost").unwrap();
    let verify = |cert: &CertificateDer<'_>| {
        verifier.verify_server_cert(cert, &[], &name, &[], UnixTime::now())
    };

    assert!(verify(&pinned).is_ok());
    let error = verify(&other).unwrap_err().to_string();
    assert!(error.contains("does not match"), "{}", error);
}

#[tokio::test]
async fn channels_mapped_to_unknown_buses_are_dropped() {
    let db = crate::test_support::TestDb::new().await;
    let (bus, _) = broadcast::channel(1);
    let mapping = HashMap::from([
        (
            Arc::new("general".to_string()),
            Arc::new("main".to_string()),
        ),
        (
            Arc::new("lost".to_string()),
            Arc::new("nowhere".to_string()),
        ),
    ]);
    let mumble = Mumble::new(
        0,
        Arc::new("127.0.0.1:1".to_string()),
        Arc::new(None),
        Arc::new("pipo".to_string()),
        Arc::new(None),
        Arc::new(None),
        false,
        Some("hello"),
        &HashMap::from([("main".to_string(), bus)]),
        &mapping,
        &HashMap::new(),
        Arc::new(Mutex::new(1)),
        db.pool.clone(),
    )
    .await
    .unwrap();

    let names: Vec<&str> = mumble.channels.keys().map(|k| k.as_str()).collect();
    assert_eq!(names, ["general"]);
    assert_eq!(mumble.comment.as_deref(), Some("hello"));
}

#[tokio::test]
async fn own_session_is_learned_from_the_matching_nickname() {
    let mut fx = offline().await;

    feed(&mut fx.mumble, USER_STATE, &user_state(8, "alice"))
        .await
        .unwrap();
    assert_eq!(fx.mumble.actor_id, None);
    feed(&mut fx.mumble, USER_STATE, &user_state(7, "pipo"))
        .await
        .unwrap();
    assert_eq!(fx.mumble.actor_id, Some(7));
    assert_eq!(fx.mumble.users.len(), 2);
}

#[tokio::test]
async fn partial_user_state_updates_keep_the_known_name() {
    let mut fx = offline().await;
    feed(&mut fx.mumble, USER_STATE, &user_state(8, "alice"))
        .await
        .unwrap();

    let mut update = mumble::UserState::new();
    update.set_session(8);
    update.set_self_mute(true);
    feed(&mut fx.mumble, USER_STATE, &update).await.unwrap();

    assert_eq!(fx.mumble.users[&8].name(), "alice");
    assert!(fx.mumble.users[&8].self_mute());
}

#[tokio::test]
async fn user_state_updates_replace_old_values() {
    let mut fx = offline().await;
    feed(&mut fx.mumble, USER_STATE, &user_state(8, "alice"))
        .await
        .unwrap();
    feed(&mut fx.mumble, USER_STATE, &user_state(8, "alicia"))
        .await
        .unwrap();

    assert_eq!(fx.mumble.users[&8].name(), "alicia");
}

#[tokio::test]
async fn user_remove_forgets_the_user() {
    let mut fx = offline().await;
    feed(&mut fx.mumble, USER_STATE, &user_state(8, "alice"))
        .await
        .unwrap();

    let mut remove = mumble::UserRemove::new();
    remove.set_session(8);
    feed(&mut fx.mumble, USER_REMOVE, &remove).await.unwrap();

    assert!(fx.mumble.users.is_empty());
}

#[tokio::test]
async fn channel_state_records_a_mapped_channel() {
    let mut fx = offline().await;
    feed(&mut fx.mumble, CHANNEL_STATE, &channel_state(1, "general"))
        .await
        .unwrap();

    assert_eq!(fx.mumble.channel_ids[&1].name(), "general");
    let (state, _) = &fx.mumble.channels[&"general".to_string()];
    assert_eq!(state.as_ref().map(|c| c.channel_id()), Some(1));
}

#[tokio::test]
async fn channel_state_for_an_unmapped_channel_is_ignored() {
    let mut fx = offline().await;
    feed(
        &mut fx.mumble,
        CHANNEL_STATE,
        &channel_state(2, "elsewhere"),
    )
    .await
    .unwrap();

    assert!(fx.mumble.channel_ids.is_empty());
}

#[tokio::test]
async fn channel_remove_forgets_the_channel() {
    let mut fx = offline().await;
    let state = Arc::new(channel_state(1, "general"));
    fx.mumble.channel_ids.insert(1, state.clone());
    fx.mumble
        .channels
        .get_mut(&"general".to_string())
        .unwrap()
        .0 = Some(state);

    let mut remove = mumble::ChannelRemove::new();
    remove.set_channel_id(1);
    feed(&mut fx.mumble, CHANNEL_REMOVE, &remove).await.unwrap();

    assert!(fx.mumble.channel_ids.is_empty());
    assert!(fx.mumble.channels[&"general".to_string()].0.is_none());
}

#[tokio::test]
async fn incoming_text_is_published_with_entities_decoded() {
    let mut fx = offline().await;
    know_general_and_alice(&mut fx.mumble);
    let mut bus = fx.bus.subscribe();

    let text = text_message(8, 1, "a &lt;b&gt; &amp; c");
    feed(&mut fx.mumble, TEXT_MESSAGE, &text).await.unwrap();

    let Message::Text {
        sender,
        pipo_id,
        transport,
        username,
        message,
        is_edit,
        ..
    } = bus.try_recv().unwrap()
    else {
        panic!("expected a Text message");
    };
    assert_eq!(sender, TRANSPORT_ID);
    assert_eq!(pipo_id, 1);
    assert_eq!(transport, "Mumble");
    assert_eq!(username, "alice");
    assert_eq!(message.as_deref(), Some("a <b> & c"));
    assert!(!is_edit);
    assert_eq!(*fx.pipo_id.lock().unwrap(), 2);
}

/// What the bus gets when `alice` sends `html` to `general`.
async fn relayed(html: &str) -> Option<String> {
    let mut fx = offline().await;
    know_general_and_alice(&mut fx.mumble);
    let mut bus = fx.bus.subscribe();

    feed(&mut fx.mumble, TEXT_MESSAGE, &text_message(8, 1, html))
        .await
        .unwrap();

    match bus.try_recv() {
        Ok(Message::Text { message, .. }) => message,
        Ok(_) => panic!("expected a Text message"),
        Err(_) => None,
    }
}

// Mumble text messages are HTML; the other transports expect plain text.

#[tokio::test]
async fn incoming_html_is_relayed_as_plain_text() {
    for (html, text) in [
        ("<b>bold</b> and <i>italic</i>", "bold and italic"),
        ("one<br>two<br/>three<BR />four", "one\ntwo\nthree\nfour"),
        ("<p>one</p>\n<p>two</p>", "one\ntwo"),
        ("<ul>\n<li>a</li>\n<li>b</li>\n</ul>", "a\nb"),
        // Line breaks in the HTML source are just white space.
        ("<span>one\ntwo</span>", "one two"),
        ("<pre>one\n  two</pre>", "one\n  two"),
        ("a&nbsp;&nbsp;b", "a  b"),
        // The wrapper Qt puts around rich text.
        (
            "<!DOCTYPE HTML><html><head><style type=\"text/css\">\n\
             p, li { white-space: pre-wrap; }\n</style></head>\
             <body><!--StartFragment--><p>hi</p></body></html>",
            "hi",
        ),
        // Not markup.
        ("1 < 2 > 0", "1 < 2 > 0"),
        ("x <y", "x <y"),
        ("x <y or <b>z</b>", "x <y or z"),
        ("kept<!-- never closed <b>", "kept"),
        ("&lt;br&gt;", "<br>"),
    ] {
        assert_eq!(relayed(html).await.as_deref(), Some(text), "{:?}", html);
    }
}

#[tokio::test]
async fn incoming_links_keep_their_address() {
    for (html, text) in [
        (
            "<a href=\"https://example.org/?a=1&amp;b=2\">https://example.org/?a=1&amp;b=2</a>",
            "https://example.org/?a=1&b=2",
        ),
        (
            "see <a href='https://example.org/'><b>this</b></a>!",
            "see this (https://example.org/)!",
        ),
        (
            "<a title=\"a > b\" href=https://example.org>docs</a>",
            "docs (https://example.org)",
        ),
    ] {
        assert_eq!(relayed(html).await.as_deref(), Some(text), "{:?}", html);
    }
}

#[tokio::test]
async fn incoming_images_are_not_relayed_as_data() {
    let inline = "look <img src=\"data:image/png;base64,iVBORw0KGgoAAAANSUhEUg%3D%3D\"/>";
    assert_eq!(relayed(inline).await.as_deref(), Some("look [image]"));

    let linked = "<img src=\"https://example.org/cat.png\">";
    assert_eq!(
        relayed(linked).await.as_deref(),
        Some("https://example.org/cat.png")
    );
}

#[tokio::test]
async fn incoming_markup_with_no_text_is_not_relayed() {
    assert_eq!(relayed("<p><br/></p>").await, None);
}

#[tokio::test]
async fn incoming_text_for_an_unknown_channel_is_ignored() {
    let mut fx = offline().await;
    know_general_and_alice(&mut fx.mumble);
    let mut bus = fx.bus.subscribe();

    feed(&mut fx.mumble, TEXT_MESSAGE, &text_message(8, 99, "hi"))
        .await
        .unwrap();

    assert!(bus.try_recv().is_err());
    assert_eq!(*fx.pipo_id.lock().unwrap(), 1);
}

#[tokio::test]
async fn incoming_text_from_an_unknown_user_is_dropped_without_failing() {
    let mut fx = offline().await;
    know_general_and_alice(&mut fx.mumble);
    let mut bus = fx.bus.subscribe();

    feed(&mut fx.mumble, TEXT_MESSAGE, &text_message(42, 1, "hi"))
        .await
        .unwrap();

    assert!(bus.try_recv().is_err());
}

// A text message that cannot be relayed must not stop the transport, but it
// must not vanish without a trace either.

#[tokio::test]
async fn text_from_an_unknown_user_is_logged() {
    let test = "mumble::tests::text_from_an_unknown_user_is_logged";
    if let Some(stderr) = stderr_of_rerun(test).await {
        assert!(
            stderr.contains("No user found for actor ID 42"),
            "the failure was not logged; stderr was:\n{}",
            stderr
        );
        return;
    }

    let mut fx = offline().await;
    know_general_and_alice(&mut fx.mumble);
    let _bus = fx.bus.subscribe();

    feed(&mut fx.mumble, TEXT_MESSAGE, &text_message(42, 1, "hi"))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_database_failure_while_relaying_is_logged() {
    let test = "mumble::tests::a_database_failure_while_relaying_is_logged";
    if let Some(stderr) = stderr_of_rerun(test).await {
        assert!(
            stderr.contains("no such table"),
            "the failure was not logged; stderr was:\n{}",
            stderr
        );
        return;
    }

    let mut fx = offline().await;
    know_general_and_alice(&mut fx.mumble);
    let mut bus = fx.bus.subscribe();
    fx.db
        .pool
        .get()
        .await
        .unwrap()
        .interact(|conn| conn.execute("DROP TABLE messages", []))
        .await
        .unwrap()
        .unwrap();

    feed(&mut fx.mumble, TEXT_MESSAGE, &text_message(8, 1, "hi"))
        .await
        .unwrap();

    assert!(bus.try_recv().is_err());
}

#[tokio::test]
async fn a_bus_failure_while_relaying_is_logged() {
    let test = "mumble::tests::a_bus_failure_while_relaying_is_logged";
    if let Some(stderr) = stderr_of_rerun(test).await {
        assert!(
            stderr.contains("Couldn't send message"),
            "the failure was not logged; stderr was:\n{}",
            stderr
        );
        return;
    }

    // Nothing is subscribed to the bus, so publishing to it fails.
    let mut fx = offline().await;
    know_general_and_alice(&mut fx.mumble);

    feed(&mut fx.mumble, TEXT_MESSAGE, &text_message(8, 1, "hi"))
        .await
        .unwrap();
}

// `session` says whom a UserState is about; `actor` says who made the change.

#[tokio::test]
async fn user_state_is_filed_under_the_session_not_the_actor() {
    let mut fx = offline().await;
    for user in [user_state(7, "pipo"), user_state(8, "alice")] {
        feed(&mut fx.mumble, USER_STATE, &user).await.unwrap();
    }

    let mute = |session, actor| {
        let mut state = mumble::UserState::new();
        state.set_session(session);
        state.set_actor(actor);
        state.set_mute(true);
        state
    };

    // pipo mutes alice.
    feed(&mut fx.mumble, USER_STATE, &mute(8, 7)).await.unwrap();
    assert!(fx.mumble.users[&8].mute());
    assert!(!fx.mumble.users[&7].mute());
    assert_eq!(fx.mumble.actor_id, Some(7));

    // alice mutes pipo: pipo's own session must not become alice's.
    feed(&mut fx.mumble, USER_STATE, &mute(7, 8)).await.unwrap();
    assert!(fx.mumble.users[&7].mute());
    assert_eq!(fx.mumble.users[&7].name(), "pipo");
    assert_eq!(fx.mumble.actor_id, Some(7));
}

#[tokio::test]
async fn message_ids_are_persisted_and_wrap_after_40000() {
    let fx = offline().await;
    *fx.pipo_id.lock().unwrap() = 40000;

    assert_eq!(fx.mumble.insert_into_messages_table().await.unwrap(), 40000);
    assert_eq!(fx.mumble.insert_into_messages_table().await.unwrap(), 0);

    let ids: Vec<i64> = fx
        .db
        .pool
        .get()
        .await
        .unwrap()
        .interact(|conn| {
            let mut statement = conn.prepare("SELECT id FROM messages ORDER BY id").unwrap();
            let rows = statement.query_map([], |row| row.get(0)).unwrap();
            rows.map(Result::unwrap).collect()
        })
        .await
        .unwrap();
    assert_eq!(ids, [0, 40000]);
}

#[tokio::test]
async fn reject_is_an_error() {
    let mut fx = offline().await;

    let error = feed(&mut fx.mumble, REJECT, &mumble::Reject::new())
        .await
        .unwrap_err();

    assert!(error.to_string().contains("rejected"), "{}", error);
}

#[tokio::test]
async fn malformed_payload_is_an_error() {
    let mut fx = offline().await;
    // A TextMessage whose only field claims more bytes than follow.
    let packet = [0, TEXT_MESSAGE as u8, 0, 0, 0, 2, 0x2a, 0x7f];

    assert!(fx.mumble.handle_protobuf_message(&packet).await.is_err());
}

#[tokio::test]
async fn unknown_message_types_are_ignored() {
    let mut fx = offline().await;
    // 26 is PluginDataTransmission.
    let packet = [0, 26, 0, 0, 0, 0];

    fx.mumble.handle_protobuf_message(&packet).await.unwrap();
}

#[test]
fn split_frame_takes_whole_frames_and_refuses_oversized_ones() {
    let ping = build_packet(PING, &mumble::Ping::new()).unwrap();
    let mut buf = BytesMut::from(&[&ping[..], &ping[..], &ping[..3]].concat()[..]);

    assert_eq!(&split_frame(&mut buf).unwrap().unwrap()[..], &ping[..]);
    assert_eq!(&split_frame(&mut buf).unwrap().unwrap()[..], &ping[..]);
    assert!(split_frame(&mut buf).unwrap().is_none());
    assert_eq!(&buf[..], &ping[..3]);

    // A frame arriving a byte at a time comes out only once it is whole.
    let mut buf = BytesMut::new();
    for (i, byte) in ping.iter().enumerate() {
        buf.extend_from_slice(&[*byte]);
        let frame = split_frame(&mut buf).unwrap();
        assert_eq!(frame.is_some(), i + 1 == ping.len());
    }

    // Refused from the header alone, before any of the payload is buffered.
    for length in [MAX_PAYLOAD as u32 + 1, u32::MAX] {
        let header = [&PING.to_be_bytes()[..], &length.to_be_bytes()[..]].concat();
        assert!(split_frame(&mut BytesMut::from(&header[..])).is_err());
    }
}

#[test]
fn server_addresses_are_split_into_host_and_port() {
    for (server, host, port) in [
        ("mumble.example.org", "mumble.example.org", 64738),
        ("mumble.example.org:1234", "mumble.example.org", 1234),
        ("127.0.0.1", "127.0.0.1", 64738),
        ("127.0.0.1:1234", "127.0.0.1", 1234),
        ("::1", "::1", 64738),
        ("2001:db8::1", "2001:db8::1", 64738),
        ("[::1]", "::1", 64738),
        ("[::1]:1234", "::1", 1234),
        ("fd00::1:64738", "fd00::1", 64738),
        ("fd00::1:8080", "fd00::1", 8080),
        ("fe80::1%eth0:1234", "fe80::1%eth0", 1234),
        ("fe80::1%eth0", "fe80::1%eth0", 64738),
        ("fe80::1%2", "fe80::1%2", 64738),
        ("[fe80::1%eth0]", "fe80::1%eth0", 64738),
    ] {
        assert_eq!(super::split_server_address(server).unwrap(), (host, port));
    }
    for server in ["host:", "host:mumble", "[::1", "[::1]1234"] {
        assert!(super::split_server_address(server).is_err(), "{}", server);
    }
}
