//! `LEVEL_CHUNK_WITH_LIGHT`: heightmaps, block and biome sections, block entities, light.

use super::light;
use super::util::write_compound_nbt;
use crate::antixray::{AntiXray, ChunkPacketInfo, HiddenBlocks, SectionPacketInfo};
use pumpkin_data::block_properties::{TrialSpawnerLikeProperties, TrialSpawnerState};
use pumpkin_data::packet::clientbound::play::LEVEL_CHUNK_WITH_LIGHT;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::ClientPacket;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::packet::MultiVersionJavaPacket;
use pumpkin_protocol::ser::{NetworkWriteExt, WritingError};
use pumpkin_util::math::position::{BlockPos, get_local_cord};
use pumpkin_util::version::JavaMinecraftVersion;
use pumpkin_world::chunk::ChunkData;
use pumpkin_world::chunk::palette::{
    BlockPalette, NetworkPalette, NetworkSerialization, SectionBiomePalette,
};
use pumpkin_world::level::Level;
use std::io::Write;

/// Sent by the server to provide the client with the full data for a chunk.
///
/// This includes heightmaps, the actual block and biome data (organized into sections),
/// block entities (like signs or chests), and the light level information for both
/// sky and block light.
pub struct CChunkData<'a> {
    pub chunk: &'a ChunkData,
    pub biomes: &'a [SectionBiomePalette],
    pub has_skylight: bool,
}

impl MultiVersionJavaPacket for CChunkData<'_> {
    fn to_id(version: JavaMinecraftVersion) -> i32 {
        LEVEL_CHUNK_WITH_LIGHT.to_id(version)
    }
}

impl<'a> CChunkData<'a> {
    #[must_use]
    pub const fn new(
        chunk: &'a ChunkData,
        biomes: &'a [SectionBiomePalette],
        has_skylight: bool,
    ) -> Self {
        Self {
            chunk,
            biomes,
            has_skylight,
        }
    }
}

impl CChunkData<'_> {
    /// Serializes the chunk with hidden blocks and their block entity records removed.
    pub fn write_packet_data_anti_xray(
        &self,
        mut write: impl Write,
        version: &JavaMinecraftVersion,
        anti_xray: &AntiXray,
        level: &Level,
    ) -> Result<(), WritingError> {
        self.write_packet_data_inner(&mut write, version, Some((anti_xray, level)))
    }

    #[allow(clippy::too_many_lines, clippy::trivially_copy_pass_by_ref)]
    fn write_packet_data_inner(
        &self,
        mut write: impl Write,
        version: &JavaMinecraftVersion,
        anti_xray: Option<(&AntiXray, &Level)>,
    ) -> Result<(), WritingError> {
        let chunk = self.chunk;
        write.write_i32_be(chunk.x)?;
        write.write_i32_be(chunk.z)?;

        {
            let heightmaps = chunk
                .heightmap
                .lock()
                .map_err(|_| WritingError::Message("heightmap lock poisoned".into()))?;
            write.write_var_int(&VarInt(3))?; // Map size
            for (index, data) in [
                (1, heightmaps.world_surface.as_deref()),
                (4, heightmaps.motion_blocking.as_deref()),
                (5, heightmaps.motion_blocking_no_leaves.as_deref()),
            ] {
                let data = data.unwrap_or(&[0; 37]);
                write.write_var_int(&VarInt(index))?;
                write.write_var_int(&VarInt(data.len() as i32))?;
                for val in data {
                    write.write_i64_be(*val)?;
                }
            }
        }

        let mut sections_buf = Vec::new();
        let mut packet_info = ChunkPacketInfo::new(chunk.section.count);
        let mut hidden = HiddenBlocks::default();
        {
            let block_sections =
                chunk.section.block_sections.read().map_err(|_| {
                    WritingError::Message("block_sections read lock poisoned".into())
                })?;
            for (section_index, block_palette) in block_sections.iter().enumerate() {
                sections_buf.write_i16_be(block_palette.non_air_block_count() as i16)?;
                sections_buf.write_i16_be(block_palette.liquid_block_count() as i16)?;

                let section_y = (chunk.section.min_y >> 4) + section_index as i32;
                let presets = anti_xray
                    .and_then(|(anti_xray, _)| anti_xray.get_preset_block_states(section_y))
                    .unwrap_or(&[]);
                let modify = !presets.is_empty();
                let block_network = if modify {
                    let mut unique = Vec::new();
                    for &preset in presets {
                        if !unique.contains(&preset) {
                            unique.push(preset);
                        }
                    }
                    block_palette.convert_network_with_presets(&unique)
                } else {
                    block_palette.convert_network()
                };
                let packed_data_offset = write_palette(&mut sections_buf, &block_network)?;

                let biomes = self.biomes.get(section_index).ok_or_else(|| {
                    WritingError::Message(format!("no upscaled biomes for section {section_index}"))
                })?;
                write_palette(&mut sections_buf, &biomes.convert_network())?;

                if anti_xray.is_some() && modify {
                    let palette = match &block_network.palette {
                        NetworkPalette::Single(registry_id) => Some(vec![*registry_id]),
                        NetworkPalette::Indirect(palette) => Some(palette.to_vec()),
                        NetworkPalette::Direct => None,
                    };
                    packet_info.sections[section_index] = Some(SectionPacketInfo {
                        bits_per_entry: block_network.bits_per_entry,
                        palette,
                        packed_data_offset,
                        preset_values: presets.to_vec(),
                        below_top: section_layer(&block_sections, section_index, false),
                        above_bottom: section_layer(&block_sections, section_index, true),
                    });
                }
            }
        }
        if let Some((anti_xray, level)) = anti_xray {
            hidden = anti_xray.obfuscate(&mut sections_buf, chunk, &packet_info, level);
        }
        write.write_var_int(&sections_buf.len().try_into().map_err(|_| {
            WritingError::Message(format!(
                "{} is not representable as a VarInt!",
                sections_buf.len()
            ))
        })?)?;
        write.write_slice(&sections_buf)?;

        // Filter after masking, without nesting the section and block entity locks.
        let trials = self.write_block_entities(&mut write, *version, &hidden)?;
        if !trials.is_empty() {
            let sections =
                chunk.section.block_sections.read().map_err(|_| {
                    WritingError::Message("block_sections read lock poisoned".into())
                })?;
            for mut trial in trials {
                if trial.is_active(&sections, chunk.section.min_y) {
                    trial.tag.put_long("next_mob_spawns_at", trial.next);
                }
                write_entry(&mut write, *version, &trial.pos, trial.id, &trial.tag)?;
            }
        }

        // Same masks as LIGHT_UPDATE, see `light::sky_light_masks`.
        light::write_chunk_light(chunk, self.has_skylight, &mut write, *version)
    }
}

impl CChunkData<'_> {
    fn write_block_entities(
        &self,
        mut write: impl Write,
        version: JavaMinecraftVersion,
        hidden: &HiddenBlocks,
    ) -> Result<Vec<TrialSpawnerUpdate>, WritingError> {
        let chunk = self.chunk;
        let mut trials = Vec::new();
        {
            let block_entities = chunk
                .pending_block_entities
                .lock()
                .map_err(|_| WritingError::Message("block_entities lock poisoned".into()))?;
            // A hidden block's record would reveal the position the state was replaced to hide.
            let records: Vec<_> = block_entities
                .iter()
                .filter(|(pos, _)| !hidden.contains(chunk, pos))
                .collect();
            write.write_var_int(&VarInt(records.len() as i32))?;
            for (pos, nbt) in records {
                let id = nbt.get_string("id").map_or(0, |id_str| {
                    let name = id_str.split(':').next_back().unwrap_or(id_str);
                    pumpkin_data::block_properties::BLOCK_ENTITY_TYPES
                        .iter()
                        .position(|&n| n == name)
                        .unwrap_or(0)
                });
                if matches!(
                    nbt.get_string("id"),
                    Some(
                        "trial_spawner"
                            | crate::block::entities::trial_spawner::TrialSpawnerBlockEntity::ID
                    )
                ) {
                    let data = nbt.get_compound("spawner_data").unwrap_or(nbt);
                    let mut tag = NbtCompound::new();
                    if let Some(spawn) = data.get_compound("spawn_data") {
                        tag.put_compound("spawn_data", spawn.clone());
                    }
                    trials.push(TrialSpawnerUpdate {
                        pos: *pos,
                        id,
                        tag,
                        next: data.get_long("next_mob_spawns_at").unwrap_or_default(),
                    });
                    continue;
                }
                if matches!(
                    nbt.get_string("id"),
                    Some("vault" | crate::block::entities::vault::VaultBlockEntity::ID)
                ) {
                    let mut tag = NbtCompound::new();
                    tag.put_compound(
                        "shared_data",
                        nbt.get_compound("shared_data").cloned().unwrap_or_default(),
                    );
                    write_entry(&mut write, version, pos, id, &tag)?;
                    continue;
                }
                // Command text and output are sent only when a game master opens the editor.
                if matches!(
                    nbt.get_string("id"),
                    Some(
                        "command_block"
                            | crate::block::entities::command_block::CommandBlockEntity::ID
                    )
                ) {
                    write_entry(&mut write, version, pos, id, &NbtCompound::new())?;
                    continue;
                }
                let mut client_nbt = nbt.clone();
                for key in [
                    "id",
                    "x",
                    "y",
                    "z",
                    "LootTable",
                    "LootTableSeed",
                    "SpawnPotentials",
                    "PumpkinCustomData",
                    "BukkitValues",
                ] {
                    client_nbt.child_tags.remove(key);
                }
                write_entry(&mut write, version, pos, id, &client_nbt)?;
            }
        }
        Ok(trials)
    }
}

impl ClientPacket for CChunkData<'_> {
    fn write_packet_data(
        &self,
        mut write: impl Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        self.write_packet_data_inner(&mut write, version, None)
    }
}

struct TrialSpawnerUpdate {
    pos: BlockPos,
    id: usize,
    tag: NbtCompound,
    next: i64,
}

impl TrialSpawnerUpdate {
    fn is_active(&self, sections: &[BlockPalette], min_y: i32) -> bool {
        let rel = self.pos.chunk_relative_position();
        let Some(y) = rel
            .y
            .checked_sub(min_y)
            .and_then(|y| usize::try_from(y).ok())
        else {
            return false;
        };
        let Some(section) = sections.get(y / BlockPalette::SIZE) else {
            return false;
        };
        let state = section.get(rel.x as usize, y % BlockPalette::SIZE, rel.z as usize);
        state.to_block().id == pumpkin_data::BlockId::TRIAL_SPAWNER
            && TrialSpawnerLikeProperties::from_state_id(state).trial_spawner_state
                == TrialSpawnerState::Active
    }
}

fn write_entry(
    mut write: impl Write,
    version: JavaMinecraftVersion,
    pos: &BlockPos,
    id: usize,
    tag: &NbtCompound,
) -> Result<(), WritingError> {
    let local_xz = ((get_local_cord(pos.0.x) & 0xF) << 4) | (get_local_cord(pos.0.z) & 0xF);
    write.write_u8(local_xz as u8)?;
    write.write_i16_be(pos.0.y as i16)?;
    write.write_var_int(&VarInt(id as i32))?;
    write_compound_nbt(&mut write, tag, version)
}

/// One paletted container: bits per entry, palette, then the packed longs without a length.
fn write_palette<V: Copy + Into<VarInt>>(
    buf: &mut Vec<u8>,
    network: &NetworkSerialization<V>,
) -> Result<usize, WritingError> {
    buf.write_u8(network.bits_per_entry)?;
    match &network.palette {
        NetworkPalette::Single(registry_id) => buf.write_var_int(&(*registry_id).into())?,
        NetworkPalette::Indirect(palette) => {
            buf.write_var_int(&palette.len().try_into().map_err(|_| {
                WritingError::Message(format!(
                    "{} is not representable as a VarInt!",
                    palette.len()
                ))
            })?)?;
            for registry_id in palette {
                buf.write_var_int(&(*registry_id).into())?;
            }
        }
        NetworkPalette::Direct => {}
    }
    let offset = buf.len();
    for packed in &network.packed_data {
        buf.write_i64_be(*packed)?;
    }
    Ok(offset)
}

/// One horizontal boundary layer of a section, used for edge visibility.
fn section_layer(
    sections: &[pumpkin_world::chunk::palette::BlockPalette],
    section_index: usize,
    upper_of_below: bool,
) -> Option<[u16; 256]> {
    let section = if upper_of_below {
        sections.get(section_index.checked_add(1)?)?
    } else {
        sections.get(section_index.checked_sub(1)?)?
    };
    let y = if upper_of_below { 0 } else { 15 };
    let mut layer = [0u16; 256];
    for z in 0..16 {
        for x in 0..16 {
            layer[z * 16 + x] = section.get(x, y, z).as_u16();
        }
    }
    Some(layer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_world::biome::cached_chunk_resolver::CachedChunkBiomeResolver;

    fn test_biomes(chunk: &ChunkData) -> Box<[SectionBiomePalette]> {
        CachedChunkBiomeResolver::new(chunk, &dashmap::DashMap::default(), 0).fill_sections()
    }

    #[test]
    fn chunk_data_all_versions() {
        let chunk = ChunkData::empty(0, 0);
        let biomes = test_biomes(&chunk);
        let packet = CChunkData::new(&chunk, &biomes, true);

        let versions = [JavaMinecraftVersion::V_26_4];

        for version in versions {
            let mut buf = Vec::new();
            let id = CChunkData::to_id(version);
            assert_ne!(id, -1, "Packet ID for version {version:?} must be valid");
            assert!(
                packet.write_packet_data(&mut buf, &version).is_ok(),
                "Failed to serialize chunk data for version {version:?}"
            );
            assert!(
                !buf.is_empty(),
                "Serialized buffer must not be empty for version {version:?}"
            );
        }
    }

    #[test]
    fn vault_chunk_only_exposes_shared_data() -> Result<(), Box<dyn std::error::Error>> {
        let chunk = ChunkData::empty(0, 0);
        let mut saved = NbtCompound::new();
        saved.put_string("id", "minecraft:vault".into());
        saved.put_compound("config", NbtCompound::new());
        saved.put_compound("server_data", NbtCompound::new());
        let mut shared = NbtCompound::new();
        shared.put_double("connected_particles_range", 7.0);
        saved.put_compound("shared_data", shared);
        chunk
            .pending_block_entities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(BlockPos::new(1, 64, 1), saved);
        let biomes = test_biomes(&chunk);
        let packet = CChunkData::new(&chunk, &biomes, true);
        let mut buf = Vec::new();
        packet.write_block_entities(&mut buf, JavaMinecraftVersion::V_26_4_1)?;
        let contains = |key: &[u8]| buf.windows(key.len()).any(|bytes| bytes == key);
        assert!(contains(b"shared_data"));
        assert!(contains(b"connected_particles_range"));
        assert!(!contains(b"server_data"));
        assert!(!contains(b"config"));
        Ok(())
    }

    #[test]
    fn trial_spawner_chunk_only_exposes_display_data_and_active_timer()
    -> Result<(), Box<dyn std::error::Error>> {
        let chunk = ChunkData::empty(0, 0);
        let pos = BlockPos::new(1, 64, 1);
        let block = &pumpkin_data::Block::TRIAL_SPAWNER;
        let mut props = TrialSpawnerLikeProperties::from_state_id(block.default_state.id);
        let mut saved = NbtCompound::new();
        saved.put_string("id", "minecraft:trial_spawner".to_owned());
        saved.put_string("normal_config", "test:private".to_owned());
        saved.put_compound("spawn_data", NbtCompound::new());
        saved.put_long("next_mob_spawns_at", 42);
        chunk
            .pending_block_entities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(pos, saved);
        let biomes = test_biomes(&chunk);
        let packet = CChunkData::new(&chunk, &biomes, true);
        for state in [
            TrialSpawnerState::WaitingForPlayers,
            TrialSpawnerState::Active,
        ] {
            props.trial_spawner_state = state;
            chunk
                .section
                .set_block_absolute_y(1, 64, 1, props.to_state_id(block));
            let mut buf = Vec::new();
            packet.write_packet_data(&mut buf, &JavaMinecraftVersion::V_26_4_1)?;
            let contains = |key: &[u8]| buf.windows(key.len()).any(|bytes| bytes == key);
            assert!(contains(b"spawn_data"));
            assert!(!contains(b"normal_config"));
            assert_eq!(
                contains(b"next_mob_spawns_at"),
                state == TrialSpawnerState::Active
            );
        }
        Ok(())
    }

    #[test]
    fn populated_chunk_data_all_versions() {
        let chunk = ChunkData::empty(0, 0);
        chunk
            .section
            .set_block_absolute_y(0, 64, 0, pumpkin_data::Block::STONE.default_state.id);
        chunk
            .section
            .set_block_absolute_y(1, 64, 1, pumpkin_data::Block::DIRT.default_state.id);

        let mut nbt = pumpkin_nbt::compound::NbtCompound::new();
        nbt.put_string("id", "minecraft:chest".to_string());
        chunk.pending_block_entities.lock().unwrap().insert(
            pumpkin_util::math::position::BlockPos(pumpkin_util::math::vector3::Vector3::new(
                0, 64, 0,
            )),
            nbt,
        );

        let mut command = pumpkin_nbt::NbtCompound::new();
        command.put_string("id", "minecraft:command_block".to_owned());
        command.put_string("Command", "say private".to_owned());
        chunk.pending_block_entities.lock().unwrap().insert(
            pumpkin_util::math::position::BlockPos::new(2, 64, 2),
            command,
        );
        let biomes = test_biomes(&chunk);
        let packet = CChunkData::new(&chunk, &biomes, true);

        let versions = [JavaMinecraftVersion::V_26_4];

        for version in versions {
            let mut buf = Vec::new();
            let id = CChunkData::to_id(version);
            assert_ne!(id, -1, "Packet ID for version {version:?} must be valid");
            assert!(
                packet.write_packet_data(&mut buf, &version).is_ok(),
                "Failed to serialize populated chunk data for version {version:?}"
            );
            assert!(
                !buf.windows(b"say private".len())
                    .any(|bytes| bytes == b"say private")
            );
            assert!(
                !buf.is_empty(),
                "Serialized buffer must not be empty for version {version:?}"
            );
        }
    }
}
