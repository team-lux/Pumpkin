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
//!
//! Armor trim policy is opt-in and explicit. Installing a policy can rewrite
//! equipped armor in place and bump only those slots' generations, so stack
//! and slot clones read before installation are stale and callers must resync
//! affected consumers. Direct writes through [`EntityEquipmentGuard::put`],
//! [`EntityEquipmentGuard::remove`], and snapshot commits apply the installed
//! policy; trim clone helpers return new clones and never mutate storage or
//! generations themselves.

use std::collections::HashMap;
use std::ops::Deref;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LockResult, Mutex, MutexGuard, PoisonError, TryLockError, TryLockResult};

use pumpkin_data::data_component_impl::{EquipmentSlot, EquippableImpl, MobVisibilityImpl};
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::tag::{self, Taggable};
use pumpkin_data::trim_material::TrimMaterial;
use pumpkin_data::trim_pattern::TrimPattern;

use crate::storage_identity::{StorageIdentity, next_generation};

/// Active count of equipped stacks with `mob_visibility > 1.0`.
static HIGH_MOB_VISIBILITY_COUNT: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn is_high_mob_visibility(stack: &ItemStack) -> bool {
    !stack.is_empty()
        && stack
            .get_data_component::<MobVisibilityImpl>()
            .is_some_and(|vis| vis.visibility > 1.0)
}

/// Returns `true` if any entity currently has an item equipped that increases mob visibility above `1.0`.
#[must_use]
pub fn has_high_mob_visibility_equipped() -> bool {
    HIGH_MOB_VISIBILITY_COUNT.load(Ordering::Acquire) > 0
}

fn count_high_mob_visibility<'a>(stacks: impl Iterator<Item = &'a ItemStack>) -> usize {
    stacks.filter(|stack| is_high_mob_visibility(stack)).count()
}

/// One humanoid armor slot's trim choice.
///
/// `NoTrim` is an explicit choice that clears the trim when a policy is
/// active; disabled policy is represented by the absence of an
/// [`ArmorTrimPolicy`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ArmorTrimChoice {
    /// No Trim: clears `minecraft:trim` when normalized.
    #[default]
    NoTrim,
    /// Selected trim material and pattern.
    Trim {
        material: TrimMaterial,
        pattern: TrimPattern,
    },
}

/// Per-slot armor trim choices for the four humanoid armor slots.
///
/// Policies are opt-in: equipment starts with no policy and trim is only
/// applied after [`EntityEquipmentGuard::install_armor_trim_policy`] is called.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ArmorTrimPolicy {
    pub head: ArmorTrimChoice,
    pub chest: ArmorTrimChoice,
    pub legs: ArmorTrimChoice,
    pub feet: ArmorTrimChoice,
}

fn is_humanoid_armor_slot(slot: &EquipmentSlot) -> bool {
    slot == &EquipmentSlot::HEAD
        || slot == &EquipmentSlot::CHEST
        || slot == &EquipmentSlot::LEGS
        || slot == &EquipmentSlot::FEET
}

impl ArmorTrimPolicy {
    /// Returns the choice for an exact humanoid armor slot.
    ///
    /// Other equipment slots, including the main hand, off hand, body and
    /// saddle, return `None` and are never touched by trim policy.
    #[must_use]
    pub fn selection(&self, slot: &EquipmentSlot) -> Option<ArmorTrimChoice> {
        if !is_humanoid_armor_slot(slot) {
            return None;
        }
        if slot == &EquipmentSlot::HEAD {
            Some(self.head)
        } else if slot == &EquipmentSlot::CHEST {
            Some(self.chest)
        } else if slot == &EquipmentSlot::LEGS {
            Some(self.legs)
        } else {
            Some(self.feet)
        }
    }
}

fn is_trimmable_armor(stack: &ItemStack) -> bool {
    !stack.is_empty() && stack.item.has_tag(&tag::Item::MINECRAFT_TRIMMABLE_ARMOR)
}

fn matches_armor_slot(stack: &ItemStack, slot: &EquipmentSlot) -> bool {
    is_trimmable_armor(stack)
        && stack
            .get_data_component::<EquippableImpl>()
            .is_some_and(|equippable| equippable.slot == slot)
}

fn apply_trim_choice(stack: &mut ItemStack, choice: ArmorTrimChoice) {
    match choice {
        ArmorTrimChoice::NoTrim => stack.clear_trim(),
        ArmorTrimChoice::Trim { material, pattern } => stack.set_trim(material, pattern),
    }
}

fn normalize_incoming_trim(
    policy: &ArmorTrimPolicy,
    slot: &EquipmentSlot,
    stack: &ItemStack,
) -> ItemStack {
    let Some(choice) = policy.selection(slot) else {
        return stack.clone();
    };
    if !matches_armor_slot(stack, slot) {
        return stack.clone();
    }
    let mut normalized = stack.clone();
    apply_trim_choice(&mut normalized, choice);
    normalized
}

fn clean_outgoing_trim(
    policy: &ArmorTrimPolicy,
    slot: &EquipmentSlot,
    stack: &ItemStack,
) -> ItemStack {
    if policy.selection(slot).is_none() || !is_trimmable_armor(stack) {
        return stack.clone();
    }
    let mut cleaned = stack.clone();
    cleaned.clear_trim();
    cleaned
}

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
    /// match the snapshot. An installed trim policy normalizes an eligible
    /// trimmable armor replacement before writing.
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
    pub(crate) fn matches_snapshot(&self, snapshot: &EquipmentSlotSnapshot) -> bool {
        snapshot.storage_identity == self.identity
            && self.state.generation(snapshot.slot()) == snapshot.generation()
            && self.state.get(snapshot.slot()).are_equal(snapshot.stack())
    }

    fn trim_policy_for_slot(&self, slot: &EquipmentSlot) -> Option<ArmorTrimPolicy> {
        self.state
            .armor_trim_policy()
            .copied()
            .filter(|policy| policy.selection(slot).is_some())
    }

    /// Equips an item in a slot, returning the previous item and bumping the
    /// slot's mutation generation.
    ///
    /// Under an installed trim policy, trimmable armor written to a humanoid
    /// armor slot is normalized for that slot, and the returned previous stack
    /// has its trim cleared for the outgoing path. Other slots and disabled
    /// policies pass both stacks through unchanged.
    pub fn put(&mut self, slot: &EquipmentSlot, stack: ItemStack) -> ItemStack {
        let Some(policy) = self.trim_policy_for_slot(slot) else {
            return self.state.put(slot, stack);
        };
        let normalized = normalize_incoming_trim(&policy, slot, &stack);
        let previous = self.state.put(slot, normalized);
        clean_outgoing_trim(&policy, slot, &previous)
    }

    /// Removes an item from a slot, returning the removed stack and bumping the
    /// slot's mutation generation. Under an installed trim policy, returned
    /// trimmable armor in a humanoid armor slot has its trim cleared.
    pub fn remove(&mut self, slot: &EquipmentSlot) -> ItemStack {
        let Some(policy) = self.trim_policy_for_slot(slot) else {
            return self.state.remove(slot);
        };
        let removed = self.state.remove(slot);
        clean_outgoing_trim(&policy, slot, &removed)
    }

    /// Returns mutable access to an occupied slot, bumping its mutation
    /// generation. Under an installed trim policy, stored humanoid armor is
    /// normalized before access; mutations through the returned reference are
    /// written as-is.
    pub fn get_mut(&mut self, slot: &EquipmentSlot) -> Option<&mut ItemStack> {
        let policy = self.trim_policy_for_slot(slot);
        let stack = self.state.get_mut(slot)?;
        if let Some(policy) = policy {
            let normalized = normalize_incoming_trim(&policy, slot, stack);
            if !stack.are_equal(&normalized) {
                *stack = normalized;
            }
        }
        Some(stack)
    }

    /// Returns mutable access to every stored entry, conservatively bumping
    /// every occupied slot's mutation generation. Mutations through this
    /// iterator are not re-normalized against an installed trim policy.
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut ItemStack> + '_ {
        self.state.values_mut()
    }

    /// Takes and returns all stored equipment, bumping the mutation generation
    /// of every occupied slot. Under an installed trim policy, returned
    /// trimmable armor in humanoid armor slots has its trim cleared.
    #[must_use]
    pub fn take_all(&mut self) -> HashMap<EquipmentSlot, ItemStack> {
        let policy = self.state.armor_trim_policy().copied();
        let mut taken = self.state.take_all();
        if let Some(policy) = policy {
            for (slot, stack) in &mut taken {
                *stack = clean_outgoing_trim(&policy, slot, stack);
            }
        }
        taken
    }

    /// Clears all equipped items, bumping every occupied slot's mutation
    /// generation.
    pub fn clear(&mut self) {
        self.state.clear();
    }

    /// Installs the per-slot choices and normalizes stored trimmable armor in
    /// the four humanoid armor slots under the equipment lock.
    ///
    /// Each rewritten stack preserves every component other than
    /// `minecraft:trim`. A policy change invalidates all armor slot snapshots.
    /// Unchanged slots, empty stacks, non-trimmable items and non-armor slots
    /// are left untouched. Stack or slot clones read before this call are
    /// stale; callers must handle those pre-read clones and explicitly resync
    /// affected consumers after installing.
    pub fn install_armor_trim_policy(&mut self, policy: ArmorTrimPolicy) {
        self.state.install_armor_trim_policy(policy);
    }

    /// Clears equipped policy trims and invalidates armor slot snapshots.
    /// The caller must synchronize affected clients after releasing the lock.
    pub fn disable_armor_trim_policy(&mut self) {
        if let Some(policy) = self.state.trim_policy {
            for slot in [
                &EquipmentSlot::HEAD,
                &EquipmentSlot::CHEST,
                &EquipmentSlot::LEGS,
                &EquipmentSlot::FEET,
            ] {
                let current = self.state.get(slot);
                let cleaned = clean_outgoing_trim(&policy, slot, &current);
                if !current.are_equal(&cleaned) {
                    self.state.put(slot, cleaned);
                } else {
                    self.state.bump_generation(slot);
                }
            }
            self.state.trim_policy = None;
        }
    }

    /// Returns a normalized clone of an incoming stack for the installed trim
    /// policy, without mutating storage or bumping generations.
    ///
    /// Applies the slot's selected trim, or clears it for
    /// [`ArmorTrimChoice::NoTrim`], only when a policy is installed, `slot` is
    /// one of the four humanoid armor slots, and `stack` is non-empty
    /// trimmable armor. Other components are preserved. The caller must write
    /// the returned clone explicitly and resync affected consumers. This
    /// helper is a side-effect-free preview; [`Self::put`], snapshot commits,
    /// and transitions apply the same normalization when writing.
    #[must_use]
    pub fn normalize_incoming_trim_clone(
        &self,
        slot: &EquipmentSlot,
        stack: &ItemStack,
    ) -> ItemStack {
        self.state.armor_trim_policy().map_or_else(
            || stack.clone(),
            |policy| normalize_incoming_trim(policy, slot, stack),
        )
    }

    /// Returns an outgoing clone with its trim cleared under the installed
    /// policy, without mutating storage or bumping generations.
    ///
    /// Clears `minecraft:trim` only when a policy is installed, `slot` is one
    /// of the four humanoid armor slots, and `stack` is non-empty trimmable
    /// armor. Cleanup also covers equipment whose slot component changed
    /// while worn. Other components are preserved. Outgoing cleanup is also
    /// applied by [`Self::put`] to its returned previous stack, by
    /// [`Self::remove`], [`Self::take_all`], and by transitions; this helper
    /// remains for non-mutating pre-read clones. The caller must discard or
    /// resync any pre-read clones and explicitly return this clone from
    /// removal/drop paths.
    #[must_use]
    pub fn clean_outgoing_trim_clone(&self, slot: &EquipmentSlot, stack: &ItemStack) -> ItemStack {
        self.state.armor_trim_policy().map_or_else(
            || stack.clone(),
            |policy| clean_outgoing_trim(policy, slot, stack),
        )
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
    /// Under an installed trim policy, a trimmable armor replacement for a
    /// humanoid armor slot is normalized before writing. A failed comparison
    /// writes nothing and leaves the generation unchanged; a successful
    /// commit bumps the slot's generation once.
    #[must_use]
    pub fn commit_slot_if_unchanged(
        &mut self,
        snapshot: &EquipmentSlotSnapshot,
        replacement: ItemStack,
    ) -> bool {
        let replacement = match self.trim_policy_for_slot(&snapshot.slot) {
            Some(policy) => normalize_incoming_trim(&policy, &snapshot.slot, &replacement),
            None => replacement,
        };
        self.commit_slot_if_unchanged_raw(snapshot, replacement)
    }

    fn commit_slot_if_unchanged_raw(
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

    /// Transitions one humanoid armor slot from a validated snapshot under the
    /// currently installed trim policy.
    ///
    /// Returns `None` without writing or bumping a generation when `snapshot`
    /// is stale or its slot is not one of the four humanoid armor slots. On
    /// success, the incoming stack is normalized for the slot using the policy
    /// in effect under this lock, stored in the slot with one generation bump,
    /// and returned as the actual stored stack. The outgoing stack is read
    /// from storage under the same lock before the write and returned with
    /// policy trim cleaned for the outgoing path. With no policy installed,
    /// both stacks pass through unchanged. The caller must resync affected
    /// consumers after releasing the lock.
    #[must_use]
    pub fn transition_armor_slot_if_unchanged(
        &mut self,
        snapshot: &EquipmentSlotSnapshot,
        incoming: &ItemStack,
    ) -> Option<ArmorSlotTransition> {
        if !is_humanoid_armor_slot(snapshot.slot()) {
            return None;
        }
        let policy = self.state.armor_trim_policy().copied();
        let outgoing = self.state.get(snapshot.slot());
        let cleaned_outgoing = match policy {
            Some(policy) => clean_outgoing_trim(&policy, snapshot.slot(), &outgoing),
            None => outgoing,
        };
        let stored = match policy {
            Some(policy) => normalize_incoming_trim(&policy, snapshot.slot(), incoming),
            None => incoming.clone(),
        };
        if !self.commit_slot_if_unchanged_raw(snapshot, stored.clone()) {
            return None;
        }
        Some(ArmorSlotTransition {
            stored,
            outgoing: cleaned_outgoing,
        })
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

/// Result of a snapshot-validated single-slot armor transition.
pub struct ArmorSlotTransition {
    /// Stack actually written to the slot, normalized under the policy in
    /// effect at commit time.
    pub stored: ItemStack,
    /// Previously stored stack, read under the same lock and cleaned for the
    /// outgoing path under the policy in effect at commit time.
    pub outgoing: ItemStack,
}

/// Equipment slot contents and per-slot mutation generations.
///
/// Clones are independent value copies; storage identity belongs to the
/// surrounding [`EntityEquipment`] instance.
#[derive(Default)]
pub struct EquipmentData {
    equipment: HashMap<EquipmentSlot, ItemStack>,
    generations: HashMap<EquipmentSlot, u64>,
    trim_policy: Option<ArmorTrimPolicy>,
}

impl Clone for EquipmentData {
    fn clone(&self) -> Self {
        let high = count_high_mob_visibility(self.equipment.values());
        if high > 0 {
            HIGH_MOB_VISIBILITY_COUNT.fetch_add(high, Ordering::Release);
        }
        Self {
            equipment: self.equipment.clone(),
            generations: self.generations.clone(),
            trim_policy: self.trim_policy,
        }
    }
}

impl Drop for EquipmentData {
    fn drop(&mut self) {
        let high = count_high_mob_visibility(self.equipment.values());
        if high > 0 {
            HIGH_MOB_VISIBILITY_COUNT.fetch_sub(high, Ordering::AcqRel);
        }
    }
}

impl EquipmentData {
    /// Returns the installed armor trim policy, or `None` when disabled.
    #[must_use]
    pub const fn armor_trim_policy(&self) -> Option<&ArmorTrimPolicy> {
        self.trim_policy.as_ref()
    }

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
        let new_high = is_high_mob_visibility(&stack);
        if new_high {
            HIGH_MOB_VISIBILITY_COUNT.fetch_add(1, Ordering::Release);
        }
        let previous = self
            .equipment
            .insert(slot.clone(), stack)
            .unwrap_or_else(|| ItemStack::EMPTY.clone());
        if is_high_mob_visibility(&previous) {
            HIGH_MOB_VISIBILITY_COUNT.fetch_sub(1, Ordering::AcqRel);
        }
        previous
    }

    fn remove(&mut self, slot: &EquipmentSlot) -> ItemStack {
        self.bump_generation(slot);
        let removed = self
            .equipment
            .remove(slot)
            .unwrap_or_else(|| ItemStack::EMPTY.clone());
        if is_high_mob_visibility(&removed) {
            HIGH_MOB_VISIBILITY_COUNT.fetch_sub(1, Ordering::AcqRel);
        }
        removed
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
        let high = count_high_mob_visibility(taken.values());
        if high > 0 {
            HIGH_MOB_VISIBILITY_COUNT.fetch_sub(high, Ordering::AcqRel);
        }
        taken
    }

    fn clear(&mut self) {
        let slots: Vec<_> = self.equipment.keys().cloned().collect();
        for slot in &slots {
            self.bump_generation(slot);
        }
        let high = count_high_mob_visibility(self.equipment.values());
        if high > 0 {
            HIGH_MOB_VISIBILITY_COUNT.fetch_sub(high, Ordering::AcqRel);
        }
        self.equipment.clear();
    }

    fn install_armor_trim_policy(&mut self, policy: ArmorTrimPolicy) {
        let changed = self.trim_policy != Some(policy);
        self.trim_policy = Some(policy);
        for (slot, choice) in [
            (&EquipmentSlot::HEAD, policy.head),
            (&EquipmentSlot::CHEST, policy.chest),
            (&EquipmentSlot::LEGS, policy.legs),
            (&EquipmentSlot::FEET, policy.feet),
        ] {
            let normalized = self.equipment.get(slot).and_then(|current| {
                if !matches_armor_slot(current, slot) {
                    return None;
                }
                let mut normalized = current.clone();
                apply_trim_choice(&mut normalized, choice);
                (!current.are_equal(&normalized)).then_some(normalized)
            });
            if let Some(normalized) = normalized {
                self.put(slot, normalized);
            } else if changed {
                self.bump_generation(slot);
            }
        }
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
