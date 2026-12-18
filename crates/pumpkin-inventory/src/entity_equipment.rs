//! Entity equipment management.
//!
//! This module handles the storage and management of entity equipment slots,
//! such as armor (head, chest, legs, feet) and off-hand items.
//!
//! Equipment is stored separately from the main inventory and is visible on
//! the entity model (armor is rendered on the player, held items are visible
//! in hands). Each slot has a mutation generation that changes on every write,
//! so a slot snapshot can be compared before committing without an ABA race.

use std::collections::HashMap;

use pumpkin_data::data_component_impl::EquipmentSlot;
use pumpkin_data::item_stack::ItemStack;

/// Equipment storage for an entity.
///
/// Stores items equipped in armor slots (head, chest, legs, feet) and
/// the off-hand slot. Equipment is separate from the main inventory
/// and affects entity appearance and stats.
///
/// See also: [`EquipmentSlot`](EquipmentSlot)
// EntityEquipment.java
#[derive(Clone, Default)]
pub struct EntityEquipment {
    equipment: HashMap<EquipmentSlot, ItemStack>,
    generations: HashMap<EquipmentSlot, u64>,
}

/// Snapshot of one equipment slot's stack and its current mutation generation.
///
/// A snapshot is meaningful only for the entity equipment storage it was taken
/// from.
#[derive(Clone)]
pub struct EquipmentSlotSnapshot {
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
}

impl EntityEquipment {
    /// Creates a new empty equipment storage.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the stored equipment entries for read-only inspection.
    #[must_use]
    pub const fn items(&self) -> &HashMap<EquipmentSlot, ItemStack> {
        &self.equipment
    }

    /// Equips an item in a slot, returning the previous item and bumping the
    /// slot's mutation generation.
    ///
    /// # Arguments
    /// - `slot` - The equipment slot
    /// - `stack` - The item to equip
    ///
    /// # Returns
    /// The previously equipped item, or an empty stack if the slot was empty.
    pub fn put(&mut self, slot: &EquipmentSlot, stack: ItemStack) -> ItemStack {
        self.bump_generation(slot);
        self.equipment
            .insert(slot.clone(), stack)
            .unwrap_or_else(|| ItemStack::EMPTY.clone())
    }

    /// Removes an item from a slot, returning the removed stack and bumping the
    /// slot's mutation generation.
    pub fn remove(&mut self, slot: &EquipmentSlot) -> ItemStack {
        self.bump_generation(slot);
        self.equipment
            .remove(slot)
            .unwrap_or_else(|| ItemStack::EMPTY.clone())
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

    /// Returns mutable access to an occupied slot, bumping its mutation
    /// generation.
    pub fn get_mut(&mut self, slot: &EquipmentSlot) -> Option<&mut ItemStack> {
        if !self.equipment.contains_key(slot) {
            return None;
        }
        self.bump_generation(slot);
        self.equipment.get_mut(slot)
    }

    /// Returns mutable access to every stored entry, conservatively bumping
    /// every occupied slot's mutation generation.
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut ItemStack> + '_ {
        let slots: Vec<_> = self.equipment.keys().cloned().collect();
        for slot in &slots {
            self.bump_generation(slot);
        }
        self.equipment.values_mut()
    }

    /// Takes and returns all stored equipment, bumping the mutation generation
    /// of every occupied slot.
    #[must_use]
    pub fn take_all(&mut self) -> HashMap<EquipmentSlot, ItemStack> {
        let taken = std::mem::take(&mut self.equipment);
        for slot in taken.keys() {
            self.bump_generation(slot);
        }
        taken
    }

    /// Checks if all equipment slots are empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.equipment.values().all(ItemStack::is_empty)
    }

    /// Clears all equipped items, bumping every occupied slot's mutation
    /// generation.
    pub fn clear(&mut self) {
        let slots: Vec<_> = self.equipment.keys().cloned().collect();
        for slot in &slots {
            self.bump_generation(slot);
        }
        self.equipment.clear();
    }

    /// Returns the current mutation generation for an equipment slot.
    #[must_use]
    pub fn generation(&self, slot: &EquipmentSlot) -> u64 {
        self.generations.get(slot).copied().unwrap_or(0)
    }

    /// Captures an equipment slot's stack and current mutation generation.
    #[must_use]
    pub fn snapshot_slot(&self, slot: &EquipmentSlot) -> EquipmentSlotSnapshot {
        EquipmentSlotSnapshot {
            slot: slot.clone(),
            stack: self.get(slot),
            generation: self.generation(slot),
        }
    }

    pub(crate) fn replace_if_generation(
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

    /// Replaces a slot only while its generation still matches the snapshot.
    ///
    /// A failed comparison writes nothing and leaves the generation unchanged;
    /// a successful commit bumps the slot's generation once.
    #[must_use]
    pub fn commit_slot_if_unchanged(
        &mut self,
        snapshot: &EquipmentSlotSnapshot,
        replacement: ItemStack,
    ) -> bool {
        self.replace_if_generation(&snapshot.slot, snapshot.generation, replacement)
    }

    fn bump_generation(&mut self, slot: &EquipmentSlot) {
        let generation = self.generations.entry(slot.clone()).or_insert(0);
        *generation = generation.wrapping_add(1);
    }

    // TODO: tick - Equipment updates, durability damage, etc.
}
