//! Host implementation for the opt-in armor trim policy interface.
//!
//! Only `lux-gui` may install a policy, and only on the currently connected
//! player. Choices are validated before the equipment lock is taken, and the
//! equipment lock is released before any equipment broadcast or owner sync.
//! Unload cleanup is handled separately; this interface installs policy only.

use std::sync::Arc;

use pumpkin_core::entity::player::Player;
use pumpkin_data::{
    data_component_impl::EquipmentSlot, item_stack::ItemStack, trim_material::TrimMaterial,
    trim_pattern::TrimPattern,
};
use pumpkin_inventory::entity_equipment::{ArmorTrimChoice, ArmorTrimPolicy};
use wasmtime::component::Resource;

use crate::{
    armor_trim_policy_bindings::pumpkin::plugin::armor_trim_policy::{Host, TrimChoice},
    pumpkin::plugin::player::Player as WitPlayer,
    state::PluginHostState,
};

const LUX_GUI_PLUGIN_NAME: &str = "lux-gui";

const fn armor_slots() -> [EquipmentSlot; 4] {
    [
        EquipmentSlot::HEAD,
        EquipmentSlot::CHEST,
        EquipmentSlot::LEGS,
        EquipmentSlot::FEET,
    ]
}

fn canonical_pattern(id: &str) -> Option<TrimPattern> {
    let pattern = TrimPattern::from_name(id)?;
    (pattern.asset_id() == id).then_some(pattern)
}

fn canonical_material(id: &str) -> Option<TrimMaterial> {
    let material = TrimMaterial::from_name(id)?;
    (material.asset_id() == id).then_some(material)
}

fn parse_choice(choice: TrimChoice) -> Result<ArmorTrimChoice, String> {
    match (choice.pattern, choice.material) {
        (None, None) => Ok(ArmorTrimChoice::NoTrim),
        (Some(pattern), Some(material)) => {
            let pattern = canonical_pattern(&pattern)
                .ok_or_else(|| "trim pattern is not a canonical registry id".to_string())?;
            let material = canonical_material(&material)
                .ok_or_else(|| "trim material is not a canonical registry id".to_string())?;
            Ok(ArmorTrimChoice::Trim { material, pattern })
        }
        _ => Err("trim pattern and material must both be set or both absent".to_string()),
    }
}

fn parse_policy(
    head: TrimChoice,
    chest: TrimChoice,
    legs: TrimChoice,
    feet: TrimChoice,
) -> Result<ArmorTrimPolicy, String> {
    Ok(ArmorTrimPolicy {
        head: parse_choice(head)?,
        chest: parse_choice(chest)?,
        legs: parse_choice(legs)?,
        feet: parse_choice(feet)?,
    })
}

fn is_connected_player(state: &PluginHostState, player: &Arc<Player>) -> bool {
    let Some(server) = state.server.as_ref() else {
        return false;
    };
    !player.client.closed()
        && server
            .get_player_by_uuid(player.gameprofile.id)
            .is_some_and(|online| Arc::ptr_eq(player, &online))
}

fn install_policy(player: &Player, policy: ArmorTrimPolicy) -> Vec<(EquipmentSlot, ItemStack)> {
    let slots = armor_slots();
    let mut equipment = player.inventory.entity_equipment.lock_ignore_poison();
    let previous: [ItemStack; 4] = std::array::from_fn(|index| equipment.get(&slots[index]));
    equipment.install_armor_trim_policy(policy);
    slots
        .into_iter()
        .zip(previous)
        .filter_map(|(slot, previous)| {
            let current = equipment.get(&slot);
            (!current.are_equal(&previous)).then_some((slot, current))
        })
        .collect()
}

impl Host for PluginHostState {
    fn set_player_trim_policy(
        &mut self,
        player: Resource<WitPlayer>,
        head: TrimChoice,
        chest: TrimChoice,
        legs: TrimChoice,
        feet: TrimChoice,
    ) -> wasmtime::Result<Result<(), String>> {
        if self.name.as_deref() != Some(LUX_GUI_PLUGIN_NAME) {
            return Ok(Err(format!(
                "only {LUX_GUI_PLUGIN_NAME} may set an armor trim policy"
            )));
        }
        let policy = match parse_policy(head, chest, legs, feet) {
            Ok(policy) => policy,
            Err(error) => return Ok(Err(error)),
        };
        let player = self.get(&player)?.clone();
        if !is_connected_player(self, &player) {
            return Ok(Err("player is not connected".to_string()));
        }
        let changed = install_policy(&player, policy);
        if !changed.is_empty() {
            player.living_entity.send_equipment_changes(&changed);
            player.sync_inventory_to_client();
        }
        Ok(Ok(()))
    }
}
