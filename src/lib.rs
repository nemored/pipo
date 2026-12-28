use std::{
    collections::HashMap,
    env, fmt, os,
    sync::{Arc, Mutex},
};

use anyhow::{anyhow, Context};
use deadpool_sqlite::{Config, Runtime};
use regex::bytes::Regex;
use rusqlite::Error::QueryReturnedNoRows;
use serde::Deserialize;
use serde_json;
use tokio::{fs::File, io::AsyncReadExt, sync::broadcast};

mod discord;
mod irc;
mod mumble;
pub(crate) mod protos;
mod rachni;
pub mod slack;
mod supervisor;
mod trace;
#[cfg(test)]
mod test_support;

use crate::discord::Discord;
use crate::irc::{
    ThreadContextRepeat, ThreadFallbackStyle, ThreadPresentationMode, ThreadState, IRC,
};
use crate::mumble::Mumble;
use crate::rachni::Rachni;
use crate::slack::Slack;
use crate::supervisor::{spawn_supervised, BackoffPolicy};

pub use crate::slack::objects;

#[derive(Clone, Debug)]
enum Message {
    Action {
        sender: usize,
        pipo_id: i64,
        transport: String,
        username: String,
        avatar_url: Option<String>,
        thread: Option<ThreadRef>,
        message: Option<String>,
        attachments: Option<Vec<Attachment>>,
        is_edit: bool,
        irc_flag: bool,
    },
    Bot {
        sender: usize,
        pipo_id: i64,
        transport: String,
        message: Option<String>,
        attachments: Option<Vec<Attachment>>,
        is_edit: bool,
    },
    Delete {
        sender: usize,
        pipo_id: i64,
        transport: String,
    },
    Names {
        sender: usize,
        transport: String,
        username: String,
        message: Option<String>,
    },
    Pin {
        sender: usize,
        pipo_id: i64,
        remove: bool,
    },
    Reaction {
        sender: usize,
        pipo_id: i64,
        transport: String,
        emoji: String,
        remove: bool,
        username: Option<String>,
        avatar_url: Option<String>,
        thread: Option<ThreadRef>,
    },
    Text {
        sender: usize,
        pipo_id: i64,
        transport: String,
        username: String,
        avatar_url: Option<String>,
        thread: Option<ThreadRef>,
        message: Option<String>,
        attachments: Option<Vec<Attachment>>,
        is_edit: bool,
        irc_flag: bool,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ThreadRef {
    origin_transport: String,
    thread_root_id: Option<String>,
    reply_target_id: Option<u64>,
    root_author: Option<String>,
    root_excerpt: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct Attachment {
    id: u64,
    pipo_id: Option<i64>,
    service_name: Option<String>,
    service_url: Option<String>,
    author_name: Option<String>,
    author_subname: Option<String>,
    author_link: Option<String>,
    author_icon: Option<String>,
    filename: Option<String>,
    from_url: Option<String>,
    original_url: Option<String>,
    footer: Option<String>,
    footer_icon: Option<String>,
    content_type: Option<String>,
    size: Option<u64>,
    text: Option<String>,
    image_url: Option<String>,
    image_bytes: Option<u64>,
    image_height: Option<u64>,
    image_width: Option<u64>,
    fallback: Option<String>,
}

/// Common receive-side handling for a bus stream item: traces it, and turns a
/// lag (messages lost because this transport fell behind) into `None` so the
/// caller can log-and-continue instead of panicking.
pub(crate) fn trace_recv(
    transport: &str,
    transport_id: usize,
    channel: &str,
    item: Result<Message, impl fmt::Display>,
) -> Option<Message> {
    match item {
        Ok(message) => {
            if message.sender() != transport_id {
                trace::event(
                    "recv",
                    transport,
                    message.pipo_id(),
                    trace::RECEIVED,
                    &format!("channel={} {}", channel, message.trace_summary()),
                );
            }
            Some(message)
        }
        Err(e) => {
            eprintln!("{}: bus receiver for {} lagged: {}", transport, channel, e);
            trace::event(
                "recv",
                transport,
                None,
                trace::LAGGED,
                &format!("channel={} {}", channel, e),
            );
            None
        }
    }
}

impl Message {
    /// Variant name, for tracing.
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Message::Action { .. } => "action",
            Message::Bot { .. } => "bot",
            Message::Delete { .. } => "delete",
            Message::Names { .. } => "names",
            Message::Pin { .. } => "pin",
            Message::Reaction { .. } => "reaction",
            Message::Text { .. } => "text",
        }
    }

    pub(crate) fn pipo_id(&self) -> Option<i64> {
        match self {
            Message::Action { pipo_id, .. }
            | Message::Bot { pipo_id, .. }
            | Message::Delete { pipo_id, .. }
            | Message::Pin { pipo_id, .. }
            | Message::Reaction { pipo_id, .. }
            | Message::Text { pipo_id, .. } => Some(*pipo_id),
            Message::Names { .. } => None,
        }
    }

    pub(crate) fn sender(&self) -> usize {
        match self {
            Message::Action { sender, .. }
            | Message::Bot { sender, .. }
            | Message::Delete { sender, .. }
            | Message::Names { sender, .. }
            | Message::Pin { sender, .. }
            | Message::Reaction { sender, .. }
            | Message::Text { sender, .. } => *sender,
        }
    }

    /// Text-free description for traces: kind, origin and sizes only.
    pub(crate) fn trace_summary(&self) -> String {
        let (text_len, attachments) = match self {
            Message::Action { message, attachments, .. }
            | Message::Bot { message, attachments, .. }
            | Message::Text { message, attachments, .. } => (
                message.as_ref().map(|m| m.chars().count()),
                attachments.as_ref().map(|a| a.len()),
            ),
            Message::Names { message, .. } => (message.as_ref().map(|m| m.chars().count()), None),
            _ => (None, None),
        };
        format!(
            "kind={} sender={} text_len={} attachments={}",
            self.kind(),
            self.sender(),
            text_len.map_or("none".into(), |n| n.to_string()),
            attachments.unwrap_or(0)
        )
    }
}

impl fmt::Display for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Message::Action {
                sender: _,
                pipo_id: _,
                transport: _,
                username: _,
                avatar_url: _,
                thread: _,
                message,
                attachments: _,
                is_edit: _,
                irc_flag: _,
            } => match message {
                Some(message) => write!(f, "{}", message),
                None => write!(f, "Empty message"),
            },
            Message::Bot {
                sender: _,
                pipo_id: _,
                transport: _,
                message,
                attachments: _,
                is_edit: _,
            } => match message {
                Some(message) => write!(f, "{}", message),
                None => write!(f, "Empty message"),
            },
            Message::Delete {
                sender: _,
                pipo_id: _,
                transport: _,
            } => write!(f, "Delete message"),
            Message::Names {
                sender: _,
                transport: _,
                username: _,
                message,
            } => match message {
                Some(message) => write!(f, "{}", message),
                None => write!(f, "Empty message"),
            },
            Message::Pin {
                sender: _,
                pipo_id: _,
                remove: _,
            } => write!(f, "Pin message"),
            Message::Reaction {
                sender: _,
                pipo_id: _,
                transport: _,
                emoji,
                remove: _,
                username: _,
                avatar_url: _,
                thread: _,
            } => write!(f, ":{}:", emoji),
            Message::Text {
                sender: _,
                pipo_id: _,
                transport: _,
                username: _,
                avatar_url: _,
                thread: _,
                message,
                attachments: _,
                is_edit: _,
                irc_flag: _,
            } => match message {
                Some(message) => write!(f, "{}", message),
                None => write!(f, "Empty Message"),
            },
        }
    }
}

#[derive(Deserialize, Debug)]
struct ConfigBus {
    id: String,
}

#[derive(Deserialize, Debug)]
#[serde(tag = "transport")]
enum ConfigTransport {
    IRC {
        nickname: Arc<String>,
        server: Arc<String>,
        use_tls: bool,
        img_root: Arc<String>,
        channel_mapping: HashMap<Arc<String>, Arc<String>>,
        #[serde(default)]
        thread_presentation_mode: ThreadPresentationMode,
        #[serde(default)]
        thread_fallback_style: ThreadFallbackStyle,
        #[serde(default)]
        thread_context_repeat: ThreadContextRepeat,
        #[serde(default = "default_thread_excerpt_len")]
        thread_excerpt_len: usize,
        #[serde(default = "default_show_thread_root_marker")]
        show_thread_root_marker: bool,
    },
    Discord {
        token: Arc<String>,
        guild_id: u64,
        channel_mapping: HashMap<Arc<String>, Arc<String>>,
    },
    Slack {
        token: Arc<String>,
        bot_token: Arc<String>,
        channel_mapping: HashMap<Arc<String>, Arc<String>>,
    },
    Minecraft {
        username: Arc<String>,
        buses: Vec<Arc<String>>,
    },
    Mumble {
        server: Arc<String>,
        password: Arc<Option<String>>,
        nickname: Arc<String>,
        client_cert: Arc<Option<String>>,
        server_cert: Arc<Option<String>>,
        #[serde(default)]
        allow_self_signed_cert: bool,
        comment: Option<String>,
        channel_mapping: HashMap<Arc<String>, Arc<String>>,
        voice_channel_mapping: HashMap<Arc<String>, Arc<String>>,
    },
    Rachni {
        server: Arc<String>,
        api_key: Arc<String>,
        interval: u64,
        buses: Arc<Vec<String>>,
    },
}

#[derive(Deserialize, Debug)]
struct ParsedConfig {
    buses: Vec<ConfigBus>,
    transports: Vec<ConfigTransport>,
}

fn default_thread_excerpt_len() -> usize {
    120
}

fn default_show_thread_root_marker() -> bool {
    true
}

pub async fn inner_main() -> anyhow::Result<()> {
    let args: Vec<String> = env::args().collect();
    // `pipo trace-anomalies <trace-file>`: print messages that errored, were
    // dropped or lagged, as JSON, and exit. See docs/tracing.md.
    if args.get(1).map(String::as_str) == Some("trace-anomalies") {
        let path = args
            .get(2)
            .cloned()
            .or(env::var("PIPO_TRACE_FILE").ok())
            .context("usage: pipo trace-anomalies <trace-file>")?;
        println!("{}", serde_json::to_string_pretty(&trace::anomalies(&path)?)?);
        return Ok(());
    }
    let config_path = args.get(1).cloned().or(env::var("CONFIG_PATH").ok());
    let db_path = args.get(2).cloned().or(env::var("DB_PATH").ok());
    // Parse command line arguments
    //
    // Usage: ./pipo path-oogkm.json [path-to-db.db3]

    if config_path.is_none() || db_path.is_none() {
        println!(
            "Usage: {} path-to-config.json [path-to-db.sqlite3]",
            args.get(0).unwrap_or(&"pipo".to_owned())
        );
        return Ok(()); // no, don't do this
    }

    let mut config = File::open(config_path.unwrap())
        .await
        .context("Couldn't open config file")?;
    let db_pool = Config::new(&db_path.unwrap()).create_pool(Runtime::Tokio1)?;

    // TODO: ugly error handling needs fixing
    let pipo_id: Arc<Mutex<i64>> = Arc::new(Mutex::new(
        db_pool
            .get()
            .await?
            .interact(move |conn| -> anyhow::Result<i64> {
                match conn.query_row(
                    "SELECT name 
                                  FROM sqlite_master 
                                  WHERE type='table' 
                                  AND name='messages'",
                    [],
                    |row| row.get::<usize, String>(0),
                ) {
                    Ok(_) => eprintln!("Table found"),
                    Err(QueryReturnedNoRows) => {
                        conn.execute_batch(
                            "CREATE TABLE messages (
                                           id        INTEGER PRIMARY KEY,
                                           slackid   TEXT,
                                           discordid INTEGER,
                                           ircid     TEXT,
                                           modtime   DEFAULT 
                                             (strftime('%Y-%m-%d %H:%M:%S:%s',
                                                       'now', 
                                                       'localtime'))
                                           );
                                        CREATE TRIGGER updatemodtime
                                        BEFORE update ON messages
                                        begin
                                        update messages set modtime 
                                          = strftime('%Y-%m-%d %H:%M:%S:%s',
                                                     'now', 
                                                     'localtime') 
                                            where id = old.id;
                                        end;",
                        )?;
                    }
                    Err(e) => return Err(anyhow!(e)),
                }

                let ircid_exists = conn
                    .prepare("PRAGMA table_info(messages)")?
                    .query_map([], |row| row.get::<usize, String>(1))?
                    .filter_map(Result::ok)
                    .any(|column| column == "ircid");
                if !ircid_exists {
                    conn.execute("ALTER TABLE messages ADD COLUMN ircid TEXT", [])?;
                }

                Ok(
                    match conn.query_row(
                        "SELECT id FROM messages 
                                     ORDER BY modtime DESC",
                        [],
                        |row| row.get(0),
                    ) {
                        Ok(id) => id,
                        Err(_) => 0,
                    },
                )
            })
            .await
            .unwrap_or_else(|_| Err(anyhow!("Interact Error")))?
            + 1,
    ));

    // Parse JSON
    let mut read_buf = Vec::new();
    config
        .read_to_end(&mut read_buf)
        .await
        .context("Couldn't read config file")?;
    let comment_removal_regex = Regex::new("//[^\n\r]*").unwrap();

    // do the rest
    let read_buf = comment_removal_regex.replace_all(&read_buf, &b""[..]);

    let config_json: ParsedConfig = serde_json::from_slice(&read_buf[..])
        .context("Couldn't parse the JSON in the config file")?;

    // Once the configuration JSON has been deserialized into a
    // ParsedConfig, iterate through buses, creating a broadcast channel
    // for each.
    let mut bus_map: HashMap<String, broadcast::Sender<Message>> = HashMap::new();
    for bus in config_json.buses.into_iter() {
        bus_map.insert(bus.id, broadcast::channel(100).0);
    }

    // Create Sender and Receiver for database mpsc channel
    // let (db_tx, mut db_rx): (mpsc::Sender<(String, String)>,
    //                  mpsc::Receiver<(String, String)>)
    //     = mpsc::channel(100);

    // Now do transports and create a ???
    // for each.

    let mut all_transport_tasks = vec![];
    // let handle = tokio::spawn(async move {
    //     while let Some((command, message)) = db_rx.recv().await {
    //         match command.as_str() {
    //         "execute" => if let Err(e) = db.execute(&message, []) {
    //             eprintln!("Error executing db command: {}", e);
    //         },
    //         default => eprintln!("{} not implemented.", default)
    //         }
    //     }
    // });

    // all_transport_tasks.push(handle);

    for transport_id in 0..config_json.transports.len() {
        match &config_json.transports[transport_id] {
            ConfigTransport::IRC {
                nickname,
                server,
                use_tls,
                img_root,
                channel_mapping,
                thread_presentation_mode,
                thread_fallback_style,
                thread_context_repeat,
                thread_excerpt_len,
                show_thread_root_marker,
            } => {
                let bus_map = bus_map.clone();
                let pipo_id = pipo_id.clone();
                let db_pool = db_pool.clone();
                let nickname = nickname.clone();
                let server = server.clone();
                let use_tls = *use_tls;
                let img_root = img_root.clone();
                let channel_mapping = channel_mapping.clone();
                let thread_presentation_mode = *thread_presentation_mode;
                let thread_fallback_style = *thread_fallback_style;
                let thread_context_repeat = *thread_context_repeat;
                let thread_excerpt_len = *thread_excerpt_len;
                let show_thread_root_marker = *show_thread_root_marker;
                // Reply tokens users have already been shown must keep working
                // across reconnects, so this outlives any one instance.
                let thread_state = ThreadState::default();
                let handle = spawn_supervised("IRC", BackoffPolicy::default(), move || {
                    let bus_map = bus_map.clone();
                    let pipo_id = pipo_id.clone();
                    let db_pool = db_pool.clone();
                    let nickname = nickname.clone();
                    let server = server.clone();
                    let img_root = img_root.clone();
                    let channel_mapping = channel_mapping.clone();
                    let thread_state = thread_state.clone();
                    async move {
                        let mut instance = IRC::new(
                            &bus_map,
                            pipo_id,
                            db_pool,
                            nickname.to_string(),
                            server.to_string(),
                            use_tls,
                            &img_root,
                            &channel_mapping,
                            thread_presentation_mode,
                            thread_fallback_style,
                            thread_context_repeat,
                            thread_excerpt_len,
                            show_thread_root_marker,
                            transport_id,
                        )
                        .await?
                        .with_thread_state(thread_state);
                        instance.connect().await
                    }
                });
                all_transport_tasks.push(handle);
            }
            ConfigTransport::Discord {
                token,
                guild_id,
                channel_mapping,
            } => {
                let bus_map = bus_map.clone();
                let pipo_id = pipo_id.clone();
                let db_pool = db_pool.clone();
                let token = token.clone();
                let guild_id = *guild_id;
                let channel_mapping = channel_mapping.clone();
                let handle = spawn_supervised("Discord", BackoffPolicy::default(), move || {
                    let bus_map = bus_map.clone();
                    let pipo_id = pipo_id.clone();
                    let db_pool = db_pool.clone();
                    let token = token.clone();
                    let channel_mapping = channel_mapping.clone();
                    async move {
                        let mut instance = Discord::new(
                            transport_id,
                            &bus_map,
                            pipo_id,
                            db_pool,
                            token.to_string(),
                            guild_id,
                            &channel_mapping,
                        )
                        .await?;
                        instance.connect().await
                    }
                });
                all_transport_tasks.push(handle);
            }
            ConfigTransport::Slack {
                token,
                bot_token,
                channel_mapping,
            } => {
                // Each attempt builds a brand-new Slack instance, so a restart
                // starts from clean sockets, caches and bus subscriptions.
                let bus_map = bus_map.clone();
                let pipo_id = pipo_id.clone();
                let db_pool = db_pool.clone();
                let token = token.clone();
                let bot_token = bot_token.clone();
                let channel_mapping = channel_mapping.clone();
                let handle = spawn_supervised("Slack", BackoffPolicy::default(), move || {
                    let bus_map = bus_map.clone();
                    let pipo_id = pipo_id.clone();
                    let db_pool = db_pool.clone();
                    let token = token.clone();
                    let bot_token = bot_token.clone();
                    let channel_mapping = channel_mapping.clone();
                    async move {
                        let mut instance = Slack::new(
                            transport_id,
                            &bus_map,
                            pipo_id,
                            db_pool,
                            token.to_string(),
                            bot_token.to_string(),
                            &channel_mapping,
                        )
                        .await?;
                        instance.connect().await
                    }
                });
                all_transport_tasks.push(handle);
            }
            ConfigTransport::Minecraft {
                username: _,
                buses: _,
            } => todo!("Minecraft"),
            ConfigTransport::Mumble {
                server,
                password,
                nickname,
                client_cert,
                server_cert,
                allow_self_signed_cert,
                comment,
                channel_mapping,
                voice_channel_mapping,
            } => {
                let bus_map = bus_map.clone();
                let pipo_id = pipo_id.clone();
                let db_pool = db_pool.clone();
                let server = server.clone();
                let password = password.clone();
                let nickname = nickname.clone();
                let client_cert = client_cert.clone();
                let server_cert = server_cert.clone();
                let allow_self_signed_cert = *allow_self_signed_cert;
                let comment = comment.clone();
                let channel_mapping = channel_mapping.clone();
                let voice_channel_mapping = voice_channel_mapping.clone();
                let handle = spawn_supervised("Mumble", BackoffPolicy::default(), move || {
                    let bus_map = bus_map.clone();
                    let pipo_id = pipo_id.clone();
                    let db_pool = db_pool.clone();
                    let server = server.clone();
                    let password = password.clone();
                    let nickname = nickname.clone();
                    let client_cert = client_cert.clone();
                    let server_cert = server_cert.clone();
                    let comment = comment.clone();
                    let channel_mapping = channel_mapping.clone();
                    let voice_channel_mapping = voice_channel_mapping.clone();
                    async move {
                        let mut instance = Mumble::new(
                            transport_id,
                            server,
                            password,
                            nickname,
                            client_cert,
                            server_cert,
                            allow_self_signed_cert,
                            comment.as_deref(),
                            &bus_map,
                            &channel_mapping,
                            &voice_channel_mapping,
                            pipo_id,
                            db_pool,
                        )
                        .await?;
                        instance.run().await
                    }
                });
                all_transport_tasks.push(handle);
            }
            ConfigTransport::Rachni {
                server,
                api_key,
                interval,
                buses,
            } => {
                let bus_map = bus_map.clone();
                let pipo_id = pipo_id.clone();
                let db_pool = db_pool.clone();
                let server = server.clone();
                let api_key = api_key.clone();
                let interval = *interval;
                let buses = buses.clone();
                let handle = spawn_supervised("Rachni", BackoffPolicy::default(), move || {
                    let bus_map = bus_map.clone();
                    let pipo_id = pipo_id.clone();
                    let db_pool = db_pool.clone();
                    let server = server.clone();
                    let api_key = api_key.clone();
                    let buses = buses.clone();
                    async move {
                        let instance = Rachni::new(
                            transport_id,
                            &bus_map,
                            &server,
                            &api_key,
                            interval,
                            &buses,
                            db_pool,
                            pipo_id,
                        )
                        .await?;
                        instance.run().await
                    }
                });
                all_transport_tasks.push(handle);
            }
        }
    }

    for task in all_transport_tasks {
        match task.await {
            Ok(_) => (),
            Err(e) => eprintln!("Task error: {:#}", e),
        }
    }

    Ok(())
}

#[cfg(test)]
mod config_tests {
    use super::*;

    /// `allow_self_signed_cert` of a Mumble entry that also has `extra`.
    fn allow_self_signed_cert(extra: &str) -> bool {
        let json = format!(
            r#"{{"transport": "Mumble", "server": "localhost", "password": null,
                "nickname": "pipo", "client_cert": null, "server_cert": null,
                "channel_mapping": {{}}, "voice_channel_mapping": {{}}{}}}"#,
            extra
        );
        match serde_json::from_str(&json).unwrap() {
            ConfigTransport::Mumble {
                allow_self_signed_cert,
                ..
            } => allow_self_signed_cert,
            other => panic!("parsed as {:?}", other),
        }
    }

    #[test]
    fn mumble_refuses_self_signed_certificates_by_default() {
        assert!(!allow_self_signed_cert(""));
    }

    #[test]
    fn mumble_self_signed_certificates_can_be_allowed() {
        assert!(allow_self_signed_cert(
            r#", "allow_self_signed_cert": true"#
        ));
    }
}
