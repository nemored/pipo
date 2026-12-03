//! Synthetic environment for recovery tests: a scriptable HTTP server, a
//! scriptable Slack-style websocket server, and a throwaway SQLite database.
//!
//! Everything binds to 127.0.0.1:0, so tests are hermetic and can run in
//! parallel.

use std::{
    collections::VecDeque,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use deadpool_sqlite::{Config, Pool, Runtime};
use futures::{SinkExt, StreamExt};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

/// A sequence of canned values. Each `next()` pops the front, except that the
/// final value is sticky, so "fail twice, then succeed forever" is
/// `Script::new([fail, fail, ok])`.
pub(crate) struct Script<T: Clone>(Mutex<VecDeque<T>>);

impl<T: Clone> Script<T> {
    pub fn new(items: impl IntoIterator<Item = T>) -> Arc<Self> {
        let items: VecDeque<T> = items.into_iter().collect();
        assert!(!items.is_empty(), "a Script needs at least one entry");
        Arc::new(Script(Mutex::new(items)))
    }

    pub fn next(&self) -> T {
        let mut q = self.0.lock().unwrap();
        if q.len() > 1 {
            q.pop_front().unwrap()
        } else {
            q.front().unwrap().clone()
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Reply {
    /// Respond with this status and body.
    Respond(u16, String),
    /// Close the connection without answering.
    Drop,
    /// Accept the request and never answer (client timeouts, hung servers).
    #[allow(dead_code)]
    Hang,
}

impl Reply {
    pub fn json(body: impl Into<String>) -> Reply {
        Reply::Respond(200, body.into())
    }
    pub fn status(code: u16) -> Reply {
        Reply::Respond(code, "server exploded".to_string())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Request {
    pub method: String,
    /// Path including query string.
    pub path: String,
    pub body: String,
}

pub(crate) struct MockHttp {
    pub addr: SocketAddr,
    requests: Arc<Mutex<Vec<Request>>>,
    task: JoinHandle<()>,
}

impl Drop for MockHttp {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MockHttp {
    pub async fn start(handler: impl Fn(&Request) -> Reply + Send + Sync + 'static) -> MockHttp {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let handler = Arc::new(handler);
        let reqs = requests.clone();

        let task = tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    return;
                };
                let handler = handler.clone();
                let reqs = reqs.clone();
                tokio::spawn(async move {
                    let _ = serve_one(sock, handler, reqs).await;
                });
            }
        });

        MockHttp {
            addr,
            requests,
            task,
        }
    }

    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }

    /// Number of requests whose path starts with `prefix`.
    pub fn count(&self, prefix: &str) -> usize {
        self.requests()
            .iter()
            .filter(|r| r.path.starts_with(prefix))
            .count()
    }
}

async fn serve_one(
    mut sock: TcpStream,
    handler: Arc<dyn Fn(&Request) -> Reply + Send + Sync>,
    reqs: Arc<Mutex<Vec<Request>>>,
) -> std::io::Result<()> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = sock.read(&mut chunk).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.lines();
    let mut first = lines.next().unwrap_or("").split_whitespace();
    let method = first.next().unwrap_or("").to_string();
    let path = first.next().unwrap_or("").to_string();
    let content_length = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
        .unwrap_or(0);

    while buf.len() < header_end + content_length {
        let n = sock.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = String::from_utf8_lossy(&buf[header_end..]).to_string();

    let request = Request { method, path, body };
    reqs.lock().unwrap().push(request.clone());

    match handler(&request) {
        Reply::Respond(status, body) => {
            let response = format!(
                "HTTP/1.1 {} X\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                status,
                body.len(),
                body
            );
            sock.write_all(response.as_bytes()).await?;
            sock.shutdown().await
        }
        Reply::Drop => Ok(()), // dropping `sock` closes it
        Reply::Hang => {
            std::future::pending::<()>().await;
            Ok(())
        }
    }
}

/// What the fake Slack Socket Mode server does with one websocket connection.
#[derive(Clone, Debug)]
pub(crate) enum WsBehavior {
    /// Say hello, then ping every 100ms until the client goes away.
    Healthy,
    /// Say hello, then send a close frame.
    CloseAfterHello,
    /// Say hello, then vanish without a close frame.
    AbruptDrop,
    /// Accept the connection and never send a byte.
    Silent,
    /// Say hello, then send a Slack `disconnect` envelope with this reason
    /// and keep the socket open (like Slack does for `refresh_requested`).
    Disconnect(&'static str),
}

pub(crate) struct MockSlackWs {
    pub addr: SocketAddr,
    /// Connections accepted so far (post-handshake).
    pub connections: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl Drop for MockSlackWs {
    fn drop(&mut self) {
        self.task.abort();
    }
}

const HELLO: &str = r#"{"type":"hello","num_connections":1,
    "debug_info":{"host":"mock"},"connection_info":{"app_id":"A1"}}"#;

impl MockSlackWs {
    pub async fn start(script: Arc<Script<WsBehavior>>) -> MockSlackWs {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let count = connections.clone();

        let task = tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    return;
                };
                let behavior = script.next();
                let count = count.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(sock).await else {
                        return;
                    };
                    count.fetch_add(1, Ordering::SeqCst);
                    use tokio_tungstenite::tungstenite::Message as M;

                    match behavior {
                        WsBehavior::Silent => {
                            // Hold it open, say nothing.
                            while let Some(Ok(_)) = ws.next().await {}
                        }
                        WsBehavior::AbruptDrop => {
                            let _ = ws.send(M::text(HELLO)).await;
                            drop(ws);
                        }
                        WsBehavior::CloseAfterHello => {
                            let _ = ws.send(M::text(HELLO)).await;
                            let _ = ws.close(None).await;
                        }
                        WsBehavior::Disconnect(reason) => {
                            let _ = ws.send(M::text(HELLO)).await;
                            let _ = ws
                                .send(M::text(format!(
                                    r#"{{"type":"disconnect","reason":"{}",
                                        "debug_info":{{"host":"mock"}}}}"#,
                                    reason
                                )))
                                .await;
                            while let Some(Ok(_)) = ws.next().await {}
                        }
                        WsBehavior::Healthy => {
                            let _ = ws.send(M::text(HELLO)).await;
                            let mut tick = tokio::time::interval(Duration::from_millis(100));
                            loop {
                                tokio::select! {
                                    _ = tick.tick() => {
                                        if ws.send(M::Ping(vec![].into())).await.is_err() {
                                            return;
                                        }
                                    }
                                    incoming = ws.next() => {
                                        if !matches!(incoming, Some(Ok(_))) {
                                            return;
                                        }
                                    }
                                }
                            }
                        }
                    }
                });
            }
        });

        MockSlackWs {
            addr,
            connections,
            task,
        }
    }
}

/// A throwaway SQLite database with the `messages` table the transports use.
/// The file is removed when this guard drops.
pub(crate) struct TestDb {
    pub pool: Pool,
    path: PathBuf,
}

impl TestDb {
    pub async fn new() -> TestDb {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "pipo-test-{}-{}.sqlite3",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_file(&path);
        let pool = Config::new(path.to_str().unwrap())
            .create_pool(Runtime::Tokio1)
            .unwrap();
        pool.get()
            .await
            .unwrap()
            .interact(|conn| {
                conn.execute_batch(
                    "CREATE TABLE messages (
                         id        INTEGER PRIMARY KEY,
                         slackid   TEXT,
                         discordid INTEGER,
                         ircid     TEXT,
                         modtime   DEFAULT (strftime('%Y-%m-%d %H:%M:%S:%s','now','localtime'))
                     );",
                )
            })
            .await
            .unwrap()
            .unwrap();
        TestDb { pool, path }
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Poll `cond` every 25ms until it holds or `within` elapses.
pub(crate) async fn eventually(within: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        if cond() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}
