//! Player inventory screen handler.
//!
//! This module handles the player's inventory screen (opened with E key).
//! It includes:
//! - The 2x2 crafting grid (inventory crafting)
//! - Armor slots (head, chest, legs, feet)
//! - Main inventory (27 slots)
//! - Hotbar (9 slots)
//! - Offhand slot
//!
//! # Slot Layout
//!
//! The player screen handler uses the following slot indices:
//! - 0: Crafting result
//! - 1-4: Crafting grid (2x2)
//! - 5-8: Armor slots (head, chest, legs, feet)
//! - 9-35: Main inventory
//! - 36-44: Hotbar
//! - 45: Offhand

use super::player_inventory::PlayerInventory;
use crate::crafting::crafting_inventory::CraftingInventory;
use crate::crafting::crafting_screen_handler::CraftingScreenHandler;
use crate::crafting::recipes::{RecipeFinderScreenHandler, RecipeInputInventory};
use crate::entity_equipment::EquipmentSlotSnapshot;
use crate::inventory::Inventory;
use crate::screen_handler::{
    InventoryPlayer, ScreenHandler, ScreenHandlerBehaviour, player_screen_equipment_slot,
};
use crate::slot::{ArmorSlot, NormalSlot, Slot};
use crate::storage_identity::StorageIdentity;
use pumpkin_data::data_component_impl::{EquipmentSlot, EquipmentType, EquippableImpl};
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::screen::WindowType;
use std::any::Any;
use std::sync::{Arc, PoisonError};

/// Screen handler for the player's inventory.
///
/// Manages the player's inventory UI including crafting, armor, and
/// the main inventory. This is the default screen shown when pressing E.
pub struct PlayerScreenHandler {
    /// Core screen handler behavior (slots, sync ID, listeners).
    behaviour: ScreenHandlerBehaviour,
    /// The 2x2 crafting grid inventory.
    crafting_inventory: Arc<dyn RecipeInputInventory>,
}

impl RecipeFinderScreenHandler for PlayerScreenHandler {}

impl CraftingScreenHandler<CraftingInventory> for PlayerScreenHandler {}

// TODO: Fully implement this
impl PlayerScreenHandler {
    /// Equipment slot order for armor display.
    const EQUIPMENT_SLOT_ORDER: [EquipmentSlot; 4] = [
        EquipmentSlot::HEAD,
        EquipmentSlot::CHEST,
        EquipmentSlot::LEGS,
        EquipmentSlot::FEET,
    ];

    /// Checks if a slot index is in the hotbar.
    ///
    /// Hotbar slots are 36-44 in the protocol (0-indexed 36-44).
    #[must_use]
    pub fn is_in_hotbar(slot: u8) -> bool {
        (36..=45).contains(&slot)
    }

    /// Gets a slot by its index.
    pub fn get_slot(&self, slot: usize) -> Arc<dyn Slot> {
        self.behaviour.slots[slot].clone()
    }

    /// Creates a new player screen handler.
    ///
    /// # Arguments
    /// - `player_inventory` - The player's inventory
    /// - `window_type` - The window type (usually None for player inventory)
    /// - `sync_id` - The synchronization ID
    pub fn new(
        player_inventory: &Arc<PlayerInventory>,
        window_type: Option<WindowType>,
        sync_id: u8,
        provider: Option<Arc<dyn crate::crafting::recipe_provider::RecipeProvider>>,
    ) -> Self {
        let crafting_inventory: Arc<dyn RecipeInputInventory> =
            Arc::new(CraftingInventory::new(2, 2));

        let mut player_screen_handler = Self {
            behaviour: ScreenHandlerBehaviour::new(sync_id, window_type),
            crafting_inventory: crafting_inventory.clone(),
        };

        player_screen_handler.add_recipe_slots(crafting_inventory, provider);

        // Add armor slots (head, chest, legs, feet)
        for i in 0..4 {
            player_screen_handler.add_slot(Arc::new(ArmorSlot::new(
                player_inventory.clone(),
                39 - i,
                Self::EQUIPMENT_SLOT_ORDER[i].clone(),
            )));
        }

        let player_inventory: Arc<dyn Inventory> = player_inventory.clone();

        // Add main inventory and hotbar
        player_screen_handler.add_player_slots(&player_inventory);

        // Offhand slot (index 40 in player inventory, 45 in screen handler)
        // TODO: onEquipStack callback for offhand
        player_screen_handler.add_slot(Arc::new(NormalSlot::new(player_inventory.clone(), 40)));

        player_screen_handler
    }

    fn try_quick_move_armor(
        &self,
        player: &dyn InventoryPlayer,
        inventory: &Arc<PlayerInventory>,
        slot: &Arc<dyn Slot>,
        slot_index: i32,
        stack_prev: &ItemStack,
        source: Option<&PlayerSourceSnapshot>,
    ) -> Option<ItemStack> {
        if (5..9).contains(&slot_index) {
            let Some(destinations) =
                player_inventory_indices(&self.get_behaviour().slots, inventory, 9, 45)
            else {
                return Some(ItemStack::EMPTY.clone());
            };
            let Some(PlayerSourceSnapshot::Equipment {
                inventory_index,
                snapshot,
            }) = source
            else {
                return Some(ItemStack::EMPTY.clone());
            };
            if *inventory_index != slot.get_index() {
                return Some(ItemStack::EMPTY.clone());
            }
            return Some(quick_move_from_armor(
                player,
                inventory,
                slot,
                slot_index as usize,
                stack_prev,
                snapshot,
                &destinations,
            ));
        }

        if slot_index < 9 {
            return None;
        }
        let source = source?;
        let equipment_slot = stack_prev
            .get_data_component::<EquippableImpl>()
            .map_or_else(
                || EquipmentSlot::MAIN_HAND.clone(),
                |equippable| equippable.slot.clone(),
            );
        if equipment_slot.slot_type() != EquipmentType::HumanoidArmor {
            return None;
        }
        let armor_screen_slot = (5..9).find(|&armor_slot| {
            player_screen_equipment_slot(armor_slot).as_ref() == Some(&equipment_slot)
        })?;
        let armor_slot = self.get_slot(armor_screen_slot);
        let source_index = slot.get_index();
        let source_is_main = source_index < PlayerInventory::MAIN_SIZE;
        let source_is_offhand = source_index == PlayerInventory::OFF_HAND_SLOT
            && inventory.equipment_slots.get(&source_index) == Some(&EquipmentSlot::OFF_HAND);
        if !slot_uses_player_inventory(slot, inventory)
            || (!source_is_main && !source_is_offhand)
            || !slot_uses_player_inventory(&armor_slot, inventory)
            || inventory.equipment_slots.get(&armor_slot.get_index()) != Some(&equipment_slot)
            || !armor_slot.get_cloned_stack().is_empty()
            || !armor_slot.can_insert(stack_prev)
        {
            return None;
        }
        let max_count = armor_slot.get_max_item_count_for_stack(stack_prev);
        Some(quick_move_into_armor(
            player,
            inventory,
            slot,
            stack_prev,
            &equipment_slot,
            max_count,
            source,
        ))
    }
}

enum PlayerSourceSnapshot {
    Main {
        inventory_index: usize,
        storage_identity: StorageIdentity,
        stack: ItemStack,
        generation: u64,
    },
    Equipment {
        inventory_index: usize,
        snapshot: EquipmentSlotSnapshot,
    },
}

impl PlayerSourceSnapshot {
    const fn stack(&self) -> &ItemStack {
        match self {
            Self::Main { stack, .. } => stack,
            Self::Equipment { snapshot, .. } => snapshot.stack(),
        }
    }
}

fn snapshot_player_source(
    inventory: &Arc<PlayerInventory>,
    slot: &Arc<dyn Slot>,
    slot_index: i32,
) -> Option<PlayerSourceSnapshot> {
    if !slot_uses_player_inventory(slot, inventory) {
        return None;
    }
    let inventory_index = slot.get_index();
    if (5..9).contains(&slot_index) {
        let equipment_slot = player_screen_equipment_slot(slot_index as usize)?;
        if inventory.equipment_slots.get(&inventory_index) != Some(&equipment_slot) {
            return None;
        }
        return Some(PlayerSourceSnapshot::Equipment {
            inventory_index,
            snapshot: inventory.entity_equipment.snapshot_slot(&equipment_slot),
        });
    }
    if inventory_index < PlayerInventory::MAIN_SIZE {
        let main = inventory
            .main_inventory()
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let (stack, generation) = main.snapshot(inventory_index)?;
        return Some(PlayerSourceSnapshot::Main {
            inventory_index,
            storage_identity: inventory.main_inventory().identity(),
            stack,
            generation,
        });
    }
    if inventory_index == PlayerInventory::OFF_HAND_SLOT
        && inventory.equipment_slots.get(&inventory_index) == Some(&EquipmentSlot::OFF_HAND)
    {
        return Some(PlayerSourceSnapshot::Equipment {
            inventory_index,
            snapshot: inventory
                .entity_equipment
                .snapshot_slot(&EquipmentSlot::OFF_HAND),
        });
    }
    None
}

struct ArmorMoveOutcome {
    taken: ItemStack,
    equipped: ItemStack,
    offhand: Option<ItemStack>,
}

fn slot_uses_player_inventory(slot: &Arc<dyn Slot>, inventory: &Arc<PlayerInventory>) -> bool {
    let inventory: Arc<dyn Inventory> = inventory.clone();
    Arc::ptr_eq(&slot.get_inventory(), &inventory)
}

fn player_inventory_indices(
    slots: &[Arc<dyn Slot>],
    inventory: &Arc<PlayerInventory>,
    start: usize,
    end: usize,
) -> Option<Vec<usize>> {
    slots
        .get(start..end)?
        .iter()
        .map(|slot| {
            if !slot_uses_player_inventory(slot, inventory) {
                return None;
            }
            let index = slot.get_index();
            (index < PlayerInventory::MAIN_SIZE).then_some(index)
        })
        .collect()
}

fn insert_stack_into_slots(
    slots: &mut [ItemStack],
    stack: &mut ItemStack,
    max_per_stack: u8,
) -> bool {
    let mut success = false;
    if stack.is_stackable() {
        for target in slots.iter_mut() {
            if stack.is_empty() {
                break;
            }
            if !target.is_empty() && target.are_items_and_components_equal(stack) {
                let combined = target.item_count.saturating_add(stack.item_count);
                let max_slot_count = max_per_stack.min(target.get_max_stack_size());
                if combined <= max_slot_count {
                    target.set_count(combined);
                    stack.set_count(0);
                    success = true;
                } else if target.item_count < max_slot_count {
                    let moved = max_slot_count - target.item_count;
                    target.set_count(max_slot_count);
                    stack.decrement(moved);
                    success = true;
                }
            }
        }
    }

    if !stack.is_empty() {
        for target in slots.iter_mut() {
            if target.is_empty() {
                let max_count = max_per_stack.min(stack.get_max_stack_size());
                let moved = max_count.min(stack.item_count);
                if moved != 0 {
                    *target = stack.split(moved);
                    success = true;
                    break;
                }
            }
        }
    }

    success
}

fn transfer_armor_to_player_inventory(
    inventory: &PlayerInventory,
    equipment_slot: &EquipmentSlot,
    expected: &ItemStack,
    source_snapshot: &EquipmentSlotSnapshot,
    destinations: &[usize],
    max_per_stack: u8,
) -> Option<ArmorMoveOutcome> {
    if destinations
        .iter()
        .any(|&index| index >= PlayerInventory::MAIN_SIZE)
    {
        return None;
    }
    // Lock main inventory before equipment, matching the other player transfers.
    let mut main = inventory
        .main_inventory()
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    let mut equipment = inventory
        .entity_equipment
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if source_snapshot.slot() != equipment_slot || !equipment.matches_snapshot(source_snapshot) {
        return None;
    }
    let current = source_snapshot.stack();
    if current.is_empty() || !current.are_equal(expected) {
        return None;
    }
    let cleaned = equipment.clean_outgoing_trim_clone(equipment_slot, current);
    // Simulate the main inventory writes so the armor transition commits first.
    let originals: Vec<ItemStack> = destinations
        .iter()
        .map(|&index| main[index].clone())
        .collect();
    let mut simulated = originals.clone();
    let mut to_move = cleaned.clone();
    if !insert_stack_into_slots(&mut simulated, &mut to_move, max_per_stack) {
        return None;
    }
    let moved_count = cleaned.item_count - to_move.item_count;
    if moved_count == 0 {
        return None;
    }
    let residual = if moved_count >= current.item_count {
        ItemStack::EMPTY.clone()
    } else {
        current.copy_with_count(current.item_count - moved_count)
    };
    let transition = equipment.transition_armor_slot_if_unchanged(source_snapshot, &residual)?;
    for (position, &index) in destinations.iter().enumerate() {
        if !simulated[position].are_equal(&originals[position]) {
            main[index] = simulated[position].clone();
        }
    }
    let mut outgoing = transition.outgoing;
    let taken = outgoing.split(moved_count);
    Some(ArmorMoveOutcome {
        taken,
        equipped: transition.stored,
        offhand: None,
    })
}

fn transfer_player_inventory_to_armor(
    inventory: &PlayerInventory,
    source_index: usize,
    source_is_offhand: bool,
    equipment_slot: &EquipmentSlot,
    expected_source: &ItemStack,
    source_snapshot: &PlayerSourceSnapshot,
    max_count: u8,
) -> Option<ArmorMoveOutcome> {
    let moved_count = max_count.min(expected_source.item_count);
    if moved_count == 0 {
        return None;
    }
    if source_is_offhand {
        if source_index != PlayerInventory::OFF_HAND_SLOT {
            return None;
        }
        let PlayerSourceSnapshot::Equipment {
            inventory_index,
            snapshot: offhand_snapshot,
        } = source_snapshot
        else {
            return None;
        };
        if *inventory_index != source_index || offhand_snapshot.slot() != &EquipmentSlot::OFF_HAND {
            return None;
        }
        let mut equipment = inventory
            .entity_equipment
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !equipment.matches_snapshot(offhand_snapshot) {
            return None;
        }
        let current = offhand_snapshot.stack().clone();
        if current.is_empty() || !current.are_equal(expected_source) {
            return None;
        }
        let armor_snapshot = equipment.snapshot_slot(equipment_slot);
        if !armor_snapshot.stack().is_empty() {
            return None;
        }
        let mut source_after = current;
        let incoming = source_after.split(moved_count);
        let transition =
            equipment.transition_armor_slot_if_unchanged(&armor_snapshot, &incoming)?;
        let source_after = if source_after.is_empty() {
            ItemStack::EMPTY.clone()
        } else {
            source_after
        };
        equipment.put(&EquipmentSlot::OFF_HAND, source_after.clone());
        return Some(ArmorMoveOutcome {
            taken: incoming,
            equipped: transition.stored,
            offhand: Some(source_after),
        });
    }
    if source_index >= PlayerInventory::MAIN_SIZE {
        return None;
    }
    let PlayerSourceSnapshot::Main {
        inventory_index,
        storage_identity,
        stack: source_stack,
        generation,
    } = source_snapshot
    else {
        return None;
    };
    if *inventory_index != source_index {
        return None;
    }
    // Lock main inventory before equipment, matching the other player transfers.
    let mut main = inventory
        .main_inventory()
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    let mut equipment = inventory
        .entity_equipment
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if inventory.main_inventory().identity() != *storage_identity
        || main.generation(source_index) != Some(*generation)
        || !main[source_index].are_equal(source_stack)
    {
        return None;
    }
    let current = source_stack.clone();
    if current.is_empty() || !current.are_equal(expected_source) {
        return None;
    }
    let armor_snapshot = equipment.snapshot_slot(equipment_slot);
    if !armor_snapshot.stack().is_empty() {
        return None;
    }
    let mut source_after = current;
    let incoming = source_after.split(moved_count);
    let transition = equipment.transition_armor_slot_if_unchanged(&armor_snapshot, &incoming)?;
    main[source_index] = if source_after.is_empty() {
        ItemStack::EMPTY.clone()
    } else {
        source_after
    };
    Some(ArmorMoveOutcome {
        taken: incoming,
        equipped: transition.stored,
        offhand: None,
    })
}

fn quick_move_from_armor(
    player: &dyn InventoryPlayer,
    inventory: &Arc<PlayerInventory>,
    slot: &Arc<dyn Slot>,
    screen_slot: usize,
    expected: &ItemStack,
    source_snapshot: &EquipmentSlotSnapshot,
    destinations: &[usize],
) -> ItemStack {
    let Some(equipment_slot) = player_screen_equipment_slot(screen_slot)
        .filter(|equipment_slot| equipment_slot.slot_type() == EquipmentType::HumanoidArmor)
    else {
        return ItemStack::EMPTY.clone();
    };
    if !slot_uses_player_inventory(slot, inventory)
        || inventory.equipment_slots.get(&slot.get_index()) != Some(&equipment_slot)
        || source_snapshot.slot() != &equipment_slot
    {
        return ItemStack::EMPTY.clone();
    }
    let max_per_stack = inventory.get_max_count_per_stack();
    let mut outcome = None;
    let allowed = slot.with_take_items_allowed(player, &mut || {
        outcome = transfer_armor_to_player_inventory(
            inventory,
            &equipment_slot,
            expected,
            source_snapshot,
            destinations,
            max_per_stack,
        );
    });
    let Some(outcome) = outcome else {
        return ItemStack::EMPTY.clone();
    };
    if !allowed || outcome.taken.is_empty() {
        return ItemStack::EMPTY.clone();
    }
    slot.on_take_item(player, &outcome.taken);
    player.enqueue_equipment_change(&equipment_slot, &outcome.equipped);
    expected.clone()
}

fn quick_move_into_armor(
    player: &dyn InventoryPlayer,
    inventory: &Arc<PlayerInventory>,
    slot: &Arc<dyn Slot>,
    expected: &ItemStack,
    equipment_slot: &EquipmentSlot,
    max_count: u8,
    source: &PlayerSourceSnapshot,
) -> ItemStack {
    let source_index = slot.get_index();
    let source_is_offhand = source_index == PlayerInventory::OFF_HAND_SLOT
        && inventory.equipment_slots.get(&source_index) == Some(&EquipmentSlot::OFF_HAND);
    let mut outcome = None;
    let allowed = slot.with_take_items_allowed(player, &mut || {
        outcome = transfer_player_inventory_to_armor(
            inventory,
            source_index,
            source_is_offhand,
            equipment_slot,
            expected,
            source,
            max_count,
        );
    });
    let Some(outcome) = outcome else {
        return ItemStack::EMPTY.clone();
    };
    if !allowed || outcome.taken.is_empty() {
        return ItemStack::EMPTY.clone();
    }
    slot.on_take_item(player, &outcome.taken);
    player.enqueue_equipment_change(equipment_slot, &outcome.equipped);
    if let Some(offhand) = outcome.offhand {
        player.enqueue_equipment_change(&EquipmentSlot::OFF_HAND, &offhand);
    }
    expected.clone()
}

impl ScreenHandler for PlayerScreenHandler {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn get_behaviour(&self) -> &ScreenHandlerBehaviour {
        &self.behaviour
    }

    fn get_behaviour_mut(&mut self) -> &mut ScreenHandlerBehaviour {
        &mut self.behaviour
    }

    fn on_closed(&mut self, _player: &dyn InventoryPlayer) -> Vec<ItemStack> {
        //TODO: this.craftingResultInventory.clear();
        self.take_close_items(
            self.crafting_inventory.as_ref(),
            self.crafting_inventory.size(),
        )
    }

    /// Performs quick move (shift-click) for the given slot.
    ///
    /// The quick move logic depends on the source slot:
    /// - Crafting result (0) -> Player inventory (from end)
    /// - Crafting grid (1-4) -> Player inventory (from start)
    /// - Armor slots (5-8) -> Player inventory, unequips
    /// - Armor items -> Armor slots if empty
    /// - Offhand items -> Offhand slot if empty
    /// - Main inventory (9-35) -> Hotbar
    /// - Hotbar (36-44) -> Main inventory
    fn quick_move(&mut self, player: &dyn InventoryPlayer, slot_index: i32) -> ItemStack {
        let slot = self.get_behaviour().slots[slot_index as usize].clone();
        let inventory = player.get_inventory();
        let source_snapshot = snapshot_player_source(&inventory, &slot, slot_index);
        let mut slot_stack = source_snapshot
            .as_ref()
            .map_or_else(|| slot.get_stack(), |source| source.stack().clone());
        if slot_stack.is_empty() {
            return ItemStack::EMPTY.clone();
        }
        let mut stack_prev = slot_stack.clone();
        if let Some(moved) = self.try_quick_move_armor(
            player,
            &inventory,
            &slot,
            slot_index,
            &stack_prev,
            source_snapshot.as_ref(),
        ) {
            return moved;
        }
        if source_snapshot.is_some() {
            // The armor snapshot is only valid for the armor move; the generic
            // transfer below reads and writes the source without validation.
            slot_stack = slot.get_stack();
            if slot_stack.is_empty() {
                return ItemStack::EMPTY.clone();
            }
            stack_prev = slot_stack.clone();
        }
        let mut success = false;
        let mut stack = ItemStack::EMPTY.clone();
        let mut taken_stack = ItemStack::EMPTY.clone();
        let allowed = slot.with_take_items_allowed(player, &mut || {
            let equipment_slot = slot_stack
                .get_data_component::<EquippableImpl>()
                .map_or(&EquipmentSlot::MAIN_HAND, |equippable| equippable.slot);

            // Quick move logic based on source slot
            success = if slot_index == 0 {
                // From crafting result slot (0) -> Player Inventory (9-45, from end)
                self.insert_item(&mut slot_stack, 9, 45, true)
            } else if (1..5).contains(&slot_index) {
                // From craft ingredient slots (1-4) -> Player Inventory (9-45, from start)
                self.insert_item(&mut slot_stack, 9, 45, false)
            } else if matches!(equipment_slot, EquipmentSlot::OffHand(_))
                && slot_index != 45
                && self.get_slot(45).get_cloned_stack().is_empty()
            {
                // Into empty offhand slot (45)
                let index = 45;
                let result = self.insert_item(&mut slot_stack, index, index + 1, false);

                if result {
                    player.enqueue_equipment_change(&EquipmentSlot::OFF_HAND, &stack_prev);
                }
                result
            } else if slot_index == 45 {
                // From offhand (45) -> Player Inventory (9-44)
                let result = self.insert_item(&mut slot_stack, 9, 45, false);

                if result {
                    // The remainder stays in the offhand, an empty one clears it
                    let remaining = if slot_stack.is_empty() {
                        ItemStack::EMPTY
                    } else {
                        &slot_stack
                    };
                    player.enqueue_equipment_change(&EquipmentSlot::OFF_HAND, remaining);
                }
                result
            } else if (9..36).contains(&slot_index) {
                // From main inventory (9-35) -> Hotbar (36-44)
                self.insert_item(&mut slot_stack, 36, 45, false)
            } else if (36..45).contains(&slot_index) {
                // From hotbar (36-44) -> Main inventory (9-35)
                self.insert_item(&mut slot_stack, 9, 36, false)
            } else {
                // Fallback to moving into the player inventory area
                self.insert_item(&mut slot_stack, 9, 45, false)
            };

            if !success {
                return;
            }

            stack = slot_stack.clone();

            if stack.is_empty() {
                slot.set_stack_prev(ItemStack::EMPTY.clone(), stack_prev.clone());
            } else {
                slot.set_stack(stack.clone());
            }

            if stack.item_count != stack_prev.item_count {
                taken_stack = stack_prev.clone();
                taken_stack.set_count(stack_prev.item_count - stack.item_count);
            }
        });

        if !allowed || !success || stack.item_count == stack_prev.item_count {
            return ItemStack::EMPTY.clone();
        }

        slot.on_take_item(player, &taken_stack);

        if slot_index == 0 {
            // From crafting result slot (0)
            // Notify the result slot to refill
            slot.on_quick_move_crafted(stack.clone(), stack_prev.clone());
            // For crafting result slot, drop any remaining items
            if !stack.is_empty() {
                player.drop_item(stack, false);
            }
        }

        stack_prev
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_equipment::EntityEquipment;
    use pumpkin_data::Enchantment;
    use pumpkin_data::data_component_impl::{EnchantmentsImpl, IDSet, IdOr};
    use pumpkin_data::entity::EntityType;
    use pumpkin_data::item::Item;
    use pumpkin_data::sound::Sound;
    use pumpkin_data::statistic::StatisticCategory;
    use pumpkin_protocol::java::client::play::{
        CSetContainerContent, CSetContainerProperty, CSetContainerSlot, CSetCursorItem,
        CSetPlayerInventory, CSetSelectedSlot,
    };
    use pumpkin_protocol::java::server::play::SlotActionType;
    use std::borrow::Cow;

    struct TestPlayer {
        inventory: Arc<PlayerInventory>,
        creative: bool,
    }

    impl InventoryPlayer for TestPlayer {
        fn as_any(&self) -> &dyn Any {
            self
        }
        fn drop_item(&self, _item: ItemStack, _retain_ownership: bool) {}
        fn get_inventory(&self) -> Arc<PlayerInventory> {
            self.inventory.clone()
        }
        fn has_infinite_materials(&self) -> bool {
            self.creative
        }
        fn is_creative(&self) -> bool {
            self.creative
        }
        fn experience_level(&self) -> i32 {
            0
        }
        fn add_experience_levels(&self, _levels: i32) {}
        fn enchantment_seed(&self) -> i32 {
            0
        }
        fn set_enchantment_seed(&self, _seed: i32) {}
        fn enqueue_inventory_packet(&self, _: &CSetContainerContent, _: Option<WindowType>) {}
        fn enqueue_slot_packet(&self, _: &CSetContainerSlot, _: Option<WindowType>, _: usize) {}
        fn enqueue_cursor_packet(&self, _: &CSetCursorItem) {}
        fn enqueue_property_packet(&self, _: &CSetContainerProperty, _: Option<WindowType>) {}
        fn enqueue_slot_set_packet(&self, _: &CSetPlayerInventory) {}
        fn enqueue_set_held_item_packet(&self, _: &CSetSelectedSlot) {}
        fn enqueue_equipment_change(&self, _: &EquipmentSlot, _: &ItemStack) {}
        fn award_experience(&self, _amount: i32) {}
        fn increment_stat(&self, _: StatisticCategory, _: i32, _: i32) {}
        fn play_block_sound(&self, _: Sound, _: f32) {}
    }

    fn make_handler(creative: bool) -> (PlayerScreenHandler, TestPlayer) {
        let inv = Arc::new(PlayerInventory::new(
            Arc::new(EntityEquipment::new()),
            Arc::new(crate::build_equipment_slots()),
        ));
        let handler = PlayerScreenHandler::new(&inv, None, 0, None);
        let player = TestPlayer {
            inventory: inv,
            creative,
        };
        (handler, player)
    }

    #[test]
    fn binding_curse_blocks_non_creative_unequip_and_ctrl_q_hang() {
        let (mut handler, survival_player) = make_handler(false);
        let mut cursed_helmet = ItemStack::new(1, &Item::DIAMOND_HELMET);
        let binding = Enchantment::from_name("minecraft:binding_curse").unwrap();
        cursed_helmet.set_data_component(EnchantmentsImpl {
            enchantment: Cow::Owned(vec![(binding, 1)]),
        });
        handler.get_slot(5).set_stack(cursed_helmet);

        // Pickup, QuickMove, and Throw (Ctrl+Q) must all leave the cursed helmet in slot 5
        handler.on_slot_click(5, 0, SlotActionType::Pickup, &survival_player);
        assert_eq!(
            handler.get_slot(5).get_stack().item.id,
            Item::DIAMOND_HELMET.id
        );

        handler.on_slot_click(5, 0, SlotActionType::QuickMove, &survival_player);
        assert_eq!(
            handler.get_slot(5).get_stack().item.id,
            Item::DIAMOND_HELMET.id
        );

        handler.on_slot_click(5, 1, SlotActionType::Throw, &survival_player);
        assert_eq!(
            handler.get_slot(5).get_stack().item.id,
            Item::DIAMOND_HELMET.id
        );

        // Creative player CAN unequip it
        let creative_player = TestPlayer {
            inventory: survival_player.inventory,
            creative: true,
        };
        handler.on_slot_click(5, 0, SlotActionType::QuickMove, &creative_player);
        assert!(handler.get_slot(5).get_stack().is_empty());
    }

    #[test]
    fn allowed_entities_blocks_non_player_equippables_and_drag_clamps_max_stack() {
        let (mut handler, player) = make_handler(false);
        let mut wolf_helmet = ItemStack::new(1, &Item::STICK);
        wolf_helmet.set_data_component(EquippableImpl {
            slot: &EquipmentSlot::HEAD,
            equip_sound: Some(IdOr::Id(Sound::ItemArmorEquipGeneric)),
            asset_id: None,
            camera_overlay: None,
            allowed_entities: Some(IDSet::IDs(Cow::Borrowed(&[&EntityType::WOLF]))),
            dispensable: true,
            swappable: true,
            damage_on_hurt: true,
            equip_on_interact: false,
            can_be_sheared: false,
            shearing_sound: Some(IdOr::Id(Sound::ItemShearsSnip)),
        });
        handler.get_slot(9).set_stack(wolf_helmet);
        handler.on_slot_click(9, 0, SlotActionType::QuickMove, &player);
        assert!(handler.get_slot(5).get_stack().is_empty());

        handler
            .get_slot(10)
            .set_stack(ItemStack::new(1, &Item::DIAMOND_HELMET));
        handler.on_slot_click(10, 0, SlotActionType::QuickMove, &player);
        assert_eq!(
            handler.get_slot(5).get_stack().item.id,
            Item::DIAMOND_HELMET.id
        );

        // Left-dragging 20 ender pearls (max_stack_size = 16) across 1 empty slot vs 2 empty slots:
        // Put 20 pearls on cursor (cheated test stack) and drag across slots 10 and 11 (10 each <= 16),
        // then put 2 unstackable swords on cursor and drag across slots 12 and 13 -> 1 each!
        *handler
            .get_behaviour()
            .cursor_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            ItemStack::new(4, &Item::DIAMOND_SWORD);
        handler.on_slot_click(-999, 0, SlotActionType::QuickCraft, &player); // start left drag
        handler.on_slot_click(12, 1, SlotActionType::QuickCraft, &player);
        handler.on_slot_click(13, 1, SlotActionType::QuickCraft, &player);
        handler.on_slot_click(-999, 2, SlotActionType::QuickCraft, &player); // end left drag
        assert_eq!(handler.get_slot(12).get_stack().item_count, 1);
        assert_eq!(handler.get_slot(13).get_stack().item_count, 1);
    }
}
