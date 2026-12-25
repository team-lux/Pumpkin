//! Paper-compatible Anti-Xray: obfuscates ores in Java chunk packets per player.
//!
//! The world keeps its real data. Only the serialized chunk packet a Java client receives is
//! rewritten, following Paper's `ChunkPacketBlockControllerAntiXray`.

mod bit_storage;
mod layer;

use std::cmp::min;

use pumpkin_config::antixray::AntiXrayConfig;
use pumpkin_data::dimension::Dimension;
use pumpkin_data::{Block, BlockStateId};
use pumpkin_util::math::position::BlockPos;
use pumpkin_world::chunk::ChunkData;
use pumpkin_world::level::Level;
use tracing::warn;

use crate::entity::player::Player;
use crate::server::Server;
use crate::world::World;
use bit_storage::BitStorage;
use layer::{LayerRandom, LayerSweeper, NeighborPlanes};

/// Permission node that bypasses obfuscation when `use_permission` is enabled.
pub const BYPASS_PERMISSION: &str = "pumpkin:antixray.bypass";

const SECTION_SIZE: usize = 16;
const MAX_UPDATE_RADIUS: u8 = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum EngineMode {
    Hide,
    Obfuscate,
    ObfuscateLayer,
}

/// Per-section data collected while a chunk packet is serialized.
pub struct ChunkPacketInfo {
    pub sections: Vec<Option<SectionPacketInfo>>,
}

impl ChunkPacketInfo {
    #[must_use]
    pub fn new(section_count: usize) -> Self {
        Self {
            sections: (0..section_count).map(|_| None).collect(),
        }
    }
}

/// Where one section's block data sits inside the serialized sections buffer.
pub struct SectionPacketInfo {
    pub bits_per_entry: u8,
    /// Network palette ids, or `None` when the section uses the global palette.
    pub palette: Option<Vec<u16>>,
    /// Byte offset of the packed block data inside the sections buffer.
    pub packed_data_offset: usize,
    /// Candidate states for obfuscation, with duplicates kept for weighting.
    pub preset_values: Vec<BlockStateId>,
    /// Upper layer of the section below, indexed `z * 16 + x`.
    pub below_top: Option<[u16; 256]>,
    /// Lower layer of the section above, indexed `z * 16 + x`.
    pub above_bottom: Option<[u16; 256]>,
}

/// Per-world anti-xray settings, precomputed for the state registry.
pub struct AntiXray {
    engine_mode: EngineMode,
    max_block_height: i32,
    max_block_height_update_position: i32,
    update_radius: u8,
    use_permission: bool,
    dimension: Dimension,
    preset_block_states_full: Vec<BlockStateId>,
    preset_hide_overworld: [BlockStateId; 1],
    preset_hide_deepslate: [BlockStateId; 1],
    preset_hide_nether: [BlockStateId; 1],
    preset_hide_end: [BlockStateId; 1],
    solid_global: Box<[bool]>,
    obfuscate_global: Box<[bool]>,
}

impl AntiXray {
    /// Builds the controller for one world, or `None` when disabled.
    #[must_use]
    pub fn new(config: &AntiXrayConfig, dimension: Dimension) -> Option<Self> {
        if !config.enabled {
            return None;
        }

        let engine_mode = match config.engine_mode {
            2 => EngineMode::Obfuscate,
            3 => EngineMode::ObfuscateLayer,
            _ => EngineMode::Hide,
        };
        let hidden_blocks = resolve_blocks(&config.hidden_blocks);
        let replacement_blocks = resolve_blocks(&config.replacement_blocks);
        let state_count = BlockStateId::COUNT as usize;

        let mut solid_global = vec![false; state_count].into_boxed_slice();
        for index in 0..state_count {
            let id = BlockStateId::new_or_air(index as u16);
            let state = id.to_state();
            let block = id.to_block();
            solid_global[index] = (state.is_solid()
                && block != &Block::SPAWNER
                && block != &Block::BARRIER
                && block != &Block::SHULKER_BOX
                && block != &Block::SLIME_BLOCK
                && block != &Block::MANGROVE_ROOTS)
                || (config.lava_obscures && id == Block::LAVA.default_state.id);
        }

        let mut obfuscate_global = vec![false; state_count].into_boxed_slice();
        let mut preset_block_states_full = Vec::new();
        match engine_mode {
            EngineMode::Hide => {
                for block in &hidden_blocks {
                    mark_states(block, &solid_global, &mut obfuscate_global);
                }
            }
            EngineMode::Obfuscate | EngineMode::ObfuscateLayer => {
                for block in &replacement_blocks {
                    mark_states(block, &solid_global, &mut obfuscate_global);
                }
                for block in hidden_blocks
                    .iter()
                    .filter(|block| !block.default_state.has_block_entity())
                {
                    mark_states(block, &solid_global, &mut obfuscate_global);
                    // Every hidden block is a filler candidate, including air:
                    // air states are never marked obfuscated above, but as a
                    // preset they leave random holes in obfuscated stone.
                    preset_block_states_full.push(block.default_state.id);
                }
                if preset_block_states_full.is_empty() {
                    preset_block_states_full.push(Block::DIAMOND_ORE.default_state.id);
                }
            }
        }

        let max_block_height = (config.max_block_height >> 4) << 4;
        let update_radius = config.update_radius.min(MAX_UPDATE_RADIUS);

        Some(Self {
            engine_mode,
            max_block_height,
            max_block_height_update_position: max_block_height + i32::from(update_radius) - 1,
            update_radius,
            use_permission: config.use_permission,
            dimension,
            preset_block_states_full,
            preset_hide_overworld: [Block::STONE.default_state.id],
            preset_hide_deepslate: [Block::DEEPSLATE.default_state.id],
            preset_hide_nether: [Block::NETHERRACK.default_state.id],
            preset_hide_end: [Block::END_STONE.default_state.id],
            solid_global,
            obfuscate_global,
        })
    }

    /// Whether this player's chunk packets are obfuscated.
    #[must_use]
    pub fn should_modify(&self, server: &Server, player: &std::sync::Arc<Player>) -> bool {
        !self.use_permission || !player.has_permission(server, BYPASS_PERMISSION)
    }

    /// Candidate preset states for a section, or `None` when the section is above the
    /// configured height and must be sent untouched.
    ///
    /// Repeats are kept: they weight the random choice in engine modes 2 and 3.
    #[must_use]
    pub fn get_preset_block_states(&self, section_y: i32) -> Option<&[BlockStateId]> {
        if section_y.saturating_mul(16) >= self.max_block_height {
            return None;
        }
        match self.engine_mode {
            EngineMode::Hide => {
                if self.dimension == Dimension::THE_NETHER {
                    Some(&self.preset_hide_nether)
                } else if self.dimension == Dimension::THE_END {
                    Some(&self.preset_hide_end)
                } else if section_y < 0 {
                    Some(&self.preset_hide_deepslate)
                } else {
                    Some(&self.preset_hide_overworld)
                }
            }
            EngineMode::Obfuscate | EngineMode::ObfuscateLayer => {
                Some(&self.preset_block_states_full)
            }
        }
    }

    /// Whether the state is one of the blocks hidden from clients.
    #[must_use]
    pub fn is_obfuscated(&self, state: BlockStateId) -> bool {
        self.obfuscate_global
            .get(state.as_u16() as usize)
            .copied()
            .unwrap_or(false)
    }

    fn is_solid(&self, state: BlockStateId) -> bool {
        self.solid_global
            .get(state.as_u16() as usize)
            .copied()
            .unwrap_or(false)
    }

    fn is_solid_u16(&self, state: u16) -> bool {
        self.solid_global
            .get(state as usize)
            .copied()
            .unwrap_or(false)
    }

    fn is_obfuscated_u16(&self, state: u16) -> bool {
        self.obfuscate_global
            .get(state as usize)
            .copied()
            .unwrap_or(false)
    }

    /// Whether a state is eligible for obfuscation: solid and configured as a hidden target.
    #[inline]
    #[must_use]
    fn is_hidden_eligible(&self, state: BlockStateId) -> bool {
        self.is_obfuscated(state) && self.is_solid(state)
    }

    /// Reveals real states for adjacent blocks that a server-side change newly exposed.
    ///
    /// Only face neighbours of a block that turned from solid into non-solid become visible
    /// through the new space; the configured update radius controls whether these updates
    /// are sent at all.
    pub fn on_block_change(
        &self,
        world: &World,
        position: BlockPos,
        old_state: BlockStateId,
        new_state: BlockStateId,
    ) {
        if self.update_radius == 0
            || position.0.y > self.max_block_height_update_position
            || !self.is_solid(old_state)
            || self.is_solid(new_state)
        {
            return;
        }
        for (dx, dy, dz) in [
            (-1, 0, 0),
            (1, 0, 0),
            (0, -1, 0),
            (0, 1, 0),
            (0, 0, -1),
            (0, 0, 1),
        ] {
            let pos = BlockPos::new(position.0.x + dx, position.0.y + dy, position.0.z + dz);
            if pos.0.y >= self.max_block_height {
                continue;
            }
            let state = world.level.get_block_state(&pos);
            if self.is_hidden_eligible(state) {
                world.register_block_change(pos, state);
            }
        }
    }

    /// Whether an anti-xray viewer receives a filler instead of `state` at `position`.
    ///
    /// Matches the chunk serializer: only a solid obfuscated state below `max_block_height`
    /// is hidden, and only unless it touches a non-solid block on any face. Unloaded chunk
    /// edges count as transparent here just as they do in the serializer's neighbour planes.
    #[must_use]
    pub fn is_hidden_at(&self, level: &Level, position: BlockPos, state: BlockStateId) -> bool {
        if position.0.y >= self.max_block_height || !self.is_hidden_eligible(state) {
            return false;
        }
        let BlockPos(vector) = position;
        [
            (vector.x + 1, vector.y, vector.z),
            (vector.x - 1, vector.y, vector.z),
            (vector.x, vector.y + 1, vector.z),
            (vector.x, vector.y - 1, vector.z),
            (vector.x, vector.y, vector.z + 1),
            (vector.x, vector.y, vector.z - 1),
        ]
        .into_iter()
        .all(|(x, y, z)| self.is_solid(level.get_block_state(&BlockPos::new(x, y, z))))
    }

    /// Returns the filler state for a hidden position.
    ///
    /// The choice depends only on the position and configured preset, never on the real
    /// state being hidden.
    #[must_use]
    pub fn client_state_for(&self, position: BlockPos) -> BlockStateId {
        self.get_preset_block_states(position.0.y >> 4)
            .and_then(|presets| {
                // Position-seeded choice, matching the chunk path's random
                // distribution; a fixed preset would leak the same filler
                // (and make a leading `air` entry win every update).
                let mut hash = (position.0.x as u32).wrapping_mul(0x8da6_b343)
                    ^ (position.0.y as u32).wrapping_mul(0xd816_3841)
                    ^ (position.0.z as u32).wrapping_mul(0xcb1a_b31f);
                hash ^= hash >> 16;
                hash = hash.wrapping_mul(0x9e37_79b1);
                hash ^= hash >> 16;
                presets.get((hash as usize) % presets.len()).copied()
            })
            .unwrap_or_else(|| {
                if self.dimension == Dimension::THE_NETHER {
                    Block::NETHERRACK.default_state.id
                } else if self.dimension == Dimension::THE_END {
                    Block::END_STONE.default_state.id
                } else {
                    Block::STONE.default_state.id
                }
            })
    }

    /// Rewrites hidden blocks in one section buffer and returns the positions it replaced, so
    /// their block entity records can be withheld from the same packet.
    #[expect(clippy::too_many_lines)]
    pub fn obfuscate(
        &self,
        buffer: &mut [u8],
        chunk: &ChunkData,
        info: &ChunkPacketInfo,
        level: &Level,
    ) -> Vec<BlockPos> {
        let min_section_y = chunk.section.min_y >> 4;
        let max_section_index = min(
            (self.max_block_height >> 4) - min_section_y,
            chunk.section.count as i32,
        ) - 1;
        if max_section_index < 0 {
            return Vec::new();
        }

        let mut hidden = Vec::new();
        let mut storage = BitStorage::new(buffer);
        let mut sweeper = LayerSweeper::new();

        for section_index in 0..=max_section_index as usize {
            let Some(section_info) = info.sections.get(section_index).and_then(Option::as_ref)
            else {
                continue;
            };
            if section_info.bits_per_entry == 0 || section_info.preset_values.is_empty() {
                continue;
            }

            let (solid, obfuscate) = section_info.palette.as_ref().map_or_else(
                || (Vec::new(), Vec::new()),
                |palette| {
                    (
                        palette
                            .iter()
                            .map(|&id| self.is_solid_u16(id))
                            .collect::<Vec<_>>(),
                        palette
                            .iter()
                            .map(|&id| self.is_obfuscated_u16(id))
                            .collect::<Vec<_>>(),
                    )
                },
            );
            let preset_bits: Vec<u32> = section_info
                .preset_values
                .iter()
                .map(|preset| {
                    section_info
                        .palette
                        .as_ref()
                        .map_or(u32::from(preset.as_u16()), |palette| {
                            palette
                                .iter()
                                .position(|&id| id == preset.as_u16())
                                .unwrap_or(0) as u32
                        })
                })
                .collect();
            let mut random = LayerRandom::new(self.engine_mode, preset_bits.len() as u32);
            let planes = NeighborPlanes::load(level, chunk.x, chunk.z, section_index);

            let packed_data_offset = section_info.packed_data_offset;
            let origin_x = chunk.x * 16;
            let origin_z = chunk.z * 16;
            let layer_y = chunk.section.min_y + section_index as i32 * 16;
            storage.start_layer();
            storage.set_writer_index(packed_data_offset);
            let previous_processed = section_index > 0
                && info.sections[section_index - 1]
                    .as_ref()
                    .is_some_and(|section| section.bits_per_entry != 0);
            if !previous_processed {
                storage.set_reader_bits(u32::from(section_info.bits_per_entry));
                storage.set_reader_index(packed_data_offset);
                let skip_first_layer = section_index == 0;
                for z in 0..SECTION_SIZE {
                    for x in 0..SECTION_SIZE {
                        sweeper.current[z][x] = true;
                        sweeper.next[z][x] = skip_first_layer
                            || section_info.below_top.is_none_or(|layer| {
                                !self.is_solid_u16(layer[z * SECTION_SIZE + x])
                            });
                    }
                }
                storage.set_writer_bits(0);
                sweeper.obfuscate_layer(
                    -1,
                    &mut storage,
                    &solid,
                    &obfuscate,
                    &preset_bits,
                    &planes,
                    &self.solid_global,
                    &self.obfuscate_global,
                    &mut random,
                );
            }

            storage.set_writer_bits(u32::from(section_info.bits_per_entry));
            for y in 0..15 {
                sweeper.rotate();
                random.next_layer();
                storage.start_layer();
                sweeper.obfuscate_layer(
                    y,
                    &mut storage,
                    &solid,
                    &obfuscate,
                    &preset_bits,
                    &planes,
                    &self.solid_global,
                    &self.obfuscate_global,
                    &mut random,
                );
                record_positions(
                    &mut hidden,
                    storage.take_written(),
                    origin_x,
                    layer_y + y,
                    origin_z,
                );
            }

            let next_section = info
                .sections
                .get(section_index + 1)
                .and_then(Option::as_ref);
            let next_processed = next_section.is_some_and(|section| section.bits_per_entry != 0);
            if section_index as i32 == max_section_index || !next_processed {
                if let Some(above) = &section_info.above_bottom {
                    sweeper.rotate();
                    for z in 0..SECTION_SIZE {
                        for x in 0..SECTION_SIZE {
                            if !self.is_solid_u16(above[z * SECTION_SIZE + x]) {
                                sweeper.current[z][x] = true;
                            }
                        }
                    }
                    storage.set_reader_bits(0);
                    sweeper.force_solid_zero = true;
                    random.next_layer();
                    storage.start_layer();
                    sweeper.obfuscate_layer(
                        15,
                        &mut storage,
                        &solid,
                        &obfuscate,
                        &preset_bits,
                        &planes,
                        &self.solid_global,
                        &self.obfuscate_global,
                        &mut random,
                    );
                    sweeper.force_solid_zero = false;
                    record_positions(
                        &mut hidden,
                        storage.take_written(),
                        origin_x,
                        layer_y + 15,
                        origin_z,
                    );
                }
            } else if let Some(next_section) = next_section {
                storage.set_reader_bits(u32::from(next_section.bits_per_entry));
                storage.set_reader_index(next_section.packed_data_offset);
                let (next_solid, next_obfuscate) = next_section.palette.as_ref().map_or_else(
                    || (Vec::new(), Vec::new()),
                    |palette| {
                        (
                            palette
                                .iter()
                                .map(|&id| self.is_solid_u16(id))
                                .collect::<Vec<_>>(),
                            palette
                                .iter()
                                .map(|&id| self.is_obfuscated_u16(id))
                                .collect::<Vec<_>>(),
                        )
                    },
                );
                sweeper.rotate();
                random.next_layer();
                storage.start_layer();
                sweeper.obfuscate_layer(
                    15,
                    &mut storage,
                    &next_solid,
                    &next_obfuscate,
                    &preset_bits,
                    &planes,
                    &self.solid_global,
                    &self.obfuscate_global,
                    &mut random,
                );
                record_positions(
                    &mut hidden,
                    storage.take_written(),
                    origin_x,
                    layer_y + 15,
                    origin_z,
                );
            }

            storage.flush();
        }

        hidden
    }
}

/// Maps replaced layer entries (`z * 16 + x`) to world positions.
fn record_positions(
    hidden: &mut Vec<BlockPos>,
    written: Vec<usize>,
    origin_x: i32,
    y: i32,
    origin_z: i32,
) {
    hidden.extend(written.into_iter().map(|index| {
        BlockPos::new(
            origin_x + (index % SECTION_SIZE) as i32,
            y,
            origin_z + (index / SECTION_SIZE) as i32,
        )
    }));
}
fn resolve_blocks(names: &[String]) -> Vec<&'static Block> {
    names
        .iter()
        .filter_map(|name| {
            Block::from_name(name).or_else(|| {
                warn!("Unknown anti-xray block '{name}', ignoring it");
                None
            })
        })
        .collect()
}

fn mark_states(block: &Block, solid_global: &[bool], obfuscate: &mut [bool]) {
    for state in block.states {
        let index = state.id.as_u16() as usize;
        if !state.is_air() && solid_global.get(index).copied().unwrap_or(false) {
            obfuscate[index] = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use pumpkin_config::antixray::AntiXrayConfig;
    use pumpkin_data::Block;
    use pumpkin_data::packet::CURRENT_MC_VERSION;
    use pumpkin_nbt::compound::NbtCompound;
    use pumpkin_nbt::tag::NbtTag;
    use pumpkin_protocol::ClientPacket;
    use pumpkin_util::math::position::BlockPos;
    use pumpkin_world::chunk::ChunkData;

    use super::AntiXray;
    use crate::net::java::chunk_data::CChunkData;

    fn read_var_int(bytes: &[u8], at: &mut usize) -> usize {
        let mut value = 0usize;
        let mut shift = 0;
        loop {
            let byte = bytes[*at];
            *at += 1;
            value |= ((byte & 0x7f) as usize) << shift;
            if byte & 0x80 == 0 {
                return value;
            }
            shift += 7;
        }
    }

    /// End of the coordinates and heightmaps, where the sections length starts.
    fn header_end(payload: &[u8]) -> usize {
        let mut at = 8;
        let maps = read_var_int(payload, &mut at);
        for _ in 0..maps {
            read_var_int(payload, &mut at);
            let longs = read_var_int(payload, &mut at);
            at += longs * 8;
        }
        at
    }

    fn block_entity_count(payload: &[u8]) -> usize {
        let mut at = header_end(payload);
        let sections = read_var_int(payload, &mut at);
        at += sections;
        read_var_int(payload, &mut at)
    }

    fn chunk_with_hidden_blocks() -> Arc<ChunkData> {
        let chunk = Arc::new(ChunkData::empty(0, 0));
        for y in -60..-57 {
            for x in 0..16 {
                for z in 0..16 {
                    let _ = chunk.set_block_absolute_y_if(
                        x,
                        y,
                        z,
                        Block::STONE.default_state.id,
                        |_| true,
                    );
                }
            }
        }
        let _ =
            chunk.set_block_absolute_y_if(8, -59, 8, Block::DIAMOND_ORE.default_state.id, |_| true);
        let _ = chunk.set_block_absolute_y_if(9, -59, 9, Block::CHEST.default_state.id, |_| true);
        let mut nbt = NbtCompound::new();
        nbt.put("id", NbtTag::String("minecraft:chest".into()));
        chunk
            .pending_block_entities
            .lock()
            .unwrap()
            .insert(BlockPos::new(9, -59, 9), nbt);
        chunk
    }

    #[tokio::test]
    async fn obfuscation_keeps_the_header_and_hides_block_entities() {
        let dir = tempfile::tempdir().unwrap();
        let world = crate::entity::ai::test_support::world(&dir);
        let chunk = chunk_with_hidden_blocks();

        let config = AntiXrayConfig {
            enabled: true,
            engine_mode: 1,
            ..AntiXrayConfig::default()
        };
        let anti_xray = AntiXray::new(&config, world.dimension.clone()).unwrap();

        let biomes = crate::net::java::chunk_data::section_biomes(&chunk, &world.level);
        let online = CChunkData::new(&chunk, &biomes, world.dimension.has_skylight);

        let mut plain = Vec::new();
        online
            .write_packet_data(&mut plain, &CURRENT_MC_VERSION)
            .unwrap();

        let mut obfuscated = Vec::new();
        online
            .write_packet_data_anti_xray(
                &mut obfuscated,
                &CURRENT_MC_VERSION,
                &anti_xray,
                &world.level,
            )
            .unwrap();

        let end = header_end(&plain);
        assert_eq!(&plain[..end], &obfuscated[..end]);
        assert_ne!(
            &plain[end..],
            &obfuscated[end..],
            "the buried blocks should have been replaced"
        );
        assert_eq!(block_entity_count(&plain), 1);
        assert_eq!(
            block_entity_count(&obfuscated),
            0,
            "the hidden chest's record must not reveal its position"
        );
    }

    #[test]
    fn air_hidden_block_joins_the_preset_fillers() {
        let config = AntiXrayConfig {
            enabled: true,
            engine_mode: 2,
            hidden_blocks: vec!["air".into(), "diamond_ore".into()],
            replacement_blocks: vec!["stone".into()],
            ..AntiXrayConfig::default()
        };
        let anti_xray =
            AntiXray::new(&config, pumpkin_data::dimension::Dimension::OVERWORLD).unwrap();
        let presets = anti_xray.get_preset_block_states(0).unwrap();
        assert!(presets.contains(&Block::AIR.default_state.id));
        assert!(presets.contains(&Block::DIAMOND_ORE.default_state.id));
        assert!(
            !anti_xray.is_obfuscated(Block::AIR.default_state.id),
            "air itself must never be marked obfuscated"
        );
        let choices: std::collections::HashSet<_> = (0..32)
            .map(|x| anti_xray.client_state_for(BlockPos::new(x, 0, 0)))
            .collect();
        assert!(choices.contains(&Block::AIR.default_state.id));
        assert!(choices.contains(&Block::DIAMOND_ORE.default_state.id));
    }
}
