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
//! stored potion contents fails closed, preserving the stack instead of
//! guessing. Empty stacks never match.
//!
//! In this increment the Java Overworld writable-book edit/sign packet route
//! consults this registry: it validates the packet's exact source slot (hotbar
//! or off-hand), snapshots that slot, and atomically removes only that validated
//! snapshot's writable-book stack when a rule matches. The snapshot's storage
//! identity, equipment mapping, mutation generation, and stack contents are
//! verified under the same slot lock as the rule match and removal; a changed
//! slot is a conflict that removes nothing and resynchronizes the exact slot
//! instead of deleting a replacement stack. Removal runs before firing the edit
//! event; a removed stack is replaced with an empty stack (discarding all stack
//! data, including bundle contents), only that exact slot is synchronized
//! afterwards after the registry and inventory locks are released, and the edit
//! is cancelled. When no rule matches, the edit/sign event and replacement
//! proceed as before and the replacement is committed only while the pre-event
//! slot snapshot's storage identity, generation, and stack remain unchanged
//! under the slot lock, so a plugin callback's inventory change is never
//! overwritten. Other interaction routes are not covered, and no inventory scan
//! or host-side item list is used. The returned host resource owns one
//! registration; dropping the guest handle deletes the resource and drops its
//! lease, and plugin store teardown drops retained handles too. Existing item
//! deny-rule and entity spawn deny-rule registries are separate and unchanged.

use pumpkin_core::plugin::{
    MAX_REMOVE_ON_INTERACTION_RULE_ITEM_KEY_LEN, RemoveOnInteractionRule,
    RemoveOnInteractionRuleLease,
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
    state::PluginHostState,
};

struct RemoveOnInteractionRuleHandle {
    _lease: RemoveOnInteractionRuleLease,
}

impl Host for PluginHostState {
    fn register_rule(
        &mut self,
        rule: WitRemoveOnInteractionRule,
    ) -> wasmtime::Result<Result<Resource<WitRemoveOnInteractionRuleRegistration>, String>> {
        let rule = match parse_rule(&rule) {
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

fn parse_rule(rule: &WitRemoveOnInteractionRule) -> Result<RemoveOnInteractionRule, String> {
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
    RemoveOnInteractionRule::new(item, base_potion).map_err(|error| error.to_string())
}
