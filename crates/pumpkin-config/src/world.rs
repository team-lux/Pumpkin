use serde::{Deserialize, Deserializer, Serialize};

use crate::{antixray::AntiXrayConfig, chunk::ChunkConfig, lighting::LightingEngineConfig};

/// Configuration for world and level-specific settings.
///
/// Currently, it includes chunk-related options; more settings may be added later.
#[derive(Deserialize, Serialize, Clone, toml_spanner::Toml)]
#[toml(ignore_unknown_fields, recoverable)]
pub struct LevelConfig {
    /// Configuration for chunk behaviour and management.
    #[toml(default = Self::default().chunk)]
    pub chunk: ChunkConfig,
    /// Configuration for lighting engine propagation mode.
    #[serde(default)]
    #[toml(default = Self::default().lighting)]
    pub lighting: LightingEngineConfig,
    /// Number of ticks between autosave checks. If 0, autosave is disabled.
    #[serde(default = "default_autosave_ticks")]
    #[toml(default = Self::default().autosave_ticks)]
    pub autosave_ticks: u64,
    /// Margins for ticking entities in parallel islands.
    #[serde(default)]
    #[toml(default = Self::default().entity_islands)]
    pub entity_islands: EntityIslandsConfig,
    /// Client-side ore obfuscation for Java chunk packets.
    #[serde(default)]
    #[toml(default = Self::default().anti_xray)]
    pub anti_xray: AntiXrayConfig,
    /// Threads that read and write region files; 0 picks the core count, at least 16.
    /// Raise it for storage with high latency, such as network volumes.
    #[serde(default)]
    #[toml(default = Self::default().chunk_io_threads)]
    pub chunk_io_threads: usize,
    /// Natural mob spawning limits, cadence, despawn ranges, and spawn range.
    #[serde(default)]
    #[toml(default = Self::default().mob_spawning)]
    pub mob_spawning: MobSpawningConfig,
    /// Tick separate regions in parallel. If a region falls behind, other regions
    /// can start their next tick unless they need to interact with it.
    /// With plugins loaded, all regions finish before the next tick.
    #[serde(default, alias = "region_tick_preparation")]
    #[toml(default = Self::default().region_tick_scheduler, alias = "region_tick_preparation")]
    pub region_tick_scheduler: bool,
    /// Only load chunks already saved as complete (full status) chunks.
    /// Missing, unreadable, or partially generated chunks fail to load
    /// instead of being generated; their stored data is left untouched.
    #[serde(default)]
    #[toml(default = Self::default().prebuilt_only)]
    pub prebuilt_only: bool,
    // TODO: More options
}

/// Natural mob spawning configuration. A limit or interval of `-1` keeps the
/// vanilla value; `0` disables spawning for that category. Values below `-1`
/// also keep the vanilla value.
#[derive(Deserialize, Serialize, Clone, Copy, toml_spanner::Toml)]
#[serde(default)]
#[toml(ignore_unknown_fields, recoverable)]
pub struct MobSpawningConfig {
    /// Use each nearby player's category allowance instead of the scaled global cap.
    #[toml(default = Self::default().per_player_mob_spawns)]
    pub per_player_mob_spawns: bool,
    /// Per-category limits on naturally spawned mobs.
    #[toml(default = Self::default().spawn_limits)]
    pub spawn_limits: SpawnLimitsConfig,
    /// Ticks between natural spawn attempts, per category.
    #[toml(default = Self::default().ticks_per_spawn)]
    pub ticks_per_spawn: TicksPerSpawnConfig,
    /// Per-category despawn ranges in blocks.
    #[toml(default = Self::default().despawn_ranges)]
    pub despawn_ranges: DespawnRangesConfig,
    /// Chunk radius around a player in which natural spawn attempts run and
    /// which sizes the global cap when enabled. Negative values keep the default; the
    /// effective value is bounded by the chunk-view lookup range.
    #[toml(default = Self::default().spawn_range)]
    pub spawn_range: i32,
}

/// Default spawn range in chunks.
pub const DEFAULT_SPAWN_RANGE: i32 = 8;

impl Default for MobSpawningConfig {
    fn default() -> Self {
        Self {
            per_player_mob_spawns: false,
            spawn_limits: SpawnLimitsConfig::default(),
            ticks_per_spawn: TicksPerSpawnConfig::default(),
            despawn_ranges: DespawnRangesConfig::default(),
            spawn_range: DEFAULT_SPAWN_RANGE,
        }
    }
}

/// Per-category natural spawn limits. `-1` keeps the vanilla limit; `0` disables.
#[derive(Deserialize, Serialize, Clone, Copy, toml_spanner::Toml)]
#[serde(default)]
#[toml(ignore_unknown_fields, recoverable)]
pub struct SpawnLimitsConfig {
    #[toml(default = Self::default().monster)]
    /// Monster.
    pub monster: i32,
    #[toml(default = Self::default().creature)]
    /// Creature.
    pub creature: i32,
    #[toml(default = Self::default().ambient)]
    /// Ambient.
    pub ambient: i32,
    #[toml(default = Self::default().axolotls)]
    /// Axolotls.
    pub axolotls: i32,
    #[toml(default = Self::default().underground_water_creature)]
    /// Underground water creature.
    pub underground_water_creature: i32,
    #[toml(default = Self::default().water_creature)]
    /// Water creature.
    pub water_creature: i32,
    #[toml(default = Self::default().water_ambient)]
    /// Water ambient.
    pub water_ambient: i32,
}

impl Default for SpawnLimitsConfig {
    fn default() -> Self {
        Self {
            monster: -1,
            creature: -1,
            ambient: -1,
            axolotls: -1,
            underground_water_creature: -1,
            water_creature: -1,
            water_ambient: -1,
        }
    }
}

/// Ticks between natural spawn attempts per category. `-1` keeps the vanilla
/// cadence (400 for persistent categories, 1 otherwise); `0` disables.
#[derive(Deserialize, Serialize, Clone, Copy, toml_spanner::Toml)]
#[serde(default)]
#[toml(ignore_unknown_fields, recoverable)]
pub struct TicksPerSpawnConfig {
    #[toml(default = Self::default().monster)]
    /// Monster.
    pub monster: i32,
    #[toml(default = Self::default().creature)]
    /// Creature.
    pub creature: i32,
    #[toml(default = Self::default().ambient)]
    /// Ambient.
    pub ambient: i32,
    #[toml(default = Self::default().axolotls)]
    /// Axolotls.
    pub axolotls: i32,
    #[toml(default = Self::default().underground_water_creature)]
    /// Underground water creature.
    pub underground_water_creature: i32,
    #[toml(default = Self::default().water_creature)]
    /// Water creature.
    pub water_creature: i32,
    #[toml(default = Self::default().water_ambient)]
    /// Water ambient.
    pub water_ambient: i32,
}

impl Default for TicksPerSpawnConfig {
    fn default() -> Self {
        Self {
            monster: -1,
            creature: -1,
            ambient: -1,
            axolotls: -1,
            underground_water_creature: -1,
            water_creature: -1,
            water_ambient: -1,
        }
    }
}

/// Soft and hard despawn distances in blocks for one category. `-1` keeps the
/// vanilla distance (soft 32; hard 128, or 64 for water ambient).
#[derive(Deserialize, Serialize, Clone, Copy, toml_spanner::Toml)]
#[serde(default)]
#[toml(ignore_unknown_fields, recoverable)]
pub struct DespawnRangeConfig {
    /// Beyond this distance a mob can randomly despawn after being idle.
    #[toml(default = Self::default().soft)]
    pub soft: i32,
    /// Beyond this distance a mob despawns immediately.
    #[toml(default = Self::default().hard)]
    pub hard: i32,
}

impl Default for DespawnRangeConfig {
    fn default() -> Self {
        Self { soft: -1, hard: -1 }
    }
}

/// Per-category despawn ranges.
#[derive(Default, Deserialize, Serialize, Clone, Copy, toml_spanner::Toml)]
#[serde(default)]
#[toml(ignore_unknown_fields, recoverable)]
pub struct DespawnRangesConfig {
    #[toml(default = Self::default().monster)]
    /// Monster.
    pub monster: DespawnRangeConfig,
    #[toml(default = Self::default().creature)]
    /// Creature.
    pub creature: DespawnRangeConfig,
    #[toml(default = Self::default().ambient)]
    /// Ambient.
    pub ambient: DespawnRangeConfig,
    #[toml(default = Self::default().axolotls)]
    /// Axolotls.
    pub axolotls: DespawnRangeConfig,
    #[toml(default = Self::default().underground_water_creature)]
    /// Underground water creature.
    pub underground_water_creature: DespawnRangeConfig,
    #[toml(default = Self::default().water_creature)]
    /// Water creature.
    pub water_creature: DespawnRangeConfig,
    #[toml(default = Self::default().water_ambient)]
    /// Water ambient.
    pub water_ambient: DespawnRangeConfig,
}

/// Safety margins for ticking entities in parallel islands. Lower values tick more entities in
/// parallel but can let interactions run out of tick order.
#[derive(Deserialize, Serialize, Clone, Copy, toml_spanner::Toml)]
#[serde(default)]
#[toml(ignore_unknown_fields, recoverable)]
pub struct EntityIslandsConfig {
    /// Blocks an entity whose tick is not audited can reach beyond its follow range.
    #[serde(deserialize_with = "EntityIslandsConfig::deserialize_unaudited_reach")]
    #[toml(default = Self::default().unaudited_reach, with = unaudited_reach)]
    pub unaudited_reach: f64,
    /// Blocks a hit from such an entity can throw an audited one in a tick. Raise it for TNT
    /// cannons.
    #[serde(deserialize_with = "EntityIslandsConfig::deserialize_knockback_reach")]
    #[toml(default = Self::default().knockback_reach, with = knockback_reach)]
    pub knockback_reach: f64,
}

impl EntityIslandsConfig {
    fn deserialize_unaudited_reach<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<f64, D::Error> {
        deserialize_margin(deserializer, Self::default().unaudited_reach)
    }

    fn deserialize_knockback_reach<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<f64, D::Error> {
        deserialize_margin(deserializer, Self::default().knockback_reach)
    }
}

fn deserialize_margin<'de, D: Deserializer<'de>>(
    deserializer: D,
    fallback: f64,
) -> Result<f64, D::Error> {
    let value = f64::deserialize(deserializer)?;
    Ok(if value.is_finite() {
        value.max(0.0)
    } else {
        fallback
    })
}

impl Default for EntityIslandsConfig {
    fn default() -> Self {
        Self {
            unaudited_reach: 16.0,
            knockback_reach: 4.0,
        }
    }
}

const fn default_autosave_ticks() -> u64 {
    6000 // Default to 5 minutes at 20 TPS
}

impl Default for LevelConfig {
    fn default() -> Self {
        Self {
            chunk: ChunkConfig::default(),
            lighting: LightingEngineConfig::default(),
            autosave_ticks: default_autosave_ticks(),
            entity_islands: EntityIslandsConfig::default(),
            anti_xray: AntiXrayConfig::default(),
            chunk_io_threads: 0,
            mob_spawning: MobSpawningConfig::default(),
            region_tick_scheduler: false,
            prebuilt_only: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_level_config_enables_autosave() {
        assert_eq!(LevelConfig::default().autosave_ticks, 6000);
    }

    #[test]
    fn generated_config_round_trip_keeps_autosave_enabled() {
        let generated = toml::to_string(&LevelConfig::default()).unwrap();
        let reloaded: LevelConfig = toml::from_str(&generated).unwrap();
        assert_eq!(reloaded.autosave_ticks, 6000);
    }

    #[test]
    fn an_explicit_zero_still_disables_autosave() {
        let disabled = LevelConfig {
            autosave_ticks: 0,
            ..LevelConfig::default()
        };
        let generated = toml::to_string(&disabled).unwrap();
        let reloaded: LevelConfig = toml::from_str(&generated).unwrap();
        assert_eq!(reloaded.autosave_ticks, 0);
    }
}

mod unaudited_reach {
    pub fn from_toml<'de>(
        ctx: &mut toml_spanner::Context<'de>,
        item: &toml_spanner::Item<'de>,
    ) -> Result<f64, toml_spanner::Failed> {
        super::toml_margin(
            ctx,
            item,
            super::EntityIslandsConfig::default().unaudited_reach,
        )
    }
}

mod knockback_reach {
    pub fn from_toml<'de>(
        ctx: &mut toml_spanner::Context<'de>,
        item: &toml_spanner::Item<'de>,
    ) -> Result<f64, toml_spanner::Failed> {
        super::toml_margin(
            ctx,
            item,
            super::EntityIslandsConfig::default().knockback_reach,
        )
    }
}

fn toml_margin<'de>(
    ctx: &mut toml_spanner::Context<'de>,
    item: &toml_spanner::Item<'de>,
    fallback: f64,
) -> Result<f64, toml_spanner::Failed> {
    let value = <f64 as toml_spanner::FromToml>::from_toml(ctx, item)?;
    Ok(if value.is_finite() {
        value.max(0.0)
    } else {
        fallback
    })
}
