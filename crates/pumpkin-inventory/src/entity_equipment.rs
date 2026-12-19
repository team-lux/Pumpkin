//! Entity equipment management.
//!
//! This module handles the storage and management of entity equipment slots,
//! such as armor (head, chest, legs, feet) and off-hand items.
//!
//! Equipment is stored separately from the main inventory and is visible on
//! the entity model (armor is rendered on the player, held items are visible
//! in hands). Each storage instance has a process-unique identity, and each
//! slot has a mutation generation that changes on every write, so a slot
//! snapshot can be validated against the original storage before committing
//! without an ABA race.

use std::collections::HashMap;
use std::ops::Deref;
use std::sync::{LockResult, Mutex, MutexGuard, PoisonError, TryLockError, TryLockResult};

use pumpkin_data::data_component_impl::EquipmentSlot;
use pumpkin_data::item_stack::ItemStack;

use crate::storage_identity::{StorageIdentity, next_generation};

/// Tracked shared equipment storage for an entity.
///
/// Clones and defaults create a new storage identity; sharing the same storage
/// requires sharing the `Arc` that owns this value. The inner equipment state
/// is only reachable through [`EntityEquipmentGuard`], which exposes tracked
/// mutations and never exposes mutable access to the whole state.
pub struct EntityEquipment {
    identity: StorageIdentity,
    state: Mutex<EquipmentData>,
}

impl EntityEquipment {
    /// Creates a new empty equipment storage with a fresh identity.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Locks the equipment state.
    pub fn lock(&self) -> LockResult<EntityEquipmentGuard<'_>> {
        match self.state.lock() {
            Ok(state) => Ok(self.guard(state)),
            Err(error) => Err(PoisonError::new(self.guard(error.into_inner()))),
        }
    }

    /// Tries to lock the equipment state without blocking.
    pub fn try_lock(&self) -> TryLockResult<EntityEquipmentGuard<'_>> {
        match self.state.try_lock() {
            Ok(state) => Ok(self.guard(state)),
            Err(TryLockError::Poisoned(error)) => Err(TryLockError::Poisoned(PoisonError::new(
                self.guard(error.into_inner()),
            ))),
            Err(TryLockError::WouldBlock) => Err(TryLockError::WouldBlock),
        }
    }

    /// Locks the equipment state, taking the guard out of a poison error.
    #[must_use]
    pub fn lock_ignore_poison(&self) -> EntityEquipmentGuard<'_> {
        self.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Captures an equipment slot's stack and current mutation generation.
    #[must_use]
    pub fn snapshot_slot(&self, slot: &EquipmentSlot) -> EquipmentSlotSnapshot {
        self.lock_ignore_poison().snapshot_slot(slot)
    }

    /// Replaces a slot only while its storage identity and generation still
    /// match the snapshot.
    #[must_use]
    pub fn commit_slot_if_unchanged(
        &self,
        snapshot: &EquipmentSlotSnapshot,
        replacement: ItemStack,
    ) -> bool {
        self.lock_ignore_poison()
            .commit_slot_if_unchanged(snapshot, replacement)
    }

    const fn guard<'a>(&'a self, state: MutexGuard<'a, EquipmentData>) -> EntityEquipmentGuard<'a> {
        EntityEquipmentGuard {
            state,
            identity: self.identity,
        }
    }
}

impl Default for EntityEquipment {
    fn default() -> Self {
        Self {
            identity: StorageIdentity::next(),
            state: Mutex::new(EquipmentData::default()),
        }
    }
}

impl Clone for EntityEquipment {
    fn clone(&self) -> Self {
        let state = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Self {
            identity: StorageIdentity::next(),
            state: Mutex::new(state),
        }
    }
}

/// Guard for one locked [`EntityEquipment`] storage.
///
/// Cloning this guard is not possible; reads dereference to [`EquipmentData`],
/// and all mutations go through tracked methods that bump the affected slot.
pub struct EntityEquipmentGuard<'a> {
    state: MutexGuard<'a, EquipmentData>,
    identity: StorageIdentity,
}

impl Deref for EntityEquipmentGuard<'_> {
    type Target = EquipmentData;

    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl EntityEquipmentGuard<'_> {
    /// Equips an item in a slot, returning the previous item and bumping the
    /// slot's mutation generation.
    pub fn put(&mut self, slot: &EquipmentSlot, stack: ItemStack) -> ItemStack {
        self.state.put(slot, stack)
    }

    /// Removes an item from a slot, returning the removed stack and bumping the
    /// slot's mutation generation.
    pub fn remove(&mut self, slot: &EquipmentSlot) -> ItemStack {
        self.state.remove(slot)
    }

    /// Returns mutable access to an occupied slot, bumping its mutation
    /// generation.
    pub fn get_mut(&mut self, slot: &EquipmentSlot) -> Option<&mut ItemStack> {
        self.state.get_mut(slot)
    }

    /// Returns mutable access to every stored entry, conservatively bumping
    /// every occupied slot's mutation generation.
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut ItemStack> + '_ {
        self.state.values_mut()
    }

    /// Takes and returns all stored equipment, bumping the mutation generation
    /// of every occupied slot.
    #[must_use]
    pub fn take_all(&mut self) -> HashMap<EquipmentSlot, ItemStack> {
        self.state.take_all()
    }

    /// Clears all equipped items, bumping every occupied slot's mutation
    /// generation.
    pub fn clear(&mut self) {
        self.state.clear();
    }

    /// Captures an equipment slot's stack and current mutation generation.
    #[must_use]
    pub fn snapshot_slot(&self, slot: &EquipmentSlot) -> EquipmentSlotSnapshot {
        EquipmentSlotSnapshot {
            storage_identity: self.identity,
            slot: slot.clone(),
            stack: self.state.get(slot),
            generation: self.state.generation(slot),
        }
    }

    /// Replaces a slot only while its storage identity and generation still
    /// match the snapshot.
    ///
    /// A failed comparison writes nothing and leaves the generation unchanged;
    /// a successful commit bumps the slot's generation once.
    #[must_use]
    pub fn commit_slot_if_unchanged(
        &mut self,
        snapshot: &EquipmentSlotSnapshot,
        replacement: ItemStack,
    ) -> bool {
        if snapshot.storage_identity != self.identity {
            return false;
        }
        self.state
            .replace_if_generation(&snapshot.slot, snapshot.generation, replacement)
    }

    pub(crate) const fn storage_identity(&self) -> StorageIdentity {
        self.identity
    }

    #[must_use]
    pub(crate) fn generation(&self, slot: &EquipmentSlot) -> u64 {
        self.state.generation(slot)
    }

    pub(crate) fn replace_if_generation(
        &mut self,
        slot: &EquipmentSlot,
        generation: u64,
        replacement: ItemStack,
    ) -> bool {
        self.state
            .replace_if_generation(slot, generation, replacement)
    }
}

/// Snapshot of one equipment slot's stack, storage identity, and mutation
/// generation.
///
/// A snapshot is meaningful only for the entity equipment storage it was taken
/// from.
#[derive(Clone)]
pub struct EquipmentSlotSnapshot {
    storage_identity: StorageIdentity,
    slot: EquipmentSlot,
    stack: ItemStack,
    generation: u64,
}

impl EquipmentSlotSnapshot {
    /// Returns the exact equipment slot this snapshot was taken from.
    #[must_use]
    pub const fn slot(&self) -> &EquipmentSlot {
        &self.slot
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

    pub(crate) const fn storage_identity(&self) -> StorageIdentity {
        self.storage_identity
    }
}

/// Equipment slot contents and per-slot mutation generations.
///
/// Clones are independent value copies; storage identity belongs to the
/// surrounding [`EntityEquipment`] instance.
#[derive(Clone, Default)]
pub struct EquipmentData {
    equipment: HashMap<EquipmentSlot, ItemStack>,
    generations: HashMap<EquipmentSlot, u64>,
}

impl EquipmentData {
    /// Returns the stored equipment entries for read-only inspection.
    #[must_use]
    pub const fn items(&self) -> &HashMap<EquipmentSlot, ItemStack> {
        &self.equipment
    }

    /// Gets the item in a slot.
    ///
    /// # Returns
    /// The equipped item, or an empty stack if nothing is equipped.
    #[must_use]
    pub fn get(&self, slot: &EquipmentSlot) -> ItemStack {
        self.equipment
            .get(slot)
            .cloned()
            .unwrap_or_else(|| ItemStack::EMPTY.clone())
    }

    /// Checks if all equipment slots are empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.equipment.values().all(ItemStack::is_empty)
    }

    /// Returns the current mutation generation for an equipment slot.
    #[must_use]
    pub fn generation(&self, slot: &EquipmentSlot) -> u64 {
        self.generations.get(slot).copied().unwrap_or(0)
    }

    fn put(&mut self, slot: &EquipmentSlot, stack: ItemStack) -> ItemStack {
        self.bump_generation(slot);
        self.equipment
            .insert(slot.clone(), stack)
            .unwrap_or_else(|| ItemStack::EMPTY.clone())
    }

    fn remove(&mut self, slot: &EquipmentSlot) -> ItemStack {
        self.bump_generation(slot);
        self.equipment
            .remove(slot)
            .unwrap_or_else(|| ItemStack::EMPTY.clone())
    }

    fn get_mut(&mut self, slot: &EquipmentSlot) -> Option<&mut ItemStack> {
        if !self.equipment.contains_key(slot) {
            return None;
        }
        self.bump_generation(slot);
        self.equipment.get_mut(slot)
    }

    fn values_mut(&mut self) -> impl Iterator<Item = &mut ItemStack> + '_ {
        let slots: Vec<_> = self.equipment.keys().cloned().collect();
        for slot in &slots {
            self.bump_generation(slot);
        }
        self.equipment.values_mut()
    }

    fn take_all(&mut self) -> HashMap<EquipmentSlot, ItemStack> {
        let taken = std::mem::take(&mut self.equipment);
        for slot in taken.keys() {
            self.bump_generation(slot);
        }
        taken
    }

    fn clear(&mut self) {
        let slots: Vec<_> = self.equipment.keys().cloned().collect();
        for slot in &slots {
            self.bump_generation(slot);
        }
        self.equipment.clear();
    }

    fn replace_if_generation(
        &mut self,
        slot: &EquipmentSlot,
        generation: u64,
        replacement: ItemStack,
    ) -> bool {
        if self.generation(slot) != generation {
            return false;
        }
        self.put(slot, replacement);
        true
    }

    fn bump_generation(&mut self, slot: &EquipmentSlot) {
        let generation = self.generations.entry(slot.clone()).or_insert(0);
        *generation = next_generation(*generation);
    }

    // TODO: tick - Equipment updates, durability damage, etc.
}
