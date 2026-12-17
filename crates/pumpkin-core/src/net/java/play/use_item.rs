#[allow(clippy::wildcard_imports)]
use super::*;
use crate::item::potion::PotionContents;
use crate::plugin::potion_use_denied_in;
use pumpkin_inventory::Inventory;
use pumpkin_util::version::JavaMinecraftVersion;

impl JavaClient {
    pub fn handle_use_item(&self, player: &Arc<Player>, use_item: &SUseItem, server: &Arc<Server>) {
        if !player.has_client_loaded() {
            return;
        }
        player.update_last_action_time();

        let inventory = player.inventory();
        let Ok(hand) = Hand::from_packet_id(use_item.hand.0) else {
            self.try_kick(&TextComponent::text("InvalidHand"));
            return;
        };
        if self.version.load() >= JavaMinecraftVersion::V_1_21
            && (!use_item.yaw.is_finite() || !use_item.pitch.is_finite())
        {
            self.try_kick(&TextComponent::text("Invalid item use rotation"));
            return;
        }
        self.update_sequence(use_item.sequence.0);

        let mut item_in_hand = inventory.get_stack_in_hand(hand);

        // Deny before the active hand, statistics, events, and effects run, so a
        // prohibited variant is never consumed by a Java player.
        if Self::deny_banned_potion_use(player, hand, &item_in_hand, server) {
            return;
        }
        if PotionContents::is_potion_item(&item_in_hand) {
            let denied = {
                let rules = server.deny_rules_read();
                potion_use_denied_in(&rules, player, &item_in_hand)
            };
            if denied {
                Self::resync_denied_potion_use(player, hand, &item_in_hand);
                return;
            }
        }

        let mut consume_event =
            crate::plugin::api::events::player::player_item_consume::PlayerItemConsumeEvent::new(
                player.clone(),
                item_in_hand.item.registry_key.to_string(),
            );
        consume_event = server.plugin_manager.fire_blocking(server, consume_event);
        if consume_event.cancelled {
            return;
        }

        // The consume event can change the held stack. Recheck the actual stack
        // before counting the use so a prohibited variant that replaced the
        // captured one is denied instead of recorded.
        if server.advanced_config.restrictions.deny_banned_potion_use {
            let current_in_hand = inventory.get_stack_in_hand(hand);
            if Self::deny_banned_potion_use(player, hand, &current_in_hand, server) {
                return;
            }
        }
        if PotionContents::is_potion_item(&item_in_hand) {
            let current_in_hand = inventory.get_stack_in_hand(hand);
            let (item_denied, current_denied) = {
                let rules = server.deny_rules_read();
                (
                    potion_use_denied_in(&rules, player, &item_in_hand),
                    potion_use_denied_in(&rules, player, &current_in_hand),
                )
            };
            if item_denied || current_denied {
                let denied_stack = if item_denied {
                    &item_in_hand
                } else {
                    &current_in_hand
                };
                Self::resync_denied_potion_use(player, hand, denied_stack);
                return;
            }
        }

        let (item_id, _item) = (item_in_hand.item.id, item_in_hand.item);
        player.increment_stat(StatisticCategory::Used, item_id as i32, 1);

        let hit = player.world().clip(&pumpkin_world::clip::ClipContext::new(
            player.eye_position(),
            player.eye_position().add(
                &(Vector3::rotation_vector(f64::from(use_item.pitch), f64::from(use_item.yaw))
                    * 4.5),
            ),
            pumpkin_world::clip::ClipBlock::Outline,
            pumpkin_world::clip::ClipFluid::None,
        ));

        let event = if hit.is_miss {
            PlayerInteractEvent::new(
                player,
                InteractAction::RightClickAir,
                &Block::AIR,
                None,
                None,
                hand,
            )
        } else {
            let hit_pos = hit.block_pos;
            PlayerInteractEvent::new(
                player,
                InteractAction::RightClickBlock,
                player.world().get_block(&hit_pos),
                Some(hit_pos),
                Some(hit.direction),
                hand,
            )
        };
        let (item_for_use, stack_for_use) = (item_in_hand.item, item_in_hand.clone());
        let (use_yaw, use_pitch) = if self.version.load() >= JavaMinecraftVersion::V_1_21 {
            (use_item.yaw, use_item.pitch)
        } else {
            player.rotation()
        };
        Self::prepare_hand_item_for_use(player, hand, &mut item_in_hand);

        if !Self::should_continue_use_after_fish_event(server, player, hand, item_for_use) {
            return;
        }

        send_cancellable_blocking! {{
            server;
            event;
            'after: {
                let denied = if PotionContents::is_potion_item(&stack_for_use) {
                    let current_in_hand = inventory.get_stack_in_hand(hand);
                    let rules = server.deny_rules_read();
                    let denied = potion_use_denied_in(&rules, player, &stack_for_use)
                        || potion_use_denied_in(&rules, player, &current_in_hand);
                    drop(rules);
                    denied
                } else {
                    false
                };
                if denied {
                    player.living_entity.clear_active_hand();
                    force_hand_slot(player, hand);
                    return;
                }
                server
                    .item_registry
                    .on_use_with_rotation(&stack_for_use, player, use_yaw, use_pitch, hand);
            }
        }}
    }

    /// Resyncs a denied potion stack at Java use entry.
    ///
    /// Splash and lingering throws predict an immediate item decrement, so a
    /// denied throw sends the authoritative hand slot back.
    fn resync_denied_potion_use(player: &Player, hand: Hand, stack: &ItemStack) {
        if stack.item.id == Item::SPLASH_POTION.id || stack.item.id == Item::LINGERING_POTION.id {
            force_hand_slot(player, hand);
        }
    }

    /// Whether the held stack is a prohibited potion variant that must be denied.
    ///
    /// A Java client predicts the item decrement for splash and lingering throws,
    /// so a denied throw sends the authoritative hand slot back instead of letting
    /// the client keep the predicted count.
    fn deny_banned_potion_use(
        player: &Arc<Player>,
        hand: Hand,
        stack: &ItemStack,
        server: &Arc<Server>,
    ) -> bool {
        if !server.advanced_config.restrictions.deny_banned_potion_use
            || !PotionContents::is_banned_potion_variant(stack)
        {
            return false;
        }

        if stack.item.id == Item::SPLASH_POTION.id || stack.item.id == Item::LINGERING_POTION.id {
            force_hand_slot(player, hand);
        }
        true
    }

    fn prepare_hand_item_for_use(player: &Arc<Player>, hand: Hand, held: &mut ItemStack) {
        let inventory = player.inventory();

        let group = held
            .get_use_cooldown()
            .and_then(|c| c.cooldown_group.clone())
            .unwrap_or_else(|| held.item.registry_key.to_string());
        if player.is_on_cooldown(&group) {
            return;
        }

        if held.get_data_component::<ConsumableImpl>().is_some()
            || held.get_data_component::<BlocksAttacksImpl>().is_some()
            || held
                .get_data_component::<pumpkin_data::data_component_impl::KineticWeaponImpl>()
                .is_some()
        {
            // If its food we want to make sure we can actually consume it
            if let Some(food) = held.get_data_component::<FoodImpl>() {
                if player.can_eat(food.can_always_eat) {
                    player.living_entity.set_active_hand(
                        hand,
                        held.clone(),
                        held.get_max_use_time(),
                    );
                }
            } else {
                player
                    .living_entity
                    .set_active_hand(hand, held.clone(), held.get_max_use_time());
            }
        }
        let equipment_slot = held
            .get_data_component::<EquippableImpl>()
            .filter(|equippable| {
                equippable.swappable
                    && (equippable.slot.slot_type()
                        == pumpkin_data::data_component_impl::EquipmentType::HumanoidArmor
                        || matches!(equippable.slot, EquipmentSlot::OffHand(_)))
                    && equippable.allowed_entities.as_ref().is_none_or(|allowed| {
                        allowed.contains(&pumpkin_data::entity::EntityType::PLAYER)
                    })
            })
            .map(|equippable| equippable.slot.clone());
        if let Some(slot) = equipment_slot {
            // The equipment lock has to be released before touching the hand again:
            // the off hand lives in the same map, so holding it here would deadlock.
            let current_equipped = inventory
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&slot);
            let gamemode = player.gamemode.load();
            if (current_equipped.has_prevent_armor_change() && gamemode != GameMode::Creative)
                || current_equipped.are_items_and_components_equal(held)
            {
                return;
            }

            let equipped = if held.item_count <= 1 {
                let swapped_to_eq = if gamemode == GameMode::Creative {
                    held.clone()
                } else {
                    held.copy_with_count(1)
                };
                if gamemode != GameMode::Creative || !current_equipped.is_empty() {
                    *held = current_equipped;
                }
                swapped_to_eq
            } else {
                let swapped_to_eq = held.copy_with_count(1);
                held.decrement_unless_creative(gamemode, 1);
                if !current_equipped.is_empty() {
                    inventory.offer(current_equipped, false, player.as_ref());
                }
                swapped_to_eq
            };

            player.enqueue_equipment_change(&slot, &equipped);
            inventory
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .put(&slot, equipped);
            inventory.set_stack_in_hand(hand, held.clone());
            player
                .player_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .send_content_updates();
        }
    }

    fn should_continue_use_after_fish_event(
        server: &Arc<Server>,
        player: &Arc<Player>,
        hand: Hand,
        item_for_use: &Item,
    ) -> bool {
        if item_for_use.id != Item::FISHING_ROD.id {
            return true;
        }

        // TODO: Apply fishing rod durability on retrieval based on catch type.
        let mut fish_event = PlayerFishEvent::new(
            player.clone(),
            None,
            uuid::Uuid::nil(),
            String::new(),
            PlayerFishState::Fishing,
            hand,
            0,
        );
        fish_event = server.plugin_manager.fire_blocking(server, fish_event);
        !fish_event.cancelled
    }
}

/// Sends the authoritative stack for a hand slot as a single container slot update.
///
/// `sync_hand_slot` goes through the screen handler diff, which sees no
/// server-side change after a denied use, so the client keeps its predicted item
/// count. This resolves the slot and reads its item at send time, then sends only
/// that slot.
pub(crate) fn force_hand_slot(player: &Player, hand: Hand) {
    let slot_index = if matches!(hand, Hand::Right) {
        player.inventory.get_selected_slot() as usize
    } else {
        PlayerInventory::OFF_HAND_SLOT
    };
    let stack = player.inventory.get_slot(slot_index);
    let inventory: Arc<dyn Inventory> = player.inventory.clone();

    let current = player
        .current_screen_handler
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    {
        let handler = current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if send_hand_slot(&*handler, &inventory, slot_index, &stack) {
            return;
        }
    }

    // Container menus omit the offhand slot; the player inventory window holds it.
    let handler = player
        .player_screen_handler
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    send_hand_slot(&*handler, &inventory, slot_index, &stack);
}

fn send_hand_slot(
    handler: &dyn ScreenHandler,
    inventory: &Arc<dyn Inventory>,
    slot_index: usize,
    stack: &ItemStack,
) -> bool {
    let Some(screen_slot) = handler.get_slot_index(inventory, slot_index) else {
        return false;
    };
    let behaviour = handler.get_behaviour();
    if let Some(sync_handler) = behaviour.sync_handler.as_ref() {
        let next_revision = behaviour.next_revision();
        sync_handler.update_slot(behaviour, screen_slot, stack, next_revision);
    }
    true
}
