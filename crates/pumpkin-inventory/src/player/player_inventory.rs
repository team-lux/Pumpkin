//! Player inventory implementation.
//!
//! This module implements the player's inventory, which consists of:
//! - 36 main inventory slots (3 rows of 9 + hotbar)
//! - Equipment slots (armor + off-hand)
//!
//! The first 9 slots of the main inventory are the hotbar (accessible with number keys).
//! Slots 0-35 are the main inventory, with slot 40 being the off-hand slot.

use crate::entity_equipment::{ArmorSlotTransition, EntityEquipment, EquipmentSlotSnapshot};
use crate::screen_handler::InventoryPlayer;
use crate::storage_identity::{StorageIdentity, next_generation};

use crate::inventory::{Clearable, Inventory};
use pumpkin_data::data_component_impl::{EquipmentSlot, EquipmentType, EquippableImpl};
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_nbt::{NbtCompound, tag::NbtTag};
use pumpkin_protocol::java::client::play::CSetPlayerInventory;
use pumpkin_util::Hand;
use rustc_hash::FxHashMap;
use std::any::Any;
use std::ops::{Deref, DerefMut, Index, IndexMut};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{
    Arc, LockResult, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError,
    TryLockResult,
};

use tracing::warn;

mod storage_cursor;
pub use storage_cursor::{CursorMove, SpreadCell, SpreadResult, StorageThrow};

pub enum TransferSlot<'a> {
    Main,
    Personal(&'a str, u8),
    Shared(NbtCompound),
}

#[derive(Clone, Copy)]
pub enum SlotMove<'a> {
    Cursor(CursorMove<'a>),
    Deposit,
    Withdraw,
    QuickWithdraw,
    Exchange(&'a ItemStack),
    MergeDeposit(&'a ItemStack),
}

fn quick_withdraw(main: &mut [ItemStack], source: &mut ItemStack) {
    let order = (0..9).rev().chain((9..36).rev());
    let limit = source.get_max_stack_size();
    if source.is_stackable() {
        for index in order.clone() {
            let dest = &mut main[index];
            if dest.is_empty() || !dest.are_items_and_components_equal(source) {
                continue;
            }
            let amount = source.item_count.min(limit.saturating_sub(dest.item_count));
            dest.set_count(dest.item_count + amount);
            source.decrement(amount);
            if source.is_empty() {
                return;
            }
        }
    }
    for index in order {
        if main[index].is_empty() {
            main[index] = source.split(limit.min(source.item_count));
            if source.is_empty() {
                return;
            }
        }
    }
}

#[derive(Clone)]
struct MainInventoryState {
    stacks: [ItemStack; PlayerInventory::MAIN_SIZE],
    generations: [u64; PlayerInventory::MAIN_SIZE],
}

impl MainInventoryState {
    fn new() -> Self {
        Self {
            stacks: std::array::from_fn(|_| ItemStack::EMPTY.clone()),
            generations: [0; PlayerInventory::MAIN_SIZE],
        }
    }

    fn snapshot(&self, slot: usize) -> Option<(ItemStack, u64)> {
        Some((self.stacks.get(slot)?.clone(), *self.generations.get(slot)?))
    }

    fn replace_if_generation(
        &mut self,
        slot: usize,
        generation: u64,
        replacement: ItemStack,
    ) -> bool {
        if slot >= self.stacks.len() || self.generations[slot] != generation {
            return false;
        }
        self.stacks[slot] = replacement;
        self.bump(slot);
        true
    }

    fn swap(&mut self, first: usize, second: usize) {
        self.stacks.swap(first, second);
        self.bump(first);
        self.bump(second);
    }

    fn clear_all(&mut self) {
        self.bump_all();
        self.stacks.fill_with(|| ItemStack::EMPTY.clone());
    }

    fn take_all(&mut self) -> [ItemStack; PlayerInventory::MAIN_SIZE] {
        self.bump_all();
        std::mem::replace(
            &mut self.stacks,
            std::array::from_fn(|_| ItemStack::EMPTY.clone()),
        )
    }

    fn bump(&mut self, slot: usize) {
        self.generations[slot] = next_generation(self.generations[slot]);
    }

    fn bump_all(&mut self) {
        for generation in &mut self.generations {
            *generation = next_generation(*generation);
        }
    }
}

/// Tracked player main inventory storage.
///
/// Each instance has a process-unique identity; clones and defaults create a
/// new identity. Lock guards expose the stack slice and tracked writes but not
/// mutable access to the whole state, so the storage cannot be replaced as a
/// unit without replacing this value.
pub struct MainInventory {
    identity: StorageIdentity,
    state: RwLock<MainInventoryState>,
}

impl MainInventory {
    fn new() -> Self {
        Self::default()
    }

    /// Acquires read access to the main inventory stacks.
    pub fn read(&self) -> LockResult<MainInventoryReadGuard<'_>> {
        match self.state.read() {
            Ok(guard) => Ok(MainInventoryReadGuard { guard }),
            Err(error) => Err(PoisonError::new(MainInventoryReadGuard {
                guard: error.into_inner(),
            })),
        }
    }

    /// Tries to acquire read access without blocking.
    pub fn try_read(&self) -> TryLockResult<MainInventoryReadGuard<'_>> {
        match self.state.try_read() {
            Ok(guard) => Ok(MainInventoryReadGuard { guard }),
            Err(TryLockError::Poisoned(error)) => Err(TryLockError::Poisoned(PoisonError::new(
                MainInventoryReadGuard {
                    guard: error.into_inner(),
                },
            ))),
            Err(TryLockError::WouldBlock) => Err(TryLockError::WouldBlock),
        }
    }

    /// Acquires write access to the main inventory stacks.
    pub fn write(&self) -> LockResult<MainInventoryWriteGuard<'_>> {
        match self.state.write() {
            Ok(guard) => Ok(MainInventoryWriteGuard { guard }),
            Err(error) => Err(PoisonError::new(MainInventoryWriteGuard {
                guard: error.into_inner(),
            })),
        }
    }

    /// Tries to acquire write access without blocking.
    pub fn try_write(&self) -> TryLockResult<MainInventoryWriteGuard<'_>> {
        match self.state.try_write() {
            Ok(guard) => Ok(MainInventoryWriteGuard { guard }),
            Err(TryLockError::Poisoned(error)) => Err(TryLockError::Poisoned(PoisonError::new(
                MainInventoryWriteGuard {
                    guard: error.into_inner(),
                },
            ))),
            Err(TryLockError::WouldBlock) => Err(TryLockError::WouldBlock),
        }
    }

    pub(crate) const fn identity(&self) -> StorageIdentity {
        self.identity
    }
}

impl Default for MainInventory {
    fn default() -> Self {
        Self {
            identity: StorageIdentity::next(),
            state: RwLock::new(MainInventoryState::new()),
        }
    }
}

impl Clone for MainInventory {
    fn clone(&self) -> Self {
        let state = self
            .state
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Self {
            identity: StorageIdentity::next(),
            state: RwLock::new(state),
        }
    }
}

/// Read guard for [`MainInventory`].
pub struct MainInventoryReadGuard<'a> {
    guard: RwLockReadGuard<'a, MainInventoryState>,
}

impl Deref for MainInventoryReadGuard<'_> {
    type Target = [ItemStack];

    fn deref(&self) -> &Self::Target {
        &self.guard.stacks
    }
}

impl MainInventoryReadGuard<'_> {
    pub(crate) fn snapshot(&self, slot: usize) -> Option<(ItemStack, u64)> {
        self.guard.snapshot(slot)
    }
}

/// Write guard for [`MainInventory`].
///
/// Indexed writes and [`Self::swap`] bump only the affected slots. Mutable
/// access through [`DerefMut`] (such as `iter_mut` or `fill`) cannot identify
/// the touched slots and bumps every slot conservatively, so existing direct
/// writes through the lock still invalidate snapshots.
pub struct MainInventoryWriteGuard<'a> {
    guard: RwLockWriteGuard<'a, MainInventoryState>,
}

impl Deref for MainInventoryWriteGuard<'_> {
    type Target = [ItemStack];

    fn deref(&self) -> &Self::Target {
        &self.guard.stacks
    }
}

impl DerefMut for MainInventoryWriteGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.guard.bump_all();
        &mut self.guard.stacks
    }
}

impl Index<usize> for MainInventoryWriteGuard<'_> {
    type Output = ItemStack;

    fn index(&self, slot: usize) -> &Self::Output {
        &self.guard.stacks[slot]
    }
}

impl IndexMut<usize> for MainInventoryWriteGuard<'_> {
    fn index_mut(&mut self, slot: usize) -> &mut Self::Output {
        self.guard.bump(slot);
        &mut self.guard.stacks[slot]
    }
}

impl MainInventoryWriteGuard<'_> {
    #[must_use]
    pub(crate) fn generation(&self, slot: usize) -> Option<u64> {
        self.guard.generations.get(slot).copied()
    }

    pub(crate) fn replace_if_generation(
        &mut self,
        slot: usize,
        generation: u64,
        replacement: ItemStack,
    ) -> bool {
        self.guard
            .replace_if_generation(slot, generation, replacement)
    }

    /// Swaps two slots and bumps both slots' mutation generations.
    pub fn swap(&mut self, first: usize, second: usize) {
        self.guard.swap(first, second);
    }

    /// Replaces every stack with an empty stack and bumps every generation.
    pub fn clear_all(&mut self) {
        self.guard.clear_all();
    }

    /// Takes every stack, replacing the inventory with empty stacks and bumping
    /// every generation.
    #[must_use]
    pub fn take_all(&mut self) -> [ItemStack; PlayerInventory::MAIN_SIZE] {
        self.guard.take_all()
    }
}

#[derive(Clone, PartialEq, Eq)]
enum SlotSnapshotTarget {
    Main,
    Equipment(EquipmentSlot),
}

/// Snapshot of one exact player inventory slot, its storage identity, and its
/// mutation generation.
///
/// The snapshot is taken under the slot's existing lock. Committing replaces
/// the slot only in the same storage instance and while its generation is
/// unchanged, so a different storage, a replaced storage, or a slot that
/// changed and changed back cannot be overwritten by a stale snapshot.
#[derive(Clone)]
pub struct SlotSnapshot {
    slot: usize,
    target: SlotSnapshotTarget,
    storage_identity: StorageIdentity,
    stack: ItemStack,
    generation: u64,
    selection_generation: Option<u64>,
}

/// Result of conditionally removing a slot through a [`SlotSnapshot`].
pub enum SnapshotSlotRemoval {
    /// The slot still matched the snapshot and the predicate accepted its stack,
    /// so that stack was removed and returned.
    Removed(ItemStack),
    /// The snapshot no longer matches the slot's storage instance, equipment
    /// mapping, mutation generation, or stack contents, so nothing was removed.
    Conflict,
    /// The slot still matched the snapshot, but it was empty or the predicate
    /// rejected its stack, so nothing was removed.
    NotMatched,
}

/// Result of an atomic hand-to-humanoid-armor transition.
pub struct HandArmorSwap {
    pub hand: ItemStack,
    pub equipped: ItemStack,
    pub displaced: Option<ItemStack>,
}

pub enum HandArmorSwapResult {
    Swapped(HandArmorSwap),
    Conflict,
    Unchanged,
}

/// Result of an atomic hotbar/off-hand swap with a player armor slot.
pub struct PlayerArmorSlotSwap {
    pub button: ItemStack,
    pub armor: ItemStack,
    pub taken: Option<ItemStack>,
    pub displaced: Option<ItemStack>,
}

pub enum PlayerArmorSlotSwapResult {
    Swapped(PlayerArmorSlotSwap),
    Conflict,
    Unchanged,
}

impl SlotSnapshot {
    /// Returns the exact player inventory slot index this snapshot was taken from.
    #[must_use]
    pub const fn slot(&self) -> usize {
        self.slot
    }

    /// Returns whether both snapshots identify the same storage slot.
    #[must_use]
    pub fn is_same_storage_slot(&self, other: &Self) -> bool {
        self.slot == other.slot
            && self.target == other.target
            && self.storage_identity == other.storage_identity
    }

    /// Returns whether both snapshots identify the same exact slot state.
    #[must_use]
    pub fn is_same_slot_state(&self, other: &Self) -> bool {
        self.is_same_storage_slot(other)
            && self.generation == other.generation
            && self.stack.are_equal(other.stack())
    }

    /// Returns the stack in the slot when the snapshot was taken.
    #[must_use]
    pub const fn stack(&self) -> &ItemStack {
        &self.stack
    }

    /// Returns the slot's mutation generation when the snapshot was taken.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }
}

/// The player's inventory.
///
/// Contains 36 main inventory slots (hotbar + main storage) plus
/// equipment slots accessed through [`EntityEquipment`].
pub struct PlayerInventory {
    /// The 36 main inventory slots (slots 0-35).
    ///
    /// The first 9 slots (0-8) are the hotbar, the remaining 27 (9-35) are the main storage.
    main_inventory: MainInventory,
    // Lock after main_inventory. Keep undecodable entries intact across saves.
    plugin_slots: Mutex<Option<NbtTag>>,
    /// Mapping of slot indices to equipment slot types.
    ///
    /// Used to identify which slots correspond to armor and off-hand equipment.
    pub equipment_slots: Arc<FxHashMap<usize, EquipmentSlot>>,
    /// The currently selected hotbar slot index (0-8).
    selected_slot: AtomicU8,
    selection_generation: AtomicU64,
    selection_lock: std::sync::Mutex<()>,
    /// The entity equipment storage for armor and off-hand items.
    ///
    /// This is separate from the main inventory and is rendered on the player model.
    pub entity_equipment: Arc<EntityEquipment>,
}

impl PlayerInventory {
    /// Size of the main inventory (36 slots: 27 storage + 9 hotbar).
    pub const MAIN_SIZE: usize = 36;
    /// Size of the hotbar (9 slots).
    const HOTBAR_SIZE: usize = 9;
    /// Slot index for the off-hand (40).
    pub const OFF_HAND_SLOT: usize = 40;

    /// Creates a new player inventory.
    ///
    /// # Arguments
    /// - `entity_equipment` - The entity equipment storage for armor/off-hand
    /// - `equipment_slots` - Mapping of slot indices to equipment slots
    // TODO: Add inventory load from nbt
    pub fn new(
        entity_equipment: Arc<EntityEquipment>,
        equipment_slots: Arc<FxHashMap<usize, EquipmentSlot>>,
    ) -> Self {
        Self {
            main_inventory: MainInventory::new(),
            plugin_slots: Mutex::default(),
            equipment_slots,
            selected_slot: AtomicU8::new(0),
            selection_generation: AtomicU64::new(0),
            selection_lock: std::sync::Mutex::new(()),
            entity_equipment,
        }
    }

    /// Returns the tracked main inventory storage.
    #[must_use]
    pub const fn main_inventory(&self) -> &MainInventory {
        &self.main_inventory
    }

    const PLUGIN_SLOTS: &str = "PumpkinPluginSlots";

    pub fn load_main_slots(&self, nbt: &NbtCompound, items: [ItemStack; Self::MAIN_SIZE]) {
        let mut main = self
            .main_inventory
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        main.clone_from_slice(&items);
        *self
            .plugin_slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = nbt.get(Self::PLUGIN_SLOTS).cloned();
        drop(main);
        self.return_storage_cursor();
    }

    pub fn write_main_slots(&self, nbt: &mut NbtCompound, items: &mut Vec<NbtTag>) {
        let main = self
            .main_inventory
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        Self::append_main(&main, items);
        if let Some(slots) = self
            .plugin_slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            nbt.put(Self::PLUGIN_SLOTS, slots.clone());
        }
    }

    fn append_main(main: &[ItemStack], items: &mut Vec<NbtTag>) {
        for (i, stack) in main.iter().enumerate() {
            if let Some(mut item) = stack.to_nbt() {
                item.put_byte("Slot", i as i8);
                items.push(NbtTag::Compound(item));
            }
        }
    }

    /// None indicates unreadable data, not an empty slot.
    #[must_use]
    pub fn plugin_slot(&self, owner: &str, slot: u8) -> Option<ItemStack> {
        let slots = self
            .plugin_slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let key = format!("{owner}:{slot}");
        match slots.as_ref() {
            None => Some(ItemStack::EMPTY.clone()),
            Some(NbtTag::Compound(map)) => match map.get(&key) {
                None => Some(ItemStack::EMPTY.clone()),
                Some(NbtTag::Compound(item)) => {
                    let stack = ItemStack::read_item_stack(item)?;
                    (stack.to_nbt().as_ref() == Some(item)).then_some(stack)
                }
                _ => None,
            },
            _ => None,
        }
    }

    /// Move or exchange reviewed stacks under the same locks as saving.
    #[must_use]
    pub fn transfer_plugin_slot(
        &self,
        target: TransferSlot<'_>,
        main_slot: usize,
        movement: SlotMove<'_>,
        expected: &ItemStack,
        commit: impl FnOnce(
            &[ItemStack],
            Option<&NbtTag>,
            Option<NbtCompound>,
            Option<&ItemStack>,
        ) -> bool,
    ) -> bool {
        if let SlotMove::Cursor(action) = movement {
            return self.move_storage_cursor(
                target,
                main_slot,
                expected,
                action,
                |main, extra, shared| commit(main, extra, shared, None),
            );
        }
        let offhand = main_slot == Self::OFF_HAND_SLOT;
        if expected.is_empty()
            || (main_slot >= Self::MAIN_SIZE && !offhand)
            || (offhand
                && !matches!(
                    movement,
                    SlotMove::Deposit | SlotMove::Withdraw | SlotMove::Exchange(_)
                ))
        {
            return false;
        }
        let Some(encoded) = expected.to_nbt() else {
            return false;
        };
        let Some(decoded) = ItemStack::read_item_stack(&encoded) else {
            return false;
        };
        if !expected.are_equal(&decoded) || decoded.to_nbt().as_ref() != Some(&encoded) {
            return false;
        }
        let mut main = self
            .main_inventory
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let mut slots = self
            .plugin_slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (key, mut next, shared) = match target {
            TransferSlot::Main => return false,
            TransferSlot::Personal(owner, slot) => (
                format!("{owner}:{slot}"),
                slots
                    .clone()
                    .unwrap_or_else(|| NbtTag::Compound(NbtCompound::new())),
                false,
            ),
            TransferSlot::Shared(data) => ("Item".to_owned(), NbtTag::Compound(data), true),
        };
        let NbtTag::Compound(map) = &mut next else {
            return false;
        };
        let mut proposed = main.to_vec();
        let mut equipment = if offhand {
            let guard = match self.entity_equipment.try_lock() {
                Ok(guard) => guard,
                Err(TryLockError::Poisoned(error)) => error.into_inner(),
                Err(TryLockError::WouldBlock) => return false,
            };
            proposed.push(guard.get(&EquipmentSlot::OFF_HAND));
            Some(guard)
        } else {
            None
        };
        let main_slot = if offhand { Self::MAIN_SIZE } else { main_slot };
        if matches!(movement, SlotMove::QuickWithdraw) {
            if map.get_compound(&key) != Some(&encoded) {
                return false;
            }
            let mut leftover = decoded;
            quick_withdraw(&mut proposed, &mut leftover);
            if leftover.item_count == expected.item_count {
                return false;
            }
            if leftover.is_empty() {
                map.child_tags.remove(key.as_str());
            } else if let Some(tag) = leftover.to_nbt() {
                map.put_compound(&key, tag);
            } else {
                return false;
            }
        } else if matches!(movement, SlotMove::Deposit) {
            if !proposed[main_slot].are_equal(expected)
                || proposed[main_slot].to_nbt().as_ref() != Some(&encoded)
            {
                return false;
            }
            if map.get(&key).is_some() {
                return false;
            }
            map.put_compound(&key, encoded);
            proposed[main_slot] = ItemStack::EMPTY.clone();
        } else {
            if map.get_compound(&key) != Some(&encoded) {
                return false;
            }
            if let SlotMove::Exchange(other) | SlotMove::MergeDeposit(other) = movement {
                let Some(tag) = other.to_nbt() else {
                    return false;
                };
                if other.is_empty()
                    || !proposed[main_slot].are_equal(other)
                    || proposed[main_slot].to_nbt().as_ref() != Some(&tag)
                    || !ItemStack::read_item_stack(&tag).is_some_and(|stack| {
                        stack.are_equal(other) && stack.to_nbt().as_ref() == Some(&tag)
                    })
                {
                    return false;
                }
                if matches!(movement, SlotMove::MergeDeposit(_)) {
                    if !decoded.is_stackable() || !decoded.are_items_and_components_equal(other) {
                        return false;
                    }
                    let amount = decoded
                        .get_max_stack_size()
                        .saturating_sub(decoded.item_count)
                        .min(other.item_count);
                    if amount == 0 {
                        return false;
                    }
                    let Some(merged) = decoded
                        .copy_with_count(decoded.item_count + amount)
                        .to_nbt()
                    else {
                        return false;
                    };
                    map.put_compound(&key, merged);
                    proposed[main_slot] = if amount == other.item_count {
                        ItemStack::EMPTY.clone()
                    } else {
                        other.copy_with_count(other.item_count - amount)
                    };
                } else {
                    map.put_compound(&key, tag);
                    proposed[main_slot] = decoded;
                }
            } else {
                if !proposed[main_slot].is_empty() {
                    return false;
                }
                map.child_tags.remove(key.as_str());
                proposed[main_slot] = decoded;
            }
        }
        let replacement = if offhand { proposed.pop() } else { None };
        if shared {
            if !commit(
                &proposed,
                slots.as_ref(),
                Some(std::mem::take(map)),
                replacement.as_ref(),
            ) {
                return false;
            }
        } else {
            if !commit(&proposed, Some(&next), None, replacement.as_ref()) {
                return false;
            }
            *slots = Some(next);
        }
        if let (Some(guard), Some(stack)) = (&mut equipment, replacement) {
            guard.put(&EquipmentSlot::OFF_HAND, stack);
        }
        for (index, replacement) in proposed.into_iter().enumerate() {
            if !main[index].are_equal(&replacement) {
                main[index] = replacement;
            }
        }
        true
    }

    /// The receipt shares the main-slot snapshot lock and survives item use.
    pub fn deliver_once(
        &self,
        owner: &str,
        id: i64,
        item: &ItemStack,
        count: u32,
        commit: impl FnOnce(&[ItemStack], &NbtTag) -> bool,
    ) -> Option<u32> {
        let limit = item.get_max_stack_size();
        if id <= 0
            || count == 0
            || item.is_empty()
            || item.item_count != 1
            || !(1..=pumpkin_data::item_stack::MAX_NBT_COUNT).contains(&limit)
        {
            return None;
        }
        let mut main = self
            .main_inventory
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let mut slots = self
            .plugin_slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut next = slots
            .clone()
            .unwrap_or_else(|| NbtTag::Compound(NbtCompound::new()));
        let NbtTag::Compound(map) = &mut next else {
            return None;
        };
        let key = format!("{owner}:delivery");
        // append_main omits stacks which cannot be encoded.
        if main
            .iter()
            .any(|stack| !stack.is_empty() && stack.to_nbt().is_none())
        {
            return None;
        }
        if let Some(tag) = map.get(&key) {
            let receipt = tag.extract_compound()?;
            let previous = receipt.get_long("Id")?;
            if previous >= id {
                let delivered = u32::try_from(receipt.get_int("Count")?).ok()?;
                // A previous rename may have succeeded without confirming directory sync.
                return (previous == id && delivered <= count && commit(&main, &next))
                    .then_some(delivered);
            }
        }
        let mut proposed = main.to_vec();
        let mut remaining = count;
        item.to_nbt()?;
        while remaining > 0 {
            let batch = remaining.min(u32::from(limit)) as u8;
            let mut stack = item.copy_with_count(batch);
            quick_withdraw(&mut proposed, &mut stack);
            remaining -= u32::from(batch - stack.item_count);
            if !stack.is_empty() {
                break;
            }
        }
        let delivered = count - remaining;
        if delivered == 0 {
            return Some(0);
        }
        let mut receipt = NbtCompound::new();
        receipt.put_long("Id", id);
        receipt.put_int("Count", i32::try_from(delivered).ok()?);
        map.put_compound(&key, receipt);
        if !commit(&proposed, &next) {
            return None;
        }
        *slots = Some(next);
        for (index, replacement) in proposed.into_iter().enumerate() {
            if !main[index].are_equal(&replacement) {
                main[index] = replacement;
            }
        }
        Some(delivered)
    }

    pub fn update_main_snapshot(
        nbt: &mut NbtCompound,
        main: &[ItemStack],
        slots: Option<&NbtTag>,
        offhand: Option<&ItemStack>,
    ) -> bool {
        let Some(NbtTag::List(items)) = nbt.child_tags.get_mut("Inventory") else {
            return false;
        };
        items.retain(|item| {
            !item
                .extract_compound()
                .and_then(|c| c.get_byte("Slot"))
                .is_some_and(|i| (0..36).contains(&i))
        });
        Self::append_main(main, items);
        if let Some(stack) = offhand {
            // Loading reads the inventory list first and then overlays equipment.
            items.retain(|item| {
                !matches!(
                    item.extract_compound().and_then(|c| c.get_byte("Slot")),
                    Some(-106 | 40)
                )
            });
            let tag = stack.to_nbt();
            if !stack.is_empty() && tag.is_none() {
                return false;
            }
            if let Some(mut item) = tag.clone() {
                item.put_byte("Slot", -106);
                items.push(NbtTag::Compound(item));
            }
            let Some(NbtTag::Compound(equipment)) = nbt.child_tags.get_mut("equipment") else {
                return false;
            };
            equipment.child_tags.remove("offhand");
            if let Some(item) = tag {
                equipment.put_compound("offhand", item);
            }
        }
        if let Some(slots) = slots {
            nbt.put(Self::PLUGIN_SLOTS, slots.clone());
        } else {
            nbt.child_tags.remove(Self::PLUGIN_SLOTS);
        }
        true
    }

    /// Captures one exact slot's stack and mutation generation, bound to the
    /// storage instance that owns the slot.
    ///
    /// Slot indices map to the main inventory first and then to the equipment
    /// slot mapping. This never reads `selected_slot`, takes only the
    /// target slot's existing lock, and runs no callbacks. Returns `None` for an
    /// unknown slot index.
    #[must_use]
    pub fn snapshot_slot(&self, slot: usize) -> Option<SlotSnapshot> {
        if slot < Self::MAIN_SIZE {
            let inventory = self
                .main_inventory
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            let (stack, generation) = inventory.snapshot(slot)?;
            Some(SlotSnapshot {
                slot,
                target: SlotSnapshotTarget::Main,
                storage_identity: self.main_inventory.identity(),
                stack,
                generation,
                selection_generation: None,
            })
        } else if let Some(equipment_slot) = self.equipment_slots.get(&slot) {
            let equipment = self
                .entity_equipment
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let equipment_snapshot = equipment.snapshot_slot(equipment_slot);
            Some(SlotSnapshot {
                slot,
                target: SlotSnapshotTarget::Equipment(equipment_slot.clone()),
                storage_identity: equipment_snapshot.storage_identity(),
                stack: equipment_snapshot.stack().clone(),
                generation: equipment_snapshot.generation(),
                selection_generation: None,
            })
        } else {
            None
        }
    }

    /// Captures one hand's exact slot, stack, and mutation generation together.
    ///
    /// A right-hand snapshot holds the selection lock across reading
    /// `selected_slot` and snapshotting that exact slot, so selecting another
    /// hotbar slot cannot split the pair. A left-hand snapshot uses the fixed
    /// off-hand slot.
    #[must_use]
    pub fn snapshot_hand(&self, hand: Hand) -> Option<SlotSnapshot> {
        match hand {
            Hand::Left => self.snapshot_slot(Self::OFF_HAND_SLOT),
            Hand::Right => {
                let _selection = self
                    .selection_lock
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let slot = self.selected_slot.load(Ordering::Relaxed) as usize;
                let selection_generation = self.selection_generation.load(Ordering::Relaxed);
                let mut snapshot = self.snapshot_slot(slot)?;
                snapshot.selection_generation = Some(selection_generation);
                Some(snapshot)
            }
        }
    }

    /// Returns whether `slot` is the current slot for `hand`.
    #[must_use]
    pub fn slot_is_current_hand(&self, hand: Hand, slot: usize) -> bool {
        match hand {
            Hand::Left => slot == Self::OFF_HAND_SLOT,
            Hand::Right => {
                let _selection = self
                    .selection_lock
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                self.selected_slot.load(Ordering::Relaxed) as usize == slot
            }
        }
    }

    /// Returns whether `hand` still selects `slot` without any intervening
    /// selection change since `expected_generation` was captured.
    #[must_use]
    pub fn hand_selection_matches(
        &self,
        hand: Hand,
        slot: usize,
        expected_generation: Option<u64>,
    ) -> bool {
        let _selection = self
            .selection_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match hand {
            Hand::Left => slot == Self::OFF_HAND_SLOT,
            Hand::Right => {
                self.selected_slot.load(Ordering::Relaxed) as usize == slot
                    && expected_generation.is_some_and(|expected| {
                        self.selection_generation.load(Ordering::Relaxed) == expected
                    })
            }
        }
    }

    /// Runs `action` while holding the selection lock only if `slot` is the
    /// currently selected hotbar slot, passing the stable selection generation.
    ///
    /// `set_selected_slot` shares the selection lock and bumps the generation on
    /// each change, so neither the selected slot nor its version can change
    /// while `action` runs. Callers use this to serialize selected-hand
    /// equipment synchronization with selection changes without reading the
    /// selected slot again afterwards. The caller must hold the active-use lock
    /// first when used from active-use transitions; `action` must not run guest
    /// callbacks or acquire locks in the opposite order.
    pub fn with_selected_hotbar_slot<R>(
        &self,
        slot: usize,
        action: impl FnOnce(u64) -> R,
    ) -> Option<R> {
        let _selection = self
            .selection_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.selected_slot.load(Ordering::Relaxed) as usize != slot {
            return None;
        }
        Some(action(self.selection_generation.load(Ordering::Relaxed)))
    }

    /// Runs `action` while holding the selection lock only if `hand` still
    /// selects `slot` with the same selection generation.
    ///
    /// The caller must hold the active-use lock first when used from active-use
    /// transitions; `action` must not run guest callbacks or acquire locks in
    /// the opposite order.
    pub fn with_validated_hand_selection<R>(
        &self,
        hand: Hand,
        slot: usize,
        expected_generation: Option<u64>,
        action: impl FnOnce() -> R,
    ) -> Option<R> {
        let _selection = self
            .selection_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let selected_matches = match hand {
            Hand::Left => slot == Self::OFF_HAND_SLOT,
            Hand::Right => {
                self.selected_slot.load(Ordering::Relaxed) as usize == slot
                    && expected_generation.is_some_and(|expected| {
                        self.selection_generation.load(Ordering::Relaxed) == expected
                    })
            }
        };
        if !selected_matches {
            return None;
        }
        Some(action())
    }

    /// Runs `action` while holding the selection lock and the captured slot's
    /// storage lock, only if `snapshot` still names the current hand slot and
    /// that exact slot state. The captured selection generation is passed to
    /// `action` so later transitions can reject away-and-back selection ABA.
    ///
    /// The caller must hold the active-use lock first, giving the consistent
    /// active-use -> selection -> slot lock order. `action` must not run guest
    /// callbacks or acquire locks in the opposite order.
    pub fn with_validated_hand_snapshot<R>(
        &self,
        hand: Hand,
        snapshot: &SlotSnapshot,
        action: impl FnOnce(Option<u64>) -> R,
    ) -> Option<R> {
        let _selection = self
            .selection_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let selection_generation = match hand {
            Hand::Left => {
                if snapshot.slot != Self::OFF_HAND_SLOT {
                    return None;
                }
                None
            }
            Hand::Right => {
                if self.selected_slot.load(Ordering::Relaxed) as usize != snapshot.slot {
                    return None;
                }
                let generation = self.selection_generation.load(Ordering::Relaxed);
                if snapshot.selection_generation != Some(generation) {
                    return None;
                }
                Some(generation)
            }
        };
        match &snapshot.target {
            SlotSnapshotTarget::Main => {
                if snapshot.slot >= Self::MAIN_SIZE {
                    return None;
                }
                let inventory = self
                    .main_inventory
                    .read()
                    .unwrap_or_else(PoisonError::into_inner);
                let (stack, generation) = inventory.snapshot(snapshot.slot)?;
                if self.main_inventory.identity() != snapshot.storage_identity
                    || generation != snapshot.generation
                    || !stack.are_equal(snapshot.stack())
                {
                    return None;
                }
                Some(action(selection_generation))
            }
            SlotSnapshotTarget::Equipment(equipment_slot) => {
                if self.equipment_slots.get(&snapshot.slot) != Some(equipment_slot) {
                    return None;
                }
                let equipment = self
                    .entity_equipment
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if equipment.storage_identity() != snapshot.storage_identity
                    || equipment.generation(equipment_slot) != snapshot.generation
                    || !equipment.get(equipment_slot).are_equal(snapshot.stack())
                {
                    return None;
                }
                Some(action(selection_generation))
            }
        }
    }

    /// Swaps one item from a hand into a validated humanoid armor slot.
    ///
    /// `displaced` is returned only when the hand had more than one item, so
    /// callers can offer it after all inventory locks have been released.
    #[must_use]
    pub fn swap_hand_to_armor_if_unchanged(
        &self,
        hand: Hand,
        hand_snapshot: &SlotSnapshot,
        armor_snapshot: &EquipmentSlotSnapshot,
        creative: bool,
    ) -> HandArmorSwapResult {
        let _selection = self
            .selection_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match hand {
            Hand::Left if hand_snapshot.slot != Self::OFF_HAND_SLOT => {
                return HandArmorSwapResult::Conflict;
            }
            Hand::Right
                if hand_snapshot.slot >= Self::HOTBAR_SIZE
                    || self.selected_slot.load(Ordering::Relaxed) as usize
                        != hand_snapshot.slot
                    || hand_snapshot.selection_generation
                        != Some(self.selection_generation.load(Ordering::Relaxed)) =>
            {
                return HandArmorSwapResult::Conflict;
            }
            _ => {}
        }
        if armor_snapshot.slot() != &EquipmentSlot::HEAD
            && armor_snapshot.slot() != &EquipmentSlot::CHEST
            && armor_snapshot.slot() != &EquipmentSlot::LEGS
            && armor_snapshot.slot() != &EquipmentSlot::FEET
        {
            return HandArmorSwapResult::Unchanged;
        }

        let mut main = self
            .main_inventory
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let mut equipment = self
            .entity_equipment
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let hand_is_main = matches!(hand_snapshot.target, SlotSnapshotTarget::Main)
            && hand_snapshot.slot < Self::MAIN_SIZE
            && self.main_inventory.identity() == hand_snapshot.storage_identity
            && main.generation(hand_snapshot.slot) == Some(hand_snapshot.generation)
            && main[hand_snapshot.slot].are_equal(hand_snapshot.stack());
        let hand_equipment_slot = match (&hand, &hand_snapshot.target) {
            (Hand::Left, SlotSnapshotTarget::Equipment(slot))
                if *slot == EquipmentSlot::OFF_HAND =>
            {
                Some(slot)
            }
            _ => None,
        };
        let hand_is_equipment = hand_equipment_slot.is_some_and(|slot| {
            self.equipment_slots.get(&hand_snapshot.slot) == Some(slot)
                && equipment.storage_identity() == hand_snapshot.storage_identity
                && equipment.generation(slot) == hand_snapshot.generation
                && equipment.get(slot).are_equal(hand_snapshot.stack())
        });
        if (!hand_is_main && !hand_is_equipment) || !equipment.matches_snapshot(armor_snapshot) {
            return HandArmorSwapResult::Conflict;
        }

        let held = hand_snapshot.stack();
        if held.is_empty() {
            return HandArmorSwapResult::Conflict;
        }
        let Some(equippable) = held.get_data_component::<EquippableImpl>() else {
            return HandArmorSwapResult::Unchanged;
        };
        if !equippable.swappable
            || equippable.slot != armor_snapshot.slot()
            || equippable
                .allowed_entities
                .as_ref()
                .is_some_and(|allowed| !allowed.contains(&pumpkin_data::entity::EntityType::PLAYER))
        {
            return HandArmorSwapResult::Unchanged;
        }
        let current = equipment.get(armor_snapshot.slot());
        if current.has_prevent_armor_change() && !creative
            || current.are_items_and_components_equal(held)
        {
            return HandArmorSwapResult::Unchanged;
        }
        let multiple = held.item_count > 1;
        let (next_hand, incoming) = if multiple {
            (
                if creative {
                    held.clone()
                } else {
                    held.copy_with_count(held.item_count - 1)
                },
                held.copy_with_count(1),
            )
        } else {
            (
                if creative && current.is_empty() {
                    held.clone()
                } else {
                    equipment.clean_outgoing_trim_clone(armor_snapshot.slot(), &current)
                },
                held.clone(),
            )
        };
        let Some(transition): Option<ArmorSlotTransition> =
            equipment.transition_armor_slot_if_unchanged(armor_snapshot, &incoming)
        else {
            return HandArmorSwapResult::Conflict;
        };
        if hand_is_main {
            let replaced = main.replace_if_generation(
                hand_snapshot.slot,
                hand_snapshot.generation,
                next_hand.clone(),
            );
            if !replaced {
                return HandArmorSwapResult::Conflict;
            }
        } else {
            let Some(slot) = hand_equipment_slot else {
                return HandArmorSwapResult::Conflict;
            };
            equipment.put(slot, next_hand.clone());
        }
        HandArmorSwapResult::Swapped(HandArmorSwap {
            hand: next_hand,
            equipped: transition.stored,
            displaced: (multiple && !transition.outgoing.is_empty()).then_some(transition.outgoing),
        })
    }

    /// Atomically swaps a hotbar or off-hand slot with a validated humanoid
    /// armor slot under the installed trim policy.
    ///
    /// `displaced` is returned when the button stack overflowed the armor slot
    /// over an occupied one, so callers can insert or drop it after releasing
    /// all inventory locks. No slot callbacks or packet sends run here.
    #[must_use]
    pub fn swap_slot_with_armor_if_unchanged(
        &self,
        button: usize,
        button_snapshot: &SlotSnapshot,
        armor_snapshot: &EquipmentSlotSnapshot,
        max_count: u8,
    ) -> PlayerArmorSlotSwapResult {
        if armor_snapshot.slot().slot_type() != EquipmentType::HumanoidArmor {
            return PlayerArmorSlotSwapResult::Unchanged;
        }
        let is_main = button < Self::HOTBAR_SIZE;
        let is_offhand = button == Self::OFF_HAND_SLOT;
        if (!is_main && !is_offhand) || button_snapshot.slot != button {
            return PlayerArmorSlotSwapResult::Conflict;
        }
        if is_main {
            if !matches!(button_snapshot.target, SlotSnapshotTarget::Main)
                || self.main_inventory.identity() != button_snapshot.storage_identity
            {
                return PlayerArmorSlotSwapResult::Conflict;
            }
        } else if self.equipment_slots.get(&button) != Some(&EquipmentSlot::OFF_HAND)
            || !matches!(
                &button_snapshot.target,
                SlotSnapshotTarget::Equipment(slot) if slot == &EquipmentSlot::OFF_HAND
            )
        {
            return PlayerArmorSlotSwapResult::Conflict;
        }
        let source = button_snapshot.stack();
        let armor = armor_snapshot.stack();
        if source.is_empty() && armor.is_empty() {
            return PlayerArmorSlotSwapResult::Unchanged;
        }
        if !source.is_empty() && max_count == 0 {
            return PlayerArmorSlotSwapResult::Unchanged;
        }

        // Lock main before equipment to match the other player transfers.
        let mut main = self
            .main_inventory
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let mut equipment = self
            .entity_equipment
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if is_main {
            if self.main_inventory.identity() != button_snapshot.storage_identity
                || main.generation(button) != Some(button_snapshot.generation)
                || !main[button].are_equal(button_snapshot.stack())
            {
                return PlayerArmorSlotSwapResult::Conflict;
            }
        } else if equipment.storage_identity() != button_snapshot.storage_identity
            || equipment.generation(&EquipmentSlot::OFF_HAND) != button_snapshot.generation
            || !equipment
                .get(&EquipmentSlot::OFF_HAND)
                .are_equal(button_snapshot.stack())
        {
            return PlayerArmorSlotSwapResult::Conflict;
        }
        if !equipment.matches_snapshot(armor_snapshot) {
            return PlayerArmorSlotSwapResult::Conflict;
        }

        let source_is_empty = source.is_empty();
        let armor_is_empty = armor.is_empty();
        let exceeds = !source_is_empty && source.item_count > max_count;
        let (incoming, split_button) = if source_is_empty {
            (ItemStack::EMPTY.clone(), None)
        } else if exceeds {
            let mut remainder = source.clone();
            let incoming = remainder.split(max_count);
            (incoming, Some(remainder))
        } else {
            (source.clone(), None)
        };
        let Some(ArmorSlotTransition { stored, outgoing }) =
            equipment.transition_armor_slot_if_unchanged(armor_snapshot, &incoming)
        else {
            return PlayerArmorSlotSwapResult::Conflict;
        };
        let next_button = if !source_is_empty && (armor_is_empty || exceeds) {
            split_button.unwrap_or_else(|| ItemStack::EMPTY.clone())
        } else {
            outgoing.clone()
        };
        let taken = (source_is_empty || !armor_is_empty).then(|| outgoing.clone());
        let displaced = (!source_is_empty && !armor_is_empty && exceeds).then_some(outgoing);
        if is_main {
            // Generation was verified above under this same write lock, so
            // this write cannot race a stale snapshot.
            main[button] = next_button.clone();
        } else {
            equipment.put(&EquipmentSlot::OFF_HAND, next_button.clone());
        }
        PlayerArmorSlotSwapResult::Swapped(PlayerArmorSlotSwap {
            button: next_button,
            armor: stored,
            taken,
            displaced,
        })
    }

    /// Returns whether the exact slot of `snapshot` still belongs to the same
    /// storage instance, has the same mutation generation, and holds the same
    /// stack contents.
    #[must_use]
    pub fn slot_matches_snapshot(&self, snapshot: &SlotSnapshot) -> bool {
        match &snapshot.target {
            SlotSnapshotTarget::Main => {
                if snapshot.slot >= Self::MAIN_SIZE {
                    return false;
                }
                let inventory = self
                    .main_inventory
                    .read()
                    .unwrap_or_else(PoisonError::into_inner);
                let Some((stack, generation)) = inventory.snapshot(snapshot.slot) else {
                    return false;
                };
                self.main_inventory.identity() == snapshot.storage_identity
                    && generation == snapshot.generation
                    && stack.are_equal(snapshot.stack())
            }
            SlotSnapshotTarget::Equipment(equipment_slot) => {
                if self.equipment_slots.get(&snapshot.slot) != Some(equipment_slot) {
                    return false;
                }
                let equipment = self
                    .entity_equipment
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                equipment.storage_identity() == snapshot.storage_identity
                    && equipment.generation(equipment_slot) == snapshot.generation
                    && equipment.get(equipment_slot).are_equal(snapshot.stack())
            }
        }
    }

    /// Replaces a snapshot's exact slot only while its storage identity,
    /// generation, and stack still match, returning the post-commit snapshot
    /// built under the same slot lock.
    ///
    /// The storage identity, generation, and stack equality are all compared
    /// under the target slot's existing lock as part of the replacement, so a
    /// slot that changed and changed back cannot be overwritten by a stale
    /// snapshot. A failed comparison writes nothing and leaves the generation
    /// unchanged. A successful commit bumps that slot's generation once. This
    /// takes only the target slot's existing lock and runs no callbacks.
    #[must_use]
    pub fn commit_slot_if_unchanged_with_snapshot(
        &self,
        snapshot: &SlotSnapshot,
        replacement: ItemStack,
    ) -> Option<SlotSnapshot> {
        match &snapshot.target {
            SlotSnapshotTarget::Main => {
                if snapshot.slot >= Self::MAIN_SIZE {
                    return None;
                }
                let mut inventory = self
                    .main_inventory
                    .write()
                    .unwrap_or_else(PoisonError::into_inner);
                if self.main_inventory.identity() != snapshot.storage_identity
                    || inventory.generation(snapshot.slot) != Some(snapshot.generation)
                    || !inventory[snapshot.slot].are_equal(snapshot.stack())
                {
                    return None;
                }
                if !inventory.replace_if_generation(
                    snapshot.slot,
                    snapshot.generation,
                    replacement.clone(),
                ) {
                    return None;
                }
                let generation = inventory.generation(snapshot.slot)?;
                Some(SlotSnapshot {
                    slot: snapshot.slot,
                    target: SlotSnapshotTarget::Main,
                    storage_identity: self.main_inventory.identity(),
                    stack: replacement,
                    generation,
                    selection_generation: snapshot.selection_generation,
                })
            }
            SlotSnapshotTarget::Equipment(equipment_slot) => {
                if self.equipment_slots.get(&snapshot.slot) != Some(equipment_slot) {
                    return None;
                }
                let mut equipment = self
                    .entity_equipment
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if equipment.storage_identity() != snapshot.storage_identity
                    || equipment.generation(equipment_slot) != snapshot.generation
                {
                    return None;
                }
                let current = equipment.get(equipment_slot);
                if !current.are_equal(snapshot.stack()) {
                    return None;
                }
                let replacement =
                    equipment.normalize_incoming_trim_clone(equipment_slot, &replacement);
                if !equipment.replace_if_generation(
                    equipment_slot,
                    snapshot.generation,
                    replacement,
                ) {
                    return None;
                }
                let generation = equipment.generation(equipment_slot);
                Some(SlotSnapshot {
                    slot: snapshot.slot,
                    target: SlotSnapshotTarget::Equipment(equipment_slot.clone()),
                    storage_identity: snapshot.storage_identity,
                    stack: equipment.get(equipment_slot),
                    generation,
                    selection_generation: snapshot.selection_generation,
                })
            }
        }
    }

    /// Replaces a snapshot's exact slot only while it still belongs to the same
    /// storage instance, its mutation generation is unchanged, and its stack
    /// still equals the snapshot stack, returning whether the replacement was
    /// committed.
    #[must_use]
    pub fn commit_slot_if_unchanged(
        &self,
        snapshot: &SlotSnapshot,
        replacement: ItemStack,
    ) -> bool {
        self.commit_slot_if_unchanged_with_snapshot(snapshot, replacement)
            .is_some()
    }

    /// Fast non-blocking count of an item across all main inventory slots.
    pub fn count_item(&self, item: &'static Item) -> u32 {
        let mut total = 0u32;
        if let Ok(inv) = self.main_inventory.try_read() {
            for stack in inv.iter() {
                if stack.get_item().id == item.id {
                    total += u32::from(stack.item_count);
                }
            }
        }
        total
    }

    /// Fast non-blocking check if the main inventory contains a given item.
    pub fn contains_item(&self, item: &'static Item) -> bool {
        if let Ok(inv) = self.main_inventory.try_read() {
            for stack in inv.iter() {
                if !stack.is_empty() && stack.get_item().id == item.id {
                    return true;
                }
            }
        }
        false
    }

    /// Gets the item in the currently selected hotbar slot.
    ///
    /// This is the item the player is currently holding in their main hand.
    pub fn held_item(&self) -> ItemStack {
        let inv = self
            .main_inventory
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inv[self.get_selected_slot() as usize].clone()
    }

    /// Sets the item in the currently selected hotbar slot.
    pub fn set_held_item(&self, stack: ItemStack) {
        let selected = self.get_selected_slot() as usize;
        let mut inv = self
            .main_inventory
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inv[selected] = stack;
    }

    /// Sets the item in the specified hand.
    pub fn set_stack_in_hand(&self, hand: Hand, stack: ItemStack) {
        match hand {
            Hand::Right => self.set_held_item(stack),
            Hand::Left => {
                let Some(slot) = self.equipment_slots.get(&Self::OFF_HAND_SLOT) else {
                    return;
                };
                self.entity_equipment
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .put(slot, stack);
            }
        }
    }

    /// Gets the item in the specified hand.
    ///
    /// # Arguments
    /// - `hand` - Which hand to get the item from
    pub fn get_stack_in_hand(&self, hand: Hand) -> ItemStack {
        match hand {
            Hand::Left => self.off_hand_item(),
            Hand::Right => self.held_item(),
        }
    }

    /// Gets the item in the off-hand.
    ///
    /// Mojang name: `getOffHandStack`
    pub fn off_hand_item(&self) -> ItemStack {
        let Some(slot) = self.equipment_slots.get(&Self::OFF_HAND_SLOT) else {
            return ItemStack::EMPTY.clone();
        };
        self.entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(slot)
    }

    /// Swaps the items between main hand and off-hand.
    ///
    /// # Returns
    /// The new main hand item and new off-hand item.
    pub fn swap_item(&self) -> (ItemStack, ItemStack) {
        let Some(slot) = self.equipment_slots.get(&Self::OFF_HAND_SLOT) else {
            return (ItemStack::EMPTY.clone(), ItemStack::EMPTY.clone());
        };
        let selected = self.get_selected_slot() as usize;
        let mut main_inv = self
            .main_inventory
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut equipment = self
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let main_hand_item = main_inv[selected].clone();
        let new_main = equipment.put(slot, main_hand_item.clone());
        main_inv[selected] = new_main.clone();
        (new_main, main_hand_item)
    }

    /// Checks if a slot index is a valid hotbar slot.
    #[must_use]
    pub const fn is_valid_hotbar_index(slot: usize) -> bool {
        slot < Self::HOTBAR_SIZE
    }

    /// Adds a stack to any available slot, prioritizing stacking with existing items.
    fn add_stack(&self, stack: ItemStack) -> usize {
        let mut slot_index = self.get_occupied_slot_with_room_for_stack(&stack);

        if slot_index == -1 {
            slot_index = self.get_empty_slot();
        }

        if slot_index == -1 {
            stack.item_count as usize
        } else {
            self.add_stack_to_slot(slot_index as usize, stack)
        }
    }

    /// Adds a stack to a specific slot.
    ///
    /// Returns the number of items that couldn't fit.
    fn add_stack_to_slot(&self, slot: usize, stack: ItemStack) -> usize {
        if slot >= Self::MAIN_SIZE {
            if let Some(slot_type) = self.equipment_slots.get(&slot) {
                let mut equipment = self
                    .entity_equipment
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mut current = equipment.get(slot_type);
                if current.is_empty() {
                    let max_stack = stack.get_max_stack_size();
                    if stack.item_count <= max_stack {
                        equipment.put(slot_type, stack);
                        return 0;
                    }

                    equipment.put(slot_type, stack.copy_with_count(max_stack));

                    return (stack.item_count - max_stack) as usize;
                } else if matches!(slot_type, EquipmentSlot::OffHand(_))
                    && current.are_items_and_components_equal(&stack)
                {
                    let count_left = current
                        .get_max_stack_size()
                        .saturating_sub(current.item_count);
                    let count_min = stack.item_count.min(count_left);
                    if count_min != 0 {
                        current.increment(count_min);
                        equipment.put(slot_type, current);
                    }
                    return (stack.item_count - count_min) as usize;
                }
            }
            return stack.item_count as usize;
        }

        let mut inv = self
            .main_inventory
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stack_count = stack.item_count;
        let self_stack = &mut inv[slot];

        if self_stack.is_empty() {
            *self_stack = stack.copy_with_count(0);
        }

        let count_left = self_stack.get_max_stack_size() - self_stack.item_count;
        let count_min = stack_count.min(count_left);

        if count_min != 0 {
            stack_count -= count_min;
            self_stack.increment(count_min);
        }
        stack_count as usize
    }

    /// Finds an empty slot in the inventory.
    ///
    /// # Returns
    /// The slot index or -1 if inventory is full.
    fn get_empty_slot(&self) -> i16 {
        let inv = self
            .main_inventory
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (i, stack) in inv.iter().enumerate() {
            if stack.is_empty() {
                return i as i16;
            }
        }
        -1
    }

    /// Checks if a stack can be added to an existing stack.
    fn can_stack_add_more(existing_stack: &ItemStack, stack: &ItemStack) -> bool {
        !existing_stack.is_empty()
            && existing_stack.are_items_and_components_equal(stack)
            && existing_stack.is_stackable()
            && existing_stack.item_count < existing_stack.get_max_stack_size()
    }

    /// Finds a slot with the same item type that has room for more items.
    ///
    /// Checks selected slot, off-hand, then other slots.
    fn get_occupied_slot_with_room_for_stack(&self, stack: &ItemStack) -> i16 {
        let selected = self.get_selected_slot() as usize;
        let inv = self
            .main_inventory
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if Self::can_stack_add_more(&inv[selected], stack) {
            return selected as i16;
        }

        let off_hand = self.off_hand_item();
        if Self::can_stack_add_more(&off_hand, stack) {
            return Self::OFF_HAND_SLOT as i16;
        }

        for (i, item) in inv.iter().enumerate() {
            if Self::can_stack_add_more(item, stack) {
                return i as i16;
            }
        }

        -1
    }

    /// Whether `insert_stack_anywhere` would place at least one item of `stack`.
    pub fn can_hold_any(&self, stack: &ItemStack) -> bool {
        self.get_occupied_slot_with_room_for_stack(stack) != -1 || self.get_empty_slot() != -1
    }

    /// Inserts a stack into any available slot.
    ///
    /// # Arguments
    /// - `stack` - The stack to insert (modified in place)
    ///
    /// # Returns
    /// `true` if any items were inserted, `false` otherwise.
    pub fn insert_stack_anywhere(&self, stack: &mut ItemStack) -> bool {
        self.insert_stack(-1, stack)
    }

    /// Inserts a stack into a specific slot or any slot.
    ///
    /// # Arguments
    /// - `slot` - The slot index, or -1 for any slot
    /// - `stack` - The stack to insert (modified in place)
    ///
    /// # Returns
    /// `true` if any items were inserted, `false` otherwise.
    pub fn insert_stack(&self, slot: i16, stack: &mut ItemStack) -> bool {
        if stack.is_empty() {
            return false;
        }

        let mut i;
        let start_count = stack.item_count;

        loop {
            i = stack.item_count;
            if slot == -1 {
                stack.set_count(self.add_stack(stack.clone()) as u8);
            } else {
                stack.set_count(self.add_stack_to_slot(slot as usize, stack.clone()) as u8);
            }

            if stack.is_empty() || stack.item_count >= i {
                break;
            }
        }

        stack.item_count < start_count
    }

    /// Finds the first slot containing a matching stack.
    ///
    /// # Returns
    /// The slot index or -1 if not found.
    pub fn get_slot_with_stack(&self, stack: &ItemStack) -> i16 {
        let inv = self
            .main_inventory
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (i, item) in inv.iter().enumerate() {
            if !item.is_empty() && item.are_items_and_components_equal(stack) {
                return i as i16;
            }
        }
        -1
    }

    /// Finds an empty hotbar slot to swap an item to.
    ///
    /// First looks for empty slots, then slots without enchantments.
    fn get_swappable_hotbar_slot(&self) -> usize {
        let inv = self
            .main_inventory
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let selected_slot = self.get_selected_slot() as usize;
        for i in 0..Self::HOTBAR_SIZE {
            let check_index = (i + selected_slot) % 9;
            if inv[check_index].is_empty() {
                return check_index;
            }
        }

        selected_slot
    }

    /// Swaps an item stack with an item on the hotbar.
    ///
    /// Finds an empty hotbar slot and places the stack there.
    pub fn swap_stack_with_hotbar(&self, stack: ItemStack) {
        let swappable = self.get_swappable_hotbar_slot();
        self.set_selected_slot(swappable as u8);
        let selected = self.get_selected_slot() as usize;
        let mut inv = self
            .main_inventory
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if let Some(empty_slot) = inv.iter().position(ItemStack::is_empty)
            && !inv[selected].is_empty()
        {
            inv[empty_slot] = inv[selected].clone();
        }

        inv[selected] = stack;
    }

    /// Swaps the items at two slot indices.
    pub fn swap_slot_with_hotbar(&self, slot: usize) {
        let swappable = self.get_swappable_hotbar_slot();
        self.set_selected_slot(swappable as u8);
        let selected = self.get_selected_slot() as usize;
        let mut inv = self
            .main_inventory
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inv.swap(selected, slot);
    }

    /// Gets the item in the specified slot (synchronously).
    pub fn get_slot(&self, slot: usize) -> ItemStack {
        if slot < Self::MAIN_SIZE {
            let inv = self
                .main_inventory
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inv[slot].clone()
        } else if let Some(slot_type) = self.equipment_slots.get(&slot) {
            self.entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(slot_type)
        } else {
            ItemStack::EMPTY.clone()
        }
    }

    /// Sets the item in the specified slot (synchronously).
    pub fn set_slot(&self, slot: usize, stack: ItemStack) {
        if slot < Self::MAIN_SIZE {
            let mut inv = self
                .main_inventory
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inv[slot] = stack;
        } else if let Some(slot_type) = self.equipment_slots.get(&slot) {
            self.entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .put(slot_type, stack);
        }
    }

    /// Applies a pending update only if the slot still matches the pre-event stack.
    #[must_use]
    pub fn replace_slot_if_unchanged(
        &self,
        slot: usize,
        expected: &ItemStack,
        updated: ItemStack,
    ) -> bool {
        if slot < Self::MAIN_SIZE {
            let mut inv = self
                .main_inventory
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !inv[slot].are_equal(expected) {
                return false;
            }
            inv[slot] = updated;
        } else if let Some(slot_type) = self.equipment_slots.get(&slot) {
            let mut equipment = self
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !equipment.get(slot_type).are_equal(expected) {
                return false;
            }
            equipment.put(slot_type, updated);
        } else {
            return false;
        }
        true
    }

    /// Removes and returns the stack in `slot` when `predicate` accepts it.
    ///
    /// The check and removal happen under the same slot lock, so the inspected
    /// stack is exactly the stack removed. `predicate` must be pure and
    /// side-effect-free and runs synchronously while that lock is held; it must
    /// not run plugin callbacks or client sync. This takes an exact inventory
    /// slot index and never reads `selected_slot`, so a concurrent selected-slot
    /// change cannot redirect the removal. A removed slot is replaced with an
    /// empty stack, discarding all of its data. Returns
    /// `None` for an empty slot, a rejected stack, or an unknown slot index.
    #[must_use]
    pub fn take_slot_if(
        &self,
        slot: usize,
        predicate: impl FnOnce(&ItemStack) -> bool,
    ) -> Option<ItemStack> {
        if slot < Self::MAIN_SIZE {
            let mut inv = self
                .main_inventory
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if inv[slot].is_empty() || !predicate(&inv[slot]) {
                return None;
            }
            Some(std::mem::replace(&mut inv[slot], ItemStack::EMPTY.clone()))
        } else if let Some(slot_type) = self.equipment_slots.get(&slot) {
            let mut equipment = self
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let current = equipment.get(slot_type);
            if current.is_empty() || !predicate(&current) {
                return None;
            }
            Some(equipment.put(slot_type, ItemStack::EMPTY.clone()))
        } else {
            None
        }
    }

    /// Removes and returns the exact slot of `snapshot` only while the slot
    /// still matches that snapshot and `predicate` accepts its stack.
    ///
    /// The storage identity, equipment slot mapping, mutation generation, and
    /// stack equality are checked under the same slot lock as the predicate and
    /// replacement, so only the validated snapshot's stack can be removed and a
    /// slot that changed and changed back is reported as a conflict instead of
    /// being deleted. On [`SnapshotSlotRemoval::Removed`] the slot is replaced
    /// with an empty stack, discarding all stack data; no other slot is touched.
    /// [`SnapshotSlotRemoval::Conflict`] and [`SnapshotSlotRemoval::NotMatched`]
    /// write nothing. `predicate` must be pure and side-effect-free and runs
    /// synchronously under the slot lock; it must not run plugin callbacks or
    /// client synchronization. This takes only the target slot's existing lock,
    /// never reads `selected_slot`, and runs no callbacks; the caller
    /// synchronizes the exact slot afterwards.
    #[must_use]
    pub fn take_slot_if_snapshot(
        &self,
        snapshot: &SlotSnapshot,
        predicate: impl FnOnce(&ItemStack) -> bool,
    ) -> SnapshotSlotRemoval {
        match &snapshot.target {
            SlotSnapshotTarget::Main => {
                if snapshot.slot >= Self::MAIN_SIZE {
                    return SnapshotSlotRemoval::Conflict;
                }
                let mut inventory = self
                    .main_inventory
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if self.main_inventory.identity() != snapshot.storage_identity
                    || inventory.generation(snapshot.slot) != Some(snapshot.generation)
                    || !inventory[snapshot.slot].are_equal(snapshot.stack())
                {
                    return SnapshotSlotRemoval::Conflict;
                }
                if inventory[snapshot.slot].is_empty() || !predicate(&inventory[snapshot.slot]) {
                    return SnapshotSlotRemoval::NotMatched;
                }
                let removed =
                    std::mem::replace(&mut inventory[snapshot.slot], ItemStack::EMPTY.clone());
                SnapshotSlotRemoval::Removed(removed)
            }
            SlotSnapshotTarget::Equipment(equipment_slot) => {
                if self.equipment_slots.get(&snapshot.slot) != Some(equipment_slot) {
                    return SnapshotSlotRemoval::Conflict;
                }
                let mut equipment = self
                    .entity_equipment
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if equipment.storage_identity() != snapshot.storage_identity
                    || equipment.generation(equipment_slot) != snapshot.generation
                {
                    return SnapshotSlotRemoval::Conflict;
                }
                let current = equipment.get(equipment_slot);
                if !current.are_equal(snapshot.stack()) {
                    return SnapshotSlotRemoval::Conflict;
                }
                if current.is_empty() || !predicate(&current) {
                    return SnapshotSlotRemoval::NotMatched;
                }
                let removed = equipment.put(equipment_slot, ItemStack::EMPTY.clone());
                SnapshotSlotRemoval::Removed(removed)
            }
        }
    }

    /// Gives a stack to the player or drops it if inventory is full.
    pub fn offer_or_drop_stack(&self, stack: ItemStack, player: &dyn InventoryPlayer) {
        self.offer(stack, true, player);
    }

    /// Gives a stack to the player, optionally notifying the client.
    ///
    /// # Arguments
    /// - `stack` - The stack to give
    /// - `notify_client` - Whether to send inventory update packets
    /// - `player` - The player to give the stack to
    pub fn offer(&self, stack: ItemStack, notify_client: bool, player: &dyn InventoryPlayer) {
        let mut stack = stack;
        while !stack.is_empty() {
            let mut room_for_stack = self.get_occupied_slot_with_room_for_stack(&stack);
            if room_for_stack == -1 {
                room_for_stack = self.get_empty_slot();
            }

            if room_for_stack == -1 {
                player.drop_item(stack, false);
                break;
            }

            let items_fit =
                stack.get_max_stack_size() - self.get_stack(room_for_stack as usize).item_count;
            if self.insert_stack(room_for_stack, &mut stack.split(items_fit)) && notify_client {
                player.enqueue_slot_set_packet(&CSetPlayerInventory::new(
                    i32::from(room_for_stack).into(),
                    &self.get_stack(room_for_stack as usize).into(),
                ));
            }
        }
    }
}

impl Clearable for PlayerInventory {
    fn clear(&self) {
        let mut inv = self
            .main_inventory
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inv.clear_all();
        self.entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

impl Inventory for PlayerInventory {
    fn size(&self) -> usize {
        Self::MAIN_SIZE + self.equipment_slots.len()
    }

    fn is_empty(&self) -> bool {
        let inv = self
            .main_inventory
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inv.iter().any(|s| !s.is_empty()) {
            return false;
        }

        for slot in self.equipment_slots.values() {
            let eq_item = self
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(slot);
            if !eq_item.is_empty() {
                return false;
            }
        }

        true
    }

    fn get_stack(&self, slot: usize) -> ItemStack {
        if slot < Self::MAIN_SIZE {
            let inv = self
                .main_inventory
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inv[slot].clone()
        } else if let Some(slot) = self.equipment_slots.get(&slot) {
            self.entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(slot)
        } else {
            ItemStack::EMPTY.clone()
        }
    }

    fn remove_stack(&self, slot: usize) -> ItemStack {
        if slot < Self::MAIN_SIZE {
            let mut inv = self
                .main_inventory
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::replace(&mut inv[slot], ItemStack::EMPTY.clone())
        } else if let Some(slot) = self.equipment_slots.get(&slot) {
            self.entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .put(slot, ItemStack::EMPTY.clone())
        } else {
            ItemStack::EMPTY.clone()
        }
    }

    fn remove_stack_specific(&self, slot: usize, amount: u8) -> ItemStack {
        if slot < Self::MAIN_SIZE {
            let mut inv = self
                .main_inventory
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !inv[slot].is_empty() && amount > 0 {
                inv[slot].split(amount)
            } else {
                ItemStack::EMPTY.clone()
            }
        } else if let Some(slot) = self.equipment_slots.get(&slot) {
            let mut equipment = self
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut stack = equipment.get(slot);

            if !stack.is_empty() && amount > 0 {
                let split = stack.split(amount);
                equipment.put(slot, stack);
                equipment.clean_outgoing_trim_clone(slot, &split)
            } else {
                ItemStack::EMPTY.clone()
            }
        } else {
            ItemStack::EMPTY.clone()
        }
    }

    fn set_stack(&self, slot: usize, stack: ItemStack) {
        if slot < Self::MAIN_SIZE {
            let mut inv = self
                .main_inventory
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inv[slot] = stack;
        } else if let Some(slot) = self.equipment_slots.get(&slot) {
            self.entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .put(slot, stack);
        } else {
            warn!("Failed to get Equipment Slot at {slot}");
        }
    }

    fn mark_dirty(&self) {}

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl PlayerInventory {
    /// Sets the selected hotbar slot.
    ///
    /// # Panics
    /// Panics if the slot index is not a valid hotbar index.
    pub fn set_selected_slot(&self, slot: u8) {
        if Self::is_valid_hotbar_index(slot as usize) {
            let _selection = self
                .selection_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if self.selected_slot.load(Ordering::Relaxed) != slot {
                let generation = self
                    .selection_generation
                    .load(Ordering::Relaxed)
                    .checked_add(1)
                    .unwrap_or_else(|| std::process::abort());
                self.selection_generation
                    .store(generation, Ordering::Relaxed);
                self.selected_slot.store(slot, Ordering::Relaxed);
            }
        }
    }

    /// Gets the currently selected hotbar slot index.
    pub fn get_selected_slot(&self) -> u8 {
        self.selected_slot.load(Ordering::Relaxed)
    }

    /// Inventory slot of an equipment slot -> the main hand is the selected hotbar slot
    pub fn equipment_slot_index(&self, slot: &EquipmentSlot) -> Option<usize> {
        if matches!(slot, EquipmentSlot::MainHand(_)) {
            return Some(self.get_selected_slot() as usize);
        }
        self.equipment_slots
            .iter()
            .find_map(|(index, equipment)| (equipment == slot).then_some(*index))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_equipment_slots;
    use pumpkin_data::item::Item;

    fn create_test_inventory() -> PlayerInventory {
        let equipment_slots = Arc::new(build_equipment_slots());
        let entity_equipment = Arc::new(EntityEquipment::new());
        PlayerInventory::new(entity_equipment, equipment_slots)
    }

    #[test]
    fn slot_damage_preserves_listener_edits() {
        let inventory = create_test_inventory();
        let original = ItemStack::new(1, &Item::BRUSH);
        let mut edited = original.clone();
        edited.set_damage(5);
        for slot in [0, PlayerInventory::OFF_HAND_SLOT] {
            inventory.set_slot(slot, edited.clone());
            assert!(!inventory.replace_slot_if_unchanged(
                slot,
                &original,
                ItemStack::EMPTY.clone()
            ));
            assert_eq!(inventory.get_slot(slot).get_damage(), 5);
            assert!(inventory.replace_slot_if_unchanged(slot, &edited, ItemStack::EMPTY.clone()));
            assert!(inventory.get_slot(slot).is_empty());
        }
    }

    #[test]
    fn add_stack_to_slot_offhand_when_empty() {
        let inv = create_test_inventory();
        let stack = ItemStack::new(10, &Item::ARROW);

        let leftover = inv.add_stack_to_slot(PlayerInventory::OFF_HAND_SLOT, stack);
        assert_eq!(leftover, 0);

        let off_hand = inv.off_hand_item();
        assert_eq!(off_hand.item.id, Item::ARROW.id);
        assert_eq!(off_hand.item_count, 10);
    }

    #[test]
    fn add_stack_to_slot_offhand_stacks_matching_item() {
        let inv = create_test_inventory();
        inv.set_stack_in_hand(Hand::Left, ItemStack::new(10, &Item::ARROW));

        let leftover = inv.add_stack_to_slot(
            PlayerInventory::OFF_HAND_SLOT,
            ItemStack::new(15, &Item::ARROW),
        );
        assert_eq!(leftover, 0);

        let off_hand = inv.off_hand_item();
        assert_eq!(off_hand.item.id, Item::ARROW.id);
        assert_eq!(off_hand.item_count, 25);
    }

    #[test]
    fn add_stack_to_slot_offhand_stacks_up_to_max() {
        let inv = create_test_inventory();
        inv.set_stack_in_hand(Hand::Left, ItemStack::new(60, &Item::ARROW));

        let leftover = inv.add_stack_to_slot(
            PlayerInventory::OFF_HAND_SLOT,
            ItemStack::new(10, &Item::ARROW),
        );
        assert_eq!(leftover, 6);

        let off_hand = inv.off_hand_item();
        assert_eq!(off_hand.item.id, Item::ARROW.id);
        assert_eq!(off_hand.item_count, 64);
    }

    #[test]
    fn add_stack_to_slot_offhand_rejects_different_item() {
        let inv = create_test_inventory();
        inv.set_stack_in_hand(Hand::Left, ItemStack::new(1, &Item::SHIELD));

        let leftover = inv.add_stack_to_slot(
            PlayerInventory::OFF_HAND_SLOT,
            ItemStack::new(10, &Item::ARROW),
        );
        assert_eq!(leftover, 10);

        let off_hand = inv.off_hand_item();
        assert_eq!(off_hand.item.id, Item::SHIELD.id);
        assert_eq!(off_hand.item_count, 1);
    }

    #[test]
    fn add_stack_to_slot_armor_does_not_stack() {
        let inv = create_test_inventory();
        let feet_slot = EquipmentSlot::FEET
            .get_offset_entity_slot_id(PlayerInventory::MAIN_SIZE as i32)
            as usize;
        let boots = ItemStack::new(1, &Item::IRON_BOOTS);

        let leftover = inv.add_stack_to_slot(feet_slot, boots.clone());
        assert_eq!(leftover, 0);

        let leftover_second = inv.add_stack_to_slot(feet_slot, boots);
        assert_eq!(leftover_second, 1);
    }

    #[test]
    fn pickup_stacks_into_offhand() {
        let inv = create_test_inventory();
        inv.set_stack_in_hand(Hand::Left, ItemStack::new(10, &Item::ARROW));

        let mut pickup = ItemStack::new(5, &Item::ARROW);
        let inserted = inv.insert_stack_anywhere(&mut pickup);

        assert!(inserted);
        assert!(pickup.is_empty());
        assert_eq!(inv.off_hand_item().item_count, 15);
    }

    #[test]
    fn pickup_prioritizes_held_main_hand_over_offhand() {
        let inv = create_test_inventory();
        inv.set_held_item(ItemStack::new(60, &Item::ARROW));
        inv.set_stack_in_hand(Hand::Left, ItemStack::new(10, &Item::ARROW));

        let mut pickup = ItemStack::new(10, &Item::ARROW);
        let inserted = inv.insert_stack_anywhere(&mut pickup);

        assert!(inserted);
        assert!(pickup.is_empty());
        assert_eq!(inv.held_item().item_count, 64);
        assert_eq!(inv.off_hand_item().item_count, 16);
    }

    #[test]
    fn pickup_offhand_full_overflows_to_main_inventory() {
        let inv = create_test_inventory();
        inv.set_stack_in_hand(Hand::Left, ItemStack::new(64, &Item::ARROW));

        let mut pickup = ItemStack::new(10, &Item::ARROW);
        let inserted = inv.insert_stack_anywhere(&mut pickup);

        assert!(inserted);
        assert!(pickup.is_empty());
        assert_eq!(inv.off_hand_item().item_count, 64);
        assert_eq!(inv.get_slot(0).item.id, Item::ARROW.id);
        assert_eq!(inv.get_slot(0).item_count, 10);
    }

    #[test]
    fn pickup_does_not_fill_empty_offhand() {
        let inv = create_test_inventory();

        let mut pickup = ItemStack::new(10, &Item::ARROW);
        let inserted = inv.insert_stack_anywhere(&mut pickup);

        assert!(inserted);
        assert!(pickup.is_empty());
        assert!(inv.off_hand_item().is_empty());
        assert_eq!(inv.get_slot(0).item.id, Item::ARROW.id);
        assert_eq!(inv.get_slot(0).item_count, 10);
    }

    /// When the main inventory is completely full and only the off-hand has
    /// partial room, `insert_stack` must still return `true` even though the
    /// second loop iteration makes no progress.
    #[test]
    fn insert_stack_returns_true_on_partial_offhand_with_full_main_inventory() {
        let inv = create_test_inventory();
        for i in 0..PlayerInventory::MAIN_SIZE {
            inv.set_slot(i, ItemStack::new(64, &Item::DIRT));
        }
        inv.set_stack_in_hand(Hand::Left, ItemStack::new(60, &Item::ARROW));

        let mut pickup = ItemStack::new(10, &Item::ARROW);
        let inserted = inv.insert_stack_anywhere(&mut pickup);

        assert!(
            inserted,
            "insert_stack must return true when some items were placed"
        );
        assert_eq!(
            pickup.item_count, 6,
            "6 arrows should remain after filling off-hand to 64"
        );
        assert_eq!(inv.off_hand_item().item_count, 64);
    }
}
