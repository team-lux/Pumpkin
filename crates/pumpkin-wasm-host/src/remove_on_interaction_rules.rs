//! Runtime-only registration of declarative remove-on-interaction rules.
//!
//! The guest submits one declarative rule per synchronous host call. The whole
//! rule is validated before the server registry changes, so a rejected call
//! installs nothing. Registered rules are additive, in memory only, and indexed
//! by exact item key and optional named vanilla base potion. Matching mirrors
//! item deny rules: a rule without a base potion matches any stack with that
//! exact item key; a named-potion rule matches only that effective named vanilla
//! base potion id; custom-effect contents without a named potion id do not
//! match; and a named-potion rule that could apply to a stack with uninspectable
//! stored potion contents preserves the stack rather than guessing or deleting
//! it, so the covered routes proceed with the interaction as if no rule
//! matched. Empty stacks never match.
//!
//! In this increment Java packet routes consult this registry in the Java
//! player's current dimension: the writable-book edit/sign route, the use-item
//! packet route (right-click air/item use), the use-item-on packet route
//! (right-click block use with the packet hand), the interact packet route
//! (entity Interact/InteractAt with the packet hand, Attack with the selected
//! main hand), the attack packet route (selected main hand), started and
//! finished digging (selected main hand), and spear jab (selected main hand).
//! The writable-book
//! route validates the packet's exact source slot (hotbar or off-hand),
//! snapshots that slot, and atomically removes only that validated snapshot's
//! writable-book stack when a rule matches. Removal runs before firing the edit
//! event and cancels the edit. The use-item packet route resolves the exact
//! entry hand slot once (selected hotbar slot or fixed off-hand slot), snapshots
//! it, and atomically removes only that validated snapshot's whole stack when a
//! rule matches; removal runs before the existing banned-potion and deny guards,
//! consume/interact callbacks, statistics, active-hand preparation, and item
//! effects, cancels any active hand use owned by that exact removed snapshot
//! state, synchronizes only that exact slot, and stops the interaction. The
//! other routes take an exact hand snapshot, validate target reach and hand
//! where the packet carries them, remove before their interaction callbacks,
//! statistics, or effects, synchronize only that exact slot, and cancel the
//! click; use-item-on also resynchronizes the clicked and adjacent blocks, and
//! started and finished digging resynchronize the clicked block, acknowledge the
//! sequence, and clear active normal and delayed mining with stop break
//! animations and resynchronized stopped target blocks; finished digging
//! validates its block, break speed, and mining rules, and the current target
//! outside creative, before removal, so creative finished digging cannot break
//! while holding a matched stack. A one-shot cancelled-position marker also
//! rejects the next matching creative finish for the cancelled world position
//! without changing ordinary creative digging. Guards add no game-mode gate,
//! so creative and
//! spectator paths that
//! reach the interaction are covered; existing spectator menu and camera paths
//! are guarded before they run, while handlers that already return early for
//! spectators before validation (attack packet and spear jab) keep that no-op.
//! Cancelling does not swing the hand, open a screen, or transfer items;
//! arm-swing animation packets, inventory and container clicks or transfers,
//! creative slot changes, dropping, pickup, crafting, sign editing, bundle
//! selection, and mid-active-use transitions remain uncovered. In every route
//! the snapshot's storage identity, equipment mapping, mutation generation, and
//! stack contents are verified under the same slot lock as the rule match and
//! removal; a changed slot is a conflict that removes nothing, stops that
//! interaction, and resynchronizes the exact slot instead of deleting a
//! replacement stack, and a later selected-slot change cannot redirect removal
//! or synchronization. Removed stacks are replaced with an empty stack
//! (discarding all stack data, including bundle contents), with no guest
//! callback or client synchronization under the registry, active-use, or
//! inventory locks; only that exact slot is synchronized afterwards. When no
//! rule matches, existing behavior proceeds as before, with the edit/sign
//! replacement committed only while the pre-event slot snapshot's storage
//! identity, generation, and stack remain unchanged under the slot lock, so a
//! plugin callback's inventory change is never overwritten. No inventory scan or
//! host-side item list is used. The returned host resource owns one
//! registration; dropping the guest handle deletes the resource and drops its
//! lease, and plugin store teardown drops retained handles too. The separate
//! `remove-on-interaction-rules-with-dimension-scope` interface in the opt-in
//! `plugin-with-rule-dimension-scope` world accepts an explicit `overworld` or
//! `all-dimensions` scope and shares this registry, owner, limits, and canonical
//! handle. Covered routes honor that scope in the Java player's current
//! dimension, so canonical and explicit `overworld` rules apply only in the
//! Overworld while `all-dimensions` rules apply in every dimension; only Java
//! players are matched, and Bedrock and simulated players are never matched.
//! Existing item deny-rule and entity spawn deny-rule registries are separate
//! and unchanged.

use pumpkin_core::plugin::{
    MAX_REMOVE_ON_INTERACTION_RULE_ITEM_KEY_LEN, RemoveOnInteractionRule,
    RemoveOnInteractionRuleLease, RuleDimensionScope,
};
use pumpkin_data::item::Item;
use wasmtime::component::Resource;

use crate::{
    RequireServer,
    deny_rules::potion_from_wit,
    pumpkin::plugin::remove_on_interaction_rules::{
        Host, HostRemoveOnInteractionRuleRegistration,
        RemoveOnInteractionRule as WitRemoveOnInteractionRule,
        RemoveOnInteractionRuleRegistration as WitRemoveOnInteractionRuleRegistration,
    },
    scoped_item_rule_bindings::pumpkin::plugin::remove_on_interaction_rules_with_dimension_scope::{
        Host as ScopedHost, RuleDimensionScope as WitRuleDimensionScope,
    },
    state::PluginHostState,
};

struct RemoveOnInteractionRuleHandle {
    _lease: RemoveOnInteractionRuleLease,
}

impl PluginHostState {
    fn register_remove_on_interaction_rule(
        &mut self,
        rule: WitRemoveOnInteractionRule,
        dimension_scope: RuleDimensionScope,
    ) -> wasmtime::Result<Result<Resource<WitRemoveOnInteractionRuleRegistration>, String>> {
        let rule = match parse_rule(&rule, dimension_scope) {
            Ok(rule) => rule,
            Err(error) => return Ok(Err(error)),
        };
        let server = self.require_server()?.clone();
        let lease = match server
            .register_remove_on_interaction_rule(self.remove_on_interaction_rule_owner, rule)
        {
            Ok(lease) => lease,
            Err(error) => return Ok(Err(error.to_string())),
        };
        let resource = self
            .resource_table
            .push(RemoveOnInteractionRuleHandle { _lease: lease })?;
        Ok(Ok(Resource::new_own(resource.rep())))
    }
}

impl Host for PluginHostState {
    fn register_rule(
        &mut self,
        rule: WitRemoveOnInteractionRule,
    ) -> wasmtime::Result<Result<Resource<WitRemoveOnInteractionRuleRegistration>, String>> {
        self.register_remove_on_interaction_rule(rule, RuleDimensionScope::OVERWORLD)
    }
}

impl ScopedHost for PluginHostState {
    fn register_rule(
        &mut self,
        rule: WitRemoveOnInteractionRule,
        dimension_scope: WitRuleDimensionScope,
    ) -> wasmtime::Result<Result<Resource<WitRemoveOnInteractionRuleRegistration>, String>> {
        self.register_remove_on_interaction_rule(rule, dimension_scope_from_wit(dimension_scope))
    }
}

impl HostRemoveOnInteractionRuleRegistration for PluginHostState {
    fn drop(
        &mut self,
        resource: Resource<WitRemoveOnInteractionRuleRegistration>,
    ) -> wasmtime::Result<()> {
        self.resource_table
            .delete::<RemoveOnInteractionRuleHandle>(Resource::new_own(resource.rep()))?;
        Ok(())
    }
}

fn parse_rule(
    rule: &WitRemoveOnInteractionRule,
    dimension_scope: RuleDimensionScope,
) -> Result<RemoveOnInteractionRule, String> {
    if rule.item_key.is_empty() || rule.item_key.len() > MAX_REMOVE_ON_INTERACTION_RULE_ITEM_KEY_LEN
    {
        return Err(format!(
            "a remove-on-interaction rule item key must be 1 to {MAX_REMOVE_ON_INTERACTION_RULE_ITEM_KEY_LEN} UTF-8 bytes"
        ));
    }
    let Some(item) = Item::from_registry_key(&rule.item_key) else {
        return Err("unknown vanilla item key".to_string());
    };
    let base_potion = rule
        .base_potion
        .as_ref()
        .map(|potion| potion_from_wit(*potion));
    RemoveOnInteractionRule::new_with_dimension_scope(item, base_potion, dimension_scope)
        .map_err(|error| error.to_string())
}

const fn dimension_scope_from_wit(scope: WitRuleDimensionScope) -> RuleDimensionScope {
    match scope {
        WitRuleDimensionScope::Overworld => RuleDimensionScope::OVERWORLD,
        WitRuleDimensionScope::AllDimensions => RuleDimensionScope::AllDimensions,
    }
}
