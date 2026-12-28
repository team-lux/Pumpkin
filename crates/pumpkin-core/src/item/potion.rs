use crate::entity::living::{EffectSource, LivingEntity};
use crate::item::carried::{
    CarriedItemMatch, CarriedItemRemoval, remove_matching_carried_items_with_retained_policy,
};
use pumpkin_data::data_component::DataComponent;
use pumpkin_data::data_component_impl::{DataComponentImpl, PotionContentsImpl};
use pumpkin_data::effect::StatusEffect;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::potion::Potion;

/// Utilities for reading potion contents from an `ItemStack` and applying effects.
pub struct PotionContents;

/// Source context for applying potion effects (affects scaling rules).
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum PotionApplicationSource {
    Normal,
    Splash {
        intensity: f64,
    },
    /// `AreaEffectCloud` application (shorter durations and weaker instant potency)
    AreaEffectCloud,
    Arrow,
}

impl PotionApplicationSource {
    const fn instant_scale(self, scale: f32) -> Option<f64> {
        match self {
            Self::AreaEffectCloud => Some(0.5),
            Self::Arrow => None,
            Self::Normal => Some(scale as f64),
            Self::Splash { intensity } => Some(intensity),
        }
    }
}

fn scaled_duration(duration: i32, scale: f32) -> i32 {
    if duration == -1 {
        -1
    } else {
        ((duration as f32) * scale).max(1.0) as i32
    }
}

/// Legacy outcome type returned by [`PotionContents::remove_banned_potions`].
pub type BannedPotionRemoval = CarriedItemRemoval;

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

    /// Returns the effective named vanilla base potion id in `stack`'s
    /// `PotionContents` component, if any.
    ///
    /// Uses the same effective component lookup as
    /// [`Self::is_banned_potion_variant`]: the first patch entry replaces the
    /// item default, a removed component is absent, and a stored type that does
    /// not match its id is uninspectable. Uninspectable contents, custom-effect
    /// contents without a named potion id, and ids that do not resolve to a
    /// vanilla potion return `None`. The item type is not checked.
    #[must_use]
    pub fn base_potion_id(stack: &ItemStack) -> Option<u8> {
        let EffectivePotionContents::Present(contents) = Self::effective_potion_contents(stack)
        else {
            return None;
        };
        contents
            .potion_id
            .and_then(|id| u8::try_from(id).ok())
            .and_then(Potion::from_id)
            .map(|potion| potion.id)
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

    /// Whether `stack`'s effective `PotionContents` value has a stored type that
    /// does not match its component id and therefore cannot be inspected.
    ///
    /// Absent components, valid named potions, and custom-effect contents are
    /// inspectable. The item type is not checked.
    #[must_use]
    pub fn has_uninspectable_potion_contents(stack: &ItemStack) -> bool {
        matches!(
            Self::effective_potion_contents(stack),
            EffectivePotionContents::Uninspectable
        )
    }

    /// Removes banned named potion stacks from `stack` and from the carried
    /// containers nested inside it, in place.
    ///
    /// This is the legacy banned-variant guard; [`Self::remove_banned_potions`]
    /// delegates to the shared carried-item traversal with its original
    /// non-descending retained-stack policy, so a kept banned stack still stops
    /// that subtree. A potion item whose effective `PotionContents` value has a
    /// mismatched stored type is kept and counted in
    /// [`CarriedItemRemoval::retained_uninspectable`] instead of being classified
    /// or cleared.
    #[must_use]
    pub fn remove_banned_potions(stack: &mut ItemStack) -> BannedPotionRemoval {
        remove_matching_carried_items_with_retained_policy(
            stack,
            |stack| {
                if !Self::is_potion_item(stack) {
                    return CarriedItemMatch::NoMatch;
                }
                if matches!(
                    Self::effective_potion_contents(stack),
                    EffectivePotionContents::Uninspectable
                ) {
                    return CarriedItemMatch::Uninspectable;
                }
                if Self::is_banned_potion_variant(stack) {
                    CarriedItemMatch::Match
                } else {
                    CarriedItemMatch::NoMatch
                }
            },
            false,
        )
    }

    fn first_patch_position(stack: &ItemStack, id: DataComponent) -> Option<usize> {
        stack
            .patch
            .iter()
            .position(|(component_id, _)| *component_id == id)
    }

    pub fn is_potion_item(stack: &ItemStack) -> bool {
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
                source.instant_scale(scale),
                effect_source,
            ) {
                let dur = match source {
                    PotionApplicationSource::Splash { intensity } if duration != -1 => {
                        let ticks =
                            (intensity * f64::from(duration) * f64::from(scale) + 0.5) as i32;
                        if ticks <= 20 {
                            continue;
                        }
                        ticks
                    }
                    _ => scaled_duration(duration, scale),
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

        assert_eq!(scale, 0.125);
        assert_eq!(super::scaled_duration(160, scale), 20);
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
