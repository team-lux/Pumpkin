//! Anti-Xray configuration options.

use serde::{Deserialize, Serialize};

/// Client-side ore obfuscation for Java chunk packets, following Paper's engine modes.
#[derive(Deserialize, Serialize, Clone, toml_spanner::Toml)]
#[serde(default)]
#[toml(ignore_unknown_fields, recoverable)]
pub struct AntiXrayConfig {
    /// Whether chunk packets are obfuscated for Java clients.
    #[toml(default = Self::default().enabled)]
    pub enabled: bool,
    /// Engine mode: 1 hides ores, 2 randomizes every obfuscated block, 3 randomizes per layer.
    #[toml(default = Self::default().engine_mode)]
    pub engine_mode: u8,
    /// Highest block y that is obfuscated. Rounded down to a multiple of 16 when used.
    #[toml(default = Self::default().max_block_height)]
    pub max_block_height: i32,
    /// Whether server-side solid-to-non-solid changes reveal newly exposed blocks (0 disables,
    /// 1 or 2 enables).
    #[toml(default = Self::default().update_radius)]
    pub update_radius: u8,
    /// Whether stationary lava counts as an obscuring block.
    #[toml(default = Self::default().lava_obscures)]
    pub lava_obscures: bool,
    /// Whether `pumpkin:antixray.bypass` lets a player skip obfuscation.
    #[toml(default = Self::default().use_permission)]
    pub use_permission: bool,
    /// Block names hidden from clients. Repeats increase a block's chance in modes 2 and 3.
    #[toml(default = Self::default().hidden_blocks)]
    pub hidden_blocks: Vec<String>,
    /// Block names that are also obfuscated in engine modes 2 and 3.
    #[toml(default = Self::default().replacement_blocks)]
    pub replacement_blocks: Vec<String>,
}

impl Default for AntiXrayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            engine_mode: 1,
            max_block_height: 64,
            update_radius: 2,
            lava_obscures: false,
            use_permission: false,
            hidden_blocks: [
                "copper_ore",
                "deepslate_copper_ore",
                "raw_copper_block",
                "gold_ore",
                "deepslate_gold_ore",
                "iron_ore",
                "deepslate_iron_ore",
                "raw_iron_block",
                "coal_ore",
                "deepslate_coal_ore",
                "lapis_ore",
                "deepslate_lapis_ore",
                "mossy_cobblestone",
                "obsidian",
                "chest",
                "diamond_ore",
                "deepslate_diamond_ore",
                "redstone_ore",
                "deepslate_redstone_ore",
                "clay",
                "emerald_ore",
                "deepslate_emerald_ore",
                "ender_chest",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            replacement_blocks: ["stone", "oak_planks", "deepslate"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        }
    }
}
