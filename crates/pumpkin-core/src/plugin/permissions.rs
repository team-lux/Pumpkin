/// Allows the plugin to perform DNS resolution (resolving hostnames to IP addresses).
///
/// Corresponds to the `wasi:sockets/ip-name-lookup` interface.
pub const NETWORK_DNS: &str = "network.dns";

/// Allows the plugin to use TCP sockets.
pub const NETWORK_TCP: &str = "network.tcp";

/// Allows the plugin to use UDP sockets.
pub const NETWORK_UDP: &str = "network.udp";

/// Allows the plugin to initiate TCP connections.
pub const NETWORK_TCP_CONNECT: &str = "network.tcp.connect";

/// Allows the plugin to bind TCP listeners (accept inbound connections).
pub const NETWORK_TCP_BIND: &str = "network.tcp.bind";

/// Allows the plugin to send and receive UDP packets to specific destinations.
pub const NETWORK_UDP_CONNECT: &str = "network.udp.connect";

/// Allows the plugin to bind UDP sockets to local ports.
pub const NETWORK_UDP_BIND: &str = "network.udp.bind";

/// Allows the plugin to send datagram on non-connected UDP socket.
pub const NETWORK_UDP_OUTGOING_DATAGRAM: &str = "network.udp.outgoingdatagram";

/// Restricts all networking permissions to loopback addresses (localhost) only.
pub const NETWORK_LOOPBACK: &str = "network.loopback";

/// Allows the plugin to make outbound TCP/UDP connections.
///
/// This gives the plugin full access to the host's network interfaces.
/// **Warning:** This is a powerful permission and should only be granted to trusted plugins.
pub const NETWORK_OUTBOUND: &str = "network.outbound";

/// Allows the plugin to make outbound HTTP connections.
///
/// This is separate from `network.outbound`. This allows the use of `wasi:http`; the other allows the more powerful `wasi:sockets`.
pub const HTTP_OUTBOUND: &str = "http.outbound";

/// Allows the plugin to read files within its own configuration folder (`config/<name>`).
pub const FS_READ_CONFIG: &str = "fs.read.config";

/// Allows the plugin to read files within its own data folder (`plugins/data/<name>`).
pub const FS_READ_DATA: &str = "fs.read.data";

/// Allows the plugin to write (and read) files within its own data folder (`plugins/data/<name>`).
///
/// Note that this permission also implies `FS_READ_DATA`
pub const FS_WRITE_DATA: &str = "fs.write.data";

/// Allows the plugin to read all environment variables.
pub const SYS_ENV: &str = "sys.env";

/// Allows the plugin to read specific environment variables.
/// Used with a prefix like "sys.env.PATH".
pub const SYS_ENV_PREFIX: &str = "sys.env.";

/// Allows the plugin to read system information (CPU, Memory, OS).
pub const SYS_INFO: &str = "sys.info";

/// Allows the plugin to read CPU information.
pub const SYS_INFO_CPU: &str = "sys.info.cpu";

/// Allows the plugin to read RAM information.
pub const SYS_INFO_RAM: &str = "sys.info.ram";

/// Allows the plugin to read OS information.
pub const SYS_INFO_OS: &str = "sys.info.os";

/// Allows the plugin to initiate a server shutdown.
pub const SERVER_SHUTDOWN: &str = "server.shutdown";

/// Allows publishing nation-chat and nation-action events to the local management event stream.
pub const MANAGEMENT_NATION_CHAT_PUBLISH: &str = "management.nation-chat.publish";

/// Allows receiving host-published Java global chat notifications through a mailbox.
pub const MANAGEMENT_GLOBAL_CHAT_RECEIVE: &str = "management.global-chat.receive";

/// Allows receiving v2 global chat notifications carrying optional plain prefix and suffix text.
pub const MANAGEMENT_GLOBAL_CHAT_RECEIVE_V2: &str = "management.global-chat.receive.v2";

/// Allows attaching optional plain prefix and suffix text to an AsyncPlayerChatEvent for v2 global chat.
pub const MANAGEMENT_GLOBAL_CHAT_DECORATE: &str = "management.global-chat.decorate";

/// Allows receiving host-published dispatched command notifications, including
/// arguments, through a mailbox.
pub const MANAGEMENT_COMMANDS_RECEIVE: &str = "management.commands.receive";

/// Allows receiving host-published player notices through a mailbox.
pub const MANAGEMENT_PLAYER_NOTICES_RECEIVE: &str = "management.player-notices.receive";

/// Allows receiving host-captured console output through a mailbox.
pub const MANAGEMENT_CONSOLE_OUTPUT_RECEIVE: &str = "management.console-output.receive";

/// Allows submitting console commands, which run as the server console, through
/// the opt-in console command admission interface.
pub const MANAGEMENT_CONSOLE_COMMAND_SUBMIT: &str = "management.console-command.submit";

/// Returns whether a permission is optional and requires explicit allowlisting.
#[must_use]
pub fn is_optional_permission(permission: &str) -> bool {
    matches!(
        permission,
        MANAGEMENT_NATION_CHAT_PUBLISH
            | MANAGEMENT_GLOBAL_CHAT_RECEIVE
            | MANAGEMENT_GLOBAL_CHAT_RECEIVE_V2
            | MANAGEMENT_GLOBAL_CHAT_DECORATE
            | MANAGEMENT_COMMANDS_RECEIVE
            | MANAGEMENT_PLAYER_NOTICES_RECEIVE
            | MANAGEMENT_CONSOLE_OUTPUT_RECEIVE
            | MANAGEMENT_CONSOLE_COMMAND_SUBMIT
    )
}

/// Returns whether a plugin requested and is granted `permission` under the configured policy.
#[must_use]
pub fn plugin_permission_granted(
    plugins: &pumpkin_config::PluginsConfig,
    metadata: &super::PluginMetadata,
    permission: &str,
) -> bool {
    if !metadata
        .permissions
        .iter()
        .any(|requested| requested == permission)
    {
        return false;
    }
    let plugin_override = plugins.overrides.get(&metadata.name);
    let blocked = plugins.blocked_permissions.iter().any(|b| b == permission)
        || plugin_override.is_some_and(|o| o.blocked_permissions.iter().any(|b| b == permission));
    if blocked {
        return false;
    }
    if !is_optional_permission(permission) {
        return true;
    }
    plugins.allowed_permissions.iter().any(|a| a == permission)
        || plugin_override.is_some_and(|o| o.allowed_permissions.iter().any(|a| a == permission))
}

/// Returns whether an optional host-notification permission is granted.
#[must_use]
pub fn optional_permission_granted(
    plugins: &pumpkin_config::PluginsConfig,
    metadata: &super::PluginMetadata,
    permission: &str,
) -> bool {
    is_optional_permission(permission) && plugin_permission_granted(plugins, metadata, permission)
}

#[must_use]
pub fn get_permission_description(permission: &str) -> Option<&'static str> {
    match permission {
        NETWORK_DNS => Some(
            "Allows the plugin to perform DNS resolution (resolving hostnames to IP addresses).",
        ),
        NETWORK_TCP => Some("Allows the plugin to use TCP sockets."),
        NETWORK_UDP => Some("Allows the plugin to use UDP sockets."),
        NETWORK_TCP_CONNECT => Some("Allows the plugin to initiate TCP connections."),
        NETWORK_TCP_BIND => {
            Some("Allows the plugin to bind TCP listeners (accept inbound connections).")
        }
        NETWORK_UDP_CONNECT => {
            Some("Allows the plugin to send and receive UDP packets to specific destinations.")
        }
        NETWORK_UDP_BIND => Some("Allows the plugin to bind UDP sockets to local ports."),
        NETWORK_UDP_OUTGOING_DATAGRAM => {
            Some("Allows the plugin to send datagram on non-connected UDP socket.")
        }
        NETWORK_LOOPBACK => {
            Some("Restricts all networking permissions to loopback addresses (localhost) only.")
        }
        NETWORK_OUTBOUND => {
            Some("Allows the plugin to make outbound TCP/UDP connections. (POWERFUL)")
        }
        HTTP_OUTBOUND => {
            Some("Allows the plugin to make outbound HTTP requests (through `wasi:http`)")
        }
        FS_READ_CONFIG => {
            Some("Allows the plugin to read files within its own configuration folder.")
        }
        FS_READ_DATA => Some("Allows the plugin to read files within its own data folder."),
        FS_WRITE_DATA => Some(
            "Allows the plugin to write (and read) files within its own data folder. Implies `fs.read.data`.",
        ),
        SYS_ENV => Some("Allows the plugin to read all environment variables."),
        SYS_INFO => Some("Allows the plugin to read system information (CPU, Memory, OS)."),
        SYS_INFO_CPU => Some("Allows the plugin to read CPU information."),
        SYS_INFO_RAM => Some("Allows the plugin to read RAM information."),
        SYS_INFO_OS => Some("Allows the plugin to read OS information."),
        SERVER_SHUTDOWN => Some("Allows the plugin to initiate a server shutdown."),
        MANAGEMENT_NATION_CHAT_PUBLISH => Some(
            "Allows publishing nation-chat and nation-action events to the local management event stream.",
        ),
        MANAGEMENT_GLOBAL_CHAT_RECEIVE => Some(
            "Allows receiving host-published Java global chat notifications through a mailbox.",
        ),
        MANAGEMENT_GLOBAL_CHAT_RECEIVE_V2 => Some(
            "Allows receiving v2 global chat notifications carrying optional plain prefix and suffix text through a mailbox.",
        ),
        MANAGEMENT_GLOBAL_CHAT_DECORATE => Some(
            "Allows attaching optional plain prefix and suffix text to an AsyncPlayerChatEvent for v2 global chat.",
        ),
        MANAGEMENT_COMMANDS_RECEIVE => Some(
            "Allows receiving host-published dispatched command notifications, including arguments, through a mailbox.",
        ),
        MANAGEMENT_PLAYER_NOTICES_RECEIVE => {
            Some("Allows receiving host-published player notices through a mailbox.")
        }
        MANAGEMENT_CONSOLE_OUTPUT_RECEIVE => {
            Some("Allows receiving host-captured console output through a mailbox.")
        }
        MANAGEMENT_CONSOLE_COMMAND_SUBMIT => Some(
            "Allows submitting commands that run as the server console through the opt-in console command admission interface.",
        ),
        p if p.starts_with(SYS_ENV_PREFIX) => {
            Some("Allows the plugin to read specific environment variables.")
        }
        _ => None,
    }
}
