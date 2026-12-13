use management::ManagementServerConfig;
use proxy::ProxyConfig;
use query::QueryConfig;
use serde::{Deserialize, Serialize};

use crate::LANBroadcastConfig;
use bedrock::BedrockConfig;
use java::JavaConfig;

/// Authentication configuration.
pub mod auth;
/// Bedrock protocol networking configuration.
pub mod bedrock;
/// Packet compression configuration.
pub mod compression;
/// Java protocol networking configuration.
pub mod java;
/// LAN broadcast discovery configuration.
pub mod lan_broadcast;
/// Management server (MSMP) configuration.
pub mod management;
/// Reverse proxy and BungeeCord/Velocity configuration.
pub mod proxy;
/// GS4 Query protocol configuration.
pub mod query;

/// Packet limiter configuration.
pub mod packet_limiter;
pub use packet_limiter::PacketLimiterConfig;

/// Book size limit configuration.
pub mod book_size;
pub use book_size::BookSizeConfig;

/// Configuration for server networking features.
///
/// Covers authentication, query, management protocol, proxying, packet compression,
/// and LAN broadcast behaviour.
#[derive(Deserialize, Serialize, Default, toml_spanner::Toml)]
#[serde(default)]
#[toml(ignore_unknown_fields, recoverable)]
pub struct NetworkingConfig {
    /// Query protocol settings for server status requests.
    #[toml(default = Self::default().query)]
    pub query: QueryConfig,
    /// Management server (MSMP) configuration.
    #[toml(default = Self::default().management)]
    pub management: ManagementServerConfig,
    /// Proxy-related networking settings.
    #[toml(default = Self::default().proxy)]
    pub proxy: ProxyConfig,
    /// LAN broadcast settings.
    #[toml(default = Self::default().lan_broadcast)]
    pub lan_broadcast: LANBroadcastConfig,
    /// Java Edition configuration settings.
    #[toml(default = Self::default().java, with = java)]
    pub java: JavaConfig,
    /// Bedrock Edition configuration settings.
    #[toml(default = Self::default().bedrock)]
    pub bedrock: BedrockConfig,
    /// Absolute path to a private directory for the Linux read-only event socket; empty disables it.
    #[toml(default = Self::default().local_event_directory)]
    pub local_event_directory: String,
    /// Enables the Linux local Discord chat socket.
    #[toml(default = false)]
    pub local_chat_enabled: bool,
    /// Enables `players.sock` in `local_event_directory` on Linux.
    ///
    /// A client sends `{"op":"snapshot"}\n` and receives one JSON line:
    /// `{"players":[{"name":"...","uuid":"..."}]}`. The response includes
    /// connected non-simulated players from all loaded worlds. More than 1024
    /// players returns `{"error":"too_many_players"}` without a partial list.
    /// Names over 256 UTF-8 bytes return `{"error":"player_name_too_long"}`;
    /// responses over 256 KiB return `{"error":"response_too_large"}`. Invalid
    /// requests return `{"error":"invalid_request"}`. Requests and responses
    /// time out after two seconds; at most four clients are served concurrently.
    /// Duplicate UUIDs are emitted once. This is a best-effort live roster
    /// across per-world snapshots, not an atomic cross-world view; a player
    /// transfer can temporarily omit a player. The socket is local-only and
    /// requires the server's UID.
    #[toml(default = false)]
    pub local_player_snapshot_enabled: bool,
    /// Enables `console-command.sock` in `local_event_directory` on Linux. It
    /// accepts one `{"command":"..."}\n` request (at most 4096 bytes) and
    /// returns `{"status":"accepted"|"invalid"|"busy"}\n`. Commands must be
    /// at most 2000 bytes and contain no control characters. `accepted` means
    /// the console dispatcher was invoked, not that the command succeeded;
    /// plugin-cancelled commands return `invalid`. Normal console feedback,
    /// including any command text the dispatcher prints, is not captured by
    /// this socket. Clients must keep the write half open through the response.
    /// If the connection closes while waiting for command admission, processing
    /// is cancelled; once `ServerCommandEvent` begins it is not cancelled by a
    /// peer disconnect.
    /// If the connection closes during processing, the result is unknown and
    /// the client must not retry automatically. On shutdown, admitted work gets
    /// five seconds to finish before it is aborted; aborting can leave plugin
    /// side effects partial and the result is unknown. The socket requires the
    /// server's UID.
    #[toml(default = false)]
    pub local_console_commands_enabled: bool,
}
