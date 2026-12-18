//! Runtime-only plugin registrations of declarative entity spawn deny rules.
//!
//! Rules are additive data entries indexed by a canonical vanilla entity key
//! and an optional vanilla dimension. Each registration is owned by the plugin
//! store that created it through an [`EntitySpawnDenyRuleOwnerId`]. An
//! [`EntitySpawnDenyRuleLease`] removes only its own registration on drop;
//! because plugin store teardown drops retained host resources, it also removes
//! every rule that store left behind. Nothing here is persisted.
//!
//! [`EntitySpawnSources::BREEDING`] is enforced at two paired-breeding entry
//! points: `BreedGoal::breed` for generic animal breeding and the villager
//! birth path before either parent's food is consumed, a bed is reserved, ages
//! change, or a child is created or spawned. Both perform a point-in-time
//! lookup that releases the registry read lock before breeding side effects or
//! plugin callbacks. [`EntitySpawnSources::STRUCTURE_GENERATION`] is enforced
//! only at natural structure worldgen entity spawning: root structure and
//! template entities queued by chunk generation are checked by canonical entity
//! key and world dimension before they are created, finalized, or added to the
//! world. Manual `/place`, structure blocks, commands, plugins, and saved
//! entity loading do not consult this registry, and nested passengers or riders
//! queued by `finalize_spawn` are not separately checked.
//! [`EntitySpawnSources::CURING`] is enforced by the zombie villager curing
//! guard: a new cure is denied before golden apple consumption, and an underway
//! or saved conversion is stopped without deleting the zombie or its equipment.
//! Stopping leaves active effects untouched, including the Strength effect the
//! cure applies, because effect provenance is not tracked. Curing checks are
//! point-in-time queries that drop the registry lock before effects, equipment
//! changes, or plugin callbacks. The player spawn-egg
//! creation routes (`EntitySpawnSources::SPAWN_EGG`) and dispenser spawn-egg
//! dispensing (`EntitySpawnSources::DISPENSER`) consult this registry before
//! finalizing a mob, spawning, or decrementing an item stack; spawn-egg
//! configuration of a mob spawner or trial spawner is not covered. Other spawn
//! routes (including downstream egg laying or hatching) do not consult the
//! registry. Registration is synchronous and callback-free, and existing guards
//! are unchanged; a registry read lock is not held across plugin callbacks or
//! after a decision is returned.

use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak};

use bitflags::bitflags;
use pumpkin_data::dimension::Dimension;
use pumpkin_data::entity::EntityType;
use rustc_hash::{FxHashMap, FxHashSet};
use thiserror::Error;

use crate::server::Server;
use crate::world::World;

/// Maximum UTF-8 byte length of an entity spawn deny rule's entity key.
pub const MAX_ENTITY_SPAWN_DENY_RULE_ENTITY_KEY_LEN: usize = 128;
/// Maximum UTF-8 byte length of an entity spawn deny rule's dimension key.
pub const MAX_ENTITY_SPAWN_DENY_RULE_DIMENSION_KEY_LEN: usize = 128;
/// Maximum number of spawn sources one entity spawn deny rule may declare.
pub const MAX_ENTITY_SPAWN_DENY_RULE_SOURCES: usize = 5;
/// Maximum number of live entity spawn deny rules one plugin store may own.
pub const MAX_ENTITY_SPAWN_DENY_RULES_PER_STORE: usize = 256;
/// Maximum number of live entity spawn deny rules across the server registry.
pub const MAX_ENTITY_SPAWN_DENY_RULES: usize = 4096;

bitflags! {
    /// Spawn-source labels attached to an entity spawn deny rule.
    ///
    /// [`Self::BREEDING`] is enforced at paired-breeding entry points,
    /// [`Self::STRUCTURE_GENERATION`] at natural structure worldgen entity
    /// spawning, [`Self::CURING`] by the zombie villager curing guard,
    /// [`Self::SPAWN_EGG`] for all three player spawn-egg creation routes, and
    /// [`Self::DISPENSER`] for dispenser spawn-egg dispensing; spawn-egg
    /// configuration of a mob spawner or trial spawner is not covered.
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
    pub struct EntitySpawnSources: u8 {
        /// Natural structure worldgen entity spawning.
        const STRUCTURE_GENERATION = 1 << 0;
        /// Offspring from breeding.
        const BREEDING = 1 << 1;
        /// Curing a zombie villager into a villager. Enforced by the zombie
        /// villager curing guard.
        const CURING = 1 << 2;
        /// A spawn egg used by a player. Enforced by all three player spawn-egg
        /// creation routes; spawner and trial spawner configuration is not
        /// covered.
        const SPAWN_EGG = 1 << 3;
        /// A dispenser dispensing a spawn egg or spawning a creature. Enforced
        /// for dispenser spawn-egg dispensing.
        const DISPENSER = 1 << 4;
    }
}

/// Identifies the plugin store that owns an entity spawn deny rule registration.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct EntitySpawnDenyRuleOwnerId(u64);

impl EntitySpawnDenyRuleOwnerId {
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

/// Identifies one entity spawn deny rule registration across the server registry.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct EntitySpawnDenyRuleRegistrationId(u64);

/// A failure to construct a declarative entity spawn deny rule.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum EntitySpawnDenyRuleError {
    /// No spawn source was listed.
    #[error("an entity spawn deny rule must include at least one spawn source")]
    EmptySources,
    /// The canonical entity key is empty or too long.
    #[error(
        "an entity spawn deny rule entity key must be 1 to {MAX_ENTITY_SPAWN_DENY_RULE_ENTITY_KEY_LEN} UTF-8 bytes"
    )]
    InvalidEntityKeyLength,
    /// The canonical dimension key is empty or too long.
    #[error(
        "an entity spawn deny rule dimension key must be 1 to {MAX_ENTITY_SPAWN_DENY_RULE_DIMENSION_KEY_LEN} UTF-8 bytes"
    )]
    InvalidDimensionKeyLength,
}

/// A validated declarative entity spawn deny rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntitySpawnDenyRule {
    entity_key: &'static str,
    dimension_id: Option<u8>,
    sources: EntitySpawnSources,
}

impl EntitySpawnDenyRule {
    /// Builds a rule for a vanilla entity and an optional vanilla dimension.
    ///
    /// The source set must not be empty. The stored entity key is the entity
    /// registry's canonical key; the entity and dimension values come from the
    /// generated vanilla registries, so an unknown entity or dimension cannot
    /// reach this constructor.
    pub fn new(
        entity: &'static EntityType,
        dimension: Option<&'static Dimension>,
        sources: EntitySpawnSources,
    ) -> Result<Self, EntitySpawnDenyRuleError> {
        let entity_key = entity.resource_name;
        if entity_key.is_empty() || entity_key.len() > MAX_ENTITY_SPAWN_DENY_RULE_ENTITY_KEY_LEN {
            return Err(EntitySpawnDenyRuleError::InvalidEntityKeyLength);
        }
        if let Some(dimension) = dimension {
            let dimension_key = dimension.minecraft_name;
            if dimension_key.is_empty()
                || dimension_key.len() > MAX_ENTITY_SPAWN_DENY_RULE_DIMENSION_KEY_LEN
            {
                return Err(EntitySpawnDenyRuleError::InvalidDimensionKeyLength);
            }
        }
        if sources.is_empty() {
            return Err(EntitySpawnDenyRuleError::EmptySources);
        }
        Ok(Self {
            entity_key,
            dimension_id: dimension.map(|dimension| dimension.id),
            sources,
        })
    }

    /// Returns the canonical vanilla entity registry key this rule is indexed by.
    #[must_use]
    pub const fn entity_key(&self) -> &'static str {
        self.entity_key
    }

    /// Returns the vanilla dimension id this rule constrains, if any.
    #[must_use]
    pub const fn dimension_id(&self) -> Option<u8> {
        self.dimension_id
    }

    /// Returns the spawn-source labels this rule declares.
    #[must_use]
    pub const fn sources(&self) -> EntitySpawnSources {
        self.sources
    }
}

/// A failure to register an entity spawn deny rule in the server registry.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum EntitySpawnDenyRuleRegistrationError {
    /// The plugin store already owns its maximum number of live rules.
    #[error("entity spawn deny rule limit for this plugin store reached (limit {limit})")]
    StoreLimitReached {
        /// The per-store limit that was reached.
        limit: usize,
    },
    /// The server registry already holds its maximum number of live rules.
    #[error("server entity spawn deny rule registry is full (limit {limit})")]
    RegistryFull {
        /// The registry-wide limit that was reached.
        limit: usize,
    },
}

#[derive(Clone, Copy)]
struct RuleEntry {
    entity_key: &'static str,
    dimension_id: Option<u8>,
    owner: EntitySpawnDenyRuleOwnerId,
    sources: EntitySpawnSources,
}

#[derive(Default)]
struct SourceIndex {
    any_dimension: FxHashSet<EntitySpawnDenyRuleRegistrationId>,
    by_dimension: FxHashMap<u8, FxHashSet<EntitySpawnDenyRuleRegistrationId>>,
}

#[derive(Default)]
struct Inner {
    next_id: u64,
    rules: FxHashMap<EntitySpawnDenyRuleRegistrationId, RuleEntry>,
    by_entity: FxHashMap<&'static str, SourceIndex>,
    owner_counts: FxHashMap<EntitySpawnDenyRuleOwnerId, usize>,
}

/// Server-owned registry of plugin-declared entity spawn deny rules.
///
/// The registry is in memory only. All five [`EntitySpawnSources`] labels are
/// enforced at the entry points noted in the module docs.
#[derive(Default)]
pub struct EntitySpawnDenyRuleRegistry {
    inner: RwLock<Inner>,
}

impl EntitySpawnDenyRuleRegistry {
    /// Adds one validated rule under its owner, enforcing per-store and server bounds.
    ///
    /// All checks happen before any mutation, under one write lock.
    pub fn register(
        &self,
        owner: EntitySpawnDenyRuleOwnerId,
        rule: EntitySpawnDenyRule,
    ) -> Result<EntitySpawnDenyRuleRegistrationId, EntitySpawnDenyRuleRegistrationError> {
        let mut inner = self.lock_write();
        if inner.rules.len() >= MAX_ENTITY_SPAWN_DENY_RULES {
            return Err(EntitySpawnDenyRuleRegistrationError::RegistryFull {
                limit: MAX_ENTITY_SPAWN_DENY_RULES,
            });
        }
        let owner_count = inner.owner_counts.get(&owner).copied().unwrap_or(0);
        if owner_count >= MAX_ENTITY_SPAWN_DENY_RULES_PER_STORE {
            return Err(EntitySpawnDenyRuleRegistrationError::StoreLimitReached {
                limit: MAX_ENTITY_SPAWN_DENY_RULES_PER_STORE,
            });
        }

        let id = EntitySpawnDenyRuleRegistrationId(inner.next_id);
        inner.next_id += 1;
        inner.rules.insert(
            id,
            RuleEntry {
                entity_key: rule.entity_key,
                dimension_id: rule.dimension_id,
                owner,
                sources: rule.sources,
            },
        );
        let index = inner.by_entity.entry(rule.entity_key).or_default();
        match rule.dimension_id {
            Some(dimension_id) => {
                index
                    .by_dimension
                    .entry(dimension_id)
                    .or_default()
                    .insert(id);
            }
            None => {
                index.any_dimension.insert(id);
            }
        }
        *inner.owner_counts.entry(owner).or_insert(0) += 1;
        Ok(id)
    }

    /// Removes a registration by id. Returns whether it existed.
    #[must_use]
    pub fn unregister(&self, id: EntitySpawnDenyRuleRegistrationId) -> bool {
        let mut inner = self.lock_write();
        let Some(entry) = inner.rules.remove(&id) else {
            return false;
        };

        let remove_entity = if let Some(index) = inner.by_entity.get_mut(entry.entity_key) {
            let mut remove_dimension = None;
            match entry.dimension_id {
                Some(dimension_id) => {
                    let empty = index
                        .by_dimension
                        .get_mut(&dimension_id)
                        .is_some_and(|ids| {
                            ids.remove(&id);
                            ids.is_empty()
                        });
                    if empty {
                        remove_dimension = Some(dimension_id);
                    }
                }
                None => {
                    index.any_dimension.remove(&id);
                }
            }
            if let Some(dimension_id) = remove_dimension {
                index.by_dimension.remove(&dimension_id);
            }
            index.any_dimension.is_empty() && index.by_dimension.is_empty()
        } else {
            false
        };
        if remove_entity {
            inner.by_entity.remove(entry.entity_key);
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

    /// Returns the union of declared spawn sources for every rule indexed by
    /// `entity_key`, across all dimension constraints.
    ///
    /// `entity_key` accepts the same plain or `minecraft:`-prefixed form as
    /// [`Self::sources_for`].
    #[must_use]
    pub fn entity_sources(&self, entity_key: &str) -> EntitySpawnSources {
        let entity_key = entity_key.strip_prefix("minecraft:").unwrap_or(entity_key);
        let inner = self.lock_read();
        let Some(index) = inner.by_entity.get(entity_key) else {
            return EntitySpawnSources::empty();
        };
        let mut sources = EntitySpawnSources::empty();
        for id in &index.any_dimension {
            if let Some(entry) = inner.rules.get(id) {
                sources |= entry.sources;
            }
        }
        for ids in index.by_dimension.values() {
            for id in ids {
                if let Some(entry) = inner.rules.get(id) {
                    sources |= entry.sources;
                }
            }
        }
        sources
    }

    /// Returns the union of declared spawn sources matching the entity and dimension.
    ///
    /// `entity_key` accepts a plain or `minecraft:`-prefixed vanilla entity key,
    /// matching registration; unknown or empty keys match nothing. A rule without
    /// a dimension matches any dimension; a rule naming one matches only that
    /// dimension. A missing lookup dimension matches only unconstrained rules.
    /// The read lock is released before returning, so callers do not hold it
    /// across finalization, spawning, item decrement, or plugin callbacks.
    #[must_use]
    pub fn sources_for(
        &self,
        entity_key: &str,
        dimension: Option<&Dimension>,
    ) -> EntitySpawnSources {
        let entity_key = entity_key.strip_prefix("minecraft:").unwrap_or(entity_key);
        let inner = self.lock_read();
        let Some(index) = inner.by_entity.get(entity_key) else {
            return EntitySpawnSources::empty();
        };
        let mut sources = EntitySpawnSources::empty();
        for id in &index.any_dimension {
            if let Some(entry) = inner.rules.get(id) {
                sources |= entry.sources;
            }
        }
        if let Some(dimension) = dimension
            && let Some(ids) = index.by_dimension.get(&dimension.id)
        {
            for id in ids {
                if let Some(entry) = inner.rules.get(id) {
                    sources |= entry.sources;
                }
            }
        }
        sources
    }

    /// Returns whether no entity spawn deny rule is currently registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock_read().rules.is_empty()
    }

    fn lock_write(&self) -> RwLockWriteGuard<'_, Inner> {
        self.inner.write().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_read(&self) -> RwLockReadGuard<'_, Inner> {
        self.inner.read().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Returns whether a registered entity spawn deny rule denies the
/// [`EntitySpawnSources::BREEDING`] source for `entity` in `dimension`.
///
/// This is a point-in-time query: the registry read lock is released before it
/// returns, so callers can deny breeding before side effects or plugin
/// callbacks. A rule registered after the lookup may apply to the next breeding
/// attempt.
#[must_use]
pub(crate) fn breeding_denied_in(
    server: &Server,
    entity: &EntityType,
    dimension: &Dimension,
) -> bool {
    server
        .entity_spawn_deny_sources(entity.resource_name, Some(dimension))
        .contains(EntitySpawnSources::BREEDING)
}

/// Returns whether a registered rule denies spawning `entity_type` in `world`
/// for `source` at this point in time.
///
/// The lookup uses the world's actual dimension, so dimension-constrained rules
/// match only that dimension. The registry read lock is released before
/// returning, so no lock is held across finalization, spawning, item decrement,
/// or plugin callbacks. A rule registered after this decision may apply to the
/// next spawn.
#[must_use]
pub fn entity_spawn_denied(
    world: &World,
    entity_type: &EntityType,
    source: EntitySpawnSources,
) -> bool {
    let Some(server) = world.server.upgrade() else {
        return false;
    };
    server
        .entity_spawn_deny_sources(entity_type.resource_name, Some(&world.dimension))
        .contains(source)
}

/// Keeps one declarative entity spawn deny rule registered until dropped.
///
/// Dropping the lease removes only its own registration. A lease whose server or
/// registration is already gone is a no-op, so plugin store teardown does not
/// depend on ordering.
#[must_use = "dropping the lease unregisters the entity spawn deny rule"]
pub struct EntitySpawnDenyRuleLease {
    server: Weak<Server>,
    id: EntitySpawnDenyRuleRegistrationId,
}

impl EntitySpawnDenyRuleLease {
    pub fn new(server: &Arc<Server>, id: EntitySpawnDenyRuleRegistrationId) -> Self {
        Self {
            server: Arc::downgrade(server),
            id,
        }
    }

    /// Returns the registration this lease keeps alive.
    #[must_use]
    pub const fn id(&self) -> EntitySpawnDenyRuleRegistrationId {
        self.id
    }
}

impl Drop for EntitySpawnDenyRuleLease {
    fn drop(&mut self) {
        if let Some(server) = self.server.upgrade() {
            let _ = server.unregister_entity_spawn_deny_rule(self.id);
        }
    }
}
