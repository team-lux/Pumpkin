use crate::entity::living::ActiveBoundSource;
use crate::entity::player::Player;
use crate::item::{ItemBehaviour, ItemMetadata};
use pumpkin_data::data_component_impl::BundleContentsImpl;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_data::statistic::StatisticCategory;
use pumpkin_data::tag;
use pumpkin_inventory::player::player_inventory::{PlayerInventory, SlotSnapshot};
use pumpkin_util::Hand;

pub struct BundleItem;

impl BundleItem {
    pub const USE_DURATION: i32 = 200;

    fn extract_bundle(stack: &ItemStack) -> Option<(ItemStack, ItemStack)> {
        let mut updated_bundle = stack.clone();
        let extracted_stack = updated_bundle
            .get_data_component_mut::<BundleContentsImpl>()?
            .try_extract()?;
        Some((updated_bundle, extracted_stack))
    }

    fn on_use_tick_inner(
        stack: &ItemStack,
        user: &dyn crate::entity::EntityBase,
        remaining_use_ticks: i32,
        active_hand: Option<Hand>,
        active_generation: u64,
    ) {
        let Some(player) = user.get_player() else {
            return;
        };
        let is_first_tick = remaining_use_ticks == Self::USE_DURATION;
        if !is_first_tick
            && (remaining_use_ticks >= Self::USE_DURATION - 10 || remaining_use_ticks % 2 != 0)
        {
            return;
        }

        match user
            .get_living_entity()
            .and_then(|living| living.active_bound_source_for_generation(active_generation))
        {
            Some(ActiveBoundSource::Bound { hand, snapshot }) => {
                if snapshot.stack().is_empty() || !Self::ids().contains(&snapshot.stack().item.id) {
                    return;
                }
                let Some((updated_bundle, extracted_stack)) =
                    Self::extract_bundle(snapshot.stack())
                else {
                    return;
                };
                let Some(committed) = player.living_entity.commit_bound_active_use_slot(
                    player,
                    active_generation,
                    hand,
                    &snapshot,
                    updated_bundle,
                ) else {
                    return;
                };
                let position = player.position();
                player.world().play_sound_fine(
                    Sound::ItemBundleDropContents,
                    SoundCategory::Players,
                    &position,
                    0.8,
                    0.8 + rand::random::<f32>() * 0.4,
                );
                player.throw_item(extracted_stack);
                let current = player.inventory.get_slot(committed.slot());
                player.sync_hand_slot(committed.slot(), current);
                player.increment_stat(
                    StatisticCategory::Used,
                    i32::from(snapshot.stack().item.id),
                    1,
                );
            }
            Some(ActiveBoundSource::Legacy) => {
                let hand = active_hand.unwrap_or_else(|| {
                    player
                        .living_entity
                        .active_hand
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .unwrap_or(Hand::Right)
                });
                let held = player.inventory.get_stack_in_hand(hand);
                if held.is_empty() || held.item.id != stack.item.id {
                    return;
                }
                let Some((updated_bundle, extracted_stack)) = Self::extract_bundle(&held) else {
                    return;
                };
                if !player
                    .living_entity
                    .commit_legacy_active_hand_item_if_generation(
                        &player.inventory,
                        active_generation,
                        hand,
                        updated_bundle.clone(),
                    )
                {
                    return;
                }
                let position = player.position();
                player.world().play_sound_fine(
                    Sound::ItemBundleDropContents,
                    SoundCategory::Players,
                    &position,
                    0.8,
                    0.8 + rand::random::<f32>() * 0.4,
                );
                player.throw_item(extracted_stack);
                let slot_index = match hand {
                    Hand::Right => player.inventory.get_selected_slot() as usize,
                    Hand::Left => PlayerInventory::OFF_HAND_SLOT,
                };
                player.sync_hand_slot(slot_index, updated_bundle);
                player.increment_stat(StatisticCategory::Used, i32::from(stack.item.id), 1);
            }
            None => {}
        }
    }
}

impl ItemMetadata for BundleItem {
    fn ids() -> Box<[u16]> {
        tag::Item::MINECRAFT_BUNDLES.built_in_ids().into()
    }
}

impl ItemBehaviour for BundleItem {
    fn normal_use(&self, item: &Item, player: &Player) {
        let (yaw, pitch) = player.rotation();
        self.normal_use_with_hand(item, player, yaw, pitch, Hand::Right);
    }

    fn normal_use_with_hand(&self, item: &Item, player: &Player, yaw: f32, pitch: f32, hand: Hand) {
        self.normal_use_with_hand_snapshot(item, player, yaw, pitch, hand, None);
    }

    fn normal_use_with_hand_snapshot(
        &self,
        item: &Item,
        player: &Player,
        _yaw: f32,
        _pitch: f32,
        hand: Hand,
        snapshot: Option<&SlotSnapshot>,
    ) {
        let snapshot = snapshot
            .cloned()
            .or_else(|| player.inventory.snapshot_hand(hand));
        let Some(snapshot) = snapshot else {
            return;
        };
        if snapshot.stack().item.id != item.id {
            let current = player.inventory.get_slot(snapshot.slot());
            player.sync_hand_slot(snapshot.slot(), current);
            return;
        }
        let _ = player.start_active_hand_from_snapshot(hand, &snapshot, Self::USE_DURATION);
    }

    fn on_use_tick(
        &self,
        stack: &ItemStack,
        user: &dyn crate::entity::EntityBase,
        remaining_use_ticks: i32,
    ) {
        let Some(generation) = user
            .get_living_entity()
            .and_then(crate::entity::living::LivingEntity::active_use_generation)
        else {
            return;
        };
        Self::on_use_tick_inner(stack, user, remaining_use_ticks, None, generation);
    }

    fn on_use_tick_with_generation(
        &self,
        stack: &ItemStack,
        user: &dyn crate::entity::EntityBase,
        remaining_use_ticks: i32,
        active_hand: Option<Hand>,
        active_generation: u64,
    ) {
        Self::on_use_tick_inner(
            stack,
            user,
            remaining_use_ticks,
            active_hand,
            active_generation,
        );
    }

    fn get_use_duration(&self) -> i32 {
        Self::USE_DURATION
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
