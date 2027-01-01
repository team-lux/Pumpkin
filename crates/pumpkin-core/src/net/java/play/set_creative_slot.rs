#[allow(clippy::wildcard_imports)]
use super::*;
use crate::item::potion::PotionContents;
use pumpkin_inventory::screen_handler::player_screen_equipment_slot;

/// Vanilla `new TickThrottler(20, 1480)` for creative drops.
const DROP_SPAM_INCREMENT_STEP: i32 = 20;
const DROP_SPAM_THRESHOLD: i32 = 1480;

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

            let screen_slot = packet.slot as usize;
            let equipment_slot = player_screen_equipment_slot(screen_slot);
            let previous_stack = player_screen_handler.get_slot(screen_slot).get_stack();
            let mut stored_stack = item_stack.clone();
            let mut equipment_transitioned = false;
            if let Some(equipment_slot) = equipment_slot
                .as_ref()
                .filter(|_| (5..=8).contains(&screen_slot))
            {
                let equipment = &player.living_entity.entity_equipment;
                let mut equipment = equipment.lock_ignore_poison();
                let snapshot = equipment.snapshot_slot(equipment_slot);
                let Some(transition) =
                    equipment.transition_armor_slot_if_unchanged(&snapshot, &item_stack)
                else {
                    drop(equipment);
                    drop(player_screen_handler);
                    player.sync_inventory_to_client();
                    return Ok(());
                };
                stored_stack = transition.stored;
                equipment_transitioned = true;
            }

            if !previous_stack.are_equal(&stored_stack) {
                let equipment_stack = match (equipment_slot.as_ref(), equipment_transitioned) {
                    (Some(equipment_slot), true) => {
                        let equipment = player.living_entity.entity_equipment.lock_ignore_poison();
                        equipment.get(equipment_slot)
                    }
                    _ => item_stack.clone(),
                };
                player.sync_screen_slot_equipment(screen_slot, &equipment_stack);
            }

            if !equipment_transitioned {
                player_screen_handler
                    .get_slot(screen_slot)
                    .set_stack(stored_stack.clone());
            }
            player_screen_handler.set_received_stack(screen_slot, item_stack.clone());
            player_screen_handler.send_content_updates();
        } else if is_negative && is_legal {
            if self.drop_spam_count.load(Ordering::Relaxed) < DROP_SPAM_THRESHOLD {
                self.drop_spam_count
                    .fetch_add(DROP_SPAM_INCREMENT_STEP, Ordering::Relaxed);
                player.throw_item(item_stack);
            } else {
                warn!(
                    "Player {} was dropping items too fast in creative mode, ignoring.",
                    player.gameprofile.name
                );
            }
        }
        Ok(())
    }
}
