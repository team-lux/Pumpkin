use std::{
    ffi::CString,
    fs::{self, File, OpenOptions},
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
    sync::broadcast,
    task::JoinHandle,
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

use super::{dto::PlayerDto, hub::ManagementHub, rpc::JSON_RPC_VERSION};
use crate::net::java::play::ChatError;

const SOCKET_NAME: &str = "events.sock";
const LISTEN_BACKLOG: u32 = 8;
pub(super) const LOCAL_EVENT_CAPACITY: usize = 64;
const MAX_PLAYER_NAME_BYTES: usize = 256;
const MAX_FRAME_BYTES: usize = 2048;
const WRITE_TIMEOUT: Duration = Duration::from_secs(1);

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
        if name.is_empty()
            || name.len() > MAX_PLAYER_NAME_BYTES
            || name.chars().any(char::is_control)
            || ChatError::validate_plain_text(message).is_err()
        {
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
}

pub(crate) struct LocalEventBridge {
    stop: CancellationToken,
    task: JoinHandle<()>,
}

impl LocalEventBridge {
    pub(crate) fn start(directory: &Path, hub: Arc<ManagementHub>) -> io::Result<Self> {
        // SAFETY: geteuid takes no arguments and reads the caller's credentials.
        let uid = unsafe { libc::geteuid() };
        let endpoint = Endpoint::bind(directory, uid)?;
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
    fn bind(directory: &Path, uid: u32) -> io::Result<Self> {
        SocketAddr::from_pathname(directory.join(SOCKET_NAME))?;
        let directory = private_directory(directory, uid)?;
        let (socket, staged) = bind_staged(&directory)?;
        let mut entry = SocketEntry::capture(directory, staged, uid).map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("unverified staging socket left untouched: {err}"),
            )
        })?;
        fs::set_permissions(fd_path(&entry.inode), fs::Permissions::from_mode(0o600))?;
        let listener = socket.listen(LISTEN_BACKLOG)?;
        entry.publish()?;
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

fn bind_staged(directory: &File) -> io::Result<(UnixSocket, PathBuf)> {
    // Do not occupy the client pathname until the socket can be safely cleaned up.
    let path = fd_path(directory).join(format!(".events-{:016x}.sock", rand::random::<u64>()));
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

    fn publish(&mut self) -> io::Result<()> {
        let published = fd_path(&self.directory).join(SOCKET_NAME);
        let source = CString::new(fd_path(&self.inode).as_os_str().as_bytes())?;
        let destination = CString::new(SOCKET_NAME)?;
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
    use std::os::unix::fs::symlink;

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
        let (socket, staged) = bind_staged(&pinned).unwrap();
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
