use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};

use anyhow::{anyhow, Context};
use deadpool_sqlite::Pool;
use reqwest::{Client as HttpClient, Method};
use rusqlite::params;
use serde_json::Value;
use tokio::{
    sync::broadcast,
    time::{self, Duration},
};

use crate::Message;

const TRANSPORT_NAME: &'static str = "Rachni";

pub(crate) struct Rachni {
    transport_id: usize,
    server: String,
    api_key: String,
    interval: Duration,
    bus_map: HashMap<String, broadcast::Sender<Message>>,
    pool: Pool,
    pipo_id: Arc<Mutex<i64>>,
}

/// A single failed poll is logged and retried on the next tick; this many in a
/// row means something is persistently wrong, so `run()` gives up and lets the
/// supervisor start a fresh instance (new HTTP client, re-baselined streams).
const MAX_CONSECUTIVE_POLL_FAILURES: u32 = 5;
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

impl Rachni {
    pub async fn new(
        transport_id: usize,
        bus_map: &HashMap<String, broadcast::Sender<Message>>,
        server: &str,
        api_key: &str,
        interval: u64,
        buses: &Vec<String>,
        pool: Pool,
        pipo_id: Arc<Mutex<i64>>,
    ) -> anyhow::Result<Rachni> {
        let server = String::from(server);
        let api_key = String::from(api_key);
        let bus_map = buses
            .iter()
            .filter_map(|bus| bus_map.get(bus).map(|sender| (bus.clone(), sender.clone())))
            .collect();

        Ok(Rachni {
            transport_id,
            server,
            api_key,
            interval: Duration::from_secs(interval),
            bus_map,
            pool,
            pipo_id,
        })
    }

    #[cfg(test)]
    pub(crate) fn with_interval(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self
    }

    /// Ask the server which streams are live right now. A well-formed answer
    /// that isn't a JSON object is treated as "no streams"; any transport,
    /// status or parse problem is an `Err`.
    async fn fetch_streams(&self, http: &HttpClient, url: &str) -> anyhow::Result<HashSet<String>> {
        let response = http
            .request(Method::GET, url)
            .send()
            .await
            .context("request failed")?
            .error_for_status()
            .context("server returned an error status")?;
        let body = response.text().await.context("failed to read response body")?;
        let json: Value = serde_json::from_str(&body)
            .with_context(|| format!("response was not valid JSON: {:.200}", body))?;

        Ok(match json.as_object() {
            Some(map) => map.keys().cloned().collect(),
            None => HashSet::new(),
        })
    }

    pub async fn run(&self) -> anyhow::Result<()> {
        let http = HttpClient::builder().timeout(HTTP_TIMEOUT).build()?;
        let url = format!("http://{}/api/{}/stream/ping", self.server, self.api_key);
        let mut streams = self
            .fetch_streams(&http, &url)
            .await
            .context("initial stream poll failed")?;
        let mut consecutive_failures = 0u32;

        time::sleep(self.interval).await;

        loop {
            let new_stream_map = match self.fetch_streams(&http, &url).await {
                Ok(map) => {
                    if consecutive_failures > 0 {
                        eprintln!(
                            "Rachni: poll succeeded again after {} failure(s)",
                            consecutive_failures
                        );
                    }
                    consecutive_failures = 0;
                    map
                }
                Err(e) => {
                    consecutive_failures += 1;
                    eprintln!(
                        "Rachni: poll failed ({}/{}): {:#}",
                        consecutive_failures, MAX_CONSECUTIVE_POLL_FAILURES, e
                    );
                    if consecutive_failures >= MAX_CONSECUTIVE_POLL_FAILURES {
                        return Err(e.context(format!(
                            "{} consecutive poll failures",
                            consecutive_failures
                        )));
                    }
                    // Keep the previous stream state so we don't announce
                    // spurious start/stop events for a mere network blip.
                    time::sleep(self.interval).await;
                    continue;
                }
            };

            for stream in new_stream_map.difference(&streams) {
                let message = format!(
                    "has started streaming: rtmp://{}/live/{} ",
                    self.server, stream
                );

                if let Err(e) = self.send_message(stream, &message).await {
                    eprintln!("Rachni couldn't send message: {:#}", e);
                }
            }

            for stream in streams.difference(&new_stream_map) {
                if let Err(e) = self.send_message(stream, "has stopped streaming").await {
                    eprintln!("Rachni couldn't send message: {:#}", e);
                }
            }

            streams = new_stream_map;

            time::sleep(self.interval).await;
        }
    }

    async fn send_message(&self, username: &str, message: &str) -> anyhow::Result<()> {
        let pipo_id = self.insert_into_messages_table().await?;
        let avatar_url = Some(format!(
            "http://{}/profiles/default/profile_default.png",
            self.server
        ));
        let message = Message::Action {
            sender: self.transport_id,
            pipo_id,
            transport: TRANSPORT_NAME.to_string(),
            username: username.to_string(),
            avatar_url,
            thread: None,
            message: Some(message.to_string()),
            attachments: None,
            is_edit: false,
            irc_flag: false,
        };

        for (_, sender) in self.bus_map.iter() {
            sender.send(message.clone())?;
        }

        Ok(())
    }

    async fn insert_into_messages_table(&self) -> anyhow::Result<i64> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| anyhow!("couldn't get a database connection: {}", e))?;
        let pipo_id = *self.pipo_id.lock().unwrap();

        // TODO: ugly error handling needs fixing
        match conn
            .interact(move |conn| -> anyhow::Result<usize> {
                Ok(conn.execute(
                    "INSERT OR REPLACE INTO messages (id) 
                                 VALUES (?1)",
                    params![pipo_id],
                )?)
            })
            .await
        {
            Ok(res) => res,
            Err(_) => Err(anyhow!("Interact Error")),
        }?;

        let mut pipo_id = self.pipo_id.lock().unwrap();
        *pipo_id += 1;
        if *pipo_id > 40000 {
            *pipo_id = 0
        }

        Ok(*pipo_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::{spawn_supervised, BackoffPolicy};
    use crate::test_support::{eventually, MockHttp, Reply, Script, TestDb};
    use tokio::sync::broadcast::{self, error::TryRecvError};

    const KEY: &str = "KEY";

    fn fast_policy() -> BackoffPolicy {
        BackoffPolicy {
            initial: Duration::from_millis(10),
            max: Duration::from_millis(40),
            factor: 2,
            jitter: 0.0,
            stable_after: Duration::from_secs(5),
        }
    }

    struct Harness {
        server: MockHttp,
        rx: broadcast::Receiver<Message>,
        make: Box<dyn Fn() -> Rachni + Send + Sync>,
        _db: TestDb,
    }

    /// Serve `script` on the Rachni ping endpoint (anything else is a 404).
    async fn harness(script: Arc<Script<Reply>>) -> Harness {
        let ping = format!("/api/{}/stream/ping", KEY);
        let server = MockHttp::start(move |req| {
            if req.path == ping {
                script.next()
            } else {
                Reply::status(404)
            }
        })
        .await;
        let db = TestDb::new().await;
        let (tx, rx) = broadcast::channel(100);
        let bus_map = HashMap::from([("bus".to_string(), tx)]);
        let addr = server.addr.to_string();
        let pool = db.pool.clone();
        let pipo_id = Arc::new(Mutex::new(1));
        let make = Box::new(move || {
            // `new` is async only by signature; it never awaits.
            futures::executor::block_on(Rachni::new(
                0,
                &bus_map,
                &addr,
                KEY,
                1,
                &vec!["bus".to_string()],
                pool.clone(),
                pipo_id.clone(),
            ))
            .unwrap()
            .with_interval(Duration::from_millis(20))
        });
        Harness {
            server,
            rx,
            make,
            _db: db,
        }
    }

    async fn next_action(rx: &mut broadcast::Receiver<Message>) -> (String, String) {
        match tokio::time::timeout(Duration::from_secs(20), rx.recv()).await {
            Ok(Ok(Message::Action {
                username, message, ..
            })) => (username, message.unwrap_or_default()),
            other => panic!("expected an Action on the bus, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn poll_blips_do_not_lose_state_or_announce_spuriously() {
        // Baseline has bob streaming; then four bad polls (fewer than the give-up
        // threshold) of different flavours; then bob is still there and alice joins.
        let mut h = harness(Script::new([
            Reply::json(r#"{"bob":{}}"#),
            Reply::status(500),
            Reply::json("this is not json"),
            Reply::Drop,
            Reply::status(503),
            Reply::json(r#"{"bob":{},"alice":{}}"#),
        ]))
        .await;
        let rachni = (h.make)();
        let task = tokio::spawn(async move { rachni.run().await });

        let (who, what) = next_action(&mut h.rx).await;
        assert_eq!(who, "alice");
        assert!(what.starts_with("has started streaming"), "{}", what);

        // Nothing about bob (no phantom "stopped"/"started" from the blips), and
        // steady polling afterwards stays quiet.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(matches!(h.rx.try_recv(), Err(TryRecvError::Empty)));
        assert!(!task.is_finished(), "run() must survive transient failures");
        task.abort();
    }

    #[tokio::test]
    async fn run_gives_up_after_persistent_failures() {
        let h = harness(Script::new([
            Reply::json("{}"),
            Reply::status(500), // sticky
        ]))
        .await;
        let rachni = (h.make)();
        let result = tokio::time::timeout(Duration::from_secs(20), rachni.run())
            .await
            .expect("run() should return once failures are persistent");
        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains("consecutive poll failures"), "{}", err);
        assert_eq!(h.server.count("/api/"), 1 + MAX_CONSECUTIVE_POLL_FAILURES as usize);
    }

    #[tokio::test]
    async fn supervisor_retries_failed_startup() {
        let mut h = harness(Script::new([
            Reply::status(500),
            Reply::Drop,
            Reply::json("{}"),
            Reply::json(r#"{"carol":{}}"#),
        ]))
        .await;
        let make = h.make;
        let sup = spawn_supervised("Rachni", fast_policy(), move || {
            let rachni = make();
            async move { rachni.run().await }
        });

        let (who, _) = next_action(&mut h.rx).await;
        assert_eq!(who, "carol");
        sup.abort();
    }

    #[tokio::test]
    async fn supervisor_restarts_after_persistent_failures_and_rebaselines() {
        // Attempt 1: baseline ok, then 5 failures => run() errors out.
        // Attempt 2: fresh baseline `{}`, then dave appears.
        let mut script = vec![Reply::json("{}")];
        script.extend((0..MAX_CONSECUTIVE_POLL_FAILURES).map(|_| Reply::status(502)));
        script.push(Reply::json("{}"));
        script.push(Reply::json(r#"{"dave":{}}"#));
        let mut h = harness(Script::new(script)).await;
        let make = h.make;
        let sup = spawn_supervised("Rachni", fast_policy(), move || {
            let rachni = make();
            async move { rachni.run().await }
        });

        let (who, what) = next_action(&mut h.rx).await;
        assert_eq!(who, "dave");
        assert!(what.starts_with("has started streaming"));
        assert!(
            eventually(Duration::from_secs(5), || h.server.count("/api/")
                >= 2 + MAX_CONSECUTIVE_POLL_FAILURES as usize)
            .await
        );
        sup.abort();
    }
}
