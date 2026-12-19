//! Runtime-only plugin registrations of declarative item deny rules.
//!
//! Rules are additive data entries indexed by a canonical vanilla item key,
//! an optional named vanilla base potion, and a dimension scope. Existing rule
//! constructors default to the Overworld scope; an explicit scope may instead
//! cover all dimensions. Each registration is owned by the plugin store that
//! created it through a [`DenyRuleOwnerId`]. A [`DenyRuleLease`] removes only
//! its own registration on drop; because plugin store teardown drops retained
//! host resources, it also removes every rule that store left behind. Nothing
//! here is persisted.
//!
//! [`DenyActions::BREW`] is enforced by the brewing stand output guard in each
//! dimension the rule's scope includes (default rules are Overworld-only),
//! [`DenyActions::CRAFT`] by the Java Overworld player crafting output guard,
//! [`DenyActions::LOGIN_CLEANUP`] during Java Overworld login carried-item
//! cleanup, [`DenyActions::PLAYER_PICKUP`] for Java players in each dimension
//! the rule's scope includes (default rules are Overworld-only) on direct pickup
//! of an item entity's top-level stack, and [`DenyActions::USE`] for Java players
//! in each dimension the rule's scope includes (default rules are Overworld-only)
//! at right-click item-use entry and after `PlayerItemConsumeEvent` before item
//! preparation,
//! for any vanilla item type: entry checks the held stack, and the post-consume
//! boundary checks captured and current hand stacks and resyncs the hand when
//! denied. For the three vanilla potion item types (`potion`, `splash_potion`,
//! and `lingering_potion`), `USE` is also enforced in the same dimension scope at
//! the post-`PlayerInteractEvent` boundary before item use (clearing the active
//! hand and resyncing the hand), at active-use ticks and authoritative
//! active-drink completion (including cancelling and resyncing an active drink
//! after a rule change), on splash and lingering throws before spawning or
//! decrementing, and for the potion-specific water-to-mud use-on-block behavior
//! after ordinary block interaction. For non-potion items, rule changes or hand
//! mutations during `PlayerFishEvent` or `PlayerInteractEvent` are not rechecked
//! before item use; generic `USE` is partial, not full item-use protection.
//! Other item-use routes are not covered by `USE`, including use-on-block for
//! other items, use-on-entity, active-use ticks and completion for non-potion
//! items, attacks, book editing, and bundle active-use or selection interactions.
//! Other action labels remain declarative data. The existing opt-in banned-potion
//! login and brewing guards and the legacy hardcoded banned-potion use guard
//! remain separate and unchanged. Callback-free state transitions such as
//! brewing slot writes may hold the read guard across that mutation to serialize
//! registration with it. Each `USE` decision is evaluated at one point in time
//! and drops the guard before side effects or plugin callbacks; a rule registered
//! afterward may apply to a later check or the next action. No deny-rule read
//! guard is held across plugin callbacks. The brewing stand output guard, the
//! `USE` item-use and potion-only guards, and the `PLAYER_PICKUP` direct pickup
//! guard match rules whose dimension scope includes the world's or player's
//! current dimension; the crafting output and login cleanup guards remain Java
//! Overworld scoped and consult only rules whose dimension scope includes the
//! Overworld. Scope-aware registry helpers accept another explicit dimension for
//! routes that support it.

use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak};

use bitflags::bitflags;
use pumpkin_data::dimension::Dimension;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::potion::Potion;
use rustc_hash::{FxHashMap, FxHashSet};
use thiserror::Error;

use super::rule_dimension_scope::RuleDimensionScope;
use crate::entity::player::Player;
use crate::item::carried::CarriedItemMatch;
use crate::item::potion::PotionContents;
use crate::net::ClientPlatform;
use crate::server::Server;

/// Maximum UTF-8 byte length of a deny rule's item key.
pub const MAX_DENY_RULE_ITEM_KEY_LEN: usize = 128;
/// Maximum number of actions one deny rule may declare.
pub const MAX_DENY_RULE_ACTIONS: usize = 5;
/// Maximum number of live deny rules one plugin store may own.
pub const MAX_DENY_RULES_PER_STORE: usize = 256;
/// Maximum number of live deny rules across the server registry.
pub const MAX_DENY_RULES: usize = 4096;

bitflags! {
    /// Declarative action labels attached to a deny rule.
    ///
    /// [`Self::BREW`] is enforced for brewing stand outputs in each dimension
    /// the rule's scope includes (default rules are Overworld-only),
    /// [`Self::CRAFT`] for Java Overworld player crafting outputs,
    /// [`Self::LOGIN_CLEANUP`] for Java player carried-item cleanup in the
    /// Overworld at login, [`Self::PLAYER_PICKUP`] for Java players in each
    /// dimension the rule's scope includes (default rules are Overworld-only) on
    /// direct pickup of an item entity's top-level stack, and [`Self::USE`] for
    /// Java players in each dimension the rule's scope includes (default rules
    /// are Overworld-only) at right-click item-use entry and after
    /// `PlayerItemConsumeEvent` before preparation, plus the existing
    /// potion-only post-interact, active-drink, throw, and water-to-mud routes in
    /// the same dimension scope.
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
    pub struct DenyActions: u8 {
        /// Item-use action label. Enforced for Java players at right-click
        /// item-use entry and after `PlayerItemConsumeEvent` before preparation
        /// in each dimension the rule's scope includes (default rules are
        /// Overworld-only); for the three vanilla potion item types also
        /// enforced at the post-interact boundary, active-drink completion,
        /// throws, and water-to-mud use-on-block behavior. Other routes are not
        /// covered.
        const USE = 1 << 0;
        /// Player item-pickup action label. Enforced for Java players on direct
        /// pickup of an item entity's top-level stack in each dimension the
        /// rule's scope includes (default rules are Overworld-only).
        const PLAYER_PICKUP = 1 << 1;
        /// Crafting action label.
        const CRAFT = 1 << 2;
        /// Brewing action label.
        const BREW = 1 << 3;
        /// Login carried-item cleanup action label.
        const LOGIN_CLEANUP = 1 << 4;
    }
}

/// Identifies the plugin store that owns a deny rule registration.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct DenyRuleOwnerId(u64);

impl DenyRuleOwnerId {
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

/// Identifies one deny rule registration across the server registry.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct DenyRuleRegistrationId(u64);

/// A failure to construct a declarative deny rule.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum DenyRuleError {
    /// No action was listed.
    #[error("a deny rule must include at least one action")]
    EmptyActions,
    /// The canonical item key is empty or too long.
    #[error("a deny rule item key must be 1 to {MAX_DENY_RULE_ITEM_KEY_LEN} UTF-8 bytes")]
    InvalidItemKeyLength,
}

/// A validated declarative deny rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DenyRule {
    item_key: &'static str,
    base_potion_id: Option<u8>,
    actions: DenyActions,
    dimension_scope: RuleDimensionScope,
}

impl DenyRule {
    /// Builds a rule for a vanilla item and optional named vanilla base potion.
    ///
    /// The action set must not be empty. The stored item key is the item
    /// registry's canonical key; the item and potion values come from the
    /// generated vanilla registries, so an unknown item or potion cannot reach
    /// this constructor. The rule keeps the Overworld-only dimension scope.
    pub fn new(
        item: &'static Item,
        base_potion: Option<&'static Potion>,
        actions: DenyActions,
    ) -> Result<Self, DenyRuleError> {
        Self::new_with_dimension_scope(item, base_potion, actions, RuleDimensionScope::OVERWORLD)
    }

    /// Builds a rule for a vanilla item, optional named vanilla base potion, and
    /// explicit dimension scope.
    ///
    /// The action set must not be empty. The stored item key is the item
    /// registry's canonical key; the item and potion values come from the
    /// generated vanilla registries, so an unknown item or potion cannot reach
    /// this constructor.
    pub fn new_with_dimension_scope(
        item: &'static Item,
        base_potion: Option<&'static Potion>,
        actions: DenyActions,
        dimension_scope: RuleDimensionScope,
    ) -> Result<Self, DenyRuleError> {
        let item_key = item.registry_key;
        if item_key.is_empty() || item_key.len() > MAX_DENY_RULE_ITEM_KEY_LEN {
            return Err(DenyRuleError::InvalidItemKeyLength);
        }
        if actions.is_empty() {
            return Err(DenyRuleError::EmptyActions);
        }
        Ok(Self {
            item_key,
            base_potion_id: base_potion.map(|potion| potion.id),
            actions,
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

    /// Returns the action labels this rule declares.
    #[must_use]
    pub const fn actions(&self) -> DenyActions {
        self.actions
    }

    /// Returns the dimension scope this rule applies to.
    #[must_use]
    pub const fn dimension_scope(&self) -> RuleDimensionScope {
        self.dimension_scope
    }
}

/// A failure to register a deny rule in the server registry.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum DenyRuleRegistrationError {
    /// The plugin store already owns its maximum number of live rules.
    #[error("deny rule limit for this plugin store reached (limit {limit})")]
    StoreLimitReached {
        /// The per-store limit that was reached.
        limit: usize,
    },
    /// The server registry already holds its maximum number of live rules.
    #[error("server deny rule registry is full (limit {limit})")]
    RegistryFull {
        /// The registry-wide limit that was reached.
        limit: usize,
    },
}

#[derive(Clone, Copy)]
struct RuleEntry {
    item_key: &'static str,
    base_potion_id: Option<u8>,
    owner: DenyRuleOwnerId,
    actions: DenyActions,
    dimension_scope: RuleDimensionScope,
}

#[derive(Default)]
struct RuleIndex {
    any_potion: FxHashSet<DenyRuleRegistrationId>,
    by_potion: FxHashMap<u8, FxHashSet<DenyRuleRegistrationId>>,
}

#[derive(Default)]
struct Inner {
    next_id: u64,
    rules: FxHashMap<DenyRuleRegistrationId, RuleEntry>,
    by_item: FxHashMap<&'static str, RuleIndex>,
    owner_counts: FxHashMap<DenyRuleOwnerId, usize>,
}

/// Server-owned registry of plugin-declared item deny rules.
///
/// The registry is in memory only. The brewing stand output guard, the
/// entry/post-consume item-use guard together with its potion-only
/// post-interact, active-drink, throw, and water-to-mud routes, and the direct
/// player pickup guard consult it in each dimension a rule's scope includes for
/// the player's or world's current dimension. The Java Overworld player crafting
/// output guard and Java Overworld login carried-item cleanup remain Java
/// Overworld scoped and match rules whose dimension scope includes the
/// Overworld. Other action labels and item-use routes are not enforced.
#[derive(Default)]
pub struct DenyRuleRegistry {
    inner: RwLock<Inner>,
}

impl DenyRuleRegistry {
    /// Adds one validated rule under its owner, enforcing per-store and server bounds.
    ///
    /// All checks happen before any mutation, under one write lock.
    pub fn register(
        &self,
        owner: DenyRuleOwnerId,
        rule: DenyRule,
    ) -> Result<DenyRuleRegistrationId, DenyRuleRegistrationError> {
        let mut inner = self.lock_write();
        if inner.rules.len() >= MAX_DENY_RULES {
            return Err(DenyRuleRegistrationError::RegistryFull {
                limit: MAX_DENY_RULES,
            });
        }
        let owner_count = inner.owner_counts.get(&owner).copied().unwrap_or(0);
        if owner_count >= MAX_DENY_RULES_PER_STORE {
            return Err(DenyRuleRegistrationError::StoreLimitReached {
                limit: MAX_DENY_RULES_PER_STORE,
            });
        }

        let id = DenyRuleRegistrationId(inner.next_id);
        inner.next_id += 1;
        inner.rules.insert(
            id,
            RuleEntry {
                item_key: rule.item_key,
                base_potion_id: rule.base_potion_id,
                owner,
                actions: rule.actions,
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
    pub fn unregister(&self, id: DenyRuleRegistrationId) -> bool {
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

    /// Returns a stable read guard over the currently registered rules.
    ///
    /// Hold this guard across synchronous, callback-free rule scans and guarded
    /// state transitions (such as brewing slot writes) so registration is
    /// serialized with that work; drop it before any plugin callback. A `USE`
    /// decision is evaluated at one point in time and drops the guard before its
    /// side effects or plugin callbacks, so a rule registered after that
    /// decision may apply to a later check or the next action.
    #[must_use]
    pub fn read(&self) -> DenyRuleReadGuard<'_> {
        DenyRuleReadGuard {
            inner: self.lock_read(),
        }
    }

    /// Returns whether no deny rule is currently registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.read().is_empty()
    }

    /// Returns whether any registered rule declares `action` in the Overworld.
    #[must_use]
    pub fn has_action(&self, action: DenyActions) -> bool {
        self.read().has_action(action)
    }

    /// Returns the union of declared action labels for every rule indexed by
    /// `item_key`, across all base potion constraints, whose dimension scope
    /// includes the Overworld.
    ///
    /// `item_key` accepts the same plain or `minecraft:`-prefixed form as
    /// [`Self::actions_for`].
    #[must_use]
    pub fn item_actions(&self, item_key: &str) -> DenyActions {
        self.item_actions_in_dimension(item_key, &Dimension::OVERWORLD)
    }

    /// Returns the union of declared action labels for every rule indexed by
    /// `item_key`, across all base potion constraints, whose dimension scope
    /// includes `dimension`.
    ///
    /// `item_key` accepts the same plain or `minecraft:`-prefixed form as
    /// [`Self::actions_for_in_dimension`].
    #[must_use]
    pub fn item_actions_in_dimension(&self, item_key: &str, dimension: &Dimension) -> DenyActions {
        self.read().item_actions_in_dimension(item_key, dimension)
    }

    /// Returns the union of declared action labels matching the item and base
    /// potion in the Overworld.
    ///
    /// `item_key` accepts a plain or `minecraft:`-prefixed vanilla item key,
    /// matching registration; unknown or empty keys match nothing. A rule without
    /// a base potion matches any base potion; a rule naming one matches only that
    /// named vanilla potion id. Only rules whose dimension scope includes the
    /// Overworld match; use [`Self::actions_for_in_dimension`] for another
    /// explicit dimension.
    #[must_use]
    pub fn actions_for(&self, item_key: &str, base_potion_id: Option<u8>) -> DenyActions {
        self.actions_for_in_dimension(item_key, base_potion_id, &Dimension::OVERWORLD)
    }

    /// Returns the union of declared action labels matching the item, base
    /// potion, and explicit dimension.
    ///
    /// `item_key` accepts a plain or `minecraft:`-prefixed vanilla item key,
    /// matching registration; unknown or empty keys match nothing. A rule without
    /// a base potion matches any base potion; a rule naming one matches only that
    /// named vanilla potion id. Only rules whose dimension scope includes
    /// `dimension` match.
    #[must_use]
    pub fn actions_for_in_dimension(
        &self,
        item_key: &str,
        base_potion_id: Option<u8>,
        dimension: &Dimension,
    ) -> DenyActions {
        self.read()
            .actions_for_in_dimension(item_key, base_potion_id, dimension)
    }

    fn lock_write(&self) -> RwLockWriteGuard<'_, Inner> {
        self.inner.write().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_read(&self) -> RwLockReadGuard<'_, Inner> {
        self.inner.read().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A stable read lock over the currently registered deny rules.
///
/// Hold this guard across a synchronous, callback-free rule scan and state
/// transition so registration cannot change the rules between them; for
/// example, brewing holds it across callback-free slot writes. Drop it before
/// any plugin callback. `USE` checks instead evaluate a point-in-time decision
/// and drop the guard before side effects or plugin callbacks, so a rule
/// registered after that decision may apply to a later check or the next
/// action.
pub struct DenyRuleReadGuard<'a> {
    inner: RwLockReadGuard<'a, Inner>,
}

impl DenyRuleReadGuard<'_> {
    /// Returns whether no deny rule is currently registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.rules.is_empty()
    }

    /// Returns whether any registered rule declares `action` in the Overworld.
    #[must_use]
    pub fn has_action(&self, action: DenyActions) -> bool {
        self.has_action_in_dimension(action, &Dimension::OVERWORLD)
    }

    /// Returns whether any registered rule declares `action` and applies in
    /// `dimension`.
    #[must_use]
    pub fn has_action_in_dimension(&self, action: DenyActions, dimension: &Dimension) -> bool {
        self.inner
            .rules
            .values()
            .any(|entry| entry.actions.contains(action) && entry.dimension_scope.matches(dimension))
    }

    /// Returns whether the held rules deny `action` for this Java Overworld
    /// player and stack.
    ///
    /// Keep this guard alive across a callback-free transfer when the decision
    /// and mutation must not be split; drop it before any plugin callback or
    /// side effect. A `USE` decision is evaluated at one point in time and drops
    /// the guard before its side effects. Only rules whose dimension scope
    /// includes the Overworld match.
    #[must_use]
    pub fn java_overworld_action_denied(
        &self,
        player: &Player,
        stack: &ItemStack,
        action: DenyActions,
    ) -> bool {
        if stack.is_empty() || !java_overworld_in_scope(player) {
            return false;
        }
        self.action_denied_in_dimension(stack, action, &Dimension::OVERWORLD)
    }

    /// Returns whether the held rules deny `action` for this Java player and
    /// stack in the player's current world dimension.
    ///
    /// Only Java players and rules whose dimension scope includes the player's
    /// current dimension match; Bedrock and simulated players are never denied.
    /// Empty stacks do not match. A rule without a base potion matches any
    /// contents; a rule naming a base potion matches only that effective named
    /// vanilla potion id. Keep this guard alive across a callback-free transfer
    /// when the decision and mutation must not be split; drop it before any
    /// plugin callback or side effect. A `USE` decision is evaluated at one point
    /// in time and drops the guard before its side effects.
    #[must_use]
    pub fn java_action_denied(
        &self,
        player: &Player,
        stack: &ItemStack,
        action: DenyActions,
    ) -> bool {
        if stack.is_empty() || !java_in_scope(player) {
            return false;
        }
        let world = player.world();
        self.action_denied_in_dimension(stack, action, &world.dimension)
    }

    fn action_denied_in_dimension(
        &self,
        stack: &ItemStack,
        action: DenyActions,
        dimension: &Dimension,
    ) -> bool {
        let base_potion_id = PotionContents::base_potion_id(stack);
        self.actions_for_in_dimension(stack.item.registry_key, base_potion_id, dimension)
            .contains(action)
    }

    /// Returns the union of declared action labels for every rule indexed by
    /// `item_key`, across all base potion constraints, whose dimension scope
    /// includes `dimension`.
    ///
    /// `item_key` accepts a plain or `minecraft:`-prefixed vanilla item key,
    /// matching registration; unknown or empty keys match nothing.
    #[must_use]
    pub fn item_actions_in_dimension(&self, item_key: &str, dimension: &Dimension) -> DenyActions {
        let item_key = item_key.strip_prefix("minecraft:").unwrap_or(item_key);
        let Some(index) = self.inner.by_item.get(item_key) else {
            return DenyActions::empty();
        };
        let mut actions = DenyActions::empty();
        for id in &index.any_potion {
            actions |= self.rule_actions_in_dimension(id, dimension);
        }
        for ids in index.by_potion.values() {
            for id in ids {
                actions |= self.rule_actions_in_dimension(id, dimension);
            }
        }
        actions
    }

    /// Returns the union of declared action labels matching the item, base
    /// potion, and explicit dimension.
    ///
    /// `item_key` accepts a plain or `minecraft:`-prefixed vanilla item key,
    /// matching registration; unknown or empty keys match nothing. A rule without
    /// a base potion matches any base potion; a rule naming one matches only that
    /// named vanilla potion id. Only rules whose dimension scope includes
    /// `dimension` match.
    #[must_use]
    pub fn actions_for_in_dimension(
        &self,
        item_key: &str,
        base_potion_id: Option<u8>,
        dimension: &Dimension,
    ) -> DenyActions {
        // Mirror the single optional namespace prefix stripped by
        // `Item::from_registry_key` during registration, without allocating.
        let item_key = item_key.strip_prefix("minecraft:").unwrap_or(item_key);
        let Some(index) = self.inner.by_item.get(item_key) else {
            return DenyActions::empty();
        };
        let mut actions = DenyActions::empty();
        for id in &index.any_potion {
            actions |= self.rule_actions_in_dimension(id, dimension);
        }
        if let Some(potion_id) = base_potion_id
            && let Some(ids) = index.by_potion.get(&potion_id)
        {
            for id in ids {
                actions |= self.rule_actions_in_dimension(id, dimension);
            }
        }
        actions
    }

    fn rule_actions_in_dimension(
        &self,
        id: &DenyRuleRegistrationId,
        dimension: &Dimension,
    ) -> DenyActions {
        self.inner
            .rules
            .get(id)
            .filter(|entry| entry.dimension_scope.matches(dimension))
            .map_or_else(DenyActions::empty, |entry| entry.actions)
    }
}

/// Keeps one declarative deny rule registered until dropped.
///
/// Dropping the lease removes only its own registration. A lease whose server or
/// registration is already gone is a no-op, so plugin store teardown does not
/// depend on ordering.
#[must_use = "dropping the lease unregisters the deny rule"]
pub struct DenyRuleLease {
    server: Weak<Server>,
    id: DenyRuleRegistrationId,
}

impl DenyRuleLease {
    pub fn new(server: &Arc<Server>, id: DenyRuleRegistrationId) -> Self {
        Self {
            server: Arc::downgrade(server),
            id,
        }
    }

    /// Returns the registration this lease keeps alive.
    #[must_use]
    pub const fn id(&self) -> DenyRuleRegistrationId {
        self.id
    }
}

impl Drop for DenyRuleLease {
    fn drop(&mut self) {
        if let Some(server) = self.server.upgrade() {
            let _ = server.unregister_deny_rule(self.id);
        }
    }
}

/// Matches one carried stack against registered [`DenyActions::LOGIN_CLEANUP`]
/// rules without running a guest callback.
///
/// Only rules whose dimension scope includes the Overworld match. A rule without
/// a base potion matches the item key alone. A rule naming a vanilla base potion
/// matches only the stack's effective named potion id; when that potion entry
/// exists but its stored type cannot be inspected, the result is
/// [`CarriedItemMatch::Uninspectable`] if a named-potion rule could apply, so
/// cleanup preserves and reports the stack instead of guessing. Empty stacks
/// never match.
#[must_use]
pub fn login_cleanup_match(server: &Server, stack: &ItemStack) -> CarriedItemMatch {
    if stack.is_empty() {
        return CarriedItemMatch::NoMatch;
    }
    let item_key = stack.item.registry_key;
    if server
        .deny_rule_actions(item_key, None)
        .contains(DenyActions::LOGIN_CLEANUP)
    {
        return CarriedItemMatch::Match;
    }
    if let Some(base_potion_id) = PotionContents::base_potion_id(stack) {
        if server
            .deny_rule_actions(item_key, Some(base_potion_id))
            .contains(DenyActions::LOGIN_CLEANUP)
        {
            return CarriedItemMatch::Match;
        }
        return CarriedItemMatch::NoMatch;
    }
    if PotionContents::has_uninspectable_potion_contents(stack)
        && server
            .deny_rule_item_actions(item_key)
            .contains(DenyActions::LOGIN_CLEANUP)
    {
        return CarriedItemMatch::Uninspectable;
    }
    CarriedItemMatch::NoMatch
}

/// Returns whether this player is in the Java Overworld scope of declarative
/// rules.
#[must_use]
pub fn java_overworld_in_scope(player: &Player) -> bool {
    java_in_scope(player) && player.world().dimension == Dimension::OVERWORLD
}

/// Returns whether this player is in the Java scope of declarative rules.
#[must_use]
pub fn java_in_scope(player: &Player) -> bool {
    matches!(player.client.as_ref(), ClientPlatform::Java(_))
}

/// Returns whether a registered rule denies `action` for this player and stack.
///
/// Only Java players in the Overworld and rules whose dimension scope includes
/// the Overworld are in scope; Bedrock, simulated, other-dimension players, and
/// rules scoped to other dimensions are never denied here. Empty stacks do not
/// match. A rule without a base potion matches any contents; a rule naming a
/// base potion matches only that effective named vanilla potion id.
pub fn java_overworld_action_denied(
    server: &Server,
    player: &Player,
    stack: &ItemStack,
    action: DenyActions,
) -> bool {
    if stack.is_empty() || !java_overworld_in_scope(player) {
        return false;
    }
    let rules = server.deny_rules_read();
    rules.java_overworld_action_denied(player, stack, action)
}

/// Returns whether a registered [`DenyActions::USE`] rule denies this stack's
/// Java right-click item use at the generic entry or post-consume decision
/// point in the player's current world dimension.
///
/// Applies to any vanilla item type, matching the canonical item key and the
/// stack's effective named vanilla base potion, if any, for rules whose
/// dimension scope includes the player's current dimension; canonical rules
/// default to Overworld-only. Only Java players are covered; Bedrock and
/// simulated players are never denied. Generic `USE` is checked at entry and
/// after `PlayerItemConsumeEvent` before preparation; later item-use steps,
/// including rule changes or hand mutations during fish or interact events for
/// non-potion items, are not rechecked. Drop the read guard before side effects
/// or plugin callbacks; a rule registered after this decision may apply to a
/// later check or the next action.
pub fn use_denied_in(rules: &DenyRuleReadGuard<'_>, player: &Player, stack: &ItemStack) -> bool {
    rules.java_action_denied(player, stack, DenyActions::USE)
}

/// Returns whether a registered [`DenyActions::USE`] rule denies this stack's
/// potion item use by a Java player at the guarded point in time in the
/// player's current world dimension.
///
/// Limited to the three vanilla potion item types (`potion`, `splash_potion`,
/// and `lingering_potion`) for the potion-only post-interact, active-drink,
/// throw, and water-to-mud routes. Rules whose dimension scope includes the
/// player's current dimension match; canonical rules default to Overworld-only.
/// Drop the read guard before side effects or plugin callbacks; a rule
/// registered after this decision may apply to a later check or the next
/// action.
pub fn potion_use_denied_in(
    rules: &DenyRuleReadGuard<'_>,
    player: &Player,
    stack: &ItemStack,
) -> bool {
    PotionContents::is_potion_item(stack) && use_denied_in(rules, player, stack)
}
