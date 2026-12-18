//! Runtime-only registration of declarative entity spawn deny rules.
//!
//! The guest submits one declarative rule per synchronous host call. The whole
//! rule is validated before the server registry changes, so a rejected call
//! installs nothing. Registered rules are additive, in memory only, and the
//! host consults them for all five spawn sources: `breeding` at generic paired
//! animal breeding and the villager birth path; `structure-generation` at
//! natural structure worldgen entity spawning, for root structure and template
//! entities queued by chunk generation (manual placement, saved entity loading,
//! other spawn routes, and nested passengers or riders queued during
//! finalization are unaffected); `curing` by zombie-villager curing, denying a
//! new cure before golden apple consumption and stopping an underway or saved
//! conversion without deleting the zombie or its equipment (stopping leaves
//! active effects untouched, including the Strength effect the cure applies,
//! because effect provenance is not tracked); `spawn-egg` for all three player
//! spawn-egg creation routes (water/lava use, direct mob creation by block use,
//! and entity use for offspring); and `dispenser` for dispenser spawn-egg
//! dispensing. Spawn-egg and dispenser checks match the exact entity from the
//! egg stack and the world's actual dimension before finalization, spawning, or
//! item decrement. Spawner and trial spawner configuration and other spawn
//! routes remain outside the registry or unchanged. Each decision is evaluated
//! at one point in time; a rule registered after that decision may apply to the
//! next spawn, and a registry read guard is not held across plugin callbacks,
//! finalization, spawning, effects, equipment changes, or decrement. The
//! returned host resource owns one registration; dropping the guest handle
//! deletes the resource and drops its lease, and plugin store teardown drops
//! retained handles too.

use pumpkin_core::plugin::{
    EntitySpawnDenyRule, EntitySpawnDenyRuleLease, EntitySpawnSources,
    MAX_ENTITY_SPAWN_DENY_RULE_DIMENSION_KEY_LEN, MAX_ENTITY_SPAWN_DENY_RULE_ENTITY_KEY_LEN,
    MAX_ENTITY_SPAWN_DENY_RULE_SOURCES,
};
use pumpkin_data::dimension::Dimension;
use pumpkin_data::entity::EntityType;
use wasmtime::component::Resource;

use crate::{
    RequireServer,
    pumpkin::plugin::entity_spawn_deny_rules::{
        EntitySpawnDenyRule as WitEntitySpawnDenyRule,
        EntitySpawnDenyRuleRegistration as WitEntitySpawnDenyRuleRegistration, Host,
        HostEntitySpawnDenyRuleRegistration, SpawnSource as WitSpawnSource,
    },
    state::PluginHostState,
};

struct EntitySpawnDenyRuleHandle {
    _lease: EntitySpawnDenyRuleLease,
}

impl Host for PluginHostState {
    fn register_rule(
        &mut self,
        rule: WitEntitySpawnDenyRule,
    ) -> wasmtime::Result<Result<Resource<WitEntitySpawnDenyRuleRegistration>, String>> {
        let rule = match parse_rule(&rule) {
            Ok(rule) => rule,
            Err(error) => return Ok(Err(error)),
        };
        let server = self.require_server()?.clone();
        let lease =
            match server.register_entity_spawn_deny_rule(self.entity_spawn_deny_rule_owner, rule) {
                Ok(lease) => lease,
                Err(error) => return Ok(Err(error.to_string())),
            };
        let resource = self
            .resource_table
            .push(EntitySpawnDenyRuleHandle { _lease: lease })?;
        Ok(Ok(Resource::new_own(resource.rep())))
    }
}

impl HostEntitySpawnDenyRuleRegistration for PluginHostState {
    fn drop(
        &mut self,
        resource: Resource<WitEntitySpawnDenyRuleRegistration>,
    ) -> wasmtime::Result<()> {
        self.resource_table
            .delete::<EntitySpawnDenyRuleHandle>(Resource::new_own(resource.rep()))?;
        Ok(())
    }
}

fn parse_rule(rule: &WitEntitySpawnDenyRule) -> Result<EntitySpawnDenyRule, String> {
    if rule.entity_key.is_empty()
        || rule.entity_key.len() > MAX_ENTITY_SPAWN_DENY_RULE_ENTITY_KEY_LEN
    {
        return Err(format!(
            "an entity spawn deny rule entity key must be 1 to {MAX_ENTITY_SPAWN_DENY_RULE_ENTITY_KEY_LEN} UTF-8 bytes"
        ));
    }
    let Some(entity) = EntityType::from_name(&rule.entity_key) else {
        return Err("unknown vanilla entity key".to_string());
    };
    if rule.sources.is_empty() {
        return Err("an entity spawn deny rule must include at least one spawn source".to_string());
    }
    if rule.sources.len() > MAX_ENTITY_SPAWN_DENY_RULE_SOURCES {
        return Err(format!(
            "an entity spawn deny rule may declare at most {MAX_ENTITY_SPAWN_DENY_RULE_SOURCES} spawn sources"
        ));
    }

    let mut sources = EntitySpawnSources::empty();
    for source in &rule.sources {
        let flag = source_flag(*source);
        if sources.contains(flag) {
            return Err("an entity spawn deny rule may not repeat a spawn source".to_string());
        }
        sources |= flag;
    }

    let dimension = match rule.dimension.as_deref() {
        Some(key) => Some(dimension_from_key(key)?),
        None => None,
    };
    EntitySpawnDenyRule::new(entity, dimension, sources).map_err(|error| error.to_string())
}

const fn source_flag(source: WitSpawnSource) -> EntitySpawnSources {
    match source {
        WitSpawnSource::StructureGeneration => EntitySpawnSources::STRUCTURE_GENERATION,
        WitSpawnSource::Breeding => EntitySpawnSources::BREEDING,
        WitSpawnSource::Curing => EntitySpawnSources::CURING,
        WitSpawnSource::SpawnEgg => EntitySpawnSources::SPAWN_EGG,
        WitSpawnSource::Dispenser => EntitySpawnSources::DISPENSER,
    }
}

fn dimension_from_key(key: &str) -> Result<&'static Dimension, String> {
    if key.is_empty() || key.len() > MAX_ENTITY_SPAWN_DENY_RULE_DIMENSION_KEY_LEN {
        return Err(format!(
            "an entity spawn deny rule dimension key must be 1 to {MAX_ENTITY_SPAWN_DENY_RULE_DIMENSION_KEY_LEN} UTF-8 bytes"
        ));
    }
    let prefixed;
    let dimension_key = if key.starts_with("minecraft:") {
        key
    } else {
        prefixed = format!("minecraft:{key}");
        prefixed.as_str()
    };
    Dimension::from_name(dimension_key).ok_or_else(|| "unknown vanilla dimension key".to_string())
}
