use arc_swap::ArcSwap;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64},
};
use tokio::sync::broadcast;
use tracing::warn;

use super::{
    dto::{IpBanDto, OperatorDto, PlayerDto, ServerState, TypedGameRule, UserBanDto},
    rpc::RpcNotification,
};
use pumpkin_config::{
    AdvancedConfiguration, BasicConfiguration, networking::management::ManagementServerConfig,
};

#[cfg(target_os = "linux")]
use super::local_events::{LOCAL_EVENT_CAPACITY, LocalEvent};

pub struct ManagementSettings {
    pub autosave: AtomicBool,
    pub difficulty: ArcSwap<String>,
    pub enforce_allowlist: AtomicBool,
    pub max_players: AtomicU32,
    pub pause_when_empty_seconds: AtomicI32,
    pub allow_flight: AtomicBool,
    pub motd: ArcSwap<String>,
    pub spawn_protection_radius: AtomicU32,
    pub force_game_mode: AtomicBool,
    pub game_mode: ArcSwap<String>,
    pub view_distance: AtomicU32,
    pub simulation_distance: AtomicU32,
    pub accept_transfers: AtomicBool,
    pub status_heartbeat_interval: AtomicU64,
    pub operator_user_permission_level: AtomicU8,
    pub hide_online_players: AtomicBool,
    pub status_replies: AtomicBool,
    pub entity_broadcast_range: AtomicU32,
}

impl ManagementSettings {
    #[must_use]
    pub fn new(
        basic: &BasicConfiguration,
        advanced: &AdvancedConfiguration,
        management: &ManagementServerConfig,
    ) -> Self {
        Self {
            autosave: AtomicBool::new(true),
            difficulty: ArcSwap::from_pointee(
                format!("{:?}", basic.default_difficulty).to_lowercase(),
            ),
            enforce_allowlist: AtomicBool::new(basic.enforce_whitelist),
            max_players: AtomicU32::new(advanced.networking.java.max_players),
            pause_when_empty_seconds: AtomicI32::new(60),
            allow_flight: AtomicBool::new(basic.allow_flight),
            motd: ArcSwap::from_pointee(advanced.networking.java.motd.clone()),
            spawn_protection_radius: AtomicU32::new(basic.spawn_protection),
            force_game_mode: AtomicBool::new(basic.force_gamemode),
            game_mode: ArcSwap::from_pointee(
                format!("{:?}", basic.default_gamemode).to_lowercase(),
            ),
            view_distance: AtomicU32::new(advanced.networking.java.view_distance.get() as u32),
            simulation_distance: AtomicU32::new(
                advanced.networking.java.simulation_distance.get() as u32
            ),
            accept_transfers: AtomicBool::new(basic.accepts_transfers),
            status_heartbeat_interval: AtomicU64::new(management.status_heartbeat_interval.into()),
            operator_user_permission_level: AtomicU8::new(basic.op_permission_level as u8),
            hide_online_players: AtomicBool::new(false),
            status_replies: AtomicBool::new(true),
            entity_broadcast_range: AtomicU32::new(100),
        }
    }
}

pub struct ManagementHub {
    sender: broadcast::Sender<String>,
    #[cfg(target_os = "linux")]
    local_sender: broadcast::Sender<LocalEvent>,
    pub settings: Arc<ManagementSettings>,
}

impl ManagementHub {
    #[must_use]
    pub fn new(settings: Arc<ManagementSettings>) -> Self {
        let (sender, _) = broadcast::channel(1024);
        Self {
            sender,
            #[cfg(target_os = "linux")]
            local_sender: broadcast::channel(LOCAL_EVENT_CAPACITY).0,
            settings,
        }
    }

    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.sender.subscribe()
    }

    #[cfg(target_os = "linux")]
    pub(super) fn subscribe_local(&self) -> broadcast::Receiver<LocalEvent> {
        self.local_sender.subscribe()
    }

    #[cfg(target_os = "linux")]
    fn broadcast_local(&self, method: &'static str, player: Option<&PlayerDto>) {
        if self.local_sender.receiver_count() != 0 {
            let _ = self.local_sender.send(LocalEvent::new(method, player));
        }
    }

    #[cfg(target_os = "linux")]
    pub(in crate::net) fn publish_local_global_chat(
        &self,
        id: uuid::Uuid,
        name: &str,
        message: &str,
    ) {
        if self.local_sender.receiver_count() != 0 {
            let _ = self
                .local_sender
                .send(LocalEvent::global_chat(id, name, message));
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn publish_local_player_death(&self, id: uuid::Uuid, name: &str, message: &str) {
        if self.local_sender.receiver_count() != 0
            && let Ok(event) = LocalEvent::player_death(id, name, message)
        {
            let _ = self.local_sender.send(event);
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn publish_local_player_advancement(
        &self,
        id: uuid::Uuid,
        name: &str,
        advancement_id: &str,
        title: &str,
    ) {
        if self.local_sender.receiver_count() != 0
            && let Ok(event) = LocalEvent::player_advancement(id, name, advancement_id, title)
        {
            let _ = self.local_sender.send(event);
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn publish_local_player_command(&self, id: uuid::Uuid, name: &str, command: &str) {
        if self.local_sender.receiver_count() != 0
            && let Ok(event) = LocalEvent::player_command(id, name, command)
        {
            let _ = self.local_sender.send(event);
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn publish_local_console_command(&self, command: &str) {
        if self.local_sender.receiver_count() != 0
            && let Ok(event) = LocalEvent::console_command(command)
        {
            let _ = self.local_sender.send(event);
        }
    }

    #[cfg(target_os = "linux")]
    pub fn publish_local_nation_chat(
        &self,
        nation_id: u64,
        sender: &str,
        message: &str,
    ) -> Result<(), &'static str> {
        let event = LocalEvent::nation_chat(nation_id, sender, message)?;
        if self.local_sender.receiver_count() == 0 {
            return Err("no local event subscribers");
        }
        self.local_sender
            .send(event)
            .map(|_| ())
            .map_err(|_| "no local event subscribers")
    }

    #[cfg(target_os = "linux")]
    pub fn publish_local_nation_action(
        &self,
        nation: &str,
        actor: &str,
        action: &str,
        target: Option<&str>,
    ) -> Result<(), &'static str> {
        let event = LocalEvent::nation_action(nation, actor, action, target)?;
        if self.local_sender.receiver_count() == 0 {
            return Err("no local event subscribers");
        }
        self.local_sender
            .send(event)
            .map(|_| ())
            .map_err(|_| "no local event subscribers")
    }

    fn broadcast(&self, notification: &RpcNotification) {
        if self.sender.receiver_count() == 0 {
            return;
        }
        match serde_json::to_string(notification) {
            Ok(json) => {
                let _ = self.sender.send(json);
            }
            Err(e) => {
                warn!("Failed to serialize management notification: {e}");
            }
        }
    }

    pub fn broadcast_server_started(&self) {
        self.broadcast_lifecycle("minecraft:notification/server/started");
    }

    pub fn broadcast_server_stopping(&self) {
        self.broadcast_lifecycle("minecraft:notification/server/stopping");
    }

    pub fn broadcast_server_saving(&self) {
        self.broadcast_lifecycle("minecraft:notification/server/saving");
    }

    pub fn broadcast_server_saved(&self) {
        self.broadcast_lifecycle("minecraft:notification/server/saved");
    }

    fn broadcast_lifecycle(&self, method: &'static str) {
        #[cfg(target_os = "linux")]
        self.broadcast_local(method, None);
        self.broadcast(&RpcNotification::new(method, None));
    }

    pub fn broadcast_server_activity(&self) {
        self.broadcast(&RpcNotification::new(
            "minecraft:notification/server/activity",
            None,
        ));
    }

    pub fn broadcast_world_upgrade_started(&self) {
        self.broadcast(&RpcNotification::new(
            "minecraft:notification/world/upgrade_started",
            None,
        ));
    }

    pub fn broadcast_world_upgrade_progress(&self, progress: f32) {
        self.broadcast(&RpcNotification::new(
            "minecraft:notification/world/upgrade_progress",
            Some(serde_json::json!(progress)),
        ));
    }

    pub fn broadcast_world_upgrade_finished(&self) {
        self.broadcast(&RpcNotification::new(
            "minecraft:notification/world/upgrade_finished",
            None,
        ));
    }

    pub fn broadcast_world_upgrade_failed(&self, reason: &str) {
        self.broadcast(&RpcNotification::new(
            "minecraft:notification/world/upgrade_failed",
            Some(serde_json::json!(reason)),
        ));
    }

    pub fn broadcast_player_joined(&self, player: &PlayerDto) {
        self.broadcast_presence("minecraft:notification/players/joined", player);
    }

    pub fn broadcast_player_left(&self, player: &PlayerDto) {
        self.broadcast_presence("minecraft:notification/players/left", player);
    }

    fn broadcast_presence(&self, method: &'static str, player: &PlayerDto) {
        #[cfg(target_os = "linux")]
        self.broadcast_local(method, Some(player));
        if self.sender.receiver_count() != 0
            && let Ok(val) = serde_json::to_value(player)
        {
            self.broadcast(&RpcNotification::new(method, Some(val)));
        }
    }

    pub fn broadcast_player_oped(&self, op: &OperatorDto) {
        if let Ok(val) = serde_json::to_value(op) {
            self.broadcast(&RpcNotification::new(
                "minecraft:notification/operators/added",
                Some(val),
            ));
        }
    }

    pub fn broadcast_player_deoped(&self, op: &OperatorDto) {
        if let Ok(val) = serde_json::to_value(op) {
            self.broadcast(&RpcNotification::new(
                "minecraft:notification/operators/removed",
                Some(val),
            ));
        }
    }

    pub fn broadcast_player_added_to_allowlist(&self, player: &PlayerDto) {
        if let Ok(val) = serde_json::to_value(player) {
            self.broadcast(&RpcNotification::new(
                "minecraft:notification/allowlist/added",
                Some(val),
            ));
        }
    }

    pub fn broadcast_player_removed_from_allowlist(&self, player: &PlayerDto) {
        if let Ok(val) = serde_json::to_value(player) {
            self.broadcast(&RpcNotification::new(
                "minecraft:notification/allowlist/removed",
                Some(val),
            ));
        }
    }

    pub fn broadcast_ip_banned(&self, ban: &IpBanDto) {
        if let Ok(val) = serde_json::to_value(ban) {
            self.broadcast(&RpcNotification::new(
                "minecraft:notification/ip_bans/added",
                Some(val),
            ));
        }
    }

    pub fn broadcast_ip_unbanned(&self, ip: &str) {
        self.broadcast(&RpcNotification::new(
            "minecraft:notification/ip_bans/removed",
            Some(serde_json::json!(ip)),
        ));
    }

    pub fn broadcast_player_banned(&self, ban: &UserBanDto) {
        if let Ok(val) = serde_json::to_value(ban) {
            self.broadcast(&RpcNotification::new(
                "minecraft:notification/bans/added",
                Some(val),
            ));
        }
    }

    pub fn broadcast_player_unbanned(&self, player: &PlayerDto) {
        if let Ok(val) = serde_json::to_value(player) {
            self.broadcast(&RpcNotification::new(
                "minecraft:notification/bans/removed",
                Some(val),
            ));
        }
    }

    pub fn broadcast_gamerule_changed(&self, rule: &TypedGameRule) {
        if let Ok(val) = serde_json::to_value(rule) {
            self.broadcast(&RpcNotification::new(
                "minecraft:notification/gamerules/updated",
                Some(val),
            ));
        }
    }

    pub fn broadcast_status_heartbeat(&self, status: &ServerState) {
        if let Ok(val) = serde_json::to_value(status) {
            self.broadcast(&RpcNotification::new(
                "minecraft:notification/server/status",
                Some(val),
            ));
        }
    }
}
