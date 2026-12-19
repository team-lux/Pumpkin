//! Runtime-only plugin registrations of declarative remove-on-interaction rules.
//!
//! Rules are additive data entries indexed by a canonical vanilla item key,
//! an optional named vanilla base potion, and a dimension scope. Existing rule
//! constructors default to the Overworld scope; an explicit scope may instead
//! cover all dimensions. Each registration is owned by the plugin store that
//! created it through a [`RemoveOnInteractionRuleOwnerId`]. A
//! [`RemoveOnInteractionRuleLease`] removes only its own registration on drop;
//! because plugin store teardown drops retained host resources, it also removes
//! every rule that store left behind. Nothing here is persisted.
//!
//! A rule without a base potion matches any stack with the exact item key; a rule
//! naming a vanilla base potion matches only a stack whose effective named
//! vanilla base potion is that potion. Custom-effect contents without a named
//! potion id do not match a named rule. If a named-potion rule that applies in
//! the checked dimension could apply to a stack whose `PotionContents` stored
//! type is uninspectable, the lookup is [`RemoveOnInteractionMatch::Uninspectable`].
//! Destructive helpers preserve the stack instead of guessing, and covered
//! routes treat the result as no matching removal so the interaction proceeds.
//! Empty stacks never match.
//!
//! The Java current-dimension helpers and the covered packet routes evaluate
//! each rule's dimension scope in the Java player's current
//! world dimension; rules constructed without an explicit scope remain
//! Overworld-only, and Bedrock and simulated players never match. The preexisting
//! [`java_overworld_remove_on_interaction_match`],
//! [`java_overworld_remove_on_interaction_stack_in_slot`],
//! [`java_overworld_remove_on_interaction_stack_in_slot_from_snapshot`], and
//! [`remove_on_interaction_match_in`] helpers remain Java Overworld scoped and
//! match only rules whose dimension scope includes the Overworld; the read guard
//! and the current-dimension helpers evaluate explicit rule dimension scopes
//! rather than only the Overworld.
//!
//! The removal helpers are scoped to Java players and take the exact supplied
//! inventory slot index; they never resolve `selected_slot`, so a concurrent
//! selected-slot change cannot redirect the removal to another slot. They
//! inspect and remove the slot atomically under the appropriate inventory lock.
//! A matched slot is replaced with an empty stack, discarding all stack data
//! including bundle contents; no other slot is touched. The snapshot helpers
//! also cancel an active hand use only when that use is owned by the exact
//! removed snapshot state (same storage slot, storage identity, mutation
//! generation, and stack), leaving unrelated or newer active uses untouched.
//! Snapshot helpers require a pure, side-effect-free predicate. They evaluate
//! it once on the snapshot's captured stack before taking the registry,
//! active-use, or inventory locks and before snapshot validity is checked; it
//! can run even for a stale or foreign snapshot, including one from another
//! inventory or storage instance, and the operation may still report
//! [`SnapshotSlotRemoval::Conflict`] or [`SnapshotSlotRemoval::NotMatched`]
//! without removing anything. The registered-rule match and validated CAS then
//! run under lock on that same snapshot; a slot change before that point is a
//! conflict. The helpers run no guest callback and perform no client
//! synchronization under a registry, active-use, or inventory lock.
//! Registration itself does not remove, scan, mutate, or cancel anything.
//!
//! In this increment Java packet routes consult the registry in the player's
//! current dimension: the writable-book edit/sign route, the use-item packet
//! route (right-click air/item use), the use-item-on packet route (right-click
//! block use with the packet hand), the interact packet route (Interact and
//! InteractAt with the packet hand, Attack with the selected main hand), the
//! attack packet route (selected main hand), the started-digging and
//! finished-digging actions (selected main hand), and the spear-jab action
//! (selected main hand). The
//! writable-book route validates the packet's exact source slot (hotbar or
//! off-hand), snapshots that slot, and atomically removes only that validated
//! snapshot's writable-book stack when a rule matches. Removal runs before
//! firing the edit event, synchronizes only that exact slot after the registry
//! and inventory locks are released, and cancels the edit; it never scans the
//! inventory and no host-side item list is involved. When no rule matches, the
//! edit/sign event and replacement proceed as before, and the replacement is
//! committed only while the pre-event slot snapshot's storage identity,
//! mutation generation, and stack remain unchanged under the slot lock, so a
//! plugin callback's inventory change is never overwritten and an ABA change
//! cannot be committed over.
//!
//! The use-item packet route resolves the exact entry hand slot once (selected
//! hotbar slot for the main hand or fixed off-hand slot), snapshots that slot,
//! and atomically removes only that validated snapshot's whole stack when a rule
//! matches in the player's current dimension. Removal runs before the existing
//! banned-potion and deny guards, consume/interact callbacks, statistics,
//! active-hand preparation, and item effects; it synchronizes only that exact
//! slot after the registry, active-use, and inventory locks are released and
//! stops the interaction. A changed slot is a conflict that removes nothing,
//! stops the interaction, and resynchronizes the exact slot instead of deleting a
//! replacement or consuming a stale source; a later selected-slot change cannot
//! redirect removal or synchronization to another slot. A matched stack is
//! replaced with an empty stack, discarding all stack data including bundle
//! contents, and any active hand use owned by that exact removed snapshot state
//! is cancelled atomically with the removal. A named-potion candidate whose
//! stack contents cannot be inspected is treated as no matching removal: the
//! stack is preserved rather than guessed at or deleted, and the interaction
//! proceeds through the existing guards, callbacks, statistics, preparation,
//! and effects as if no rule matched. When no rule matches, those existing
//! steps proceed as before. Every covered route verifies its snapshot's
//! storage identity, equipment mapping, mutation generation, and stack contents
//! under the same slot lock as the rule match and removal, runs no guest
//! callback and performs no client synchronization under those locks, and never
//! scans the inventory or uses a host-side item list.
//!
//! The use-item-on route validates target reach, face, and the packet hand
//! before removing and stops before spectator menu handling, events,
//! statistics, item use, and block placement or use; on removal or conflict it
//! resynchronizes the exact slot and the clicked and adjacent blocks. The
//! interact route validates the target and reach, resolves the packet hand, and
//! removes before spectator camera handling, entity interact events, item use
//! on the entity, and attacks. The attack route validates the target, reach,
//! and invalid-target rules and removes before entity interact events and the
//! attack. The started-digging and finished-digging routes validate reach and
//! remove before callbacks, statistics, and block breaking; finished digging
//! also validates its block, break speed, and mining rules, and the current
//! target outside creative, before removing, so creative finished-digging
//! cannot break while holding a matched stack. On removal or conflict both
//! resynchronize the exact slot and clicked block, acknowledge the sequence,
//! and clear active normal and delayed mining while stopping their break
//! animations and resynchronizing their stopped target blocks, so a cancelled
//! start cannot later complete. A one-shot cancelled-position marker also
//! rejects the next matching creative finish for the cancelled world position
//! without changing ordinary creative digging. The spear-jab route removes
//! before the jab effect and its swing.
//! These guards add no game-mode gate, so creative and spectator paths that
//! reach the interaction are covered; existing spectator menu and camera paths
//! are guarded before they run, while handlers that already return early for
//! spectators before validation (the attack packet and spear-jab action) retain
//! that no-op behavior. Cancelling does not swing the hand, open a screen, or
//! transfer items. Arm-swing animation packets, inventory and container clicks
//! or transfers, creative slot changes, dropping, pickup, crafting, sign
//! editing, bundle selection, and mid-active-use ticks, completion, and release
//! are not covered by these route hooks.
//!
//! Mid-use behavior is otherwise unchanged: a matched stack installed by a
//! consume or interact callback during the same use-item handling is not removed
//! mid-packet, and stored active-item clones or ticks are not canceled globally.
//!
//! Active-use coverage in this increment: Java player uses started from exact
//! hand snapshots (consume/shield/kinetic item-use preparation and bow, bundle,
//! shield, goat horn, spyglass, and spear item starts) validate the selected
//! hand and exact slot snapshot under the active-use lock, holding selection
//! and slot locks through activation. Item dispatch passes the original packet
//! snapshot to those starts and verifies captured item identity, failing and
//! resyncing the captured slot when rejected. Selecting another hotbar slot
//! invalidates bound tick, completion, and release validation, including
//! away-and-back selection history via a selection generation captured
//! atomically with the initial right-hand snapshot; offhand active uses ignore
//! hotbar selection generation while still validating the offhand snapshot.
//! Source-less Bedrock/mob starts and releases keep the legacy path.
//! Completion holds the selection lock through its exact source commit.
//! Source-bound bow release validates its exact source slot for damage, but
//! its projectile spawn/ammo consumption/bow damage span guest callbacks and
//! remain an uncovered blocker requiring an exact source+ammo snapshot
//! transaction with cancellation-safe publication. Bound Java bundle
//! extraction validates the active generation, exact source snapshot, active
//! hand, and selection epoch, then commits the updated bundle and refreshes
//! the bound source and stored active item atomically under the active-use ->
//! selection -> slot lock order; the detached extracted stack is dropped only
//! after the commit succeeds and locks are released, and the exact committed
//! slot is resynchronized from current inventory after the drop callback.
//! Extraction still uses the ordinary item-drop spawn path, so a cancelled item
//! spawn remains lossy as before; removing a bundle stack still discards its
//! contents with the stack. Durability changes commit through the captured
//! slot snapshot and refresh a matching bound source in the same active-use ->
//! inventory transition; postcommit break effects and authoritative equipment
//! sync run only after that transition succeeds. Crossbow loading, brush, and
//! trident active uses still start through the legacy source-less path, so
//! snapshot-validated removal does not cancel them and they are not claimed as
//! covered until safely bound. Atomic weapon+ammo commits for crossbow loading
//! and source-bound cancellation-safe trident release/spawn remain blocked on
//! broad item transaction and world entity-publication reservation changes
//! and are not implemented; only defensive generation checks exist for their
//! callback writes and clears. Guest callbacks already in flight during a
//! tick, release, or completion can still finish the current item callback
//! after a concurrent removal; no lock is held across a guest callback.
//!
//! Registration is synchronous and validates the complete rule before changing
//! the registry: the item key must be a known vanilla item key of at most 128
//! UTF-8 bytes (plain or `minecraft:`-prefixed). Each plugin store may hold at
//! most 256 live registrations, and the server registry holds at most 4096.

use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak};

use pumpkin_data::dimension::Dimension;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::potion::Potion;
use pumpkin_inventory::player::player_inventory::{SlotSnapshot, SnapshotSlotRemoval};
use rustc_hash::{FxHashMap, FxHashSet};
use thiserror::Error;

use super::rule_dimension_scope::RuleDimensionScope;
use crate::entity::player::Player;
use crate::item::potion::PotionContents;
use crate::plugin::{java_in_scope, java_overworld_in_scope};
use crate::server::Server;

/// Maximum UTF-8 byte length of a remove-on-interaction rule's item key.
pub const MAX_REMOVE_ON_INTERACTION_RULE_ITEM_KEY_LEN: usize = 128;
/// Maximum number of live remove-on-interaction rules one plugin store may own.
pub const MAX_REMOVE_ON_INTERACTION_RULES_PER_STORE: usize = 256;
/// Maximum number of live remove-on-interaction rules across the server registry.
pub const MAX_REMOVE_ON_INTERACTION_RULES: usize = 4096;

/// Identifies the plugin store that owns a remove-on-interaction rule registration.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct RemoveOnInteractionRuleOwnerId(u64);

impl RemoveOnInteractionRuleOwnerId {
    /// Creates an owner identifier from a store-unique value.
    #[must_use]
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    /// Returns the store-unique value this owner was created with.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Identifies one remove-on-interaction rule registration across the server registry.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct RemoveOnInteractionRuleRegistrationId(u64);

/// A failure to construct a declarative remove-on-interaction rule.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum RemoveOnInteractionRuleError {
    /// The canonical item key is empty or too long.
    #[error(
        "a remove-on-interaction rule item key must be 1 to {MAX_REMOVE_ON_INTERACTION_RULE_ITEM_KEY_LEN} UTF-8 bytes"
    )]
    InvalidItemKeyLength,
}

/// A validated declarative remove-on-interaction rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoveOnInteractionRule {
    item_key: &'static str,
    base_potion_id: Option<u8>,
    dimension_scope: RuleDimensionScope,
}

impl RemoveOnInteractionRule {
    /// Builds a rule for a vanilla item and optional named vanilla base potion.
    ///
    /// The stored item key is the item registry's canonical key; the item and
    /// potion values come from the generated vanilla registries, so an unknown
    /// item or potion cannot reach this constructor. The rule keeps the
    /// Overworld-only dimension scope.
    pub fn new(
        item: &'static Item,
        base_potion: Option<&'static Potion>,
    ) -> Result<Self, RemoveOnInteractionRuleError> {
        Self::new_with_dimension_scope(item, base_potion, RuleDimensionScope::OVERWORLD)
    }

    /// Builds a rule for a vanilla item, optional named vanilla base potion, and
    /// explicit dimension scope.
    ///
    /// The stored item key is the item registry's canonical key; the item and
    /// potion values come from the generated vanilla registries, so an unknown
    /// item or potion cannot reach this constructor.
    pub fn new_with_dimension_scope(
        item: &'static Item,
        base_potion: Option<&'static Potion>,
        dimension_scope: RuleDimensionScope,
    ) -> Result<Self, RemoveOnInteractionRuleError> {
        let item_key = item.registry_key;
        if item_key.is_empty() || item_key.len() > MAX_REMOVE_ON_INTERACTION_RULE_ITEM_KEY_LEN {
            return Err(RemoveOnInteractionRuleError::InvalidItemKeyLength);
        }
        Ok(Self {
            item_key,
            base_potion_id: base_potion.map(|potion| potion.id),
            dimension_scope,
        })
    }

    /// Returns the canonical vanilla item registry key this rule is indexed by.
    #[must_use]
    pub const fn item_key(&self) -> &'static str {
        self.item_key
    }

    /// Returns the named vanilla base potion id this rule requires, if any.
    #[must_use]
    pub const fn base_potion_id(&self) -> Option<u8> {
        self.base_potion_id
    }

    /// Returns the dimension scope this rule applies to.
    #[must_use]
    pub const fn dimension_scope(&self) -> RuleDimensionScope {
        self.dimension_scope
    }
}

/// A failure to register a remove-on-interaction rule in the server registry.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum RemoveOnInteractionRuleRegistrationError {
    /// The plugin store already owns its maximum number of live rules.
    #[error("remove-on-interaction rule limit for this plugin store reached (limit {limit})")]
    StoreLimitReached {
        /// The per-store limit that was reached.
        limit: usize,
    },
    /// The server registry already holds its maximum number of live rules.
    #[error("server remove-on-interaction rule registry is full (limit {limit})")]
    RegistryFull {
        /// The registry-wide limit that was reached.
        limit: usize,
    },
}

#[derive(Clone, Copy)]
struct RuleEntry {
    item_key: &'static str,
    base_potion_id: Option<u8>,
    owner: RemoveOnInteractionRuleOwnerId,
    dimension_scope: RuleDimensionScope,
}

#[derive(Default)]
struct RuleIndex {
    any_potion: FxHashSet<RemoveOnInteractionRuleRegistrationId>,
    by_potion: FxHashMap<u8, FxHashSet<RemoveOnInteractionRuleRegistrationId>>,
}

#[derive(Default)]
struct Inner {
    next_id: u64,
    rules: FxHashMap<RemoveOnInteractionRuleRegistrationId, RuleEntry>,
    by_item: FxHashMap<&'static str, RuleIndex>,
    owner_counts: FxHashMap<RemoveOnInteractionRuleOwnerId, usize>,
}

/// Result of matching one stack against registered remove-on-interaction rules.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RemoveOnInteractionMatch {
    /// No registered rule definitely matches the stack.
    NoMatch,
    /// A registered rule matches the stack.
    Match,
    /// A named-potion rule could match, but the stack's potion contents cannot
    /// be inspected; destructive helpers preserve the stack, and covered routes
    /// treat it as no matching removal so the interaction proceeds.
    Uninspectable,
}

/// Server-owned registry of plugin-declared remove-on-interaction rules.
///
/// The registry is in memory only. The covered Java packet routes consult it in
/// the player's current world dimension and match rules whose dimension scope
/// includes that dimension; rules constructed without an explicit scope remain
/// Overworld-only.
#[derive(Default)]
pub struct RemoveOnInteractionRuleRegistry {
    inner: RwLock<Inner>,
}

impl RemoveOnInteractionRuleRegistry {
    /// Adds one validated rule under its owner, enforcing per-store and server bounds.
    ///
    /// All checks happen before any mutation, under one write lock.
    pub fn register(
        &self,
        owner: RemoveOnInteractionRuleOwnerId,
        rule: RemoveOnInteractionRule,
    ) -> Result<RemoveOnInteractionRuleRegistrationId, RemoveOnInteractionRuleRegistrationError>
    {
        let mut inner = self.lock_write();
        if inner.rules.len() >= MAX_REMOVE_ON_INTERACTION_RULES {
            return Err(RemoveOnInteractionRuleRegistrationError::RegistryFull {
                limit: MAX_REMOVE_ON_INTERACTION_RULES,
            });
        }
        let owner_count = inner.owner_counts.get(&owner).copied().unwrap_or(0);
        if owner_count >= MAX_REMOVE_ON_INTERACTION_RULES_PER_STORE {
            return Err(
                RemoveOnInteractionRuleRegistrationError::StoreLimitReached {
                    limit: MAX_REMOVE_ON_INTERACTION_RULES_PER_STORE,
                },
            );
        }

        let id = RemoveOnInteractionRuleRegistrationId(inner.next_id);
        inner.next_id += 1;
        inner.rules.insert(
            id,
            RuleEntry {
                item_key: rule.item_key,
                base_potion_id: rule.base_potion_id,
                owner,
                dimension_scope: rule.dimension_scope,
            },
        );
        let index = inner.by_item.entry(rule.item_key).or_default();
        match rule.base_potion_id {
            Some(potion_id) => {
                index.by_potion.entry(potion_id).or_default().insert(id);
            }
            None => {
                index.any_potion.insert(id);
            }
        }
        *inner.owner_counts.entry(owner).or_insert(0) += 1;
        Ok(id)
    }

    /// Removes a registration by id. Returns whether it existed.
    #[must_use]
    pub fn unregister(&self, id: RemoveOnInteractionRuleRegistrationId) -> bool {
        let mut inner = self.lock_write();
        let Some(entry) = inner.rules.remove(&id) else {
            return false;
        };

        let remove_item = if let Some(index) = inner.by_item.get_mut(entry.item_key) {
            let mut remove_potion = None;
            match entry.base_potion_id {
                Some(potion_id) => {
                    let empty = index.by_potion.get_mut(&potion_id).is_some_and(|ids| {
                        ids.remove(&id);
                        ids.is_empty()
                    });
                    if empty {
                        remove_potion = Some(potion_id);
                    }
                }
                None => {
                    index.any_potion.remove(&id);
                }
            }
            if let Some(potion_id) = remove_potion {
                index.by_potion.remove(&potion_id);
            }
            index.any_potion.is_empty() && index.by_potion.is_empty()
        } else {
            false
        };
        if remove_item {
            inner.by_item.remove(entry.item_key);
        }

        let remove_owner = inner
            .owner_counts
            .get_mut(&entry.owner)
            .is_some_and(|count| {
                *count -= 1;
                *count == 0
            });
        if remove_owner {
            inner.owner_counts.remove(&entry.owner);
        }
        true
    }

    /// Returns whether no remove-on-interaction rule is currently registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock_read().rules.is_empty()
    }

    /// Returns a stable read guard over the currently registered rules.
    ///
    /// Hold this guard across a synchronous, callback-free rule scan and state
    /// transition so registration is serialized with it; drop it before any
    /// plugin callback or client synchronization.
    #[must_use]
    pub(crate) fn read(&self) -> RemoveOnInteractionRuleReadGuard<'_> {
        RemoveOnInteractionRuleReadGuard {
            inner: self.lock_read(),
        }
    }

    fn lock_write(&self) -> RwLockWriteGuard<'_, Inner> {
        self.inner.write().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_read(&self) -> RwLockReadGuard<'_, Inner> {
        self.inner.read().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A stable read lock over the currently registered remove-on-interaction rules.
pub struct RemoveOnInteractionRuleReadGuard<'a> {
    inner: RwLockReadGuard<'a, Inner>,
}

impl RemoveOnInteractionRuleReadGuard<'_> {
    /// Returns whether no remove-on-interaction rule is currently registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.rules.is_empty()
    }

    /// Matches one stack against registered rules whose dimension scope includes
    /// `dimension`.
    ///
    /// Empty stacks never match. A rule without a base potion matches any stack
    /// with the exact item key; a rule naming a base potion matches only that
    /// effective named vanilla potion id. When a named-potion rule that applies
    /// to `dimension` exists for the item but the stack's potion contents cannot
    /// be inspected, the result is [`RemoveOnInteractionMatch::Uninspectable`],
    /// so destructive callers preserve the stack instead of guessing and
    /// covered routes treat it as no matching removal so the interaction
    /// proceeds. The guard must not be held across plugin callbacks or client
    /// synchronization.
    #[must_use]
    pub fn match_stack_in_dimension(
        &self,
        stack: &ItemStack,
        dimension: &Dimension,
    ) -> RemoveOnInteractionMatch {
        if stack.is_empty() {
            return RemoveOnInteractionMatch::NoMatch;
        }
        let Some(index) = self.inner.by_item.get(stack.item.registry_key) else {
            return RemoveOnInteractionMatch::NoMatch;
        };
        if self.ids_match_dimension(&index.any_potion, dimension) {
            return RemoveOnInteractionMatch::Match;
        }
        if let Some(base_potion_id) = PotionContents::base_potion_id(stack) {
            return if index
                .by_potion
                .get(&base_potion_id)
                .is_some_and(|ids| self.ids_match_dimension(ids, dimension))
            {
                RemoveOnInteractionMatch::Match
            } else {
                RemoveOnInteractionMatch::NoMatch
            };
        }
        if index
            .by_potion
            .values()
            .any(|ids| self.ids_match_dimension(ids, dimension))
            && PotionContents::has_uninspectable_potion_contents(stack)
        {
            return RemoveOnInteractionMatch::Uninspectable;
        }
        RemoveOnInteractionMatch::NoMatch
    }

    fn ids_match_dimension(
        &self,
        ids: &FxHashSet<RemoveOnInteractionRuleRegistrationId>,
        dimension: &Dimension,
    ) -> bool {
        ids.iter().any(|id| {
            self.inner
                .rules
                .get(id)
                .is_some_and(|entry| entry.dimension_scope.matches(dimension))
        })
    }
}

/// Keeps one declarative remove-on-interaction rule registered until dropped.
///
/// Dropping the lease removes only its own registration. A lease whose server or
/// registration is already gone is a no-op, so plugin store teardown does not
/// depend on ordering.
#[must_use = "dropping the lease unregisters the remove-on-interaction rule"]
pub struct RemoveOnInteractionRuleLease {
    server: Weak<Server>,
    id: RemoveOnInteractionRuleRegistrationId,
}

impl RemoveOnInteractionRuleLease {
    pub fn new(server: &Arc<Server>, id: RemoveOnInteractionRuleRegistrationId) -> Self {
        Self {
            server: Arc::downgrade(server),
            id,
        }
    }

    /// Returns the registration this lease keeps alive.
    #[must_use]
    pub const fn id(&self) -> RemoveOnInteractionRuleRegistrationId {
        self.id
    }
}

impl Drop for RemoveOnInteractionRuleLease {
    fn drop(&mut self) {
        if let Some(server) = self.server.upgrade() {
            let _ = server.unregister_remove_on_interaction_rule(self.id);
        }
    }
}

/// Matches one stack against registered remove-on-interaction rules while the
/// caller holds the registry read guard.
///
/// Only Java Overworld players and rules whose dimension scope includes the
/// Overworld match; other players or dimension scopes never match. Empty stacks
/// never match. A rule without a base potion matches any stack with the exact
/// item key; a rule naming a base potion matches only that effective named
/// vanilla potion id. When named-potion rules that apply to the Overworld exist
/// for the item but the stack's potion contents cannot be inspected, the result
/// is [`RemoveOnInteractionMatch::Uninspectable`], so destructive callers
/// preserve the stack instead of guessing and covered routes treat it as no
/// matching removal so the interaction proceeds. The guard must not be held
/// across plugin callbacks or client synchronization.
///
/// This legacy helper remains Java Overworld scoped; use
/// [`remove_on_interaction_match_in_player_dimension`] for the Java player's
/// current dimension.
#[must_use]
pub fn remove_on_interaction_match_in(
    rules: &RemoveOnInteractionRuleReadGuard<'_>,
    player: &Player,
    stack: &ItemStack,
) -> RemoveOnInteractionMatch {
    if !java_overworld_in_scope(player) {
        return RemoveOnInteractionMatch::NoMatch;
    }
    rules.match_stack_in_dimension(stack, &Dimension::OVERWORLD)
}

/// Matches one stack against registered remove-on-interaction rules in the Java
/// player's current world dimension while the caller holds the registry read
/// guard.
///
/// Only Java players and rules whose dimension scope includes the player's
/// current dimension match; Bedrock and simulated players never match. Empty
/// stacks never match. A rule without a base potion matches any stack with the
/// exact item key; a rule naming a base potion matches only that effective named
/// vanilla potion id. When named-potion rules that apply in the player's current
/// dimension exist for the item but the stack's potion contents cannot be
/// inspected, the result is [`RemoveOnInteractionMatch::Uninspectable`], so
/// destructive callers preserve the stack instead of guessing and covered
/// routes treat it as no matching removal so the interaction proceeds. The
/// guard must not be held across plugin callbacks or client synchronization.
#[must_use]
pub fn remove_on_interaction_match_in_player_dimension(
    rules: &RemoveOnInteractionRuleReadGuard<'_>,
    player: &Player,
    stack: &ItemStack,
) -> RemoveOnInteractionMatch {
    if !java_in_scope(player) {
        return RemoveOnInteractionMatch::NoMatch;
    }
    let world = player.world();
    rules.match_stack_in_dimension(stack, &world.dimension)
}

/// Returns the point-in-time remove-on-interaction match for this Java Overworld
/// player and stack.
///
/// Only Java Overworld players and rules whose dimension scope includes the
/// Overworld match. The registry read lock is released before returning. This
/// does not remove or mutate anything; use
/// [`java_overworld_remove_on_interaction_stack_in_slot`] for the exact-slot
/// atomic removal. For the player's current dimension, use
/// [`java_remove_on_interaction_match`].
#[must_use]
pub fn java_overworld_remove_on_interaction_match(
    server: &Server,
    player: &Player,
    stack: &ItemStack,
) -> RemoveOnInteractionMatch {
    if !java_overworld_in_scope(player) {
        return RemoveOnInteractionMatch::NoMatch;
    }
    let rules = server.remove_on_interaction_rules_read();
    rules.match_stack_in_dimension(stack, &Dimension::OVERWORLD)
}

/// Returns the point-in-time remove-on-interaction match for this Java player
/// and stack in the player's current world dimension.
///
/// Only Java players and rules whose dimension scope includes the player's
/// current dimension match; Bedrock and simulated players never match. The
/// registry read lock is released before returning. This does not remove or
/// mutate anything; use [`java_remove_on_interaction_stack_in_slot`] for the
/// exact-slot atomic removal.
#[must_use]
pub fn java_remove_on_interaction_match(
    server: &Server,
    player: &Player,
    stack: &ItemStack,
) -> RemoveOnInteractionMatch {
    if !java_in_scope(player) {
        return RemoveOnInteractionMatch::NoMatch;
    }
    let rules = server.remove_on_interaction_rules_read();
    remove_on_interaction_match_in_player_dimension(&rules, player, stack)
}

/// Atomically inspects and removes the stack in the exact supplied inventory
/// slot when a registered rule matches it.
///
/// Scope is Java players in the Overworld and rules whose dimension scope
/// includes the Overworld; other players and scopes are left unchanged.
/// `slot_index` is an exact player inventory slot (main inventory or equipment),
/// never a selected-slot lookup, so a concurrent selected-slot change cannot
/// redirect the removal. The registry read guard is taken first and then the
/// inventory slot lock is held across the match and replacement; no other path
/// holds an inventory lock while acquiring this registry. On a definite match
/// the slot is replaced with an empty stack, discarding the entire stack data
/// including any bundle contents; unrelated slots are untouched. An empty slot,
/// unknown slot, no match, or an uninspectable named-potion candidate is left
/// unchanged, so callers treat it as no matching removal and proceed. No guest
/// callback and no client synchronization runs under these locks; the caller
/// must synchronize the exact slot afterwards if needed.
///
/// This legacy helper remains Java Overworld scoped; use
/// [`java_remove_on_interaction_stack_in_slot`] for the player's current
/// dimension.
#[must_use]
pub fn java_overworld_remove_on_interaction_stack_in_slot(
    server: &Server,
    player: &Player,
    slot_index: usize,
) -> bool {
    if !java_overworld_in_scope(player) {
        return false;
    }
    let rules = server.remove_on_interaction_rules_read();
    player
        .inventory
        .take_slot_if(slot_index, |stack| {
            remove_on_interaction_match_in(&rules, player, stack) == RemoveOnInteractionMatch::Match
        })
        .is_some()
}

/// Atomically inspects and removes the stack in the exact supplied inventory
/// slot when a registered rule matches it in the Java player's current world
/// dimension.
///
/// Scope is Java players and rules whose dimension scope includes the player's
/// current dimension; Bedrock and simulated players and other scopes are left
/// unchanged. `slot_index` is an exact player inventory slot (main inventory or
/// equipment), never a selected-slot lookup, so a concurrent selected-slot
/// change cannot redirect the removal. The registry read guard is taken first
/// and then the inventory slot lock is held across the match and replacement; no
/// other path holds an inventory lock while acquiring this registry. On a
/// definite match the slot is replaced with an empty stack, discarding the
/// entire stack data including any bundle contents; unrelated slots are
/// untouched. An empty slot, unknown slot, no match, or an uninspectable
/// named-potion candidate is left unchanged, so callers treat it as no matching
/// removal and proceed. No guest callback and no client synchronization runs
/// under these locks; the caller must synchronize the exact slot afterwards if
/// needed.
#[must_use]
pub fn java_remove_on_interaction_stack_in_slot(
    server: &Server,
    player: &Player,
    slot_index: usize,
) -> bool {
    if !java_in_scope(player) {
        return false;
    }
    let rules = server.remove_on_interaction_rules_read();
    player
        .inventory
        .take_slot_if(slot_index, |stack| {
            remove_on_interaction_match_in_player_dimension(&rules, player, stack)
                == RemoveOnInteractionMatch::Match
        })
        .is_some()
}

/// Atomically inspects and removes the exact slot of `snapshot` when the slot
/// still matches that snapshot and a registered rule matches its stack.
///
/// Scope and replacement semantics are the same as
/// [`java_overworld_remove_on_interaction_stack_in_slot`]. The caller's
/// `predicate` must be pure and side-effect-free. It is evaluated once on
/// `snapshot.stack()` before any registry, active-use, or inventory lock is
/// taken and before snapshot validity is checked; an empty snapshot stack skips
/// it. It can run even for a stale or foreign snapshot, including one from
/// another inventory or storage instance, and this operation may still report
/// [`SnapshotSlotRemoval::Conflict`] or [`SnapshotSlotRemoval::NotMatched`]
/// without removing anything. Do not rely on predicate invocation timing or
/// side effects. The registered-rule match and snapshot CAS run after the
/// predicate returns against that same snapshot state. The snapshot's storage
/// identity, equipment mapping, mutation generation, and stack contents are
/// verified under the same slot lock as the rule match and removal, so a stack
/// that replaced the validated snapshot is reported as
/// [`SnapshotSlotRemoval::Conflict`] and left untouched instead of being
/// deleted. `NotMatched` means the slot still matched the snapshot but the
/// predicate or registry rejected it; `Removed` carries the discarded stack.
///
/// On [`SnapshotSlotRemoval::Removed`], an active hand use is cancelled
/// atomically with the removal only when its versioned Java source is the exact
/// removed snapshot state; a newer or different-slot active use is left
/// untouched. Cancellation shares the active-use -> inventory lock order and
/// holds the active-use lock across both, so no new active use can start in the
/// gap. Cancellation side effects run after the registry and active-use locks
/// are released. No guest callback and no client synchronization runs under
/// those locks; the caller must synchronize the exact slot afterwards.
///
/// This legacy helper remains Java Overworld scoped; use
/// [`java_remove_on_interaction_stack_in_slot_from_snapshot`] for the player's
/// current dimension.
#[must_use]
pub fn java_overworld_remove_on_interaction_stack_in_slot_from_snapshot(
    server: &Server,
    player: &Player,
    snapshot: &SlotSnapshot,
    predicate: impl FnOnce(&ItemStack) -> bool,
) -> SnapshotSlotRemoval {
    if !java_overworld_in_scope(player) {
        return SnapshotSlotRemoval::NotMatched;
    }
    let predicate_matches = !snapshot.stack().is_empty() && predicate(snapshot.stack());
    let (result, cleared) = {
        let rules = server.remove_on_interaction_rules_read();
        player.living_entity.remove_slot_and_cancel_active_use(
            &player.inventory,
            snapshot,
            |stack| {
                predicate_matches
                    && remove_on_interaction_match_in(&rules, player, stack)
                        == RemoveOnInteractionMatch::Match
            },
        )
    };
    if let Some(cleared) = cleared {
        player
            .living_entity
            .finish_active_use_cancellation(&cleared);
    }
    result
}

/// Atomically inspects and removes the exact slot of `snapshot` when the slot
/// still matches that snapshot and a registered rule matches its stack in the
/// Java player's current world dimension.
///
/// Scope and replacement semantics are the same as
/// [`java_remove_on_interaction_stack_in_slot`]: only Java players and rules
/// whose dimension scope includes the player's current dimension match, while
/// Bedrock and simulated players and other scopes are left unchanged. The
/// caller's `predicate` must be pure and side-effect-free. It is evaluated once
/// on `snapshot.stack()` before any registry, active-use, or inventory lock is
/// taken and before snapshot validity is checked; an empty snapshot stack skips
/// it. It can run even for a stale or foreign snapshot, including one from
/// another inventory or storage instance, and this operation may still report
/// [`SnapshotSlotRemoval::Conflict`] or [`SnapshotSlotRemoval::NotMatched`]
/// without removing anything. Do not rely on predicate invocation timing or
/// side effects. The registered-rule match and snapshot CAS run after the
/// predicate returns against that same snapshot state. The snapshot's storage
/// identity, equipment mapping, mutation generation, and stack contents are
/// verified under the same slot lock as the rule match and removal, so a stack
/// that replaced the validated snapshot is reported as
/// [`SnapshotSlotRemoval::Conflict`] and left untouched instead of being
/// deleted. `NotMatched` means the slot still matched the snapshot but the
/// predicate or registry rejected it; `Removed` carries the discarded stack.
///
/// On [`SnapshotSlotRemoval::Removed`], an active hand use is cancelled
/// atomically with the removal only when its versioned Java source is the exact
/// removed snapshot state; a newer or different-slot active use is left
/// untouched. Cancellation shares the active-use -> inventory lock order and
/// holds the active-use lock across both, so no new active use can start in the
/// gap. Cancellation side effects run after the registry and active-use locks
/// are released. No guest callback and no client synchronization runs under
/// those locks; the caller must synchronize the exact slot afterwards.
#[must_use]
pub fn java_remove_on_interaction_stack_in_slot_from_snapshot(
    server: &Server,
    player: &Player,
    snapshot: &SlotSnapshot,
    predicate: impl FnOnce(&ItemStack) -> bool,
) -> SnapshotSlotRemoval {
    if !java_in_scope(player) {
        return SnapshotSlotRemoval::NotMatched;
    }
    let predicate_matches = !snapshot.stack().is_empty() && predicate(snapshot.stack());
    let (result, cleared) = {
        let rules = server.remove_on_interaction_rules_read();
        player.living_entity.remove_slot_and_cancel_active_use(
            &player.inventory,
            snapshot,
            |stack| {
                predicate_matches
                    && remove_on_interaction_match_in_player_dimension(&rules, player, stack)
                        == RemoveOnInteractionMatch::Match
            },
        )
    };
    if let Some(cleared) = cleared {
        player
            .living_entity
            .finish_active_use_cancellation(&cleared);
    }
    result
}
