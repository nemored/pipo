use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use deadpool_sqlite::Pool;
use irc::{
    client::prelude::{Client, Command, Config, Prefix},
    proto::{caps::Capability, command::CapSubCommand, message::Tag, Message as IrcMessage},
};
use lazy_static::lazy_static;
use regex::Regex;
use rusqlite::params;
use serde::Deserialize;
use tokio::sync::broadcast;
use tokio_stream::{wrappers::BroadcastStream, StreamMap};

use crate::{Attachment, Message, ThreadRef};
use anyhow::anyhow;

const TRANSPORT_NAME: &'static str = "IRC";
const DEFAULT_THREAD_EXCERPT_LEN: usize = 120;
const REPLY_TOKEN_TTL: Duration = Duration::from_secs(60 * 60 * 6);
const THREAD_LIST_LIMIT: usize = 8;

#[derive(Clone, Debug)]
struct ReplyTokenEntry {
    thread_ref: ThreadRef,
    nickname: Option<String>,
    created_at: Instant,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ThreadPresentationMode {
    #[default]
    Auto,
    Ircv3Only,
    PlaintextOnly,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ThreadFallbackStyle {
    #[default]
    Compact,
    Verbose,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ThreadContextRepeat {
    #[default]
    FirstSeen,
    Always,
    Never,
}

#[derive(Debug)]
struct ThreadPresentation {
    reply_target: Option<String>,
    plaintext_prefix: Option<String>,
    mode_used: &'static str,
}

/// Thread bookkeeping users can see (the reply tokens they have been shown).
/// Clones share the same data, so it can be handed to each new instance.
#[derive(Clone, Default)]
pub(crate) struct ThreadState {
    seen_thread_tokens: Arc<Mutex<HashMap<String, HashSet<String>>>>,
    reply_tokens: Arc<Mutex<HashMap<(String, String), ReplyTokenEntry>>>,
}

pub(crate) struct IRC {
    transport_id: usize,
    config: Config,
    img_root: String,
    channels: HashMap<String, broadcast::Sender<Message>>,
    pool: Pool,
    pipo_id: Arc<Mutex<i64>>,
    capabilities: IrcCapabilityState,
    thread_presentation_mode: ThreadPresentationMode,
    thread_fallback_style: ThreadFallbackStyle,
    thread_context_repeat: ThreadContextRepeat,
    thread_excerpt_len: usize,
    show_thread_root_marker: bool,
    seen_thread_tokens: Arc<Mutex<HashMap<String, HashSet<String>>>>,
    reply_tokens: Arc<Mutex<HashMap<(String, String), ReplyTokenEntry>>>,
}

#[derive(Clone, Debug, Default)]
struct IrcCapabilityState {
    supports_message_tags: bool,
    supports_reply_tags: bool,
}

impl IRC {
    pub async fn new(
        bus_map: &HashMap<String, broadcast::Sender<Message>>,
        pipo_id: Arc<Mutex<i64>>,
        pool: Pool,
        nickname: String,
        server: String,
        use_tls: bool,
        img_root: &str,
        channel_mapping: &HashMap<Arc<String>, Arc<String>>,
        thread_presentation_mode: ThreadPresentationMode,
        thread_fallback_style: ThreadFallbackStyle,
        thread_context_repeat: ThreadContextRepeat,
        thread_excerpt_len: usize,
        show_thread_root_marker: bool,
        transport_id: usize,
    ) -> anyhow::Result<IRC> {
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
        // Can this be done without an if/else?
        let config = if let Some((server_addr, server_port)) = server.rsplit_once(':') {
            Config {
                nickname: Some(nickname.clone()).to_owned(),
                server: Some(server_addr.to_string()).to_owned(),
                port: Some(server_port.parse()?).to_owned(),
                use_tls: Some(use_tls).to_owned(),
                ..Config::default()
            }
        } else {
            Config {
                nickname: Some(nickname.clone()).to_owned(),
                server: Some(server.clone()).to_owned(),
                use_tls: Some(use_tls).to_owned(),
                ..Config::default()
            }
        };

        Ok(IRC {
            config,
            img_root: img_root.to_string(),
            channels,
            transport_id,
            pool,
            pipo_id,
            capabilities: IrcCapabilityState::default(),
            thread_presentation_mode,
            thread_fallback_style,
            thread_context_repeat,
            thread_excerpt_len: if thread_excerpt_len == 0 {
                DEFAULT_THREAD_EXCERPT_LEN
            } else {
                thread_excerpt_len
            },
            show_thread_root_marker,
            seen_thread_tokens: Arc::new(Mutex::new(HashMap::new())),
            reply_tokens: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub(crate) fn with_thread_state(mut self, state: ThreadState) -> Self {
        self.seen_thread_tokens = state.seen_thread_tokens;
        self.reply_tokens = state.reply_tokens;
        self
    }

    /// Connect and relay until the connection fails. Reconnecting is left to
    /// the supervisor, so this only ever returns an error.
    pub async fn connect(&mut self) -> anyhow::Result<()> {
        let (client, mut irc_stream, mut input_buses) = self.connect_irc().await?;

        loop {
                // stupid sexy infinite loop
                tokio::select! {
                Some((channel, message))
                    = tokio_stream::StreamExt::next(&mut input_buses) => {
                    let Some(message) = crate::trace_recv(TRANSPORT_NAME, self.transport_id, &channel, message) else {
                        continue;
                    };
                    match message {
                        Message::Action {
                        sender,
                        pipo_id,
                        transport,
                        username,
                        avatar_url: _,
                        thread,
                        message,
                        attachments,
                        is_edit,
                        irc_flag,
                        } => {
                        if sender != self.transport_id {
                            self.handle_action_message(&client,
                                           &channel,
                                           pipo_id,
                                           transport,
                                           username,
                                           thread,
                                           message,
                                           attachments,
                                           is_edit,
                                           irc_flag).await;
                        }
                        },
                        Message::Bot {
                        sender,
                        pipo_id,
                        transport,
                        message,
                        attachments,
                        is_edit,
                        } => {
                        if sender != self.transport_id {
                            if !is_edit {
                                crate::trace::event(
                                    "outcome",
                                    TRANSPORT_NAME,
                                    Some(pipo_id),
                                    crate::trace::DROPPED,
                                    "Message::Bot text is not relayed by IRC (only attachments on edits)",
                                );
                            }
                            self.handle_bot_message(&client,
                                        &channel,
                                        transport,
                                        message,
                                        attachments,
                                        is_edit);
                        }
                        },
                        Message::Delete {
                        sender: _,
                        pipo_id: _,
                        transport: _,
                        } => {
                        continue
                        },
                        Message::Names {
                        sender,
                        transport: _,
                        username,
                        message,
                        } => {
                        if sender != self.transport_id {
                            self.handle_names_message(&client,
                                          &channel,
                                          username,
                                          message);
                        }
                        },
                        Message::Pin {
                        sender: _,
                        pipo_id: _,
                        remove: _,
                        } => {
                        continue
                        },
                        Message::Reaction {
                        sender: _,
                        pipo_id: _,
                        transport: _,
                        emoji: _,
                        remove: _,
                        username: _,
                        avatar_url: _,
                        thread: _,
                        } => {
                        continue
                        },
                        Message::Text {
                        sender,
                        pipo_id,
                        transport,
                        username,
                        avatar_url: _,
                        thread,
                        message,
                        attachments,
                        is_edit,
                        irc_flag,
                        } => {
                        if sender != self.transport_id {
                            self.handle_text_message(&client,
                                         &channel,
                                         pipo_id,
                                         transport,
                                         username,
                                         thread,
                                         message,
                                         attachments,
                                         is_edit,
                                         irc_flag).await;
                        }
                        },
                    }
                    }
                message
                    = tokio_stream::StreamExt::next(&mut irc_stream) => {
                    let message = match message {
                        Some(Ok(message)) => message,
                        Some(Err(e)) => {
                            return Err(anyhow::Error::new(e).context("IRC connection error"))
                        }
                        None => return Err(anyhow!("IRC server closed the connection")),
                    };
                    let nickname = match message.prefix {
                        Some(Prefix::Nickname(ref nickname, _, _)) => nickname.to_string(),
                        Some(Prefix::ServerName(ref servername)) => servername.to_string(),
                        None => "".to_string(),
                    };
                    self.update_capabilities_from_message(&message);

                    let irc_message_id = IRC::parse_message_id_tag(&message);

                    if let Command::PRIVMSG(channel, message)
                        = message.command {
                        if let Err(e) = self.handle_priv_msg(&client,
                                             nickname,
                                             channel,
                                             message,
                                             irc_message_id)
                            .await {
                            eprintln!("Error handling PRIVMSG: {}",
                                  e);
                            }
                        }
                    else if let Command::NOTICE(channel, message)
                        = message.command {
                        if let Err(e) = self.handle_notice(nickname,
                                           channel,
                                           message,
                                           irc_message_id)
                            .await {
                            eprintln!("Error handling NOTICE: {}",
                                  e);
                            }
                        }
                    }
                }
        }
    }

    async fn handle_action_message(
        &self,
        client: &Client,
        channel: &str,
        pipo_id: i64,
        transport: String,
        username: String,
        thread: Option<crate::ThreadRef>,
        message: Option<String>,
        attachments: Option<Vec<Attachment>>,
        is_edit: bool,
        irc_flag: bool,
    ) {
        let irc_message_id = self.ensure_ircid_for_pipo_id(pipo_id).await;
        let mut message = message;

        if irc_flag && is_edit {
            message = None
        }
        if let Some(message) = message {
            let mut is_edit = is_edit;
            let thread_presentation = self
                .resolve_thread_presentation(channel, pipo_id, &thread)
                .await;

            if thread.is_some() {
                self.log_thread_presentation(channel, pipo_id, &thread_presentation);
            }

            if let Some(prefix) = thread_presentation.plaintext_prefix.as_ref() {
                let prefix_message = format!(
                    "\x01ACTION \x02* \x02{}!\x02{}\x02 {}\x01",
                    &transport[..1].to_uppercase(),
                    username,
                    prefix
                );

                if let Err(e) = self
                    .send_privmsg_with_tags(
                        client,
                        channel,
                        prefix_message.clone(),
                        thread_presentation.reply_target.as_deref(),
                        irc_message_id.as_deref(),
                    )
                    .await
                {
                    eprintln!(
                        "Failed to send message '{}' channel {}: {:#}",
                        prefix_message, channel, e
                    );
                }
            }

            for msg in message.split("\n") {
                if msg == "" {
                    continue;
                }

                let message = if is_edit {
                    is_edit = false;

                    format!(
                        "\x01ACTION \x02* \x02{}!\x02{}\x02 {}*\x01",
                        &transport[..1].to_uppercase(),
                        username,
                        msg
                    )
                } else {
                    format!(
                        "\x01ACTION \x02* \x02{}!\x02{}\x02 {}\x01",
                        &transport[..1].to_uppercase(),
                        username,
                        msg
                    )
                };

                if let Err(e) = self
                    .send_privmsg_with_tags(
                        client,
                        channel,
                        message.clone(),
                        thread_presentation.reply_target.as_deref(),
                        irc_message_id.as_deref(),
                    )
                    .await
                {
                    eprintln!(
                        "Failed to send message '{}' channel {}: {:#}",
                        message, channel, e
                    );
                };
            }
        }

        if let Some(attachments) = attachments {
            IRC::handle_attachments(client, channel, attachments);
        }
    }

    fn handle_bot_message(
        &self,
        client: &Client,
        channel: &str,
        _transport: String,
        _message: Option<String>,
        attachments: Option<Vec<Attachment>>,
        is_edit: bool,
    ) {
        if !is_edit {
            return;
        }

        if let Some(attachment) = attachments {
            IRC::handle_attachments(client, channel, attachment);
        }
    }

    fn handle_names_message(
        &self,
        client: &Client,
        channel: &str,
        username: String,
        message: Option<String>,
    ) {
        if message == Some("/names".to_string()) {
            if let Some(users) = client.list_users(channel) {
                let users: Vec<String> = users
                    .into_iter()
                    .map(|user| user.get_nickname().to_string())
                    .collect();
                let message = Message::Names {
                    sender: self.transport_id,
                    transport: TRANSPORT_NAME.to_string(),
                    username: username.to_string(),
                    message: Some(serde_json::json!(users).to_string()),
                };

                if let Some(sender) = self.channels.get(channel) {
                    eprintln!("Sending message: {:#}", message);
                    if let Err(e) = sender.send(message) {
                        eprintln!("Couldn't send message: {:#}", e);
                    }
                }
            }
        }
    }

    async fn handle_text_message(
        &self,
        client: &Client,
        channel: &str,
        pipo_id: i64,
        transport: String,
        username: String,
        thread: Option<crate::ThreadRef>,
        message: Option<String>,
        attachments: Option<Vec<Attachment>>,
        is_edit: bool,
        irc_flag: bool,
    ) {
        let irc_message_id = self.ensure_ircid_for_pipo_id(pipo_id).await;
        let mut message = message;

        if irc_flag && is_edit {
            message = None
        }
        if let Some(message) = message {
            let mut is_edit = is_edit;
            let thread_presentation = self
                .resolve_thread_presentation(channel, pipo_id, &thread)
                .await;

            if thread.is_some() {
                self.log_thread_presentation(channel, pipo_id, &thread_presentation);
            }

            if let Some(prefix) = thread_presentation.plaintext_prefix.as_ref() {
                let prefix_message = format!(
                    "\x01ACTION <{}!\x02{}\x02> {}\x01",
                    &transport[..1].to_uppercase(),
                    username,
                    prefix
                );

                if let Err(e) = self
                    .send_privmsg_with_tags(
                        client,
                        channel,
                        prefix_message.clone(),
                        thread_presentation.reply_target.as_deref(),
                        irc_message_id.as_deref(),
                    )
                    .await
                {
                    eprintln!(
                        "Failed to send message '{}' channel {}: {:#}",
                        prefix_message, channel, e
                    );
                }
            }

            for msg in message.split("\n") {
                if msg == "" {
                    continue;
                }

                let message = if is_edit {
                    is_edit = false;

                    format!(
                        "\x01ACTION <{}!\x02{}\x02> \x02EDIT:\x02 {}\x01",
                        &transport[..1].to_uppercase(),
                        username,
                        msg
                    )
                } else {
                    format!(
                        "\x01ACTION <{}!\x02{}\x02> {}\x01",
                        &transport[..1].to_uppercase(),
                        username,
                        msg
                    )
                };

                if let Err(e) = self
                    .send_privmsg_with_tags(
                        client,
                        channel,
                        message.clone(),
                        thread_presentation.reply_target.as_deref(),
                        irc_message_id.as_deref(),
                    )
                    .await
                {
                    eprintln!(
                        "Failed to send message '{}' channel {}: {:#}",
                        message, channel, e
                    );
                }
            }
        }

        if let Some(attachment) = attachments {
            IRC::handle_attachments(client, channel, attachment);
        }
    }

    fn handle_attachments(client: &Client, channel: &str, attachments: Vec<Attachment>) {
        for attachment in attachments {
            let has_text = attachment.text.is_some();
            let has_fallback = attachment.fallback.is_some();
            let service_name = match attachment.service_name {
                Some(s) => s,
                None => String::from("Unknown"),
            };
            let author_name = match attachment.author_name {
                Some(s) => s,
                None => String::new(),
            };
            let text = match attachment.text {
                Some(s) => s,
                None => match attachment.fallback {
                    Some(s) => s,
                    None => continue,
                },
            };

            if !has_text && !has_fallback {
                continue;
            }

            let mut line_counter = 0;

            for msg in text.split("\n") {
                line_counter += 1;

                if msg == "" {
                    continue;
                }

                let message = if author_name.is_empty() {
                    format!("\x01ACTION [\x02{}\x02] {}\x01", service_name, msg)
                } else {
                    format!(
                        "\x01ACTION [{}!\x02{}\x02] {}\x01",
                        &service_name[..1].to_uppercase(),
                        author_name,
                        msg
                    )
                };

                if let Err(e) = client.send_privmsg(channel.clone(), message.clone()) {
                    eprintln!(
                        "Failed to send message '{}' channel {}: {:#}",
                        message, channel, e
                    );
                }

                if line_counter > 6 {
                    break;
                }
            }
        }
    }

    async fn connect_irc(
        &mut self,
    ) -> anyhow::Result<(
        Client,
        irc::client::ClientStream,
        StreamMap<String, BroadcastStream<Message>>,
    )> {
        let mut client = Client::from_config(self.config.clone()).await?;

        self.capabilities = IrcCapabilityState::default();

        client.send_cap_req(&[
            Capability::MultiPrefix,
            Capability::Custom("message-tags"),
            Capability::Custom("draft/reply"),
            Capability::ServerTime,
            Capability::EchoMessage,
        ])?;
        client.identify()?;

        let irc_stream = client.stream()?;
        let mut input_buses = StreamMap::new();
        for (channel_name, channel) in self.channels.iter() {
            input_buses.insert(
                channel_name.clone(),
                BroadcastStream::new(channel.subscribe()),
            );
            if let Err(e) = client.send_join(channel_name) {
                eprintln!("Failed to join channel {}: {:#}", channel_name, e);
            }
        }

        Ok((client, irc_stream, input_buses))
    }

    fn update_capabilities_from_message(&mut self, message: &IrcMessage) {
        let Command::CAP(_, subcommand, _, Some(extensions)) = &message.command else {
            return;
        };

        if *subcommand != CapSubCommand::ACK {
            return;
        }

        for capability in extensions.split_whitespace() {
            match capability {
                "message-tags" => self.capabilities.supports_message_tags = true,
                "draft/reply" | "reply" => self.capabilities.supports_reply_tags = true,
                _ => continue,
            }
        }
    }

    async fn send_privmsg_with_tags(
        &self,
        client: &Client,
        channel: &str,
        message: String,
        reply_target: Option<&str>,
        irc_message_id: Option<&str>,
    ) -> irc::error::Result<()> {
        let tags = self.tags_for_outbound_message(reply_target, irc_message_id);

        if let Some(tags) = tags {
            return client.send(IrcMessage {
                tags: Some(tags),
                prefix: None,
                command: Command::PRIVMSG(channel.to_string(), message),
            });
        }

        client.send_privmsg(channel, message)
    }

    fn tags_for_outbound_message(
        &self,
        reply_target: Option<&str>,
        irc_message_id: Option<&str>,
    ) -> Option<Vec<Tag>> {
        if !self.capabilities.supports_message_tags {
            return None;
        }

        let mut tags = Vec::new();

        if let Some(irc_message_id) = irc_message_id {
            tags.push(Tag(
                "draft/msgid".to_string(),
                Some(irc_message_id.to_string()),
            ));
        }

        if !self.capabilities.supports_reply_tags {
            return if tags.is_empty() { None } else { Some(tags) };
        }

        if let Some(reply_target) = reply_target {
            tags.push(Tag(
                "+draft/reply".to_string(),
                Some(reply_target.to_string()),
            ));
        }

        if tags.is_empty() {
            None
        } else {
            Some(tags)
        }
    }

    async fn resolve_thread_presentation(
        &self,
        channel: &str,
        pipo_id: i64,
        thread: &Option<ThreadRef>,
    ) -> ThreadPresentation {
        if thread.is_none() {
            return ThreadPresentation {
                reply_target: None,
                plaintext_prefix: None,
                mode_used: "none",
            };
        }

        self.remember_reply_token(channel, thread, None);

        let can_use_reply_tags = self.capabilities.supports_message_tags
            && self.capabilities.supports_reply_tags
            && !matches!(
                self.thread_presentation_mode,
                ThreadPresentationMode::PlaintextOnly
            );
        let reply_target = if can_use_reply_tags {
            self.resolve_irc_reply_target(thread).await
        } else {
            None
        };

        match self.thread_presentation_mode {
            ThreadPresentationMode::Auto => {
                if reply_target.is_some() {
                    ThreadPresentation {
                        reply_target,
                        plaintext_prefix: None,
                        mode_used: "ircv3_tag",
                    }
                } else {
                    ThreadPresentation {
                        reply_target: None,
                        plaintext_prefix: self
                            .outbound_thread_fallback_prefix(channel, pipo_id, thread)
                            .await,
                        mode_used: "plaintext_fallback",
                    }
                }
            }
            ThreadPresentationMode::Ircv3Only => {
                if reply_target.is_some() {
                    ThreadPresentation {
                        reply_target,
                        plaintext_prefix: None,
                        mode_used: "ircv3_tag",
                    }
                } else {
                    ThreadPresentation {
                        reply_target: None,
                        plaintext_prefix: None,
                        mode_used: "ircv3_unavailable",
                    }
                }
            }
            ThreadPresentationMode::PlaintextOnly => ThreadPresentation {
                reply_target: None,
                plaintext_prefix: self
                    .outbound_thread_fallback_prefix(channel, pipo_id, thread)
                    .await,
                mode_used: "plaintext_fallback",
            },
        }
    }

    fn log_thread_presentation(
        &self,
        channel: &str,
        pipo_id: i64,
        thread_presentation: &ThreadPresentation,
    ) {
        eprintln!(
            "IRC threaded message routing: transport_id={} channel={} pipo_id={} mode={}",
            self.transport_id, channel, pipo_id, thread_presentation.mode_used
        );
    }

    async fn resolve_irc_reply_target(&self, thread: &Option<ThreadRef>) -> Option<String> {
        let thread_ref = thread.as_ref()?;

        if let Some(thread_root_id) = thread_ref.thread_root_id.clone() {
            if let Some(ircid) = self.select_ircid_by_slackid(thread_root_id.clone()).await {
                return Some(ircid);
            }
            if let Some(ircid) = self.select_ircid_by_ircid(thread_root_id.clone()).await {
                return Some(ircid);
            }
            if let Ok(id) = thread_root_id.parse::<i64>() {
                if let Some(ircid) = self.select_ircid_from_messages(id).await {
                    return Some(ircid);
                }
            }
        }

        if let Some(reply_target_id) = thread_ref.reply_target_id {
            if let Some(ircid) = self.select_ircid_by_discordid(reply_target_id).await {
                return Some(ircid);
            }
        }

        None
    }

    async fn outbound_thread_fallback_prefix(
        &self,
        channel: &str,
        pipo_id: i64,
        thread: &Option<ThreadRef>,
    ) -> Option<String> {
        let thread_ref = thread.as_ref()?;

        if self.is_thread_root_message(pipo_id, thread_ref).await {
            return if self.show_thread_root_marker {
                Some("[thread]".to_string())
            } else {
                None
            };
        }

        let root_author = IRC::sanitize_thread_context_text(thread_ref.root_author.as_deref())
            .filter(|author| !author.is_empty())
            .unwrap_or_else(|| "unknown".to_string());
        let root_excerpt = IRC::sanitize_thread_context_text(thread_ref.root_excerpt.as_deref())
            .filter(|excerpt| !excerpt.is_empty())
            .map(|excerpt| IRC::truncate_with_ellipsis(excerpt, self.thread_excerpt_len))
            .unwrap_or_else(|| "…".to_string());
        let thread_token = IRC::thread_token(thread_ref);
        let compact_prefix = format!("↪ [t:{}] {}", thread_token, root_author);
        let expanded_prefix = format!("↪ [t:{}] {}: {}", thread_token, root_author, root_excerpt);

        let emit_expanded = match self.thread_context_repeat {
            ThreadContextRepeat::Always => true,
            ThreadContextRepeat::Never => false,
            ThreadContextRepeat::FirstSeen => self.mark_thread_token_seen(channel, &thread_token),
        };

        if emit_expanded {
            if self.thread_context_repeat == ThreadContextRepeat::FirstSeen {
                Some(format!(
                    "{} (reply with: >>{} <message>)",
                    expanded_prefix, thread_token
                ))
            } else {
                Some(expanded_prefix)
            }
        } else if self.thread_fallback_style == ThreadFallbackStyle::Verbose {
            Some(expanded_prefix)
        } else {
            Some(compact_prefix)
        }
    }

    fn mark_thread_token_seen(&self, channel: &str, token: &str) -> bool {
        let mut seen = self.seen_thread_tokens.lock().unwrap();
        let channel_seen = seen.entry(channel.to_string()).or_default();
        channel_seen.insert(token.to_string())
    }

    fn remember_reply_token(
        &self,
        channel: &str,
        thread: &Option<ThreadRef>,
        nickname: Option<&str>,
    ) {
        let Some(thread_ref) = thread.as_ref() else {
            return;
        };

        let token = IRC::thread_token(thread_ref);
        let mut tokens = self.reply_tokens.lock().unwrap();
        IRC::cleanup_expired_reply_tokens(&mut tokens);
        tokens.insert(
            (channel.to_string(), token),
            ReplyTokenEntry {
                thread_ref: thread_ref.clone(),
                nickname: nickname.map(str::to_string),
                created_at: Instant::now(),
            },
        );
    }

    fn cleanup_expired_reply_tokens(tokens: &mut HashMap<(String, String), ReplyTokenEntry>) {
        let now = Instant::now();
        tokens.retain(|_, entry| now.duration_since(entry.created_at) < REPLY_TOKEN_TTL);
    }

    fn resolve_reply_token(
        &self,
        channel: &str,
        nickname: Option<&str>,
        token: &str,
    ) -> Option<ThreadRef> {
        let mut tokens = self.reply_tokens.lock().unwrap();
        IRC::cleanup_expired_reply_tokens(&mut tokens);

        let key = (channel.to_string(), token.to_uppercase());
        let entry = tokens.get(&key)?;

        if let (Some(expected), Some(actual)) = (entry.nickname.as_deref(), nickname) {
            if !expected.eq_ignore_ascii_case(actual) {
                return None;
            }
        }

        Some(entry.thread_ref.clone())
    }

    fn active_reply_tokens_for_channel(&self, channel: &str) -> Vec<String> {
        let mut tokens = self.reply_tokens.lock().unwrap();
        IRC::cleanup_expired_reply_tokens(&mut tokens);

        tokens
            .keys()
            .filter(|(token_channel, _)| token_channel == channel)
            .map(|(_, token)| token.clone())
            .collect()
    }

    fn active_reply_token_entries_for_channel(
        &self,
        channel: &str,
    ) -> Vec<(String, ReplyTokenEntry)> {
        let mut tokens = self.reply_tokens.lock().unwrap();
        IRC::cleanup_expired_reply_tokens(&mut tokens);

        let mut entries = tokens
            .iter()
            .filter(|((token_channel, _), _)| token_channel == channel)
            .map(|((_, token), entry)| (token.clone(), entry.clone()))
            .collect::<Vec<_>>();

        entries.sort_by(|a, b| b.1.created_at.cmp(&a.1.created_at));
        entries
    }

    fn thread_root_summary(&self, thread_ref: &ThreadRef) -> String {
        let author = IRC::sanitize_thread_context_text(thread_ref.root_author.as_deref())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "unknown".to_string());
        let excerpt = IRC::sanitize_thread_context_text(thread_ref.root_excerpt.as_deref())
            .filter(|value| !value.is_empty())
            .map(|value| IRC::truncate_with_ellipsis(value, 40))
            .unwrap_or_else(|| "…".to_string());

        format!("{}: {}", author, excerpt)
    }

    async fn handle_local_thread_command(
        &self,
        client: &Client,
        channel: &str,
        message: &str,
    ) -> anyhow::Result<bool> {
        let trimmed = message.trim();

        if trimmed.eq_ignore_ascii_case("/threads") {
            let entries = self.active_reply_token_entries_for_channel(channel);
            let rendered = if entries.is_empty() {
                "none cached yet".to_string()
            } else {
                entries
                    .into_iter()
                    .take(THREAD_LIST_LIMIT)
                    .map(|(token, entry)| {
                        format!("{} ({})", token, self.thread_root_summary(&entry.thread_ref))
                    })
                    .collect::<Vec<_>>()
                    .join(" | ")
            };

            let notice = format!(
                "Recent thread tokens (latest {}): {}",
                THREAD_LIST_LIMIT, rendered
            );
            client.send_notice(channel, notice)?;
            return Ok(true);
        }

        if trimmed.eq_ignore_ascii_case("/threadhelp") || trimmed.eq_ignore_ascii_case("/help") {
            client.send_notice(
                channel,
                "Thread replies: >>TOKEN your reply (example: >>K7F2 thanks) or /reply TOKEN your reply. Use /threads to list recent tokens.",
            )?;
            return Ok(true);
        }

        Ok(false)
    }

    fn parse_reply_command(message: &str) -> Option<(String, String)> {
        let trimmed = message.trim_start();
        let (token, remaining) = if let Some(command) = trimmed.strip_prefix(">>") {
            let mut parts = command.splitn(2, char::is_whitespace);
            let token = parts.next()?.trim();
            let remaining = parts.next()?.trim_start();
            (token, remaining)
        } else if let Some(command) = trimmed.strip_prefix("/reply") {
            let command = command.trim_start();
            let mut parts = command.splitn(2, char::is_whitespace);
            let token = parts.next()?.trim();
            let remaining = parts.next()?.trim_start();
            (token, remaining)
        } else {
            return None;
        };

        if token.is_empty() || remaining.is_empty() {
            return None;
        }

        if !token.chars().all(|ch| ch.is_ascii_alphanumeric()) {
            return None;
        }

        Some((token.to_uppercase(), remaining.to_string()))
    }

    async fn send_reply_token_usage_notice(&self, client: &Client, channel: &str) {
        let mut active = self.active_reply_tokens_for_channel(channel);
        active.sort();
        let sample = if active.is_empty() {
            "none currently cached".to_string()
        } else {
            active.into_iter().take(8).collect::<Vec<_>>().join(", ")
        };

        let notice = format!(
            "Unknown or expired reply token. Usage: >>TOKEN your reply or /reply TOKEN your reply. Discover tokens from [t:TOKEN] thread markers in recent bridged messages. Active tokens: {}",
            sample
        );

        if let Err(e) = client.send_notice(channel, notice) {
            eprintln!(
                "Failed to send reply-token usage notice to {}: {:#}",
                channel, e
            );
        }
    }

    fn thread_token(thread_ref: &ThreadRef) -> String {
        let token_input = thread_ref
            .thread_root_id
            .as_deref()
            .filter(|value| !value.is_empty())
            .map(|value| value.to_string())
            .or_else(|| thread_ref.reply_target_id.map(|id| id.to_string()))
            .or_else(|| IRC::sanitize_thread_context_text(thread_ref.root_author.as_deref()))
            .unwrap_or_else(|| "thread".to_string());

        let mut hash: u32 = 0x811c9dc5;
        for byte in token_input.as_bytes() {
            hash ^= u32::from(*byte);
            hash = hash.wrapping_mul(0x01000193);
        }

        let base36 = IRC::to_base36(hash.max(1));
        base36.chars().take(4).collect::<String>()
    }

    fn to_base36(mut value: u32) -> String {
        let alphabet = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
        let mut out = Vec::new();

        while value > 0 {
            out.push(alphabet[(value % 36) as usize] as char);
            value /= 36;
        }

        out.iter().rev().collect()
    }

    async fn is_thread_root_message(&self, pipo_id: i64, thread_ref: &ThreadRef) -> bool {
        let Some(thread_root_id) = thread_ref.thread_root_id.as_deref() else {
            return false;
        };

        if let Some(slackid) = self.select_slackid_from_messages(pipo_id).await {
            if thread_root_id == slackid {
                return true;
            }
        }

        false
    }

    fn sanitize_thread_context_text(value: Option<&str>) -> Option<String> {
        let value = value?;
        let collapsed = value
            .chars()
            .map(|ch| if ch.is_ascii_control() { ' ' } else { ch })
            .collect::<String>();

        let collapsed = collapsed
            .split_whitespace()
            .collect::<Vec<&str>>()
            .join(" ");

        if collapsed.is_empty() {
            None
        } else {
            Some(collapsed)
        }
    }

    fn truncate_with_ellipsis(input: String, max_len: usize) -> String {
        let char_count = input.chars().count();
        if char_count <= max_len {
            return input;
        }

        let truncated: String = input.chars().take(max_len.saturating_sub(1)).collect();
        format!("{}…", truncated)
    }

    fn parse_message_id_tag(message: &IrcMessage) -> Option<String> {
        let tags = message.tags.as_ref()?;

        tags.iter().find_map(|Tag(key, value)| {
            if key == "msgid" || key == "+draft/msgid" {
                value.clone()
            } else {
                None
            }
        })
    }

    async fn get_avatar_url(&self, nickname: &str) -> String {
        let client = reqwest::Client::new();
        let url = format!("{}/{}.png", self.img_root, nickname);

        let response = match client.head(url).send().await {
            Ok(response) => response,
            Err(_) => return format!("{}/irc.png", self.img_root),
        };

        if let Some(etag) = response.headers().get(reqwest::header::ETAG) {
            if let Ok(etag) = etag.to_str() {
                return format!("{}/{}.png?{}", self.img_root, nickname, etag);
            }
        }

        return format!("{}/{}.png", self.img_root, nickname);
    }

    async fn handle_priv_msg(
        &self,
        client: &Client,
        nickname: String,
        channel: String,
        message: String,
        irc_message_id: Option<String>,
    ) -> anyhow::Result<()> {
        if self
            .handle_local_thread_command(client, &channel, &message)
            .await?
        {
            return Ok(());
        }

        if let Some(sender) = self.channels.get(&channel) {
            lazy_static! {
                static ref RE: Regex = Regex::new("^\x01ACTION (.*)\x01\r?$").unwrap();
            }
            let pipo_id = self.insert_into_messages_table().await?;
            if let Some(irc_message_id) = irc_message_id {
                self.update_messages_ircid(pipo_id, Some(irc_message_id))
                    .await?;
            }

            let avatar_url = self.get_avatar_url(&nickname).await;

            eprintln!("IRC PIPO ID: {}", pipo_id);

            if let Some(message) = RE.captures(&message) {
                let message = message.get(1).unwrap().as_str();
                let mut thread = None;
                let mut content = message.to_string();

                if let Some((token, parsed_message)) = IRC::parse_reply_command(message) {
                    if let Some(thread_ref) =
                        self.resolve_reply_token(&channel, Some(&nickname), &token)
                    {
                        thread = Some(thread_ref);
                        content = parsed_message;
                    } else {
                        self.send_reply_token_usage_notice(client, &channel).await;
                        return Ok(());
                    }
                }

                let message = Message::Action {
                    sender: self.transport_id,
                    pipo_id,
                    transport: TRANSPORT_NAME.to_string(),
                    username: nickname.clone(),
                    avatar_url: Some(avatar_url),
                    thread,
                    message: Some(content),
                    attachments: None,
                    is_edit: false,
                    irc_flag: false,
                };
                return match sender.send(message) {
                    Ok(_) => Ok(()),
                    Err(e) => Err(anyhow!("Couldn't send message: {:#}", e)),
                };
            } else {
                let mut thread = None;
                let mut content = message.to_string();

                if let Some((token, parsed_message)) = IRC::parse_reply_command(&message) {
                    if let Some(thread_ref) =
                        self.resolve_reply_token(&channel, Some(&nickname), &token)
                    {
                        thread = Some(thread_ref);
                        content = parsed_message;
                    } else {
                        self.send_reply_token_usage_notice(client, &channel).await;
                        return Ok(());
                    }
                }

                let message = Message::Text {
                    sender: self.transport_id,
                    pipo_id,
                    transport: TRANSPORT_NAME.to_string(),
                    username: nickname.clone(),
                    avatar_url: Some(avatar_url),
                    thread,
                    message: Some(content),
                    attachments: None,
                    is_edit: false,
                    irc_flag: false,
                };
                return match sender.send(message) {
                    Ok(_) => Ok(()),
                    Err(e) => Err(anyhow!("Couldn't send message: {:#}", e)),
                };
            }
        } else {
            return Err(anyhow!("Could not get sender for channel {}", channel));
        }
    }

    async fn insert_into_messages_table(&self) -> anyhow::Result<i64> {
        let conn = self.pool.get().await.unwrap();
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

        let ret = pipo_id;
        let mut pipo_id = self.pipo_id.lock().unwrap();
        *pipo_id += 1;
        if *pipo_id > 40000 {
            *pipo_id = 0
        }

        Ok(ret)
    }

    fn generated_irc_message_id(pipo_id: i64) -> String {
        format!("pipo-{}", pipo_id)
    }

    async fn ensure_ircid_for_pipo_id(&self, pipo_id: i64) -> Option<String> {
        if let Some(ircid) = self.select_ircid_from_messages(pipo_id).await {
            return Some(ircid);
        }

        let generated = IRC::generated_irc_message_id(pipo_id);
        if self
            .update_messages_ircid(pipo_id, Some(generated.clone()))
            .await
            .is_ok()
        {
            Some(generated)
        } else {
            None
        }
    }

    async fn update_messages_ircid(
        &self,
        pipo_id: i64,
        irc_message_id: Option<String>,
    ) -> anyhow::Result<()> {
        let conn = self.pool.get().await.unwrap();

        conn.interact(move |conn| -> anyhow::Result<usize> {
            Ok(conn.execute(
                "UPDATE messages SET ircid = ?2 WHERE id = ?1",
                params![pipo_id, irc_message_id],
            )?)
        })
        .await
        .unwrap_or_else(|_| Err(anyhow!("Interact Error")))?;

        Ok(())
    }

    async fn select_ircid_from_messages(&self, pipo_id: i64) -> Option<String> {
        let conn = self.pool.get().await.unwrap();

        conn.interact(move |conn| -> anyhow::Result<Option<String>> {
            Ok(conn.query_row(
                "SELECT ircid FROM messages WHERE id = ?1",
                params![pipo_id],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap_or_else(|_| Err(anyhow!("Interact Error")))
        .ok()
        .flatten()
    }

    async fn select_ircid_by_slackid(&self, slackid: String) -> Option<String> {
        let conn = self.pool.get().await.unwrap();

        conn.interact(move |conn| -> anyhow::Result<Option<String>> {
            Ok(conn.query_row(
                "SELECT ircid FROM messages WHERE slackid = ?1",
                params![slackid],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap_or_else(|_| Err(anyhow!("Interact Error")))
        .ok()
        .flatten()
    }

    async fn select_ircid_by_discordid(&self, discordid: u64) -> Option<String> {
        let conn = self.pool.get().await.unwrap();

        conn.interact(move |conn| -> anyhow::Result<Option<String>> {
            Ok(conn.query_row(
                "SELECT ircid FROM messages WHERE discordid = ?1",
                params![discordid],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap_or_else(|_| Err(anyhow!("Interact Error")))
        .ok()
        .flatten()
    }

    async fn select_ircid_by_ircid(&self, ircid: String) -> Option<String> {
        let conn = self.pool.get().await.unwrap();

        conn.interact(move |conn| -> anyhow::Result<Option<String>> {
            Ok(conn.query_row(
                "SELECT ircid FROM messages WHERE ircid = ?1",
                params![ircid],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap_or_else(|_| Err(anyhow!("Interact Error")))
        .ok()
        .flatten()
    }

    async fn select_slackid_from_messages(&self, pipo_id: i64) -> Option<String> {
        let conn = self.pool.get().await.unwrap();

        conn.interact(move |conn| -> anyhow::Result<Option<String>> {
            Ok(conn.query_row(
                "SELECT slackid FROM messages WHERE id = ?1",
                params![pipo_id],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap_or_else(|_| Err(anyhow!("Interact Error")))
        .ok()
        .flatten()
    }

    async fn handle_notice(
        &self,
        nickname: String,
        channel: String,
        message: String,
        irc_message_id: Option<String>,
    ) -> anyhow::Result<()> {
        if let Some(sender) = self.channels.get(&channel) {
            lazy_static! {
                static ref RE: Regex = Regex::new("^\x01ACTION (.*)\x01\r?$").unwrap();
            }
            let pipo_id = self.insert_into_messages_table().await?;
            if let Some(irc_message_id) = irc_message_id {
                self.update_messages_ircid(pipo_id, Some(irc_message_id))
                    .await?;
            }

            let avatar_url = self.get_avatar_url(&nickname).await;

            if let Some(message) = RE.captures(&message) {
                let message = format!("```{}```", message.get(1).unwrap().as_str());
                let message = Message::Action {
                    sender: self.transport_id,
                    pipo_id,
                    transport: TRANSPORT_NAME.to_string(),
                    username: nickname.clone(),
                    avatar_url: Some(avatar_url),
                    thread: None,
                    message: Some(message.to_string()),
                    attachments: None,
                    is_edit: false,
                    irc_flag: false,
                };
                return match sender.send(message) {
                    Ok(_) => Ok(()),
                    Err(e) => Err(anyhow!("Couldn't send message: {:#}", e)),
                };
            } else {
                let message = Message::Text {
                    sender: self.transport_id,
                    pipo_id,
                    transport: TRANSPORT_NAME.to_string(),
                    username: nickname.clone(),
                    avatar_url: Some(avatar_url),
                    thread: None,
                    message: Some(format!("```{}```", message.to_string())),
                    attachments: None,
                    is_edit: false,
                    irc_flag: false,
                };
                return match sender.send(message) {
                    Ok(_) => Ok(()),
                    Err(e) => Err(anyhow!("Couldn't send message: {:#}", e)),
                };
            }
        } else {
            return Err(anyhow!("Could not get sender for channel {}", channel));
        }
    }
}

impl Default for ThreadPresentation {
    fn default() -> Self {
        Self {
            reply_target: None,
            plaintext_prefix: None,
            mode_used: "none",
        }
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    use crate::supervisor::{spawn_supervised, BackoffPolicy};
    use crate::test_support::TestDb;
    use tokio::{
        io::{AsyncBufReadExt, BufReader},
        net::{TcpListener, TcpStream},
    };

    fn instance(
        addr: &str,
        bus_map: &HashMap<String, broadcast::Sender<Message>>,
        pool: Pool,
    ) -> impl std::future::Future<Output = anyhow::Result<IRC>> {
        let addr = addr.to_string();
        let bus_map = bus_map.clone();
        let mapping = HashMap::from([(Arc::new("#chan".to_string()), Arc::new("bus".to_string()))]);
        async move {
            IRC::new(
                &bus_map,
                Arc::new(Mutex::new(1)),
                pool,
                "pipo".to_string(),
                addr,
                false,
                "",
                &mapping,
                ThreadPresentationMode::default(),
                ThreadFallbackStyle::default(),
                ThreadContextRepeat::default(),
                0,
                true,
                0,
            )
            .await
        }
    }

    /// Accept the next client and read until it asks to join its channel.
    async fn accept_join(listener: &TcpListener) -> BufReader<TcpStream> {
        let (stream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        while !line.starts_with("JOIN #chan") {
            line.clear();
            assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
        }
        reader
    }

    #[tokio::test]
    async fn connect_fails_when_server_closes_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let db = TestDb::new().await;
        let (tx, _rx) = broadcast::channel(8);
        let bus_map = HashMap::from([("bus".to_string(), tx)]);
        let mut irc = instance(&addr, &bus_map, db.pool.clone()).await.unwrap();
        let client = tokio::spawn(async move { irc.connect().await });

        drop(accept_join(&listener).await);

        let result = tokio::time::timeout(Duration::from_secs(20), client)
            .await
            .expect("connect() should return once the server is gone")
            .unwrap();
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn supervisor_reconnects_and_relays_again() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let db = TestDb::new().await;
        let (tx, _rx) = broadcast::channel(8);
        let bus_map = HashMap::from([("bus".to_string(), tx.clone())]);
        let pool = db.pool.clone();
        let policy = BackoffPolicy {
            initial: Duration::from_millis(10),
            max: Duration::from_millis(40),
            factor: 2,
            jitter: 0.0,
            stable_after: Duration::from_secs(5),
        };
        let sup = spawn_supervised("IRC", policy, move || {
            let irc = instance(&addr, &bus_map, pool.clone());
            async move { irc.await?.connect().await }
        });

        let relayed = tokio::time::timeout(Duration::from_secs(30), async {
            drop(accept_join(&listener).await);
            let mut second = accept_join(&listener).await;
            tx.send(Message::Text {
                sender: 99,
                pipo_id: 1,
                transport: "Test".into(),
                username: "tester".into(),
                avatar_url: None,
                thread: None,
                message: Some("hello again".into()),
                attachments: None,
                is_edit: false,
                irc_flag: false,
            })
            .unwrap();
            let mut line = String::new();
            while !line.contains("hello again") {
                line.clear();
                assert_ne!(second.read_line(&mut line).await.unwrap(), 0);
            }
        })
        .await;
        sup.abort();
        relayed.expect("message should be relayed after the reconnect");
    }
}
