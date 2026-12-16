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
//! Entity removal clears its leases, and dropping the store's resource table
//! releases any retained handle through its destructor.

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

/// Capped default for glow-lease resources one plugin store may retain.
pub const DEFAULT_GLOW_LEASES_PER_STORE: usize = 256;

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
            return Ok(Err(
                "glow lease limit for this plugin store reached".to_string()
            ));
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
