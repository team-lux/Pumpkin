#![deny(clippy::unwrap_used)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]
#![allow(clippy::significant_drop_in_scrutinee)]
// Not warn event sending macros
#![allow(unused_labels, deprecated)]

#[macro_use]
extern crate pumpkin_macros;

use crate::crash::CrashReport;
use crate::data::VanillaData;
use crate::logging::{
    ConsoleWriter, GzipRollingLogger, PumpkinCommandCompleter, ReadlineLogWrapper,
};
use crate::net::bedrock::{
    BedrockClient,
    nethernet::{IceSocket, NetherNetListener, load_or_create_identity_key},
};
use crate::net::java::JavaClient;
use crate::net::java::pending::PendingConnection;
use crate::net::{ClientPlatform, DisconnectReason, PacketHandlerResult, PacketRateLimiter};
use crate::net::{lan_broadcast::LANBroadcast, management::ManagementServer, query};
use crate::plugin::loader::PluginLoader;
use crate::plugin::server::server_command::ServerCommandEvent;
use crate::server::{Server, ticker::Ticker};
use plugin::server::server_load::{LoadType, ServerLoadEvent};
use pumpkin_config::{AdvancedConfiguration, BasicConfiguration, TelemetryConfig};
use pumpkin_util::text::TextComponent;
use pumpkin_util::text::color::{Color, NamedColor};
use pumpkin_world::world_info::WorldInfoError;
use rustyline::Editor;
use rustyline::history::FileHistory;
use rustyline::{Config, error::ReadlineError};
use std::collections::HashMap;
use std::io::{ErrorKind, IsTerminal, stdin};
use std::process::exit;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use std::{net::SocketAddr, sync::LazyLock};
use tokio::net::TcpListener;
use tokio::select;
use tokio::sync::Mutex;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, error, info, warn};
use tracing_subscriber::Layer;
use tracing_subscriber::filter::{LevelFilter, filter_fn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

pub mod antixray;
pub mod block;
pub mod command;
pub mod crash;
pub mod data;
pub mod enchantment;
pub mod entity;
pub mod error;
pub mod item;
pub mod logging;
pub mod lux_combat;
pub mod net;
pub mod plugin;
pub mod server;
pub mod telemetry;
#[cfg(test)]
mod test_support;
pub mod update_checker;
pub mod world;

pub const GIT_HASH: &str = env!("GIT_HASH");
pub const GIT_HASH_FULL: &str = env!("GIT_HASH_FULL");

/// Log target for messages the console already shows in another form.
pub const FILE_ONLY_TARGET: &str = "pumpkin_file_only";

pub struct LoggingConfig {
    pub color: bool,
    pub threads: bool,
    pub thread_ids: bool,
    pub target: bool,
    pub timestamp: bool,
}

pub type LoggerOption = Option<(ReadlineLogWrapper, LevelFilter, LoggingConfig)>;
pub static LOGGER_IMPL: LazyLock<Arc<OnceLock<LoggerOption>>> =
    LazyLock::new(|| Arc::new(OnceLock::new()));

#[expect(clippy::print_stderr, clippy::too_many_lines)]
pub fn init_logger(advanced_config: &AdvancedConfiguration) {
    use tracing_subscriber::EnvFilter;
    use tracing_subscriber::fmt;

    let logger = advanced_config.logging.enabled.then(|| {
        let level = std::env::var("RUST_LOG")
            .ok()
            .as_deref()
            .or(Some(advanced_config.logging.level.as_str()))
            .map(LevelFilter::from_str)
            .and_then(Result::ok)
            .unwrap_or(LevelFilter::INFO);

        let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
            let level_str = match level {
                LevelFilter::OFF => "off",
                LevelFilter::ERROR => "error",
                LevelFilter::WARN => "warn",
                LevelFilter::INFO => "info",
                LevelFilter::DEBUG => "debug",
                LevelFilter::TRACE => "trace",
            };
            EnvFilter::new(level_str)
        });

        let file_logger: Option<GzipRollingLogger> = if advanced_config.logging.file.is_empty() {
            None
        } else {
            match GzipRollingLogger::new(level, advanced_config.logging.file.clone()) {
                Ok(logger) => Some(logger),
                Err(err) => {
                    error!("Failed to initialize file logger: {err}");
                    None
                }
            }
        };

        let (logger, rl): (
            ConsoleWriter,
            Option<Editor<PumpkinCommandCompleter, FileHistory>>,
        ) = if advanced_config.commands.use_tty && stdin().is_terminal() {
            let rl_config = Config::builder()
                .auto_add_history(true)
                .completion_type(rustyline::CompletionType::List)
                .edit_mode(rustyline::EditMode::Emacs)
                .build();
            let helper = PumpkinCommandCompleter::new();

            match Editor::with_config(rl_config) {
                Ok(mut rl) => {
                    rl.set_helper(Some(helper));
                    let printer = rl.create_external_printer().ok().map(|p| {
                        let boxed: Box<dyn rustyline::ExternalPrinter + Send> = Box::new(p);
                        boxed
                    });
                    (ConsoleWriter::new(printer), Some(rl))
                }
                Err(e) => {
                    eprintln!(
                        "Failed to initialize console input ({e}); falling back to simple logger"
                    );
                    (ConsoleWriter::new(None), None)
                }
            }
        } else {
            (ConsoleWriter::new(None), None)
        };

        let console_filter = filter_fn(|metadata| metadata.target() != FILE_ONLY_TARGET);
        let fmt_layer = fmt::layer()
            .with_writer(std::sync::Mutex::new(logger))
            .with_ansi(advanced_config.logging.color)
            .with_ansi_sanitization(false)
            .with_target(advanced_config.logging.target)
            .with_thread_names(advanced_config.logging.threads)
            .with_thread_ids(advanced_config.logging.thread_ids);

        if advanced_config.logging.timestamp {
            let local_offset =
                time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC);
            let format_str: &'static str = Box::leak(
                advanced_config
                    .logging
                    .timestamp_format
                    .clone()
                    .into_boxed_str(),
            );
            let timer_format = time::format_description::parse(format_str).unwrap_or_else(|_| {
                time::macros::format_description!("[hour]:[minute]:[second]").to_vec()
            });
            let fmt_layer =
                fmt_layer.with_timer(fmt::time::OffsetTime::new(local_offset, timer_format));
            let registry = tracing_subscriber::registry()
                .with(env_filter)
                .with(fmt_layer.with_filter(console_filter));
            if let Some(file_logger) = file_logger {
                registry.with(file_logger).init();
            } else {
                registry.init();
            }
        } else {
            let fmt_layer = fmt_layer.without_time();
            let registry = tracing_subscriber::registry()
                .with(env_filter)
                .with(fmt_layer.with_filter(console_filter));
            if let Some(file_logger) = file_logger {
                registry.with(file_logger).init();
            } else {
                registry.init();
            }
        }

        let logging_config = LoggingConfig {
            color: advanced_config.logging.color,
            threads: advanced_config.logging.threads,
            thread_ids: advanced_config.logging.thread_ids,
            target: advanced_config.logging.target,
            timestamp: advanced_config.logging.timestamp,
        };

        (ReadlineLogWrapper::new(rl), level, logging_config)
    });

    assert!(
        LOGGER_IMPL.set(logger).is_ok(),
        "Failed to set logger. already initialized"
    );
}

pub static SHOULD_STOP: AtomicBool = AtomicBool::new(false);
pub static STOP_INTERRUPT: LazyLock<CancellationToken> = LazyLock::new(CancellationToken::new);
pub static SERVER_IS_STOPPING: AtomicBool = AtomicBool::new(false);
pub static CRASH_REPORT: OnceLock<CrashReport> = OnceLock::new();
pub static SERVER_EXIT_CODE: AtomicI32 = AtomicI32::new(0);

pub fn stop_server() {
    SHOULD_STOP.store(true, Ordering::Release);
    STOP_INTERRUPT.cancel();
}

pub fn stop_or_exit_server() {
    if SHOULD_STOP.swap(true, Ordering::AcqRel) || SERVER_IS_STOPPING.load(Ordering::Acquire) {
        // Server is already stopping, so we forcefully exit.
        exit(SERVER_EXIT_CODE.load(Ordering::Acquire));
    }
    STOP_INTERRUPT.cancel();
}

pub(crate) async fn begin_player_session<'a>(
    server: &'a Arc<Server>,
    uuid: uuid::Uuid,
) -> Result<crate::data::player_server::PlayerSession<'a>, ()> {
    let storage = &server.player_data_storage;
    let mut session = storage.begin_session(uuid);
    if let Err(done) = &session
        && server
            .get_player_by_uuid(uuid)
            .is_none_or(|player| player.client.closed())
    {
        let timeout = Duration::from_secs(5) + lux_combat::disconnect_window();
        tokio::select! {
            () = server.stop_token.cancelled() => return Err(()),
            result = tokio::time::timeout(timeout, done.cancelled()) => result.map_err(|_| ())?,
        }
        session = storage.begin_session(uuid);
    }
    session.map_err(|_| ())
}

/// Runs one Java connection from handshake to disconnect: login, configuration, play, and the
/// player save when they leave.
pub async fn serve_java_connection(server: Arc<Server>, mut pending: PendingConnection) {
    // Stop waiting on a pending login once this server stops
    let login_result = select! {
        result = pending.handle_login_sequence(&server) => result,
        () = server.stop_token.cancelled() => PacketHandlerResult::Stop,
    };

    match login_result {
        PacketHandlerResult::Stop => {
            pending.close();
        }
        PacketHandlerResult::ReadyToPlay(profile, config) => {
            // World removal precedes the disconnect save, so world membership alone
            // cannot protect a reconnect from loading the previous snapshot.
            let Ok(_session) = begin_player_session(&server, profile.id).await else {
                pending.kick(TextComponent::translate_cross(
                    pumpkin_data::translation::java::MULTIPLAYER_DISCONNECT_DUPLICATE_LOGIN,
                    pumpkin_data::translation::bedrock::DISCONNECTIONSCREEN_LOGGEDINOTHERLOCATION,
                    [],
                )).await;
                return;
            };
            let mut java_client =
                JavaClient::from_pending(pending, profile.clone(), config.clone());
            java_client.configure_waypoint_lease_limit(
                server
                    .advanced_config
                    .plugins
                    .waypoint_leases_per_connection,
            );
            java_client.configure_waypoint_owner_filter(
                server
                    .advanced_config
                    .plugins
                    .waypoint_owner_name()
                    .is_some(),
            );
            java_client.spawn_pending.store(true, Ordering::Release);
            java_client.start_outgoing_packet_task();

            if let Some((player, world)) = server.add_player(
                Arc::new(ClientPlatform::Java(java_client)),
                profile,
                Some(config),
            ) {
                if let ClientPlatform::Java(client) = player.client.as_ref() {
                    let spawn = world.spawn_java_player(&server.basic_config, &player, &server);
                    client.progress_with_spawn(&player, &server, spawn).await;

                    // Close when done
                    client.close();
                    client.await_tasks().await;
                    client.log_disconnect();
                }
                player.finish_network_disconnect(&server).await;
            }
        }
    }
}

fn resolve_some<T: Future, D, F: FnOnce(D) -> T>(
    opt: Option<D>,
    func: F,
) -> futures::future::Either<T, std::future::Pending<T::Output>> {
    use futures::future::Either;
    opt.map_or_else(
        || Either::Right(std::future::pending()),
        |val| Either::Left(func(val)),
    )
}

/// The dialed target from a handshake server address: drops any modded-client suffix and
/// uses an embedded port when present, otherwise the supplied handshake port.
fn shutdown_transfer_target(server_address: &str, fallback_port: u16) -> Option<(String, u16)> {
    let address = server_address.split('\0').next()?.trim();
    let (host, port) = if let Some(rest) = address.strip_prefix('[') {
        let end = rest.find(']')?;
        let port = rest[end + 1..]
            .strip_prefix(':')
            .and_then(|port| port.parse::<u16>().ok())
            .unwrap_or(fallback_port);
        (&rest[..end], port)
    } else {
        match address.rsplit_once(':') {
            Some((head, port))
                if !head.is_empty()
                    && !head.contains(':')
                    && let Ok(port) = port.parse::<u16>() =>
            {
                (head, port)
            }
            _ => (address, fallback_port),
        }
    };
    (!host.is_empty()).then(|| (host.to_owned(), port))
}

/// Why [`PumpkinServer::new`] failed, returned to the caller instead of exiting the process.
#[derive(thiserror::Error, Debug)]
pub enum ServerSetupError {
    #[error("Failed to initialize world storage: {0}")]
    WorldInfo(#[from] WorldInfoError),
    #[error("Failed to bind the Java listener on {address}: {source}")]
    JavaBind {
        address: SocketAddr,
        source: std::io::Error,
    },
    #[error("Failed to bind the Bedrock UDP socket on {address}: {source}")]
    BedrockBind {
        address: SocketAddr,
        source: std::io::Error,
    },
    #[error("Failed to spawn the Server-Ticker thread: {0}")]
    TickerSpawn(std::io::Error),
}

pub struct PumpkinServer {
    pub server: Arc<Server>,
    pub tcp_listener: Option<TcpListener>,
    pub nethernet_listener: Option<NetherNetListener>,
    /// Whether this instance owns the process: on shutdown, a standalone server also stops the
    /// process, while an embedded server only ends its own world.
    standalone: bool,
}

impl PumpkinServer {
    pub fn log_info(&self, message: &str) {
        tracing::info!(target: "plugin", "{}", message);
    }
    pub async fn new(
        basic_config: BasicConfiguration,
        advanced_config: AdvancedConfiguration,
        telemetry_config: TelemetryConfig,
        vanilla_data: VanillaData,
        plugin_loaders: Vec<Arc<dyn PluginLoader>>,
        standalone: bool,
    ) -> Result<Self, ServerSetupError> {
        let server = Server::new(
            basic_config,
            advanced_config,
            telemetry_config,
            vanilla_data,
            plugin_loaders,
        )
        .await?;

        let result = Self::setup(server.clone(), standalone).await;
        if result.is_err() {
            // End what `Server::new` and `setup` already spawned, so the host keeps a clean process
            server.stop();
        }
        result
    }

    /// Binds the listeners, then starts the services and the ticker. Binding comes first, so a
    /// bind error leaves nothing running.
    async fn setup(server: Arc<Server>, standalone: bool) -> Result<Self, ServerSetupError> {
        #[cfg(target_family = "unix")]
        adjust_file_descriptor_limit();

        let tcp_listener = if server.advanced_config.networking.java.enabled {
            Some(Self::java_listener(server.advanced_config.networking.java.address).await?)
        } else {
            None
        };

        let ice_socket = Self::bind_bedrock_ice(&server).await?;

        let management = server.advanced_config.networking.management.clone();

        if management.enabled {
            let management_server = server.clone();
            server.spawn_task(async move {
                ManagementServer::run(&management, management_server).await;
            });
        }

        if let Some(listener) = &tcp_listener {
            // In the event the user puts 0 for their port, this will allow us to know what port it is running on
            let addr = listener.local_addr().unwrap_or_else(|_| {
                std::net::SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 0)
            });

            if server.advanced_config.networking.query.enabled {
                info!("Query protocol is enabled. Starting...");
                server.spawn_task(query::start_query_handler(
                    server.clone(),
                    server.advanced_config.networking.query.address,
                ));
            }

            if server.advanced_config.networking.lan_broadcast.enabled {
                info!("LAN broadcast is enabled. Starting...");

                let lan_broadcast = LANBroadcast::new(
                    &server.advanced_config.networking.lan_broadcast,
                    &server.advanced_config.networking.java.motd,
                );
                server.spawn_task(lan_broadcast.start(server.clone(), addr));
            }
        }

        Ticker::spawn(server.clone()).map_err(ServerSetupError::TickerSpawn)?;

        let nethernet_listener = Self::bind_nethernet(&server, ice_socket).await;

        Ok(Self {
            server,
            tcp_listener,
            nethernet_listener,
            standalone,
        })
    }

    /// Adopts an inherited listener when the supervisor passed one via `LUX_LISTEN_FD`
    /// (socket activation), so connections arriving during a restart queue in the shared
    /// backlog instead of being refused. Falls back to binding `address`.
    async fn java_listener(address: SocketAddr) -> Result<TcpListener, ServerSetupError> {
        #[cfg(target_family = "unix")]
        if let Some(listener) = Self::inherited_java_listener() {
            return Ok(listener);
        }
        Self::bind_java(address).await
    }

    #[cfg(target_family = "unix")]
    fn inherited_java_listener() -> Option<TcpListener> {
        use std::os::unix::io::FromRawFd;

        let fd: i32 = std::env::var("LUX_LISTEN_FD").ok()?.parse().ok()?;
        // SAFETY: the supervisor dup2'd its listen socket to this fd before exec.
        let std_listener = unsafe { std::net::TcpListener::from_raw_fd(fd) };
        if let Err(e) = std_listener.set_nonblocking(true) {
            warn!("Inherited listener fd {fd} unusable ({e}); binding the configured address");
            return None;
        }
        match TcpListener::from_std(std_listener) {
            Ok(listener) => {
                info!("Adopted inherited Java listener from supervisor");
                Some(listener)
            }
            Err(e) => {
                warn!("Inherited listener fd {fd} unusable ({e}); binding the configured address");
                None
            }
        }
    }

    async fn bind_java(address: SocketAddr) -> Result<TcpListener, ServerSetupError> {
        TcpListener::bind(address).await.map_err(|e| {
            match e.kind() {
                ErrorKind::AddrInUse => {
                    error!("Make sure another instance of the server isn't already running");
                }
                ErrorKind::PermissionDenied => {
                    error!("You might need sudo/admin privileges to use ports below 1024");
                }
                _ => {}
            }
            ServerSetupError::JavaBind { address, source: e }
        })
    }

    async fn bind_nethernet(
        server: &Arc<Server>,
        ice_socket: Option<IceSocket>,
    ) -> Option<NetherNetListener> {
        let config = &server.advanced_config.networking.bedrock;
        if !config.enabled || !config.nethernet.enabled {
            return None;
        }
        let Some(ice_socket) = ice_socket else {
            error!("Bedrock UDP has to be bound before NetherNet can use it for ICE");
            return None;
        };
        let identity_key = match load_or_create_identity_key(&config.nethernet.identity_key) {
            Ok(key) => key,
            Err(err) => {
                error!("Failed to load or create the Bedrock NetherNet identity key: {err}");
                return None;
            }
        };
        let oidc_verifier = (config.online_mode && config.authentication.enabled)
            .then(|| server.bedrock_oidc_keys.clone());
        match NetherNetListener::bind(server, identity_key, oidc_verifier, ice_socket).await {
            Ok(l) => Some(l),
            Err(err) => {
                error!("Failed to bind Bedrock NetherNet endpoint: {err}");
                None
            }
        }
    }

    /// Binds the UDP port used by Bedrock's `NetherNet` ICE agent.
    async fn bind_bedrock_ice(server: &Arc<Server>) -> Result<Option<IceSocket>, ServerSetupError> {
        let config = &server.advanced_config.networking.bedrock;
        if !config.enabled || !config.nethernet.enabled {
            return Ok(None);
        }
        match IceSocket::bind(config.nethernet.address).await {
            Ok(ice) => {
                if let Ok(addr) = ice.local_addr() {
                    info!("Bedrock NetherNet ICE is listening on {addr}");
                }
                Ok(Some(ice))
            }
            Err(err) => {
                error!(
                    "Bedrock NetherNet ICE uses this UDP port; make sure nothing else \
                     is using it and start the server again"
                );
                Err(ServerSetupError::BedrockBind {
                    address: config.nethernet.address,
                    source: err,
                })
            }
        }
    }

    pub async fn init_plugins(&self) -> std::time::Duration {
        if !self.server.advanced_config.plugins.enabled {
            info!("Plugin system is disabled in configuration.");
            return std::time::Duration::ZERO;
        }

        let duration = match self.server.plugin_manager.load_plugins(&self.server).await {
            Ok(duration) => duration,
            Err(err) => {
                error!("{err}");
                std::time::Duration::ZERO
            }
        };

        if self.server.advanced_config.plugins.hot_reload {
            if let Err(err) = self.server.plugin_manager.start_watcher(&self.server).await {
                error!("Failed to start plugin hot-reloading watcher: {err}");
            } else {
                info!("Plugin hot-reloading watcher started from configuration.");
            }
        }

        duration
    }

    pub async fn unload_plugins(&self) {
        self.server.plugin_manager.stop_watcher().await;
        if let Err(err) = self.server.plugin_manager.unload_all_plugins().await {
            error!("Error unloading plugins: {err}");
        } else {
            info!("All plugins unloaded successfully");
        }
    }

    pub async fn start(&self) {
        self.server.start_local_event_bridge();

        // Console input belongs to the process, so an embedded server leaves it to the host
        if self.standalone
            && self.server.advanced_config.commands.use_console
            && let Some((wrapper, _, _)) = LOGGER_IMPL.wait()
        {
            if let Some(rl) = wrapper.take_readline() {
                setup_console(rl, self.server.clone());
            } else {
                if self.server.advanced_config.commands.use_tty {
                    warn!(
                        "The input is not a TTY; falling back to simple logger and ignoring `use_tty` setting"
                    );
                }
                setup_stdin_console(&self.server);
            }
        }

        let tasks = Arc::new(TaskTracker::new());
        let mut master_client_id: u64 = 0;
        let bedrock_clients = Arc::new(Mutex::new(HashMap::new()));

        self.server
            .plugin_manager
            .fire(&self.server, ServerLoadEvent::new(LoadType::Startup))
            .await;

        self.server.start_telemetry();
        self.server.start_update_checker();
        self.server.management_hub.broadcast_server_started();

        while !SHOULD_STOP.load(Ordering::Relaxed) {
            if !self
                .unified_listener_task(&mut master_client_id, &tasks, &bedrock_clients)
                .await
            {
                break;
            }
        }

        // Process-wide flag, so only a standalone server marks the process as stopping
        if self.standalone {
            SERVER_IS_STOPPING.store(true, Ordering::Release);
        }

        if let Some(crash_report) = CRASH_REPORT.get() {
            crash_report.print_to_console();
            crash_report.save_and_log();

            info!(
                "{}",
                TextComponent::text("Gracefully shutting down...")
                    .color(Color::Named(NamedColor::Green))
                    .to_pretty_console()
            );

            SERVER_EXIT_CODE.store(1, Ordering::Release);
        }

        info!("Stopped accepting incoming connections");
        if self.standalone {
            // `stop.rs` only cancels this server's own `stop_token`. escalate here so the
            // process-wide console ends too. An embedded server only ends its own world.
            stop_server();
        }

        self.shutdown(&tasks).await;

        // An embedding host may never set the logger, so don't wait for it
        if let Some(Some((wrapper, _, _))) = LOGGER_IMPL.get()
            && let Some(rl) = wrapper.take_readline()
        {
            let _ = rl;
        }
    }

    /// Saves every player, transfers Java players to this server's own address when enabled,
    /// kicks everyone, waits for their connection `tasks` to end, then unloads plugins
    /// and saves the worlds.
    pub async fn shutdown(&self, tasks: &TaskTracker) {
        self.server.close_admission();
        self.server
            .plugin_manager
            .deliver_server_stopping(&self.server)
            .await;

        if let Err(e) = self
            .server
            .player_data_storage
            .save_all_players(&self.server)
        {
            error!("Error saving all players during shutdown: {e}");
        }

        if let Err(e) = self
            .server
            .advancement_manager
            .save_all_players(&self.server.get_all_players())
            .await
        {
            error!("Error saving all players advancements during shutdown: {e}");
        }

        self.transfer_players_for_restart().await;

        let kick_message = TextComponent::text("Server stopped");
        for player in self.server.get_all_players() {
            if !player.client.closed() {
                player.kick(DisconnectReason::Shutdown, &kick_message);
            }
        }

        info!("Ending player tasks");

        tasks.close();
        tasks.wait().await;

        self.unload_plugins().await;

        info!("Starting save.");

        self.server.shutdown().await;

        info!("Completed save!");
    }

    /// Queues a transfer to the address each Java player dialed in on, so clients reconnect
    /// to the restarted instance. Only called from shutdown, after the final player saves:
    /// any earlier and clients would reconnect to this dying instance. Returns how many
    /// transfer packets were framed within the deadline.
    async fn transfer_players_for_restart(&self) -> usize {
        if !self.server.basic_config.transfer_players_on_shutdown {
            return 0;
        }
        let proxy = &self.server.advanced_config.networking.proxy;
        // HAProxy alone preserves the Minecraft handshake, including transfer intent.
        if proxy.enabled
            && (!proxy.haproxy.enabled
                || proxy.vine.enabled
                || proxy.velocity.enabled
                || proxy.bungeecord.enabled)
        {
            info!("Skipping shutdown transfer: unsupported proxy configuration");
            return 0;
        }
        let fallback_port = self.server.advanced_config.networking.java.address.port();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut pending = Vec::new();
        let players = self.server.get_all_players();
        for player in &players {
            if std::time::Instant::now() >= deadline {
                warn!("Shutdown transfer deadline reached; remaining players will be kicked");
                break;
            }
            let Some(java) = player.client.java() else {
                continue;
            };
            let dialed_port = if java.server_port == 0 {
                fallback_port
            } else {
                java.server_port
            };
            let Some((host, port)) = shutdown_transfer_target(&java.server_address, dialed_port)
            else {
                continue;
            };
            // A restart transfer is forced by the shutdown, so leaving this way must not
            // count as a combat logout.
            player.exempt_combat_logout();
            if let Some(transfer) = player.transfer(&host, port) {
                pending.push((java, transfer));
            }
        }
        let mut transferred = 0;
        for (java, transfer) in pending {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                warn!("Shutdown transfer flush deadline reached");
                break;
            }
            match tokio::time::timeout(remaining, transfer.finish()).await {
                Ok(Some(_)) => {
                    // Drain the framed transfer without following it with a disconnect packet.
                    java.record_disconnect("server restart transfer");
                    java.close();
                    transferred += 1;
                }
                Ok(None) => {}
                Err(_) => {
                    warn!("Shutdown transfer flush timed out");
                    break;
                }
            }
        }
        if transferred > 0 {
            info!("Transferring {transferred} player(s) to this server for restart reconnect");
        }
        transferred
    }

    #[allow(clippy::too_many_lines)]
    pub async fn unified_listener_task(
        &self,
        master_client_id_counter: &mut u64,
        tasks: &Arc<TaskTracker>,
        bedrock_clients: &Arc<Mutex<HashMap<SocketAddr, Arc<BedrockClient>>>>,
    ) -> bool {
        select! {
            // Branch for TCP connections (Java Edition)
            tcp_result = resolve_some(self.tcp_listener.as_ref(), tokio::net::TcpListener::accept) => {
                match tcp_result {
                    Ok((connection, client_addr)) => {
                        if let Err(e) = connection.set_nodelay(true) {
                            warn!("Failed to set TCP_NODELAY: {e}");
                        }

                        let client_id = *master_client_id_counter;
                        *master_client_id_counter += 1;

                        let formatted_address = if self.server.basic_config.scrub_ips {
                            scrub_address(&format!("{client_addr}"))
                        } else {
                            format!("{client_addr}")
                        };
                        debug!("Accepted connection from Java Edition: {formatted_address} (id {client_id})");
                        let server_clone = self.server.clone();

                        tasks.spawn(async move {
                            let packet_limiter = PacketRateLimiter::from_config(
                                &server_clone.advanced_config.networking.java.packet_limiter,
                            );
                            let pending = PendingConnection::new(
                                connection,
                                client_addr,
                                client_id,
                                packet_limiter,
                                Arc::downgrade(&server_clone),
                            );
                            serve_java_connection(server_clone, pending).await;
                        });
                    }
                    Err(e) => {
                        #[cfg(target_family = "unix")]
                        if e.raw_os_error() == Some(libc::EMFILE) {
                            error!(
                                "Too many open files! Server reached file descriptor limit. \
                                New connections cannot be accepted until existing connections close or `ulimit -n` is increased."
                            );
                            sleep(Duration::from_millis(500)).await;
                            return true;
                        }
                        error!("Failed to accept Java client connection: {e}");
                        sleep(Duration::from_millis(50)).await;
                    }
                }
            },

            // Branch for Bedrock NetherNet connections negotiated over HTTP/WebRTC.
            nethernet_result = resolve_some(self.nethernet_listener.as_ref(), NetherNetListener::accept) => {
                if let Some((session, client_addr)) = nethernet_result {
                    let client_id = *master_client_id_counter;
                    *master_client_id_counter += 1;
                    let be_clients = bedrock_clients.clone();
                    let packet_limiter = PacketRateLimiter::from_config(
                        &self.server.advanced_config.networking.bedrock.packet_limiter,
                    );
                    let client = Arc::new(BedrockClient::new(
                        client_id,
                        session.clone(),
                        client_addr,
                        be_clients,
                        packet_limiter,
                        Arc::downgrade(&self.server),
                    ));
                    client.start_outgoing_packet_task();
                    bedrock_clients.lock().await.insert(client_addr, client.clone());

                    let packet_client = client.clone();
                    let packet_server = self.server.clone();
                    tasks.spawn(async move {
                        while let Some(packet) = session.recv().await {
                            packet_client
                                .process_nethernet_packet(&packet_server, packet)
                                .await;
                            if packet_client.is_closed() {
                                break;
                            }
                        }
                        packet_client.close().await;
                    });

                    self.spawn_bedrock_client_task(client, tasks);
                }
            },

            // Branch for this server's stop signal, which the global one also reaches
            () = self.server.stop_token.cancelled() => {
                return false;
            }
        }
        true
    }

    fn spawn_bedrock_client_task(&self, client: Arc<BedrockClient>, tasks: &Arc<TaskTracker>) {
        let server = self.server.clone();
        tasks.spawn(async move {
            let login_result = client.handle_login_sequence(&server).await;
            match login_result {
                PacketHandlerResult::Stop => {
                    client.close().await;
                    client.await_tasks().await;
                }
                PacketHandlerResult::ReadyToPlay(profile, config) => {
                    let Ok(_session) = begin_player_session(&server, profile.id).await else {
                        client
                            .kick(
                                DisconnectReason::LoggedInOtherLocation,
                                TextComponent::translate_cross(
                                    pumpkin_data::translation::java::MULTIPLAYER_DISCONNECT_DUPLICATE_LOGIN,
                                    pumpkin_data::translation::bedrock::DISCONNECTIONSCREEN_LOGGEDINOTHERLOCATION,
                                    [],
                                )
                                .get_text(),
                            )
                            .await;
                        client.close().await;
                        client.await_tasks().await;
                        return;
                    };
                    if let Some((player, _world)) = server.add_player(
                        Arc::new(ClientPlatform::Bedrock(client.clone())),
                        profile,
                        Some(config),
                    ) {
                        client.progress_player_packets(&player).await;
                        client.close().await;
                        client.await_tasks().await;
                        player.finish_network_disconnect(&server).await;
                    }
                }
            }
        });
    }
}

fn setup_stdin_console(server: &Arc<Server>) {
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    std::thread::spawn(move || {
        while !SHOULD_STOP.load(Ordering::Relaxed) {
            let mut line = String::new();
            if let Ok(size) = stdin().read_line(&mut line) {
                // if no bytes were read, we may have hit EOF
                if size == 0 {
                    break;
                }
            } else {
                break;
            }
            if line.is_empty() || line.as_bytes()[line.len() - 1] != b'\n' {
                warn!("Console command was not terminated with a newline");
            }
            let command = line.trim();
            // Vanilla ignores empty console input instead of answering with an unknown-command error.
            if command.is_empty() {
                continue;
            }
            if tx.blocking_send(command.to_string()).is_err() {
                break;
            }
        }
    });
    let server_clone = server.clone();
    server.spawn_task(async move {
        while !SHOULD_STOP.load(Ordering::Relaxed) {
            // stdin may never reach EOF (a pipe), so stopping must wake this up too
            let command = select! {
                command = rx.recv() => command,
                () = STOP_INTERRUPT.cancelled() => None,
            };
            let Some(command) = command else {
                break;
            };
            process_console_command(&server_clone, &command).await;
        }
    });
}

fn setup_console(mut rl: Editor<PumpkinCommandCompleter, FileHistory>, server: Arc<Server>) {
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let (tx_reply, mut rx_reply) = tokio::sync::mpsc::channel(1);

    if let Some(helper) = rl.helper_mut() {
        if let Ok(mut server_lock) = helper.server.write() {
            *server_lock = Some(server.clone());
        }
        let _ = helper.rt.set(tokio::runtime::Handle::current());
    }

    std::thread::spawn(move || {
        while !SHOULD_STOP.load(Ordering::Relaxed) {
            let readline = rl.readline("$ ");
            match readline {
                Ok(line) => {
                    // Vanilla ignores an empty console line instead of answering with an unknown-command error.
                    if line.trim().is_empty() {
                        continue;
                    }
                    let _ = rl.add_history_entry(line.clone());
                    if tx.blocking_send(line).is_err() {
                        break;
                    }

                    // Wait for the command to be fully processed before continuing
                    let _ = rx_reply.blocking_recv();
                }
                Err(ReadlineError::Interrupted) => {
                    info!("CTRL-C");
                    stop_or_exit_server();
                    break;
                }
                Err(ReadlineError::Eof) => {
                    info!("CTRL-D");
                    stop_server();
                    break;
                }
                Err(err) => {
                    error!("Error reading console input: {err}");
                    break;
                }
            }
        }
        if let Some((wrapper, _, _)) = LOGGER_IMPL.wait() {
            wrapper.return_readline(rl);
        }
    });

    server.clone().spawn_task(async move {
        while !SHOULD_STOP.load(Ordering::Relaxed) {
            let t1 = rx.recv();
            let t2 = STOP_INTERRUPT.cancelled();

            let result = select! {
                line = t1 => line,
                () = t2 => None,
            };

            if let Some(line) = result {
                process_console_command(&server, &line).await;
                let _ = tx_reply.send(1).await;
            } else {
                break;
            }
        }
        drop(rx);
        debug!("Stopped console commands task");
    });
}

pub(crate) async fn process_console_command(server: &Arc<Server>, command: &str) -> bool {
    let _guard = server.console_command_lock.lock().await;
    process_console_command_locked(server, command).await
}

pub(crate) async fn process_console_command_locked(server: &Arc<Server>, command: &str) -> bool {
    if !fire_console_command_event(server, command).await {
        return false;
    }
    dispatch_console_command(server, command);
    true
}

/// Fires `ServerCommandEvent` for a console command and returns whether it was not cancelled.
pub(crate) async fn fire_console_command_event(server: &Arc<Server>, command: &str) -> bool {
    let event = server
        .plugin_manager
        .fire(server, ServerCommandEvent::new(command.to_owned()))
        .await;
    !event.cancelled
}

/// Dispatches a console command whose event passed. The caller holds `console_command_lock`.
pub(crate) fn dispatch_console_command(server: &Arc<Server>, command: &str) {
    server.command_dispatcher.load().handle_command(
        &command::CommandSender::Console.into_source(server),
        command,
    );
    #[cfg(target_os = "linux")]
    server.management_hub.publish_local_console_command(command);
    server.publish_plugin_console_command(command);
}

fn scrub_address(ip: &str) -> String {
    ip.chars()
        .map(|ch| if ch == '.' || ch == ':' { ch } else { 'x' })
        .collect()
}

#[cfg(target_family = "unix")]
fn adjust_file_descriptor_limit() {
    let mut rlim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };

    // SAFETY: Passing a valid mutable pointer to a stack-allocated `rlimit` struct.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut rlim) } != 0 {
        return;
    }

    let max_target = if rlim.rlim_max == libc::RLIM_INFINITY {
        1_048_576
    } else {
        rlim.rlim_max
    };

    if rlim.rlim_cur < max_target {
        let old_limit = rlim.rlim_cur;
        rlim.rlim_cur = max_target;

        // SAFETY: Calling `setrlimit` with a valid resource and valid pointer to initialized `rlimit`.
        let res = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const rlim) };
        if res == 0 {
            debug!("Increased open file descriptor limit from {old_limit} to {max_target}");
        } else {
            // Fallback: try setting to a reasonable high value (65,536) if max_target was rejected by the OS.
            let fallback = 65_536.min(max_target);
            if fallback > old_limit {
                rlim.rlim_cur = fallback;
                // SAFETY: Calling `setrlimit` with a valid resource and valid pointer to initialized `rlimit`.
                if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const rlim) } == 0 {
                    debug!("Increased open file descriptor limit from {old_limit} to {fallback}");
                }
            }
        }
    }

    let mut current_rlim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: Passing a valid mutable pointer to a stack-allocated `rlimit` struct.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut current_rlim) } == 0
        && current_rlim.rlim_cur < 4096
    {
        warn!(
            "Open file descriptor limit is low ({}). Supporting >1000 concurrent players may fail with 'Too many open files'. \
            Consider increasing the limit with `ulimit -n 65535` or setting `LimitNOFILE=65535` in systemd.",
            current_rlim.rlim_cur
        );
    }
}
