//! Recovery tests: run the real `Slack` transport under the real supervisor
//! against a fake Slack (HTTP API + Socket Mode websocket) that misbehaves in
//! scripted ways, and check that it ends up healthy.
//!
//! "Healthy" means the end-to-end path works: a message put on the bus is
//! delivered to `chat.postMessage`. That can only happen after the transport
//! has subscribed to the bus, i.e. after a complete, successful startup.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::sync::broadcast;

use super::*;
use crate::supervisor::{spawn_supervised, BackoffPolicy};
use crate::test_support::{
    eventually, MockHttp, MockSlackWs, Reply, Script, TestDb, WsBehavior,
};

const OK_CHANNELS: &str = r#"{"ok":true,"channels":[{"id":"C1","name":"general"}]}"#;
const OK_USERS: &str = r#"{"ok":true,"members":[],"response_metadata":{"next_cursor":""}}"#;

struct Scenario {
    open_failures: Vec<Reply>,
    conversations: Vec<Reply>,
    users: Vec<Reply>,
    ws: Vec<WsBehavior>,
    idle_timeout: Duration,
}

impl Default for Scenario {
    fn default() -> Self {
        Scenario {
            open_failures: vec![],
            conversations: vec![],
            users: vec![],
            ws: vec![WsBehavior::Healthy],
            idle_timeout: Duration::from_secs(60),
        }
    }
}

struct Outcome {
    api: MockHttp,
    ws: MockSlackWs,
}

/// Run the scenario until a bus message reaches `chat.postMessage` (or fail
/// after a generous timeout), and return the mocks for further assertions.
async fn run(sc: Scenario) -> Outcome {
    let ws_script_len = sc.ws.len();
    let ws = MockSlackWs::start(Script::new(sc.ws)).await;
    let ws_url = format!("ws://{}/?ticket=t", ws.addr);

    let mut open = sc.open_failures;
    open.push(Reply::json(format!(r#"{{"ok":true,"url":"{}"}}"#, ws_url)));
    let open = Script::new(open);
    let mut conversations = sc.conversations;
    conversations.push(Reply::json(OK_CHANNELS));
    let conversations = Script::new(conversations);
    let mut users = sc.users;
    users.push(Reply::json(OK_USERS));
    let users = Script::new(users);

    let api = MockHttp::start(move |req| {
        let path = req.path.split('?').next().unwrap();
        match path {
            "/api/apps.connections.open" => open.next(),
            "/api/conversations.list" => conversations.next(),
            "/api/users.list" => users.next(),
            "/api/chat.postMessage" => Reply::json(r#"{"ok":true,"ts":"1700000000.000100"}"#),
            _ => Reply::status(404),
        }
    })
    .await;

    let db = TestDb::new().await;
    let (bus_tx, _keepalive) = broadcast::channel::<Message>(100);
    let bus_map = HashMap::from([("bus".to_string(), bus_tx.clone())]);
    let channel_mapping = HashMap::from([(Arc::new("#general".to_string()), Arc::new("bus".to_string()))]);
    let pipo_id = Arc::new(Mutex::new(1i64));
    let api_base = format!("http://{}/api", api.addr);
    let idle = sc.idle_timeout;
    let pool = db.pool.clone();

    let sup = spawn_supervised(
        "Slack",
        BackoffPolicy {
            initial: Duration::from_millis(10),
            max: Duration::from_millis(50),
            factor: 2,
            jitter: 0.0,
            stable_after: Duration::from_secs(30),
        },
        move || {
            let (bus_map, pool, pipo_id, channel_mapping, api_base) = (
                bus_map.clone(),
                pool.clone(),
                pipo_id.clone(),
                channel_mapping.clone(),
                api_base.clone(),
            );
            async move {
                let mut slack = Slack::new(
                    0,
                    &bus_map,
                    pipo_id,
                    pool,
                    "xapp-test".into(),
                    "xoxb-test".into(),
                    &channel_mapping,
                )
                .await?
                .with_api_base(api_base)
                .with_ws_idle_timeout(idle);
                slack.connect().await
            }
        },
    );

    // Keep offering a message; it is only delivered once the transport has
    // subscribed to the bus, so this doubles as a readiness probe.
    // Only count a delivery once every scripted websocket behaviour has been
    // consumed (the last one is always `Healthy`), so earlier, deliberately
    // broken sessions can't satisfy the probe.
    let expected_connections = ws_script_len;
    let mut posts_before_final = None;
    let delivered = eventually(Duration::from_secs(30), || {
        let _ = bus_tx.send(Message::Text {
            sender: 99,
            pipo_id: 5,
            transport: "Test".into(),
            username: "tester".into(),
            avatar_url: None,
            thread: None,
            message: Some("hello from the bus".into()),
            attachments: None,
            is_edit: false,
            irc_flag: false,
        });
        let posts = api.count("/api/chat.postMessage");
        if ws.connections.load(std::sync::atomic::Ordering::SeqCst) >= expected_connections {
            let before = *posts_before_final.get_or_insert(posts);
            posts > before
        } else {
            false
        }
    })
    .await;
    sup.abort();
    drop(db);
    assert!(
        delivered,
        "Slack never became healthy; requests seen: {:#?}",
        api.requests().iter().map(|r| &r.path).collect::<Vec<_>>()
    );
    Outcome { api, ws }
}

#[tokio::test]
async fn baseline_healthy_path_works() {
    let out = run(Scenario::default()).await;
    assert_eq!(out.api.count("/api/apps.connections.open"), 1);
    let post = out
        .api
        .requests()
        .into_iter()
        .find(|r| r.path.starts_with("/api/chat.postMessage"))
        .unwrap();
    assert!(post.body.contains("hello from the bus"), "{}", post.body);
    assert!(post.body.contains(r#""channel":"C1""#), "{}", post.body);
}

#[tokio::test]
async fn recovers_from_api_failures_during_startup() {
    let out = run(Scenario {
        open_failures: vec![
            Reply::status(500),
            Reply::json("<html>not json</html>"),
            Reply::json(r#"{"ok":false,"error":"invalid_auth"}"#),
            Reply::json(r#"{"ok":true}"#), // no url
            Reply::Drop,
        ],
        conversations: vec![
            Reply::status(502),
            Reply::json(r#"{"ok":true}"#), // used to panic on unwrap
            Reply::json(r#"{"ok":false,"error":"ratelimited"}"#),
            Reply::json(r#"{"ok":true,"channels":[{"id":"C9"}]}"#), // nameless channel
        ],
        users: vec![Reply::status(500), Reply::json("garbage")],
        ..Default::default()
    })
    .await;
    // 5 open failures + attempts that reach later stages (4 conversations
    // faults, 2 users faults) + the successful one.
    assert!(out.api.count("/api/apps.connections.open") >= 5 + 4 + 2 + 1);
}

#[tokio::test]
async fn recovers_from_websocket_failures() {
    let out = run(Scenario {
        ws: vec![
            WsBehavior::CloseAfterHello,
            WsBehavior::AbruptDrop,
            WsBehavior::Silent,
            WsBehavior::Disconnect("link_disabled"),
            WsBehavior::Healthy,
        ],
        idle_timeout: Duration::from_millis(600),
        ..Default::default()
    })
    .await;
    assert_eq!(
        out.ws.connections.load(std::sync::atomic::Ordering::SeqCst),
        5
    );
    assert_eq!(out.api.count("/api/apps.connections.open"), 5);
}

#[tokio::test]
async fn refresh_requested_reconnects_in_place() {
    let out = run(Scenario {
        ws: vec![WsBehavior::Disconnect("refresh_requested"), WsBehavior::Healthy],
        ..Default::default()
    })
    .await;
    // Slack asked for a new socket; we opened exactly one more, and did not
    // need the supervisor to re-run the whole startup sequence.
    assert_eq!(out.api.count("/api/apps.connections.open"), 2);
    assert_eq!(out.api.count("/api/conversations.list"), 1);
}
