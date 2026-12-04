use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};

use anyhow::anyhow;
use async_recursion::async_recursion;
use deadpool_sqlite::Pool;
use futures::{
    stream::{SplitSink, SplitStream, StreamExt as FuturesStreamExt},
    SinkExt,
};
use lazy_static::lazy_static;
use regex::{Captures, Regex};
use reqwest::{
    header::{self, HeaderMap},
    multipart::Form,
    Client as HttpClient, Method,
};
use rusqlite::params;
use serde_json::Value;
use tokio::{net::TcpStream, sync::broadcast, time::Duration};
use tokio_stream::{wrappers::BroadcastStream, StreamExt, StreamMap};
use tokio_tungstenite::*;

use crate::{Message, ThreadRef};

pub mod objects;
#[cfg(test)]
mod recovery_tests;
use objects::{Message as SlackMessage, *};
//mod parse;
//use parse::*;

const TRANSPORT_NAME: &'static str = "Slack";
const DEFAULT_API_BASE: &str = "https://slack.com/api";
/// Slack pings Socket Mode connections regularly; if we hear nothing at all
/// (not even a ping) for this long the connection is presumed dead, which
/// happens with half-open TCP connections that never report an error.
const DEFAULT_WS_IDLE_TIMEOUT: Duration = Duration::from_secs(180);
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_TIMEOUT: Duration = Duration::from_secs(60);

pub(crate) struct Slack {
    transport_id: usize,
    http: HttpClient,
    websocket: WebSocket,
    token: String,
    bot_token: String,
    pool: Pool,
    pipo_id: Arc<Mutex<i64>>,
    channels: HashMap<String, broadcast::Sender<Message>>,
    channel_map: HashMap<String, String>,
    id_map: HashMap<String, String>,
    users: HashMap<String, User>,
    thread_metadata_cache: HashMap<String, SlackThreadMetadata>,
    seen_event_ids: VecDeque<String>,
    api_base: String,
    ws_idle_timeout: Duration,
}

#[derive(Clone, Debug, Default)]
struct SlackThreadMetadata {
    root_author: Option<String>,
    root_excerpt: Option<String>,
}

struct WebSocket {
    endpoint: Option<reqwest::Url>,
    ws_sink: Option<SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, tungstenite::Message>>,
    ws_stream: StreamMap<usize, SplitStream<WebSocketStream<MaybeTlsStream<TcpStream>>>>,
    next_connection_id: usize,
}

impl Slack {
    pub async fn new(
        transport_id: usize,
        bus_map: &HashMap<String, broadcast::Sender<Message>>,
        pipo_id: Arc<Mutex<i64>>,
        pool: Pool,
        token: String,
        bot_token: String,
        channel_mapping: &HashMap<Arc<String>, Arc<String>>,
    ) -> anyhow::Result<Slack> {
        let channels = channel_mapping
            .iter()
            .filter_map(|(channelname, busname)| {
                if let Some(sender) = bus_map.get(busname.as_ref()) {
                    Some((channelname.as_ref().clone(), sender.clone()))
                } else {
                    eprintln!("No bus named '{}' in configuration file.", busname);
                    None
                }
            })
            .collect();

        Ok(Slack {
            transport_id,
            http: HttpClient::builder()
                .connect_timeout(HTTP_CONNECT_TIMEOUT)
                .timeout(HTTP_TIMEOUT)
                .build()?,
            websocket: WebSocket {
                endpoint: None,
                ws_sink: None,
                ws_stream: StreamMap::new(),
                next_connection_id: 0,
            },
            token,
            bot_token,
            channels,
            pool,
            pipo_id,
            channel_map: HashMap::new(),
            id_map: HashMap::new(),
            users: HashMap::new(),
            thread_metadata_cache: HashMap::new(),
            seen_event_ids: VecDeque::with_capacity(50),
            api_base: DEFAULT_API_BASE.to_string(),
            ws_idle_timeout: DEFAULT_WS_IDLE_TIMEOUT,
        })
    }

    fn api_url(&self, method: &str) -> String {
        format!("{}/{}", self.api_base.trim_end_matches('/'), method)
    }

    #[cfg(test)]
    pub(crate) fn with_api_base(mut self, api_base: impl Into<String>) -> Self {
        self.api_base = api_base.into();
        self
    }

    #[cfg(test)]
    pub(crate) fn with_ws_idle_timeout(mut self, timeout: Duration) -> Self {
        self.ws_idle_timeout = timeout;
        self
    }

    pub async fn connect(&mut self) -> anyhow::Result<()> {
        self.connect_websocket().await?;

        let mut headers = HeaderMap::new();

        headers.insert(
            header::AUTHORIZATION,
            ("Bearer ".to_owned() + &self.bot_token).parse()?,
        );

        let response = self
            .http
            .request(Method::POST, self.api_url("conversations.list"))
            .headers(headers)
            .send()
            .await?;
        let json: Value = serde_json::from_str(response.text().await?.as_str())?;

        if json["ok"] == false {
            return Err(anyhow!("{:?}", json));
        }

        let channels = json["channels"]
            .as_array()
            .ok_or_else(|| anyhow!("conversations.list response has no channels: {:?}", json))?;
        for channel in channels.iter() {
            let (name, id) = match (channel["name"].as_str(), channel["id"].as_str()) {
                (Some(name), Some(id)) => (format!("#{}", name), id.to_string()),
                _ => return Err(anyhow!("malformed channel in conversations.list: {:?}", channel)),
            };
            self.channel_map.insert(name.clone(), id.clone());
            self.id_map.insert(id, name);
        }

        let mut input_buses = StreamMap::new();

        for (channel_name, channel) in self.channels.iter() {
            input_buses.insert(
                channel_name.clone(),
                BroadcastStream::new(channel.subscribe()),
            );
        }

        self.get_users_list().await?;

        let idle = tokio::time::sleep(self.ws_idle_timeout);
        tokio::pin!(idle);

        loop {
            tokio::select! {
            Some((channel, message))
                = StreamExt::next(&mut input_buses) => {
                let message = match message {
                    Ok(message) => message,
                    Err(e) => {
                        // The bus overflowed because we fell behind; the
                        // skipped messages are gone, but we're still healthy.
                        eprintln!("Slack: bus receiver for {} lagged: {}", channel, e);
                        continue;
                    }
                };
                match message {
                    Message::Action {
                    sender,
                    pipo_id,
                    transport,
                    username,
                    avatar_url,
                    thread,
                    message,
                    attachments,
                    is_edit,
                    irc_flag: _,
                    } => {
                    if sender != self.transport_id {
                        if let Err(e)
                        = self.post_action_message(pipo_id,
                                       &channel,
                                       transport,
                                       username,
                                       avatar_url,
                                       thread,
                                       message,
                                       attachments,
                                       is_edit)
                        .await {
                            eprintln!("Failed to post message:\
                                   {}", e);
                        }
                    }
                    },
                    Message::Bot {
                    sender,
                    pipo_id: _,
                    transport,
                    message,
                    attachments,
                    is_edit,
                    } => {
                    if sender != self.transport_id {
                        if let Err(e)
                        = self.post_bot_message(&channel,
                                    transport,
                                    message,
                                    attachments,
                                    is_edit)
                        .await {
                            eprintln!("Failed to post message:\
                                   {}", e);
                        }
                    }
                    },
                    Message::Delete {
                    sender,
                    pipo_id,
                    transport: _,
                    } => {
                    if sender != self.transport_id {
                        if let Err(e)
                        = self.delete_message(pipo_id,
                                      &channel).await {
                            eprintln!("Couldn't delete \
                                   message: {}", e);
                        }
                    }
                    },
                    Message::Names {
                    sender,
                    transport,
                    username,
                    message,
                    } => {
                    if sender != self.transport_id {
                        if let Err(e)
                        = self.post_names_message(&channel,
                                      transport,
                                      username,
                                      message)
                        .await {
                            eprintln!("Failed to post message:\
                                   {}", e);
                        }
                    }
                    },
                    Message::Pin {
                    sender,
                    pipo_id,
                    remove,
                    } => if sender != self.transport_id {
                    if !remove {
                        if let Err(e) = self.pins_add(&channel,
                                      pipo_id)
                        .await {
                            eprintln!("Failed to remove pin: \
                                   {}", e)
                        }
                    }
                    else {
                        if let Err(e) = self.pins_remove(&channel,
                                         pipo_id)
                        .await {
                            eprintln!("Failed to add pin: {}",
                                  e)
                        }
                    }
                    },
                    Message::Reaction {
                    sender,
                    pipo_id,
                    transport,
                    emoji,
                    remove,
                    username,
                    avatar_url,
                    thread
                    } => if sender != self.transport_id {
                    if !remove {
                        if let Err(e)
                        = self.add_reaction(pipo_id,
                                    &channel,
                                    transport,
                                    emoji,
                                    username,
                                    avatar_url,
                                    thread).await {
                            eprintln!("Failed to add \
                                   reaction: {}", e)
                        }
                    }
                    else {
                        if let Err(e)
                        = self.remove_reaction(pipo_id,
                                       &channel,
                                       transport,
                                       emoji,
                                       username,
                                       avatar_url,
                                       thread)
                        .await {
                            eprintln!("Failed to remove \
                                   reaction: {}", e)
                        }
                    }
                    }
                    Message::Text {
                    sender,
                    pipo_id,
                    transport,
                    username,
                    avatar_url,
                    thread,
                    message,
                    attachments,
                    is_edit,
                    irc_flag: _,
                    } => {
                    if sender != self.transport_id {
                        if let Err(e)
                        = self.post_text_message(pipo_id,
                                     &channel,
                                     transport,
                                     username,
                                     avatar_url,
                                     thread,
                                     message,
                                     attachments,
                                     is_edit)
                        .await {
                            eprintln!("Failed to post message:\
                                   {}", e);
                        }
                    }
                    }
                }
                }
            message
                = StreamExt::next(&mut self.websocket.ws_stream) => {
                // eprintln!("WS Message: {:?}", message);
                match message {
                    Some((cid, Ok(message))) => {
                    idle.as_mut().reset(tokio::time::Instant::now()
                                        + self.ws_idle_timeout);
                    if message.is_text() {
                        // eprintln!("<- Slack: {:?}", message);
                        let response: Response
                        = serde_json::from_str(&message
                                       .to_text()
                                       .unwrap())
                        .unwrap_or_else(|e| {
                            Response::Unhandled {
                            error: e.to_string(),
                            }
                        });
                        if let Err(e)
                        = self.handle_response(cid,
                                       response).await
                        {
                        eprintln!("{}\n{}", e, message);
                        }
                    }
                    },
                    Some((_cid, Err(e))) => {
                        // Let the supervisor tear everything down and start
                        // over with a fresh session.
                        return Err(anyhow::Error::new(e)
                            .context("Slack websocket error"));
                    },
                    None => return Err(anyhow!(
                        "Slack websocket closed and no connections remain")),
                }
                }
            _ = &mut idle => {
                return Err(anyhow!(
                    "no data (not even a ping) from the Slack websocket \
                     for {:?}; connection presumed dead",
                    self.ws_idle_timeout));
            }
            else => { break }
            }
            match self.websocket.ws_sink.as_mut() {
                Some(ws) => ws.flush().await?,
                None => self.connect_websocket().await?,
            }
        }

        Ok(())
    }

    async fn connect_websocket(&mut self) -> anyhow::Result<()> {
        let mut headers = HeaderMap::new();

        headers.insert(
            header::CONTENT_TYPE,
            "application/x-www-form-urlencoded".parse()?,
        );
        headers.insert(
            header::AUTHORIZATION,
            ("Bearer ".to_owned() + &self.token).parse()?,
        );

        let response = self
            .http
            .request(Method::POST, self.api_url("apps.connections.open"))
            .headers(headers)
            .send()
            .await?;
        let json: Value = serde_json::from_str(response.text().await?.as_str())?;
        if json["ok"] == false {
            return Err(anyhow!("{:?}", json));
        }

        let url = format!(
            "{}{}",
            json["url"]
                .as_str()
                .ok_or_else(|| anyhow!("apps.connections.open response has no url: {:?}", json))?,
            "&debug_reconnects=false"
        );

        // eprintln!("WS URL: {}", url);

        self.websocket.endpoint = Some(reqwest::Url::parse(&url)?);

        let (ws, _) = tokio::time::timeout(
            HTTP_TIMEOUT,
            connect_async(self.websocket.endpoint.as_ref().unwrap().to_string()),
        )
        .await
        .map_err(|_| anyhow!("timed out connecting to the Slack websocket"))??;

        let (sink, stream) = ws.split();
        self.websocket.ws_sink = Some(sink);
        self.websocket
            .ws_stream
            .insert(self.websocket.next_connection_id, stream);
        self.websocket.next_connection_id += 1;

        Ok(())
    }

    async fn acknowledge(&mut self, envelope_id: &str) -> anyhow::Result<()> {
        let ack: Value = serde_json::json!({"envelope_id": envelope_id});
        self.websocket
            .ws_sink
            .as_mut()
            .unwrap()
            .feed(tungstenite::Message::text(ack.to_string() + "\n"))
            .await?;

        Ok(())
    }

    async fn add_reaction(
        &mut self,
        pipo_id: i64,
        channel: &str,
        _transport: String,
        emoji: String,
        _username: Option<String>,
        _avatar_url: Option<String>,
        _thread: Option<ThreadRef>,
    ) -> anyhow::Result<()> {
        let mut headers = HeaderMap::new();
        let channel = match self.channel_map.get(channel) {
            Some(s) => s,
            None => return Err(anyhow!("Could not find id for channel {}", channel)),
        };
        let ts = match self.select_slackid_from_messages(pipo_id).await? {
            Some(ts) => ts,
            None => return Err(anyhow!("No slack_id for given pipo_id")),
        };

        let mut shortcode = None;
        if let Some(emoji) = emojis::get_by_shortcode(&emoji) {
            if let Some(s) = emoji.shortcode() {
                shortcode = Some(s.to_string());
            }
        }

        let emoji = match shortcode {
            Some(s) => s,
            None => emoji,
        };

        let body = serde_json::json!({
            "channel":channel,
            "name":emoji,
            "timestamp":ts
        })
        .to_string();

        headers.insert(header::CONTENT_TYPE, "application/json".parse()?);
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {}", self.bot_token).parse()?,
        );

        let response = self
            .http
            .request(Method::POST, self.api_url("reactions.add"))
            .headers(headers)
            .body(body)
            .send()
            .await?;

        let json: Value = serde_json::from_str(response.text().await?.as_str())?;

        if json["ok"] == false {
            return Err(anyhow!(
                "E: slack.rs:Slack::add_reaction(): {}",
                json["error"]
            ));
        }

        Ok(())
    }

    async fn delete_message(&mut self, pipo_id: i64, channel: &str) -> anyhow::Result<()> {
        let mut headers = HeaderMap::new();
        let channel = match self.channel_map.get(channel) {
            Some(s) => s,
            None => return Err(anyhow!("Could not find id for channel {}", channel)),
        };
        let ts = match self.select_slackid_from_messages(pipo_id).await? {
            Some(ts) => ts,
            None => return Err(anyhow!("No slack_id for given pipo_id")),
        };
        let body = serde_json::json!({
        "channel":channel,
        "ts":ts})
        .to_string();

        headers.insert(header::CONTENT_TYPE, "application/json".parse()?);
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {}", self.bot_token).parse()?,
        );

        let response = self
            .http
            .request(Method::POST, self.api_url("chat.delete"))
            .headers(headers)
            .body(body)
            .send()
            .await?;
        let json: Value = serde_json::from_str(response.text().await?.as_str())?;
        if json["ok"] == false {
            return Err(anyhow!(
                "E: slack.rs:Slack::delete_message(): {}",
                json["error"]
            ));
        }

        Ok(())
    }

    async fn pins_add(&mut self, channel: &str, pipo_id: i64) -> anyhow::Result<()> {
        let mut headers = HeaderMap::new();
        let channel = match self.channel_map.get(channel) {
            Some(s) => s,
            None => return Err(anyhow!("Could not find id for channel {}", channel)),
        };
        let ts = match self.select_slackid_from_messages(pipo_id).await? {
            Some(ts) => ts,
            None => return Err(anyhow!("No slack_id for given pipo_id")),
        };

        let body = serde_json::json!({
            "channel":channel,
            "timestamp":ts
        })
        .to_string();

        headers.insert(header::CONTENT_TYPE, "application/json".parse()?);
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {}", self.bot_token).parse()?,
        );

        let response = self
            .http
            .request(Method::POST, self.api_url("pins.add"))
            .headers(headers)
            .body(body)
            .send()
            .await?;

        let json: Value = serde_json::from_str(response.text().await?.as_str())?;

        if json["ok"] == false {
            return Err(anyhow!(
                "E: slack.rs:Slack::pins_remove(): {}",
                json["error"]
            ));
        }

        Ok(())
    }

    async fn pins_remove(&mut self, channel: &str, pipo_id: i64) -> anyhow::Result<()> {
        let mut headers = HeaderMap::new();
        let channel = match self.channel_map.get(channel) {
            Some(s) => s,
            None => return Err(anyhow!("Could not find id for channel {}", channel)),
        };
        let ts = match self.select_slackid_from_messages(pipo_id).await? {
            Some(ts) => ts,
            None => return Err(anyhow!("No slack_id for given pipo_id")),
        };

        let body = serde_json::json!({
            "channel":channel,
            "timestamp":ts
        })
        .to_string();

        headers.insert(header::CONTENT_TYPE, "application/json".parse()?);
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {}", self.bot_token).parse()?,
        );

        let response = self
            .http
            .request(Method::POST, self.api_url("pins.remove"))
            .headers(headers)
            .body(body)
            .send()
            .await?;

        let json: Value = serde_json::from_str(response.text().await?.as_str())?;

        if json["ok"] == false {
            return Err(anyhow!(
                "E: slack.rs:Slack::pins_remove(): {}",
                json["error"]
            ));
        }

        Ok(())
    }

    async fn post_action_message(
        &mut self,
        pipo_id: i64,
        channel: &str,
        transport: String,
        username: String,
        avatar_url: Option<String>,
        thread: Option<ThreadRef>,
        message: Option<String>,
        attachments: Option<Vec<crate::Attachment>>,
        is_edit: bool,
    ) -> anyhow::Result<()> {
        let thread_ts = match thread {
            Some(thread_ref) => thread_ref.thread_root_id,
            None => None,
        };
        let message = message.map(|s| format!("_{}_", s));

        if is_edit {
            if let Some(ts) = self.select_slackid_from_messages(pipo_id).await? {
                return self
                    .update(
                        ts,
                        channel,
                        transport,
                        username,
                        avatar_url,
                        message,
                        attachments,
                    )
                    .await;
            }
        }

        return self
            .post_message(
                pipo_id,
                channel,
                transport,
                username,
                avatar_url,
                thread_ts,
                message,
                attachments,
            )
            .await;
    }

    async fn post_bot_message(
        &mut self,
        _channel: &str,
        _transport: String,
        _message: Option<String>,
        _attachments: Option<Vec<crate::Attachment>>,
        _is_edit: bool,
    ) -> anyhow::Result<()> {
        Err(anyhow!(
            "slack.rs:Slack::post_bot_message() not yet implemented."
        ))
    }

    async fn post_names_message(
        &mut self,
        channel: &str,
        transport: String,
        username: String,
        message: Option<String>,
    ) -> anyhow::Result<()> {
        let message = message.unwrap();
        if message.as_str() == "/names" {
            let users: Vec<String> = self.users.iter().map(|(user, _)| user.clone()).collect();
            let message = Message::Names {
                sender: self.transport_id,
                transport: TRANSPORT_NAME.to_string(),
                username: username,
                message: Some(serde_json::json!(users).to_string()),
            };

            return match self.id_map.get(channel) {
                Some(channel) => {
                    let channel = channel.clone();
                    self.send_message(&channel, message).await
                }
                None => Err(anyhow!(
                    "Couldn't find channel name for channel \
                     id: {}",
                    channel
                )),
            };
        } else {
            let mut headers = HeaderMap::new();
            let json: Value = serde_json::from_str(&message)?;
            let username = match self.users.get(&username) {
                Some(user) => match &user.id {
                    Some(s) => s,
                    None => {
                        return Err(anyhow!(
                            "Couldn't find user id for \
                        user: {}",
                            username
                        ))
                    }
                },
                None => {
                    return Err(anyhow!(
                        "Couldn't find user {} in local \
                        cache",
                        username
                    ))
                }
            };
            let users = match json.as_array() {
                Some(users) => {
                    let users = users
                        .into_iter()
                        .filter_map(|user| {
                            user.as_str().map(|s| Element::RichTextSection {
                                elements: vec![Element::Text {
                                    text: s.to_string(),
                                    style: None,
                                }],
                            })
                        })
                        .collect();

                    Element::RichTextList {
                        elements: users,
                        style: "bullet".to_string(),
                        indent: 0,
                        border: None,
                    }
                }
                None => Element::Text {
                    text: "No users.".to_string(),
                    style: None,
                },
            };
            let blocks = vec![Block::RichText {
                //block_id: "response_block".to_string(),
                block_id: None,
                elements: vec![
                    Element::RichTextSection {
                        elements: vec![
                            Element::Text {
                                text: transport,
                                style: Some(Style {
                                    bold: Some(true),
                                    code: None,
                                    italic: None,
                                    strike: None,
                                }),
                            },
                            Element::Text {
                                text: "\n".to_string(),
                                style: None,
                            },
                        ],
                    },
                    users,
                ],
            }];
            let body = serde_json::json!({
            "channel":channel,
            "user":username,
            "blocks":blocks,
            })
            .to_string();

            headers.insert(header::CONTENT_TYPE, "application/json".parse()?);
            headers.insert(
                header::AUTHORIZATION,
                format!("Bearer {}", self.bot_token).parse()?,
            );

            self.http
                .request(Method::POST, self.api_url("chat.postEphemeral"))
                .body(body)
                .send()
                .await?;

            return Ok(());
        }
    }

    async fn post_text_message(
        &mut self,
        pipo_id: i64,
        channel: &str,
        transport: String,
        username: String,
        avatar_url: Option<String>,
        thread: Option<ThreadRef>,
        message: Option<String>,
        attachments: Option<Vec<crate::Attachment>>,
        is_edit: bool,
    ) -> anyhow::Result<()> {
        let thread_ts = match thread {
            Some(thread_ref) => match thread_ref.reply_target_id {
                Some(reply_target_id) => self.get_slackid_from_discordid(reply_target_id).await?,
                None => thread_ref.thread_root_id,
            },
            None => None,
        };

        if is_edit {
            if let Some(ts) = self.select_slackid_from_messages(pipo_id).await? {
                return self
                    .update(
                        ts,
                        channel,
                        transport,
                        username,
                        avatar_url,
                        message,
                        attachments,
                    )
                    .await;
            }
        }

        return self
            .post_message(
                pipo_id,
                channel,
                transport,
                username,
                avatar_url,
                thread_ts,
                message,
                attachments,
            )
            .await;
    }

    async fn post_message(
        &mut self,
        pipo_id: i64,
        channel: &str,
        transport: String,
        username: String,
        avatar_url: Option<String>,
        thread_ts: Option<String>,
        message: Option<String>,
        attachments: Option<Vec<crate::Attachment>>,
    ) -> anyhow::Result<()> {
        let mut headers = HeaderMap::new();
        let channel = match self.channel_map.get(channel) {
            Some(s) => s.clone(),
            None => return Err(anyhow!("Could not find id for channel {}", channel)),
        };
        let message = message.map(|s| self.insert_user_names(s));
        let icon_url = Slack::get_avatar_url(avatar_url);
        let username = format!("{} ({})", &username, transport);
        let attachments = match attachments {
            Some(a) => Some(self.prepare_attachments_for_slack(&channel, a).await),
            None => None,
        };
        let body = match thread_ts {
            Some(thread_ts) => serde_json::json!({
        "channel":channel,
        "text":message,
        "username":username,
        "icon_url":icon_url,
        "thread_ts":thread_ts,
        "attachments":attachments})
            .to_string(),
            None => serde_json::json!({
        "channel":channel,
        "text":message,
        "username":username,
        "icon_url":icon_url,
        "attachments":attachments})
            .to_string(),
        };

        headers.insert(header::CONTENT_TYPE, "application/json".parse()?);
        headers.insert(
            header::AUTHORIZATION,
            ("Bearer ".to_owned() + &self.bot_token).parse()?,
        );

        let response = self
            .http
            .request(Method::POST, self.api_url("chat.postMessage"))
            .headers(headers)
            .body(body)
            .send()
            .await?;
        let json: Value = serde_json::from_str(response.text().await?.as_str())?;
        if json["ok"] == false {
            return Err(anyhow!(
                "E: slack.rs:Slack::post_message(): {}",
                json["error"]
            ));
        }

        if let Some(ts) = json["ts"].as_str() {
            self.update_messages(pipo_id, ts.to_string()).await?;
        }

        Ok(())
    }

    async fn remove_reaction(
        &mut self,
        pipo_id: i64,
        channel: &str,
        _transport: String,
        emoji: String,
        _username: Option<String>,
        _avatar_url: Option<String>,
        _thread: Option<ThreadRef>,
    ) -> anyhow::Result<()> {
        let mut headers = HeaderMap::new();
        let channel = match self.channel_map.get(channel) {
            Some(s) => s,
            None => return Err(anyhow!("Could not find id for channel {}", channel)),
        };
        let ts = match self.select_slackid_from_messages(pipo_id).await? {
            Some(ts) => ts,
            None => return Err(anyhow!("No slack_id for given pipo_id")),
        };

        let body = serde_json::json!({
            "name":emoji,
            "channel":channel,
            "timestamp":ts
        })
        .to_string();

        headers.insert(header::CONTENT_TYPE, "application/json".parse()?);
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {}", self.bot_token).parse()?,
        );

        let response = self
            .http
            .request(Method::POST, self.api_url("reactions.remove"))
            .headers(headers)
            .body(body)
            .send()
            .await?;

        let json: Value = serde_json::from_str(response.text().await?.as_str())?;

        if json["ok"] == false {
            return Err(anyhow!(
                "E: slack.rs:Slack::remove_reaction(): {}",
                json["error"]
            ));
        }

        Ok(())
    }

    async fn update(
        &mut self,
        ts: String,
        channel: &str,
        transport: String,
        username: String,
        avatar_url: Option<String>,
        message: Option<String>,
        _attachments: Option<Vec<crate::Attachment>>,
    ) -> anyhow::Result<()> {
        let mut headers = HeaderMap::new();
        let channel = match self.channel_map.get(channel) {
            Some(s) => s,
            None => return Err(anyhow!("Could not find id for channel {}", channel)),
        };
        let message = message.map(|s| self.insert_user_names(s));
        let icon_url = Slack::get_avatar_url(avatar_url);
        let username = format!("{} ({})", &username, transport);
        let body = serde_json::json!({
        "channel":channel,
        "ts":ts,
        "text":message,
        "username":username,
        "icon_url":icon_url})
        .to_string();

        headers.insert(header::CONTENT_TYPE, "application/json".parse()?);
        headers.insert(
            header::AUTHORIZATION,
            ("Bearer ".to_owned() + &self.bot_token).parse()?,
        );

        let response = self
            .http
            .request(Method::POST, self.api_url("chat.update"))
            .headers(headers)
            .body(body)
            .send()
            .await?;
        let json: Value = serde_json::from_str(response.text().await?.as_str())?;
        if json["ok"] == false {
            return Err(anyhow!("E: slack.rs:Slack::update(): {}", json["error"]));
        }

        Ok(())
    }

    fn insert_user_names(&self, message: String) -> String {
        lazy_static! {
            //static ref USERNAME_MATCH: Regex
            //= Regex::new(r#"(?=(?:^| )(\w.*)@)"#);
            // "[...]... disturbing" - Solra Bizna
            static ref USERNAME_MATCH: Regex
            = Regex::new(r#"@([A-Za-z0-9_ ]*)"#).unwrap();
        }

        USERNAME_MATCH
            .replace_all(&message, |caps: &Captures| {
                let mut username = &caps[1];
                let mut remainder = String::new();
                let mut run_loop = true;
                let mut first_run = true;

                while run_loop {
                    if !first_run {
                        username = match username.rsplit_once(' ') {
                            Some((left, right)) => {
                                remainder.insert_str(0, &format!(" {}", right));
                                left
                            }
                            None => {
                                run_loop = false;
                                username
                            }
                        };
                    } else {
                        first_run = false
                    }
                    if username.len() > 0 {
                        for (usern, user) in self.users.iter() {
                            if username == usern.as_str() {
                                if let Some(id) = &user.id {
                                    return format!("<@{}>{}", id, remainder);
                                }
                                break;
                            }
                        }
                    }
                }

                caps[0].to_string()
            })
            .to_string()
    }

    fn get_avatar_url(avatar_url: Option<String>) -> Option<String> {
        if let Some(mut avatar_url) = avatar_url {
            lazy_static! {
                static ref RE: Regex =
                    Regex::new(r#"^(http[s]?://(?:.*/)+.*\.)(webp)(\?.*)?$"#).unwrap();
            }

            if RE.is_match(&avatar_url) {
                avatar_url = RE
                    .replace_all(&avatar_url, |captures: &Captures| -> String {
                        if let Some(query) = captures.get(3) {
                            format!("{}png{}", &captures[1], query.as_str())
                        } else {
                            format!("{}png", &captures[1])
                        }
                    })
                    .to_string();
            }

            return Some(avatar_url);
        } else {
            return None;
        }
    }

    async fn get_user_display_name(&mut self, user: Option<String>) -> anyhow::Result<String> {
        let display_name = match user {
            Some(user) => {
                let mut headers = HeaderMap::new();

                headers.insert(
                    header::CONTENT_TYPE,
                    "application/x-www-form-urlencoded".parse()?,
                );
                headers.insert(
                    header::AUTHORIZATION,
                    ("Bearer ".to_owned() + &self.bot_token).parse()?,
                );

                let url = reqwest::Url::parse_with_params(
                    &self.api_url("users.profile.get"),
                    &[("user", user.as_str())],
                )?;

                let response = self
                    .http
                    .request(Method::GET, url)
                    .headers(headers)
                    .send()
                    .await?;
                let json: Value = serde_json::from_str(response.text().await?.as_str())?;
                if json["ok"] == false {
                    return Err(anyhow!("get_user_display_name() {:?}", json));
                }

                match json["profile"].get("display_name").unwrap().as_str() {
                    Some("") => json["profile"]
                        .get("real_name")
                        .unwrap()
                        .as_str()
                        .unwrap()
                        .to_string(),
                    Some(s) => s.to_string(),
                    None => json["profile"]
                        .get("real_name")
                        .unwrap()
                        .as_str()
                        .unwrap()
                        .to_string(),
                }
            }
            None => "".to_string(),
        };

        Ok(display_name.to_string())
    }

    async fn get_users_list(&mut self) -> anyhow::Result<()> {
        let mut paginate = true;
        let mut cursor = String::new();
        let mut headers = HeaderMap::new();

        headers.insert(
            header::CONTENT_TYPE,
            "application/x-www-form-urlencoded".parse()?,
        );
        headers.insert(
            header::AUTHORIZATION,
            ("Bearer ".to_owned() + &self.bot_token).parse()?,
        );

        while paginate {
            let mut query = vec![("limit", "100")];
            if !cursor.is_empty() {
                query.push(("cursor", cursor.as_str()));
            }

            let url = reqwest::Url::parse_with_params(&self.api_url("users.list"), &query)?;

            let users_list: UsersList = serde_json::from_str(
                self.http
                    .request(Method::GET, url)
                    .headers(headers.clone())
                    .send()
                    .await?
                    .text()
                    .await?
                    .as_str(),
            )?;

            if let Some(members) = users_list.members {
                for user in members {
                    if let Some(ref name) = user.name {
                        self.users.insert(name.to_string(), user);
                    } else if let Some(ref name) = user.real_name {
                        self.users.insert(name.to_string(), user);
                    }
                }
            }

            paginate = match users_list.response_metadata {
                Some(ResponseMetadata { next_cursor }) => {
                    if let Some(next_cursor) = next_cursor {
                        if next_cursor.is_empty() {
                            false
                        } else {
                            cursor = next_cursor;
                            true
                        }
                    } else {
                        false
                    }
                }
                None => false,
            }
        }

        Ok(())
    }

    async fn handle_response(&mut self, cid: usize, response: Response) -> anyhow::Result<()> {
        match response {
            Response::Disconnect {
                reason,
                debug_info: _,
            } => match reason.as_str() {
                "link_disabled" => Err(anyhow!("Socket Mode disabled")),
                "warning" | "refresh_requested" => {
                    let prev_stream = self.websocket.ws_stream.remove(&cid);
                    let prev_sink = self.websocket.ws_sink.take();
                    self.connect_websocket().await?;
                    if let (Some(stream), Some(sink)) = (prev_stream, prev_sink) {
                        if let Ok(mut prev_sock) = stream.reunite(sink) {
                            // Best effort: the old socket is being retired.
                            let _ = prev_sock.close(None).await;
                        }
                    }
                    Ok(())
                }
                _ => Ok(()),
            },
            Response::EventsApi {
                envelope_id,
                accepts_response_payload: _,
                retry_attempt,
                retry_reason: _,
                payload,
            } => {
                self.acknowledge(&envelope_id).await?;

                if retry_attempt > 0 {
                    let event_id = match &payload {
                        EventPayload::EventCallback { event_id, .. } => Some(event_id.clone()),
                        EventPayload::UrlVerification { .. } => None,
                    };

                    if let Some(event_id) = event_id {
                        if self.seen_event_ids.contains(&event_id) {
                            return Ok(());
                        }

                        if self.seen_event_ids.len() == 50 {
                            self.seen_event_ids.pop_front();
                        }

                        self.seen_event_ids.push_back(event_id);
                    }
                }

                self.handle_event_payload(payload).await
            }
            Response::Hello {
                num_connections: _,
                debug_info: _,
                connection_info: _,
            } => Ok(()),
            Response::SlashCommands {
                envelope_id,
                accepts_response_payload,
                payload,
            } => {
                self.acknowledge(&envelope_id).await?;
                self.handle_slash_command_payload(accepts_response_payload, payload)
                    .await
            }
            Response::Unhandled { error } => Err(anyhow!("Unhandled response type: {}", error)),
        }
    }

    async fn handle_event_payload(&mut self, payload: EventPayload) -> anyhow::Result<()> {
        match payload {
            EventPayload::EventCallback {
                token: _,
                team_id: _,
                api_app_id: _,
                event,
                event_id: _,
                event_time: _,
                authorizations: _,
                is_ext_shared_channel: _,
                event_context: _,
            } => self.handle_event(event, false).await,
            EventPayload::UrlVerification {
                token: _,
                challenge: _,
            } => return Err(anyhow!("UrlVerification is not handled.")),
        }
    }

    async fn handle_slash_command_payload(
        &mut self,
        accepts_response: bool,
        payload: SlashCommandPayload,
    ) -> anyhow::Result<()> {
        match payload.command.as_str() {
            "/names" => {
                if accepts_response {
                    let message = Message::Names {
                        sender: self.transport_id,
                        transport: TRANSPORT_NAME.to_string(),
                        username: payload.user_name,
                        message: Some("/names".to_string()),
                    };
                    let channel = &format!("#{}", payload.channel_name);
                    if let Some(sender) = self.channels.get(channel) {
                        if let Err(e) = sender.send(message) {
                            eprintln!("Couldn't send message: {:#}", e);
                        }
                    }
                }
            }
            default => eprintln!("Unhandled slash command: {}", default),
        }

        Ok(())
    }

    #[async_recursion]
    async fn handle_event(&mut self, event: Event, is_edit: bool) -> anyhow::Result<()> {
        match event {
            Event::Message(SlackMessage {
                subtype,
                hidden,
                message,
                bot_id: _,
                client_msg_id: _,
                text,
                files,
                upload: _,
                user,
                display_as_bot: _,
                ts,
                deleted_ts,
                team: _,
                attachments,
                blocks,
                channel,
                previous_message: prev_message,
                event_ts: _,
                thread_ts,
                channel_type: _,
                edited,
            }) => {
                let irc_flag = match edited {
                    Some(_) => false,
                    None => true,
                };
                let hidden = match hidden {
                    Some(b) => b,
                    None => false,
                };
                let channel = match channel {
                    Some(channel) => channel,
                    None => {
                        return Err(anyhow!(
                            "Message does not contain a \
                        channel."
                        ))
                    }
                };
                let (channel_name, channel_id) = self.resolve_channel_name_and_id(channel)?;

                let rich_text = if let Some(blocks) = blocks {
                    let mut rich_text = String::new();
                    for block in blocks.iter() {
                        match block {
                            Block::RichText {
                                block_id: _,
                                elements,
                            } => {
                                // rich_text concatenates all elements into
                                // a String.
                                for element in elements.iter() {
                                    rich_text
                                        .push_str(&self.convert_element_to_string(element).await?);
                                }
                            }
                            _ => continue,
                        }
                    }

                    Some(rich_text)
                } else {
                    match text {
                        Some(text) => Some(self.parse_usernames(&text).await?),
                        None => None,
                    }
                };

                match subtype {
                    Some(subtype) => match subtype.as_str() {
                        "bot_add" => return Ok(()),
                        "bot_message" => {
                            return self
                                .handle_bot_message(
                                    ts,
                                    thread_ts,
                                    &channel_name,
                                    &channel_id,
                                    rich_text,
                                    attachments,
                                    hidden,
                                    is_edit,
                                )
                                .await
                        }
                        "file_share" => {
                            return self
                                .handle_file_share(
                                    ts,
                                    thread_ts,
                                    &channel_name,
                                    &channel_id,
                                    user,
                                    rich_text,
                                    files,
                                    attachments,
                                    is_edit,
                                )
                                .await
                        }
                        "me_message" => {
                            return self
                                .handle_me_message(
                                    ts,
                                    &channel_name,
                                    user,
                                    rich_text,
                                    is_edit,
                                    irc_flag,
                                )
                                .await
                        }
                        "message_changed" => {
                            return self
                                .handle_message_changed(
                                    ts,
                                    thread_ts,
                                    &channel_name,
                                    message,
                                    prev_message,
                                    hidden,
                                )
                                .await
                        }
                        "message_deleted" => {
                            return self.handle_message_deleted(deleted_ts, &channel_name).await
                        }
                        _ => {
                            return self
                                .handle_message(
                                    ts,
                                    thread_ts,
                                    &channel_name,
                                    &channel_id,
                                    user,
                                    rich_text,
                                    attachments,
                                    is_edit,
                                    irc_flag,
                                )
                                .await
                        }
                    },
                    None => {
                        return self
                            .handle_message(
                                ts,
                                thread_ts,
                                &channel_name,
                                &channel_id,
                                user,
                                rich_text,
                                attachments,
                                is_edit,
                                irc_flag,
                            )
                            .await
                    }
                }
            }
            Event::PinAdded {
                channel_id: _,
                item,
                pin_count: _,
                pinned_info: _,
                event_ts: _,
                user: _,
            } => return self.handle_pin(item, false).await,
            Event::PinRemoved {
                channel_id: _,
                item,
                pin_count: _,
                pinned_info: _,
                has_pins: _,
                event_ts: _,
                user: _,
            } => return self.handle_pin(item, true).await,
            Event::ReactionAdded {
                event_ts: _,
                item,
                reaction,
                user,
                item_user: _,
            } => return self.handle_reaction(item, reaction, user, false).await,
            Event::ReactionRemoved {
                event_ts: _,
                item,
                reaction,
                user,
                item_user: _,
            } => return self.handle_reaction(item, reaction, user, true).await,
        }
    }

    fn resolve_channel_name_and_id(&self, channel_id: String) -> anyhow::Result<(String, String)> {
        let channel_name = match self.id_map.get(&channel_id) {
            Some(channel_name) => channel_name.to_owned(),
            None => {
                return Err(anyhow!(
                    "Channel name not found for channel id: {}",
                    channel_id
                ))
            }
        };

        Ok((channel_name, channel_id))
    }

    fn build_thread_excerpt(message: Option<&str>) -> Option<String> {
        let message = message?.trim();
        if message.is_empty() {
            return None;
        }

        let excerpt = message.chars().take(120).collect::<String>();
        if message.chars().count() > 120 {
            Some(format!("{}…", excerpt))
        } else {
            Some(excerpt)
        }
    }

    fn get_username_from_cache(&self, user_id: &str) -> Option<String> {
        self.users
            .values()
            .find(|user| user.id.as_deref() == Some(user_id))
            .and_then(|user| Slack::get_username(user).ok())
    }

    async fn fetch_thread_root_metadata(
        &mut self,
        channel_id: &str,
        thread_root_id: &str,
    ) -> anyhow::Result<SlackThreadMetadata> {
        let root_message = self
            .get_message(channel_id, &Timestamp(thread_root_id.to_string()))
            .await?;
        let root_user = root_message.user.clone();
        let root_text = root_message.text.clone();
        let root_author = match root_user {
            Some(user_id) => match self.get_username_from_cache(&user_id) {
                Some(name) => Some(name),
                None => {
                    let user = self.get_user_info(&user_id).await?;
                    Some(Slack::get_username(&user)?)
                }
            },
            None => None,
        };

        Ok(SlackThreadMetadata {
            root_author,
            root_excerpt: Slack::build_thread_excerpt(root_text.as_deref()),
        })
    }

    async fn build_slack_thread_ref(
        &mut self,
        thread_ts: Option<String>,
        channel_id: &str,
        message_ts: Option<&str>,
        local_author: Option<&str>,
        local_message: Option<&str>,
    ) -> anyhow::Result<Option<ThreadRef>> {
        let Some(thread_root_id) = thread_ts else {
            return Ok(None);
        };

        match self.select_id_from_messages(&thread_root_id).await {
            Some(_) => {}
            None => {
                self.insert_into_messages_table(&thread_root_id).await?;
            }
        }

        let metadata = if message_ts == Some(thread_root_id.as_str()) {
            SlackThreadMetadata {
                root_author: local_author.map(String::from),
                root_excerpt: Slack::build_thread_excerpt(local_message),
            }
        } else if let Some(metadata) = self.thread_metadata_cache.get(&thread_root_id) {
            metadata.clone()
        } else {
            self.fetch_thread_root_metadata(channel_id, &thread_root_id)
                .await?
        };

        self.thread_metadata_cache
            .insert(thread_root_id.clone(), metadata.clone());

        Ok(Some(ThreadRef {
            origin_transport: TRANSPORT_NAME.to_string(),
            reply_target_id: self
                .select_discordid_from_messages(thread_root_id.clone())
                .await?,
            thread_root_id: Some(thread_root_id),
            root_author: metadata.root_author,
            root_excerpt: metadata.root_excerpt,
            ..Default::default()
        }))
    }

    async fn handle_bot_message(
        &mut self,
        ts: Option<String>,
        thread_ts: Option<String>,
        channel_name: &str,
        channel_id: &str,
        message: Option<String>,
        attachments: Option<Vec<Attachment>>,
        _hidden: bool,
        is_edit: bool,
    ) -> anyhow::Result<()> {
        let _thread = self
            .build_slack_thread_ref(
                thread_ts,
                channel_id,
                ts.as_deref(),
                None,
                message.as_deref(),
            )
            .await?;
        let pipo_id = match ts {
            Some(ts) => match self.select_id_from_messages(&ts).await {
                Some(id) => id,
                None => self.insert_into_messages_table(&ts).await?,
            },
            None => return Err(anyhow!("Message has no timestamp.")),
        };
        let attachments = match attachments {
            Some(attachments) => Some(self.handle_attachments(attachments).await),
            None => None,
        };

        let message = Message::Bot {
            sender: self.transport_id,
            pipo_id,
            transport: TRANSPORT_NAME.to_string(),
            message: message,
            attachments,
            is_edit,
        };

        return self.send_message(channel_name, message).await;
    }

    async fn handle_file_share(
        &mut self,
        ts: Option<String>,
        thread_ts: Option<String>,
        channel_name: &str,
        channel_id: &str,
        user: Option<String>,
        message: Option<String>,
        files: Option<Vec<File>>,
        attachments: Option<Vec<Attachment>>,
        is_edit: bool,
    ) -> anyhow::Result<()> {
        let mut message = message;
        let mut file_urls = String::new();
        let mut is_first_line = true;

        if let Some(files) = files {
            for file in files {
                let file_url = file.permalink_public;

                if is_first_line {
                    file_urls.push_str(&format!("{}", file_url));
                    is_first_line = false;
                } else {
                    file_urls.push_str(&format!("\n{}", file_url));
                }
            }

            message = Some(match message {
                Some(s) => format!("{}\n{}", s, file_urls),
                None => file_urls,
            });
        }

        self.handle_message(
            ts,
            thread_ts,
            channel_name,
            channel_id,
            user,
            message,
            attachments,
            is_edit,
            false,
        )
        .await
    }

    fn get_username(user: &User) -> anyhow::Result<String> {
        Ok(user
            .profile
            .as_ref()
            .and_then(|p| p.display_name.as_ref().filter(|s| !s.is_empty()))
            .or_else(|| user.name.as_ref().filter(|s| !s.is_empty()))
            .or_else(|| user.real_name.as_ref().filter(|s| !s.is_empty()))
            .ok_or_else(|| anyhow!("Couldn't get a name for user."))?
            .to_string())
    }

    fn get_avatar_url_for_user(user: &User) -> anyhow::Result<Option<String>> {
        Ok(user
            .profile
            .as_ref()
            .and_then(|p| {
                if let Some(url) = &p.image_original {
                    Some(url)
                } else if let Some(url) = &p.image_1024 {
                    Some(url)
                } else if let Some(url) = &p.image_512 {
                    Some(url)
                } else if let Some(url) = &p.image_192 {
                    Some(url)
                } else if let Some(url) = &p.image_72 {
                    Some(url)
                } else if let Some(url) = &p.image_48 {
                    Some(url)
                } else if let Some(url) = &p.image_32 {
                    Some(url)
                } else if let Some(url) = &p.image_24 {
                    Some(url)
                } else {
                    None
                }
            })
            .cloned())
    }

    async fn handle_me_message(
        &mut self,
        ts: Option<String>,
        channel: &str,
        user: Option<String>,
        message: Option<String>,
        is_edit: bool,
        irc_flag: bool,
    ) -> anyhow::Result<()> {
        let pipo_id = match ts {
            Some(ts) => match self.select_id_from_messages(&ts).await {
                Some(id) => id,
                None => self.insert_into_messages_table(&ts).await?,
            },
            None => return Err(anyhow!("Message has no timestamp.")),
        };
        let user = self
            .get_user_info(&user.ok_or_else(|| anyhow!("No user ID in message."))?)
            .await?;
        let username = Slack::get_username(&user)?;
        let avatar_url = Slack::get_avatar_url_for_user(&user)?;
        let message = Message::Action {
            sender: self.transport_id,
            pipo_id,
            transport: TRANSPORT_NAME.to_string(),
            username,
            avatar_url,
            thread: None,
            message: message,
            attachments: None,
            is_edit,
            irc_flag,
        };

        return self.send_message(channel, message).await;
    }

    async fn handle_message_changed(
        &mut self,
        _ts: Option<String>,
        _thread_ts: Option<String>,
        channel: &str,
        message: Option<Box<Event>>,
        _previous_message: Option<Box<Event>>,
        hidden: bool,
    ) -> anyhow::Result<()> {
        if message.is_none() {
            return Err(anyhow!("No updated message present in event."));
        }

        let msg = *message.unwrap();
        let channel = match self.channel_map.get(channel) {
            Some(s) => s,
            None => return Err(anyhow!("Could not find id for channel {}", channel)),
        };

        let event = match msg {
            Event::Message(SlackMessage {
                subtype,
                hidden: _,
                message,
                bot_id,
                client_msg_id,
                text,
                files,
                upload,
                user,
                display_as_bot,
                ts,
                deleted_ts,
                team,
                attachments,
                blocks,
                channel: _,
                previous_message,
                event_ts,
                thread_ts,
                channel_type,
                edited,
            }) => Event::Message(SlackMessage {
                channel: Some(String::from(channel)),
                hidden: Some(hidden),
                subtype,
                message,
                bot_id,
                client_msg_id,
                text,
                files,
                upload,
                user,
                display_as_bot,
                ts,
                deleted_ts,
                team,
                attachments,
                blocks,
                previous_message,
                event_ts,
                thread_ts,
                channel_type,
                edited,
            }),
            _ => return Err(anyhow!("message not an Event::Message")),
        };

        self.handle_event(event, true).await
    }

    async fn handle_message_deleted(
        &mut self,
        ts: Option<String>,
        channel: &str,
    ) -> anyhow::Result<()> {
        let pipo_id = match ts {
            Some(ts) => match self.select_id_from_messages(&ts).await {
                Some(id) => id,
                None => self.insert_into_messages_table(&ts).await?,
            },
            None => return Err(anyhow!("Message has no timestamp.")),
        };

        let message = Message::Delete {
            sender: self.transport_id,
            pipo_id,
            transport: TRANSPORT_NAME.to_string(),
        };

        return self.send_message(channel, message).await;
    }

    async fn insert_into_messages_table(&self, ts: &str) -> anyhow::Result<i64> {
        let conn = self.pool.get().await.unwrap();
        let pipo_id = *self.pipo_id.lock().unwrap();
        let ts = String::from(ts);

        // TODO: ugly error handling needs fixing
        conn.interact(move |conn| -> anyhow::Result<usize> {
            Ok(conn.execute(
                "INSERT OR REPLACE INTO messages (id, slackid) 
                                 VALUES (?1, ?2)",
                params![pipo_id, Some(ts.clone())],
            )?)
        })
        .await
        .unwrap_or_else(|_| Err(anyhow!("Interact Error")))?;

        let ret = pipo_id;
        let mut pipo_id = self.pipo_id.lock().unwrap();
        *pipo_id += 1;
        if *pipo_id > 40000 {
            *pipo_id = 0
        }

        Ok(ret)
    }

    async fn update_messages(&self, pipo_id: i64, ts: String) -> anyhow::Result<()> {
        let conn = self.pool.get().await.unwrap();

        // TODO: ugly error handling needs fixing
        conn.interact(move |conn| -> anyhow::Result<usize> {
            Ok(conn.execute(
                "UPDATE messages SET slackid = ?2 
                                 WHERE id = ?1",
                params![pipo_id, Some(ts.clone())],
            )?)
        })
        .await
        .unwrap_or_else(|_| Err(anyhow!("Interact Error")))?;

        Ok(())
    }

    #[allow(dead_code)]
    fn debug_print_messages(conn: &rusqlite::Connection) -> anyhow::Result<()> {
        #[derive(Debug)]
        struct MessageId {
            id: i64,
            slack_id: Option<String>,
            discord_id: Option<i64>,
        }

        let mut stmt = conn.prepare("SELECT id, slackid, discordid FROM messages")?;
        let message_iter = stmt.query_map([], |row| {
            Ok(MessageId {
                id: row.get(0)?,
                slack_id: row.get(1)?,
                discord_id: row.get(2)?,
            })
        })?;

        for message in message_iter {
            println!("Found message {:?}", message.unwrap());
        }

        Ok(())
    }

    async fn select_id_from_messages(&self, ts: &str) -> Option<i64> {
        let conn = self.pool.get().await.unwrap();
        let old_ts = ts;
        let ts = String::from(old_ts);

        // TODO: ugly error handling needs fixing
        let ret = match conn
            .interact(move |conn| -> anyhow::Result<i64> {
                // Slack::debug_print_messages(&conn)?;

                Ok(conn.query_row(
                    "SELECT id FROM messages WHERE slackid = ?1",
                    params![ts],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap_or_else(|_| Err(anyhow!("Interact Error")))
        {
            Ok(id) => Some(id),
            Err(e) => {
                eprintln!("Error#: {}", e);
                None
            }
        };

        ret
    }

    async fn select_slackid_from_messages(&self, pipo_id: i64) -> anyhow::Result<Option<String>> {
        let conn = self.pool.get().await.unwrap();

        // TODO: ugly error handling needs fixing
        let ret = conn
            .interact(move |conn| -> anyhow::Result<Option<String>> {
                Ok(conn.query_row(
                    "SELECT slackid FROM messages WHERE id = ?1",
                    params![pipo_id],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap_or_else(|_| Err(anyhow!("Interact Error")))?;

        Ok(ret)
    }

    async fn get_slackid_from_discordid(&self, discord_id: u64) -> anyhow::Result<Option<String>> {
        let conn = self.pool.get().await.unwrap();

        // TODO: ugly error handling needs fixing
        let ret = conn
            .interact(move |conn| -> anyhow::Result<Option<String>> {
                Ok(conn.query_row(
                    "SELECT slackid FROM messages 
                               WHERE discordid = ?1",
                    params![discord_id],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap_or_else(|_| Err(anyhow!("Interact Error")))?;

        Ok(ret)
    }

    async fn select_discordid_from_messages(
        &self,
        slack_id: String,
    ) -> anyhow::Result<Option<u64>> {
        let conn = self.pool.get().await.unwrap();

        // TODO: ugly error handling needs fixing
        let ret = conn
            .interact(move |conn| -> anyhow::Result<Option<u64>> {
                Ok(conn.query_row(
                    "SELECT discordid FROM messages 
                               WHERE slackid = ?1",
                    params![slack_id],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap_or_else(|_| Err(anyhow!("Interact Error")))?;

        Ok(ret)
    }

    async fn handle_message(
        &mut self,
        ts: Option<String>,
        thread_ts: Option<String>,
        channel_name: &str,
        channel_id: &str,
        user: Option<String>,
        message: Option<String>,
        attachments: Option<Vec<Attachment>>,
        mut is_edit: bool,
        mut irc_flag: bool,
    ) -> anyhow::Result<()> {
        let has_message = message.is_some();
        let has_attachments = attachments.is_some();
        let ts = ts.ok_or_else(|| anyhow!("Message has no timestamp."))?;
        let pipo_id = match self.select_id_from_messages(&ts).await {
            Some(id) => id,
            None => {
                if is_edit {
                    is_edit = false;
                    irc_flag = false;
                }
                self.insert_into_messages_table(&ts).await?
            }
        };
        let user = self
            .get_user_info(&user.ok_or_else(|| anyhow!("No user ID in message."))?)
            .await?;
        let username = Slack::get_username(&user)?;
        let thread = self
            .build_slack_thread_ref(
                thread_ts,
                channel_id,
                Some(ts.as_str()),
                Some(username.as_str()),
                message.as_deref(),
            )
            .await?;
        let avatar_url = Slack::get_avatar_url_for_user(&user)?;
        let attachments = match attachments {
            Some(attachments) => Some(self.handle_attachments(attachments).await),
            None => None,
        };

        if has_message || has_attachments {
            self.thread_metadata_cache.insert(
                ts.clone(),
                SlackThreadMetadata {
                    root_author: Some(username.clone()),
                    root_excerpt: Slack::build_thread_excerpt(message.as_deref()),
                },
            );

            let message = Message::Text {
                pipo_id,
                sender: self.transport_id,
                transport: TRANSPORT_NAME.to_string(),
                username,
                avatar_url,
                thread,
                message: message,
                attachments,
                is_edit,
                irc_flag,
            };

            return self.send_message(channel_name, message).await;
        } else {
            return Err(anyhow!(
                "Message from {} on channel {} has no content",
                username,
                channel_name
            ));
        }
    }

    async fn handle_pin(&mut self, item: Box<Item>, remove: bool) -> anyhow::Result<()> {
        match *item {
            Item::Message {
                created: _,
                created_by: _,
                channel,
                message,
            } => match message {
                Event::Message(SlackMessage {
                    subtype: _,
                    hidden: _,
                    message: _,
                    bot_id: _,
                    client_msg_id: _,
                    text: _,
                    files: _,
                    upload: _,
                    user: _,
                    display_as_bot: _,
                    ts,
                    deleted_ts: _,
                    team: _,
                    attachments: _,
                    blocks: _,
                    channel: _,
                    previous_message: _,
                    event_ts: _,
                    thread_ts: _,
                    channel_type: _,
                    edited: _,
                }) => {
                    let channel = match self.id_map.get(&channel) {
                        Some(c) => c.to_string(),
                        None => {
                            return Err(anyhow!(
                                "Couldn't find channel \
                            name for channel_id: \
                            {}",
                                channel
                            ))
                        }
                    };
                    let pipo_id = match ts {
                        Some(ts) => match self.select_id_from_messages(&ts).await {
                            Some(id) => id,
                            None => {
                                return Err(anyhow!(
                                    "No pipo_id for \
                            timestamp."
                                ))
                            }
                        },
                        None => {
                            return Err(anyhow!(
                                "Pinned item has no \
                        timestamp."
                            ))
                        }
                    };

                    let message = Message::Pin {
                        sender: self.transport_id,
                        pipo_id,
                        remove,
                    };

                    return self.send_message(&channel, message).await;
                }
                _ => return Err(anyhow!("Unhandled pin item")),
            },
        }
    }

    async fn handle_reaction(
        &mut self,
        item: Box<Event>,
        reaction: String,
        user: Option<String>,
        remove: bool,
    ) -> anyhow::Result<()> {
        match *item {
            Event::Message(SlackMessage {
                subtype: _,
                hidden: _,
                message: _,
                bot_id: _,
                client_msg_id: _,
                text: _,
                files: _,
                upload: _,
                user: _,
                display_as_bot: _,
                ts,
                deleted_ts: _,
                team: _,
                attachments: _,
                blocks: _,
                channel,
                previous_message: _,
                event_ts: _,
                thread_ts: _,
                channel_type: _,
                edited: _,
            }) => {
                let channel = match channel {
                    Some(c) => match self.id_map.get(&c) {
                        Some(c) => c.to_string(),
                        None => {
                            return Err(anyhow!(
                                "Couldn't find channel \
                            name for channel_id: {}",
                                c
                            ))
                        }
                    },
                    None => return Err(anyhow!("Item has no channel")),
                };
                let pipo_id = match ts {
                    Some(ts) => match self.select_id_from_messages(&ts).await {
                        Some(id) => id,
                        None => return Err(anyhow!("No pipo_id for timestamp.")),
                    },
                    None => return Err(anyhow!("Reaction has no timestamp.")),
                };

                let message = Message::Reaction {
                    sender: self.transport_id,
                    pipo_id,
                    transport: TRANSPORT_NAME.to_string(),
                    emoji: reaction,
                    remove,
                    username: user,
                    avatar_url: None,
                    thread: None,
                };

                return self.send_message(&channel, message).await;
            }
            _ => return Err(anyhow!("Unhandled reaction item")),
        }
    }

    async fn handle_attachments(&mut self, attachments: Vec<Attachment>) -> Vec<crate::Attachment> {
        let mut ret = Vec::new();
        let mut id = 0;

        for attachment in attachments {
            let pipo_id = match attachment.ts {
                Some(ts) => self.select_id_from_messages(&ts.0).await,
                None => None,
            };

            ret.push(crate::Attachment {
                id,
                pipo_id,
                service_name: attachment.service_name.clone(),
                service_url: attachment.service_url.clone(),
                author_name: attachment.author_name.clone(),
                author_subname: attachment.author_subname.clone(),
                author_link: attachment.author_link.clone(),
                author_icon: attachment.author_icon.clone(),
                from_url: attachment.from_url.clone(),
                original_url: attachment.image_url.clone(),
                footer: attachment.footer.clone(),
                footer_icon: attachment.footer_icon.clone(),
                text: attachment.text.clone(),
                image_url: attachment.image_url.clone(),
                image_bytes: attachment.image_bytes.clone(),
                image_height: attachment.image_height.clone(),
                image_width: attachment.image_width.clone(),
                fallback: attachment.fallback.clone(),
                ..Default::default()
            });

            id += 1;
        }

        ret
    }

    async fn prepare_attachments_for_slack(
        &self,
        channel: &str,
        attachments: Vec<crate::Attachment>,
    ) -> Vec<Attachment> {
        let mut ret = Vec::new();
        let channel_id = self
            .channel_map
            .get(channel)
            .map(String::as_str)
            .unwrap_or(channel);

        for attachment in attachments {
            let ts = match attachment.pipo_id {
                Some(id) => match self.select_slackid_from_messages(id).await {
                    Ok(ts) => ts.map(|s| Timestamp(s)),
                    Err(_) => None,
                },
                None => None,
            };

            // Only fields we get from this are:
            // (*) client_msg_id
            // (*) text
            // (*) user (id)
            // (*) ts
            // (*) team
            // (*) attachments
            // (*) blocks
            // (*) maybe subtype?
            let message = match ts {
                Some(ref ts) => self.get_message(channel_id, ts).await.ok(),
                None => None,
            };

            if let Some(message) = message {
                let mut author_name = None;
                let mut author_icon = None;
                let footer = self.id_map.get(channel).map(|s| format!("Posted in {}", s));
                let _timestamp = ts.as_ref().unwrap().0.replace(".", "");
                let author_link = match message.user {
                    Some(ref u) => Some(format!("{}", u)),
                    None => None,
                };
                let user = match message.user {
                    Some(ref u) => self.get_user_info(&u).await.ok(),
                    None => None,
                };

                if let Some(user) = user {
                    if let Some(profile) = user.profile {
                        author_name = match profile.display_name {
                            Some(s) => match s.len() {
                                0 => user.name,
                                _ => Some(s),
                            },
                            None => user.name,
                        };
                        author_icon = profile.image_48;
                    }
                }

                if author_name.is_none() {
                    author_name = attachment.author_name;
                }
                if author_icon.is_none() {
                    author_icon = Slack::get_avatar_url(attachment.author_icon);
                }

                ret.push(Attachment {
                    mrkdwn_in: Some(vec![format!("text")]),
                    color: Some(String::from("#D0D0D0")),
                    author_name,
                    author_link,
                    author_icon,
                    text: message.text,
                    footer,
                    ts,
                    ..Default::default()
                });
            } else {
                ret.push(Attachment {
                    id: Some(attachment.id),
                    ts,
                    service_name: attachment.service_name.clone(),
                    service_url: attachment.service_url.clone(),
                    author_name: attachment.author_name.clone(),
                    author_subname: attachment.author_subname.clone(),
                    author_link: attachment.author_link.clone(),
                    author_icon: attachment.author_icon.clone(),
                    from_url: attachment.from_url.clone(),
                    footer: attachment.footer.clone(),
                    footer_icon: attachment.footer_icon.clone(),
                    text: attachment.text.clone(),
                    image_url: attachment.image_url.clone(),
                    image_bytes: attachment.image_bytes.clone(),
                    image_height: attachment.image_height.clone(),
                    image_width: attachment.image_width.clone(),
                    fallback: attachment.fallback.clone(),
                    ..Default::default()
                });
            }
        }

        ret
    }

    async fn send_message(&mut self, channel: &str, message: Message) -> anyhow::Result<()> {
        match self.channels.get(channel) {
            Some(bus) => {
                if let Err(e) = bus.send(message) {
                    return Err(anyhow!(
                        "Couldn't send message to channel {}: \
                    {:#}",
                        channel,
                        e
                    ));
                }
            }
            None => return Err(anyhow!("No bus for channel {}", channel)),
        }

        Ok(())
    }

    #[allow(dead_code)]
    async fn make_file_public(&self, file_id: &str) -> anyhow::Result<()> {
        let mut headers = HeaderMap::new();

        headers.insert(header::CONTENT_TYPE, "application/json".parse()?);
        headers.insert(
            header::AUTHORIZATION,
            ("Bearer ".to_owned() + &self.bot_token).parse()?,
        );

        let body = serde_json::json!({"file":file_id}).to_string();

        let response = self
            .http
            .request(Method::POST, self.api_url("files.sharedPublicURL"))
            .headers(headers)
            .body(body)
            .send()
            .await?;
        let json: Value = serde_json::from_str(response.text().await?.as_str())?;
        if json["ok"] == false {
            return Err(anyhow!("get_user_display_name() {:?}", json));
        }

        Ok(())
    }

    #[async_recursion]
    async fn convert_element_to_string(&mut self, element: &Element) -> anyhow::Result<String> {
        match element {
            Element::Channel { channel_id } => {
                let channel = match self.id_map.get(channel_id) {
                    Some(s) => s,
                    None => "Unknown",
                };

                Ok(format!("#{}", channel))
            }
            Element::Emoji { name } => Ok(format!(":{}:", name)),
            Element::Link { url } => Ok(url.clone()),
            Element::RichTextList {
                elements,
                style,
                indent,
                border: _,
            } => {
                let mut ret = String::new();
                let mut indents = String::new();
                let mut list_count: u32 = 0;

                for _ in 0..*indent {
                    indents.push_str("\t");
                }

                for element in elements.iter() {
                    let list_char = if style == "ordered" {
                        list_count += 1;

                        format!("{}.", list_count)
                    } else {
                        "*".to_string()
                    };

                    ret.push_str(&format!(
                        "{}{} {}\n",
                        indents,
                        list_char,
                        &self.convert_element_to_string(element).await?
                    ));
                }

                Ok(ret)
            }
            Element::RichTextPreformatted { elements } => {
                let mut ret = String::new();

                for element in elements.iter() {
                    ret.push_str(&format!(
                        "```{}```",
                        &self.convert_element_to_string(element).await?
                    ));
                }

                Ok(ret)
            }
            Element::RichTextQuote { elements } => {
                let mut ret = String::new();

                ret.push_str(">>> ");

                for element in elements.iter() {
                    ret.push_str(&format!(
                        "{}",
                        &self.convert_element_to_string(element).await?
                    ));
                }

                Ok(ret)
            }
            Element::RichTextSection { elements } => {
                let mut ret = String::new();

                for element in elements.iter() {
                    ret.push_str(&self.convert_element_to_string(element).await?);
                }

                Ok(ret)
            }
            Element::Text { text, style } => {
                if let Some(style) = style {
                    let mut markdown = String::new();
                    let bold = style.bold.unwrap_or_else(|| false);
                    let code = style.code.unwrap_or_else(|| false);
                    let italic = style.italic.unwrap_or_else(|| false);
                    let strike = style.strike.unwrap_or_else(|| false);

                    if strike {
                        markdown.push_str("~~");
                    } else {
                        if bold {
                            markdown.push_str("**");
                        }
                        if italic {
                            markdown.push('*');
                        }
                        if code {
                            markdown.push('`');
                        }
                    }

                    let mut head = String::new();
                    let mut tail = String::new();

                    let mut text = text.chars().rev().collect::<String>();

                    while let Some(c) = text.pop() {
                        if c == ' ' {
                            head.push(c)
                        } else {
                            text.push(c);
                            break;
                        }
                    }

                    let mut text = text.chars().rev().collect::<String>();

                    while let Some(c) = text.pop() {
                        if c == ' ' {
                            tail.push(c)
                        } else {
                            text.push(c);
                            break;
                        }
                    }

                    Ok(format!(
                        "{}{}{}{}{}",
                        head,
                        markdown,
                        &text,
                        markdown.chars().rev().collect::<String>(),
                        tail
                    ))
                } else {
                    Ok(text.clone())
                }
            }
            Element::User { user_id } => Ok(format!(
                "@{}",
                self.get_user_display_name(Some(user_id.clone())).await?
            )),
            _ => Err(anyhow!("Unhandled Element")),
        }
    }

    async fn parse_usernames(&mut self, text: &str) -> anyhow::Result<String> {
        lazy_static! {
            static ref RE: Regex = Regex::new("<(@[A-Z0-9]+)\\|*([^>]*)>").unwrap();
        }

        let mut name_map = HashMap::new();

        for captures in RE.captures_iter(text) {
            let user = captures.get(1).unwrap().as_str();
            if let Some(name) = captures.get(2) {
                name_map.insert(user, name.as_str().to_string());
            } else {
                let name = self.get_user_display_name(Some(user.to_string())).await?;
                name_map.insert(user, name);
            }
        }

        Ok(RE
            .replace_all(&text, |captures: &Captures| -> String {
                format!(
                    "@{}",
                    name_map.get(captures.get(1).unwrap().as_str()).unwrap()
                )
            })
            .to_string())
    }

    async fn get_message(&self, channel: &str, ts: &Timestamp) -> anyhow::Result<SlackMessage> {
        let mut headers = HeaderMap::new();
        let _form = Form::new()
            .text("channel", channel.to_string())
            .text("latest", ts.0.clone())
            .text("limit", "1");

        headers.insert(
            header::CONTENT_TYPE,
            "application/x-www-form-urlencoded".parse()?,
        );
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {}", self.bot_token).parse()?,
        );

        let url = reqwest::Url::parse_with_params(
            &self.api_url("conversations.history"),
            &[
                ("channel", channel),
                ("inclusive", "true"),
                ("latest", ts.0.as_str()),
                ("limit", "1"),
            ],
        )?;

        let response = self
            .http
            .request(Method::GET, url)
            .headers(headers)
            .send()
            .await?;

        let json: Value = serde_json::from_str(response.text().await?.as_str())?;

        if json["ok"] == false {
            return Err(anyhow!("get_message() {:?}", json));
        }

        if let Some(messages) = json["messages"].as_array() {
            let message: SlackMessage = serde_json::from_value(messages[0].clone())?;

            return Ok(message);
        }

        return Err(anyhow!(
            "No message found with timestamp {} in channel {}",
            ts.0,
            channel
        ));
    }

    async fn get_user_info(&self, user: &str) -> anyhow::Result<User> {
        if let Some(cached_user) = self
            .users
            .values()
            .find(|cached_user| cached_user.id.as_deref() == Some(user))
        {
            return Ok(User {
                id: cached_user.id.clone(),
                team_id: cached_user.team_id.clone(),
                name: cached_user.name.clone(),
                deleted: cached_user.deleted,
                color: cached_user.color.clone(),
                real_name: cached_user.real_name.clone(),
                tz: cached_user.tz.clone(),
                tz_label: cached_user.tz_label.clone(),
                tz_offset: cached_user.tz_offset,
                profile: cached_user.profile.as_ref().map(|profile| Profile {
                    title: profile.title.clone(),
                    phone: profile.phone.clone(),
                    skype: profile.skype.clone(),
                    real_name: profile.real_name.clone(),
                    real_name_normalized: profile.real_name_normalized.clone(),
                    display_name: profile.display_name.clone(),
                    display_name_normalized: profile.display_name_normalized.clone(),
                    status_text: profile.status_text.clone(),
                    status_emoji: profile.status_emoji.clone(),
                    status_expiration: profile.status_expiration,
                    avatar_hash: profile.avatar_hash.clone(),
                    first_name: profile.first_name.clone(),
                    last_name: profile.last_name.clone(),
                    email: profile.email.clone(),
                    image_original: profile.image_original.clone(),
                    image_24: profile.image_24.clone(),
                    image_32: profile.image_32.clone(),
                    image_48: profile.image_48.clone(),
                    image_72: profile.image_72.clone(),
                    image_192: profile.image_192.clone(),
                    image_512: profile.image_512.clone(),
                    image_1024: profile.image_1024.clone(),
                    team: profile.team.clone(),
                }),
                is_admin: cached_user.is_admin,
                is_owner: cached_user.is_owner,
                is_primary_owner: cached_user.is_primary_owner,
                is_restricted: cached_user.is_restricted,
                is_ultra_restricted: cached_user.is_ultra_restricted,
                is_bot: cached_user.is_bot,
                is_stranger: cached_user.is_stranger,
                updated: cached_user.updated,
                is_app_user: cached_user.is_app_user,
                is_invited_user: cached_user.is_invited_user,
                has_2fa: cached_user.has_2fa,
                local: cached_user.local.clone(),
            });
        }

        let mut headers = HeaderMap::new();

        headers.insert(
            header::CONTENT_TYPE,
            "application/x-www-form-urlencoded".parse()?,
        );
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {}", self.bot_token).parse()?,
        );

        let url =
            reqwest::Url::parse_with_params(&self.api_url("users.info"), &[("user", user)])?;

        let response = self
            .http
            .request(Method::GET, url)
            .headers(headers)
            .send()
            .await?;

        let json: Value = serde_json::from_str(response.text().await?.as_str())?;

        if json["ok"] == false {
            return Err(anyhow!("get_message() {:?}", json));
        }

        let user: User = serde_json::from_value(json["user"].clone())?;

        return Ok(user);
    }

    fn parse_special_chars(text: &str) -> String {
        let mut text_chars = text.chars();
        let mut text = String::new();
        while let Some(c) = text_chars.next() {
            match c {
                '<' => {
                    let mut is_url = true;
                    let mut substring = String::new();
                    while let Some(c) = text_chars.next() {
                        match c {
                            '>' => {
                                if is_url {
                                    substring.push('>')
                                }
                                break;
                            }
                            '|' => {
                                is_url = false;
                                substring.clear();
                            }
                            c => substring.push(c),
                        }
                    }
                    if is_url {
                        text.push('<')
                    }
                    text.push_str(&substring);
                }
                '&' => match text_chars.next() {
                    Some('a') => {
                        while let Some(c) = text_chars.next() {
                            if c == ';' {
                                break;
                            }
                        }
                        text.push('&');
                    }
                    Some('l') => {
                        while let Some(c) = text_chars.next() {
                            if c == ';' {
                                break;
                            }
                        }
                        text.push('<');
                    }
                    Some('g') => {
                        while let Some(c) = text_chars.next() {
                            if c == ';' {
                                break;
                            }
                        }
                        text.push('>');
                    }
                    Some(_) => unreachable!(),
                    None => break,
                },
                c => text.push(c),
            }
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deadpool_sqlite::{Config, Runtime};
    use serde_json::json;
    use std::{
        path::PathBuf,
        sync::Arc,
        time::{SystemTime, UNIX_EPOCH},
    };

    async fn setup_slack_test_harness() -> (Slack, broadcast::Receiver<Message>) {
        let mut db_path = PathBuf::from(std::env::temp_dir());
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        db_path.push(format!("pipo-slack-test-{}.sqlite3", ts));

        let pool = Config::new(db_path.to_str().unwrap())
            .create_pool(Runtime::Tokio1)
            .unwrap();

        pool.get()
            .await
            .unwrap()
            .interact(|conn| -> anyhow::Result<()> {
                conn.execute_batch(
                    "CREATE TABLE messages (
                        id        INTEGER PRIMARY KEY,
                        slackid   TEXT,
                        discordid INTEGER,
                        modtime   TEXT
                     );",
                )?;
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();

        let (tx, rx) = broadcast::channel(32);
        let mut bus_map = HashMap::new();
        bus_map.insert("main".to_string(), tx);

        let mut channel_mapping = HashMap::new();
        channel_mapping.insert(
            Arc::new("#general".to_string()),
            Arc::new("main".to_string()),
        );

        let mut slack = Slack::new(
            1,
            &bus_map,
            Arc::new(Mutex::new(1)),
            pool,
            "test-token".to_string(),
            "test-bot-token".to_string(),
            &channel_mapping,
        )
        .await
        .unwrap();

        slack
            .id_map
            .insert("C123".to_string(), "#general".to_string());
        slack
            .channel_map
            .insert("#general".to_string(), "C123".to_string());
        slack.users.insert(
            "Test User".to_string(),
            serde_json::from_value(json!({
                "id": "U123",
                "name": "test-user",
                "profile": {
                    "display_name": "Test User"
                }
            }))
            .unwrap(),
        );

        (slack, rx)
    }

    fn drain_messages(rx: &mut broadcast::Receiver<Message>) -> Vec<Message> {
        let mut out = Vec::new();
        while let Ok(message) = rx.try_recv() {
            out.push(message);
        }
        out
    }

    fn text_event(ts: &str, text: &str, attachments: Option<Vec<Attachment>>) -> Event {
        serde_json::from_value(json!({
            "type": "message",
            "channel": "C123",
            "user": "U123",
            "text": text,
            "ts": ts,
            "attachments": attachments
        }))
        .unwrap()
    }

    fn message_changed_event(
        ts: &str,
        text: &str,
        attachments: Option<Vec<Attachment>>,
        edited: Option<Value>,
    ) -> Event {
        serde_json::from_value(json!({
            "type": "message",
            "subtype": "message_changed",
            "channel": "C123",
            "hidden": true,
            "message": {
                "type": "message",
                "channel": "C123",
                "user": "U123",
                "text": text,
                "ts": ts,
                "attachments": attachments,
                "edited": edited
            },
            "previous_message": {
                "type": "message",
                "channel": "C123",
                "user": "U123",
                "text": text,
                "ts": ts
            },
            "ts": ts
        }))
        .unwrap()
    }

    fn irc_projection_text_and_preview_counts(messages: &[Message]) -> (usize, usize) {
        let mut text_count = 0;
        let mut preview_count = 0;

        for message in messages {
            if let Message::Text {
                message,
                attachments,
                is_edit,
                irc_flag,
                ..
            } = message
            {
                let effective_text = if *irc_flag && *is_edit {
                    None
                } else {
                    message.as_ref()
                };
                if effective_text.is_some() {
                    text_count += 1;
                }

                if let Some(attachments) = attachments {
                    preview_count += attachments
                        .iter()
                        .filter(|attachment| attachment.text.is_some())
                        .count();
                }
            }
        }

        (text_count, preview_count)
    }

    #[tokio::test]
    async fn unfurl_after_original_emits_no_duplicate_irc_text() {
        let (mut slack, mut rx) = setup_slack_test_harness().await;
        let preview = Attachment {
            text: Some("Preview content".to_string()),
            is_msg_unfurl: Some(true),
            ..Default::default()
        };

        slack
            .handle_event(
                text_event("1700000000.000001", "Original text", None),
                false,
            )
            .await
            .unwrap();
        slack
            .handle_event(
                message_changed_event(
                    "1700000000.000001",
                    "Original text",
                    Some(vec![preview]),
                    None,
                ),
                false,
            )
            .await
            .unwrap();

        let messages = drain_messages(&mut rx);
        assert_eq!(messages.len(), 2);

        let (text_count, preview_count) = irc_projection_text_and_preview_counts(&messages);
        assert_eq!(text_count, 1);
        assert_eq!(preview_count, 1);

        assert!(matches!(
            &messages[0],
            Message::Text { is_edit: false, irc_flag: true, message, attachments: None, .. }
                if message.as_deref() == Some("Original text")
        ));
        assert!(matches!(
            &messages[1],
            Message::Text { is_edit: true, irc_flag: true, message, attachments: Some(_), .. }
                if message.as_deref() == Some("Original text")
        ));
    }

    #[tokio::test]
    async fn unfurl_before_original_still_yields_single_irc_text_and_preview() {
        let (mut slack, mut rx) = setup_slack_test_harness().await;
        let preview = Attachment {
            text: Some("Preview content".to_string()),
            is_msg_unfurl: Some(true),
            ..Default::default()
        };

        slack
            .handle_event(
                message_changed_event(
                    "1700000000.000002",
                    "Original text",
                    Some(vec![preview]),
                    None,
                ),
                false,
            )
            .await
            .unwrap();
        slack
            .handle_event(
                text_event("1700000000.000002", "Original text", None),
                false,
            )
            .await
            .unwrap();

        let messages = drain_messages(&mut rx);
        assert_eq!(messages.len(), 2);

        let (text_count, preview_count) = irc_projection_text_and_preview_counts(&messages);
        assert_eq!(text_count, 1);
        assert_eq!(preview_count, 1);
    }

    #[tokio::test]
    async fn unfurl_only_emits_preview_without_duplicate_irc_text() {
        let (mut slack, mut rx) = setup_slack_test_harness().await;
        let preview = Attachment {
            text: Some("Preview content".to_string()),
            is_msg_unfurl: Some(true),
            ..Default::default()
        };

        slack
            .handle_event(
                message_changed_event(
                    "1700000000.000003",
                    "Original text",
                    Some(vec![preview]),
                    None,
                ),
                false,
            )
            .await
            .unwrap();

        let messages = drain_messages(&mut rx);
        assert_eq!(messages.len(), 1);
        let (text_count, preview_count) = irc_projection_text_and_preview_counts(&messages);
        assert_eq!(text_count, 0);
        assert_eq!(preview_count, 1);

        assert!(matches!(
            &messages[0],
            Message::Text {
                is_edit: true,
                irc_flag: true,
                attachments: Some(_),
                ..
            }
        ));
    }

    #[tokio::test]
    async fn genuine_edit_after_original_keeps_edited_text_for_irc() {
        let (mut slack, mut rx) = setup_slack_test_harness().await;

        slack
            .handle_event(
                text_event("1700000000.000004", "Original text", None),
                false,
            )
            .await
            .unwrap();
        slack
            .handle_event(
                message_changed_event(
                    "1700000000.000004",
                    "Edited text",
                    None,
                    Some(json!({"user": "U123", "ts": "1700000001.000001"})),
                ),
                false,
            )
            .await
            .unwrap();

        let messages = drain_messages(&mut rx);
        assert_eq!(messages.len(), 2);

        let (text_count, preview_count) = irc_projection_text_and_preview_counts(&messages);
        assert_eq!(text_count, 2);
        assert_eq!(preview_count, 0);

        assert!(matches!(
            &messages[1],
            Message::Text { is_edit: true, irc_flag: false, message, .. }
                if message.as_deref() == Some("Edited text")
        ));
    }
}
