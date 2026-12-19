#[allow(clippy::wildcard_imports)]
use super::*;
use crate::net::java::play::use_item::force_inventory_slot;
use crate::plugin::java_remove_on_interaction_stack_in_slot_from_snapshot;
use pumpkin_config::BookSizeConfig;
use pumpkin_inventory::player::player_inventory::SnapshotSlotRemoval;

impl JavaClient {
    pub fn handle_edit_book(&self, player: &Player, packet: &SEditBook<'_>) {
        let server = player.world().server.upgrade();
        if let Some(server) = &server {
            let config = &server.advanced_config.networking.java.book_size;
            if config.enabled {
                let (size, allowed) = book_size_and_allowance(&packet.pages, config);
                if size > allowed {
                    warn!(
                        "{} tried to send a book too large. Book size: {size} - Allowed: {allowed} - Pages: {}",
                        player.gameprofile.name,
                        packet.pages.len()
                    );
                    self.try_kick(&TextComponent::text("Book too large!"));
                    return;
                }
            }
        }

        let Some(slot) = edit_book_slot(packet) else {
            return;
        };
        let inventory = player.inventory();
        let Some(snapshot) = inventory.snapshot_slot(slot) else {
            return;
        };
        if !is_writable_book_stack(snapshot.stack()) {
            return;
        }

        // Remove a rule-matched writable book from the exact packet source slot
        // atomically before the edit event runs. The snapshot's identity,
        // generation, and stack are verified under the same slot lock as the
        // rule match and removal; a changed slot is a conflict, not a deletion.
        // The pure, side-effect-free is_writable_book_stack predicate runs on
        // the captured snapshot before snapshot validation, so it can run for a
        // stale or foreign snapshot and the removal may still conflict.
        if let Some(server) = &server
            && server.has_remove_on_interaction_rules()
        {
            match java_remove_on_interaction_stack_in_slot_from_snapshot(
                server,
                player,
                &snapshot,
                is_writable_book_stack,
            ) {
                SnapshotSlotRemoval::Removed(_) | SnapshotSlotRemoval::Conflict => {
                    sync_exact_slot(player, slot);
                    return;
                }
                SnapshotSlotRemoval::NotMatched => {}
            }
        }

        let mut pages: Vec<String> = packet.pages.iter().map(|p| (*p).to_string()).collect();
        let mut title = packet.title.map(std::string::ToString::to_string);
        let signing = title.is_some();

        if let Some(server) = &server
            && let Some(player_arc) = player.world().get_player_by_uuid(player.gameprofile.id)
        {
            let mut event =
                crate::plugin::api::events::player::player_edit_book::PlayerEditBookEvent {
                    player: player_arc,
                    slot: slot as u32,
                    pages: pages.clone(),
                    title: title.clone(),
                    signing,
                    cancelled: false,
                };
            event = server.plugin_manager.fire_blocking(server, event);
            if event.cancelled {
                return;
            }
            pages = event.pages;
            title = event.title;
        }

        let replacement = if let Some(title) = title {
            let mut written_book = ItemStack::new(1, &Item::WRITTEN_BOOK);
            let content = WrittenBookContentImpl {
                title,
                author: player.gameprofile.name.clone(),
                generation: 0,
                pages: pages.into_iter().map(TextComponent::text).collect(),
                resolved: false,
            };
            written_book
                .patch
                .push((DataComponent::WrittenBookContent, Some(content.to_dyn())));
            written_book
        } else {
            let mut writable_book = snapshot.stack().clone();
            let content = WritableBookContentImpl { pages };
            writable_book
                .patch
                .retain(|(component, _)| *component != DataComponent::WritableBookContent);
            writable_book
                .patch
                .push((DataComponent::WritableBookContent, Some(content.to_dyn())));
            writable_book
        };

        // Commit only while the exact packet slot still belongs to the pre-event
        // storage instance and generation, so a callback's inventory change is
        // preserved instead of overwritten.
        if !inventory.commit_slot_if_unchanged(&snapshot, replacement) {
            sync_exact_slot(player, slot);
        }
    }
}

fn edit_book_slot(packet: &SEditBook<'_>) -> Option<usize> {
    usize::try_from(packet.slot.0).ok().filter(|&slot| {
        PlayerInventory::is_valid_hotbar_index(slot) || slot == PlayerInventory::OFF_HAND_SLOT
    })
}

const fn is_writable_book_stack(stack: &ItemStack) -> bool {
    stack.item.id == Item::WRITABLE_BOOK.id
}

fn sync_exact_slot(player: &Player, slot: usize) {
    force_inventory_slot(player, slot);
    let stack = player.inventory().get_slot(slot);
    if slot == player.inventory().get_selected_slot() as usize {
        player
            .living_entity
            .send_equipment_changes(&[(EquipmentSlot::MAIN_HAND, stack)]);
    } else if slot == PlayerInventory::OFF_HAND_SLOT {
        player
            .living_entity
            .send_equipment_changes(&[(EquipmentSlot::OFF_HAND, stack)]);
    }
}

/// Returns the UTF-8 size of `pages` and the byte budget they are allowed, as Paper computes it.
///
/// Each page adds a share of `page_max` proportional to its length (at least a tenth, at
/// most a full page), and pages with several multi-byte characters lose one byte each.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    reason = "Page lengths are bounded by the packet decoder, and the f64 to i64 cast mirrors Java's compound assignment"
)]
fn book_size_and_allowance(pages: &[&str], config: &BookSizeConfig) -> (i64, i64) {
    let page_max = f64::from(config.page_max);
    let multiplier = config.total_multiplier.clamp(0.3, 1.0);
    let mut size = 0i64;
    let mut allowed = i64::from(config.page_max);
    for page in pages {
        size += page.len() as i64;
        // Java's `String.length()` counts UTF-16 code units.
        let length = page.encode_utf16().count();
        let multi_byte_characters = page.encode_utf16().filter(|&unit| unit > 127).count();
        allowed = (allowed as f64 + page_max * (length as f64 / 255.0).clamp(0.1, 1.0) * multiplier)
            as i64;
        if multi_byte_characters > 1 {
            allowed -= multi_byte_characters as i64;
        }
    }
    (size, allowed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allowance(page: &str, count: usize) -> (i64, i64) {
        book_size_and_allowance(&vec![page; count], &BookSizeConfig::default())
    }

    #[test]
    fn rejects_full_pages_of_multi_byte_characters() {
        let page = "\u{d55c}".repeat(1024);
        assert_eq!(allowance(&page, 100), (307_200, 150_960));
    }

    #[test]
    fn accepts_full_pages_of_ascii() {
        let page = "a".repeat(1024);
        assert_eq!(allowance(&page, 100), (102_400, 253_360));
    }

    #[test]
    fn short_pages_get_at_least_a_tenth_of_the_budget() {
        assert_eq!(allowance("", 1), (0, 2_810));
    }
}
