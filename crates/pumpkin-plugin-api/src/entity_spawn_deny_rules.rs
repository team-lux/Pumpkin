//! Runtime-only registration of declarative entity spawn deny rules.
//!
//! [`register_rule`] takes an [`EntitySpawnDenyRule`] naming a vanilla entity
//! registry key, an optional vanilla dimension key, and one or more spawn-source
//! labels ([`SpawnSource`]). Rules are additive, in memory only, and indexed by
//! entity key and optional dimension. The host consults registered rules
//! locally, with no guest callback, for all five spawn sources:
//! `structure-generation` only at natural structure worldgen entity spawning,
//! for root structure and template entities queued by chunk generation, using
//! the spawned entity's vanilla key and the world dimension (manual `/place`,
//! structure blocks, commands, plugins, and saved entity loading do not consult
//! the registry, and nested passengers or riders queued during finalization are
//! not separately checked); `breeding` at generic paired animal breeding and the
//! villager birth path, matching the resolved offspring or villager entity key
//! and world dimension before side effects; `curing` by zombie-villager curing:
//! a new cure is denied before golden apple consumption, and an underway or
//! saved conversion is stopped without deleting the zombie or its equipment;
//! stopping leaves active effects untouched, including the cure's Strength
//! effect, because effect provenance is not tracked; `spawn-egg` for all three
//! player spawn-egg creation routes (water/lava use, direct mob creation by
//! block use, and entity use for offspring), matching the exact entity resolved
//! from the egg stack and the world's actual dimension before finalizing the
//! mob, spawning, or decrementing the item stack; and `dispenser` for dispenser
//! spawn-egg dispensing, matching the exact entity resolved from the egg stack
//! and the world's actual dimension before finalizing the mob, spawning, or
//! decrementing the dispenser stack. A matching spawn-egg or dispenser rule
//! prevents the operation and leaves the item stack unchanged; no matching rule
//! leaves existing behavior unchanged. Spawner and trial spawner entity-type
//! configuration is not covered. Other spawn routes, such as naturally spawning
//! mob or trial spawners, commands, and plugin-created entities, remain outside
//! the registry. Registering a rule does not itself deny, remove, scan, mutate,
//! or cancel anything, and it runs no guest callback. Each decision is
//! evaluated at one point in time; a rule registered after that decision may
//! apply to the next action or spawn, and a registry read guard is not held
//! across plugin callbacks, finalization, spawning, effects, equipment changes,
//! or decrement. Existing spawn, event, banned-potion, and item deny-rule guards
//! are unchanged.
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
