use std::{
    collections::HashSet,
    ffi::CString,
    fs::{self, File, OpenOptions},
    future::Future,
    io,
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
            net::SocketAddr,
        },
    },
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use serde::Serialize;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixSocket, UnixStream},
    sync::{broadcast, mpsc},
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

use super::{dto::PlayerDto, hub::ManagementHub, rpc::JSON_RPC_VERSION};
use crate::net::java::play::ChatError;

const SOCKET_NAME: &str = "events.sock";
const CHAT_SOCKET_NAME: &str = "discord-chat.sock";
const PLAYER_SNAPSHOT_SOCKET_NAME: &str = "players.sock";
const CONSOLE_COMMAND_SOCKET_NAME: &str = "console-command.sock";
const LISTEN_BACKLOG: u32 = 8;
pub(super) const LOCAL_EVENT_CAPACITY: usize = 64;
const MAX_PLAYER_NAME_BYTES: usize = 256;
const MAX_DEATH_MESSAGE_BYTES: usize = 512;
const MAX_ADVANCEMENT_ID_BYTES: usize = 256;
const MAX_ADVANCEMENT_TITLE_BYTES: usize = 128;
const MAX_COMMAND_BYTES: usize = 512;
const MAX_NATION_ACTION_TEXT_BYTES: usize = 256;
const MAX_NATION_ACTION_KIND_BYTES: usize = 64;
const COMMAND_ARGUMENTS_OMITTED: &str = " [arguments omitted]";
const MAX_FRAME_BYTES: usize = 2048;
const WRITE_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_CHAT_FRAME_BYTES: usize = 32 * 1024;
const MAX_CHAT_NAME_CHARS: usize = 16;
const MAX_CHAT_ROLE_BYTES: usize = 256;
const MAX_CHAT_MESSAGE_CHARS: usize = 2000;
const MAX_CONCURRENT_CHAT_PEERS: usize = 8;
const MAX_CONCURRENT_SNAPSHOT_PEERS: usize = 4;
const MAX_SNAPSHOT_PLAYERS: usize = 1024;
const MAX_SNAPSHOT_FRAME_BYTES: usize = 128;
const MAX_SNAPSHOT_NAME_BYTES: usize = 256;
const MAX_SNAPSHOT_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_CONSOLE_COMMAND_FRAME_BYTES: usize = 4096;
const MAX_CONSOLE_COMMAND_BYTES: usize = 2000;
const MAX_CONCURRENT_CONSOLE_COMMAND_PEERS: usize = 4;
const CONSOLE_COMMAND_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(2);
const INBOUND_CHAT_QUEUE_CAPACITY: usize = 64;
const PALE_GRADIENT_MIX: f32 = 0.65;
const DISCORD_BLURPLE: pumpkin_util::text::color::RGBColor =
    pumpkin_util::text::color::RGBColor::new(88, 101, 242);

#[derive(Clone)]
pub(super) enum LocalEvent {
    Notification(Notification),
    Gap,
}

#[derive(Clone, Serialize)]
pub(super) struct Notification {
    jsonrpc: &'static str,
    method: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<[EventParams; 1]>,
}

#[derive(Clone, Serialize)]
#[serde(untagged)]
enum EventParams {
    Player(PlayerDto),
    GlobalChat {
        id: Uuid,
        name: String,
        message: String,
    },
    NationChat {
        nation_id: u64,
        sender: String,
        message: String,
    },
    NationAction {
        nation: String,
        actor: String,
        action: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        target: Option<String>,
    },
    PlayerDeath {
        id: Uuid,
        name: String,
        message: String,
    },
    PlayerAdvancement {
        id: Uuid,
        name: String,
        advancement_id: String,
        title: String,
    },
    CommandDispatched {
        source: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<Uuid>,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        command: String,
    },
}

impl LocalEvent {
    pub(super) fn new(method: &'static str, player: Option<&PlayerDto>) -> Self {
        if player
            .and_then(|player| player.name.as_ref())
            .is_some_and(|name| name.len() > MAX_PLAYER_NAME_BYTES)
        {
            return Self::Gap;
        }

        Self::Notification(Notification {
            jsonrpc: JSON_RPC_VERSION,
            method,
            params: player.cloned().map(|player| [EventParams::Player(player)]),
        })
    }

    pub(super) fn global_chat(id: Uuid, name: &str, message: &str) -> Self {
        if !is_valid_player_name(name) || ChatError::validate_plain_text(message).is_err() {
            return Self::Gap;
        }

        Self::Notification(Notification {
            jsonrpc: JSON_RPC_VERSION,
            method: "pumpkin:notification/chat/global",
            params: Some([EventParams::GlobalChat {
                id,
                name: name.to_owned(),
                message: message.to_owned(),
            }]),
        })
    }

    pub(super) fn player_death(id: Uuid, name: &str, message: &str) -> Result<Self, &'static str> {
        if !is_valid_player_name(name) || !is_valid_event_text(message, MAX_DEATH_MESSAGE_BYTES) {
            return Err("invalid player death event");
        }

        Ok(Self::Notification(Notification {
            jsonrpc: JSON_RPC_VERSION,
            method: "pumpkin:notification/players/death",
            params: Some([EventParams::PlayerDeath {
                id,
                name: name.to_owned(),
                message: message.to_owned(),
            }]),
        }))
    }

    pub(super) fn player_advancement(
        id: Uuid,
        name: &str,
        advancement_id: &str,
        title: &str,
    ) -> Result<Self, &'static str> {
        if !is_valid_player_name(name)
            || !is_valid_event_text(advancement_id, MAX_ADVANCEMENT_ID_BYTES)
            || !is_valid_event_text(title, MAX_ADVANCEMENT_TITLE_BYTES)
        {
            return Err("invalid player advancement event");
        }

        Ok(Self::Notification(Notification {
            jsonrpc: JSON_RPC_VERSION,
            method: "pumpkin:notification/players/advancement",
            params: Some([EventParams::PlayerAdvancement {
                id,
                name: name.to_owned(),
                advancement_id: advancement_id.to_owned(),
                title: title.to_owned(),
            }]),
        }))
    }

    pub(super) fn player_command(
        id: Uuid,
        name: &str,
        command: &str,
    ) -> Result<Self, &'static str> {
        let command = command_summary(command).ok_or("invalid player command event")?;
        if !is_valid_player_name(name) {
            return Err("invalid player command event");
        }

        Ok(Self::Notification(Notification {
            jsonrpc: JSON_RPC_VERSION,
            method: "pumpkin:notification/commands/dispatched",
            params: Some([EventParams::CommandDispatched {
                source: "player",
                id: Some(id),
                name: Some(name.to_owned()),
                command,
            }]),
        }))
    }

    pub(super) fn console_command(command: &str) -> Result<Self, &'static str> {
        let command = command_summary(command).ok_or("invalid console command event")?;

        Ok(Self::Notification(Notification {
            jsonrpc: JSON_RPC_VERSION,
            method: "pumpkin:notification/commands/dispatched",
            params: Some([EventParams::CommandDispatched {
                source: "console",
                id: None,
                name: None,
                command,
            }]),
        }))
    }

    pub(super) fn nation_chat(
        nation_id: u64,
        sender: &str,
        message: &str,
    ) -> Result<Self, &'static str> {
        if sender.is_empty()
            || sender.len() > MAX_PLAYER_NAME_BYTES
            || sender.chars().any(char::is_control)
            || message.is_empty()
            || message.chars().count() > MAX_CHAT_MESSAGE_CHARS
            || message.chars().any(char::is_control)
        {
            return Err("invalid nation-chat event");
        }

        let notification = Notification {
            jsonrpc: JSON_RPC_VERSION,
            method: "pumpkin:notification/chat/nation",
            params: Some([EventParams::NationChat {
                nation_id,
                sender: sender.to_owned(),
                message: message.to_owned(),
            }]),
        };
        let encoded = serde_json::to_vec(&notification).map_err(|_| "invalid nation-chat event")?;
        if encoded.len() + 1 > MAX_FRAME_BYTES {
            return Err("nation-chat event exceeds local event frame limit");
        }
        Ok(Self::Notification(notification))
    }

    pub(super) fn nation_action(
        nation: &str,
        actor: &str,
        action: &str,
        target: Option<&str>,
    ) -> Result<Self, &'static str> {
        if !is_valid_event_text(nation, MAX_NATION_ACTION_TEXT_BYTES)
            || !is_valid_event_text(actor, MAX_NATION_ACTION_TEXT_BYTES)
            || !is_valid_event_text(action, MAX_NATION_ACTION_KIND_BYTES)
            || target
                .is_some_and(|target| !is_valid_event_text(target, MAX_NATION_ACTION_TEXT_BYTES))
        {
            return Err("invalid nation-action event");
        }

        let notification = Notification {
            jsonrpc: JSON_RPC_VERSION,
            method: "pumpkin:notification/nations/action",
            params: Some([EventParams::NationAction {
                nation: nation.to_owned(),
                actor: actor.to_owned(),
                action: action.to_owned(),
                target: target.map(str::to_owned),
            }]),
        };
        let encoded =
            serde_json::to_vec(&notification).map_err(|_| "invalid nation-action event")?;
        if encoded.len() + 1 > MAX_FRAME_BYTES {
            return Err("nation-action event exceeds local event frame limit");
        }
        Ok(Self::Notification(notification))
    }
}

fn is_valid_player_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_PLAYER_NAME_BYTES && !name.chars().any(char::is_control)
}

fn is_valid_event_text(text: &str, max_bytes: usize) -> bool {
    !text.is_empty()
        && text.len() <= max_bytes
        && !text
            .chars()
            .any(|character| character.is_control() || character == '§')
}

/// Reduces a dispatched command to its root token, dropping every argument.
///
/// Wrapper arguments can hold private text, for example `execute run nc <message>`,
/// so only the first whitespace-separated token is published.
fn command_summary(command: &str) -> Option<String> {
    let mut tokens = command.split_whitespace();
    let root = tokens.next()?;
    let summary = if tokens.next().is_some() {
        format!("{root}{COMMAND_ARGUMENTS_OMITTED}")
    } else {
        root.to_owned()
    };
    is_valid_command(&summary).then_some(summary)
}

fn is_valid_command(command: &str) -> bool {
    !command.is_empty()
        && command.len() <= MAX_COMMAND_BYTES
        && !command.chars().any(char::is_control)
}

pub struct LocalEventBridge {
    stop: CancellationToken,
    task: JoinHandle<()>,
}

impl LocalEventBridge {
    pub(crate) fn start(directory: &Path, hub: Arc<ManagementHub>) -> io::Result<Self> {
        // SAFETY: geteuid takes no arguments and reads the caller's credentials.
        let uid = unsafe { libc::geteuid() };
        let endpoint = Endpoint::bind(directory, uid, SOCKET_NAME)?;
        info!(
            "Local event bridge is listening at {:?}",
            directory.join(SOCKET_NAME)
        );
        let stop = CancellationToken::new();
        let shutdown = stop.clone();
        let task = tokio::spawn(async move {
            if let Err(err) = endpoint.serve(&hub, &shutdown).await {
                warn!("Local event bridge stopped: {err}");
            }
        });

        Ok(Self { stop, task })
    }

    pub(crate) async fn shutdown(mut self) {
        self.stop.cancel();
        if let Err(err) = (&mut self.task).await {
            warn!("Local event bridge task failed: {err}");
        }
    }
}

pub struct LocalChatBridge {
    stop: CancellationToken,
    task: JoinHandle<()>,
}

pub struct LocalPlayerSnapshotBridge {
    stop: CancellationToken,
    task: JoinHandle<()>,
}

pub struct LocalConsoleCommandBridge {
    stop: CancellationToken,
    task: JoinHandle<()>,
}

struct ConsoleCommandEndpoint {
    listener: UnixListener,
    entry: SocketEntry,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ConsoleCommandRequest {
    command: String,
}

#[derive(serde::Serialize)]
struct ConsoleCommandResponse {
    status: &'static str,
}

impl LocalConsoleCommandBridge {
    pub fn start(directory: &Path, server: Arc<crate::server::Server>) -> io::Result<Self> {
        // SAFETY: geteuid takes no arguments and reads the caller's credentials.
        let uid = unsafe { libc::geteuid() };
        let (listener, entry) = bind_endpoint(directory, uid, CONSOLE_COMMAND_SOCKET_NAME)?;
        info!(
            "Local console command bridge is listening at {:?}",
            directory.join(CONSOLE_COMMAND_SOCKET_NAME)
        );
        let stop = CancellationToken::new();
        let shutdown = stop.clone();
        let task = tokio::spawn(async move {
            if let Err(err) = serve_console_command_listener(
                ConsoleCommandEndpoint { listener, entry },
                shutdown,
                server,
            )
            .await
            {
                warn!("Local console command bridge stopped: {err}");
            }
        });
        Ok(Self { stop, task })
    }

    pub async fn shutdown(mut self) {
        self.stop.cancel();
        if let Err(err) = (&mut self.task).await {
            warn!("Local console command bridge task failed: {err}");
        }
    }
}

impl Drop for LocalConsoleCommandBridge {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve_console_command_listener(
    endpoint: ConsoleCommandEndpoint,
    stop: CancellationToken,
    server: Arc<crate::server::Server>,
) -> io::Result<()> {
    let ConsoleCommandEndpoint { listener, entry } = endpoint;
    let uid = entry.uid;
    let mut peers = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            () = stop.cancelled() => {
                let drain_peers = async {
                    while peers.join_next().await.is_some() {}
                };
                if timeout(CONSOLE_COMMAND_SHUTDOWN_GRACE, drain_peers)
                    .await
                    .is_err()
                {
                    peers.shutdown().await;
                }
                return Ok(());
            }
            Some(_) = peers.join_next(), if !peers.is_empty() => {}
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                if peer_matches(&stream, uid) {
                    if peers.len() >= MAX_CONCURRENT_CONSOLE_COMMAND_PEERS {
                        let mut stream = stream;
                        let _ = timeout(
                            WRITE_TIMEOUT,
                            stream.write_all(b"{\"status\":\"busy\"}\n"),
                        )
                        .await;
                        continue;
                    }
                    let server = server.clone();
                    let stop = stop.clone();
                    peers.spawn(async move {
                        serve_console_command_peer(stream, server, stop).await;
                    });
                }
            }
        }
    }
}

async fn serve_console_command_peer(
    mut stream: UnixStream,
    server: Arc<crate::server::Server>,
    stop: CancellationToken,
) {
    let frame = tokio::select! {
        biased;
        () = stop.cancelled() => return,
        frame = timeout(Duration::from_secs(2), read_console_command_frame(&mut stream)) => frame,
    };
    let status = match frame {
        Ok(Ok(Some(frame))) => match parse_console_command(&frame) {
            Some(command) => {
                let command_server = server.clone();
                match process_after_console_admission(
                    &mut stream,
                    &stop,
                    server.console_command_lock.lock(),
                    |guard| async move {
                        let _guard = guard;
                        crate::process_console_command_locked(&command_server, &command).await
                    },
                )
                .await
                {
                    Some(true) => "accepted",
                    Some(false) | None => "invalid",
                }
            }
            None => "invalid",
        },
        _ => "invalid",
    };
    let response = ConsoleCommandResponse { status };
    if let Ok(mut bytes) = serde_json::to_vec(&response) {
        bytes.push(b'\n');
        let _ = timeout(WRITE_TIMEOUT, stream.write_all(&bytes)).await;
    }
}

async fn process_after_console_admission<A, F, Fut, T, R>(
    stream: &mut UnixStream,
    stop: &CancellationToken,
    admission: A,
    process: F,
) -> Option<R>
where
    A: Future<Output = T>,
    F: FnOnce(T) -> Fut,
    Fut: Future<Output = R>,
{
    let admission = tokio::select! {
        biased;
        () = stop.cancelled() => return None,
        _ = wait_for_console_peer_close(stream) => return None,
        admission = admission => admission,
    };
    Some(process(admission).await)
}

async fn wait_for_console_peer_close(stream: &mut UnixStream) {
    let mut byte = [0];
    let _ = stream.read(&mut byte).await;
}

async fn read_console_command_frame(stream: &mut UnixStream) -> io::Result<Option<Vec<u8>>> {
    let mut frame = Vec::with_capacity(MAX_CONSOLE_COMMAND_FRAME_BYTES);
    loop {
        let mut byte = [0];
        match stream.read(&mut byte).await? {
            0 => return Ok(None),
            _ if byte[0] == b'\n' => return Ok(Some(frame)),
            _ if frame.len() == MAX_CONSOLE_COMMAND_FRAME_BYTES - 1 => return Ok(None),
            _ => frame.push(byte[0]),
        }
    }
}

fn parse_console_command(frame: &[u8]) -> Option<String> {
    if frame.len() >= MAX_CONSOLE_COMMAND_FRAME_BYTES {
        return None;
    }
    let request: ConsoleCommandRequest = serde_json::from_slice(frame).ok()?;
    if request.command.len() > MAX_CONSOLE_COMMAND_BYTES
        || request.command.chars().any(char::is_control)
    {
        return None;
    }
    let command = request.command.trim();
    if command.is_empty() {
        return None;
    }
    Some(command.to_owned())
}

impl LocalPlayerSnapshotBridge {
    pub fn start(directory: &Path, server: Arc<crate::server::Server>) -> io::Result<Self> {
        // SAFETY: geteuid takes no arguments and reads the caller's credentials.
        let uid = unsafe { libc::geteuid() };
        let (listener, entry) = bind_endpoint(directory, uid, PLAYER_SNAPSHOT_SOCKET_NAME)?;
        info!(
            "Local player snapshot bridge is listening at {:?}",
            directory.join(PLAYER_SNAPSHOT_SOCKET_NAME)
        );
        let stop = CancellationToken::new();
        let shutdown = stop.clone();
        let task = tokio::spawn(async move {
            if let Err(err) = serve_snapshot_listener(listener, entry, shutdown, server).await {
                warn!("Local player snapshot bridge stopped: {err}");
            }
        });
        Ok(Self { stop, task })
    }

    pub async fn shutdown(mut self) {
        self.stop.cancel();
        if let Err(err) = (&mut self.task).await {
            warn!("Local player snapshot bridge task failed: {err}");
        }
    }
}

impl Drop for LocalPlayerSnapshotBridge {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve_snapshot_listener(
    listener: UnixListener,
    entry: SocketEntry,
    stop: CancellationToken,
    server: Arc<crate::server::Server>,
) -> io::Result<()> {
    let uid = entry.uid;
    let mut peers = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            () = stop.cancelled() => {
                peers.shutdown().await;
                return Ok(());
            }
            Some(_) = peers.join_next(), if !peers.is_empty() => {}
            accepted = listener.accept(), if peers.len() < MAX_CONCURRENT_SNAPSHOT_PEERS => {
                let (stream, _) = accepted?;
                if peer_matches(&stream, uid) {
                    let server = server.clone();
                    peers.spawn(async move { serve_snapshot_peer(stream, server).await; });
                }
            }
        }
    }
}

async fn serve_snapshot_peer(mut stream: UnixStream, server: Arc<crate::server::Server>) {
    let result = timeout(SNAPSHOT_TIMEOUT, async {
        let request = read_snapshot_frame(&mut stream).await?;
        if request.as_deref() != Some(br#"{"op":"snapshot"}"#) {
            return write_snapshot_error(&mut stream, "invalid_request").await;
        }
        let players = match snapshot_players(&server) {
            Ok(players) => players,
            Err(error) => return write_snapshot_error(&mut stream, error).await,
        };
        let response = SnapshotResponse { players };
        let mut bytes = serde_json::to_vec(&response)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        bytes.push(b'\n');
        stream.write_all(&bytes).await
    })
    .await;
    if !matches!(result, Ok(Ok(()))) {
        let _ = stream.shutdown().await;
    }
}

fn snapshot_players(server: &crate::server::Server) -> Result<Vec<SnapshotPlayer>, &'static str> {
    let mut players = Vec::with_capacity(MAX_SNAPSHOT_PLAYERS);
    let mut seen = HashSet::with_capacity(MAX_SNAPSHOT_PLAYERS);
    let mut response_bytes = br#"{"players":[]}"#.len() + 1;
    for world in server.worlds.load().iter() {
        for player in world.players.load().iter() {
            if matches!(
                player.client.as_ref(),
                crate::net::ClientPlatform::SimulatedPlayer(_)
            ) {
                continue;
            }
            let name = &player.gameprofile.name;
            validate_snapshot_name(name)?;
            if seen.contains(&player.gameprofile.id) {
                continue;
            }
            if players.len() == MAX_SNAPSHOT_PLAYERS {
                return Err("too_many_players");
            }
            response_bytes = add_snapshot_entry_bytes(
                response_bytes,
                snapshot_entry_bytes(name),
                !players.is_empty(),
            )?;
            push_snapshot_player(&mut players, &mut seen, name.clone(), player.gameprofile.id)
                .map_err(|()| "too_many_players")?;
        }
    }
    Ok(players)
}

fn validate_snapshot_name(name: &str) -> Result<(), &'static str> {
    if name.len() > MAX_SNAPSHOT_NAME_BYTES {
        Err("player_name_too_long")
    } else {
        Ok(())
    }
}

fn add_snapshot_entry_bytes(
    current: usize,
    entry_bytes: usize,
    has_previous: bool,
) -> Result<usize, &'static str> {
    current
        .checked_add(entry_bytes)
        .and_then(|bytes| bytes.checked_add(usize::from(has_previous)))
        .filter(|bytes| *bytes <= MAX_SNAPSHOT_RESPONSE_BYTES)
        .ok_or("response_too_large")
}

fn snapshot_entry_bytes(name: &str) -> usize {
    let escaped_name_bytes = name
        .chars()
        .map(|character| match character {
            '"' | '\\' => 2,
            '\u{0008}' | '\u{0009}' | '\u{000a}' | '\u{000c}' | '\u{000d}' => 2,
            '\u{0000}'..='\u{001f}' => 6,
            _ => character.len_utf8(),
        })
        .sum::<usize>();
    br#"{"name":"","uuid":""}"#.len() + escaped_name_bytes + Uuid::nil().to_string().len()
}

fn push_snapshot_player(
    players: &mut Vec<SnapshotPlayer>,
    seen: &mut HashSet<Uuid>,
    name: String,
    uuid: Uuid,
) -> Result<(), ()> {
    if seen.contains(&uuid) {
        return Ok(());
    }
    if players.len() == MAX_SNAPSHOT_PLAYERS {
        return Err(());
    }
    seen.insert(uuid);
    players.push(SnapshotPlayer { name, uuid });
    Ok(())
}

async fn read_snapshot_frame(stream: &mut UnixStream) -> io::Result<Option<Vec<u8>>> {
    let mut frame = Vec::with_capacity(MAX_SNAPSHOT_FRAME_BYTES);
    loop {
        let mut byte = [0];
        match stream.read(&mut byte).await? {
            0 => return Ok(None),
            _ if byte[0] == b'\n' => return Ok(Some(frame)),
            _ if frame.len() == MAX_SNAPSHOT_FRAME_BYTES => return Ok(None),
            _ => frame.push(byte[0]),
        }
    }
}

async fn write_snapshot_error(stream: &mut UnixStream, error: &str) -> io::Result<()> {
    stream
        .write_all(format!("{{\"error\":\"{error}\"}}\n").as_bytes())
        .await
}

#[derive(Serialize)]
struct SnapshotResponse {
    players: Vec<SnapshotPlayer>,
}

#[derive(Serialize)]
struct SnapshotPlayer {
    name: String,
    uuid: Uuid,
}

impl LocalChatBridge {
    pub fn start(directory: &Path, server: Arc<crate::server::Server>) -> io::Result<Self> {
        // SAFETY: geteuid takes no arguments and reads the caller's credentials.
        let uid = unsafe { libc::geteuid() };
        let (listener, entry) = bind_endpoint(directory, uid, CHAT_SOCKET_NAME)?;
        info!(
            "Local Discord chat bridge is listening at {:?}",
            directory.join(CHAT_SOCKET_NAME)
        );
        let stop = CancellationToken::new();
        let shutdown = stop.clone();
        let task = tokio::spawn(async move {
            let deliver = move |chat| deliver_chat(&server, &chat);
            if let Err(err) = serve_chat_listener(listener, entry.uid, shutdown, deliver).await {
                warn!("Local Discord chat bridge stopped: {err}");
            }
        });
        Ok(Self { stop, task })
    }

    pub async fn shutdown(mut self) {
        self.stop.cancel();
        if let Err(err) = (&mut self.task).await {
            warn!("Local Discord chat bridge task failed: {err}");
        }
    }
}

impl Drop for LocalChatBridge {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve_chat_listener<D>(
    listener: UnixListener,
    uid: u32,
    stop: CancellationToken,
    deliver: D,
) -> io::Result<()>
where
    D: Fn(InboundChat) + Send + Sync + 'static,
{
    let (sender, mut receiver) = mpsc::channel(INBOUND_CHAT_QUEUE_CAPACITY);
    let mut peers = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            () = stop.cancelled() => {
                peers.shutdown().await;
                return Ok(());
            }
            Some(_) = peers.join_next(), if !peers.is_empty() => {}
            accepted = listener.accept(), if peers.len() < MAX_CONCURRENT_CHAT_PEERS => {
                let (stream, _) = accepted?;
                if peer_matches(&stream, uid) {
                    peers.spawn(serve_chat_peer(stream, sender.clone()));
                }
            }
            Some(chat) = receiver.recv() => {
                deliver(chat);
            }
        }
    }
}

async fn serve_chat_peer(stream: UnixStream, sender: mpsc::Sender<InboundChat>) {
    if let Ok(Ok(Some(frame))) = timeout(Duration::from_secs(2), read_chat_frame(stream)).await
        && let Ok(chat) = serde_json::from_slice::<InboundChat>(&frame)
        && chat.is_valid()
    {
        // The bounded queue's successful enqueue order is the serialized delivery order.
        let _ = sender.send(chat.normalize_newlines()).await;
    }
}

fn deliver_chat(server: &crate::server::Server, chat: &InboundChat) {
    for world in server.worlds.load().iter() {
        for player in world.players.load().iter() {
            let config = player.config.load();
            let locale = config.locale.as_str();
            if let Some(component) = chat.to_component(discord_prefix(locale)) {
                player.send_system_message(&component);
            }
        }
    }
}

const fn discord_prefix(locale: &str) -> &'static str {
    if locale.eq_ignore_ascii_case("ko_kr") {
        "디스코드"
    } else {
        "Discord"
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct InboundChat {
    display_name: String,
    role_name: String,
    role_color: String,
    message: String,
}

impl InboundChat {
    fn is_valid(&self) -> bool {
        !self.display_name.is_empty()
            && self.display_name.chars().count() <= MAX_CHAT_NAME_CHARS
            && !self
                .display_name
                .chars()
                .any(|c| (c.is_control() && c != '\r' && c != '\n') || c == '§')
            && !self.role_name.is_empty()
            && self.role_name.len() <= MAX_CHAT_ROLE_BYTES
            && !self
                .role_name
                .chars()
                .any(|c| (c.is_control() && c != '\r' && c != '\n') || c == '§')
            && self.message.chars().count() <= MAX_CHAT_MESSAGE_CHARS
            && !self
                .message
                .chars()
                .any(|c| (c.is_control() && c != '\r' && c != '\n') || c == '§')
            && parse_role_color(&self.role_color).is_some()
    }

    fn normalize_newlines(mut self) -> Self {
        for field in [
            &mut self.display_name,
            &mut self.role_name,
            &mut self.message,
        ] {
            if field.contains(['\r', '\n']) {
                *field = field
                    .chars()
                    .map(|character| {
                        if matches!(character, '\r' | '\n') {
                            ' '
                        } else {
                            character
                        }
                    })
                    .collect();
            }
        }
        self
    }

    fn to_component(&self, prefix: &'static str) -> Option<pumpkin_util::text::TextComponent> {
        use pumpkin_util::text::TextComponent;

        let role_rgb = parse_role_color(&self.role_color)?;
        let pale_role_rgb = pale_endpoint(role_rgb);
        let role_and_brackets = format!("[{}]", self.role_name);
        let prefix = TextComponent::text(prefix)
            .color_rgb(DISCORD_BLURPLE)
            .bold();
        Some(
            TextComponent::empty()
                .add_child(prefix)
                .add_child(TextComponent::text(" "))
                .add_child(
                    TextComponent::text(role_and_brackets).gradient(&[role_rgb, pale_role_rgb]),
                )
                .add_child(TextComponent::text(" "))
                .add_child(TextComponent::text(self.display_name.clone()))
                .add_child(TextComponent::text(": "))
                .add_child(TextComponent::text(self.message.clone())),
        )
    }
}

fn pale_endpoint(
    color: pumpkin_util::text::color::RGBColor,
) -> pumpkin_util::text::color::RGBColor {
    use pumpkin_util::text::color::RGBColor;

    let pale =
        |channel: u8| (f32::from(channel) + (255.0 - f32::from(channel)) * PALE_GRADIENT_MIX) as u8;
    RGBColor::new(pale(color.red), pale(color.green), pale(color.blue))
}

fn parse_role_color(value: &str) -> Option<pumpkin_util::text::color::RGBColor> {
    let hex = value.strip_prefix('#')?;
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    Some(pumpkin_util::text::color::RGBColor::new(
        u8::from_str_radix(&hex[0..2], 16).ok()?,
        u8::from_str_radix(&hex[2..4], 16).ok()?,
        u8::from_str_radix(&hex[4..6], 16).ok()?,
    ))
}

async fn read_chat_frame(mut stream: UnixStream) -> io::Result<Option<Vec<u8>>> {
    let mut frame = Vec::with_capacity(MAX_CHAT_FRAME_BYTES);
    loop {
        let mut byte = [0];
        match stream.read(&mut byte).await? {
            0 => return Ok(None),
            _ if byte[0] == b'\n' => return Ok(Some(frame)),
            _ if frame.len() == MAX_CHAT_FRAME_BYTES => return Ok(None),
            _ => frame.push(byte[0]),
        }
    }
}

fn bind_endpoint(
    directory: &Path,
    uid: u32,
    socket_name: &str,
) -> io::Result<(UnixListener, SocketEntry)> {
    SocketAddr::from_pathname(directory.join(socket_name))?;
    let directory = private_directory(directory, uid)?;
    let (socket, staged) = bind_staged(&directory, socket_name)?;
    let mut entry = SocketEntry::capture(directory, staged, uid).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("unverified staging socket left untouched: {err}"),
        )
    })?;
    fs::set_permissions(fd_path(&entry.inode), fs::Permissions::from_mode(0o600))?;
    let listener = socket.listen(LISTEN_BACKLOG)?;
    entry.publish(socket_name)?;
    Ok((listener, entry))
}

impl Drop for LocalEventBridge {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Endpoint {
    listener: UnixListener,
    entry: SocketEntry,
}

impl Endpoint {
    fn bind(directory: &Path, uid: u32, socket_name: &str) -> io::Result<Self> {
        let (listener, entry) = bind_endpoint(directory, uid, socket_name)?;
        Ok(Self { listener, entry })
    }

    async fn serve(self, hub: &ManagementHub, stop: &CancellationToken) -> io::Result<()> {
        let Self { listener, entry } = self;
        loop {
            let (stream, _) = tokio::select! {
                biased;
                () = stop.cancelled() => return Ok(()),
                result = listener.accept() => result?,
            };
            if !peer_matches(&stream, entry.uid) {
                continue;
            }
            let mut events = hub.subscribe_local();
            if serve_peer(stream, &listener, &mut events, stop).await? {
                return Ok(());
            }
        }
    }
}

fn peer_matches(stream: &UnixStream, uid: u32) -> bool {
    stream.peer_cred().is_ok_and(|cred| cred.uid() == uid)
}

async fn serve_peer(
    mut stream: UnixStream,
    listener: &UnixListener,
    events: &mut broadcast::Receiver<LocalEvent>,
    stop: &CancellationToken,
) -> io::Result<bool> {
    let mut byte = [0];
    loop {
        tokio::select! {
            biased;
            () = stop.cancelled() => {
                let _ = timeout(WRITE_TIMEOUT, async {
                    for _ in 0..LOCAL_EVENT_CAPACITY {
                        let Ok(event) = events.try_recv() else { break };
                        if !write_event(&mut stream, &event).await {
                            break;
                        }
                    }
                }).await;
                return Ok(true);
            }
            // A byte or EOF ends the connection; there is no inbound protocol.
            _ = stream.read(&mut byte) => return Ok(false),
            event = events.recv() => {
                let Ok(event) = event else { return Ok(false) };
                if !write_event(&mut stream, &event).await {
                    return Ok(false);
                }
            }
            excess = listener.accept() => drop(excess?),
        }
    }
}

async fn write_event(stream: &mut UnixStream, event: &LocalEvent) -> bool {
    let LocalEvent::Notification(event) = event else {
        return false;
    };
    let mut frame = [0; MAX_FRAME_BYTES];
    let mut payload = &mut frame[..MAX_FRAME_BYTES - 1];
    if serde_json::to_writer(&mut payload, event).is_err() {
        return false;
    }
    let len = MAX_FRAME_BYTES - 1 - payload.len();
    frame[len] = b'\n';
    matches!(
        timeout(WRITE_TIMEOUT, stream.write_all(&frame[..=len])).await,
        Ok(Ok(()))
    )
}

fn open_path(path: &Path, flags: i32) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW | flags)
        .open(path)
}

fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn bind_staged(directory: &File, socket_name: &str) -> io::Result<(UnixSocket, PathBuf)> {
    // Do not occupy the client pathname until the socket can be safely cleaned up.
    let path = fd_path(directory).join(format!(
        ".{socket_name}-{:016x}.sock",
        rand::random::<u64>()
    ));
    let socket = UnixSocket::new_stream()?;
    socket.bind(&path)?;
    Ok((socket, path))
}

fn private_directory(path: &Path, uid: u32) -> io::Result<File> {
    let mut components = path.components().peekable();
    if components.next() != Some(Component::RootDir) || components.peek().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "local event directory must be an absolute non-root path",
        ));
    }
    let mut directory = open_path(Path::new("/"), libc::O_DIRECTORY)?;
    while let Some(component) = components.next() {
        let metadata = directory.metadata()?;
        // Sticky directories protect the next component once its trusted owner is verified.
        if (metadata.uid() != 0 && metadata.uid() != uid)
            || (metadata.mode() & 0o022 != 0 && metadata.mode() & libc::S_ISVTX == 0)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "local event directory has an untrusted ancestor",
            ));
        }
        let Component::Normal(name) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "local event directory cannot contain parent traversal",
            ));
        };
        directory = open_path(&fd_path(&directory).join(name), libc::O_DIRECTORY)?;
    }
    if !has_private_mode(&directory, uid)? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "local event directory must be owned by Pumpkin's effective UID with mode 0700",
        ));
    }
    Ok(directory)
}

fn has_private_mode(directory: &File, uid: u32) -> io::Result<bool> {
    let metadata = directory.metadata()?;
    Ok(metadata.uid() == uid && metadata.mode() & 0o7777 == 0o700)
}

struct SocketEntry {
    directory: File,
    inode: File,
    path: PathBuf,
    uid: u32,
    identity: (u64, u64),
}

impl SocketEntry {
    fn capture(directory: File, path: PathBuf, uid: u32) -> io::Result<Self> {
        // Pin the inode so its identity cannot be reused between capture and cleanup.
        let inode = open_path(&path, 0)?;
        let metadata = inode.metadata()?;
        if !metadata.file_type().is_socket() || metadata.uid() != uid {
            return Err(io::Error::other(
                "local event endpoint is not a socket owned by Pumpkin",
            ));
        }
        Ok(Self {
            directory,
            inode,
            path,
            uid,
            identity: (metadata.dev(), metadata.ino()),
        })
    }

    fn publish(&mut self, socket_name: &str) -> io::Result<()> {
        let published = fd_path(&self.directory).join(socket_name);
        let source = CString::new(fd_path(&self.inode).as_os_str().as_bytes())?;
        let destination = CString::new(socket_name)?;
        // SAFETY: The C strings and the pinned socket and directory fds live through the call.
        // Following the procfs link publishes the captured inode, not a new lookup of its name.
        let result = unsafe {
            libc::linkat(
                libc::AT_FDCWD,
                source.as_ptr(),
                self.directory.as_raw_fd(),
                destination.as_ptr(),
                libc::AT_SYMLINK_FOLLOW,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        let staged = std::mem::replace(&mut self.path, published);
        self.unlink_if_owned(&staged);
        Ok(())
    }

    fn unlink_if_owned(&self, path: &Path) {
        if matches!(has_private_mode(&self.directory, self.uid), Ok(true))
            && let Ok(current) = fs::symlink_metadata(path)
            && self.identity == (current.dev(), current.ino())
            && let Err(err) = fs::remove_file(path)
        {
            warn!("Failed to remove local event socket: {err}");
        }
    }
}

impl Drop for SocketEntry {
    fn drop(&mut self) {
        self.unlink_if_owned(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        os::unix::fs::symlink,
        sync::atomic::{AtomicBool, Ordering},
    };

    use pumpkin_config::{AdvancedConfiguration, BasicConfiguration};
    use tempfile::{Builder, TempDir};
    use tokio::io::{AsyncBufReadExt, BufReader};

    use super::*;
    use crate::net::management::hub::ManagementSettings;

    fn private_tempdir() -> TempDir {
        Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap()
    }

    fn hub() -> Arc<ManagementHub> {
        let advanced = AdvancedConfiguration::default();
        Arc::new(ManagementHub::new(Arc::new(ManagementSettings::new(
            &BasicConfiguration::default(),
            &advanced,
            &advanced.networking.management,
        ))))
    }

    #[tokio::test]
    async fn disconnected_console_peer_cancels_admission_wait() {
        struct DropMarker(Arc<AtomicBool>);

        impl Drop for DropMarker {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let (mut server, client) = UnixStream::pair().unwrap();
        let dropped = Arc::new(AtomicBool::new(false));
        let marker = DropMarker(dropped.clone());
        let process = async move {
            let _marker = marker;
            std::future::pending::<bool>().await
        };
        let stop = CancellationToken::new();
        let task_stop = stop.clone();
        let task = tokio::spawn(async move {
            process_after_console_admission(
                &mut server,
                &task_stop,
                std::future::pending::<()>(),
                |_| process,
            )
            .await
        });

        drop(client);

        assert_eq!(task.await.unwrap(), None);
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn disconnect_during_command_event_does_not_cancel_processing() {
        let (mut server, client) = UnixStream::pair().unwrap();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
        let stop = CancellationToken::new();
        let task_stop = stop.clone();
        let task = tokio::spawn(async move {
            process_after_console_admission(
                &mut server,
                &task_stop,
                std::future::ready(()),
                |_| async move {
                    let _ = started_tx.send(());
                    let _ = finish_rx.await;
                    true
                },
            )
            .await
        });

        started_rx.await.unwrap();
        drop(client);
        stop.cancel();
        finish_tx.send(()).unwrap();
        assert_eq!(task.await.unwrap(), Some(true));
    }

    #[test]
    fn console_command_protocol_validates_bounded_plain_commands() {
        assert_eq!(
            parse_console_command(br#"{"command":"say hello"}"#).as_deref(),
            Some("say hello")
        );
        assert!(parse_console_command(br#"{"command":"say\nhello"}"#).is_none());
        assert!(parse_console_command(br#"{"command":"say hello","extra":true}"#).is_none());
        assert!(parse_console_command(br#"{"command":"  "}"#).is_none());
        let too_long = format!(
            r#"{{"command":"{}"}}"#,
            "x".repeat(MAX_CONSOLE_COMMAND_BYTES + 1)
        );
        assert!(parse_console_command(too_long.as_bytes()).is_none());
        let oversized = format!(
            r#"{{"command":"x"}}{}"#,
            " ".repeat(MAX_CONSOLE_COMMAND_FRAME_BYTES)
        );
        assert!(parse_console_command(oversized.as_bytes()).is_none());
    }

    #[tokio::test]
    async fn console_command_endpoint_keeps_its_socket_entry_until_shutdown() {
        let directory = private_tempdir();
        // SAFETY: geteuid takes no arguments and reads the caller's credentials.
        let uid = unsafe { libc::geteuid() };
        let (listener, entry) =
            bind_endpoint(directory.path(), uid, CONSOLE_COMMAND_SOCKET_NAME).unwrap();
        let endpoint = ConsoleCommandEndpoint { listener, entry };
        let socket = directory.path().join(CONSOLE_COMMAND_SOCKET_NAME);
        let stop = CancellationToken::new();
        let shutdown = stop.clone();
        let task = tokio::spawn(async move {
            let ConsoleCommandEndpoint { listener, entry } = endpoint;
            let _listener = listener;
            let _entry = entry;
            shutdown.cancelled().await;
        });

        assert!(UnixStream::connect(&socket).await.is_ok());
        stop.cancel();
        task.await.unwrap();
        assert!(!socket.exists());
    }

    #[tokio::test]
    async fn refuses_untrusted_paths_and_preserves_other_socket_entries() {
        let base = private_tempdir();
        let directory = private_tempdir();
        let hub = hub();
        let alias = base.path().join("alias");
        symlink(directory.path(), &alias).unwrap();
        assert!(LocalEventBridge::start(&alias, hub.clone()).is_err());
        assert!(!directory.path().join(SOCKET_NAME).exists());

        let child = base.path().join("child");
        fs::create_dir(&child).unwrap();
        fs::set_permissions(&child, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(base.path(), fs::Permissions::from_mode(0o770)).unwrap();
        assert!(LocalEventBridge::start(&child, hub.clone()).is_err());
        fs::set_permissions(base.path(), fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&child, fs::Permissions::from_mode(0o750)).unwrap();
        assert!(LocalEventBridge::start(&child, hub.clone()).is_err());

        let socket = directory.path().join(SOCKET_NAME);
        let foreign = directory.path().join("foreign");
        let _foreign_listener = UnixListener::bind(&foreign).unwrap();
        symlink(&foreign, &socket).unwrap();
        assert!(LocalEventBridge::start(directory.path(), hub.clone()).is_err());
        assert_eq!(fs::read_link(&socket).unwrap(), foreign);
        fs::remove_file(&socket).unwrap();

        let bridge = LocalEventBridge::start(directory.path(), hub.clone()).unwrap();
        assert_eq!(fs::symlink_metadata(&socket).unwrap().mode() & 0o777, 0o600);
        assert!(LocalEventBridge::start(directory.path(), hub).is_err());
        fs::rename(&socket, directory.path().join("original")).unwrap();
        let _replacement = UnixListener::bind(&socket).unwrap();
        bridge.shutdown().await;
        assert!(UnixStream::connect(&socket).await.is_ok());
    }

    #[tokio::test]
    async fn an_unverified_staging_socket_does_not_block_the_next_start() {
        let directory = private_tempdir();
        let uid = fs::metadata(directory.path()).unwrap().uid();
        let pinned = private_directory(directory.path(), uid).unwrap();
        let (socket, staged) = bind_staged(&pinned, SOCKET_NAME).unwrap();
        drop(socket);

        let published = directory.path().join(SOCKET_NAME);
        assert!(!published.exists());
        let bridge = LocalEventBridge::start(directory.path(), hub()).unwrap();
        assert!(UnixStream::connect(&published).await.is_ok());
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
        bridge.shutdown().await;
        assert!(!published.exists());
        assert!(
            fs::symlink_metadata(staged)
                .unwrap()
                .file_type()
                .is_socket()
        );
    }

    #[tokio::test]
    async fn startup_rollback_requires_a_verified_socket_entry() {
        let directory = private_tempdir();
        let uid = fs::metadata(directory.path()).unwrap().uid();
        let path = directory.path().join(SOCKET_NAME);
        let foreign = directory.path().join("foreign");
        let foreign_socket = UnixSocket::new_stream().unwrap();
        foreign_socket.bind(&foreign).unwrap();
        symlink(&foreign, &path).unwrap();

        let capture = || {
            let pinned = private_directory(directory.path(), uid).unwrap();
            let anchored = fd_path(&pinned).join(SOCKET_NAME);
            SocketEntry::capture(pinned, anchored, uid)
        };
        assert!(capture().is_err());
        assert_eq!(fs::read_link(&path).unwrap(), foreign);
        fs::remove_file(&path).unwrap();

        let socket = UnixSocket::new_stream().unwrap();
        socket.bind(&path).unwrap();
        drop(capture().unwrap());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn rejects_an_unexpected_uid_using_kernel_peer_credentials() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        // SAFETY: geteuid takes no arguments and reads the caller's credentials.
        let uid = unsafe { libc::geteuid() };
        assert!(peer_matches(&stream, uid));
        assert!(!peer_matches(&stream, uid ^ 1));
    }

    #[tokio::test]
    async fn inbound_chat_endpoint_is_distinct_private_and_removes_its_socket() {
        let directory = private_tempdir();
        // SAFETY: geteuid takes no arguments and reads the caller's credentials.
        let uid = unsafe { libc::geteuid() };
        let (listener, entry) = bind_endpoint(directory.path(), uid, CHAT_SOCKET_NAME).unwrap();
        let socket = directory.path().join(CHAT_SOCKET_NAME);
        assert!(!directory.path().join(SOCKET_NAME).exists());
        assert_eq!(fs::symlink_metadata(&socket).unwrap().mode() & 0o777, 0o600);
        let client = UnixStream::connect(&socket).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        assert!(peer_matches(&server, uid));
        drop((client, server, listener, entry));
        assert!(!socket.exists());
    }

    #[tokio::test]
    async fn snapshot_socket_guard_lives_until_service_task_exits() {
        let directory = private_tempdir();
        // SAFETY: geteuid takes no arguments and reads the caller's credentials.
        let uid = unsafe { libc::geteuid() };
        let (_listener, entry) =
            bind_endpoint(directory.path(), uid, PLAYER_SNAPSHOT_SOCKET_NAME).unwrap();
        let socket = directory.path().join(PLAYER_SNAPSHOT_SOCKET_NAME);
        let (release, wait) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let _entry = entry;
            let _ = wait.await;
        });
        tokio::task::yield_now().await;
        assert!(socket.exists());
        release.send(()).unwrap();
        task.await.unwrap();
        assert!(!socket.exists());
    }

    #[test]
    fn snapshot_roster_deduplicates_uuids_and_fails_at_capacity() {
        let mut players = Vec::with_capacity(MAX_SNAPSHOT_PLAYERS);
        let mut seen = HashSet::with_capacity(MAX_SNAPSHOT_PLAYERS);
        let first = Uuid::from_u128(1);
        push_snapshot_player(&mut players, &mut seen, "First".into(), first).unwrap();
        push_snapshot_player(&mut players, &mut seen, "Duplicate".into(), first).unwrap();
        assert_eq!(players.len(), 1);
        assert_eq!(players[0].name, "First");

        for id in 2..=MAX_SNAPSHOT_PLAYERS as u128 {
            push_snapshot_player(
                &mut players,
                &mut seen,
                format!("Player{id}"),
                Uuid::from_u128(id),
            )
            .unwrap();
        }
        assert_eq!(players.len(), MAX_SNAPSHOT_PLAYERS);
        assert!(
            push_snapshot_player(
                &mut players,
                &mut seen,
                "Overflow".into(),
                Uuid::from_u128(MAX_SNAPSHOT_PLAYERS as u128 + 1),
            )
            .is_err()
        );
    }

    #[test]
    fn snapshot_name_and_response_budgets_include_json_escaping() {
        assert_eq!(br#"{"players":[]}"#.len() + 1, 15);
        assert_eq!(
            snapshot_entry_bytes("a"),
            br#"{"name":"","uuid":""}"#.len() + 1 + 36
        );
        assert_eq!(
            snapshot_entry_bytes("\""),
            br#"{"name":"","uuid":""}"#.len() + 2 + 36
        );
        assert_eq!(
            snapshot_entry_bytes("\u{0001}"),
            br#"{"name":"","uuid":""}"#.len() + 6 + 36
        );
        for name in [
            "line\nbreak",
            "tab\t",
            "quote\"",
            "slash\\",
            "\u{0001}",
            "안녕",
        ] {
            let encoded = serde_json::to_vec(&SnapshotPlayer {
                name: name.to_owned(),
                uuid: Uuid::nil(),
            })
            .unwrap();
            assert_eq!(snapshot_entry_bytes(name), encoded.len());
        }
        assert!(validate_snapshot_name(&"x".repeat(MAX_SNAPSHOT_NAME_BYTES)).is_ok());
        assert_eq!(
            validate_snapshot_name(&"x".repeat(MAX_SNAPSHOT_NAME_BYTES + 1)),
            Err("player_name_too_long")
        );
        assert_eq!(
            add_snapshot_entry_bytes(MAX_SNAPSHOT_RESPONSE_BYTES - 1, 1, false),
            Ok(MAX_SNAPSHOT_RESPONSE_BYTES)
        );
        assert_eq!(
            add_snapshot_entry_bytes(MAX_SNAPSHOT_RESPONSE_BYTES, 1, false),
            Err("response_too_large")
        );
    }

    #[test]
    fn inbound_chat_accepts_only_bounded_literal_chat_fields() {
        use pumpkin_util::text::TextContent;

        let input = r##"{"display_name":"A<&","role_name":"Mod","role_color":"#12abEF","message":"@everyone <literal>"}"##;
        let chat: InboundChat = serde_json::from_str(input).unwrap();
        let component = chat.to_component(discord_prefix("en_us")).unwrap();
        assert!(matches!(*component.0.content, TextContent::Text { .. }));
        let prefix = &component.0.extra[0];
        assert_eq!(prefix.style.bold, Some(true));
        assert!(matches!(*prefix.content, TextContent::Text { ref text } if text == "Discord"));
        assert_eq!(discord_prefix("ko_kr"), "디스코드");
        let role = &component.0.extra[2];
        assert!(matches!(*role.content, TextContent::Text { ref text } if text == ""));
        assert!(matches!(*role.extra[0].content, TextContent::Text { ref text } if text == "["));
        assert!(matches!(*role.extra[1].content, TextContent::Text { ref text } if text == "M"));
        assert_eq!(
            role.extra[0].style.color,
            Some(pumpkin_util::text::color::Color::Rgb(
                pumpkin_util::text::color::RGBColor::new(0x12, 0xab, 0xef)
            ))
        );
        assert_eq!(
            role.extra[4].style.color,
            Some(pumpkin_util::text::color::Color::Rgb(pale_endpoint(
                pumpkin_util::text::color::RGBColor::new(0x12, 0xab, 0xef)
            )))
        );
        assert!(
            matches!(*component.0.extra[4].content, TextContent::Text { ref text } if text == "A<&")
        );
        assert!(
            matches!(*component.0.extra[6].content, TextContent::Text { ref text } if text == "@everyone <literal>")
        );

        let oversized_name = serde_json::json!({
            "display_name": "12345678901234567",
            "role_name": "Mod",
            "role_color": "#12abEF",
            "message": "hello"
        });
        assert!(
            !serde_json::from_value::<InboundChat>(oversized_name)
                .unwrap()
                .is_valid()
        );
        let command_field = serde_json::json!({
            "display_name": "Alex",
            "role_name": "Mod",
            "role_color": "#12abEF",
            "message": "hello",
            "command": "op Alex"
        });
        assert!(serde_json::from_value::<InboundChat>(command_field).is_err());
        assert!(parse_role_color("#12abEZ").is_none());
        let section_sign = serde_json::from_value::<InboundChat>(serde_json::json!({
            "display_name": "Alex",
            "role_name": "§cAdmin",
            "role_color": "#12abEF",
            "message": "hello"
        }))
        .unwrap();
        assert!(!section_sign.is_valid());
        let section_sign_in_name = serde_json::from_value::<InboundChat>(serde_json::json!({
            "display_name": "A§c",
            "role_name": "Mod",
            "role_color": "#12abEF",
            "message": "hello"
        }))
        .unwrap();
        assert!(!section_sign_in_name.is_valid());
        let section_sign_in_message = serde_json::from_value::<InboundChat>(serde_json::json!({
            "display_name": "Alex",
            "role_name": "Mod",
            "role_color": "#12abEF",
            "message": "§cnot formatting"
        }))
        .unwrap();
        assert!(!section_sign_in_message.is_valid());
        let at_limit_json = serde_json::json!({
            "display_name": "Alex",
            "role_name": "Mod",
            "role_color": "#12abEF",
            "message": "\"".repeat(MAX_CHAT_MESSAGE_CHARS)
        });
        assert!(serde_json::to_vec(&at_limit_json).unwrap().len() <= MAX_CHAT_FRAME_BYTES);
        let at_limit = serde_json::from_value::<InboundChat>(at_limit_json).unwrap();
        assert!(at_limit.is_valid());
        let over_limit = serde_json::from_value::<InboundChat>(serde_json::json!({
            "display_name": "Alex",
            "role_name": "Mod",
            "role_color": "#12abEF",
            "message": "x".repeat(MAX_CHAT_MESSAGE_CHARS + 1)
        }))
        .unwrap();
        assert!(!over_limit.is_valid());

        let escaped_unicode = format!(
            r##"{{"display_name":"Alex","role_name":"Mod","role_color":"#12abEF","message":"{}"}}"##,
            r"\uD83D\uDE00".repeat(MAX_CHAT_MESSAGE_CHARS)
        );
        assert!(escaped_unicode.len() <= MAX_CHAT_FRAME_BYTES);
        let escaped_unicode: InboundChat = serde_json::from_str(&escaped_unicode).unwrap();
        assert_eq!(
            escaped_unicode.message.chars().count(),
            MAX_CHAT_MESSAGE_CHARS
        );
        assert!(escaped_unicode.is_valid());
    }

    #[test]
    fn nation_chat_validation_bounds_the_serialized_frame() {
        let valid = LocalEvent::nation_chat(42, "Alex", "hello").unwrap();
        let LocalEvent::Notification(notification) = valid else {
            panic!("valid nation chat must produce a notification");
        };
        assert_eq!(notification.method, "pumpkin:notification/chat/nation");
        let json = serde_json::to_vec(&notification).unwrap();
        let event: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(event["params"][0]["nation_id"], 42);
        assert_eq!(event["params"][0]["sender"], "Alex");

        assert_eq!(
            LocalEvent::nation_chat(42, "", "hello").err(),
            Some("invalid nation-chat event")
        );
        assert_eq!(
            LocalEvent::nation_chat(42, "Alex", "line\nbreak").err(),
            Some("invalid nation-chat event")
        );

        let mut message = String::new();
        let mut largest_valid = None;
        let mut first_invalid = None;
        for _ in 0..MAX_CHAT_MESSAGE_CHARS {
            message.push('😀');
            if let Ok(event) = LocalEvent::nation_chat(42, "Alex", &message) {
                largest_valid = Some(event);
            } else {
                first_invalid = Some(message.clone());
                break;
            }
        }
        let LocalEvent::Notification(event) = largest_valid.unwrap() else {
            panic!("valid nation chat must produce a notification");
        };
        let encoded = serde_json::to_vec(&event).unwrap();
        assert!(encoded.len() + 1 <= MAX_FRAME_BYTES);
        let first_invalid = first_invalid.unwrap();
        assert_eq!(
            LocalEvent::nation_chat(42, "Alex", &first_invalid).err(),
            Some("nation-chat event exceeds local event frame limit")
        );
    }

    #[test]
    fn nation_action_validation_bounds_the_serialized_frame() {
        let valid = LocalEvent::nation_action("North", "Alex", "invite", Some("Sam")).unwrap();
        let LocalEvent::Notification(notification) = valid else {
            panic!("valid nation action must produce a notification");
        };
        assert_eq!(notification.method, "pumpkin:notification/nations/action");
        let json = serde_json::to_vec(&notification).unwrap();
        let event: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(event["params"][0]["nation"], "North");
        assert_eq!(event["params"][0]["actor"], "Alex");
        assert_eq!(event["params"][0]["action"], "invite");
        assert_eq!(event["params"][0]["target"], "Sam");

        let without_target = LocalEvent::nation_action("North", "Alex", "disband", None).unwrap();
        let LocalEvent::Notification(notification) = without_target else {
            panic!("valid nation action must produce a notification");
        };
        let json = serde_json::to_vec(&notification).unwrap();
        let event: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert!(event["params"][0].get("target").is_none());

        for (nation, actor, action, target) in [
            ("", "Alex", "invite", None),
            ("North", "", "invite", None),
            ("North", "Alex", "", None),
            ("North", "Alex", "invite", Some("")),
            ("bad\nnation", "Alex", "invite", None),
            ("North", "bad\nactor", "invite", None),
            ("North", "Alex", "bad\naction", None),
            ("North", "Alex", "invite", Some("bad\ntarget")),
            ("§cNorth", "Alex", "invite", None),
            ("North", "Alex", "§cinvite", None),
        ] {
            assert_eq!(
                LocalEvent::nation_action(nation, actor, action, target).err(),
                Some("invalid nation-action event"),
                "{nation:?} {actor:?} {action:?} {target:?}"
            );
        }

        let over_text = "a".repeat(MAX_NATION_ACTION_TEXT_BYTES + 1);
        let over_kind = "a".repeat(MAX_NATION_ACTION_KIND_BYTES + 1);
        assert_eq!(
            LocalEvent::nation_action(&over_text, "Alex", "invite", None).err(),
            Some("invalid nation-action event")
        );
        assert_eq!(
            LocalEvent::nation_action("North", &over_text, "invite", None).err(),
            Some("invalid nation-action event")
        );
        assert_eq!(
            LocalEvent::nation_action("North", "Alex", &over_kind, None).err(),
            Some("invalid nation-action event")
        );
        assert_eq!(
            LocalEvent::nation_action("North", "Alex", "invite", Some(&over_text)).err(),
            Some("invalid nation-action event")
        );

        let escaped = "\"".repeat(MAX_NATION_ACTION_TEXT_BYTES);
        let kind = "\"".repeat(MAX_NATION_ACTION_KIND_BYTES);
        let LocalEvent::Notification(event) =
            LocalEvent::nation_action(&escaped, &escaped, &kind, Some(&escaped)).unwrap()
        else {
            panic!("valid nation action must produce a notification");
        };
        let encoded = serde_json::to_vec(&event).unwrap();
        assert!(encoded.len() < MAX_FRAME_BYTES);
    }

    #[tokio::test]
    async fn inbound_frame_reader_rejects_oversized_frames() {
        let (mut writer, reader) = UnixStream::pair().unwrap();
        let write = tokio::spawn(async move {
            writer
                .write_all(&vec![b'x'; MAX_CHAT_FRAME_BYTES + 1])
                .await
                .unwrap();
        });
        assert!(read_chat_frame(reader).await.unwrap().is_none());
        write.await.unwrap();
    }

    #[tokio::test]
    async fn snapshot_frame_reader_requires_newline_and_enforces_bound() {
        let (mut writer, mut reader) = UnixStream::pair().unwrap();
        writer.write_all(b"{\"op\":\"snapshot\"}\n").await.unwrap();
        assert_eq!(
            read_snapshot_frame(&mut reader).await.unwrap(),
            Some(br#"{"op":"snapshot"}"#.to_vec())
        );

        let (mut writer, mut reader) = UnixStream::pair().unwrap();
        writer
            .write_all(&vec![b'x'; MAX_SNAPSHOT_FRAME_BYTES + 1])
            .await
            .unwrap();
        assert!(read_snapshot_frame(&mut reader).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn slow_inbound_peer_does_not_block_other_clients() {
        let directory = private_tempdir();
        // SAFETY: geteuid takes no arguments and reads the caller's credentials.
        let uid = unsafe { libc::geteuid() };
        let (listener, _entry) = bind_endpoint(directory.path(), uid, CHAT_SOCKET_NAME).unwrap();
        let socket = directory.path().join(CHAT_SOCKET_NAME);
        let stop = CancellationToken::new();
        let (sent, mut received) = tokio::sync::mpsc::channel(32);
        let service = tokio::spawn(serve_chat_listener(
            listener,
            uid,
            stop.clone(),
            move |chat: InboundChat| {
                let _ = sent.try_send(chat.message);
            },
        ));

        let mut slow_peer = UnixStream::connect(&socket).await.unwrap();
        for index in 0..24 {
            let mut fast_peer = UnixStream::connect(&socket).await.unwrap();
            let message = format!("fast-{index}");
            let frame = serde_json::to_vec(&serde_json::json!({
                "display_name": "Fast",
                "role_name": "Mod",
                "role_color": "#12abEF",
                "message": message
            }))
            .unwrap();
            fast_peer.write_all(&frame).await.unwrap();
            fast_peer.write_all(b"\n").await.unwrap();
            assert_eq!(
                timeout(Duration::from_secs(1), received.recv())
                    .await
                    .unwrap()
                    .unwrap(),
                message
            );
        }
        slow_peer
            .write_all(
                br##"{"display_name":"Slow","role_name":"Mod","role_color":"#12abEF","message":"first\r\nsecond"}"##,
            )
            .await
            .unwrap();
        slow_peer.write_all(b"\n").await.unwrap();
        assert_eq!(
            timeout(Duration::from_secs(1), received.recv())
                .await
                .unwrap()
                .unwrap(),
            "first  second"
        );

        stop.cancel();
        service.await.unwrap().unwrap();
    }

    async fn connect_only_peer(socket: &Path) -> BufReader<UnixStream> {
        let peer = UnixStream::connect(socket).await.unwrap();
        let mut excess = UnixStream::connect(socket).await.unwrap();
        assert_eq!(excess.read(&mut [0]).await.unwrap(), 0);
        BufReader::new(peer)
    }

    #[tokio::test]
    async fn global_chat_is_local_only_and_rejects_invalid_bodies_without_truncation() {
        timeout(Duration::from_secs(5), async {
            let directory = private_tempdir();
            let socket = directory.path().join(SOCKET_NAME);
            let hub = hub();
            let mut management = hub.subscribe();
            let bridge = LocalEventBridge::start(directory.path(), hub.clone()).unwrap();
            let mut peer = connect_only_peer(&socket).await;
            let id = Uuid::from_u128(1);
            hub.publish_local_global_chat(id, "Alex", r#"안녕 "@everyone" \ world"#);
            let mut line = String::new();
            peer.read_line(&mut line).await.unwrap();
            assert_eq!(
                line,
                concat!(
                    r#"{"jsonrpc":"2.0","method":"pumpkin:notification/chat/global","params":[{"id":"00000000-0000-0000-0000-000000000001","name":"Alex","message":"안녕 \"@everyone\" \\ world"}]}"#,
                    "\n"
                )
            );
            assert!(matches!(
                management.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ));

            let at_limit = "😀".repeat(128);
            hub.publish_local_global_chat(id, "Alex", &at_limit);
            line.clear();
            peer.read_line(&mut line).await.unwrap();
            let event: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(event["params"][0]["message"], at_limit);

            for invalid in [format!("{at_limit}x").as_str(), "first\nsecond"] {
                hub.publish_local_global_chat(id, "Alex", invalid);
                hub.broadcast_server_saved();
                assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
                peer = connect_only_peer(&socket).await;
            }
            bridge.shutdown().await;
        })
        .await
        .unwrap();
    }

    #[test]
    fn player_death_and_advancement_events_reject_invalid_or_oversized_text() {
        let id = Uuid::from_u128(1);
        assert_eq!(
            LocalEvent::player_death(id, "", "died").err(),
            Some("invalid player death event")
        );
        assert_eq!(
            LocalEvent::player_death(id, "Alex", "line\nbreak").err(),
            Some("invalid player death event")
        );
        assert_eq!(
            LocalEvent::player_death(id, "Alex", &"x".repeat(MAX_DEATH_MESSAGE_BYTES + 1)).err(),
            Some("invalid player death event")
        );
        assert_eq!(
            LocalEvent::player_advancement(id, "Alex", "minecraft:story/root", "").err(),
            Some("invalid player advancement event")
        );
        assert_eq!(
            LocalEvent::player_advancement(
                id,
                "Alex",
                &"x".repeat(MAX_ADVANCEMENT_ID_BYTES + 1),
                "Title"
            )
            .err(),
            Some("invalid player advancement event")
        );
        assert_eq!(
            LocalEvent::player_advancement(
                id,
                "Alex",
                "minecraft:story/root",
                &"x".repeat(MAX_ADVANCEMENT_TITLE_BYTES + 1)
            )
            .err(),
            Some("invalid player advancement event")
        );
    }

    #[test]
    fn player_death_and_advancement_worst_cases_fit_one_frame() {
        let id = Uuid::from_u128(1);
        let name = "\"".repeat(MAX_PLAYER_NAME_BYTES);

        let LocalEvent::Notification(death) =
            LocalEvent::player_death(id, &name, &"\"".repeat(MAX_DEATH_MESSAGE_BYTES)).unwrap()
        else {
            panic!("valid death event must produce a notification");
        };
        assert!(serde_json::to_vec(&death).unwrap().len() < MAX_FRAME_BYTES);

        let LocalEvent::Notification(advancement) = LocalEvent::player_advancement(
            id,
            &name,
            &"\"".repeat(MAX_ADVANCEMENT_ID_BYTES),
            &"\"".repeat(MAX_ADVANCEMENT_TITLE_BYTES),
        )
        .unwrap() else {
            panic!("valid advancement event must produce a notification");
        };
        assert!(serde_json::to_vec(&advancement).unwrap().len() < MAX_FRAME_BYTES);
    }

    #[tokio::test]
    async fn death_and_advancement_are_local_only_with_stable_player_identity() {
        timeout(Duration::from_secs(5), async {
            let directory = private_tempdir();
            let socket = directory.path().join(SOCKET_NAME);
            let hub = hub();
            let mut management = hub.subscribe();
            let bridge = LocalEventBridge::start(directory.path(), hub.clone()).unwrap();
            let mut peer = connect_only_peer(&socket).await;
            let id = Uuid::from_u128(1);

            hub.publish_local_player_death(id, "Alex", "Alex was slain by Zombie");
            let mut line = String::new();
            peer.read_line(&mut line).await.unwrap();
            assert_eq!(
                line,
                concat!(
                    r#"{"jsonrpc":"2.0","method":"pumpkin:notification/players/death","params":[{"id":"00000000-0000-0000-0000-000000000001","name":"Alex","message":"Alex was slain by Zombie"}]}"#,
                    "\n"
                )
            );

            hub.publish_local_player_advancement(
                id,
                "Alex",
                "minecraft:story/root",
                "Minecraft",
            );
            line.clear();
            peer.read_line(&mut line).await.unwrap();
            assert_eq!(
                line,
                concat!(
                    r#"{"jsonrpc":"2.0","method":"pumpkin:notification/players/advancement","params":[{"id":"00000000-0000-0000-0000-000000000001","name":"Alex","advancement_id":"minecraft:story/root","title":"Minecraft"}]}"#,
                    "\n"
                )
            );

            assert!(matches!(
                management.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ));
            bridge.shutdown().await;
        })
        .await
        .unwrap();
    }

    #[test]
    fn command_events_publish_only_the_root_name() {
        let id = Uuid::from_u128(1);
        let event = |command: &str| {
            let LocalEvent::Notification(notification) =
                LocalEvent::player_command(id, "Alex", command).unwrap()
            else {
                panic!("valid player command must produce a notification");
            };
            serde_json::to_string(&notification).unwrap()
        };

        assert_eq!(
            event("/execute run nc secret"),
            r#"{"jsonrpc":"2.0","method":"pumpkin:notification/commands/dispatched","params":[{"source":"player","id":"00000000-0000-0000-0000-000000000001","name":"Alex","command":"/execute [arguments omitted]"}]}"#
        );
        assert_eq!(
            event("lux-nations-internal-chat secret"),
            r#"{"jsonrpc":"2.0","method":"pumpkin:notification/commands/dispatched","params":[{"source":"player","id":"00000000-0000-0000-0000-000000000001","name":"Alex","command":"lux-nations-internal-chat [arguments omitted]"}]}"#
        );
        assert_eq!(
            event("help"),
            r#"{"jsonrpc":"2.0","method":"pumpkin:notification/commands/dispatched","params":[{"source":"player","id":"00000000-0000-0000-0000-000000000001","name":"Alex","command":"help"}]}"#
        );

        let LocalEvent::Notification(console) = LocalEvent::console_command("say hi").unwrap()
        else {
            panic!("valid console command must produce a notification");
        };
        assert_eq!(
            serde_json::to_string(&console).unwrap(),
            r#"{"jsonrpc":"2.0","method":"pumpkin:notification/commands/dispatched","params":[{"source":"console","command":"say [arguments omitted]"}]}"#
        );
    }

    #[test]
    fn command_events_reject_invalid_or_oversized_text() {
        let id = Uuid::from_u128(1);
        assert_eq!(
            LocalEvent::player_command(id, "Alex", "").err(),
            Some("invalid player command event")
        );
        assert_eq!(
            LocalEvent::player_command(id, "Alex", "   ").err(),
            Some("invalid player command event")
        );
        assert_eq!(
            LocalEvent::player_command(id, "Alex", "say\u{7}hello").err(),
            Some("invalid player command event")
        );
        assert_eq!(
            LocalEvent::player_command(id, "", "say hi").err(),
            Some("invalid player command event")
        );
        assert_eq!(
            LocalEvent::console_command("").err(),
            Some("invalid console command event")
        );
        assert_eq!(
            LocalEvent::console_command("say\u{7}hello").err(),
            Some("invalid console command event")
        );
        assert_eq!(
            LocalEvent::console_command(&"x".repeat(MAX_COMMAND_BYTES + 1)).err(),
            Some("invalid console command event")
        );
    }

    #[test]
    fn command_worst_cases_fit_one_frame() {
        let id = Uuid::from_u128(1);
        let name = "\"".repeat(MAX_PLAYER_NAME_BYTES);
        let bare = "\"".repeat(MAX_COMMAND_BYTES);
        let with_arguments = format!(
            "{} argument",
            "\"".repeat(MAX_COMMAND_BYTES - COMMAND_ARGUMENTS_OMITTED.len())
        );

        let LocalEvent::Notification(player) =
            LocalEvent::player_command(id, &name, &bare).unwrap()
        else {
            panic!("valid player command must produce a notification");
        };
        assert!(serde_json::to_vec(&player).unwrap().len() < MAX_FRAME_BYTES);

        let LocalEvent::Notification(player) =
            LocalEvent::player_command(id, &name, &with_arguments).unwrap()
        else {
            panic!("valid player command must produce a notification");
        };
        assert!(serde_json::to_vec(&player).unwrap().len() < MAX_FRAME_BYTES);

        let LocalEvent::Notification(console) =
            LocalEvent::console_command(&with_arguments).unwrap()
        else {
            panic!("valid console command must produce a notification");
        };
        assert!(serde_json::to_vec(&console).unwrap().len() < MAX_FRAME_BYTES);
    }

    #[tokio::test]
    async fn commands_are_local_only_and_never_carry_arguments() {
        timeout(Duration::from_secs(5), async {
            let directory = private_tempdir();
            let socket = directory.path().join(SOCKET_NAME);
            let hub = hub();
            let mut management = hub.subscribe();
            let bridge = LocalEventBridge::start(directory.path(), hub.clone()).unwrap();
            let mut peer = connect_only_peer(&socket).await;
            let id = Uuid::from_u128(1);

            hub.publish_local_player_command(id, "Alex", "/execute run nc secret");
            let mut line = String::new();
            peer.read_line(&mut line).await.unwrap();
            assert_eq!(
                line,
                concat!(
                    r#"{"jsonrpc":"2.0","method":"pumpkin:notification/commands/dispatched","params":[{"source":"player","id":"00000000-0000-0000-0000-000000000001","name":"Alex","command":"/execute [arguments omitted]"}]}"#,
                    "\n"
                )
            );
            assert!(!line.contains("secret"));

            hub.publish_local_console_command("say hi");
            line.clear();
            peer.read_line(&mut line).await.unwrap();
            assert_eq!(
                line,
                concat!(
                    r#"{"jsonrpc":"2.0","method":"pumpkin:notification/commands/dispatched","params":[{"source":"console","command":"say [arguments omitted]"}]}"#,
                    "\n"
                )
            );

            hub.publish_local_player_command(id, "Alex", &"x".repeat(MAX_COMMAND_BYTES + 1));
            hub.publish_local_console_command("stop");
            line.clear();
            peer.read_line(&mut line).await.unwrap();
            assert_eq!(
                line,
                concat!(
                    r#"{"jsonrpc":"2.0","method":"pumpkin:notification/commands/dispatched","params":[{"source":"console","command":"stop"}]}"#,
                    "\n"
                )
            );

            assert!(matches!(
                management.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ));
            bridge.shutdown().await;
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn nation_chat_is_local_only_and_preserves_u64_ids() {
        let directory = private_tempdir();
        let socket = directory.path().join(SOCKET_NAME);
        let hub = hub();
        let mut management = hub.subscribe();
        assert_eq!(
            hub.publish_local_nation_chat(1, "Alex", "hello"),
            Err("no local event subscribers")
        );
        let bridge = LocalEventBridge::start(directory.path(), hub.clone()).unwrap();
        let mut peer = connect_only_peer(&socket).await;
        let nation_id = u64::MAX;

        hub.publish_local_nation_chat(nation_id, "Alex", "hello")
            .unwrap();
        let mut line = String::new();
        peer.read_line(&mut line).await.unwrap();
        let event: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(event["method"], "pumpkin:notification/chat/nation");
        assert_eq!(event["params"][0]["nation_id"], u64::MAX);
        assert!(matches!(
            management.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn nation_action_is_local_only_and_omits_absent_target() {
        let directory = private_tempdir();
        let socket = directory.path().join(SOCKET_NAME);
        let hub = hub();
        let mut management = hub.subscribe();
        assert_eq!(
            hub.publish_local_nation_action("North", "Alex", "invite", None),
            Err("no local event subscribers")
        );
        let bridge = LocalEventBridge::start(directory.path(), hub.clone()).unwrap();
        let mut peer = connect_only_peer(&socket).await;

        hub.publish_local_nation_action("North", "Alex", "invite", None)
            .unwrap();
        let mut line = String::new();
        peer.read_line(&mut line).await.unwrap();
        assert_eq!(
            line,
            concat!(
                r#"{"jsonrpc":"2.0","method":"pumpkin:notification/nations/action","params":[{"nation":"North","actor":"Alex","action":"invite"}]}"#,
                "\n"
            )
        );

        hub.publish_local_nation_action("North", "Alex", "kick", Some("Sam"))
            .unwrap();
        line.clear();
        peer.read_line(&mut line).await.unwrap();
        assert_eq!(
            line,
            concat!(
                r#"{"jsonrpc":"2.0","method":"pumpkin:notification/nations/action","params":[{"nation":"North","actor":"Alex","action":"kick","target":"Sam"}]}"#,
                "\n"
            )
        );

        assert!(matches!(
            management.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn streams_only_allowed_events_and_disconnects_on_input_or_loss() {
        timeout(Duration::from_secs(5), async {
            let directory = private_tempdir();
            let socket = directory.path().join(SOCKET_NAME);
            let hub = hub();
            let bridge = LocalEventBridge::start(directory.path(), hub.clone()).unwrap();
            let mut peer = connect_only_peer(&socket).await;

            hub.broadcast_ip_unbanned("192.0.2.10");
            hub.broadcast_player_joined(&PlayerDto::new(None, Some("a\nb".into())));
            let mut line = String::new();
            peer.read_line(&mut line).await.unwrap();
            assert_eq!(
                line,
                "{\"jsonrpc\":\"2.0\",\"method\":\"minecraft:notification/players/joined\",\"params\":[{\"name\":\"a\\nb\"}]}\n"
            );
            peer.get_mut().write_all(b"{").await.unwrap();
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);

            let mut peer = connect_only_peer(&socket).await;
            hub.broadcast_player_joined(&PlayerDto::new(
                None,
                Some("x".repeat(MAX_PLAYER_NAME_BYTES + 1)),
            ));
            hub.broadcast_server_saved();
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);

            let mut peer = connect_only_peer(&socket).await;
            for _ in 0..=LOCAL_EVENT_CAPACITY {
                hub.broadcast_server_saving();
            }
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);

            let mut peer = connect_only_peer(&socket).await;
            hub.broadcast_server_stopping();
            bridge.shutdown().await;
            line.clear();
            peer.read_line(&mut line).await.unwrap();
            assert_eq!(
                line,
                "{\"jsonrpc\":\"2.0\",\"method\":\"minecraft:notification/server/stopping\"}\n"
            );
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
            assert!(!socket.exists());
        })
        .await
        .unwrap();
    }
}
