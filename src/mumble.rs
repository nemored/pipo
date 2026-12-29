use std::{
    collections::HashMap,
    convert::TryInto,
    io::SeekFrom,
    net::Ipv6Addr,
    sync::{Arc, Mutex},
};

use anyhow::{anyhow, Context};
use bytes::BytesMut;
use deadpool_sqlite::Pool;
use html_escape;
use protobuf::Message as ProtobufMessage;
use rusqlite::params;
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    sync::broadcast,
    time::{self, Duration},
};
use tokio_rustls::{
    client::TlsStream,
    rustls::{
        pki_types::{CertificateDer, ServerName},
        ClientConfig, RootCertStore,
    },
    TlsConnector,
};
use tokio_stream::{wrappers::BroadcastStream, StreamMap};
use webpki_roots;

use crate::{Attachment, Message};

mod cert_verifier;
mod html;
mod protocol;

use crate::protos::Mumble as mumble;
use cert_verifier::MumbleCertVerifier;

const TRANSPORT_NAME: &'static str = "Mumble";
const DEFAULT_PORT: u16 = 64738;

// Type (u16) and payload length (u32), both big-endian.
const HEADER_LEN: usize = 6;
// The protocol caps a message's payload at 8 MiB - 1.
const MAX_PAYLOAD: usize = 8 * 1024 * 1024 - 1;
const READ_CHUNK: usize = 16 * 1024;
// How long one packet may take to send. Matches how long Murmur waits for a
// ping by default, after which it has dropped us anyway.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
// Reaching the server and finishing the TLS handshake.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
// Silence this long means the server is gone: it answers each of our pings,
// which go out every 10 seconds.
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const MUMBLE_VERSION: u32 = 1 << 16 | 4 << 8 | 0;

enum Payload {
    Version,
    UDPTunnel,
    Authenticate,
    Ping,
    Reject,
    ServerSync,
    ChannelRemove,
    ChannelState,
    UserRemove,
    UserState,
    BanList,
    TextMessage,
    PermissionDenied,
    ACL,
    QueryUsers,
    CryptSetup,
    ContextActionModify,
    ContextAction,
    UserList,
    VoiceTarget,
    PermissionQuery,
    CodecVersion,
    UserStats,
    RequestBlob,
    ServerConfig,
    SuggestConfig,
}

pub(crate) struct Mumble {
    transport_id: usize,
    server: Arc<String>,
    password: Arc<Option<String>>,
    nickname: Arc<String>,
    client_cert: Arc<Option<String>>,
    server_cert: Arc<Option<String>>,
    allow_self_signed_cert: bool,
    comment: Option<String>,
    stream: Option<TlsStream<TcpStream>>,
    channels: HashMap<
        Arc<String>,
        (
            Option<Arc<mumble::ChannelState>>,
            broadcast::Sender<Message>,
        ),
    >,
    channel_ids: HashMap<u32, Arc<mumble::ChannelState>>,
    users: HashMap<u32, mumble::UserState>,
    pipo_id: Arc<Mutex<i64>>,
    pool: Pool,
    actor_id: Option<u32>,
    /// Whether the server has finished sending its state.
    synced: bool,
}

impl Mumble {
    pub async fn new(
        transport_id: usize,
        server: Arc<String>,
        password: Arc<Option<String>>,
        nickname: Arc<String>,
        client_cert: Arc<Option<String>>,
        server_cert: Arc<Option<String>>,
        allow_self_signed_cert: bool,
        comment: Option<&str>,
        bus_map: &HashMap<String, broadcast::Sender<Message>>,
        channel_mapping: &HashMap<Arc<String>, Arc<String>>,
        _voice_channel_mapping: &HashMap<Arc<String>, Arc<String>>,
        pipo_id: Arc<Mutex<i64>>,
        pool: Pool,
    ) -> anyhow::Result<Self> {
        let comment = comment.map(|s| s.to_string());
        let stream = None;
        let channels = channel_mapping
            .iter()
            .filter_map(|(channelname, busname)| {
                if let Some(sender) = bus_map.get(busname.as_ref()) {
                    Some((channelname.clone(), (None, sender.clone())))
                } else {
                    eprintln!("No bus named '{}' in configuration file.", busname);

                    None
                }
            })
            .collect();
        let channel_ids = HashMap::new();
        let users = HashMap::new();
        let actor_id = None;

        Ok(Self {
            transport_id,
            server,
            password,
            nickname,
            client_cert,
            server_cert,
            allow_self_signed_cert,
            comment,
            stream,
            channels,
            channel_ids,
            users,
            pipo_id,
            pool,
            actor_id,
            synced: false,
        })
    }

    pub async fn run(&mut self) -> anyhow::Result<()> {
        let mut read_buf = BytesMut::new();
        let mut input_buses = StreamMap::new();
        for (channel_name, (_, channel)) in self.channels.iter() {
            input_buses.insert(
                channel_name.clone(),
                BroadcastStream::new(channel.subscribe()),
            );
        }
        self.connect()
            .await
            .context("Failed to connect to Mumble server")?;

        let mut timer = time::interval(Duration::from_secs(10));
        let mut last_read = time::Instant::now();
        loop {
            // Bytes of an incomplete frame stay in `read_buf` until the rest
            // arrives. `read_buf()` is cancel safe, so losing the race to
            // another branch drops nothing.
            read_buf.reserve(READ_CHUNK);
            tokio::select! {
                // `timeout_at()` tries the read before looking at the clock, so
                // data that arrived while another branch ran still counts.
                ret = time::timeout_at(
                    last_read + READ_TIMEOUT,
                    self.stream.as_mut().unwrap().read_buf(&mut read_buf),
                ) => {
                    let ret = ret.map_err(|_| {
                        anyhow!("Nothing received from Mumble server for {:?}", READ_TIMEOUT)
                    })?;
                    match ret {
                        Ok(ret) => {
                            last_read = time::Instant::now();
                            if ret == 0 {
                                return Err(anyhow!("Mumble server closed the connection"));
                            }
                            while let Some(message) = split_frame(&mut read_buf)? {
                                self.handle_protobuf_message(&message).await.with_context(|| {
                                    format!("Failed to handle Mumble message type {}",
                                            read_be_u16(&message[..2]))
                                })?;
                            }
                        },
                        Err(e) => {
                            return Err(anyhow::Error::new(e)
                                .context("Error reading from Mumble socket"));
                        }
                    }
                }
                _ = timer.tick() => {
                    self.send_ping().await?;
                }
                Some((channel, message)) = tokio_stream::StreamExt::next(&mut input_buses) => {
                    let Some(message) = crate::trace_recv(TRANSPORT_NAME, self.transport_id, &channel, message) else {
                        continue;
                    };
                    match self.handle_pipo_message(&channel, message).await {
                        Ok(_) => (),
                        // The connection is no longer usable.
                        Err(e) if e.is::<WriteFailed>() => return Err(e),
                        Err(e) => {
                            eprintln!("Error handling PIPO Message: {}", e);
                        }
                    }
                }
            }
        }
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        eprintln!("Connecting...");
        let mut root_store = RootCertStore::empty();
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let config;
        if let Some(path) = self.server_cert.as_ref() {
            let mut file = File::open(path).await?;
            file.seek(SeekFrom::End(0)).await?;
            let len = file.stream_position().await? as usize;
            file.seek(SeekFrom::Start(0)).await?;
            let mut cert = vec![0; len];
            let mut bytes_read = 0;
            while bytes_read < len {
                bytes_read += file.read(&mut cert[bytes_read..]).await?;
            }
            let cert = CertificateDer::from(cert);
            root_store.add(cert.clone())?;
            config = ClientConfig::builder()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(MumbleCertVerifier::new(cert)))
                .with_no_client_auth();
        } else if self.allow_self_signed_cert {
            eprintln!("Warning: not verifying the Mumble server's certificate.");
            config = ClientConfig::builder()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(MumbleCertVerifier::accept_any()))
                .with_no_client_auth();
        } else {
            config = ClientConfig::builder()
                .with_root_certificates(root_store)
                .with_no_client_auth();
        }
        let config = TlsConnector::from(Arc::new(config));
        let (hostname, port) = split_server_address(&self.server)?;
        // An IPv6 zone ID only matters for dialing; TLS names cannot carry one.
        let tls_name = hostname.split('%').next().unwrap_or(hostname);
        let dns_name = ServerName::try_from(tls_name.to_string())?;
        let mut stream = time::timeout(CONNECT_TIMEOUT, async {
            let socket = TcpStream::connect((hostname, port))
                .await
                .context("Failed to connect to the TCP socket")?;
            let stream = config.connect(dns_name, socket).await?;

            anyhow::Ok(stream)
        })
        .await
        .map_err(|_| anyhow!("Timed out connecting after {:?}", CONNECT_TIMEOUT))??;
        let mut message = mumble::Version::new();
        message.set_version(MUMBLE_VERSION);
        message.set_release(String::from("PIPO"));
        message.set_os(String::from("PIPO"));
        message.set_os_version(String::from("PIPO"));
        let mut version = vec![0, 0];
        version.extend_from_slice(&(message.compute_size() as u32).to_be_bytes());
        message.write_to_vec(&mut version)?;
        let mut message = mumble::Authenticate::new();
        message.set_username(self.nickname.as_ref().clone());
        if let Some(password) = self.password.as_ref() {
            message.set_password(password.clone());
        }
        let mut authenticate = vec![0, 2];
        authenticate.extend_from_slice(&(message.compute_size() as u32).to_be_bytes());
        message.write_to_vec(&mut authenticate)?;
        write_packet(&mut stream, &version).await?;
        write_packet(&mut stream, &authenticate).await?;
        self.stream = Some(stream);

        Ok(())
    }

    async fn handle_protobuf_message(&mut self, buffer: &[u8]) -> anyhow::Result<()> {
        const OFFSET: usize = 6;

        let length = read_be_u32(&buffer[2..6]) as usize;

        match read_be_u16(&buffer[..2]) {
            0 => {
                let message = mumble::Version::parse_from_bytes(&buffer[OFFSET..OFFSET + length])?;
                print_protobuf_message(&message);
            }
            1 => {
                // UDPTunnel: Ignored
                ()
            }
            2 => {
                let message =
                    mumble::Authenticate::parse_from_bytes(&buffer[OFFSET..OFFSET + length])?;
                print_protobuf_message(&message);
            }
            3 => {
                let message = mumble::Ping::parse_from_bytes(&buffer[OFFSET..OFFSET + length])?;
                print_protobuf_message(&message);
            }
            4 => {
                let message = mumble::Reject::parse_from_bytes(&buffer[OFFSET..OFFSET + length])?;
                print_protobuf_message(&message);
                return Err(anyhow!("Server rejected the connection."));
            }
            5 => {
                let message =
                    mumble::ServerSync::parse_from_bytes(&buffer[OFFSET..OFFSET + length])?;
                print_protobuf_message(&message);
                self.handle_server_sync_message(message).await?;
            }
            6 => {
                let message =
                    mumble::ChannelRemove::parse_from_bytes(&buffer[OFFSET..OFFSET + length])?;
                print_protobuf_message(&message);
                self.handle_channel_remove_message(message).await;
            }
            7 => {
                let message =
                    mumble::ChannelState::parse_from_bytes(&buffer[OFFSET..OFFSET + length])?;
                print_protobuf_message(&message);
                self.handle_channel_state_message(message).await?;
            }
            8 => {
                let message =
                    mumble::UserRemove::parse_from_bytes(&buffer[OFFSET..OFFSET + length])?;
                print_protobuf_message(&message);
                self.handle_user_remove_message(message).await;
            }
            9 => {
                let message =
                    mumble::UserState::parse_from_bytes(&buffer[OFFSET..OFFSET + length])?;
                print_protobuf_message(&message);
                self.handle_user_state_message(message).await;
            }
            10 => {
                let message = mumble::BanList::parse_from_bytes(&buffer[OFFSET..OFFSET + length])?;
                print_protobuf_message(&message);
            }
            11 => {
                let message =
                    mumble::TextMessage::parse_from_bytes(&buffer[OFFSET..OFFSET + length])?;
                print_protobuf_message(&message);
                let actor = message.actor();
                let channel_ids = message.channel_id.clone();
                if let Err(e) = self.handle_text_message_message(message).await {
                    eprintln!(
                        "Failed to relay TextMessage from actor {} to channel IDs {:?}: {:#}",
                        actor, channel_ids, e
                    );
                }
            }
            12 => {
                let message =
                    mumble::PermissionDenied::parse_from_bytes(&buffer[OFFSET..OFFSET + length])?;
                // Carries no message content, so it is safe to log whole.
                eprintln!("Mumble server denied a request: {:?}", message);
            }
            13 => {
                let message = mumble::ACL::parse_from_bytes(&buffer[OFFSET..length + OFFSET])?;
                print_protobuf_message(&message);
            }
            14 => {
                let message =
                    mumble::QueryUsers::parse_from_bytes(&buffer[OFFSET..OFFSET + length])?;
                print_protobuf_message(&message);
            }
            15 => {
                let message =
                    mumble::CryptSetup::parse_from_bytes(&buffer[OFFSET..OFFSET + length])?;
                print_protobuf_message(&message);
            }
            16 => {
                let message =
                    mumble::ContextActionModify::parse_from_bytes(&buffer[6..OFFSET + length])?;
                print_protobuf_message(&message);
            }
            17 => {
                let message =
                    mumble::ContextAction::parse_from_bytes(&buffer[OFFSET..OFFSET + length])?;
                print_protobuf_message(&message);
            }
            18 => {
                let message = mumble::UserList::parse_from_bytes(&buffer[OFFSET..OFFSET + length])?;
                print_protobuf_message(&message);
            }
            19 => {
                let message =
                    mumble::VoiceTarget::parse_from_bytes(&buffer[OFFSET..OFFSET + length])?;
                print_protobuf_message(&message);
            }
            20 => {
                let message =
                    mumble::PermissionQuery::parse_from_bytes(&buffer[OFFSET..OFFSET + length])?;
                print_protobuf_message(&message);
            }
            21 => {
                let message =
                    mumble::CodecVersion::parse_from_bytes(&buffer[OFFSET..OFFSET + length])?;
                print_protobuf_message(&message);
            }
            22 => {
                let message =
                    mumble::UserStats::parse_from_bytes(&buffer[OFFSET..OFFSET + length])?;
                print_protobuf_message(&message);
            }
            23 => {
                let message =
                    mumble::RequestBlob::parse_from_bytes(&buffer[OFFSET..OFFSET + length])?;
                print_protobuf_message(&message);
            }
            24 => {
                let message =
                    mumble::ServerConfig::parse_from_bytes(&buffer[OFFSET..OFFSET + length])?;
                print_protobuf_message(&message);
            }
            25 => {
                let message =
                    mumble::SuggestConfig::parse_from_bytes(&buffer[OFFSET..OFFSET + length])?;
                print_protobuf_message(&message);
            }
            // Message types we don't know about are ignored.
            _ => (),
        }

        Ok(())
    }

    async fn handle_server_sync_message(
        &mut self,
        message: mumble::ServerSync,
    ) -> anyhow::Result<()> {
        self.synced = true;
        let actor_id = match self.actor_id {
            Some(id) => id,
            None => return Ok(()),
        };
        let mut user = mumble::UserState::new();
        user.set_actor(actor_id);
        user.set_self_mute(true);
        user.set_self_deaf(true);
        user.listening_channel_add = self.channel_ids.keys().copied().collect::<Vec<u32>>();

        let packet = match build_packet(Payload::UserState as u16, &user) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("failed to build packet: {}", e);

                return Ok(());
            }
        };

        write_packet(self.stream.as_mut().unwrap(), &packet)
            .await
            .context("Failed to send PIPO's UserState to server")?;

        Ok(())
    }

    async fn handle_channel_state_message(
        &mut self,
        mut message: mumble::ChannelState,
    ) -> anyhow::Result<()> {
        let channel_id = message.channel_id();

        // Updates may be partial, so apply the new fields on top of the
        // stored state.
        let previous = self.channel_ids.remove(&channel_id);
        let newly_mapped = previous.is_none();
        if let Some(previous) = previous {
            let mut merged = (*previous).clone();
            (|| merged.merge_from_bytes(&message.write_to_bytes()?))().unwrap();
            message = merged;

            // The channel may have been renamed.
            self.unmap_channel(&previous);
        }

        if let Some(channel) = self.channels.get_mut(&message.name().to_string()) {
            let rc = Arc::new(message);

            channel.0 = Some(rc.clone());
            self.channel_ids.insert(channel_id, rc);

            // Channels known at ServerSync are listened to there.
            if newly_mapped && self.synced {
                self.listen_to(channel_id).await?;
            }
        }

        Ok(())
    }

    async fn listen_to(&mut self, channel_id: u32) -> anyhow::Result<()> {
        let Some(actor_id) = self.actor_id else {
            return Ok(());
        };
        let mut user = mumble::UserState::new();
        user.set_actor(actor_id);
        user.listening_channel_add = vec![channel_id];
        let packet = build_packet(Payload::UserState as u16, &user)?;

        write_packet(self.stream.as_mut().unwrap(), &packet)
            .await
            .context("Failed to send PIPO's listen request to server")?;

        Ok(())
    }

    async fn handle_channel_remove_message(&mut self, message: mumble::ChannelRemove) {
        if let Some(channel) = self.channel_ids.remove(&message.channel_id()) {
            self.unmap_channel(&channel);
        }
    }

    // Channel names are only unique among siblings, so leave the mapping alone
    // if it now refers to a different channel ID.
    fn unmap_channel(&mut self, state: &mumble::ChannelState) {
        if let Some(channel) = self.channels.get_mut(&state.name().to_string()) {
            if channel.0.as_ref().map(|c| c.channel_id()) == Some(state.channel_id()) {
                channel.0 = None;
            }
        }
    }

    async fn handle_user_state_message(&mut self, mut message: mumble::UserState) {
        // Use the session ID as the actor index because ???
        let session = message.session();

        // Updates are partial, so merge the update over the stored state.
        if let Some(mut user) = self.users.remove(&session) {
            // Merging appends repeated fields. These are one-off requests
            // rather than state, so don't accumulate them.
            user.temporary_access_tokens.clear();
            user.listening_channel_add.clear();
            user.listening_channel_remove.clear();

            (|| user.merge_from_bytes(&message.write_to_bytes()?))().unwrap();
            message = user;
        }

        self.users.insert(session, message);
        if let Some(user) = self.users.get(&session) {
            if user.name() == self.nickname.as_ref() {
                self.actor_id = Some(session);
            }
        }
    }

    async fn handle_user_remove_message(&mut self, message: mumble::UserRemove) {
        // Use the session ID as the actor index because ???
        let session = message.session();

        self.users.remove(&session);
    }

    async fn handle_text_message_message(
        &mut self,
        message: mumble::TextMessage,
    ) -> anyhow::Result<()> {
        let text = html::to_plain_text(message.message());
        if text.is_empty() {
            return Ok(());
        }

        for channel_id in message.channel_id.iter() {
            if let Some(channel) = self.channel_ids.get(&channel_id) {
                if let Some(bus) = self.channels.get(&channel.name().to_string()) {
                    let pipo_id = self.insert_into_messages_table().await?;
                    let username = self
                        .users
                        .get(&message.actor())
                        .ok_or(anyhow!("No user found for actor ID {}", message.actor()))?
                        .name()
                        .to_string();

                    let message = Message::Text {
                        sender: self.transport_id,
                        pipo_id,
                        transport: TRANSPORT_NAME.to_string(),
                        username,
                        avatar_url: None,
                        thread: None,
                        message: Some(text.clone()),
                        attachments: None,
                        is_edit: false,
                        irc_flag: false,
                    };

                    bus.1
                        .send(message)
                        .context(format!("Couldn't send message"))?;
                }
            }
        }

        Ok(())
    }

    async fn send_ping(&mut self) -> anyhow::Result<()> {
        let message = mumble::Ping::new();
        let packet = build_packet(Payload::Ping as u16, &message)?;
        write_packet(self.stream.as_mut().unwrap(), &packet).await?;

        Ok(())
    }

    async fn handle_pipo_message(&mut self, channel: &str, message: Message) -> anyhow::Result<()> {
        match message {
            Message::Action {
                sender,
                transport,
                username,
                message,
                attachments,
                is_edit,
                ..
            } => {
                if sender != self.transport_id {
                    self.handle_pipo_action_message(
                        &channel,
                        &transport,
                        &username,
                        message.as_deref(),
                        attachments,
                        is_edit,
                    )
                    .await
                    .context("Failed to send TextMessage to Mumble")?;
                }

                Ok(())
            }
            Message::Bot { sender, pipo_id, .. } => {
                // TODO
                if sender != self.transport_id {
                    crate::trace::event(
                        "outcome",
                        TRANSPORT_NAME,
                        Some(pipo_id),
                        crate::trace::DROPPED,
                        "Message::Bot is not relayed by Mumble",
                    );
                }
                Ok(())
            }
            Message::Delete { .. } => {
                // Not handled
                Ok(())
            }
            Message::Names {
                sender,
                transport: _,
                username,
                message,
            } => {
                // TODO
                Ok(())
            }
            Message::Pin { .. } => {
                // Not handled
                Ok(())
            }
            Message::Reaction { .. } => {
                // Not handled
                Ok(())
            }
            Message::Text {
                sender,
                transport,
                username,
                message,
                attachments,
                is_edit,
                ..
            } => {
                if sender != self.transport_id {
                    self.handle_pipo_text_message(
                        &channel,
                        &transport,
                        &username,
                        message.as_deref(),
                        attachments,
                        is_edit,
                    )
                    .await
                    .context("Failed to send TextMessage to Mumble")?;
                }

                Ok(())
            }
        }
    }

    async fn handle_pipo_action_message(
        &mut self,
        channel: &str,
        transport: &str,
        username: &str,
        message: Option<&str>,
        _attachments: Option<Vec<Attachment>>,
        is_edit: bool,
    ) -> anyhow::Result<()> {
        let message_text = format!(
            "{}<i>*{}!<font color=\"#3ae\"><b>{}</b></font> {}</i>",
            if is_edit { "<b>EDIT:</b> " } else { "" },
            html_escape::encode_text(&transport[..1].to_uppercase()),
            html_escape::encode_text(username),
            to_html(message.ok_or(anyhow!("Action Message contains no message"))?)
        );
        let actor_id = self
            .actor_id
            .ok_or(anyhow!("PIPO does not have an actor ID"))?;
        if let Some(channel_id) = (|| self.channels.get(&channel.to_string())?.0.as_ref())() {
            let mut message = mumble::TextMessage::new();
            message.set_actor(actor_id);
            message.channel_id = Vec::from([channel_id.channel_id()]);
            message.set_message(message_text);
            let packet = build_packet(Payload::TextMessage as u16, &message)?;
            write_packet(self.stream.as_mut().unwrap(), &packet).await?;

            return Ok(());
        }

        Err(anyhow!("Couldn't find channel ID for channel {}", channel))
    }

    async fn handle_pipo_text_message(
        &mut self,
        channel: &str,
        transport: &str,
        username: &str,
        message: Option<&str>,
        _attachments: Option<Vec<Attachment>>,
        is_edit: bool,
    ) -> anyhow::Result<()> {
        let message_text = format!(
            "{}!<font color=\"#3ae\"><b>{}</b></font>: {}{}",
            html_escape::encode_text(&transport[..1].to_uppercase()),
            html_escape::encode_text(username),
            if is_edit { "<b>EDIT:</b> " } else { "" },
            to_html(message.ok_or(anyhow!("TextMessage contains no message"))?)
        );
        let actor_id = self
            .actor_id
            .ok_or(anyhow!("PIPO does not have an actor ID"))?;
        if let Some(channel_id) = (|| self.channels.get(&channel.to_string())?.0.as_ref())() {
            let mut message = mumble::TextMessage::new();
            message.set_actor(actor_id);
            message.channel_id = Vec::from([channel_id.channel_id()]);
            message.set_message(message_text);
            let packet = build_packet(Payload::TextMessage as u16, &message)?;
            write_packet(self.stream.as_mut().unwrap(), &packet).await?;

            return Ok(());
        }

        Err(anyhow!("Couldn't find channel ID for channel {}", channel))
    }

    async fn insert_into_messages_table(&self) -> anyhow::Result<i64> {
        let conn = self
            .pool
            .get()
            .await
            .context("Couldn't get a database connection")?;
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
            Err(e) => Err(anyhow!("Interact Error: {}", e)),
        }
        .context("Couldn't insert into messages table")?;

        let ret = pipo_id;
        let mut pipo_id = self.pipo_id.lock().unwrap();
        *pipo_id += 1;
        if *pipo_id > 40000 {
            *pipo_id = 0
        }

        Ok(ret)
    }
}

/// Takes the first whole frame, header included, off the front of `buf`.
/// Returns `None` until all of it has arrived.
fn split_frame(buf: &mut BytesMut) -> anyhow::Result<Option<BytesMut>> {
    if buf.len() < HEADER_LEN {
        return Ok(None);
    }
    let length = read_be_u32(&buf[2..HEADER_LEN]) as usize;
    if length > MAX_PAYLOAD {
        return Err(anyhow!(
            "Mumble message type {} is too long: {} bytes (limit {})",
            read_be_u16(&buf[..2]),
            length,
            MAX_PAYLOAD
        ));
    }
    if buf.len() < HEADER_LEN + length {
        return Ok(None);
    }

    Ok(Some(buf.split_to(HEADER_LEN + length)))
}

fn read_be_u16(input: &[u8]) -> u16 {
    let (int_bytes, _) = input.split_at(std::mem::size_of::<u16>());
    u16::from_be_bytes(int_bytes.try_into().unwrap())
}

fn read_be_u32(input: &[u8]) -> u32 {
    let (int_bytes, _) = input.split_at(std::mem::size_of::<u32>());
    u32::from_be_bytes(int_bytes.try_into().unwrap())
}

fn print_protobuf_message<M: ProtobufMessage + std::fmt::Debug>(message: &M) {
    if cfg!(debug_assertions) {
        println!("{}: {:?}", M::NAME, message);
    }
}

/// Plain text as the HTML of a Mumble message.
fn to_html(text: &str) -> String {
    html_escape::encode_text(text)
        .replace("\r\n", "\n")
        .replace(['\n', '\r'], "<br />")
}

/// Whether `address` is an IPv6 address, with or without a zone ID.
fn is_ipv6(address: &str) -> bool {
    let address = match address.split_once('%') {
        // A colon after the '%' means a port follows the zone ID.
        Some((_, zone)) if zone.is_empty() || zone.contains(':') => return false,
        Some((address, _)) => address,
        None => address,
    };

    address.parse::<Ipv6Addr>().is_ok()
}

/// Split the configured server address into the host and port to dial.
///
/// Accepts `host`, `host:port`, a bare or bracketed IPv6 address, and
/// `[address]:port`. An unbracketed address whose last group can be read as a
/// port (`fd00::1:8080`) is read that way; bracket it to say otherwise.
fn split_server_address(server: &str) -> anyhow::Result<(&str, u16)> {
    let (host, port) = if let Some(rest) = server.strip_prefix('[') {
        let (host, rest) = rest
            .split_once(']')
            .with_context(|| format!("Missing ']' in server address '{}'", server))?;
        if rest.is_empty() {
            (host, None)
        } else {
            let port = rest
                .strip_prefix(':')
                .with_context(|| format!("Expected ':port' after ']' in '{}'", server))?;
            (host, Some(port))
        }
    } else {
        match server.rsplit_once(':') {
            Some((host, port))
                if !is_ipv6(server) || (is_ipv6(host) && port.parse::<u16>().is_ok()) =>
            {
                (host, Some(port))
            }
            _ => (server, None),
        }
    };
    let port = match port {
        Some(port) => port
            .parse()
            .with_context(|| format!("Invalid port in server address '{}'", server))?,
        None => DEFAULT_PORT,
    };

    Ok((host, port))
}

/// A write to the server failed or stalled, possibly part way through a packet,
/// so the connection cannot be used again.
#[derive(Debug)]
struct WriteFailed(std::io::Error);

impl std::fmt::Display for WriteFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for WriteFailed {}

// Writes the whole packet and flushes it, since the TLS stream buffers. Not
// cancel safe.
async fn write_packet<W: AsyncWrite + Unpin>(
    writer: &mut W,
    packet: &[u8],
) -> Result<(), WriteFailed> {
    let write = async {
        writer.write_all(packet).await?;
        writer.flush().await
    };
    match time::timeout(WRITE_TIMEOUT, write).await {
        Ok(result) => result.map_err(WriteFailed),
        Err(_) => Err(WriteFailed(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("Timed out writing to the server after {:?}", WRITE_TIMEOUT),
        ))),
    }
}

fn build_packet<M: ProtobufMessage>(typ: u16, message: &M) -> anyhow::Result<Vec<u8>> {
    let mut packet = Vec::new();

    packet.extend_from_slice(&typ.to_be_bytes());
    packet.extend_from_slice(&(message.compute_size() as u32).to_be_bytes());
    message.write_to_vec(&mut packet)?;

    Ok(packet)
}

#[cfg(test)]
mod integration_tests;
#[cfg(test)]
mod recovery_tests;
#[cfg(test)]
mod test_server;
#[cfg(test)]
mod tests;
