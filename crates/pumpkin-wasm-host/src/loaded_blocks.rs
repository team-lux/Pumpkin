use pumpkin_util::math::position::BlockPos;
use wasmtime::component::Resource;

use crate::{
    pumpkin::plugin::{
        common::BlockPos as WitBlockPos, loaded_blocks::Host, world::World as WitWorld,
    },
    state::PluginHostState,
};

impl Host for PluginHostState {
    fn get_block_name(
        &mut self,
        world: Resource<WitWorld>,
        pos: WitBlockPos,
    ) -> wasmtime::Result<Option<String>> {
        let world = self.get(&world)?;
        let internal_pos = BlockPos::new(pos.x, pos.y, pos.z);
        let Some(state_id) = world.get_block_state_id_if_loaded(&internal_pos) else {
            return Ok(None);
        };
        let block = pumpkin_data::Block::from_state_id(state_id);
        Ok(Some(block.name.to_string()))
    }
}
