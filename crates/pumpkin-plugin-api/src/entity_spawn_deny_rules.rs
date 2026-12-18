//! Runtime-only registration of declarative entity spawn deny rules.
//!
//! [`register_rule`] takes an [`EntitySpawnDenyRule`] naming a vanilla entity
//! registry key, an optional vanilla dimension key, and one or more spawn-source
//! labels ([`SpawnSource`]). Rules are additive, in memory only, and indexed by
//! entity key and optional dimension. Registering a rule does not deny, remove,
//! scan, mutate, or cancel anything, and no spawn path or other gameplay route
//! consults the registry in this increment; existing guards are unchanged.
//!
//! Registration is synchronous and validates the complete rule before changing
//! the registry: the entity key must be a known vanilla entity key of at most
//! 128 UTF-8 bytes (plain or `minecraft:`-prefixed), the optional dimension must
//! be a known vanilla dimension key (plain or `minecraft:`-prefixed), and the
//! source list must be non-empty, duplicate-free, and at most five entries. Each
//! plugin store may hold at most 256 live registrations, and the server registry
//! holds at most 4096. Keep the returned [`EntitySpawnDenyRuleRegistration`]
//! alive while the rule should remain registered; dropping it removes only that
//! registration, and tearing down the plugin store removes retained
//! registrations too.

pub use crate::wit::pumpkin::plugin::entity_spawn_deny_rules::{
    EntitySpawnDenyRule, EntitySpawnDenyRuleRegistration, SpawnSource, register_rule,
};
