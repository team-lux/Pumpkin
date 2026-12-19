//! Runtime-only registration of declarative item deny rules.
//!
//! The guest submits one declarative rule per synchronous host call. The whole
//! rule is validated before the server registry changes, so a rejected call
//! installs nothing. Registered rules are additive, in memory only, and the
//! host consults them locally, with no guest callback, for five actions only:
//! `use` for Java players in each dimension the rule's dimension scope includes
//! (canonical rules default to the Overworld scope) at right-click item-use
//! entry and after `PlayerItemConsumeEvent` before item preparation, for any
//! item type: entry checks the held stack, and the post-consume boundary checks
//! captured and current hand stacks and resyncs the hand when denied. For the
//! three vanilla potion item types (`potion`, `splash_potion`,
//! `lingering_potion`), `use` is also enforced in the same dimension scope at
//! the post-`PlayerInteractEvent` boundary before item use (clearing the active
//! hand and resyncing the hand), at active-use ticks and authoritative
//! active-drink completion, on splash and lingering throws before spawning or
//! decrementing, and for potion-specific water-to-mud use-on-block behavior after
//! ordinary block interaction; `player-pickup` on direct Java player item pickup
//! in each dimension the rule's scope includes (canonical rules default to the
//! Overworld scope); `craft` on Java player crafting outputs in each dimension
//! the rule's scope includes (canonical rules default to the Overworld scope);
//! `brew` on brewing stand outputs in each dimension the rule's scope includes;
//! and `login-cleanup` on Java player login carried-item cleanup in each
//! dimension the rule's scope includes (canonical rules default to the Overworld
//! scope). `use`, `player-pickup`, `craft`, and `login-cleanup` never run for
//! Bedrock or simulated players.
//! Generic `use` is partial: for non-potion items,
//! rule changes or hand mutations during `PlayerFishEvent` or
//! `PlayerInteractEvent` are not rechecked before item use. Each action decision
//! is evaluated at one point in time; a rule registered after that decision may
//! apply to a later check or the next action, and a read guard is not held across
//! a plugin callback. Other actions and item-use routes remain data only,
//! including use-on-block for other items, use-on-entity, active-use ticks and
//! completion for non-potion items, attacks, book editing, and bundle active-use
//! or selection interactions. Dispensers, creative slots, and continuous
//! inventory scanning are not covered. The returned host resource owns one
//! registration; dropping the guest handle deletes the resource and drops its
//! lease, and plugin store teardown drops retained handles too. The separate
//! `deny-rules-with-dimension-scope` interface in the opt-in
//! `plugin-with-rule-dimension-scope` world accepts an explicit `overworld` or
//! `all-dimensions` scope and shares this registry, owner, limits, and canonical
//! handle. The item-use, login carried-item cleanup, crafting output, direct
//! player pickup, and brewing stand output guards honor that scope, so canonical
//! and explicit `overworld` rules apply only in the Overworld while
//! `all-dimensions` rules apply in every dimension.

use pumpkin_core::plugin::{
    DenyActions, DenyRule, DenyRuleLease, MAX_DENY_RULE_ACTIONS, MAX_DENY_RULE_ITEM_KEY_LEN,
    RuleDimensionScope,
};
use pumpkin_data::item::Item;
use pumpkin_data::potion::Potion;
use wasmtime::component::Resource;

use crate::{
    RequireServer,
    pumpkin::plugin::{
        deny_rules::{
            DenyAction as WitDenyAction, DenyRule as WitDenyRule,
            DenyRuleRegistration as WitDenyRuleRegistration, Host, HostDenyRuleRegistration,
        },
        potions::PotionType as WitPotionType,
    },
    scoped_item_rule_bindings::pumpkin::plugin::deny_rules_with_dimension_scope::{
        Host as ScopedHost, RuleDimensionScope as WitRuleDimensionScope,
    },
    state::PluginHostState,
};

struct DenyRuleHandle {
    _lease: DenyRuleLease,
}

impl PluginHostState {
    fn register_deny_rule(
        &mut self,
        rule: WitDenyRule,
        dimension_scope: RuleDimensionScope,
    ) -> wasmtime::Result<Result<Resource<WitDenyRuleRegistration>, String>> {
        let rule = match parse_rule(&rule, dimension_scope) {
            Ok(rule) => rule,
            Err(error) => return Ok(Err(error)),
        };
        let server = self.require_server()?.clone();
        let lease = match server.register_deny_rule(self.deny_rule_owner, rule) {
            Ok(lease) => lease,
            Err(error) => return Ok(Err(error.to_string())),
        };
        let resource = self.resource_table.push(DenyRuleHandle { _lease: lease })?;
        Ok(Ok(Resource::new_own(resource.rep())))
    }
}

impl Host for PluginHostState {
    fn register_rule(
        &mut self,
        rule: WitDenyRule,
    ) -> wasmtime::Result<Result<Resource<WitDenyRuleRegistration>, String>> {
        self.register_deny_rule(rule, RuleDimensionScope::OVERWORLD)
    }
}

impl ScopedHost for PluginHostState {
    fn register_rule(
        &mut self,
        rule: WitDenyRule,
        dimension_scope: WitRuleDimensionScope,
    ) -> wasmtime::Result<Result<Resource<WitDenyRuleRegistration>, String>> {
        self.register_deny_rule(rule, dimension_scope_from_wit(dimension_scope))
    }
}

impl HostDenyRuleRegistration for PluginHostState {
    fn drop(&mut self, resource: Resource<WitDenyRuleRegistration>) -> wasmtime::Result<()> {
        self.resource_table
            .delete::<DenyRuleHandle>(Resource::new_own(resource.rep()))?;
        Ok(())
    }
}

fn parse_rule(rule: &WitDenyRule, dimension_scope: RuleDimensionScope) -> Result<DenyRule, String> {
    if rule.item_key.is_empty() || rule.item_key.len() > MAX_DENY_RULE_ITEM_KEY_LEN {
        return Err(format!(
            "a deny rule item key must be 1 to {MAX_DENY_RULE_ITEM_KEY_LEN} UTF-8 bytes"
        ));
    }
    let Some(item) = Item::from_registry_key(&rule.item_key) else {
        return Err("unknown vanilla item key".to_string());
    };
    if rule.actions.is_empty() {
        return Err("a deny rule must include at least one action".to_string());
    }
    if rule.actions.len() > MAX_DENY_RULE_ACTIONS {
        return Err(format!(
            "a deny rule may declare at most {MAX_DENY_RULE_ACTIONS} actions"
        ));
    }

    let mut actions = DenyActions::empty();
    for action in &rule.actions {
        let flag = action_flag(*action);
        if actions.contains(flag) {
            return Err("a deny rule may not repeat an action".to_string());
        }
        actions |= flag;
    }

    let base_potion = rule
        .base_potion
        .as_ref()
        .map(|potion| potion_from_wit(*potion));
    DenyRule::new_with_dimension_scope(item, base_potion, actions, dimension_scope)
        .map_err(|error| error.to_string())
}

const fn dimension_scope_from_wit(scope: WitRuleDimensionScope) -> RuleDimensionScope {
    match scope {
        WitRuleDimensionScope::Overworld => RuleDimensionScope::OVERWORLD,
        WitRuleDimensionScope::AllDimensions => RuleDimensionScope::AllDimensions,
    }
}

const fn action_flag(action: WitDenyAction) -> DenyActions {
    match action {
        WitDenyAction::Use => DenyActions::USE,
        WitDenyAction::PlayerPickup => DenyActions::PLAYER_PICKUP,
        WitDenyAction::Craft => DenyActions::CRAFT,
        WitDenyAction::Brew => DenyActions::BREW,
        WitDenyAction::LoginCleanup => DenyActions::LOGIN_CLEANUP,
    }
}

pub(crate) const fn potion_from_wit(potion: WitPotionType) -> &'static Potion {
    match potion {
        WitPotionType::Water => &Potion::WATER,
        WitPotionType::Mundane => &Potion::MUNDANE,
        WitPotionType::Thick => &Potion::THICK,
        WitPotionType::Awkward => &Potion::AWKWARD,
        WitPotionType::NightVision => &Potion::NIGHT_VISION,
        WitPotionType::LongNightVision => &Potion::LONG_NIGHT_VISION,
        WitPotionType::Invisibility => &Potion::INVISIBILITY,
        WitPotionType::LongInvisibility => &Potion::LONG_INVISIBILITY,
        WitPotionType::Leaping => &Potion::LEAPING,
        WitPotionType::LongLeaping => &Potion::LONG_LEAPING,
        WitPotionType::StrongLeaping => &Potion::STRONG_LEAPING,
        WitPotionType::FireResistance => &Potion::FIRE_RESISTANCE,
        WitPotionType::LongFireResistance => &Potion::LONG_FIRE_RESISTANCE,
        WitPotionType::Swiftness => &Potion::SWIFTNESS,
        WitPotionType::LongSwiftness => &Potion::LONG_SWIFTNESS,
        WitPotionType::StrongSwiftness => &Potion::STRONG_SWIFTNESS,
        WitPotionType::Slowness => &Potion::SLOWNESS,
        WitPotionType::LongSlowness => &Potion::LONG_SLOWNESS,
        WitPotionType::StrongSlowness => &Potion::STRONG_SLOWNESS,
        WitPotionType::TurtleMaster => &Potion::TURTLE_MASTER,
        WitPotionType::LongTurtleMaster => &Potion::LONG_TURTLE_MASTER,
        WitPotionType::StrongTurtleMaster => &Potion::STRONG_TURTLE_MASTER,
        WitPotionType::WaterBreathing => &Potion::WATER_BREATHING,
        WitPotionType::LongWaterBreathing => &Potion::LONG_WATER_BREATHING,
        WitPotionType::Healing => &Potion::HEALING,
        WitPotionType::StrongHealing => &Potion::STRONG_HEALING,
        WitPotionType::Harming => &Potion::HARMING,
        WitPotionType::StrongHarming => &Potion::STRONG_HARMING,
        WitPotionType::Poison => &Potion::POISON,
        WitPotionType::LongPoison => &Potion::LONG_POISON,
        WitPotionType::StrongPoison => &Potion::STRONG_POISON,
        WitPotionType::Regeneration => &Potion::REGENERATION,
        WitPotionType::LongRegeneration => &Potion::LONG_REGENERATION,
        WitPotionType::StrongRegeneration => &Potion::STRONG_REGENERATION,
        WitPotionType::Strength => &Potion::STRENGTH,
        WitPotionType::LongStrength => &Potion::LONG_STRENGTH,
        WitPotionType::StrongStrength => &Potion::STRONG_STRENGTH,
        WitPotionType::Weakness => &Potion::WEAKNESS,
        WitPotionType::LongWeakness => &Potion::LONG_WEAKNESS,
        WitPotionType::Luck => &Potion::LUCK,
        WitPotionType::SlowFalling => &Potion::SLOW_FALLING,
        WitPotionType::LongSlowFalling => &Potion::LONG_SLOW_FALLING,
        WitPotionType::WindCharged => &Potion::WIND_CHARGED,
        WitPotionType::Weaving => &Potion::WEAVING,
        WitPotionType::Oozing => &Potion::OOZING,
        WitPotionType::Infested => &Potion::INFESTED,
        WitPotionType::Freezing => &Potion::FREEZING,
        WitPotionType::LongFreezing => &Potion::LONG_FREEZING,
    }
}
