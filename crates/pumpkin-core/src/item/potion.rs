use crate::entity::living::{EffectSource, LivingEntity};
use pumpkin_data::data_component::DataComponent;
use pumpkin_data::data_component_impl::{
    BlockEntityDataImpl, BucketEntityDataImpl, BundleContentsImpl, ChargedProjectilesImpl,
    ContainerImpl, CustomDataImpl, DataComponentImpl, EntityDataImpl, PotDecorationsImpl,
    PotionContentsImpl, SulfurCubeContentImpl, UseRemainderImpl,
};
use pumpkin_data::effect::StatusEffect;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::potion::Potion;

/// Utilities for reading potion contents from an `ItemStack` and applying effects.
pub struct PotionContents;

/// Source context for applying potion effects (affects scaling rules).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PotionApplicationSource {
    /// Normal application (drinking / splash)
    Normal,
    /// `AreaEffectCloud` application (shorter durations and weaker instant potency)
    AreaEffectCloud,
    Arrow,
}

impl PotionApplicationSource {
    const fn instant_scale(self, scale: f32) -> Option<f32> {
        match self {
            Self::AreaEffectCloud => Some(scale * 0.5),
            Self::Arrow => None,
            Self::Normal => Some(scale),
        }
    }

    const fn duration_scale(self, scale: f32) -> f32 {
        match self {
            Self::AreaEffectCloud => scale * 0.25,
            Self::Arrow | Self::Normal => scale,
        }
    }
}

/// How many carried-container levels [`PotionContents::remove_banned_potions`]
/// descends into. Bundles can hold bundles, so network or command data can nest
/// deeper than the bundle weight limit permits; deeper containers are left
/// untouched and reported rather than recursed into without bound.
const MAX_NESTED_CONTAINER_DEPTH: u8 = 16;

/// Outcome of [`PotionContents::remove_banned_potions`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BannedPotionRemoval {
    /// Banned potion stacks cleared.
    pub removed: usize,
    /// Banned potion stacks kept because a stored item-bearing component, or a
    /// nested stack under one, may hold item data that clearing would delete.
    pub retained_with_item_data: usize,
    /// Banned potion stacks kept because a stored item-bearing component could not
    /// be inspected: raw or custom NBT, or a stored type that does not match its
    /// id.
    pub retained_uninspectable: usize,
    /// A carried container sat past the scan depth limit.
    pub depth_limit_reached: bool,
    /// A carried container on a kept stack could not be scanned in place: a
    /// non-empty item default, or a stored type that does not match its id.
    pub unscanned: bool,
}

impl BannedPotionRemoval {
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

/// Effective `PotionContents` value: the first patch entry, otherwise the item
/// default. `Uninspectable` means the stored type does not match the component id.
enum EffectivePotionContents<'a> {
    Absent,
    Present(&'a PotionContentsImpl),
    Uninspectable,
}

impl PotionContents {
    /// Read effects from an `ItemStack`'s `PotionContents` data component.
    #[must_use]
    pub fn read_potion_effects(
        stack: &ItemStack,
    ) -> Vec<(&'static StatusEffect, i32, u8, bool, bool, bool)> {
        // Prefer generated potion id if present, otherwise use custom_effects
        if let Some(pc) =
            stack.get_data_component::<pumpkin_data::data_component_impl::PotionContentsImpl>()
        {
            // Custom effects present
            let mut out = Vec::new();
            if let Some(potion) = pc
                .potion_id
                .and_then(|id| u8::try_from(id).ok())
                .and_then(pumpkin_data::potion::Potion::from_id)
            {
                for e in potion.effects {
                    out.push((
                        e.effect_type,
                        e.duration,
                        e.amplifier,
                        e.ambient,
                        e.show_particles,
                        e.show_icon,
                    ));
                }
            }

            // Custom effects appended
            for ce in &pc.custom_effects {
                if let Some(se) = StatusEffect::from_minecraft_name(&ce.effect_id) {
                    out.push((
                        se,
                        ce.duration,
                        ce.amplifier as u8,
                        ce.ambient,
                        ce.show_particles,
                        ce.show_icon,
                    ));
                }
            }

            return out;
        }

        Vec::new()
    }

    /// Whether `stack` is a drinkable, splash, or lingering potion whose named
    /// vanilla variant is banned for possession by §26 of
    /// `docs/design/reference/lux.md`.
    ///
    /// Only the named harming, poison, turtle master, and slowness variants match;
    /// potions carrying only unrelated custom effects do not. A `PotionContents`
    /// entry whose stored type does not match its id is not classified as banned.
    #[must_use]
    pub fn is_banned_potion_variant(stack: &ItemStack) -> bool {
        // Base, long, and strong forms of the four banned potions. Harming has no
        // long form, so it is absent here.
        const BANNED_IDS: &[u8] = &[
            Potion::HARMING.id,
            Potion::STRONG_HARMING.id,
            Potion::POISON.id,
            Potion::LONG_POISON.id,
            Potion::STRONG_POISON.id,
            Potion::TURTLE_MASTER.id,
            Potion::LONG_TURTLE_MASTER.id,
            Potion::STRONG_TURTLE_MASTER.id,
            Potion::SLOWNESS.id,
            Potion::LONG_SLOWNESS.id,
            Potion::STRONG_SLOWNESS.id,
        ];

        if !Self::is_potion_item(stack) {
            return false;
        }

        let EffectivePotionContents::Present(contents) = Self::effective_potion_contents(stack)
        else {
            return false;
        };

        contents
            .potion_id
            .and_then(|id| u8::try_from(id).ok())
            .and_then(Potion::from_id)
            .is_some_and(|potion| BANNED_IDS.contains(&potion.id))
    }

    /// Removes banned named potion stacks from `stack` and from the carried
    /// containers nested inside it, in place.
    ///
    /// A banned stack is cleared unless a stored item-bearing component holds item
    /// data that clearing would delete, or its data cannot be proven absent (raw or
    /// custom NBT, a mismatched stored type, or an otherwise empty nested stack
    /// whose patch still carries item-bearing components). Every patch entry is
    /// checked, including entries shadowed by another entry for the same id,
    /// because they can still serialize. Ordinary components, including the potion
    /// contents, custom names and lore, do not keep the stack.
    /// A kept stack is counted in
    /// [`BannedPotionRemoval::retained_with_item_data`] or
    /// [`BannedPotionRemoval::retained_uninspectable`]; a cleared nested stack is
    /// dropped from its container.
    ///
    /// A potion item whose effective `PotionContents` value has a mismatched stored
    /// type is kept and counted in
    /// [`BannedPotionRemoval::retained_uninspectable`] instead of being classified
    /// or cleared. Non-empty custom data is likewise treated as possibly
    /// item-bearing and reported as incomplete, not asserted safe.
    ///
    /// Traversal descends through the effective `Container` (shulker boxes) and
    /// `BundleContents` values by mutating an explicit patch entry in place. A
    /// non-empty value that exists only as an item default, or whose stored type
    /// does not match its id, cannot be scanned and sets
    /// [`BannedPotionRemoval::unscanned`]. Container slot ids and order are
    /// preserved; a bundle keeps its selected item across index shifts, losing the
    /// selection only when that item is removed.
    ///
    /// Nesting past the scan depth limit is left untouched and sets
    /// [`BannedPotionRemoval::depth_limit_reached`]. No partial scan is reported as
    /// complete.
    #[must_use]
    pub fn remove_banned_potions(stack: &mut ItemStack) -> BannedPotionRemoval {
        let mut removal = BannedPotionRemoval::default();
        Self::remove_banned_potions_at_depth(stack, MAX_NESTED_CONTAINER_DEPTH, &mut removal);
        removal
    }

    fn first_patch_position(stack: &ItemStack, id: DataComponent) -> Option<usize> {
        stack
            .patch
            .iter()
            .position(|(component_id, _)| *component_id == id)
    }

    fn is_potion_item(stack: &ItemStack) -> bool {
        stack.item == &Item::POTION
            || stack.item == &Item::SPLASH_POTION
            || stack.item == &Item::LINGERING_POTION
    }

    /// The effective `PotionContents` value, following `get_data_component`'s first
    /// patch entry and then the item default without panicking on a type mismatch.
    fn effective_potion_contents(stack: &ItemStack) -> EffectivePotionContents<'_> {
        if let Some(position) = Self::first_patch_position(stack, DataComponent::PotionContents) {
            return stack.patch[position].1.as_ref().map_or(
                EffectivePotionContents::Absent,
                |component| {
                    component
                        .as_any()
                        .downcast_ref::<PotionContentsImpl>()
                        .map_or(
                            EffectivePotionContents::Uninspectable,
                            EffectivePotionContents::Present,
                        )
                },
            );
        }
        for (id, component) in stack.item.components {
            if *id == DataComponent::PotionContents {
                let component: &dyn DataComponentImpl = *component;
                return component
                    .as_any()
                    .downcast_ref::<PotionContentsImpl>()
                    .map_or(
                        EffectivePotionContents::Uninspectable,
                        EffectivePotionContents::Present,
                    );
            }
        }
        EffectivePotionContents::Absent
    }

    /// Whether the effective value for `id` is non-empty. A stored type that does
    /// not match `T` counts as non-empty because it cannot be inspected safely.
    fn effective_component_is_nonempty<T: DataComponentImpl + 'static>(
        stack: &ItemStack,
        id: DataComponent,
        is_nonempty: fn(&T) -> bool,
    ) -> bool {
        let Some(position) = Self::first_patch_position(stack, id) else {
            return stack.get_data_component::<T>().is_some_and(is_nonempty);
        };
        stack.patch[position].1.as_ref().is_some_and(|component| {
            component
                .as_any()
                .downcast_ref::<T>()
                .is_none_or(is_nonempty)
        })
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
                    component.get_self_enum() != *id || Self::is_item_bearing_component(*id)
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
                DataComponent::Container => {
                    Self::inspect_known::<ContainerImpl>(component, |container| {
                        container
                            .items
                            .iter()
                            .any(|(_, item)| Self::stack_carries_item_data(item))
                    })
                }
                DataComponent::BundleContents => {
                    Self::inspect_known::<BundleContentsImpl>(component, |bundle| {
                        bundle.items.iter().any(Self::stack_carries_item_data)
                    })
                }
                DataComponent::ChargedProjectiles => {
                    Self::inspect_known::<ChargedProjectilesImpl>(component, |projectiles| {
                        !projectiles.projectiles.is_empty()
                    })
                }
                DataComponent::PotDecorations => {
                    Self::inspect_known::<PotDecorationsImpl>(component, |decorations| {
                        !decorations.is_empty()
                    })
                }
                DataComponent::UseRemainder => {
                    Self::inspect_known::<UseRemainderImpl>(component, |remainder| {
                        remainder.remainder.is_some()
                    })
                }
                DataComponent::SulfurCubeContent => {
                    Self::inspect_known::<SulfurCubeContentImpl>(component, |content| {
                        Self::stack_carries_item_data(&content.item)
                    })
                }
                DataComponent::BucketEntityData => {
                    Self::inspect_raw::<BucketEntityDataImpl>(component, |data| {
                        data.nbt.as_ref().is_some_and(|nbt| !nbt.is_empty())
                    })
                }
                DataComponent::BlockEntityData => {
                    Self::inspect_raw::<BlockEntityDataImpl>(component, |data| !data.nbt.is_empty())
                }
                DataComponent::EntityData => {
                    Self::inspect_raw::<EntityDataImpl>(component, |data| {
                        data.nbt.as_ref().is_some_and(|nbt| !nbt.is_empty())
                    })
                }
                DataComponent::CustomData => {
                    Self::inspect_raw::<CustomDataImpl>(component, |data| !data.data.is_empty())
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

    /// Returns true only when `stack` was cleared as a prohibited potion, which
    /// tells its container to drop the entry.
    fn remove_banned_potions_at_depth(
        stack: &mut ItemStack,
        remaining_depth: u8,
        removal: &mut BannedPotionRemoval,
    ) -> bool {
        if !stack.is_empty()
            && Self::is_potion_item(stack)
            && matches!(
                Self::effective_potion_contents(stack),
                EffectivePotionContents::Uninspectable
            )
        {
            removal.retained_uninspectable += 1;
            return false;
        }

        if !stack.is_empty() && Self::is_banned_potion_variant(stack) {
            match Self::stored_item_data(stack) {
                StoredItemData::Present => {
                    removal.retained_with_item_data += 1;
                    return false;
                }
                StoredItemData::Uninspectable => {
                    removal.retained_uninspectable += 1;
                    return false;
                }
                StoredItemData::None => {}
            }
            stack.clear();
            removal.removed += 1;
            return true;
        }

        let carries_items = Self::effective_component_is_nonempty::<ContainerImpl>(
            stack,
            DataComponent::Container,
            |container| !container.items.is_empty(),
        ) || Self::effective_component_is_nonempty::<BundleContentsImpl>(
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
        Self::remove_from_container(stack, nested_depth, removal);
        Self::remove_from_bundle(stack, nested_depth, removal);
        false
    }

    fn remove_from_container(
        stack: &mut ItemStack,
        remaining_depth: u8,
        removal: &mut BannedPotionRemoval,
    ) {
        let Some(position) = Self::first_patch_position(stack, DataComponent::Container) else {
            if Self::effective_component_is_nonempty::<ContainerImpl>(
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
                if !Self::remove_banned_potions_at_depth(
                    &mut container.items[read].1,
                    remaining_depth,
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
        removal: &mut BannedPotionRemoval,
    ) {
        let Some(position) = Self::first_patch_position(stack, DataComponent::BundleContents)
        else {
            if Self::effective_component_is_nonempty::<BundleContentsImpl>(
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
            Self::remove_from_bundle_contents(bundle, remaining_depth, removal);
        }
    }

    fn remove_from_bundle_contents(
        bundle: &mut BundleContentsImpl,
        remaining_depth: u8,
        removal: &mut BannedPotionRemoval,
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
            if Self::remove_banned_potions_at_depth(
                &mut bundle.items[original],
                remaining_depth,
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

    /// Apply instant or duration effects to a target living entity.
    pub fn apply_effects_to(
        target: &LivingEntity,
        effects: Vec<(&'static StatusEffect, i32, u8, bool, bool, bool)>,
        scale: f32,
        source: PotionApplicationSource,
        effect_source: Option<EffectSource<'_>>,
        entity_source: Option<&dyn crate::entity::EntityBase>,
    ) {
        for (effect_type, duration, amplifier, ambient, show_particles, show_icon) in effects {
            // Like vanilla, instant effects are applied once and never added to the active
            // effects, where they would linger.
            if !target.apply_instant_effect(
                effect_type,
                amplifier,
                source.instant_scale(scale).map(f64::from),
                effect_source,
            ) {
                // Duration scaling
                let duration_scale = source.duration_scale(scale);

                // TODO: compare against `living::INFINITE_DURATION` instead of -1.
                let dur = if duration == -1 {
                    -1
                } else {
                    ((duration as f32) * duration_scale).max(1.0) as i32
                };
                let eff = pumpkin_data::potion::Effect {
                    effect_type,
                    duration: dur,
                    amplifier,
                    ambient,
                    show_particles,
                    show_icon,
                    blend: false,
                };
                target.add_effect_with_source(eff, entity_source);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{PotionApplicationSource, PotionContents};
    use pumpkin_data::data_component_impl::{PotionContentsImpl, PotionDurationScaleImpl};
    use pumpkin_data::effect::StatusEffect;
    use pumpkin_data::item::Item;
    use pumpkin_data::item_stack::ItemStack;
    use pumpkin_data::potion::Potion;

    #[test]
    fn tipped_arrow_scale_shortens_duration_without_reducing_instant_potency() {
        let tipped_arrow = ItemStack::new(1, &Item::TIPPED_ARROW);
        let scale = tipped_arrow
            .get_data_component::<PotionDurationScaleImpl>()
            .expect("tipped arrows should define a potion duration scale")
            .scale;

        assert_eq!(PotionApplicationSource::Arrow.duration_scale(scale), 0.125);
        assert_eq!(
            (160.0 * PotionApplicationSource::Arrow.duration_scale(scale)) as i32,
            20
        );
        assert_eq!(PotionApplicationSource::Arrow.instant_scale(scale), None);
    }

    #[test]
    fn freezing_potion_resolves_its_effect() {
        let mut stack = ItemStack::new(1, &Item::POTION);
        stack.set_data_component(PotionContentsImpl {
            potion_id: Some(i32::from(Potion::FREEZING.id)),
            custom_color: None,
            custom_effects: Vec::new(),
            custom_name: None,
        });

        let effects = PotionContents::read_potion_effects(&stack);
        assert_eq!(effects.len(), 1);
        assert_eq!(effects[0].0, &StatusEffect::FREEZING);
        assert_eq!(effects[0].1, 900);
    }
}
