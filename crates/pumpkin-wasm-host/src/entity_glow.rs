//! Host-owned transient glow leases for players and entities.
//!
//! `acquire-glow-lease` attaches a lease to one entity; dropping the returned
//! resource removes that lease. Leases are independent of the persistent glowing
//! tag, the potion-effect glowing source, and other overlapping leases. The
//! lease token lives in the entity's glow state, and the resource holds only a
//! weak entity reference, so a removed or unloaded entity is not kept alive by a
//! retained lease handle. Each store reserves one quota slot before acquiring a
//! lease or allocating its resource and keeps that reservation in the resource, so
//! retained handles stay bounded and teardown releases both the lease and the slot.
//! The quota defaults to 256 retained resources and comes from a positive
//! per-plugin `glow_leases_per_store` override, then global
//! `plugins.glow_leases_per_store`, otherwise the default. Entity removal clears
//! its leases, and dropping the store's resource table releases any retained
//! handle through its destructor.

use std::sync::{Arc, Weak};

use pumpkin_core::entity::EntityBase;
use wasmtime::component::Resource;

use crate::{
    pumpkin::plugin::{
        entity_glow::{GlowLease as WitGlowLease, Host, HostGlowLease},
        world::Entity,
    },
    state::{PluginHostState, ResourceCapacity, ResourceCapacityReservation},
};

/// Default for glow-lease resources one plugin store may retain.
pub const DEFAULT_GLOW_LEASES_PER_STORE: usize = 256;

fn positive_limit(limit: Option<u32>) -> Option<usize> {
    limit
        .filter(|limit| *limit > 0)
        .and_then(|limit| usize::try_from(limit).ok())
}

/// Resolves the per-store glow-lease capacity from plugin configuration.
///
/// A positive per-plugin override wins over the global setting; otherwise the default of 256
/// retained resources applies. Omitted, zero, or unconvertible values use that default. Explicit
/// positive values are trusted operator configuration.
pub(crate) fn resolve_store_lease_limit(
    configured_global: Option<u32>,
    configured_override: Option<u32>,
) -> usize {
    positive_limit(configured_override)
        .or_else(|| positive_limit(configured_global))
        .unwrap_or(DEFAULT_GLOW_LEASES_PER_STORE)
}

struct GlowLeaseResource {
    entity: Weak<dyn EntityBase>,
    token: u64,
    _reservation: ResourceCapacityReservation,
}

impl Drop for GlowLeaseResource {
    fn drop(&mut self) {
        if let Some(entity) = self.entity.upgrade() {
            entity.get_entity().release_glow_lease(self.token);
        }
    }
}

impl Host for PluginHostState {
    fn acquire_glow_lease(
        &mut self,
        target: Resource<Entity>,
    ) -> wasmtime::Result<Result<Resource<WitGlowLease>, String>> {
        let entity = self.get(&target)?.clone();
        let capacity = Arc::clone(
            self.glow_lease_capacity
                .get_or_init(|| Arc::new(ResourceCapacity::new(DEFAULT_GLOW_LEASES_PER_STORE))),
        );
        let Some(reservation) = capacity.try_reserve() else {
            return Ok(Err(format!(
                "glow lease limit for this plugin store reached (limit {}); drop a lease or raise plugins.glow_leases_per_store",
                capacity.limit()
            )));
        };
        let Some(token) = entity.get_entity().acquire_glow_lease() else {
            return Ok(Err("entity is removed".to_string()));
        };
        let lease = GlowLeaseResource {
            entity: Arc::downgrade(&entity),
            token,
            _reservation: reservation,
        };
        let resource = self
            .resource_table
            .push(lease)
            .inspect_err(|_| entity.get_entity().release_glow_lease(token))?;
        Ok(Ok(Resource::new_own(resource.rep())))
    }
}

impl HostGlowLease for PluginHostState {
    fn drop(&mut self, resource: Resource<WitGlowLease>) -> wasmtime::Result<()> {
        self.resource_table
            .delete::<GlowLeaseResource>(Resource::new_own(resource.rep()))?;
        Ok(())
    }
}
