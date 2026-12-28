//! Failures must end `run()` so the supervisor can rebuild the transport.

use super::test_server::*;
use super::*;
use crate::supervisor::{spawn_supervised, BackoffPolicy};

/// Reconnecting is the supervisor's job, so a failed connection must end
/// `run()` rather than being retried inside it.
#[tokio::test]
async fn run_fails_when_the_connection_fails() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move { drop(listener.accept().await) });
    let mut fx = fixture(addr, None, None).await;

    let result = time::timeout(Duration::from_secs(20), fx.mumble.run())
        .await
        .expect("run() should return");
    assert!(format!("{:#}", result.unwrap_err()).contains("Failed to connect"));
    server.await.unwrap();
}

#[tokio::test]
async fn run_fails_when_the_server_goes_away() {
    let mut server = Murmur::start().await;
    let mut peer = server.peer("alice").await;
    let mut fx = server.client().await;

    let (result, ()) = tokio::join!(time::timeout(WAIT, fx.mumble.run()), async {
        peer.wait_for_user("pipo", |s| s.self_deaf()).await;
        server.stop();
    });

    // Depending on how the socket dies this is a clean close or a read error.
    let error = format!("{:#}", result.expect("run() should return").unwrap_err());
    assert!(
        error.contains("closed the connection") || error.contains("Error reading"),
        "{}",
        error
    );
}

/// A server that stops reading must not block the transport for good. A half
/// written message leaves the stream unusable, so `run()` has to end.
#[tokio::test]
async fn run_fails_when_a_write_stalls() {
    let server = Murmur::start().await;
    let mut peer = server.peer("alice").await;
    let mut fx = server.client().await;
    let bus = fx.bus.clone();
    let running = tokio::spawn(async move { fx.mumble.run().await });
    peer.wait_for_user("pipo", |s| s.self_deaf()).await;

    server.pause();
    // With the clock paused, time jumps to the next deadline whenever nothing
    // else can happen, so the test does not sit out the real timeout.
    time::pause();
    // Far more than the socket buffers hold.
    bus.send(bus_text(0, "bob", &"x".repeat(32_000_000), false))
        .unwrap();

    let result = time::timeout(Duration::from_secs(120), running)
        .await
        .expect("the write blocked the transport for two minutes")
        .unwrap();

    let error = format!("{:#}", result.expect_err("run() should fail"));
    assert!(error.contains("Timed out writing"), "{}", error);
}

/// A server that accepts the connection and then says nothing must not leave
/// the transport connecting for good.
#[tokio::test]
async fn run_fails_when_the_handshake_stalls() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move {
        let _socket = listener.accept().await;
        std::future::pending::<()>().await
    });
    let mut fx = fixture(addr, None, None).await;
    // As above, skip the clock ahead instead of sitting out the timeout.
    time::pause();

    let result = time::timeout(Duration::from_secs(120), fx.mumble.run())
        .await
        .expect("connecting blocked the transport for two minutes");

    let error = format!("{:#}", result.expect_err("run() should fail"));
    assert!(error.contains("Timed out connecting"), "{}", error);
    server.abort();
}

/// Pings are small enough to keep "sending" into the socket buffer of a server
/// that has stopped, so only the lack of replies shows that it is gone.
#[tokio::test]
async fn run_fails_when_the_server_goes_silent() {
    let server = Murmur::start().await;
    let mut peer = server.peer("alice").await;
    let mut fx = server.client().await;
    let running = tokio::spawn(async move { fx.mumble.run().await });
    peer.wait_for_user("pipo", |s| s.self_deaf()).await;

    server.pause();
    time::pause();

    let result = time::timeout(Duration::from_secs(120), running)
        .await
        .expect("the silent server went unnoticed for two minutes")
        .unwrap();

    let error = format!("{:#}", result.expect_err("run() should fail"));
    assert!(error.contains("Nothing received"), "{}", error);
}

/// A quiet server still answers pings, and that must be enough to stay
/// connected.
#[tokio::test]
async fn run_keeps_a_quiet_connection() {
    let server = Murmur::start().await;
    let mut peer = server.peer("alice").await;
    let mut fx = server.client().await;
    let running = tokio::spawn(async move { fx.mumble.run().await });
    peer.wait_for_user("pipo", |s| s.self_deaf()).await;

    // Ninety seconds of the transport's clock, pausing in real time after each
    // ping so the reply can arrive.
    for _ in 0..9 {
        time::pause();
        time::advance(Duration::from_secs(10)).await;
        time::resume();
        time::sleep(Duration::from_millis(200)).await;
    }

    assert!(!running.is_finished(), "{:?}", running.await);
    running.abort();
}

#[tokio::test]
async fn run_fails_when_the_server_rejects_the_login() {
    let server = Murmur::configured(Some("sekrit"), 30).await;
    let mut fx = fixture(
        server.addr.clone(),
        Some("wrong"),
        Some(server.cert.path_string()),
    )
    .await;

    let result = time::timeout(WAIT, fx.mumble.run())
        .await
        .expect("run() should return");

    let error = format!("{:#}", result.unwrap_err());
    assert!(error.contains("message type 4"), "{}", error);
    assert!(error.contains("rejected"), "{}", error);
}

#[tokio::test]
async fn supervisor_reconnects_after_the_server_restarts() {
    let mut server = Murmur::start().await;
    let (address, cert) = (server.addr.clone(), server.cert.path_string());
    let supervisor = spawn_supervised(
        "Mumble",
        BackoffPolicy {
            initial: Duration::from_millis(10),
            max: Duration::from_millis(50),
            ..BackoffPolicy::default()
        },
        move || {
            let (address, cert) = (address.clone(), cert.clone());
            async move { fixture(address, None, Some(cert)).await.mumble.run().await }
        },
    );
    server
        .peer("alice")
        .await
        .wait_for_user("pipo", |s| s.self_deaf())
        .await;

    server.restart().await;

    // The replacement instance logs in and syncs from scratch.
    server
        .peer("alice")
        .await
        .wait_for_user("pipo", |s| s.self_deaf())
        .await;
    supervisor.abort();
}
