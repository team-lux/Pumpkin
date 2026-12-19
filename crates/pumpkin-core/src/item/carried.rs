//! Bounded, loss-averse cleanup of carried item stacks and nested carried containers.
//!
//! The traversal descends through carried `Container` (shulker box) and
//! `BundleContents` values up to [`MAX_NESTED_CONTAINER_DEPTH`]. It clears only
//! stacks a caller's matcher confirms are safe to clear: a matching stack whose
//! stored data may hold item data, or cannot be proven free of it, is preserved
//! and reported instead of being cleared.

use pumpkin_data::data_component::DataComponent;
use pumpkin_data::data_component_impl::{
    BlockEntityDataImpl, BucketEntityDataImpl, BundleContentsImpl, ChargedProjectilesImpl,
    ContainerImpl, CustomDataImpl, DataComponentImpl, EntityDataImpl, PotDecorationsImpl,
    SulfurCubeContentImpl, UseRemainderImpl,
};
use pumpkin_data::item_stack::ItemStack;

/// How many carried-container levels cleanup descends into. Bundles can hold
/// bundles, so network or command data can nest deeper than the bundle weight
/// limit permits; deeper containers are left untouched and reported rather than
/// recursed into without bound.
pub const MAX_NESTED_CONTAINER_DEPTH: u8 = 16;

/// How one carried stack matches a cleanup predicate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CarriedItemMatch {
    /// The stack does not match and is preserved.
    NoMatch,
    /// The stack matches and may be cleared unless it holds embedded item data.
    Match,
    /// Matching could not be determined; the stack is preserved and reported.
    Uninspectable,
}

/// Outcome of [`remove_matching_carried_items`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CarriedItemRemoval {
    /// Matching stacks cleared.
    pub removed: usize,
    /// Matching stacks kept because a stored item-bearing component, or a
    /// nested stack under one, may hold item data that clearing would delete.
    pub retained_with_item_data: usize,
    /// Matching stacks kept because matching or stored item-bearing data could
    /// not be inspected: raw or custom NBT, or a stored type that does not match
    /// its id.
    pub retained_uninspectable: usize,
    /// A carried container sat past the scan depth limit.
    pub depth_limit_reached: bool,
    /// A carried container on a kept stack could not be scanned in place: a
    /// non-empty item default, or a stored type that does not match its id.
    pub unscanned: bool,
}

impl CarriedItemRemoval {
    /// Whether the whole carried-container tree was scanned and nothing was kept
    /// back or left uninspectable.
    #[must_use]
    pub const fn is_complete(self) -> bool {
        !self.depth_limit_reached
            && self.retained_with_item_data == 0
            && self.retained_uninspectable == 0
            && !self.unscanned
    }
}

/// Removes stacks matching `matcher` from `stack` and from the carried containers
/// nested inside it, in place.
///
/// A matching stack is cleared unless a stored item-bearing component holds item
/// data that clearing would delete, or its data cannot be proven absent (raw or
/// custom NBT, a mismatched stored type, or an otherwise empty nested stack
/// whose patch still carries item-bearing components). Every patch entry is
/// checked, including entries shadowed by another entry for the same id,
/// because they can still serialize. Ordinary components, including custom names
/// and lore, do not keep the stack. A kept stack is counted in
/// [`CarriedItemRemoval::retained_with_item_data`] or
/// [`CarriedItemRemoval::retained_uninspectable`]; a cleared nested stack is
/// dropped from its container.
///
/// A matching stack kept for embedded item data is retained as a whole, but its
/// own inspectable `Container` and `BundleContents` values are still traversed
/// so other matching stacks inside can be removed. A stack the matcher reports
/// as [`CarriedItemMatch::Uninspectable`] is likewise kept and counted in
/// [`CarriedItemRemoval::retained_uninspectable`] while its inspectable carried
/// containers are still scanned; the matcher should use that result only when
/// a rule could apply but its decision depends on data it cannot inspect.
///
/// Traversal descends through the effective `Container` (shulker boxes) and
/// `BundleContents` values by mutating an explicit patch entry in place. A
/// non-empty value that exists only as an item default, or whose stored type
/// does not match its id, cannot be scanned and sets
/// [`CarriedItemRemoval::unscanned`]. Container slot ids and order are
/// preserved; a bundle keeps its selected item across index shifts, losing the
/// selection only when that item is removed.
///
/// Nesting past [`MAX_NESTED_CONTAINER_DEPTH`] is left untouched and sets
/// [`CarriedItemRemoval::depth_limit_reached`]. No partial scan is reported as
/// complete.
#[must_use]
pub fn remove_matching_carried_items<F>(stack: &mut ItemStack, matcher: F) -> CarriedItemRemoval
where
    F: Fn(&ItemStack) -> CarriedItemMatch,
{
    remove_matching_carried_items_with_retained_policy(stack, matcher, true)
}

/// Shared traversal with a policy for retained matching stacks.
///
/// When `descend_into_retained` is false, a matching stack that must be kept
/// stops the scan for its subtree, preserving the original focused-removal
/// behavior. When true, its inspectable carried containers are still traversed.
pub(crate) fn remove_matching_carried_items_with_retained_policy<F>(
    stack: &mut ItemStack,
    matcher: F,
    descend_into_retained: bool,
) -> CarriedItemRemoval
where
    F: Fn(&ItemStack) -> CarriedItemMatch,
{
    let mut removal = CarriedItemRemoval::default();
    remove_matching_at_depth(
        stack,
        MAX_NESTED_CONTAINER_DEPTH,
        &matcher,
        descend_into_retained,
        &mut removal,
    );
    removal
}

fn first_patch_position(stack: &ItemStack, id: DataComponent) -> Option<usize> {
    stack
        .patch
        .iter()
        .position(|(component_id, _)| *component_id == id)
}

/// Whether the effective value for `id` is non-empty. A stored type that does
/// not match `T` counts as non-empty because it cannot be inspected safely.
fn effective_component_is_nonempty<T: DataComponentImpl + 'static>(
    stack: &ItemStack,
    id: DataComponent,
    is_nonempty: fn(&T) -> bool,
) -> bool {
    let Some(position) = first_patch_position(stack, id) else {
        return stack.get_data_component::<T>().is_some_and(is_nonempty);
    };
    stack.patch[position].1.as_ref().is_some_and(|component| {
        component
            .as_any()
            .downcast_ref::<T>()
            .is_none_or(is_nonempty)
    })
}

/// Item-bearing data found in stored component entries.
#[derive(Clone, Copy)]
enum StoredItemData {
    None,
    /// A stored item-bearing component holds item data, or a nested stack that may
    /// hold it.
    Present,
    /// A stored component could not be proven free of item data.
    Uninspectable,
}

/// Inspects one stored entry of a known item-bearing component.
fn inspect_known<T: DataComponentImpl + 'static>(
    component: &dyn DataComponentImpl,
    is_nonempty: fn(&T) -> bool,
) -> StoredItemData {
    component
        .as_any()
        .downcast_ref::<T>()
        .map_or(StoredItemData::Uninspectable, |value| {
            if is_nonempty(value) {
                StoredItemData::Present
            } else {
                StoredItemData::None
            }
        })
}

/// Raw-NBT item-bearing components cannot be parsed to prove they hold no
/// items, so stored content stays uninspectable.
fn inspect_raw<T: DataComponentImpl + 'static>(
    component: &dyn DataComponentImpl,
    has_data: fn(&T) -> bool,
) -> StoredItemData {
    component
        .as_any()
        .downcast_ref::<T>()
        .map_or(StoredItemData::Uninspectable, |value| {
            if has_data(value) {
                StoredItemData::Uninspectable
            } else {
                StoredItemData::None
            }
        })
}

/// Whether a stored stack may hold item data: it has items, or its own patch
/// carries a possibly item-bearing component even though the stack itself is
/// empty.
fn stack_carries_item_data(stack: &ItemStack) -> bool {
    !stack.is_empty()
        || stack.patch.iter().any(|(id, component)| {
            component.as_ref().is_some_and(|component| {
                component.get_self_enum() != *id || is_item_bearing_component(*id)
            })
        })
}

const fn is_item_bearing_component(id: DataComponent) -> bool {
    matches!(
        id,
        DataComponent::Container
            | DataComponent::BundleContents
            | DataComponent::ChargedProjectiles
            | DataComponent::PotDecorations
            | DataComponent::UseRemainder
            | DataComponent::SulfurCubeContent
            | DataComponent::BucketEntityData
            | DataComponent::BlockEntityData
            | DataComponent::EntityData
            | DataComponent::CustomData
    )
}

/// Item data stored in any patch entry. Shadowed duplicate entries are
/// inspected too because they can still serialize.
fn stored_item_data(stack: &ItemStack) -> StoredItemData {
    let mut uninspectable = false;
    for (id, component) in &stack.patch {
        let Some(component) = component else { continue };
        let component: &dyn DataComponentImpl = &**component;
        if component.get_self_enum() != *id {
            uninspectable = true;
            continue;
        }
        let entry = match *id {
            DataComponent::Container => inspect_known::<ContainerImpl>(component, |container| {
                container
                    .items
                    .iter()
                    .any(|(_, item)| stack_carries_item_data(item))
            }),
            DataComponent::BundleContents => {
                inspect_known::<BundleContentsImpl>(component, |bundle| {
                    bundle.items.iter().any(stack_carries_item_data)
                })
            }
            DataComponent::ChargedProjectiles => {
                inspect_known::<ChargedProjectilesImpl>(component, |projectiles| {
                    !projectiles.projectiles.is_empty()
                })
            }
            DataComponent::PotDecorations => {
                inspect_known::<PotDecorationsImpl>(component, |decorations| {
                    !decorations.is_empty()
                })
            }
            DataComponent::UseRemainder => {
                inspect_known::<UseRemainderImpl>(component, |remainder| {
                    remainder.remainder.is_some()
                })
            }
            DataComponent::SulfurCubeContent => {
                inspect_known::<SulfurCubeContentImpl>(component, |content| {
                    stack_carries_item_data(&content.item)
                })
            }
            DataComponent::BucketEntityData => {
                inspect_raw::<BucketEntityDataImpl>(component, |data| {
                    data.nbt.as_ref().is_some_and(|nbt| !nbt.is_empty())
                })
            }
            DataComponent::BlockEntityData => {
                inspect_raw::<BlockEntityDataImpl>(component, |data| !data.nbt.is_empty())
            }
            DataComponent::EntityData => inspect_raw::<EntityDataImpl>(component, |data| {
                data.nbt.as_ref().is_some_and(|nbt| !nbt.is_empty())
            }),
            DataComponent::CustomData => {
                inspect_raw::<CustomDataImpl>(component, |data| !data.data.is_empty())
            }
            _ => StoredItemData::None,
        };
        match entry {
            StoredItemData::Present => return StoredItemData::Present,
            StoredItemData::Uninspectable => uninspectable = true,
            StoredItemData::None => {}
        }
    }
    if uninspectable {
        StoredItemData::Uninspectable
    } else {
        StoredItemData::None
    }
}

/// Returns true only when `stack` was cleared as a match, which tells its
/// container to drop the entry.
fn remove_matching_at_depth(
    stack: &mut ItemStack,
    remaining_depth: u8,
    matcher: &dyn Fn(&ItemStack) -> CarriedItemMatch,
    descend_into_retained: bool,
    removal: &mut CarriedItemRemoval,
) -> bool {
    if !stack.is_empty() {
        match matcher(stack) {
            CarriedItemMatch::Uninspectable => {
                removal.retained_uninspectable += 1;
                if !descend_into_retained {
                    return false;
                }
            }
            CarriedItemMatch::Match => match stored_item_data(stack) {
                StoredItemData::Present => {
                    removal.retained_with_item_data += 1;
                    if !descend_into_retained {
                        return false;
                    }
                }
                StoredItemData::Uninspectable => {
                    removal.retained_uninspectable += 1;
                    if !descend_into_retained {
                        return false;
                    }
                }
                StoredItemData::None => {
                    stack.clear();
                    removal.removed += 1;
                    return true;
                }
            },
            CarriedItemMatch::NoMatch => {}
        }
    }

    let carries_items = effective_component_is_nonempty::<ContainerImpl>(
        stack,
        DataComponent::Container,
        |container| !container.items.is_empty(),
    ) || effective_component_is_nonempty::<BundleContentsImpl>(
        stack,
        DataComponent::BundleContents,
        |bundle| !bundle.items.is_empty(),
    );
    if !carries_items {
        return false;
    }
    if remaining_depth == 0 {
        removal.depth_limit_reached = true;
        return false;
    }

    let nested_depth = remaining_depth - 1;
    remove_from_container(stack, nested_depth, matcher, descend_into_retained, removal);
    remove_from_bundle(stack, nested_depth, matcher, descend_into_retained, removal);
    false
}

fn remove_from_container(
    stack: &mut ItemStack,
    remaining_depth: u8,
    matcher: &dyn Fn(&ItemStack) -> CarriedItemMatch,
    descend_into_retained: bool,
    removal: &mut CarriedItemRemoval,
) {
    let Some(position) = first_patch_position(stack, DataComponent::Container) else {
        if effective_component_is_nonempty::<ContainerImpl>(
            stack,
            DataComponent::Container,
            |container| !container.items.is_empty(),
        ) {
            removal.unscanned = true;
        }
        return;
    };
    if let Some(component) = &mut stack.patch[position].1 {
        let Some(container) = component.as_mut_any().downcast_mut::<ContainerImpl>() else {
            removal.unscanned = true;
            return;
        };
        let mut read = 0usize;
        let mut write = 0usize;
        while read < container.items.len() {
            if !remove_matching_at_depth(
                &mut container.items[read].1,
                remaining_depth,
                matcher,
                descend_into_retained,
                removal,
            ) {
                if write != read {
                    container.items.swap(write, read);
                }
                write += 1;
            }
            read += 1;
        }
        container.items.truncate(write);
    }
}

fn remove_from_bundle(
    stack: &mut ItemStack,
    remaining_depth: u8,
    matcher: &dyn Fn(&ItemStack) -> CarriedItemMatch,
    descend_into_retained: bool,
    removal: &mut CarriedItemRemoval,
) {
    let Some(position) = first_patch_position(stack, DataComponent::BundleContents) else {
        if effective_component_is_nonempty::<BundleContentsImpl>(
            stack,
            DataComponent::BundleContents,
            |bundle| !bundle.items.is_empty(),
        ) {
            removal.unscanned = true;
        }
        return;
    };
    if let Some(component) = &mut stack.patch[position].1 {
        let Some(bundle) = component.as_mut_any().downcast_mut::<BundleContentsImpl>() else {
            removal.unscanned = true;
            return;
        };
        remove_from_bundle_contents(
            bundle,
            remaining_depth,
            matcher,
            descend_into_retained,
            removal,
        );
    }
}

fn remove_from_bundle_contents(
    bundle: &mut BundleContentsImpl,
    remaining_depth: u8,
    matcher: &dyn Fn(&ItemStack) -> CarriedItemMatch,
    descend_into_retained: bool,
    removal: &mut CarriedItemRemoval,
) {
    let preselected = bundle.selected_item;
    let valid_pos = usize::try_from(preselected)
        .ok()
        .filter(|&index| index < bundle.items.len());

    let mut original = 0usize;
    let mut kept = 0usize;
    // Where the selected item lands once entries ahead of it are dropped.
    let mut remapped_pos = None;
    let mut removed_any = false;
    while original < bundle.items.len() {
        if remove_matching_at_depth(
            &mut bundle.items[original],
            remaining_depth,
            matcher,
            descend_into_retained,
            removal,
        ) {
            removed_any = true;
        } else {
            if kept != original {
                bundle.items.swap(kept, original);
            }
            if valid_pos == Some(original) {
                remapped_pos = Some(kept);
            }
            kept += 1;
        }
        original += 1;
    }
    bundle.items.truncate(kept);

    if removed_any {
        bundle.selected_item = valid_pos.map_or(preselected, |_| {
            remapped_pos
                .and_then(|index| i32::try_from(index).ok())
                .unwrap_or(BundleContentsImpl::NO_SELECTED_ITEM_INDEX)
        });
    }
}
