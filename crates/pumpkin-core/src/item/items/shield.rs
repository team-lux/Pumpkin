use std::any::Any;

use crate::entity::player::Player;
use crate::item::{ItemBehaviour, ItemMetadata};
use pumpkin_data::item::Item;
use pumpkin_inventory::player::player_inventory::SlotSnapshot;
use pumpkin_util::Hand;

pub struct ShieldItem;

impl ItemMetadata for ShieldItem {
    fn ids() -> Box<[u16]> {
        Box::new([Item::SHIELD.id])
    }
}

impl ItemBehaviour for ShieldItem {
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
        let _ = player.start_active_hand_from_snapshot(hand, &snapshot, self.get_use_duration());
    }

    fn get_use_duration(&self) -> i32 {
        72000
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}
