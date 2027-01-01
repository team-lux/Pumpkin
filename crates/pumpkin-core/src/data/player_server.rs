use crate::{
    entity::{NBTStorage, player::Player},
    server::Server,
};
use crossbeam::atomic::AtomicCell;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_inventory::player::player_inventory::{SlotMove, SpreadCell};
use pumpkin_inventory::screen_handler::ScreenHandler;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_world::data::player_data::{PlayerDataError, PlayerDataStorage, SharedSlot};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error};
use uuid::Uuid;

mod grants;
pub use grants::{StorageGrant, StorageGrants};

#[derive(Default)]
struct SaveQueue {
    sequence: u64,
    writers: HashMap<Uuid, (Weak<Mutex<u64>>, u64)>,
    sessions: HashMap<Uuid, CancellationToken>,
}

pub(crate) struct PlayerSession<'a> {
    storage: &'a ServerPlayerData,
    uuid: Uuid,
}

impl Drop for PlayerSession<'_> {
    fn drop(&mut self) {
        let previous = self.storage.queue().sessions.remove(&self.uuid);
        if let Some(done) = previous {
            done.cancel();
        }
    }
}

#[derive(Clone)]
struct Snapshot {
    uuid: Uuid,
    sequence: u64,
    writer: Arc<Mutex<u64>>,
    data: NbtCompound,
}

#[derive(Clone, Copy)]
pub enum PluginSlot<'a> {
    Main,
    Personal(&'a str, u8),
    Shared(&'a StorageGrant, u32, i64),
}

pub struct SpreadTarget<'a> {
    pub slot: PluginSlot<'a>,
    pub index: u8,
    pub display: u8,
    pub expected: ItemStack,
}

pub struct Spread<'a> {
    pub targets: Vec<SpreadTarget<'a>>,
    pub source: Option<u8>,
    pub share: Option<u8>,
    pub window: Option<u8>,
}

enum Transfer<'a> {
    Single(PluginSlot<'a>, u8, SlotMove<'a>),
    Spread(Spread<'a>),
}

impl Snapshot {
    fn save_shared(
        self,
        storage: &PlayerDataStorage,
        updates: Vec<(SharedSlot<'_>, i64, NbtCompound)>,
    ) -> Result<bool, PlayerDataError> {
        let mut latest = self
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.sequence <= *latest {
            return Ok(false);
        }
        let result = storage.save_shared_slots(self.uuid, self.data, updates);
        if matches!(result, Ok(true) | Err(PlayerDataError::Published(_))) {
            *latest = self.sequence;
        }
        result
    }

    fn save(self, storage: &PlayerDataStorage) -> Result<(), PlayerDataError> {
        let mut latest = self
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.sequence <= *latest {
            return Ok(());
        }
        let result = storage.save_player_data(&self.uuid, self.data);
        if matches!(result, Ok(()) | Err(PlayerDataError::DirectorySync(_))) {
            *latest = self.sequence;
        }
        result
    }
}

/// Helper for managing player data in the server context.
///
/// This struct provides server-wide access to the `PlayerDataStorage` and
/// convenience methods for player handling.
pub struct ServerPlayerData {
    pub grants: StorageGrants,
    storage: Arc<PlayerDataStorage>,
    save_interval: Duration,
    last_save: AtomicCell<Instant>,
    saves: Mutex<SaveQueue>,
}

impl ServerPlayerData {
    #[must_use]
    pub fn persists(&self, player: &Player) -> bool {
        self.storage.is_save_enabled() && player.client.should_persist_player_data()
    }

    fn queue(&self) -> std::sync::MutexGuard<'_, SaveQueue> {
        self.saves
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn begin_session(&self, uuid: Uuid) -> Result<PlayerSession<'_>, CancellationToken> {
        let (writer, cutoff) = {
            let mut queue = self.queue();
            if let Some(done) = queue.sessions.get(&uuid) {
                return Err(done.clone());
            }
            queue.sessions.insert(uuid, CancellationToken::new());
            (
                queue
                    .writers
                    .get(&uuid)
                    .and_then(|(writer, _)| writer.upgrade()),
                queue.sequence,
            )
        };
        let session = PlayerSession {
            storage: self,
            uuid,
        };
        // Drain an in-flight replacement and fence queued snapshots before loading.
        if let Some(writer) = writer {
            let mut latest = writer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *latest = (*latest).max(cutoff);
        }
        Ok(session)
    }

    pub(crate) fn has_session(&self, uuid: Uuid) -> bool {
        self.queue().sessions.contains_key(&uuid)
    }

    /// Creates a new `ServerPlayerData` with specified configuration.
    pub fn new(data_path: impl Into<PathBuf>, save_interval: Duration, enabled: bool) -> Self {
        Self {
            grants: StorageGrants::default(),
            storage: Arc::new(PlayerDataStorage::new(data_path, enabled)),
            save_interval,
            last_save: AtomicCell::new(Instant::now()),
            saves: Mutex::default(),
        }
    }

    /// Handles a player leaving the server.
    ///
    /// This function saves player data when they disconnect.
    ///
    /// # Arguments
    ///
    /// * `player` - The player who left.
    ///
    /// # Returns
    ///
    /// A Result indicating success or the error that occurred.
    pub fn handle_player_leave(&self, player: &Arc<Player>) -> Result<(), PlayerDataError> {
        let items = player
            .player_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .on_closed(player.as_ref());
        player.return_screen_items(items);
        player.on_handled_screen_closed();

        self.extract_data_and_save_player(player)
    }

    /// Performs periodic maintenance tasks.
    ///
    /// This function is called synchronously on the server tick loop to check
    /// if it is time to save player data.
    pub fn tick(&self, server: &Server) {
        let now = Instant::now();

        // Only save players periodically based on save_interval
        let last_save = self.last_save.load();
        let should_save = now.duration_since(last_save) >= self.save_interval;

        if should_save && self.storage.is_save_enabled() {
            self.last_save.store(now);
            self.queue()
                .writers
                .retain(|_, (writer, _)| writer.strong_count() != 0);
            let mut snapshots = Vec::new();
            for world in server.worlds.load().iter() {
                for player in world.players.load().iter() {
                    if !player.client.can_save_player_data() {
                        continue;
                    }
                    if let Some(snapshot) = self.snapshot(player, false) {
                        snapshots.push(snapshot);
                    }
                }
            }

            if snapshots.is_empty() {
                return;
            }

            let storage = self.storage.clone();
            // The tick runs on a simulation thread with no Tokio context, so use the
            // server's runtime handle instead of `tokio::task::spawn_blocking`.
            server.runtime.spawn_blocking(move || {
                for snapshot in snapshots {
                    let uuid = snapshot.uuid;
                    if let Err(e) = snapshot.save(&storage) {
                        error!("Failed to save player data for {uuid}: {e}");
                    }
                }
                debug!("Periodic player data save completed");
            });
        }
    }

    pub(crate) fn save_storage_on_close(&self, server: &Server, player: &Player) {
        if !self.persists(player) {
            return;
        }
        let Some(snapshot) = self.snapshot(player, false) else {
            return;
        };
        let storage = self.storage.clone();
        server.runtime.spawn_blocking(move || {
            let uuid = snapshot.uuid;
            match snapshot.clone().save(&storage) {
                Ok(()) => return,
                Err(PlayerDataError::DirectorySync(err)) => {
                    error!("Storage close published for {uuid} but directory sync failed: {err}");
                    return;
                }
                Err(err) => error!("Storage close failed for {uuid}, retrying once: {err}"),
            }
            // Reuse the original sequence so a newer save or login supersedes this retry.
            if let Err(err) = snapshot.save(&storage) {
                error!("Storage close retry failed for {uuid}: {err}");
            }
        });
    }

    /// Saves all players' data immediately.
    ///
    /// This function immediately saves all online players' data to disk.
    /// Useful for server shutdown or backup operations.
    pub fn save_all_players(&self, server: &Server) -> Result<(), PlayerDataError> {
        let mut total_players = 0;
        let mut first_error = None;

        // Save players from all worlds
        for world in server.worlds.load().iter() {
            for player in world
                .players
                .load()
                .iter()
                .filter(|player| player.client.can_save_player_data())
            {
                match self.extract_data_and_save_player(player) {
                    Ok(()) => total_players += 1,
                    Err(err) => {
                        error!(
                            "Failed to save player data for {}: {err}",
                            player.gameprofile.id
                        );
                        first_error.get_or_insert(err);
                    }
                }
            }
        }

        debug!("Saved data for {total_players} online players");
        first_error.map_or(Ok(()), Err)
    }

    /// Missing data permits a new player; read errors must not lead to an empty save.
    pub fn load_data(&self, uuid: &uuid::Uuid) -> Result<Option<NbtCompound>, PlayerDataError> {
        let (present, data) = self.storage.load_player_data(uuid)?;
        Ok(present.then_some(data))
    }

    fn snapshot(&self, player: &Player, include_closed: bool) -> Option<Snapshot> {
        let uuid = player.gameprofile.id;
        // Reserve before extraction without waiting for disk I/O on the tick thread.
        let (sequence, writer) = {
            let mut queue = self.queue();
            if !include_closed && player.client.closed() {
                return None;
            }
            queue.sequence += 1;
            let sequence = queue.sequence;
            let (entry, reserved) = queue.writers.entry(uuid).or_default();
            *reserved = sequence;
            let writer = entry.upgrade().unwrap_or_else(|| {
                let writer = Arc::new(Mutex::new(0));
                *entry = Arc::downgrade(&writer);
                writer
            });
            (sequence, writer)
        };
        let mut data = NbtCompound::new();
        player.write_nbt(&mut data);
        Some(Snapshot {
            uuid,
            sequence,
            writer,
            data,
        })
    }

    pub fn shared_ranges(
        &self,
        grant: &StorageGrant,
        first: u32,
        width: u8,
        ordinal: u32,
    ) -> Result<(u32, Option<u32>), PlayerDataError> {
        self.storage.shared_ranges(grant.key(first), width, ordinal)
    }

    pub fn shared_slot(
        &self,
        grant: &StorageGrant,
        slot: u32,
    ) -> Result<(i64, Option<pumpkin_data::item_stack::ItemStack>), PlayerDataError> {
        let Some(data) = self.storage.load_shared_slot(grant.key(slot))? else {
            return Ok((0, None));
        };
        let invalid = || PlayerDataError::Nbt("Unreadable shared slot".into());
        let revision = data.get_long("Revision").ok_or_else(invalid)?;
        let item = if data.get("Item").is_some() {
            let raw = data.get_compound("Item").ok_or_else(invalid)?;
            let item =
                pumpkin_data::item_stack::ItemStack::read_item_stack(raw).ok_or_else(invalid)?;
            if item.is_empty() || item.to_nbt().as_ref() != Some(raw) {
                return Err(invalid());
            }
            Some(item)
        } else {
            None
        };
        Ok((revision, item))
    }

    fn transfer_source<'a>(
        &self,
        player: &Player,
        target: PluginSlot<'a>,
    ) -> Result<
        Option<pumpkin_inventory::player::player_inventory::TransferSlot<'a>>,
        PlayerDataError,
    > {
        use pumpkin_inventory::player::player_inventory::TransferSlot;
        match target {
            PluginSlot::Main => Ok(Some(TransferSlot::Main)),
            PluginSlot::Personal(owner, slot) => Ok(Some(TransferSlot::Personal(owner, slot))),
            PluginSlot::Shared(grant, ..) if !grant.matches_player(player) => Ok(None),
            PluginSlot::Shared(grant, slot, revision) => {
                let data = self
                    .storage
                    .load_shared_slot(grant.key(slot))?
                    .unwrap_or_default();
                Ok((data.get_long("Revision").unwrap_or(0) == revision)
                    .then_some(TransferSlot::Shared(data)))
            }
        }
    }

    pub fn deliver_once(
        &self,
        player: &Player,
        owner: &str,
        id: i64,
        item: &ItemStack,
        count: u32,
    ) -> Result<Option<u32>, PlayerDataError> {
        if !self.persists(player) {
            return Ok(None);
        }
        let Some(mut snapshot) = self.snapshot(player, false) else {
            return Ok(None);
        };
        let mut outcome = Ok(());
        let delivered = player.inventory().deliver_once(owner, id, item, count, |main, slots| {
            // A later reservation either precedes this check or waits for the
            // locked inventory and includes both the receipt and the items.
            if player.client.closed()
                || player.world().server.upgrade().is_none_or(|server| server.is_stopping())
                || self.queue().writers.get(&snapshot.uuid).is_none_or(|(_, seq)| *seq != snapshot.sequence)
                || !pumpkin_inventory::player::player_inventory::PlayerInventory::update_main_snapshot(
                    &mut snapshot.data, main, Some(slots), None,
                )
            {
                return false;
            }
            outcome = snapshot.save(&self.storage);
            if matches!(outcome, Err(PlayerDataError::DirectorySync(_))) {
                if let crate::net::ClientPlatform::Java(client) = player.client.as_ref() {
                    client.close();
                }
                return true;
            }
            outcome.is_ok()
        });
        outcome.map(|()| delivered)
    }

    /// Called on a blocking worker. Acquire the screen only after extracting player data.
    pub fn transfer_plugin_slot(
        &self,
        player: &Player,
        view: &Arc<dyn pumpkin_inventory::Inventory>,
        target: PluginSlot<'_>,
        main_slot: u8,
        movement: SlotMove<'_>,
        expected: &pumpkin_data::item_stack::ItemStack,
    ) -> Result<bool, PlayerDataError> {
        if let SlotMove::Cursor(action) = movement
            && let Some(drop) = action.throw
        {
            let Some(stack) = drop.stack(expected, action.carried) else {
                return Ok(false);
            };
            let mut outcome = Ok(false);
            player.drop_storage_item(stack, || {
                outcome = self.transfer(
                    player,
                    view,
                    Transfer::Single(target, main_slot, movement),
                    expected,
                );
                matches!(outcome, Ok(true))
            });
            return outcome;
        }
        let result = self.transfer(
            player,
            view,
            Transfer::Single(target, main_slot, movement),
            expected,
        );
        if usize::from(main_slot)
            == pumpkin_inventory::player::player_inventory::PlayerInventory::OFF_HAND_SLOT
        {
            player.sync_hand_slot(usize::from(main_slot), player.inventory().off_hand_item());
        }
        result
    }

    pub fn spread_storage(
        &self,
        player: &Player,
        view: &Arc<dyn pumpkin_inventory::Inventory>,
        spread: Spread<'_>,
        expected: &ItemStack,
    ) -> Result<bool, PlayerDataError> {
        self.transfer(player, view, Transfer::Spread(spread), expected)
    }

    fn transfer(
        &self,
        player: &Player,
        view: &Arc<dyn pumpkin_inventory::Inventory>,
        request: Transfer<'_>,
        expected: &ItemStack,
    ) -> Result<bool, PlayerDataError> {
        use crate::plugin::api::gui::PluginScreenHandler;
        use pumpkin_inventory::player::player_inventory::PlayerInventory;
        // Tick updates briefly lock the handler. Never wait indefinitely on a
        // screen that may itself be waiting for a plugin callback.
        fn acquire<T: ?Sized>(
            lock: &Mutex<T>,
            deadline: Instant,
        ) -> Option<std::sync::MutexGuard<'_, T>> {
            loop {
                if let Ok(guard) = lock.try_lock() {
                    return Some(guard);
                }
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::yield_now();
            }
        }
        if !self.persists(player) {
            return Ok(false);
        }
        let mut keys = Vec::new();
        let mut cells = Vec::new();
        let mut single = None;
        let cloning = match &request {
            Transfer::Single(_, _, SlotMove::Cursor(action)) => action.creative_clone,
            Transfer::Spread(batch) => batch.share == Some(0),
            _ => false,
        };
        if cloning
            && (player.gamemode.load() != pumpkin_util::GameMode::Creative
                || (crate::item::potion::PotionContents::is_banned_potion_variant(expected)
                    && player.world().server.upgrade().is_none_or(|server| {
                        server
                            .advanced_config
                            .restrictions
                            .deny_banned_potion_creative_slot
                    })))
        {
            return Ok(false);
        }
        match &request {
            Transfer::Single(target, index, movement) => {
                let (target, movement) = (*target, *movement);
                // Deferred transfers never reach the native container-take policy.
                if !matches!(target, PluginSlot::Main)
                    && !matches!(movement, SlotMove::Deposit | SlotMove::MergeDeposit(_))
                    && crate::item::potion::PotionContents::is_banned_potion_variant(expected)
                    && player.world().server.upgrade().is_none_or(|server| {
                        server
                            .advanced_config
                            .restrictions
                            .deny_banned_potion_container_take
                    })
                {
                    return Ok(false);
                }
                let Some(source) = self.transfer_source(player, target)? else {
                    return Ok(false);
                };
                if let PluginSlot::Shared(grant, slot, revision) = target {
                    keys.push((grant.key(slot), revision));
                }
                single = Some((source, *index));
            }
            Transfer::Spread(batch) => {
                if batch.targets.is_empty()
                    || (cloning && (batch.source.is_some() || batch.window.is_none()))
                    || batch.targets.len() > 90
                    || batch
                        .source
                        .is_some_and(|i| i >= 36 || batch.share.is_none())
                    || (batch.share.is_none()
                        && crate::item::potion::PotionContents::is_banned_potion_variant(expected)
                        && player.world().server.upgrade().is_none_or(|server| {
                            server
                                .advanced_config
                                .restrictions
                                .deny_banned_potion_container_take
                        }))
                {
                    return Ok(false);
                }
                let mut seen = std::collections::HashSet::new();
                let mut displays = std::collections::HashSet::new();
                for cell in &batch.targets {
                    let id = match cell.slot {
                        PluginSlot::Main if cell.index < 36 && batch.source.is_none() => {
                            (true, u32::from(cell.index))
                        }
                        PluginSlot::Main => return Ok(false),
                        PluginSlot::Personal(_, i) => (false, u32::from(i)),
                        PluginSlot::Shared(grant, i, r) => {
                            keys.push((grant.key(i), r));
                            (false, i)
                        }
                    };
                    if !seen.insert(id) || (!id.0 && !displays.insert(cell.display)) {
                        return Ok(false);
                    }
                    let Some(target) = self.transfer_source(player, cell.slot)? else {
                        return Ok(false);
                    };
                    cells.push(SpreadCell {
                        target,
                        index: cell.index,
                        display: cell.display,
                        expected: cell.expected.clone(),
                    });
                }
            }
        }
        // Main slots, plugin slots and the storage cursor share one snapshot lock.
        // Offhand is serialized separately and throws publish a world item.
        let shared_transfer = !keys.is_empty();
        let deferred = !shared_transfer
            && match &request {
                Transfer::Single(_, _, SlotMove::Cursor(action)) => action.throw.is_none(),
                Transfer::Single(_, index, _) => usize::from(*index) < PlayerInventory::MAIN_SIZE,
                Transfer::Spread(_) => true,
            };
        let snapshot = if deferred {
            None
        } else {
            let Some(snapshot) = self.snapshot(player, false) else {
                return Ok(false);
            };
            Some(snapshot)
        };
        let deadline = Instant::now() + Duration::from_millis(3);
        let Some(current) = acquire(&player.current_screen_handler, deadline) else {
            return Ok(false);
        };
        let Some(mut handler) = acquire(&**current, deadline) else {
            return Ok(false);
        };
        let Some(gui) = handler.as_any_mut().downcast_mut::<PluginScreenHandler>() else {
            return Ok(false);
        };
        let actual: Arc<dyn pumpkin_inventory::Inventory> = gui.inventory.clone();
        let state = gui.get_behaviour();
        let Some(mut cursor) = acquire(&state.cursor_stack, deadline) else {
            return Ok(false);
        };
        if !Arc::ptr_eq(view, &actual)
            || state.allow_grab_items
            || state.allow_put_items
            || gui.closed
        {
            return Ok(false);
        }
        let update = if let Transfer::Single(target, _, SlotMove::Cursor(action)) = request {
            if !matches!(player.client.as_ref(), crate::net::ClientPlatform::Java(_))
                || action.window.is_some_and(|id| id != state.sync_id)
                || !cursor.are_equal(action.carried)
                || (!cursor.is_empty() && !gui.storage_cursor)
                || (!matches!(target, PluginSlot::Main)
                    && (usize::from(action.display) >= actual.size()
                        || !actual
                            .get_stack(usize::from(action.display))
                            .are_equal(expected)))
            {
                return Ok(false);
            }
            if cursor.is_empty()
                && let Some(remainder) = player.inventory().pending_storage_cursor()
            {
                *cursor = remainder;
                drop(cursor);
                gui.storage_cursor = true;
                gui.sync_state();
                return Ok(false);
            }
            let Some((cell, hand)) = action.result(expected) else {
                return Ok(false);
            };
            Some((
                (!matches!(target, PluginSlot::Main)).then_some(action.display),
                cell,
                hand,
            ))
        } else if let Transfer::Spread(batch) = &request {
            if !matches!(player.client.as_ref(), crate::net::ClientPlatform::Java(_))
                || batch.window.is_some_and(|id| id != state.sync_id)
                || (if batch.source.is_some() {
                    !cursor.is_empty()
                } else {
                    !gui.storage_cursor || !cursor.are_equal(expected)
                })
                || batch.targets.iter().any(|t| {
                    !matches!(t.slot, PluginSlot::Main)
                        && (usize::from(t.display) >= actual.size()
                            || !actual
                                .get_stack(usize::from(t.display))
                                .are_equal(&t.expected))
                })
            {
                return Ok(false);
            }
            None
        } else if !cursor.is_empty() {
            return Ok(false);
        } else {
            None
        };
        let mut outcome = Ok(());
        let commit = |main: &[ItemStack],
                      extra: Option<&pumpkin_nbt::tag::NbtTag>,
                      shared: Vec<NbtCompound>,
                      offhand: Option<&ItemStack>| {
            // Main inventory is write-locked through commit. A newer reservation
            // either cancels this durable transfer or reads the completed change.
            let Some(server) = player.world().server.upgrade() else {
                return false;
            };
            if server.is_stopping() {
                return false;
            }
            {
                let queue = self.queue();
                if player.client.closed()
                    || (cloning && player.gamemode.load() != pumpkin_util::GameMode::Creative)
                    || player.living_entity.health.load() <= 0.0
                    || snapshot.as_ref().is_some_and(|s| {
                        queue
                            .writers
                            .get(&s.uuid)
                            .is_none_or(|(_, reserved)| *reserved != s.sequence)
                    })
                {
                    return false;
                }
            }
            let rules = cloning.then(|| server.deny_rules_read());
            if cloning
                && rules.as_ref().is_none_or(|rules| {
                    rules.java_action_denied(
                        player,
                        expected,
                        crate::plugin::DenyActions::PLAYER_PICKUP,
                    )
                })
            {
                return false;
            }
            let Some(mut snapshot) = snapshot else {
                return shared.is_empty() && offhand.is_none();
            };
            if !PlayerInventory::update_main_snapshot(&mut snapshot.data, main, extra, offhand) {
                return false;
            }
            if shared.len() != keys.len() {
                return false;
            }
            let published = if shared.is_empty() {
                outcome = snapshot.save(&self.storage);
                matches!(outcome, Ok(()) | Err(PlayerDataError::DirectorySync(_)))
            } else {
                let updates = keys
                    .into_iter()
                    .zip(shared)
                    .map(|((k, r), data)| (k, r, data))
                    .collect();
                let result = snapshot.save_shared(&self.storage, updates);
                let published = matches!(result, Ok(true) | Err(PlayerDataError::Published(_)));
                outcome = result.map(|_| ());
                published
            };
            // A published move must match recovery, but must not stay playable
            // while durability is unknown. Close before releasing inventory locks.
            if published
                && outcome.is_err()
                && let crate::net::ClientPlatform::Java(client) = player.client.as_ref()
            {
                client.close();
            }
            published
        };
        let mut hand = None;
        let moved = match request {
            Transfer::Single(_, _, movement) => {
                let Some((source, index)) = single else {
                    return Ok(false);
                };
                let moved = player.inventory().transfer_plugin_slot(
                    source,
                    usize::from(index),
                    movement,
                    expected,
                    |main, extra, shared, offhand| {
                        commit(main, extra, shared.into_iter().collect(), offhand)
                    },
                );
                if moved && let Some((display, cell, next)) = update {
                    if let Some(i) = display {
                        actual.set_stack(usize::from(i), cell);
                    }
                    hand = Some(next);
                }
                moved
            }
            Transfer::Spread(batch) => {
                if let Some(result) = player.inventory().spread_storage(
                    batch.source,
                    expected,
                    batch.share,
                    cells,
                    |main, extra, shared| commit(main, Some(extra), shared, None),
                ) {
                    for (i, cell) in result.cells {
                        actual.set_stack(usize::from(i), cell);
                    }
                    if batch.source.is_none() {
                        hand = Some(result.remainder);
                    }
                    true
                } else {
                    false
                }
            }
        };
        if let Some(hand) = hand {
            *cursor = hand;
            let carrying = !cursor.is_empty();
            drop(cursor);
            gui.storage_cursor = carrying;
            gui.send_content_updates();
        } else {
            drop(cursor);
        }
        if moved && (deferred || shared_transfer) {
            gui.storage_dirty = true;
        }
        outcome.map(|()| moved)
    }

    /// Extracts and saves data from a player.
    ///
    /// This function extracts NBT data from a player and saves it to disk.
    ///
    /// # Arguments
    ///
    /// * `player` - The player to extract and save data for.
    ///
    /// # Returns
    ///
    /// A Result indicating success or the error that occurred.
    pub fn extract_data_and_save_player(&self, player: &Player) -> Result<(), PlayerDataError> {
        if !self.storage.is_save_enabled() || !player.client.can_save_player_data() {
            return Ok(());
        }

        if let Some(snapshot) = self.snapshot(player, true) {
            snapshot.save(&self.storage)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use crate::data::player_server::ServerPlayerData;
    use pumpkin_nbt::compound::NbtCompound;
    use pumpkin_world::data::player_data::PlayerDataStorage;
    use std::time::Duration;
    use std::time::Instant;
    use tempfile::tempdir;
    use uuid::Uuid;

    #[tokio::test]
    async fn player_data_storage_new() {
        // Create a temporary directory for testing
        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path().to_path_buf();

        let storage = PlayerDataStorage::new(path.clone(), true);

        assert_eq!(storage.get_data_path().as_path(), path.as_path());
        // Note: save_enabled might be configured differently in your actual code
    }

    #[tokio::test]
    async fn player_data_storage_get_player_data_path() {
        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path().to_path_buf();

        let storage = PlayerDataStorage::new(path.clone(), true);

        let uuid = Uuid::new_v4();
        let expected_path = path.join(format!("{uuid}.dat"));

        assert_eq!(storage.get_player_data_path(&uuid), expected_path);
    }

    #[tokio::test]
    async fn player_data_storage_save_and_load() {
        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path().to_path_buf();

        let storage = PlayerDataStorage::new(path, true); // Ensure saving is enabled for this test

        let uuid = Uuid::new_v4();

        // Create test data
        let mut nbt = NbtCompound::new();
        nbt.put_string("TestKey", "TestValue".to_string());
        nbt.put_int("TestInt", 42);

        // Save the data
        storage.save_player_data(&uuid, nbt).unwrap();

        // Load the data
        let (load_success, loaded_nbt) = storage.load_player_data(&uuid).unwrap();

        assert!(load_success);
        assert_eq!(loaded_nbt.get_string("TestKey").unwrap(), "TestValue");
        assert_eq!(loaded_nbt.get_int("TestInt").unwrap(), 42);
    }

    #[tokio::test]
    async fn player_data_storage_load_nonexistent() {
        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path().to_path_buf();

        let storage = PlayerDataStorage::new(path, true); // Ensure saving is enabled for this test

        let uuid = Uuid::new_v4();

        // Try to load non-existent data
        let (load_success, empty_nbt) = storage.load_player_data(&uuid).unwrap();

        assert!(!load_success);
        assert_eq!(empty_nbt.child_tags.len(), 0);
    }

    #[tokio::test]
    async fn player_data_storage_disabled() {
        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path().to_path_buf();

        let storage = PlayerDataStorage::new(path, false);

        let uuid = Uuid::new_v4();
        let mut nbt = NbtCompound::new();
        nbt.put_string("TestKey", "TestValue".to_string());

        // Save should succeed but do nothing
        let save_result = storage.save_player_data(&uuid, nbt);
        assert!(save_result.is_ok());

        // Load should return empty data
        let (load_success, empty_nbt) = storage.load_player_data(&uuid).unwrap();
        assert!(!load_success);
        assert_eq!(empty_nbt.child_tags.len(), 0);
    }

    #[tokio::test]
    async fn server_player_data_new() {
        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path().to_path_buf();
        let save_interval = Duration::from_mins(5);

        let player_data = ServerPlayerData::new(path, save_interval, true);

        assert_eq!(player_data.save_interval, save_interval);
        assert!(
            Instant::now().duration_since(player_data.last_save.load()) < Duration::from_secs(1)
        );
    }

    #[tokio::test]
    async fn player_data_file_structure() {
        let temp_dir = tempdir().unwrap();
        let path = temp_dir.path().to_path_buf();

        let uuid = Uuid::new_v4();
        let storage = PlayerDataStorage::new(path, true);

        // Create and save player data
        let mut nbt = NbtCompound::new();
        nbt.put_string("name", "TestPlayer".to_string());
        nbt.put_int("level", 42);
        storage.save_player_data(&uuid, nbt).unwrap();

        // Verify the file exists
        let player_data_path = storage.get_player_data_path(&uuid);
        assert!(player_data_path.exists());

        // Load it again and verify content
        let (success, loaded_data) = storage.load_player_data(&uuid).unwrap();
        assert!(success);
        assert_eq!(loaded_data.get_string("name").unwrap(), "TestPlayer");
        assert_eq!(loaded_data.get_int("level").unwrap(), 42);
    }
}
