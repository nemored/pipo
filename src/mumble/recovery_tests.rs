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
async fn run_fails_when_the_server_closes_the_connection() {
    let server = FakeServer::start().await;
    let mut fx = server.client(None).await;

    let (result, ()) = tokio::join!(time::timeout(WAIT, fx.mumble.run()), async {
        let mut session = server.accept().await;
        session.read_login().await;
        session.close().await;
    });

    let error = format!("{:#}", result.expect("run() should return").unwrap_err());
    assert!(error.contains("closed the connection"), "{}", error);
}

#[tokio::test]
async fn run_fails_when_the_server_rejects_the_login() {
    let server = FakeServer::start().await;
    let mut fx = server.client(Some("wrong")).await;

    let (result, _session) = tokio::join!(time::timeout(WAIT, fx.mumble.run()), async {
        let mut session = server.accept().await;
        session.read_login().await;
        session.send(REJECT, &mumble::Reject::new()).await;
        session
    });

    let error = format!("{:#}", result.expect("run() should return").unwrap_err());
    assert!(error.contains("message type 4"), "{}", error);
    assert!(error.contains("rejected"), "{}", error);
}

#[tokio::test]
async fn supervisor_reconnects_after_the_server_drops_it() {
    let server = FakeServer::start().await;
    let (address, cert) = (server.addr.to_string(), server.cert.path_string());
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

    let mut first = server.accept().await;
    first.sync().await;
    first.close().await;

    // The replacement instance logs in and syncs from scratch.
    let mut second = server.accept().await;
    second.sync().await;
    supervisor.abort();
}
