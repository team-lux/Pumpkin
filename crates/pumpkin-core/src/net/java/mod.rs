use pumpkin_protocol::java::client::play::{
    CChunkBatchEnd, CChunkBatchStart, CPlayDisconnect, CPlayPing,
};
use pumpkin_world::level::SyncChunk;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;
use std::{io::Write, sync::Arc};

use bytes::Bytes;
use crossbeam::atomic::AtomicCell;
use futures::{StreamExt, stream};
use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_data::translation;
use pumpkin_protocol::java::server::play::{
    ActionType, SAttack, SBlockEntityTagQuery, SBundleItemSelected, SChangeDifficulty,
    SChangeGameMode, SChatAck, SChatCommand, SChatCommandSigned, SChatMessage, SChunkBatch,
    SClickSlot, SClientCommand, SClientInformationPlay, SClientTickEnd, SCloseContainer,
    SCommandSuggestion, SConfigurationAcknowledged, SConfirmTeleport, SContainerButtonClick,
    SContainerSlotStateChanged, SCookieResponse as SPCookieResponse, SCustomPayload,
    SDebugSampleSubscription, SDebugSubscriptionRequest, SEditBook, SEntityTagQuery, SInteract,
    SJigsawGenerate, SLockDifficulty, SMoveVehicle, SPaddleBoat, SPickItemFromBlock, SPlaceRecipe,
    SPlayPingRequest, SPlayPong, SPlayResourcePack, SPlayerAbilities, SPlayerAction,
    SPlayerCommand, SPlayerInput, SPlayerLoaded, SPlayerPosition, SPlayerPositionRotation,
    SPlayerRotation, SPlayerSession, SRecipeBookChangeSettings, SRecipeBookSeenRecipe, SRenameItem,
    SSeenAdvancement, SSelectTrade, SSetBeacon, SSetCommandBlock, SSetCommandMinecart,
    SSetCreativeSlot, SSetGameRule, SSetHeldItem, SSetJigsawBlock, SSetPlayerGround,
    SSetStructureBlock, SSetTestBlock, SSpectateEntity, SSwingArm, STeleportToEntity,
    STestInstanceBlockAction, SUpdateSign, SUseItem, SUseItemOn, Status,
};
use pumpkin_protocol::packet::MultiVersionJavaPacket;
use pumpkin_protocol::{
    ClientPacket, ConnectionState, PacketDecodeError, RawPacket, ServerPacket,
    codec::var_int::VarInt,
    java::{
        client::{config::CConfigDisconnect, login::CLoginDisconnect, play::CBundleDelimiter},
        packet_decoder::TCPNetworkDecoder,
        packet_encoder::TCPNetworkEncoder,
    },
    ser::{NetworkReadExt, NetworkWriteExt, WritingError},
};
use pumpkin_util::math::vector2::Vector2;
use pumpkin_util::text::TextComponent;
use pumpkin_util::version::JavaMinecraftVersion;
use tokio::{
    io::{AsyncRead, AsyncWrite, BufReader, BufWriter},
    sync::{mpsc, oneshot},
};
use tokio::{
    sync::mpsc::{UnboundedReceiver, UnboundedSender},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, error, warn};

/// The client-to-server half of a Java connection: a TCP socket, or an in-memory pipe when the
/// server is embedded in a client.
pub type JavaReadHalf = Box<dyn AsyncRead + Send + Sync + Unpin>;
/// The server-to-client half of a Java connection.
pub type JavaWriteHalf = Box<dyn AsyncWrite + Send + Sync + Unpin>;

pub mod chunk_data;
pub mod handshake;
pub mod login;
mod outgoing;
pub mod pending;
pub mod play;
pub mod recipe_helper;
pub mod status;
pub mod versions;
mod waypoint_lease;

pub use waypoint_lease::{WaypointLease, WaypointLeaseError};

pub use chunk_data::{CChunkData, ChunkLightExt};
use outgoing::{
    ChunkBatch, ChunkBatchPacket, DISCONNECT_FLUSH_TIMEOUT, OutgoingPacket, PacketGroup,
    TickPackets, Transform, Transformed, TransformedExtra, reserve_bytes,
    run_outgoing_packet_writer_with_capacity_released, wait_for_write,
};
pub use versions::JavaVersions;

/// What [`JavaClient::try_enqueue_packet_data_tracked`] did with a packet.
pub enum Enqueued {
    /// Not queued (closed, buffer full).
    Dropped,
    /// Queued; nothing can cancel it any more.
    Queued,
    /// Queued; a packet event or a dropped batch start can still cancel it.
    Tracked(oneshot::Receiver<bool>),
}

use arc_swap::ArcSwap;
use pending::PendingConnection;

use crate::entity::player::Player;
use crate::net::chunk_sender::{ChunkSendOutcome, DeliveryFailure};
use crate::net::{
    ClientPlatform, GameProfile, PacketRateLimiter, PlayerConfig, decrement_pending_bytes,
};
use crate::plugin::api::events::world::chunk_send::ChunkSend;
use crate::plugin::player::player_custom_payload::PlayerCustomPayloadEvent;
use crate::plugin::server::packet::PacketSentEvent;
use crate::{error::PumpkinError, server::Server};

/// Packet id followed by its payload, as the outgoing writer expects it.
fn frame_packet(packet_id: i32, payload: &[u8]) -> Option<Bytes> {
    let mut framed = Vec::with_capacity(5 + payload.len());
    framed.write_var_int(&VarInt(packet_id)).ok()?;
    framed.extend_from_slice(payload);
    Some(framed.into())
}

fn can_bundle_motion_extras<'a>(
    version: JavaMinecraftVersion,
    extras: impl IntoIterator<Item = &'a Bytes>,
) -> bool {
    use pumpkin_data::packet::clientbound::play::{
        BUNDLE_DELIMITER, DISCONNECT, START_CONFIGURATION, TRANSFER,
    };
    let extras: Vec<&Bytes> = extras.into_iter().collect();
    // Vanilla BundlerInfo limits the contents to 4096 packets including both primaries.
    extras.is_empty()
        || (version == CURRENT_MC_VERSION
            && extras.len() <= 4096 - 2
            && extras.iter().all(|extra| {
                extra.as_ref().get_var_int().is_ok_and(|id| {
                    ![
                        BUNDLE_DELIMITER.0,
                        START_CONFIGURATION.0,
                        DISCONNECT.0,
                        TRANSFER.0,
                    ]
                    .contains(&id.0)
                })
            }))
}

struct OutgoingEvent {
    player: Arc<Player>,
    server: Arc<Server>,
    version: JavaMinecraftVersion,
}

fn packet_sent_event(player: Arc<Player>, data: &Bytes) -> Option<PacketSentEvent> {
    let mut reader = data.as_ref();
    let packet_id = reader.get_var_int().ok()?.0;
    let payload = data.slice(data.len() - reader.len()..);
    Some(PacketSentEvent::new_raw(player, packet_id, payload))
}

fn finish_outgoing_event(
    data: Bytes,
    event: PacketSentEvent,
    version: JavaMinecraftVersion,
    waypoint: &Arc<waypoint_lease::WaypointShared>,
) -> Transformed {
    let current_version = version == CURRENT_MC_VERSION;
    let extras = event
        .extra_packets
        .into_iter()
        .filter_map(|(id, payload)| {
            let data = frame_packet(id, &payload)?;
            if !current_version || !waypoint_lease::is_waypoint_packet(data.as_ref(), version) {
                return Some(TransformedExtra::plain(data));
            }
            match waypoint.prepare_waypoint_extra(data.as_ref(), version) {
                Ok(waypoint) => Some(TransformedExtra { data, waypoint }),
                Err(()) => None,
            }
        })
        .collect();
    let packet = if event.cancelled {
        None
    } else if current_version {
        (!waypoint.rejects_waypoint_packet(data.as_ref(), version)).then_some(data)
    } else {
        frame_packet(event.packet_id, &event.payload)
            .filter(|packet| !waypoint.rejects_waypoint_packet(packet.as_ref(), version))
    };
    Transformed { packet, extras }
}

/// Regions can still be broadcasting after the server has flushed the tick.
pub(crate) struct PacketBatch(Vec<Arc<ClientPlatform>>);

impl PacketBatch {
    pub(crate) fn new<'a>(players: impl Iterator<Item = &'a Player>) -> Self {
        let mut batch = Self(Vec::with_capacity(players.size_hint().0));
        for player in players {
            if let Some(java) = player.client.java() {
                java.tick_packets.lock().holds += 1;
                batch.0.push(player.client.clone());
            }
        }
        batch
    }
}

impl Drop for PacketBatch {
    fn drop(&mut self) {
        for client in &self.0 {
            if let Some(java) = client.java() {
                let mut buffer = java.tick_packets.lock();
                buffer.holds -= 1;
                if buffer.holds == 0 && java.tick_packets.flush_holds.load(Ordering::Acquire) == 0 {
                    buffer.submit(java);
                }
            }
        }
    }
}

#[repr(C)]
pub struct JavaClient {
    pub id: u64,
    /// The protocol the client speaks. Play packets are always encoded/decoded as
    /// `CURRENT_MC_VERSION`. Older clients are not admitted; the packet events are the hook
    /// for a plugin that converts them.
    pub version: AtomicCell<JavaMinecraftVersion>,
    /// The client's game profile information. Direct field (lock-free).
    pub gameprofile: GameProfile,
    /// The client's configuration settings. Lock-free `ArcSwap`.
    pub config: ArcSwap<PlayerConfig>,
    /// The Address used to connect to the Server, Sent in the Handshake. Direct field.
    pub server_address: String,
    pub(crate) server_port: u16,
    /// The current connection state of the client (e.g., Handshaking, Status, Play).
    ///
    /// A Play transition on a published client must use [`Self::store_play_state`], which gates
    /// in-flight waypoint lease work.
    pub connection_state: AtomicCell<ConnectionState>,
    /// The client's IP address. Direct field (lock-free).
    pub address: SocketAddr,
    /// The client's brand or modpack information. Lock-free `ArcSwap`.
    pub brand: ArcSwap<Option<String>>,
    /// Associated player reference. Lock-free `ArcSwap`.
    pub player: ArcSwap<Option<Arc<Player>>>,
    pub(crate) spawn_pending: AtomicBool,
    pub(crate) join_event: AtomicCell<JoinEventState>,
    pub(crate) world_transfers: TaskTracker,
    /// A collection of tasks associated with this client. The tasks await completion when removing the client.
    tasks: TaskTracker,
    rt_handle: tokio::runtime::Handle,
    /// An notifier that is triggered when this client is closed.
    close_token: CancellationToken,
    disconnect_reason: std::sync::OnceLock<String>,
    chat_queue: std::sync::Mutex<Option<mpsc::Sender<QueuedChatPacket>>>,
    /// Per-connection FIFO of serialized packets (vanilla Netty eventLoop).
    /// Unbounded like vanilla; `MAX_PENDING_BYTES` is the limit.
    outgoing_packet_queue_send: UnboundedSender<OutgoingPacket>,
    outgoing_packet_queue_recv: Option<UnboundedReceiver<OutgoingPacket>>,
    /// Tracks total buffered payload bytes in the outgoing queue.
    pub pending_bytes: Arc<AtomicUsize>,
    /// Host-owned tracked-waypoint identities committed to this connection, see
    /// [`waypoint_lease`]. Each record keeps its per-commit generation and owner so a reused
    /// identifier cannot make a stale lease handle release or update the replacement. Pending
    /// untracks are bounded with the active records and retried when outbound capacity returns.
    waypoint: Arc<waypoint_lease::WaypointShared>,
    /// Next generation handed to a committed lease. Generations are never reused.
    next_waypoint_lease_generation: AtomicU64,
    /// The packet encoder for outgoing packets.
    network_writer: std::sync::Mutex<Option<TCPNetworkEncoder<BufWriter<JavaWriteHalf>>>>,
    /// The packet decoder for incoming packets.
    network_reader: std::sync::Mutex<Option<TCPNetworkDecoder<BufReader<JavaReadHalf>>>>,
    /// Keep Alive:
    ///
    /// Whether we are waiting for a response after sending a keep alive packet.
    pub wait_for_keep_alive: AtomicBool,
    /// Set to `true` when any movement packet is received this tick.
    /// On `SClientTickEnd` (≥1.21.4), if still `false`, the player's known
    /// movement is zeroed (they stood still). Matches vanilla's `receivedMovementThisTick`.
    pub received_movement_this_tick: AtomicBool,
    /// The keep alive packet payload we send. The client should respond with the same id.
    pub keep_alive_id: AtomicCell<i64>,
    /// The last time we sent a keep alive packet.
    pub last_keep_alive_time: AtomicCell<Instant>,
    /// The last time any packet was received from the client.
    pub last_packet_time: AtomicCell<Instant>,
    /// Recent in-flight keep alive IDs with their sent timestamps.
    pub pending_keep_alives: std::sync::Mutex<Vec<(i64, Instant)>>,
    pub display_ping_ms: AtomicCell<Option<u32>>,

    pub packet_sequence: AtomicI32,
    /// Block entities whose data must be re-sent right after the next block-change ACK.
    /// Sending it earlier is dropped by the client while the position is still predicted.
    pub pending_block_entity_resync: std::sync::Mutex<Vec<pumpkin_util::math::position::BlockPos>>,
    /// Packet rate limiter for incoming client packets.
    pub packet_limiter: PacketRateLimiter,
    /// ID of the last vehicle ridden by this player.
    pub last_vehicle_id: AtomicCell<Option<i32>>,
    /// Vanilla `dropSpamThrottler`: creative item drops, raised per drop and lowered each tick.
    pub drop_spam_count: AtomicI32,
    /// Vanilla `vehicleFirstGood*`: the controlled vehicle's position at the start of the tick.
    pub vehicle_first_good_pos: AtomicCell<pumpkin_util::math::vector3::Vector3<f64>>,
    /// Whether the player was floating on their last move packet.
    pub client_is_floating: AtomicBool,
    /// Consecutive ticks the player has been floating on foot.
    pub above_ground_tick_count: AtomicI32,
    /// Whether the player's controlled vehicle was floating on its last move packet.
    pub client_vehicle_is_floating: AtomicBool,
    /// Consecutive ticks the player has been floating a non-flying vehicle.
    pub above_ground_vehicle_tick_count: AtomicI32,
    /// The source and destination can both suspend a player's writer during a transfer.
    tick_packets: Arc<TickPackets>,
    /// Set by the outgoing writer while it runs a `PacketSentEvent` transform.
    writer_in_transform: Arc<AtomicBool>,
}

enum QueuedChatPacket {
    Acknowledgement(i32),
    Command(String),
    Message {
        message: String,
        timestamp: i64,
        salt: i64,
        signature: Option<Vec<u8>>,
        message_count: pumpkin_protocol::codec::var_int::VarInt,
        acknowledged: Vec<u8>,
        checksum: u8,
    },
}

/// Encodes one chunk for a viewer, obfuscating when anti-xray applies to them.
fn encode_chunk_payload(
    chunk: &SyncChunk,
    world: &crate::world::World,
    anti_xray: Option<&crate::antixray::AntiXray>,
) -> Result<crate::net::chunk_sender::EncodedChunk, String> {
    use crate::net::chunk_sender::EncodedChunk;
    let Some(anti_xray) = anti_xray else {
        let mut buf = Vec::with_capacity(32 * 1024);
        buf.write_var_int(&VarInt(CChunkData::to_id(CURRENT_MC_VERSION)))
            .map_err(|err| err.to_string())?;
        let biomes = chunk_data::section_biomes(chunk, &world.level);
        CChunkData::new(chunk, &biomes, world.dimension.has_skylight)
            .write_packet_data(&mut buf, &CURRENT_MC_VERSION)
            .map_err(|err| err.to_string())?;
        return Ok(EncodedChunk::new(chunk, Bytes::from(buf)));
    };

    // Shared finished payload, already obfuscated.
    let base = crate::net::chunk_sender::ChunkSender::cache_base_payload(
        &world.anti_xray_base_cache,
        Vector2::new(chunk.x, chunk.z),
        chunk,
        anti_xray,
        &world.level,
    )
    .ok_or_else(|| "Failed to cache chunk data".to_string())?;
    Ok(EncodedChunk::masked(chunk, base))
}

async fn next_chat_packet(
    receiver: &mut mpsc::Receiver<QueuedChatPacket>,
    close_token: &CancellationToken,
) -> Option<QueuedChatPacket> {
    tokio::select! {
        biased;
        () = close_token.cancelled() => None,
        packet = receiver.recv() => packet,
    }
}

#[cfg(test)]
mod chat_queue_tests {
    use super::*;

    #[tokio::test]
    async fn acknowledgement_and_command_keep_enqueue_order() {
        let (sender, mut receiver) = mpsc::channel(3);
        let close_token = CancellationToken::new();
        assert!(
            sender
                .send(QueuedChatPacket::Acknowledgement(1))
                .await
                .is_ok()
        );
        assert!(
            sender
                .send(QueuedChatPacket::Command("nc".to_owned()))
                .await
                .is_ok()
        );
        assert!(
            sender
                .send(QueuedChatPacket::Acknowledgement(2))
                .await
                .is_ok()
        );

        assert!(matches!(
            next_chat_packet(&mut receiver, &close_token).await,
            Some(QueuedChatPacket::Acknowledgement(1))
        ));
        assert!(matches!(
            next_chat_packet(&mut receiver, &close_token).await,
            Some(QueuedChatPacket::Command(command)) if command == "nc"
        ));
        assert!(matches!(
            next_chat_packet(&mut receiver, &close_token).await,
            Some(QueuedChatPacket::Acknowledgement(2))
        ));
    }

    #[tokio::test]
    async fn cancellation_discards_ready_queued_work() {
        let (sender, mut receiver) = mpsc::channel(1);
        let close_token = CancellationToken::new();
        assert!(
            sender
                .send(QueuedChatPacket::Command("nc".to_owned()))
                .await
                .is_ok()
        );
        close_token.cancel();

        assert!(
            next_chat_packet(&mut receiver, &close_token)
                .await
                .is_none()
        );
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum JoinEventState {
    Pending,
    Finished,
    Announced,
}

impl JavaClient {
    fn enqueue_chat_packet(
        &self,
        client_platform: Arc<ClientPlatform>,
        player: &Arc<Player>,
        server: &Arc<Server>,
        packet: QueuedChatPacket,
    ) {
        const CHAT_QUEUE_CAPACITY: usize = 64;

        if self.is_closed() {
            return;
        }

        let mut queue = self
            .chat_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if queue.is_none() {
            let (sender, mut receiver) = mpsc::channel(CHAT_QUEUE_CAPACITY);
            let player = player.clone();
            let server = server.clone();
            let close_token = self.close_token.clone();
            let task_server = server.clone();
            server.spawn_task(async move {
                // Cancellation prevents starting queued work; an in-flight handler completes.
                while let Some(queued) = next_chat_packet(&mut receiver, &close_token).await {
                    let ClientPlatform::Java(client) = client_platform.as_ref() else {
                        break;
                    };
                    match queued {
                        QueuedChatPacket::Acknowledgement(offset) => {
                            client.handle_chat_ack(
                                &player,
                                &SChatAck {
                                    offset: pumpkin_protocol::codec::var_int::VarInt(offset),
                                },
                            );
                        }
                        QueuedChatPacket::Command(command) => {
                            let packet = SChatCommand { command: &command };
                            client
                                .handle_chat_command(&player, &task_server, &packet)
                                .await;
                        }
                        QueuedChatPacket::Message {
                            message,
                            timestamp,
                            salt,
                            signature,
                            message_count,
                            acknowledged,
                            checksum,
                        } => {
                            let packet = SChatMessage {
                                message: &message,
                                timestamp,
                                salt,
                                signature: signature.as_deref(),
                                message_count,
                                acknowledged: &acknowledged,
                                checksum,
                            };
                            client
                                .handle_chat_message(&task_server, &player, packet)
                                .await;
                        }
                    }
                }
            });
            *queue = Some(sender);
        }

        let Some(sender) = queue.as_ref() else {
            return;
        };
        if sender.try_send(packet).is_err() {
            self.close();
        }
    }

    #[must_use]
    pub fn from_pending(
        pending: PendingConnection,
        gameprofile: GameProfile,
        config: PlayerConfig,
    ) -> Self {
        let (send, recv) = tokio::sync::mpsc::unbounded_channel();
        let waypoint = Arc::new(waypoint_lease::WaypointShared::new(
            pending.connection_state.load() == ConnectionState::Play
                && waypoint_lease::has_waypoint_packet(pending.version.load()),
        ));

        Self {
            id: pending.id,
            gameprofile,
            config: ArcSwap::from_pointee(config),
            server_address: pending.server_address,
            server_port: pending.server_port,
            address: pending.address,
            connection_state: pending.connection_state,
            close_token: pending.close_token,
            disconnect_reason: std::sync::OnceLock::new(),
            chat_queue: std::sync::Mutex::new(None),
            spawn_pending: AtomicBool::new(false),
            join_event: AtomicCell::new(JoinEventState::Pending),
            world_transfers: TaskTracker::new(),
            tasks: TaskTracker::new(),
            rt_handle: tokio::runtime::Handle::current(),
            outgoing_packet_queue_send: send,
            outgoing_packet_queue_recv: Some(recv),
            pending_bytes: Arc::new(AtomicUsize::new(0)),
            waypoint,
            next_waypoint_lease_generation: AtomicU64::new(1),
            version: pending.version,
            network_writer: std::sync::Mutex::new(Some(pending.network_writer)),
            network_reader: std::sync::Mutex::new(Some(pending.network_reader)),
            brand: ArcSwap::from_pointee(pending.brand),
            player: ArcSwap::from_pointee(None),
            wait_for_keep_alive: AtomicBool::new(false),
            received_movement_this_tick: AtomicBool::new(false),
            keep_alive_id: AtomicCell::new(0),
            last_keep_alive_time: AtomicCell::new(Instant::now()),
            last_packet_time: AtomicCell::new(Instant::now()),
            pending_keep_alives: std::sync::Mutex::new(Vec::new()),
            display_ping_ms: AtomicCell::new(None),
            packet_sequence: AtomicI32::new(-1),
            pending_block_entity_resync: std::sync::Mutex::new(Vec::new()),
            packet_limiter: pending.packet_limiter,
            last_vehicle_id: AtomicCell::new(None),
            drop_spam_count: AtomicI32::new(0),
            vehicle_first_good_pos: AtomicCell::new(pumpkin_util::math::vector3::Vector3::default()),
            client_is_floating: AtomicBool::new(false),
            above_ground_tick_count: AtomicI32::new(0),
            client_vehicle_is_floating: AtomicBool::new(false),
            above_ground_vehicle_tick_count: AtomicI32::new(0),
            tick_packets: Arc::default(),
            writer_in_transform: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Vanilla `ServerCommonPacketListenerImpl.suspendFlushing`.
    pub fn suspend_flushing(&self) {
        self.tick_packets
            .flush_holds
            .fetch_add(1, Ordering::Release);
    }

    pub fn reset_flying_ticks(&self) {
        self.client_is_floating.store(false, Ordering::Relaxed);
        self.above_ground_tick_count.store(0, Ordering::Relaxed);
        self.client_vehicle_is_floating
            .store(false, Ordering::Relaxed);
        self.above_ground_vehicle_tick_count
            .store(0, Ordering::Relaxed);
    }

    /// Flushes when the last tick using this connection finishes.
    pub fn resume_flushing(&self) {
        let previous = self.tick_packets.flush_holds.try_update(
            Ordering::AcqRel,
            Ordering::Acquire,
            |holds| holds.checked_sub(1),
        );
        if previous == Ok(1) {
            self.flush_channel();
        }
    }

    /// Flushes Channel even while suspended.
    pub fn flush_channel(&self) {
        if !self.send_ordered(OutgoingPacket::Flush, false) && !self.close_token.is_cancelled() {
            warn!(
                "Failed to queue flush for client {}: channel closed",
                self.id
            );
            self.close();
        }
    }

    /// Drops the player again when joining failed.
    pub fn clear_player(&self) {
        self.player.store(Arc::new(None));
    }

    pub fn set_player(&self, player: Arc<Player>) {
        self.player.store(Arc::new(Some(player)));
    }

    async fn read_player_packet(
        &self,
        network_reader: &mut TCPNetworkDecoder<BufReader<JavaReadHalf>>,
        server: &Server,
    ) -> Result<Option<(RawPacket, Instant)>, TextComponent> {
        let packet = match network_reader.get_raw_packet().await {
            Ok(packet) => packet,
            Err(PacketDecodeError::ConnectionClosed) => {
                self.record_disconnect("connection closed by peer");
                return Ok(None);
            }
            Err(err) => {
                debug!("Failed to decode packet from client {}: {}", self.id, err);
                let text = format!("Error while reading incoming packet {err}");
                return Err(TextComponent::text(text));
            }
        };
        let decoded = Instant::now();
        self.last_packet_time.store(decoded);

        if !self.packet_limiter.check_packet() {
            warn!(
                "Client {} ({}) exceeded packet rate limit (rate: {}/s)",
                self.id,
                self.gameprofile.name,
                self.packet_limiter.max_rate()
            );
            return Err(TextComponent::text(
                server
                    .advanced_config
                    .networking
                    .java
                    .packet_limiter
                    .kick_message
                    .clone(),
            ));
        }
        Ok(Some((packet, decoded)))
    }

    pub async fn progress_player_packets(&self, player: &Arc<Player>, server: &Arc<Server>) {
        self.progress_with_spawn(player, server, std::future::ready(true))
            .await;
    }

    pub(crate) async fn progress_with_spawn(
        &self,
        player: &Arc<Player>,
        server: &Arc<Server>,
        spawn: impl Future<Output = bool>,
    ) {
        let Some(mut network_reader) = self
            .network_reader
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        else {
            return;
        };

        let play_start = Instant::now();
        // Keep a partial frame alive across spawn completion.
        let packets = stream::unfold(&mut network_reader, |reader| async move {
            self.read_player_packet(reader, server)
                .await
                .transpose()
                .map(|packet| (packet, reader))
        });
        let keep_alives =
            self.send_keep_alives(server.advanced_config.networking.java.keep_alive_time);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        let spawn_timeout = tokio::time::sleep_until(deadline);
        tokio::pin!(packets, spawn, spawn_timeout, keep_alives);
        let mut joining = true;
        let mut buffered = Vec::new();
        let mut buffered_bytes = 0;
        let mut probe_interval = tokio::time::interval(std::time::Duration::from_secs(1));
        probe_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut probe_id = 0x4c58_0000_i32;
        let mut sent: Option<Instant> = None;
        let native_protocol = self.version.load() == CURRENT_MC_VERSION;

        let timeout_reason = || {
            pumpkin_macros::translate_cross!(
                translation::java::DISCONNECT_TIMEOUT,
                translation::bedrock::DISCONNECT_TIMEOUT
            )
        };
        let kick_reason = loop {
            tokio::select! {
                biased;
                () = server.stop_token.cancelled(), if joining => {
                    self.record_disconnect("server stopped during join");
                    break None;
                }
                () = &mut spawn_timeout, if joining => {
                    break Some(timeout_reason());
                }
                spawned = &mut spawn, if joining => {
                    if !spawned || self.is_closed() || server.stop_token.is_cancelled() {
                        return;
                    }
                    joining = false;
                    if self.spawn_pending.swap(false, Ordering::AcqRel) {
                        self.last_packet_time.store(Instant::now());
                    }
                    for packet in std::mem::take(&mut buffered) {
                        player.enqueue_java_packet(server, packet);
                    }
                }
                () = self.close_token.cancelled() => break None,
                () = &mut keep_alives, if !joining => {
                    break Some(timeout_reason());
                }
                _ = probe_interval.tick(), if !joining && native_protocol => {
                    if let Some(start) = sent {
                        if start.elapsed().as_secs() < 5 {
                            continue;
                        }
                        self.display_ping_ms.store(None);
                    }
                    probe_id = probe_id.wrapping_add(1);
                    sent = self.try_send_packet(&CPlayPing::new(probe_id)).then(Instant::now);
                }
                result = packets.next() => {
                    let (packet, decoded) = match result {
                        Some(Ok(packet)) => packet,
                        Some(Err(reason)) => break Some(reason),
                        None => break None,
                    };
                    if let Some(start) = sent
                        && packet.id == SPlayPong::to_id(CURRENT_MC_VERSION)
                        && packet.payload.as_ref() == probe_id.to_be_bytes()
                    {
                        self.display_ping_ms.store(Some(start.elapsed().as_millis() as u32));
                        sent = None;
                    }
                    let ingress_us = u64::try_from(decoded.duration_since(play_start).as_micros()).ok();
                    let queued = (packet, ingress_us);
                    if joining {
                        buffered_bytes += std::mem::size_of_val(&queued) + queued.0.payload.len();
                        if buffered_bytes > pumpkin_protocol::MAX_PACKET_DATA_SIZE {
                            self.record_disconnect("join packet buffer exceeded");
                            break None;
                        }
                        buffered.push(queued);
                    } else {
                        player.enqueue_java_packet(server, queued);
                    }
                }
            }
        };

        // Stop admitting packets before waiting for the disconnect to flush.
        if let Some(reason) = kick_reason {
            if joining {
                self.try_kick(&reason);
            } else {
                self.kick(reason).await;
            }
        }
        if joining {
            drop(buffered);
            self.close();
            // Let a running join handler finish within the original spawn deadline.
            let grace = deadline.min(tokio::time::Instant::now() + DISCONNECT_FLUSH_TIMEOUT);
            let _ = tokio::time::timeout_at(grace, spawn).await;
        }
    }

    pub async fn await_tasks(&self) {
        self.tasks.close();
        self.tasks.wait().await;
    }

    /// Spawns a task associated with this client. All tasks spawned with this method are awaited
    /// when the client. This means tasks should complete in a reasonable amount of time or select
    /// on `Self::await_close_interrupt` to cancel the task when the client is closed
    ///
    /// Returns an `Option<JoinHandle<F::Output>>`. If the client is closed, this returns `None`.
    pub fn spawn_task<F>(&self, task: F) -> Option<JoinHandle<F::Output>>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        if self.close_token.is_cancelled() {
            None
        } else {
            Some(self.tasks.spawn_on(task, &self.rt_handle))
        }
    }

    /// Sends chunks and reports a chunk as delivered once the writer confirms it.
    pub async fn send_chunks(&self, chunks: &[SyncChunk]) -> ChunkSendOutcome {
        let mut outcome = ChunkSendOutcome::default();
        // A handler calling back into this client cannot wait for its own writer. Checked
        // before `ChunkSend` and the encoding, which the retry would repeat. Unreported
        // chunks count as deferred.
        if self.writer_in_transform.load(Ordering::Acquire) {
            return outcome;
        }
        let player = self.player.load_full();
        let Some(player) = player.as_ref() else {
            return outcome;
        };
        let world = player.world();
        let Some(server) = world.server.upgrade() else {
            return outcome;
        };

        let valid_chunks = ChunkSend::filter(&server, &world, chunks).await;
        outcome.record_cancelled(chunks, &valid_chunks);
        if valid_chunks.is_empty() {
            return outcome;
        }
        let valid_positions: Vec<_> = valid_chunks
            .iter()
            .map(|chunk| Vector2::new(chunk.x, chunk.z))
            .collect();

        let modify = world
            .anti_xray
            .as_ref()
            .is_some_and(|anti_xray| anti_xray.should_modify(&server, player));

        let (tx, rx) = oneshot::channel();
        let send_world = world.clone();
        server.compute_executor.spawn(move || {
            let anti_xray = if modify {
                world.anti_xray.as_ref()
            } else {
                None
            };
            let mut serialized = Vec::with_capacity(valid_chunks.len());
            for chunk in valid_chunks {
                let pos = Vector2::new(chunk.x, chunk.z);
                match encode_chunk_payload(&chunk, &world, anti_xray) {
                    Ok(payload) => serialized.push((pos, Some(payload))),
                    Err(err) => {
                        error!("Failed to write chunk data: {err}");
                        serialized.push((pos, None));
                    }
                }
            }
            let _ = tx.send(serialized);
        });

        let Ok(serialized) = rx.await else {
            // Encoding task died -> counts as an encode failure for every chunk
            outcome.failed.extend(
                valid_positions
                    .into_iter()
                    .map(|pos| (pos, DeliveryFailure::Unencodable)),
            );
            return outcome;
        };
        if serialized.iter().all(|(_, data)| data.is_none()) {
            outcome.failed.extend(
                serialized
                    .into_iter()
                    .map(|(pos, _)| (pos, DeliveryFailure::Unencodable)),
            );
            return outcome;
        }

        let uses_chunk_batches = self.version.load() >= JavaMinecraftVersion::V_1_20_2;
        if let Err(failure) = self.begin_chunk_send(uses_chunk_batches).await {
            outcome
                .failed
                .extend(serialized.into_iter().map(|(pos, data)| {
                    (
                        pos,
                        if data.is_some() {
                            failure
                        } else {
                            DeliveryFailure::Unencodable
                        },
                    )
                }));
            return outcome;
        }

        // One FIFO per connection: batch start/data/end stay in enqueue order.
        for (pos, chunk_data) in serialized {
            let Some(chunk_data) = chunk_data else {
                outcome.failed.push((pos, DeliveryFailure::Unencodable));
                continue;
            };
            let completion = {
                let _order = send_world
                    .chunk_send_order
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !chunk_data.is_current(&send_world.level) {
                    outcome.failed.push((pos, DeliveryFailure::Deferred));
                    continue;
                }
                self.enqueue_for_write(chunk_data.payload, OutgoingPacket::high_priority)
            };
            match self.finish_chunk_packet(completion).await {
                Ok(()) => outcome.sent.push(pos),
                Err(failure) => outcome.failed.push((pos, failure)),
            }
        }

        // Every counted chunk has reached the writer's completion.
        if uses_chunk_batches {
            self.send_packet(&CChunkBatchEnd::new(outcome.sent.len() as u16))
                .await;
        }
        outcome
    }

    async fn begin_chunk_send(&self, uses_chunk_batches: bool) -> Result<(), DeliveryFailure> {
        if !uses_chunk_batches {
            return Ok(());
        }
        let start = self
            .serialize_packet(&CChunkBatchStart)
            .map_err(|_| DeliveryFailure::Deferred)?;
        self.finish_chunk_packet(self.enqueue_for_write(start, OutgoingPacket::high_priority))
            .await
    }

    async fn finish_chunk_packet(
        &self,
        completion: Option<oneshot::Receiver<bool>>,
    ) -> Result<(), DeliveryFailure> {
        // The center chunk needs writer confirmation even without packet handlers.
        if self.finish_write(completion, false).await {
            Ok(())
        } else if self.is_closed() {
            Err(DeliveryFailure::Deferred)
        } else {
            Err(DeliveryFailure::Cancelled)
        }
    }

    pub async fn enqueue_packet(&self, packet_data: Bytes) {
        self.enqueue_packet_data(packet_data).await;
    }

    #[allow(clippy::unused_async)]
    pub async fn enqueue_packet_data(&self, packet_data: Bytes) {
        self.try_enqueue_packet_data(packet_data);
    }

    /// Outbound choke point of all enqueue/send paths. `None` when the packet must be dropped.
    /// The `Transform`, if any, is run by the writer (see [`Self::outgoing_transform`]).
    fn reserve_pending_bytes(
        &self,
        packet_data: Bytes,
        observe: bool,
    ) -> Option<(Bytes, usize, Option<Transform>)> {
        if self.close_token.is_cancelled() {
            return None;
        }
        self.drain_pending_waypoint_untracks();
        let transform = self.outgoing_transform(observe);
        let packet_len = self.reserve_bytes(packet_data.len())?;
        Some((packet_data, packet_len, transform))
    }

    /// Adds `packet_len` to the pending bytes. `None` (and the connection closed) on overflow.
    fn reserve_bytes(&self, packet_len: usize) -> Option<usize> {
        let reserved = reserve_bytes(&self.pending_bytes, &self.close_token, self.id, packet_len);
        if reserved.is_none() {
            self.notify_capacity_released();
        }
        reserved
    }

    /// `PacketSentEvent` for clients the multiversion plugin admitted below
    /// `CURRENT_MC_VERSION`: it gets the 26.3 id + payload and rewrites both.
    /// A cancelled packet is dropped; the extra packets a handler added are sent either way.
    ///
    /// For clients on `CURRENT_MC_VERSION` the event is fired as a read-only observation
    /// (cancellable) for packets in the play state when `observe` is set, so packet-level
    /// plugins (anti-cheats, protocol libraries) see every outbound packet. `observe` is
    /// `false` for packets a plugin injected itself, to avoid echoing them back.
    fn outgoing_event(&self, observe: bool) -> Option<OutgoingEvent> {
        let version = self.version.load();
        if version == CURRENT_MC_VERSION
            && (!observe || !matches!(self.connection_state.load(), ConnectionState::Play))
        {
            return None;
        }
        let player = self.player.load_full();
        let player = player.as_ref().clone()?;
        let server = player.world().server.upgrade()?;
        if !server.plugin_manager.has_handlers::<PacketSentEvent>() {
            return None;
        }

        Some(OutgoingEvent {
            player,
            server,
            version,
        })
    }

    /// Defers packet events to the writer so tick-time enqueues never wait on plugins.
    fn outgoing_transform(&self, observe: bool) -> Option<Transform> {
        let outgoing = self.outgoing_event(observe)?;
        let waypoint = Arc::clone(&self.waypoint);
        Some(Box::new(move |data| {
            Box::pin(async move {
                let Some(event) = packet_sent_event(outgoing.player, &data) else {
                    return Transformed {
                        packet: Some(data),
                        extras: Vec::new(),
                    };
                };
                let event = outgoing
                    .server
                    .plugin_manager
                    .fire(&outgoing.server, event)
                    .await;
                finish_outgoing_event(data, event, outgoing.version, &waypoint)
            })
        }))
    }

    /// Translate the whole probe before emitting either delimiter. In particular
    /// a cancelled sign editor must never leave a standalone container close.
    pub fn enqueue_sign_probe(&self, packets: [Bytes; 5]) {
        use pumpkin_data::packet::clientbound::play::{
            BLOCK_ENTITY_DATA, BLOCK_UPDATE, CONTAINER_CLOSE, OPEN_SIGN_EDITOR,
        };
        let expected = [
            BLOCK_UPDATE,
            BLOCK_ENTITY_DATA,
            OPEN_SIGN_EDITOR,
            CONTAINER_CLOSE,
            BLOCK_UPDATE,
        ];
        if self.is_closed()
            || self.version.load() < JavaMinecraftVersion::V_1_21_5
            || packets.iter().zip(expected).any(|(data, id)| {
                !data
                    .as_ref()
                    .get_var_int()
                    .is_ok_and(|actual| actual.0 == id.0)
            })
        {
            return;
        }
        let Ok(delimiter) = Self::encode_packet(&CBundleDelimiter) else {
            return;
        };
        self.drain_pending_waypoint_untracks();
        let Some(reserved) =
            self.reserve_bytes(packets.iter().map(Bytes::len).sum::<usize>() + 2 * delimiter.len())
        else {
            return;
        };
        let members = packets.map(|data| (data, self.outgoing_transform(true)));
        let observed = members.iter().any(|(_, transform)| transform.is_some());
        let transform: Transform = Box::new(move |delimiter| {
            Box::pin(async move {
                let discard = || Transformed {
                    packet: None,
                    extras: Vec::new(),
                };
                let mut extras = Vec::with_capacity(6);
                for (data, transform) in members {
                    let data = if let Some(transform) = transform {
                        let result = transform(data).await;
                        let Some(packet) = result.packet else {
                            return discard();
                        };
                        if !result.extras.is_empty()
                            || !packet.as_ref().get_var_int().is_ok_and(|id| id.0 > 0)
                        {
                            return discard();
                        }
                        packet
                    } else {
                        data
                    };
                    extras.push(TransformedExtra::plain(data));
                }
                extras.push(TransformedExtra::plain(delimiter.clone()));
                Transformed {
                    packet: Some(delimiter),
                    extras,
                }
            })
        });
        self.queue_outgoing(
            OutgoingPacket::Data {
                data: delimiter,
                reserved,
                group: PacketGroup::Bundle { observed },
                transform: Some(transform),
                completion: None,
                chunk_batch: None,
                waypoint: None,
            },
            reserved,
        );
    }

    /// Keep a projectile's motion and power in one writer turn. A plugin can
    /// replace the viewer during either event, invalidating both packets.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn enqueue_entity_packets(
        &self,
        data: Bytes,
        power: Option<Bytes>,
        current: impl Fn() -> bool + Send + 'static,
        filter_stale: impl Fn(Bytes) -> Option<Bytes> + Send + 'static,
    ) {
        if self.close_token.is_cancelled() {
            return;
        }
        let first = self.outgoing_transform(true);
        if first.is_none() && power.is_none() {
            if let Some(len) = self.reserve_bytes(data.len()) {
                self.queue_outgoing(OutgoingPacket::normal(data), len);
            }
            return;
        }
        let version = self.version.load();
        let second = power.as_ref().and_then(|_| self.outgoing_transform(true));
        let group = if power.is_some() {
            PacketGroup::Bundle {
                observed: first.is_some() || second.is_some(),
            }
        } else {
            PacketGroup::Single
        };
        let Some(reserved) = self.reserve_bytes(data.len() + power.as_ref().map_or(0, Bytes::len))
        else {
            return;
        };
        let transform: Transform = Box::new(move |data| {
            Box::pin(async move {
                let mut bundle = power.is_some() && version >= JavaMinecraftVersion::V_1_19_4;
                let mut bundle_end = 0;
                let mut packets = Vec::new();
                let mut is_extra = Vec::new();
                for (data, transform) in
                    std::iter::once((data, first)).chain(power.map(|p| (p, second)))
                {
                    if !current() {
                        break;
                    }
                    let result = match transform {
                        Some(transform) => transform(data).await,
                        None => Transformed {
                            packet: Some(data),
                            extras: Vec::new(),
                        },
                    };
                    // Motion extras must follow motion, before power. Power extras
                    // can stay outside the closing delimiter.
                    bundle &= result.packet.is_some()
                        && (!packets.is_empty()
                            || can_bundle_motion_extras(
                                version,
                                result.extras.iter().map(|extra| &extra.data),
                            ));
                    if let Some(packet) = result.packet {
                        packets.push(TransformedExtra::plain(packet));
                        is_extra.push(false);
                    }
                    bundle_end = packets.len();
                    for extra in result.extras {
                        packets.push(extra);
                        is_extra.push(true);
                    }
                }
                if !current() {
                    let extras = if version == CURRENT_MC_VERSION {
                        packets
                            .into_iter()
                            .zip(is_extra)
                            .filter_map(|(extra, is_extra)| {
                                if !is_extra {
                                    return None;
                                }
                                let data = filter_stale(extra.data)?;
                                Some(TransformedExtra {
                                    data,
                                    waypoint: extra.waypoint,
                                })
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                    return Transformed {
                        packet: None,
                        extras,
                    };
                }
                if bundle && let Ok(delimiter) = Self::encode_packet(&CBundleDelimiter) {
                    packets.insert(0, TransformedExtra::plain(delimiter.clone()));
                    is_extra.insert(0, false);
                    packets.insert(bundle_end + 1, TransformedExtra::plain(delimiter));
                    is_extra.insert(bundle_end + 1, false);
                }
                let mut packets = packets.into_iter();
                let first = packets.next();
                let (packet, extras) = match first {
                    Some(first) if first.waypoint.is_none() => {
                        (Some(first.data), packets.collect())
                    }
                    Some(first) => {
                        let mut all = Vec::with_capacity(1 + packets.len());
                        all.push(first);
                        all.extend(packets);
                        (None, all)
                    }
                    None => (None, Vec::new()),
                };
                Transformed { packet, extras }
            })
        });
        self.queue_outgoing(
            OutgoingPacket::Data {
                data,
                reserved,
                group,
                transform: Some(transform),
                completion: None,
                chunk_batch: None,
                waypoint: None,
            },
            reserved,
        );
    }

    #[cfg(test)]
    pub(crate) async fn wait_for_packet(&self, packet: Bytes) -> bool {
        self.send_and_wait(packet, OutgoingPacket::high_priority, false)
            .await
    }

    pub fn try_enqueue_packet(&self, packet_data: Bytes) {
        self.try_enqueue_packet_data(packet_data);
    }

    /// `false` when the packet was dropped instead (closed, buffer full). A
    /// `PacketSentEvent` cancel happens later, on the writer; see
    /// [`Self::try_enqueue_packet_data_tracked`] to learn about it.
    pub fn try_enqueue_packet_data(&self, packet_data: Bytes) -> bool {
        self.enqueue_with_sample(packet_data, None)
    }

    pub(crate) fn enqueue_with_sample(
        &self,
        packet_data: Bytes,
        sample: Option<crate::server::perf_profiler::VelocitySample>,
    ) -> bool {
        let Some((packet_data, packet_len, transform)) =
            self.reserve_pending_bytes(packet_data, true)
        else {
            return false;
        };
        let mut packet = OutgoingPacket::normal(packet_data).with_transform(transform);
        if let Some(sample) = sample
            && let OutgoingPacket::Data { completion, .. } = &mut packet
        {
            *completion = Some(outgoing::Completion::Velocity(Box::new(sample)));
        }
        self.queue_outgoing(packet, packet_len)
    }

    /// Fast path for unobserved current-version play packets (e.g. player movement + head yaw),
    /// reserving bytes and locking `tick_packets` once for both packets.
    pub(crate) fn try_enqueue_unobserved_pair(&self, first: Bytes, second: Option<Bytes>) -> bool {
        if self.close_token.is_cancelled() {
            return false;
        }
        let total_len = first.len() + second.as_ref().map_or(0, Bytes::len);
        let Some(reserved) = self.reserve_bytes(total_len) else {
            return false;
        };
        let sent = self.send_ordered_pair(first, second);
        if !sent {
            decrement_pending_bytes(&self.pending_bytes, reserved);
        }
        sent
    }

    /// Fast path for a pre-collected batch of small unobserved current-version play packets,
    /// reserving bytes and locking `tick_packets` once for the entire viewer batch.
    pub(crate) fn try_enqueue_unobserved_batch(&self, packets: Vec<Bytes>) -> bool {
        if packets.is_empty() || self.close_token.is_cancelled() {
            return false;
        }
        let total_len: usize = packets.iter().map(Bytes::len).sum();
        let Some(reserved) = self.reserve_bytes(total_len) else {
            return false;
        };
        let unsent = self.send_ordered_batch(packets, reserved);
        if unsent > 0 {
            decrement_pending_bytes(&self.pending_bytes, unsent);
        }
        unsent == 0
    }

    /// Queues the start and returns a prerequisite for the rest of the batch.
    pub(super) fn try_enqueue_chunk_batch_start(&self) -> Option<Arc<ChunkBatch>> {
        let data = self.serialize_packet(&CChunkBatchStart).ok()?;
        let (data, len, transform) = self.reserve_pending_bytes(data, true)?;
        let batch = Arc::new(ChunkBatch::new(transform.is_none()));
        let mut packet = OutgoingPacket::normal(data);
        if transform.is_some() {
            packet = packet
                .with_transform(transform)
                .with_chunk_batch(ChunkBatchPacket::Start(batch.clone()));
        }
        self.queue_outgoing(packet, len).then_some(batch)
    }

    pub(super) fn try_enqueue_chunk_batch_end(
        &self,
        batch: &Arc<ChunkBatch>,
        queued: u16,
    ) -> Enqueued {
        // The queued count bounds the VarInt size of the writer's corrected count.
        let Ok(end) = self.serialize_packet(&CChunkBatchEnd::new(queued)) else {
            return Enqueued::Dropped;
        };
        self.try_enqueue_tracked(end, Some(ChunkBatchPacket::End(batch.clone(), queued)))
    }

    /// Tracks packets that can still be dropped by the writer. The result resolves to
    /// `true` once written and `false` when cancelled or skipped.
    pub(super) fn try_enqueue_packet_data_tracked(
        &self,
        packet_data: Bytes,
        batch: Option<&Arc<ChunkBatch>>,
    ) -> Enqueued {
        self.try_enqueue_tracked(
            packet_data,
            batch.map(|batch| ChunkBatchPacket::Chunk(batch.clone())),
        )
    }

    pub(crate) fn try_enqueue_position_sync(&self, data: Bytes) -> Enqueued {
        self.try_enqueue_tracked(data, None)
    }

    fn try_enqueue_tracked(&self, data: Bytes, batch: Option<ChunkBatchPacket>) -> Enqueued {
        let Some((packet_data, packet_len, transform)) = self.reserve_pending_bytes(data, true)
        else {
            return Enqueued::Dropped;
        };
        let (mut packet, outcome) =
            if transform.is_none() && batch.as_ref().is_none_or(ChunkBatchPacket::has_started) {
                (OutgoingPacket::normal(packet_data), Enqueued::Queued)
            } else {
                let (tx, rx) = oneshot::channel();
                (
                    OutgoingPacket::high_priority(packet_data, tx).with_transform(transform),
                    Enqueued::Tracked(rx),
                )
            };
        if let Some(batch) = batch {
            packet = packet.with_chunk_batch(batch);
        }
        if self.queue_outgoing(packet, packet_len) {
            outcome
        } else {
            Enqueued::Dropped
        }
    }

    /// Like [`Self::try_enqueue_packet_data`], but drops the packet unless `still_current`
    /// holds once the `PacketSentEvent` handlers ran, as they may have made it stale.
    pub fn try_enqueue_packet_data_if(
        &self,
        packet_data: Bytes,
        still_current: impl FnOnce() -> bool + Send + 'static,
    ) -> bool {
        let Some((data, len, transform)) = self.reserve_pending_bytes(packet_data, true) else {
            return false;
        };
        let transform = transform.map(|transform| -> Transform {
            Box::new(move |data| {
                Box::pin(async move {
                    let mut result = transform(data).await;
                    if !still_current() {
                        result.packet = None;
                    }
                    result
                })
            })
        });
        self.queue_outgoing(OutgoingPacket::normal(data).with_transform(transform), len)
    }

    /// Like [`Self::try_enqueue_packet_data`] but does not fire `PacketSentEvent` for
    /// current-version clients. For packets that a plugin already observed itself.
    pub fn try_enqueue_packet_data_unobserved(&self, packet_data: Bytes) -> bool {
        let Some((packet_data, packet_len, transform)) =
            self.reserve_pending_bytes(packet_data, false)
        else {
            return false;
        };
        self.queue_outgoing(
            OutgoingPacket::normal(packet_data).with_transform(transform),
            packet_len,
        )
    }

    /// Queues an already-formatted raw Java packet (`packet_id` + client-version `payload`)
    /// directly onto the wire queue without firing `PacketSentEvent`.
    /// Use this for packets independent of a tracking event.
    pub fn try_enqueue_raw_packet_direct(&self, packet_id: i32, payload: &[u8]) -> bool {
        if self.close_token.is_cancelled() {
            return false;
        }
        self.drain_pending_waypoint_untracks();
        let Some(packet_data) = frame_packet(packet_id, payload) else {
            return false;
        };
        let Some(packet_len) = self.reserve_bytes(packet_data.len()) else {
            return false;
        };
        self.queue_outgoing(OutgoingPacket::normal(packet_data), packet_len)
    }

    /// `false` once the writer is gone. Then the connection is closed.
    fn queue_outgoing(&self, packet: OutgoingPacket, packet_len: usize) -> bool {
        let is_waypoint = match &packet {
            OutgoingPacket::Data { data, .. } => {
                waypoint_lease::is_waypoint_packet(data.as_ref(), self.version.load())
            }
            OutgoingPacket::Flush => false,
        };
        if is_waypoint {
            self.queue_outgoing_checked_waypoint(packet, packet_len)
        } else {
            let queued = self.queue_outgoing_raw(packet, packet_len);
            if !queued {
                self.notify_capacity_released();
            }
            queued
        }
    }

    /// Queues without checking lease reservations. Used by lease-owned packets and by
    /// [`Self::queue_outgoing`] after its generic-path check.
    pub(in crate::net::java) fn queue_outgoing_raw(
        &self,
        packet: OutgoingPacket,
        packet_len: usize,
    ) -> bool {
        if self.send_ordered(packet, true) {
            return true;
        }
        decrement_pending_bytes(&self.pending_bytes, packet_len);
        // It is expected that the packet will fail if closed
        if !self.close_token.is_cancelled() {
            warn!(
                "Failed to add packet to the outgoing packet queue for client {}: channel closed",
                self.id
            );
            // Connection to the client closed since the stream is in an unknown state
            self.close();
        }
        false
    }

    pub async fn await_close_interrupt(&self) {
        self.close_token.cancelled().await;
    }

    /// Disconnect packet for the current state. `None` in handshake/status.
    fn serialize_disconnect(&self, reason: &TextComponent) -> Option<Bytes> {
        match self.connection_state.load() {
            ConnectionState::Login => {
                // TextComponent implements Serialize and writes in bytes instead of String
                let packet = CLoginDisconnect::new(
                    serde_json::to_string(&reason.0).unwrap_or_else(|_| String::new()),
                );
                self.serialize_packet(&packet).ok()
            }
            ConnectionState::Config => {
                let reason_text = reason.clone().get_text();
                let packet = CConfigDisconnect::new(&reason_text);
                self.serialize_packet(&packet).ok()
            }
            ConnectionState::Play => {
                let packet = CPlayDisconnect::new(reason);
                self.serialize_packet(&packet).ok()
            }
            _ => None,
        }
    }

    pub(crate) fn record_disconnect(&self, reason: &str) {
        self.disconnect_reason.get_or_init(|| reason.to_owned());
    }

    pub(crate) fn log_disconnect(&self) {
        let reason = self
            .disconnect_reason
            .get()
            .map_or("connection closed", String::as_str);
        tracing::info!(
            "{} disconnected (connection {}): {reason:?}",
            self.gameprofile.name,
            self.id
        );
    }

    pub fn try_kick(&self, reason: &TextComponent) {
        self.disconnect_reason
            .get_or_init(|| reason.clone().get_text_java());
        if let Some(data) = self.serialize_disconnect(reason) {
            let transform = self.outgoing_transform(false);
            let packet_len = data.len();
            let _ = self.pending_bytes.fetch_add(packet_len, Ordering::AcqRel);
            // The writer drains and flushes it after `close()`
            if !self.send_ordered(
                OutgoingPacket::normal(data).with_transform(transform),
                false,
            ) {
                decrement_pending_bytes(&self.pending_bytes, packet_len);
                self.notify_capacity_released();
                // Expected: the writer task is already gone.
                debug!(
                    "Disconnect packet for client {} dropped: outgoing packet queue closed",
                    self.id
                );
            }
        }
        self.close();
    }

    pub async fn kick(&self, reason: TextComponent) {
        self.kick_explicit(&reason, true).await;
    }

    pub async fn kick_explicit(&self, reason: &TextComponent, send_packet: bool) {
        self.disconnect_reason
            .get_or_init(|| reason.clone().get_text_java());
        if send_packet && let Some(data) = self.serialize_disconnect(reason) {
            // Stalled peer: never flushes -> Close anyway.
            let _ = tokio::time::timeout(
                DISCONNECT_FLUSH_TIMEOUT,
                self.send_and_wait(
                    data,
                    OutgoingPacket::flushed,
                    self.writer_in_transform.load(Ordering::Acquire),
                ),
            )
            .await;
        }
        self.close();
    }

    pub async fn send_packet_now(&self, packet: Bytes) {
        self.send_packet_now_data(packet).await;
    }

    /// Enqueues a packet and waits for the writer to write it into the `BufWriter`
    /// before the TCP flush. Returns `false` if enqueueing fails or the writer drops it.
    ///
    /// If the writer is already running a `PacketSentEvent` handler when the send starts,
    /// returns the enqueue result. A handler can still cancel the queued packet later.
    pub async fn send_packet_now_data(&self, packet: Bytes) -> bool {
        self.send_and_wait(
            packet,
            OutgoingPacket::high_priority,
            self.writer_in_transform.load(Ordering::Acquire),
        )
        .await
    }

    /// Enqueue and wait for the writer's completion, `Framed` or `Flushed` per `make`.
    /// `false` when the packet was dropped instead of queued, or cancelled by a
    /// `PacketSentEvent` handler.
    ///
    /// Called while this client's writer runs a `PacketSentEvent` handler (the handler
    /// itself sending to the player), it returns once the packet is queued: the writer
    /// only gets to it after the handler returns, so waiting would never end.
    async fn send_and_wait(
        &self,
        packet: Bytes,
        make: fn(Bytes, oneshot::Sender<bool>) -> OutgoingPacket,
        reentrant: bool,
    ) -> bool {
        self.finish_write(self.enqueue_for_write(packet, make), reentrant)
            .await
    }

    fn enqueue_for_write(
        &self,
        packet: Bytes,
        make: fn(Bytes, oneshot::Sender<bool>) -> OutgoingPacket,
    ) -> Option<oneshot::Receiver<bool>> {
        let (packet, packet_len, transform) = self.reserve_pending_bytes(packet, true)?;

        let (completion_tx, completion_rx) = oneshot::channel();
        self.queue_outgoing(
            make(packet, completion_tx).with_transform(transform),
            packet_len,
        )
        .then_some(completion_rx)
    }

    async fn finish_write(
        &self,
        completion: Option<oneshot::Receiver<bool>>,
        reentrant: bool,
    ) -> bool {
        let Some(completion_rx) = completion else {
            return false;
        };

        let written = wait_for_write(reentrant, completion_rx).await;
        if written.is_err() && !self.close_token.is_cancelled() {
            // The outgoing packet task dropped before confirming the write.
            self.close();
        }
        written.unwrap_or(false)
    }

    /// For layouts other than the current one; everything else uses [`Self::write_packet`].
    pub fn write_packet_for_version<P: ClientPacket>(
        packet: &P,
        version: JavaMinecraftVersion,
        write: impl Write,
    ) -> Result<(), WritingError> {
        pumpkin_protocol::java::packet_encoder::write_packet(packet, &version, write)
    }

    /// Writes the packet id and payload as `CURRENT_MC_VERSION`.
    pub fn write_packet<P: ClientPacket>(
        packet: &P,
        write: impl Write,
    ) -> Result<(), WritingError> {
        Self::write_packet_for_version(packet, CURRENT_MC_VERSION, write)
    }

    /// The bytes every Java client is sent, whatever its version. Older clients get them
    /// translated by a `PacketSentEvent` handler.
    pub fn encode_packet<P: ClientPacket>(packet: &P) -> Result<Bytes, WritingError> {
        Self::serialize_packet_for_version(packet, CURRENT_MC_VERSION)
    }

    pub fn serialize_packet_for_version<P: ClientPacket>(
        packet: &P,
        version: JavaMinecraftVersion,
    ) -> Result<Bytes, WritingError> {
        pumpkin_protocol::java::packet_encoder::serialize_packet(packet, &version)
    }

    /// [`Self::encode_packet`] as a method.
    pub fn serialize_packet<P: ClientPacket>(&self, packet: &P) -> Result<Bytes, WritingError> {
        Self::encode_packet(packet)
    }

    /// `false` when serialization or enqueueing fails (closed, buffer full). A
    /// `PacketSentEvent` cancel happens later, on the writer. See
    /// [`Self::try_enqueue_packet_data_tracked`] for the writer's result.
    pub fn try_send_packet<P: ClientPacket>(&self, packet: &P) -> bool {
        self.serialize_packet(packet)
            .is_ok_and(|data| self.try_enqueue_packet_data(data))
    }

    pub async fn send_packet<P: ClientPacket>(&self, packet: &P) {
        if let Ok(data) = self.serialize_packet(packet) {
            self.send_packet_now(data).await;
        }
    }

    pub async fn enqueue_client_packet<P: ClientPacket>(&self, packet: &P) {
        if let Ok(data) = self.serialize_packet(packet) {
            self.enqueue_packet(data).await;
        }
    }

    /// Handles an incoming packet, routing it to the appropriate handler based on the current connection state.
    ///
    /// This function takes a `RawPacket` and routes it to the corresponding handler based on the current connection state.
    /// It supports the following connection states:
    ///
    /// - **Handshake:** Handles handshake packets.
    /// - **Status:** Handles status request and ping packets.
    /// - **Login/Transfer:** Handles login and transfer packets.
    /// - **Config:** Handles configuration packets.
    pub fn start_outgoing_packet_task(&mut self) {
        let Some(packet_receiver) = self.outgoing_packet_queue_recv.take() else {
            return;
        };
        let close_token = self.close_token.clone();
        let pending_bytes = self.pending_bytes.clone();
        let Some(writer) = self
            .network_writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        else {
            return;
        };
        let id = self.id;
        let tick_packets = self.tick_packets.clone();
        let in_transform = self.writer_in_transform.clone();
        let waypoint = Arc::clone(&self.waypoint);
        let drain_sender = self.outgoing_packet_queue_send.clone();
        let drain_pending_bytes = self.pending_bytes.clone();
        let drain_close_token = self.close_token.clone();
        let capacity_released: Option<Arc<dyn Fn() + Send + Sync>> = Some(Arc::new(move || {
            waypoint_lease::WaypointShared::drain_pending_waypoint_untracks(
                &waypoint,
                &drain_sender,
                &drain_pending_bytes,
                &drain_close_token,
            );
        }));
        self.spawn_task(async move {
            run_outgoing_packet_writer_with_capacity_released(
                packet_receiver,
                writer,
                close_token,
                tick_packets,
                pending_bytes,
                id,
                in_transform,
                capacity_released,
            )
            .await;
        });
    }

    /// Closes the connection to the client.
    ///
    /// This function marks the connection as closed using an atomic flag. It's generally preferable
    /// to use the `kick` function if you want to send a specific message to the client explaining the reason for the closure.
    /// However, use `close` in scenarios where sending a message is not critical or might not be possible (e.g., sudden connection drop).
    ///
    /// # Notes
    ///
    /// This function does not attempt to send any disconnect packets to the client.
    /// Packets already queued are still written and flushed, bounded by `DISCONNECT_FLUSH_TIMEOUT`.
    pub fn close(&self) {
        self.close_token.cancel();
    }

    pub fn is_closed(&self) -> bool {
        self.close_token.is_cancelled()
    }

    pub(crate) fn prepare_play_packet(
        &self,
        player: &Arc<Player>,
        server: &Arc<Server>,
        mut packet: RawPacket,
        ingress_us: Option<u64>,
    ) -> Option<RawPacket> {
        if server
            .plugin_manager
            .has_handlers::<crate::plugin::server::packet::PacketReceivedEvent>()
        {
            let mut event = crate::plugin::server::packet::PacketReceivedEvent::new(
                player.clone(),
                packet.id,
                packet.payload,
            );
            event.ingress_us = ingress_us;
            event = server.plugin_manager.fire_blocking(server, event);
            if event.cancelled {
                if event.packet_id == SClickSlot::to_id(CURRENT_MC_VERSION) {
                    if let Ok(click) =
                        SClickSlot::read(&mut &event.payload[..], &CURRENT_MC_VERSION)
                    {
                        player.cancelled_click(click, true);
                    } else {
                        player.correct_plugin_prediction();
                    }
                }
                return None;
            }
            packet.id = event.packet_id;
            packet.payload = event.payload;
        }
        Some(packet)
    }

    pub(crate) fn needs_tick_preparation(&self, packet: &RawPacket) -> bool {
        packet.id == SChatCommand::to_id(CURRENT_MC_VERSION)
            || packet.id == SChatCommandSigned::to_id(CURRENT_MC_VERSION)
            || (packet.id == SChatMessage::to_id(CURRENT_MC_VERSION)
                && SChatMessage::read(&mut &packet.payload[..], &CURRENT_MC_VERSION)
                    .is_ok_and(|chat| chat.message.starts_with('/')))
    }

    #[expect(clippy::too_many_lines)]
    pub(crate) fn handle_play_packet(
        &self,
        player: &Arc<Player>,
        server: &Arc<Server>,
        packet: &RawPacket,
        timing: Option<(Instant, Instant)>,
        regions: &mut crate::world::PacketRegions<'_>,
    ) -> Result<(), Box<dyn PumpkinError>> {
        // The multiversion plugin has already translated the packet to the server version.
        let version = CURRENT_MC_VERSION;
        let (packet_id, mut payload) = (packet.id, &packet.payload[..]);
        match packet_id {
            id if id == SConfirmTeleport::to_id(version) => {
                let packet = SConfirmTeleport::read(&mut payload, &version)?;
                if regions.teleport(player, packet.teleport_id) {
                    self.handle_confirm_teleport(player, &packet);
                }
            }
            id if id == SChangeGameMode::to_id(version) => {
                self.handle_change_game_mode(
                    player,
                    &SChangeGameMode::read(&mut payload, &version)?,
                );
            }
            id if id == SChatAck::to_id(version) => {
                let packet = SChatAck::read(&mut payload, &version)?;
                let client_platform = player.client.clone();
                if let ClientPlatform::Java(client) = client_platform.as_ref() {
                    client.enqueue_chat_packet(
                        client_platform.clone(),
                        player,
                        server,
                        QueuedChatPacket::Acknowledgement(packet.offset.0),
                    );
                }
            }
            id if id == SChatCommand::to_id(version) => {
                let packet = SChatCommand::read(&mut payload, &version)?;
                let client_platform = player.client.clone();
                if let ClientPlatform::Java(client) = client_platform.as_ref() {
                    client.enqueue_chat_packet(
                        client_platform.clone(),
                        player,
                        server,
                        QueuedChatPacket::Command(packet.command.to_string()),
                    );
                }
            }
            id if id == SChatCommandSigned::to_id(version) => {
                let mut signed_payload = payload;
                let cmd =
                    if let Ok(signed) = SChatCommandSigned::read(&mut signed_payload, &version) {
                        signed.command.to_string()
                    } else {
                        SChatCommand::read(&mut payload, &version)?
                            .command
                            .to_string()
                    };
                let client_platform = player.client.clone();
                if let ClientPlatform::Java(client) = client_platform.as_ref() {
                    client.enqueue_chat_packet(
                        client_platform.clone(),
                        player,
                        server,
                        QueuedChatPacket::Command(cmd),
                    );
                }
            }
            id if id == SChatMessage::to_id(version) => {
                let packet = SChatMessage::read(&mut payload, &version)?;
                let msg = packet.message.to_string();
                let signature = packet.signature.map(<[u8]>::to_vec);
                let ack = packet.acknowledged.to_vec();
                let ts = packet.timestamp;
                let salt = packet.salt;
                let count = packet.message_count;
                let checksum = packet.checksum;
                let client_platform = player.client.clone();
                if let ClientPlatform::Java(client) = client_platform.as_ref() {
                    client.enqueue_chat_packet(
                        client_platform.clone(),
                        player,
                        server,
                        QueuedChatPacket::Message {
                            message: msg,
                            timestamp: ts,
                            salt,
                            signature,
                            message_count: count,
                            acknowledged: ack,
                            checksum,
                        },
                    );
                }
            }
            id if id == SClientInformationPlay::to_id(version) => {
                self.handle_client_information(
                    server,
                    player,
                    &SClientInformationPlay::read(&mut payload, &version)?,
                );
            }
            id if id == SClientCommand::to_id(version) => {
                self.handle_client_status(player, &SClientCommand::read(&mut payload, &version)?);
            }
            id if id == SPlayerInput::to_id(version) => {
                self.handle_player_input(
                    player,
                    &SPlayerInput::read(&mut payload, &version)?,
                    server,
                );
            }
            id if id == SMoveVehicle::to_id(version) => {
                let packet = SMoveVehicle::read(&mut payload, &version)?;
                self.handle_move_vehicle(player, &packet, server, regions);
            }
            id if id == SPaddleBoat::to_id(version) => {
                self.handle_paddle_boat(player, &SPaddleBoat::read(&mut payload, &version)?);
            }
            id if id == SInteract::to_id(version) => {
                let packet = SInteract::read(&mut payload, &version)?;
                let mut queued = None;
                if let Some((start, end)) = timing
                    && matches!(
                        ActionType::try_from(packet.r#type.0),
                        Ok(ActionType::Attack)
                    )
                {
                    server.perf_profiler.record_attack_wait(start, end);
                    queued = Some(start);
                }
                if let Some((target, action)) = regions.pending_interaction.take() {
                    Self::finish_interaction(
                        player,
                        &packet,
                        target,
                        action,
                        server,
                        queued,
                        regions,
                    );
                } else if regions.entity(packet.entity_id.0) {
                    self.handle_interact(player, &packet, server, queued, regions);
                }
            }
            id if id == SBundleItemSelected::to_id(version) => {
                self.handle_bundle_item_selected(
                    player,
                    &SBundleItemSelected::read(&mut payload, &version)?,
                );
            }
            id if id == SAttack::to_id(version) => {
                let packet = SAttack::read(&mut payload, &version)?;
                if let Some((start, end)) = timing {
                    server.perf_profiler.record_attack_wait(start, end);
                }
                if let Some((target, _)) = regions.pending_interaction.take() {
                    Self::finish_attack(
                        player,
                        packet.entity_id.0,
                        target,
                        server,
                        timing.map(|(start, _)| start),
                        regions,
                    );
                } else if regions.entity(packet.entity_id.0) {
                    self.handle_attack(
                        player,
                        &packet,
                        server,
                        timing.map(|(start, _)| start),
                        regions,
                    );
                }
            }
            id if id == STeleportToEntity::to_id(version) => {
                let packet = STeleportToEntity::read(&mut payload, &version)?;
                if regions.spectator_target(server, packet.target) {
                    self.handle_teleport_to_entity(player, &packet, server);
                }
            }
            id if id == pumpkin_protocol::java::server::play::SKeepAlive::to_id(version) => {
                self.handle_keep_alive(
                    player,
                    &pumpkin_protocol::java::server::play::SKeepAlive::read(
                        &mut payload,
                        &version,
                    )?,
                );
            }
            id if id == SClientTickEnd::to_id(version) => {
                self.handle_client_tick_end(player);
            }
            id if id == STestInstanceBlockAction::to_id(version) => {
                let packet = STestInstanceBlockAction::read(&mut payload, &version)?;
                if regions.block(packet.pos) {
                    self.handle_test_instance_block_action(player, &packet);
                }
            }
            id if id == SSetTestBlock::to_id(version) => {
                let packet = SSetTestBlock::read(&mut payload, &version)?;
                if regions.block(packet.position) {
                    self.handle_set_test_block(player, &packet);
                }
            }
            id if id == SDebugSubscriptionRequest::to_id(version) => {
                self.handle_debug_subscription_request(
                    player,
                    &SDebugSubscriptionRequest::read(&mut payload, &version)?,
                );
            }
            id if id == SDebugSampleSubscription::to_id(version) => {
                self.handle_debug_sample_subscription(
                    player,
                    &SDebugSampleSubscription::read(&mut payload, &version)?,
                );
            }
            id if id == SPlayerPosition::to_id(version) => {
                let packet = SPlayerPosition::read(&mut payload, &version)?;
                if regions.movement(packet.position) {
                    self.handle_position(player, server, &packet);
                }
            }
            id if id == SPlayerPositionRotation::to_id(version) => {
                let packet = SPlayerPositionRotation::read(&mut payload, &version)?;
                if regions.movement(packet.position) {
                    self.handle_position_rotation(player, server, &packet);
                }
            }
            id if id == SPlayerRotation::to_id(version) => {
                self.handle_rotation(
                    player,
                    server,
                    &SPlayerRotation::read(&mut payload, &version)?,
                );
            }
            id if id == SSetPlayerGround::to_id(version) => {
                self.handle_player_ground(
                    player,
                    server,
                    &SSetPlayerGround::read(&mut payload, &version)?,
                );
            }
            id if id == SPickItemFromBlock::to_id(version) => {
                let packet = SPickItemFromBlock::read(&mut payload, &version)?;
                if regions.block(packet.pos) {
                    self.handle_pick_item_from_block(player, &packet);
                }
            }
            id if id
                == pumpkin_protocol::java::server::play::SPickItemFromEntity::to_id(version) =>
            {
                let packet = pumpkin_protocol::java::server::play::SPickItemFromEntity::read(
                    &mut payload,
                    &version,
                )?;
                if regions.entity(packet.id.0) {
                    self.handle_pick_item_from_entity(player, &packet);
                }
            }
            id if id == SPlayerAbilities::to_id(version) => {
                self.handle_player_abilities(
                    player,
                    &SPlayerAbilities::read(&mut payload, &version)?,
                    server,
                );
            }
            id if id == SPlayerAction::to_id(version) => {
                let packet = SPlayerAction::read(&mut payload, &version)?;
                let digging = matches!(
                    Status::try_from(packet.status.0),
                    Ok(Status::StartedDigging | Status::CancelledDigging | Status::FinishedDigging)
                );
                if !digging || regions.block(packet.position) {
                    self.handle_player_action(player, &packet, server);
                }
            }
            id if id == SSetCommandBlock::to_id(version) => {
                let packet = SSetCommandBlock::read(&mut payload, &version)?;
                if regions.block(packet.pos) {
                    self.handle_set_command_block(player, &packet);
                }
            }
            id if id == SSetJigsawBlock::to_id(version) => {
                let packet = SSetJigsawBlock::read(&mut payload, &version)?;
                if regions.block(packet.pos) {
                    self.handle_set_jigsaw_block(player, &packet);
                }
            }
            id if id == SJigsawGenerate::to_id(version) => {
                let packet = SJigsawGenerate::read(&mut payload, &version)?;
                if regions.block(packet.pos) {
                    self.handle_jigsaw_generate(player, &packet);
                }
            }
            id if id == SPlayerCommand::to_id(version) => {
                self.handle_player_command(
                    player,
                    &SPlayerCommand::read(&mut payload, &version)?,
                    server,
                );
            }
            id if id == SPlayerLoaded::to_id(version) => {
                Self::handle_player_loaded(player);
            }
            id if id == SPlayPingRequest::to_id(version) => {
                self.handle_play_ping_request(&SPlayPingRequest::read(&mut payload, &version)?);
            }
            id if id == SClickSlot::to_id(version) => {
                player.on_slot_click(SClickSlot::read(&mut payload, &version)?, server);
            }
            id if id == SContainerButtonClick::to_id(version) => {
                player.on_container_button_click(&SContainerButtonClick::read(
                    &mut payload,
                    &version,
                )?);
            }
            id if id == SSetHeldItem::to_id(version) => {
                self.handle_set_held_item(
                    server,
                    player,
                    &SSetHeldItem::read(&mut payload, &version)?,
                );
            }
            id if id == SSetCreativeSlot::to_id(version) => {
                self.handle_set_creative_slot(
                    player,
                    SSetCreativeSlot::read(&mut payload, &version)?,
                )?;
            }
            id if id == SSwingArm::to_id(version) => {
                self.handle_swing_arm(server, player, &SSwingArm::read(&mut payload, &version)?);
            }
            id if id == SUpdateSign::to_id(version) => {
                let packet = SUpdateSign::read(&mut payload, &version)?;
                if regions.block(packet.location) {
                    self.handle_sign_update(player, &packet);
                }
            }
            id if id == SEditBook::to_id(version) => {
                self.handle_edit_book(player, &SEditBook::read(&mut payload, &version)?);
            }
            id if id == SUseItemOn::to_id(version) => {
                let packet = SUseItemOn::read(&mut payload, &version)?;
                if regions.block(packet.position) {
                    self.handle_use_item_on(player, &packet, server)?;
                }
            }
            id if id == SUseItem::to_id(version) => {
                self.handle_use_item(player, &SUseItem::read(&mut payload, &version)?, server);
            }
            id if id == SCommandSuggestion::to_id(version) => {
                self.handle_command_suggestion(
                    player,
                    &SCommandSuggestion::read(&mut payload, &version)?,
                    server,
                );
            }
            id if id == SPCookieResponse::to_id(version) => {
                self.handle_cookie_response(&SPCookieResponse::read(&mut payload, &version)?);
            }
            id if id == SCloseContainer::to_id(version) => {
                let close = SCloseContainer::read(&mut payload, &version)?;
                self.handle_close_container(player, close.window_id.0);
            }
            id if id == SChunkBatch::to_id(version) => {
                self.handle_chunk_batch(player, &SChunkBatch::read(&mut payload, &version)?);
            }
            id if id == SPlayerSession::to_id(version) => {
                let session = SPlayerSession::read(&mut payload, &version)?;
                let client_platform = player.client.clone();
                let player_c = player.clone();
                let server_c = server.clone();
                server.spawn_task(async move {
                    if let ClientPlatform::Java(client) = client_platform.as_ref() {
                        client
                            .handle_chat_session_update(&player_c, &server_c, session)
                            .await;
                    }
                });
            }
            id if id == SCustomPayload::to_id(version) => {
                let payload = SCustomPayload::read(&mut payload, &version)?;
                let channel_str = payload.channel.to_string();
                let event = PlayerCustomPayloadEvent::new(
                    player.clone(),
                    channel_str.clone(),
                    Bytes::copy_from_slice(payload.data),
                );
                server.plugin_manager.fire_blocking(server, event);

                if channel_str == "minecraft:register" {
                    if let Ok(channels_data) = std::str::from_utf8(payload.data) {
                        for ch in channels_data.split('\0') {
                            if !ch.is_empty() {
                                let mut reg_event = crate::plugin::api::events::player::player_register_channel::PlayerRegisterChannelEvent::new(
                                    player.clone(),
                                    ch.to_string(),
                                );
                                reg_event = server.plugin_manager.fire_blocking(server, reg_event);
                                let ch_event = crate::plugin::api::events::player::player_channel::PlayerChannelEvent {
                                    player: player.clone(),
                                    channel: ch.to_string(),
                                    cancelled: false,
                                };
                                server.plugin_manager.fire_blocking(server, ch_event);
                            }
                        }
                    }
                } else if channel_str == "minecraft:unregister"
                    && let Ok(channels_data) = std::str::from_utf8(payload.data)
                {
                    for ch in channels_data.split('\0') {
                        if !ch.is_empty() {
                            let mut unreg_event = crate::plugin::api::events::player::player_unregister_channel::PlayerUnregisterChannelEvent::new(
                                player.clone(),
                                ch.to_string(),
                            );
                            unreg_event = server.plugin_manager.fire_blocking(server, unreg_event);
                        }
                    }
                } else if channel_str == "minecraft:brand" {
                    use pumpkin_protocol::ser::NetworkReadSliceExt;
                    let mut brand_slice = payload.data;
                    if let Ok(brand) = brand_slice.get_str_bounded_borrowed(256) {
                        self.brand.store(Arc::new(Some(brand.to_string())));
                    }
                }
            }
            id if id == SRecipeBookChangeSettings::to_id(version) => {
                self.handle_recipe_book_change_settings(
                    server,
                    player,
                    &SRecipeBookChangeSettings::read(&mut payload, &version)?,
                );
            }
            id if id == SRecipeBookSeenRecipe::to_id(version) => {
                self.handle_recipe_book_seen_recipe(
                    server,
                    player,
                    &SRecipeBookSeenRecipe::read(&mut payload, &version)?,
                );
            }
            id if id == SRenameItem::to_id(version) => {
                player.on_rename_item(&SRenameItem::read(&mut payload, &version)?);
            }
            id if id == SPlaceRecipe::to_id(version) => {
                let packet = SPlaceRecipe::read(&mut payload, &version)?;
                self.handle_place_recipe(server, player, &packet);
            }
            id if id
                == pumpkin_protocol::java::server::play::SCustomClickAction::to_id(version) =>
            {
                let packet = pumpkin_protocol::java::server::play::SCustomClickAction::read(
                    &mut payload,
                    &version,
                )?;
                let event = crate::plugin::api::events::dialog::dialog_click_action::DialogClickActionEvent::new(
                    player.clone(),
                    packet.action_id.to_string(),
                    packet.payload.map(Bytes::copy_from_slice),
                );
                server.plugin_manager.fire_blocking(server, event);
            }
            id if id == SSelectTrade::to_id(version) => {
                self.handle_select_trade(player, &SSelectTrade::read(&mut payload, &version)?);
            }
            id if id == SSeenAdvancement::to_id(version) => {
                self.handle_seen_advancement(
                    player,
                    &SSeenAdvancement::read(&mut payload, &version)?,
                );
            }
            id if id == SPlayResourcePack::to_id(version) => {
                self.handle_play_resource_pack_response(
                    server,
                    player,
                    &SPlayResourcePack::read(&mut payload, &version)?,
                );
            }
            id if id == SPlayPong::to_id(version) => {
                self.handle_play_pong(player, &SPlayPong::read(&mut payload, &version)?);
            }
            id if id == SLockDifficulty::to_id(version) => {
                self.handle_lock_difficulty(
                    server,
                    player,
                    &SLockDifficulty::read(&mut payload, &version)?,
                );
            }
            id if id == SChangeDifficulty::to_id(version) => {
                self.handle_change_difficulty(
                    server,
                    player,
                    &SChangeDifficulty::read(&mut payload, &version)?,
                );
            }
            id if id == SSetBeacon::to_id(version) => {
                self.handle_set_beacon(player, &SSetBeacon::read(&mut payload, &version)?);
            }
            id if id == SContainerSlotStateChanged::to_id(version) => {
                self.handle_container_slot_state_changed(
                    player,
                    &SContainerSlotStateChanged::read(&mut payload, &version)?,
                );
            }
            id if id == SSpectateEntity::to_id(version) => {
                let packet = SSpectateEntity::read(&mut payload, &version)?;
                if packet
                    .target_entity_id()
                    .is_none_or(|id| regions.entity(id))
                {
                    self.handle_spectate_entity(player, &packet);
                }
            }
            id if id == SSetCommandMinecart::to_id(version) => {
                let packet = SSetCommandMinecart::read(&mut payload, &version)?;
                if regions.entity(packet.entity_id.0) {
                    self.handle_set_command_minecart(player, &packet);
                }
            }
            id if id == SSetStructureBlock::to_id(version) => {
                let packet = SSetStructureBlock::read(&mut payload, &version)?;
                if regions.block(packet.location) {
                    self.handle_set_structure_block(player, &packet);
                }
            }
            id if id == SSetGameRule::to_id(version) => {
                self.handle_set_game_rule(player, &SSetGameRule::read(&mut payload, &version)?);
            }
            id if id == SBlockEntityTagQuery::to_id(version) => {
                let packet = SBlockEntityTagQuery::read(&mut payload, &version)?;
                if regions.block(packet.location) {
                    self.handle_block_entity_tag_query(player, &packet);
                }
            }
            id if id == SEntityTagQuery::to_id(version) => {
                let packet = SEntityTagQuery::read(&mut payload, &version)?;
                if regions.entity(packet.entity_id.0) {
                    self.handle_entity_tag_query(player, &packet);
                }
            }
            id if id == SConfigurationAcknowledged::to_id(version) => {
                self.handle_configuration_acknowledged(player);
            }
            _ => {
                warn!("Failed to handle player packet id {}", packet_id);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{
        EntityBase,
        ai::test_support::{java_sound_recipient, server, wait_for_java_packets},
    };
    use crate::plugin::{BoxFuture, EventRwHandler, api::events::EventPriority};
    use pumpkin_data::{dimension::Dimension, packet::clientbound::play::KEEP_ALIVE};
    use pumpkin_protocol::java::{client::play::CKeepAlive, packet_decoder::TCPNetworkDecoder};
    use pumpkin_world::chunk::ChunkData;
    use std::time::Duration;
    use tokio::{sync::Notify, time::timeout};

    const BLOCKING_KEEP_ALIVE_ID: i64 = 1;

    #[tokio::test]
    async fn flushing_stays_suspended_until_both_world_ticks_finish()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let (player, _peer) = java_sound_recipient(&server, &world, "FlushTest")?;
        let client = player.client.java().ok_or("Expected Java client")?;
        client.suspend_flushing();
        client.suspend_flushing();
        client.resume_flushing();
        assert_eq!(client.tick_packets.flush_holds.load(Ordering::Acquire), 1);
        client.resume_flushing();
        assert_eq!(client.tick_packets.flush_holds.load(Ordering::Acquire), 0);
        server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn late_region_packets_flush_when_the_last_region_finishes()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let (player, mut peer) = java_sound_recipient(&server, &world, "RegionBatch")?;
        let client = player.client.java().ok_or("Expected Java client")?;
        wait_for_java_packets(&player, &mut peer).await?;
        client.suspend_flushing();
        let first = PacketBatch::new(std::iter::once(player.as_ref()));
        let second = PacketBatch::new(std::iter::once(player.as_ref()));
        assert!(client.try_enqueue_raw_packet_direct(5, &[1]));
        client.resume_flushing();
        assert!(client.try_enqueue_raw_packet_direct(5, &[2]));
        drop(first);
        let mut reader = TCPNetworkDecoder::new(peer);
        let deadline = Duration::from_secs(3);
        let before = timeout(deadline, reader.get_raw_packet()).await??;
        assert_eq!(before.payload.as_ref(), &[1]);
        assert_eq!(client.pending_bytes.load(Ordering::Acquire), 2);
        drop(second);
        let after = timeout(deadline, reader.get_raw_packet()).await??;
        assert_eq!(after.payload.as_ref(), &[2]);
        assert_eq!(client.pending_bytes.load(Ordering::Acquire), 0);
        server.shutdown().await;
        Ok(())
    }

    struct CenterChunkHandler {
        entered: Notify,
        resume: Notify,
        cancel_chunk: AtomicBool,
    }

    impl EventRwHandler<PacketSentEvent> for CenterChunkHandler {
        fn handle<'a>(
            &'a self,
            _server: &'a Arc<Server>,
            event: &'a mut PacketSentEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                if event.packet_id == KEEP_ALIVE.0
                    && event.payload.as_ref() == BLOCKING_KEEP_ALIVE_ID.to_be_bytes()
                {
                    self.entered.notify_one();
                    self.resume.notified().await;
                } else if event.packet_id == CChunkData::to_id(CURRENT_MC_VERSION) {
                    event.cancelled = self.cancel_chunk.load(Ordering::Relaxed);
                }
            })
        }
    }

    #[derive(Default)]
    struct CountChunkSend(AtomicUsize);

    impl EventRwHandler<ChunkSend> for CountChunkSend {
        fn handle<'a>(
            &'a self,
            _server: &'a Arc<Server>,
            _event: &'a mut ChunkSend,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                self.0.fetch_add(1, Ordering::Relaxed);
            })
        }
    }

    #[derive(Default)]
    struct StallChunkBatch {
        saw_chunk: AtomicBool,
        entered: Notify,
        resume: Notify,
    }

    impl EventRwHandler<PacketSentEvent> for StallChunkBatch {
        fn handle<'a>(
            &'a self,
            _server: &'a Arc<Server>,
            event: &'a mut PacketSentEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                if event.packet_id == CChunkBatchEnd::to_id(CURRENT_MC_VERSION)
                    || (event.packet_id == CChunkData::to_id(CURRENT_MC_VERSION)
                        && self.saw_chunk.swap(true, Ordering::Relaxed))
                {
                    self.entered.notify_one();
                    self.resume.notified().await;
                }
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chunk_becomes_ready_while_the_next_chunk_or_batch_end_is_stalled()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let (player, _peer) = java_sound_recipient(&server, &world, "ChunkBatchTest")?;
        let center = player.get_entity().chunk_pos.load();
        let next = Vector2::new(center.x + 1, center.y);
        for pos in [center, next] {
            world
                .level
                .loaded_chunks
                .insert(pos, ChunkData::empty_sync(pos.x, pos.y));
            player.chunk_sender.lock().unwrap().enqueue_chunk(pos);
        }

        let handler = Arc::new(StallChunkBatch::default());
        server
            .plugin_manager
            .register_blocking(handler.clone(), EventPriority::Normal, None);
        player.tick(&server);

        let deadline = Duration::from_secs(3);
        for pos in [center, next] {
            timeout(deadline, handler.entered.notified()).await?;
            let ready = timeout(deadline, async {
                while !player.chunk_sender.lock().unwrap().is_chunk_ready(&pos) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await;
            handler.resume.notify_one();
            ready?;
        }
        server.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn legacy_center_chunk_is_held_only_after_the_writer_sends_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let (player, mut peer) = java_sound_recipient(&server, &world, "CenterChunkTest")?;
        let center = player.get_entity().chunk_pos.load();
        world
            .level
            .loaded_chunks
            .insert(center, ChunkData::empty_sync(center.x, center.y));
        player.chunk_sender.lock().unwrap().enqueue_chunk(center);

        let client = player.client.java().ok_or("Expected Java client")?;
        client.version.store(JavaMinecraftVersion::V_1_20);
        let handler = Arc::new(CenterChunkHandler {
            entered: Notify::new(),
            resume: Notify::new(),
            cancel_chunk: AtomicBool::new(true),
        });
        server
            .plugin_manager
            .register_blocking(handler.clone(), EventPriority::Normal, None);

        let deadline = Duration::from_secs(3);
        assert!(client.try_send_packet(&CKeepAlive::new(BLOCKING_KEEP_ALIVE_ID)));
        timeout(deadline, handler.entered.notified()).await?;
        timeout(deadline, world.send_center_chunk(&player)).await?;
        assert!(!player.chunk_sender.lock().unwrap().is_chunk_sent(&center));

        handler.resume.notify_one();
        wait_for_java_packets(&player, &mut peer).await?;
        assert!(
            client
                .try_enqueue_raw_packet_direct(KEEP_ALIVE.0, &BLOCKING_KEEP_ALIVE_ID.to_be_bytes())
        );
        let mut decoder = TCPNetworkDecoder::new(&mut peer);
        let packet = timeout(deadline, decoder.get_raw_packet()).await??;
        assert_eq!(packet.id, KEEP_ALIVE.0);
        assert_eq!(
            packet.payload.as_ref(),
            BLOCKING_KEEP_ALIVE_ID.to_be_bytes()
        );

        timeout(deadline, world.send_center_chunk(&player)).await?;
        assert!(!player.chunk_sender.lock().unwrap().is_chunk_sent(&center));

        handler.cancel_chunk.store(false, Ordering::Relaxed);
        timeout(deadline, world.send_center_chunk(&player)).await?;
        assert!(player.chunk_sender.lock().unwrap().is_chunk_sent(&center));
        server.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn center_chunk_deferred_by_a_running_handler_skips_chunk_send()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let (player, _peer) = java_sound_recipient(&server, &world, "DeferredCenter")?;
        let center = player.get_entity().chunk_pos.load();
        world
            .level
            .loaded_chunks
            .insert(center, ChunkData::empty_sync(center.x, center.y));
        player.chunk_sender.lock().unwrap().enqueue_chunk(center);

        let client = player.client.java().ok_or("Expected Java client")?;
        let blocker = Arc::new(CenterChunkHandler {
            entered: Notify::new(),
            resume: Notify::new(),
            cancel_chunk: AtomicBool::new(false),
        });
        let chunk_sends = Arc::new(CountChunkSend::default());
        server
            .plugin_manager
            .register_blocking(blocker.clone(), EventPriority::Normal, None);
        server
            .plugin_manager
            .register_blocking(chunk_sends.clone(), EventPriority::Normal, None);

        let deadline = Duration::from_secs(3);
        assert!(client.try_send_packet(&CKeepAlive::new(BLOCKING_KEEP_ALIVE_ID)));
        timeout(deadline, blocker.entered.notified()).await?;
        timeout(deadline, world.send_center_chunk(&player)).await?;
        assert!(!player.chunk_sender.lock().unwrap().is_chunk_sent(&center));
        // The chunk stays pending, so the batch path fires `ChunkSend` for it later.
        assert_eq!(chunk_sends.0.load(Ordering::Relaxed), 0);

        blocker.resume.notify_one();
        server.shutdown().await;
        Ok(())
    }
}
