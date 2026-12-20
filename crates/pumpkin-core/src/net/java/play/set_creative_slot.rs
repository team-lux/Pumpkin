#[allow(clippy::wildcard_imports)]
use super::*;
use crate::item::potion::PotionContents;

impl JavaClient {
    pub fn handle_set_creative_slot(
        &self,
        player: &Arc<Player>,
        packet: SSetCreativeSlot,
    ) -> Result<(), InventoryError> {
        if player.gamemode.load() != GameMode::Creative {
            return Err(InventoryError::PermissionError);
        }
        let is_negative = packet.slot < 0;
        let valid_slot = packet.slot >= 1 && packet.slot as usize <= 45;
        let item_stack = packet
            .clicked_item
            .to_stack_for_version(&pumpkin_data::packet::CURRENT_MC_VERSION);
        let server = player.world().server.upgrade();

        // Opt-in: refuse a banned top-level potion before it enters the inventory,
        // leaving the server stack unchanged. The creative client predicted the
        // slot, so resync the authoritative contents afterwards.
        if valid_slot
            && server.as_ref().is_some_and(|server| {
                server
                    .advanced_config
                    .restrictions
                    .deny_banned_potion_creative_slot
            })
            && PotionContents::is_banned_potion_variant(&item_stack)
        {
            player.sync_inventory_to_client();
            return Ok(());
        }

        let mut creative_event =
            crate::plugin::api::events::inventory::inventory_creative::InventoryCreativeEvent::new(
                player.clone(),
                packet.slot,
                item_stack.item.registry_key.to_string(),
                item_stack.item_count,
            );
        if let Some(server) = &server {
            creative_event = server.plugin_manager.fire_blocking(server, creative_event);
        }
        if player.correct_plugin_prediction() {
            return Ok(());
        }
        if creative_event.cancelled {
            player.sync_inventory_to_client();
            return Ok(());
        }

        let is_legal =
            item_stack.is_empty() || item_stack.item_count <= item_stack.get_max_stack_size();

        if valid_slot && is_legal {
            let mut player_screen_handler = player
                .player_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            let is_armor_equipped = player_screen_handler
                .get_slot(packet.slot as usize)
                .get_stack()
                .are_equal(&item_stack);
            if !is_armor_equipped {
                player.sync_screen_slot_equipment(packet.slot as usize, &item_stack);
            }

            player_screen_handler
                .get_slot(packet.slot as usize)
                .set_stack(item_stack.clone());
            player_screen_handler.set_received_stack(packet.slot as usize, item_stack);
            player_screen_handler.send_content_updates();
            drop(player_screen_handler);
        } else if is_negative && is_legal {
            // Item drop
            player.drop_item(item_stack);
        }
        Ok(())
    }
}
