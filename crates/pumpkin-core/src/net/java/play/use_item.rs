#[allow(clippy::wildcard_imports)]
use super::*;
use crate::item::potion::PotionContents;
use crate::plugin::{
    java_remove_on_interaction_stack_in_slot_from_snapshot, potion_use_denied_in, use_denied_in,
};
use pumpkin_inventory::Inventory;
use pumpkin_inventory::player::player_inventory::{
    HandArmorSwapResult, SlotSnapshot, SnapshotSlotRemoval,
};
use pumpkin_util::version::JavaMinecraftVersion;

enum PreparedActiveHand {
    NotStarted,
    Started(u64),
    Rejected,
}

impl JavaClient {
    #[allow(clippy::too_many_lines)]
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

        let hand_snapshot = inventory.snapshot_hand(hand);
        let hand_slot = hand_snapshot.as_ref().map(SlotSnapshot::slot);

        // Remove a rule-matched stack from the exact entry hand snapshot before
        // the existing guards, callbacks, statistics, active hand, or effects
        // run. A changed slot is a conflict that stops the use and resyncs that
        // exact slot instead of deleting a replacement or consuming stale source.
        if server.has_remove_on_interaction_rules()
            && let Some(snapshot) = hand_snapshot.as_ref()
        {
            match java_remove_on_interaction_stack_in_slot_from_snapshot(
                server,
                player,
                snapshot,
                |_| true,
            ) {
                SnapshotSlotRemoval::Removed(_) | SnapshotSlotRemoval::Conflict => {
                    sync_exact_slot(player, snapshot.slot());
                    return;
                }
                SnapshotSlotRemoval::NotMatched => {}
            }
        }

        let mut item_in_hand = hand_snapshot.as_ref().map_or_else(
            || inventory.get_stack_in_hand(hand),
            |snapshot| snapshot.stack().clone(),
        );

        // Deny before the active hand, statistics, events, and effects run, so a
        // prohibited item is never used by a Java player.
        if Self::deny_banned_potion_use(player, hand, hand_slot, &item_in_hand, server) {
            return;
        }
        let denied = {
            let rules = server.deny_rules_read();
            use_denied_in(&rules, player, &item_in_hand)
        };
        if denied {
            if let Some(slot) = hand_slot {
                force_inventory_slot(player, slot);
            } else {
                force_hand_slot(player, hand);
            }
            return;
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
        // before counting the use so a prohibited stack or one that replaced the
        // captured stack is denied instead of recorded.
        if server.advanced_config.restrictions.deny_banned_potion_use {
            let current_in_hand = inventory.get_stack_in_hand(hand);
            if Self::deny_banned_potion_use(player, hand, hand_slot, &current_in_hand, server) {
                return;
            }
        }
        let current_in_hand = inventory.get_stack_in_hand(hand);
        let (item_denied, current_denied) = {
            let rules = server.deny_rules_read();
            (
                use_denied_in(&rules, player, &item_in_hand),
                use_denied_in(&rules, player, &current_in_hand),
            )
        };
        if item_denied || current_denied {
            if let Some(slot) = hand_slot {
                force_inventory_slot(player, slot);
            } else {
                force_hand_slot(player, hand);
            }
            return;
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
        let prepared_generation = match Self::prepare_hand_item_for_use(
            player,
            hand,
            hand_snapshot.as_ref(),
            &mut item_in_hand,
        ) {
            PreparedActiveHand::NotStarted => None,
            PreparedActiveHand::Started(generation) => Some(generation),
            PreparedActiveHand::Rejected => return,
        };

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
                    if let Some(generation) = prepared_generation {
                        player
                            .living_entity
                            .clear_active_hand_if_generation(generation);
                    }
                    if let Some(slot) = hand_slot {
                        force_inventory_slot(player, slot);
                    } else {
                        force_hand_slot(player, hand);
                    }
                    return;
                }
                server.item_registry.on_use_with_rotation_with_snapshot(
                    &stack_for_use,
                    player,
                    use_yaw,
                    use_pitch,
                    hand,
                    hand_snapshot.as_ref(),
                );
            }
        }}
    }

    /// Whether the held stack is a prohibited potion variant that must be denied.
    ///
    /// A Java client predicts the item decrement for splash and lingering throws,
    /// so a denied throw sends the authoritative hand slot back instead of letting
    /// the client keep the predicted count.
    fn deny_banned_potion_use(
        player: &Arc<Player>,
        hand: Hand,
        hand_slot: Option<usize>,
        stack: &ItemStack,
        server: &Arc<Server>,
    ) -> bool {
        if !server.advanced_config.restrictions.deny_banned_potion_use
            || !PotionContents::is_banned_potion_variant(stack)
        {
            return false;
        }

        if stack.item.id == Item::SPLASH_POTION.id || stack.item.id == Item::LINGERING_POTION.id {
            if let Some(slot) = hand_slot {
                force_inventory_slot(player, slot);
            } else {
                force_hand_slot(player, hand);
            }
        }
        true
    }

    fn prepare_hand_item_for_use(
        player: &Arc<Player>,
        hand: Hand,
        hand_snapshot: Option<&SlotSnapshot>,
        held: &mut ItemStack,
    ) -> PreparedActiveHand {
        let inventory = player.inventory();
        let mut prepared = PreparedActiveHand::NotStarted;

        let group = held
            .get_use_cooldown()
            .and_then(|c| c.cooldown_group.clone())
            .unwrap_or_else(|| held.item.registry_key.to_string());
        if player.is_on_cooldown(&group) {
            return PreparedActiveHand::NotStarted;
        }

        if held.get_data_component::<ConsumableImpl>().is_some()
            || held.get_data_component::<BlocksAttacksImpl>().is_some()
            || held
                .get_data_component::<pumpkin_data::data_component_impl::KineticWeaponImpl>()
                .is_some()
        {
            // If its food we want to make sure we can actually consume it
            let can_use = held
                .get_data_component::<FoodImpl>()
                .is_none_or(|food| player.can_eat(food.can_always_eat));
            if can_use {
                if let Some(snapshot) = hand_snapshot {
                    prepared = match player.start_active_hand_from_snapshot(
                        hand,
                        snapshot,
                        held.get_max_use_time(),
                    ) {
                        crate::entity::living::ActiveUseStart::Started(generation) => {
                            PreparedActiveHand::Started(generation)
                        }
                        crate::entity::living::ActiveUseStart::Rejected => {
                            return PreparedActiveHand::Rejected;
                        }
                    };
                } else {
                    prepared = PreparedActiveHand::Started(
                        player.living_entity.set_active_hand_with_source(
                            hand,
                            held.clone(),
                            held.get_max_use_time(),
                            None,
                        ),
                    );
                }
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
            if slot.slot_type() == pumpkin_data::data_component_impl::EquipmentType::HumanoidArmor {
                let Some(hand_snapshot) = hand_snapshot else {
                    return prepared;
                };
                let armor_snapshot = inventory
                    .entity_equipment
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .snapshot_slot(&slot);
                match inventory.swap_hand_to_armor_if_unchanged(
                    hand,
                    hand_snapshot,
                    &armor_snapshot,
                    player.gamemode.load() == GameMode::Creative,
                ) {
                    HandArmorSwapResult::Swapped(swapped) => {
                        player.enqueue_equipment_change(&slot, &swapped.equipped);
                        if let Some(displaced) = swapped.displaced {
                            inventory.offer(displaced, false, player.as_ref());
                        }
                        sync_exact_slot(player, hand_snapshot.slot());
                        if let Some(armor_slot) = inventory
                            .equipment_slots
                            .iter()
                            .find_map(|(index, mapped)| (*mapped == slot).then_some(*index))
                        {
                            force_inventory_slot(player, armor_slot);
                        }
                        player
                            .player_screen_handler
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .send_content_updates();
                    }
                    HandArmorSwapResult::Conflict => {
                        sync_exact_slot(player, hand_snapshot.slot());
                        if let Some(armor_slot) = inventory
                            .equipment_slots
                            .iter()
                            .find_map(|(index, mapped)| (*mapped == slot).then_some(*index))
                        {
                            force_inventory_slot(player, armor_slot);
                        }
                        let current = inventory
                            .entity_equipment
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .get(&slot);
                        player
                            .living_entity
                            .send_equipment_changes(&[(slot, current)]);
                        if let PreparedActiveHand::Started(generation) = prepared {
                            player
                                .living_entity
                                .clear_active_hand_if_generation(generation);
                        }
                        return PreparedActiveHand::Rejected;
                    }
                    HandArmorSwapResult::Unchanged => {}
                }
                return prepared;
            }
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
                return prepared;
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
        prepared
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

/// Removes a rule-matched stack from the exact hand snapshot and resynchronizes
/// that exact slot.
///
/// The hand snapshot is taken once for the supplied hand (the selected hotbar
/// slot or the fixed off-hand slot). A snapshot conflict removes nothing but
/// still resynchronizes the exact slot and stops the interaction. Uninspectable
/// named-potion candidates are preserved and treated as no matching removal.
#[must_use]
pub(crate) fn remove_hand_on_interaction(player: &Player, server: &Server, hand: Hand) -> bool {
    if !server.has_remove_on_interaction_rules() {
        return false;
    }
    let inventory = player.inventory();
    let Some(snapshot) = inventory.snapshot_hand(hand) else {
        return false;
    };
    match java_remove_on_interaction_stack_in_slot_from_snapshot(server, player, &snapshot, |_| {
        true
    }) {
        SnapshotSlotRemoval::Removed(_) | SnapshotSlotRemoval::Conflict => {
            sync_exact_slot(player, snapshot.slot());
            true
        }
        SnapshotSlotRemoval::NotMatched => false,
    }
}

/// Sends the authoritative stack for a hand slot as a single container slot
/// update.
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
    force_inventory_slot(player, slot_index);
}

/// Sends the authoritative stack for one exact player inventory slot, including
/// the matching hand equipment update when that slot is the current main hand
/// or the off hand.
///
/// The supplied slot index is used as supplied and is never resolved from the
/// selected hotbar slot. The main-hand equipment update holds the selection
/// lock from the selected-slot check through equipment attribute application
/// and packet send, so a concurrent selection change cannot apply the wrong
/// stack's modifiers; `send_equipment_changes` runs no guest callback. The
/// off-hand update is independent of selection.
pub(crate) fn sync_exact_slot(player: &Player, slot_index: usize) {
    force_inventory_slot(player, slot_index);
    if slot_index == PlayerInventory::OFF_HAND_SLOT {
        let stack = player.inventory.get_slot(slot_index);
        player
            .living_entity
            .send_equipment_changes(&[(EquipmentSlot::OFF_HAND, stack)]);
        return;
    }
    let _ = player
        .inventory
        .with_selected_hotbar_slot(slot_index, |_selection_generation| {
            let stack = player.inventory.get_slot(slot_index);
            player
                .living_entity
                .send_equipment_changes(&[(EquipmentSlot::MAIN_HAND, stack)]);
        });
}

/// Sends the authoritative stack for one exact player inventory slot as a single
/// container slot update.
///
/// The supplied slot index is used as-is and is never resolved from the selected
/// hotbar slot. The current stack in that exact slot is read at send time, then
/// only that slot is sent.
pub(crate) fn force_inventory_slot(player: &Player, slot_index: usize) {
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
        if send_inventory_slot(&*handler, &inventory, slot_index, &stack) {
            return;
        }
    }

    // Container menus omit the offhand slot; the player inventory window holds it.
    let handler = player
        .player_screen_handler
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    send_inventory_slot(&*handler, &inventory, slot_index, &stack);
}

fn send_inventory_slot(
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
