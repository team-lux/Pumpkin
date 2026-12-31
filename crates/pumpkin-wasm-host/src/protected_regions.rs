use std::sync::{Arc, Weak};

use pumpkin_core::world::{ProtectedRegion, ProtectedRegionId, ProtectedRegionTag, World};
use pumpkin_util::math::position::BlockPos;
use wasmtime::component::Resource;

use crate::{
    pumpkin::plugin::{
        common::BlockPos as WitBlockPos,
        protected_regions::{Host, ProtectedRegion as WitProtectedRegion},
        world::World as WitWorld,
    },
    state::PluginHostState,
};

const LUX_CORE_PLUGIN_NAME: &str = "lux-core";

struct RegionHandle {
    world: Weak<World>,
    id: ProtectedRegionId,
}

impl Drop for RegionHandle {
    fn drop(&mut self) {
        if let Some(world) = self.world.upgrade() {
            let _ = world.unregister_protected_region(self.id);
        }
    }
}

impl Host for PluginHostState {
    fn register(
        &mut self,
        world: Resource<WitWorld>,
        first: WitBlockPos,
        second: WitBlockPos,
    ) -> wasmtime::Result<Result<Resource<WitProtectedRegion>, String>> {
        let world = self.get(&world)?.clone();
        // The host-set plugin name from trusted metadata tags the region; guests
        // cannot choose their own tag through this call.
        let tag = if self.name.as_deref() == Some(LUX_CORE_PLUGIN_NAME) {
            ProtectedRegionTag::LuxCore
        } else {
            ProtectedRegionTag::Untagged
        };
        let region = ProtectedRegion::new_tagged(
            BlockPos::new(first.x, first.y, first.z),
            BlockPos::new(second.x, second.y, second.z),
            tag,
        );
        let id = match world.register_protected_region(region) {
            Ok(id) => id,
            Err(error) => return Ok(Err(error.to_string())),
        };
        let handle = RegionHandle {
            world: Arc::downgrade(&world),
            id,
        };
        let resource = self.resource_table.push(handle)?;
        Ok(Ok(Resource::new_own(resource.rep())))
    }
}

impl crate::pumpkin::plugin::protected_regions::HostProtectedRegion for PluginHostState {
    fn drop(&mut self, resource: Resource<WitProtectedRegion>) -> wasmtime::Result<()> {
        self.resource_table
            .delete::<RegionHandle>(Resource::new_own(resource.rep()))?;
        Ok(())
    }
}
