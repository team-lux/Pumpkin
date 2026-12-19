use std::any::Any;
use std::sync::{
    Arc, Mutex as StdMutex, RwLock,
    atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering},
};

use crate::block::entities::PropertyDelegate;
use crate::item::potion::PotionContents;
use crate::plugin::{DenyActions, DenyRuleReadGuard};
use pumpkin_data::block_properties::BlockProperties;
use pumpkin_data::data_component_impl::BrewingFuelImpl;
use pumpkin_data::dimension::Dimension;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::potion::Potion;
use pumpkin_data::potion_brewing::BREWING_RECIPES;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_inventory::{Inventory, sync_read_items_from_nbt, sync_write_items_to_nbt};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::codec::recipe::DynamicRecipe;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;

pub struct BrewingStandBlockEntity {
    pub position: BlockPos,
    world: std::sync::OnceLock<std::sync::Weak<crate::world::World>>,
    pub items: RwLock<[ItemStack; Self::INVENTORY_SIZE]>,
    pub dirty: AtomicBool,
    pub comparator_dirty: AtomicBool,
    pub brew_time: AtomicI32,
    pub total_brew_time: AtomicI32,
    pub fuel: AtomicI32,
    pub total_fuel: AtomicI32,
    pub speed_multiplier_bits: AtomicU32,
    pub last_potion_count: StdMutex<Option<[bool; 3]>>,
    pub ingredient_item: StdMutex<Option<&'static pumpkin_data::item::Item>>,
    pub metadata: super::ContainerMetadata,
}

/// What brewing the current ingredient does to one potion slot.
enum BrewOutcome {
    /// No recipe applies to this slot.
    NoMatch,
    /// A dynamic recipe matched but its output item could not be resolved, so the
    /// slot is left unchanged.
    Unresolved,
    /// The slot becomes this stack.
    Brewed(ItemStack),
}

/// The result of scanning the three potion slots for the current ingredient.
#[derive(Default)]
struct SlotScan {
    /// Whether a brew may start or continue.
    brewable: bool,
    /// Whether the stand has denied outputs and no permitted output, so a fuel refill
    /// would only fill a tank it cannot use.
    blocked_only: bool,
}

impl BrewingStandBlockEntity {
    pub const INVENTORY_SIZE: usize = 5; // 3 potion slots + 1 ingredient + 1 fuel
    pub const ID: &'static str = "minecraft:brewing_stand";
    const DEFAULT_BREW_TICKS: f32 = 400.0;
    const DEFAULT_FUEL_USES: i32 = 20;

    #[must_use]
    pub fn new(position: BlockPos) -> Self {
        use std::array::from_fn;
        Self {
            position,
            world: std::sync::OnceLock::new(),
            items: RwLock::new(from_fn(|_| ItemStack::EMPTY.clone())),
            dirty: AtomicBool::new(false),
            comparator_dirty: AtomicBool::new(false),
            brew_time: AtomicI32::new(0),
            total_brew_time: AtomicI32::new(0),
            fuel: AtomicI32::new(0),
            total_fuel: AtomicI32::new(0),
            speed_multiplier_bits: AtomicU32::new(1.0f32.to_bits()),
            last_potion_count: StdMutex::new(None),
            ingredient_item: StdMutex::new(None),
            metadata: super::ContainerMetadata::default(),
        }
    }

    fn effective_brew_ticks(&self) -> i32 {
        let speed = f32::from_bits(self.speed_multiplier_bits.load(Ordering::Relaxed));
        let clamped_speed = if speed > 0.0 { speed } else { 1.0 };
        (Self::DEFAULT_BREW_TICKS / clamped_speed).ceil() as i32
    }

    fn is_dynamic_reagent(&self, stack: &ItemStack) -> bool {
        let Some(world) = self.world.get().and_then(std::sync::Weak::upgrade) else {
            return false;
        };
        let Some(server) = world.server.upgrade() else {
            return false;
        };
        let key = format!("minecraft:{}", stack.get_item().registry_key);
        server
            .recipe_manager
            .get_dynamic_recipes_internal()
            .iter()
            .any(|recipe| matches!(recipe, DynamicRecipe::Brewing(r) if r.reagent == key))
    }

    fn is_dynamic_potion_input(&self, stack: &ItemStack) -> bool {
        let Some(world) = self.world.get().and_then(std::sync::Weak::upgrade) else {
            return false;
        };
        let Some(server) = world.server.upgrade() else {
            return false;
        };
        let key = format!("minecraft:{}", stack.get_item().registry_key);
        server
            .recipe_manager
            .get_dynamic_recipes_internal()
            .iter()
            .any(|recipe| matches!(recipe, DynamicRecipe::Brewing(r) if r.input_item == key))
    }

    /// Vanilla `setChanged` only persists the entity, comparators react to slot changes instead.
    fn mark_timer_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Check if the current ingredient matches the stored ingredient
    fn ingredient_matches(&self, ingredient: &ItemStack) -> bool {
        self.ingredient_item
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some_and(|stored| !ingredient.is_empty() && ingredient.get_item().id == stored.id)
    }

    /// Scan the three potion slots once, resolving each slot's actual result, and
    /// report whether a brew may proceed and whether a refill would only fill a tank
    /// that a blocked-only stand cannot use.
    ///
    /// The caller must hold the inventory lock so the ingredient and slots cannot
    /// change between the scan and the state transition it authorizes.
    fn scan_slots_in(
        items: &[ItemStack; Self::INVENTORY_SIZE],
        ingredient: &ItemStack,
        world: &Arc<crate::world::World>,
        rules: Option<&DenyRuleReadGuard<'_>>,
    ) -> SlotScan {
        if ingredient.is_empty() {
            return SlotScan::default();
        }

        let denial = Self::brewing_denied_enabled(world);
        let mut has_match = false;
        let mut has_permitted = false;
        let mut has_blocked = false;
        for slot_idx in 0..3usize {
            let slot = &items[slot_idx];
            if slot.is_empty() {
                continue;
            }

            // Resolve the slot's actual result once instead of re-resolving at each
            // matching recipe.
            match Self::resolve_brew(slot, ingredient, world) {
                BrewOutcome::NoMatch => {}
                BrewOutcome::Unresolved => has_match = true,
                BrewOutcome::Brewed(output) => {
                    has_match = true;
                    if Self::brew_output_denied(&output, denial, world, rules) {
                        has_blocked = true;
                    } else {
                        has_permitted = true;
                    }
                }
            }
        }

        // With the legacy config guard on, only a permitted result counts, and an
        // unresolved output is not permitted. Otherwise any permitted result counts,
        // while no permitted result plus a denied output blocks a match that would
        // only leave slots unchanged. With no active guard or rules this stays the
        // vanilla any-match behavior, including unresolved dynamic outputs.
        let brewable = if denial {
            has_permitted
        } else {
            has_permitted || (has_match && !has_blocked)
        };
        SlotScan {
            brewable,
            blocked_only: has_blocked && !has_permitted,
        }
    }

    /// Whether the legacy config guard or a registered declarative deny rule
    /// denies brewing `output`.
    fn brew_output_denied(
        output: &ItemStack,
        legacy_denial: bool,
        world: &Arc<crate::world::World>,
        rules: Option<&DenyRuleReadGuard<'_>>,
    ) -> bool {
        (legacy_denial && PotionContents::is_banned_potion_variant(output))
            || Self::brew_output_denied_by_rules(output, world, rules)
    }

    /// Whether an Overworld declarative deny rule denies `output` for BREW.
    fn brew_output_denied_by_rules(
        output: &ItemStack,
        world: &Arc<crate::world::World>,
        rules: Option<&DenyRuleReadGuard<'_>>,
    ) -> bool {
        let Some(rules) = rules else {
            return false;
        };
        if output.is_empty() || world.dimension != Dimension::OVERWORLD || rules.is_empty() {
            return false;
        }
        rules
            .actions_for(
                output.item.registry_key,
                PotionContents::base_potion_id(output),
            )
            .contains(DenyActions::BREW)
    }

    /// Whether the current Overworld-scoped brew guard has an applicable BREW
    /// deny rule.
    fn brew_rules_active(
        rules: Option<&DenyRuleReadGuard<'_>>,
        world: &Arc<crate::world::World>,
    ) -> bool {
        world.dimension == Dimension::OVERWORLD
            && rules.is_some_and(|rules| {
                rules.has_action_in_dimension(DenyActions::BREW, &Dimension::OVERWORLD)
            })
    }

    /// Whether any guard that can deny a brew output is active in this world.
    fn brew_denial_active(world: &Arc<crate::world::World>) -> bool {
        if Self::brewing_denied_enabled(world) {
            return true;
        }
        let Some(server) = world.server.upgrade() else {
            return false;
        };
        server.has_deny_rules()
    }

    /// Whether the config asks to deny brewing a prohibited named potion variant.
    fn brewing_denied_enabled(world: &Arc<crate::world::World>) -> bool {
        let Some(server) = world.server.upgrade() else {
            return false;
        };
        server
            .advanced_config
            .restrictions
            .deny_banned_potion_brewing
    }

    /// Whether a would-be fuel refill must be suppressed because the stand's outputs
    /// are all blocked while none are permitted.
    fn refill_blocked(&self, world: &Arc<crate::world::World>) -> bool {
        let server = world.server.upgrade();
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Match `try_refill_fuel`'s preconditions so the scan only runs when a refill,
        // and its fuel event, would otherwise happen.
        let refill_possible = self.fuel.load(Ordering::Relaxed) <= 0
            && !items[4].is_empty()
            && items[4].get_data_component::<BrewingFuelImpl>().is_some();
        if !refill_possible {
            return false;
        }
        let rules = server.as_ref().map(|server| server.deny_rules_read());
        Self::scan_slots_in(&items, &items[3], world, rules.as_ref()).blocked_only
    }

    /// Resolve, once, the exact result of brewing `ingredient` in `slot`: the static
    /// recipes first, then the loaded dynamic recipes.
    ///
    /// This is the single construction used both to preflight denial and to apply the
    /// brew, so the checked result is exactly what would be written to the slot.
    fn resolve_brew(
        slot: &ItemStack,
        ingredient: &ItemStack,
        world: &Arc<crate::world::World>,
    ) -> BrewOutcome {
        let slot_item_id = slot.get_item().id;
        let potion_id = slot
            .get_data_component::<pumpkin_data::data_component_impl::PotionContentsImpl>()
            .and_then(|pc| pc.potion_id);

        // 1. Data-driven BREWING_RECIPES from datapack
        for recipe in &BREWING_RECIPES {
            if slot_item_id == recipe.from_item().id
                && recipe.ingredient().id == ingredient.get_item().id
                && potion_id == Some(recipe.from_potion().id as i32)
            {
                let mut new_slot = ItemStack::new(1, recipe.to_item());
                let mut pc = slot
                    .get_data_component::<pumpkin_data::data_component_impl::PotionContentsImpl>()
                    .cloned()
                    .unwrap_or_else(|| pumpkin_data::data_component_impl::PotionContentsImpl {
                        potion_id: None,
                        custom_color: None,
                        custom_effects: Vec::new(),
                        custom_name: None,
                    });
                pc.potion_id = Some(recipe.to_potion().id as i32);
                new_slot.set_data_component(pc);
                return BrewOutcome::Brewed(new_slot);
            }
        }

        // 2. Dynamic brewing recipes from loaded datapacks
        let Some(server) = world.server.upgrade() else {
            return BrewOutcome::NoMatch;
        };
        let dynamic_recipes = server.recipe_manager.get_dynamic_recipes_internal();
        let slot_key = format!("minecraft:{}", slot.get_item().registry_key);
        let ing_key = format!("minecraft:{}", ingredient.get_item().registry_key);
        let mut matched = false;
        for dyn_recipe in &dynamic_recipes {
            if let DynamicRecipe::Brewing(r) = dyn_recipe
                && r.input_item == slot_key
                && r.reagent == ing_key
            {
                if let Some(req_pot) = &r.input_potion {
                    let current_pot = potion_id
                        .and_then(|id| Potion::from_id(id as u8))
                        .map(|p| format!("minecraft:{}", p.name));
                    if current_pot.as_deref() != Some(req_pot.as_str()) {
                        continue;
                    }
                }
                matched = true;
                if let Some(target_item) = Item::from_registry_key(
                    r.output_item
                        .strip_prefix("minecraft:")
                        .unwrap_or(&r.output_item),
                ) {
                    let mut new_slot = ItemStack::new(1, target_item);
                    let mut pc = slot
                        .get_data_component::<pumpkin_data::data_component_impl::PotionContentsImpl>()
                        .cloned()
                        .unwrap_or_else(|| pumpkin_data::data_component_impl::PotionContentsImpl {
                            potion_id: None,
                            custom_color: None,
                            custom_effects: Vec::new(),
                            custom_name: None,
                        });
                    if let Some(out_pot_name) = &r.output_potion
                        && let Some(out_pot) = Potion::from_name(
                            out_pot_name
                                .strip_prefix("minecraft:")
                                .unwrap_or(out_pot_name),
                        )
                    {
                        pc.potion_id = Some(out_pot.id as i32);
                    }
                    new_slot.set_data_component(pc);
                    return BrewOutcome::Brewed(new_slot);
                }
            }
        }

        if matched {
            BrewOutcome::Unresolved
        } else {
            BrewOutcome::NoMatch
        }
    }

    /// Perform the brewing process on all valid potion slots
    fn do_brew(&self, world: &Arc<crate::world::World>, ingredient: &ItemStack) {
        if ingredient.is_empty() {
            return;
        }

        // Fire BrewEvent before mutating items
        if let Some(server) = world.server.upgrade() {
            let mut brew_event = crate::plugin::api::events::inventory::brew::BrewEvent::new(
                self.position,
                self.fuel.load(Ordering::Relaxed) as u8,
            );
            brew_event = server.plugin_manager.fire_blocking(&server, brew_event);
            if brew_event.cancelled {
                return;
            }
        }

        // Brew potion slots
        let mut ingredient_used = false;
        let mut dropped_remainder = None;
        {
            let server = world.server.upgrade();
            let Ok(mut items) = self.items.write() else {
                return;
            };
            let rules = server.as_ref().map(|server| server.deny_rules_read());

            let denial = Self::brewing_denied_enabled(world);
            for slot_idx in 0..3usize {
                let slot = &mut items[slot_idx];
                if slot.is_empty() {
                    continue;
                }

                let outcome = Self::resolve_brew(slot, ingredient, world);
                let BrewOutcome::Brewed(new_slot) = outcome else {
                    continue;
                };
                // A slot whose actual result is denied by either guard is left
                // untouched; permitted slots in the same brew still apply.
                if Self::brew_output_denied(&new_slot, denial, world, rules.as_ref()) {
                    continue;
                }
                *slot = new_slot;
                ingredient_used = true;
            }

            // Consume one ingredient
            if ingredient_used {
                let remainder = items[3].crafting_remainder();
                items[3].decrement(1);
                if let Some(remainder) = remainder {
                    if items[3].is_empty() {
                        items[3] = remainder;
                    } else {
                        dropped_remainder = Some(remainder);
                    }
                }
            }
        }

        if let Some(remainder) = dropped_remainder {
            world.drop_stack(&self.position, remainder);
        }

        if !ingredient_used {
            return;
        }

        // Check the remaining ingredient and immediately start the next brew under
        // one inventory lock and stable deny-rule read guard, so a concurrent change
        // cannot spend fuel on a stand whose current outputs are denied.
        let server = world.server.upgrade();
        if let Ok(items) = self.items.write() {
            let rules = server.as_ref().map(|server| server.deny_rules_read());
            let brewable = Self::scan_slots_in(&items, &items[3], world, rules.as_ref()).brewable;
            let remaining = &items[3];
            if remaining.is_empty()
                || !self
                    .ingredient_item
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_some_and(|stored| remaining.get_item().id == stored.id)
            {
                *self
                    .ingredient_item
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            }

            if self.fuel.load(Ordering::Relaxed) > 0 && brewable {
                let next_ticks = self.effective_brew_ticks();
                self.fuel.fetch_sub(1, Ordering::Relaxed);
                self.brew_time.store(next_ticks, Ordering::Relaxed);
                self.total_brew_time.store(next_ticks, Ordering::Relaxed);
                *self
                    .ingredient_item
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(items[3].get_item());
            } else {
                self.brew_time.store(0, Ordering::Relaxed);
            }
        }

        // Play sound at the center of the block
        let pos = Vector3::new(
            self.position.0.x as f64 + 0.5,
            self.position.0.y as f64 + 0.5,
            self.position.0.z as f64 + 0.5,
        );
        world.play_sound(Sound::BlockBrewingStandBrew, SoundCategory::Blocks, &pos);

        // Mark dirty to trigger update
        self.mark_dirty();
    }

    fn try_refill_fuel(&self, world: &Arc<crate::world::World>) -> bool {
        let server = world.server.upgrade();
        let (expected_fuel, default_uses, speed_multiplier) = if self.fuel.load(Ordering::Relaxed)
            <= 0
            && let Ok(items) = self.items.try_read()
            && !items[4].is_empty()
            && let Some(fuel_comp) = items[4].get_data_component::<BrewingFuelImpl>()
        {
            (
                items[4].clone(),
                fuel_comp.get_uses(),
                fuel_comp.get_speed_multiplier(),
            )
        } else {
            return false;
        };

        let initial_power = u16::try_from(default_uses.max(0)).unwrap_or(u16::MAX);
        let fuel_power = if let Some(server) = server.as_ref() {
            let mut fuel_event = crate::plugin::api::events::inventory::brewing_stand_fuel::BrewingStandFuelEvent::new(
                self.position,
                initial_power,
            );
            fuel_event = server.plugin_manager.fire_blocking(server, fuel_event);

            if fuel_event.cancelled {
                return false;
            }

            if fuel_event.fuel_power == initial_power {
                default_uses
            } else {
                i32::from(fuel_event.fuel_power)
            }
        } else {
            default_uses
        };

        // The fuel event handler can change the stand's bottles. Skip the refill if
        // the stand became blocked-only during the event, so no fuel is committed
        // for a stand that cannot brew a permitted potion. No inventory guard is
        // held here, so this read cannot recurse into the write below.
        if Self::brew_denial_active(world) && self.refill_blocked(world) {
            return false;
        }

        let mut dropped_remainder = None;
        let refilled = if self.fuel.load(Ordering::Relaxed) <= 0
            && let Ok(mut items) = self.items.try_write()
            && !items[4].is_empty()
            && items[4].are_equal(&expected_fuel)
        {
            let rules = server.as_ref().map(|server| server.deny_rules_read());
            let denial_active = Self::brewing_denied_enabled(world)
                || Self::brew_rules_active(rules.as_ref(), world);
            if denial_active
                && Self::scan_slots_in(&items, &items[3], world, rules.as_ref()).blocked_only
            {
                false
            } else {
                let remainder = items[4].crafting_remainder();
                self.fuel.store(fuel_power, Ordering::Relaxed);
                self.total_fuel.store(fuel_power, Ordering::Relaxed);
                self.speed_multiplier_bits
                    .store(speed_multiplier.to_bits(), Ordering::Relaxed);
                items[4].decrement(1);
                if let Some(remainder) = remainder {
                    if items[4].is_empty() {
                        items[4] = remainder;
                    } else {
                        dropped_remainder = Some(remainder);
                    }
                }
                // The fuel slot shrank, comparators needs an update.
                self.comparator_dirty.store(true, Ordering::Relaxed);
                true
            }
        } else {
            false
        };

        if let Some(remainder) = dropped_remainder {
            world.drop_stack(&self.position, remainder);
        }

        refilled
    }
}

impl pumpkin_inventory::Inventory for BrewingStandBlockEntity {
    fn size(&self) -> usize {
        Self::INVENTORY_SIZE
    }

    fn is_empty(&self) -> bool {
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for slot in items.iter() {
            if !slot.is_empty() {
                return false;
            }
        }
        true
    }

    fn get_stack(&self, slot: usize) -> ItemStack {
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        items[slot].clone()
    }

    fn remove_stack(&self, slot: usize) -> ItemStack {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let removed = std::mem::replace(&mut items[slot], ItemStack::EMPTY.clone());
        self.mark_dirty();
        removed
    }

    fn remove_stack_specific(&self, slot: usize, amount: u8) -> ItemStack {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let taken = if items[slot].item_count <= amount {
            std::mem::replace(&mut items[slot], ItemStack::EMPTY.clone())
        } else {
            let mut taken = items[slot].clone();
            taken.item_count = amount;
            items[slot].item_count -= amount;
            taken
        };
        self.mark_dirty();
        taken
    }

    fn set_stack(&self, slot: usize, stack: ItemStack) {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        items[slot] = stack;
        self.mark_dirty();
    }

    fn update_stack(&self, slot: usize, update: &mut dyn FnMut(&mut ItemStack) -> bool) -> bool {
        pumpkin_inventory::update_locked_stack(&self.items, slot, update)
    }

    fn on_open(&self) {}

    fn on_close(&self) {}

    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
        self.comparator_dirty.store(true, Ordering::Relaxed);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn is_valid_slot_for(&self, slot: usize, stack: &ItemStack) -> bool {
        if stack.is_empty() {
            return false;
        }

        match slot {
            // Slots 0-2: valid potion input, only when the bottle slot is currently empty.
            0..=2 => {
                self.get_stack(slot).is_empty()
                    && (pumpkin_inventory::brewing::brewing_screen_handler::is_potion_item(
                        stack.get_item(),
                    ) || BREWING_RECIPES
                        .iter()
                        .any(|r| r.from_item().id == stack.get_item().id)
                        || self.is_dynamic_potion_input(stack))
            }
            // Slot 3: brewing reagent.
            3 => {
                BREWING_RECIPES
                    .iter()
                    .any(|r| r.ingredient().id == stack.get_item().id)
                    || self.is_dynamic_reagent(stack)
            }
            // Slot 4: fuel (`minecraft:brewing_fuel` data component, 26.3+).
            4 => stack.get_data_component::<BrewingFuelImpl>().is_some(),
            _ => false,
        }
    }

    fn is_sided(&self) -> bool {
        true
    }

    fn get_slots_for_face(&self, direction: pumpkin_data::BlockDirection) -> &'static [usize] {
        match direction {
            pumpkin_data::BlockDirection::Up => &[3],
            pumpkin_data::BlockDirection::Down => &[0, 1, 2, 3],
            _ => &[0, 1, 2, 4],
        }
    }

    fn can_take_item_through_face(
        &self,
        slot: usize,
        stack: &ItemStack,
        _direction: pumpkin_data::BlockDirection,
    ) -> bool {
        if slot == 3 {
            stack.get_item().id == Item::GLASS_BOTTLE.id
        } else {
            true
        }
    }
}

impl pumpkin_inventory::Clearable for BrewingStandBlockEntity {
    fn clear(&self) {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        items.fill_with(|| ItemStack::EMPTY.clone());
        self.mark_dirty();
    }
}

impl crate::block::entities::BlockEntity for BrewingStandBlockEntity {
    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn from_nbt(nbt: &NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        let mut entity = Self::new(position);
        entity.metadata = super::ContainerMetadata::from_nbt(nbt);

        // Load brew time / fuel if present in NBT (26.3 writes Ints; legacy worlds used Short/Byte)
        if let Some(bt) = nbt
            .get_int("BrewTime")
            .or_else(|| nbt.get_short("BrewTime").map(i32::from))
        {
            entity.brew_time.store(bt, Ordering::Relaxed);
        }
        entity.total_brew_time.store(
            nbt.get_int("total_brew_time")
                .unwrap_or(Self::DEFAULT_BREW_TICKS as i32),
            Ordering::Relaxed,
        );
        if let Some(f) = nbt
            .get_int("Fuel")
            .or_else(|| nbt.get_byte("Fuel").map(i32::from))
        {
            entity.fuel.store(f, Ordering::Relaxed);
        }
        entity.total_fuel.store(
            nbt.get_int("total_fuel").unwrap_or(Self::DEFAULT_FUEL_USES),
            Ordering::Relaxed,
        );
        if let Some(speed) = nbt.get_float("speed_multiplier") {
            entity
                .speed_multiplier_bits
                .store(speed.to_bits(), Ordering::Relaxed);
        }

        // Load inventory items from NBT
        let items = entity
            .items
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sync_read_items_from_nbt(nbt, items);

        // If there's an ingredient in slot 3, remember its base item for matching
        let ingredient_item = (!items[3].is_empty()).then(|| items[3].get_item());

        // Recompute last_potion_count so visuals are correct after load
        let mut current: [bool; 3] = [false; 3];
        for (i, slot) in items.iter().take(3).enumerate() {
            current[i] = !slot.is_empty()
                && (slot
                    .get_data_component::<pumpkin_data::data_component_impl::PotionContentsImpl>()
                    .is_some()
                    || slot.get_item().id == pumpkin_data::item::Item::GLASS_BOTTLE.id);
        }

        if let Some(item) = ingredient_item {
            *entity
                .ingredient_item
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(item);
        }

        *entity
            .last_potion_count
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(current);

        entity
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        // Persist brew state (`BrewingStandBlockEntity.saveAdditional` in 26.3)
        nbt.put_int("BrewTime", self.brew_time.load(Ordering::Relaxed));
        nbt.put_int(
            "total_brew_time",
            self.total_brew_time.load(Ordering::Relaxed),
        );
        self.write_inventory_nbt(nbt, true);
        nbt.put_int("Fuel", self.fuel.load(Ordering::Relaxed));
        nbt.put_int("total_fuel", self.total_fuel.load(Ordering::Relaxed));
        nbt.put_float(
            "speed_multiplier",
            f32::from_bits(self.speed_multiplier_bits.load(Ordering::Relaxed)),
        );
        self.metadata.write_nbt(nbt);
    }

    fn apply_item_components(&self, stack: &ItemStack) {
        self.metadata.apply_item_components(stack);
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        super::apply_container_items_to_slice(stack, &mut *items);
    }

    fn collect_item_components(&self, stack: &mut ItemStack) {
        self.metadata.collect_name_only(stack);
    }

    fn collect_pick_item_components(&self, stack: &mut ItemStack) {
        self.metadata.collect_item_components(stack);
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        super::collect_container_items_from_slice(&*items, stack);
    }

    fn get_lock(&self) -> Option<pumpkin_data::data_component_impl::LockImpl> {
        self.metadata.get_lock()
    }

    fn get_custom_name(&self) -> Option<pumpkin_util::text::TextComponent> {
        self.metadata.get_custom_name()
    }

    fn get_inventory(self: Arc<Self>) -> Option<Arc<dyn Inventory>> {
        Some(self)
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut nbt = NbtCompound::new();
        nbt.put_int("BrewTime", self.brew_time.load(Ordering::Relaxed));
        nbt.put_int(
            "total_brew_time",
            self.total_brew_time.load(Ordering::Relaxed),
        );
        nbt.put_int("Fuel", self.fuel.load(Ordering::Relaxed));
        nbt.put_int("total_fuel", self.total_fuel.load(Ordering::Relaxed));
        nbt.put_float(
            "speed_multiplier",
            f32::from_bits(self.speed_multiplier_bits.load(Ordering::Relaxed)),
        );
        if let Ok(items) = self.items.try_read() {
            sync_write_items_to_nbt(&*items, &mut nbt);
        }
        Some(nbt)
    }

    fn bedrock_block_actor_data(
        &self,
        _state_id: pumpkin_data::BlockStateId,
    ) -> Option<NbtCompound> {
        Some(build_brewing_stand_actor(
            self.position,
            self.brew_time.load(Ordering::Relaxed),
            self.fuel.load(Ordering::Relaxed),
            None,
        ))
    }

    fn is_comparator_dirty(&self) -> bool {
        self.comparator_dirty.load(Ordering::Relaxed)
    }

    fn clear_comparator_dirty(&self) {
        self.comparator_dirty.store(false, Ordering::Relaxed);
    }

    fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }

    fn clear_dirty(&self) {
        self.dirty.store(false, Ordering::Relaxed);
    }

    fn set_world(&self, world: std::sync::Weak<crate::world::World>) {
        let _ = self.world.set(world);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    #[allow(clippy::too_many_lines)]
    fn tick(&self, world: &Arc<crate::world::World>) {
        let _ = self.world.set(Arc::downgrade(world));

        // Suppress a fuel refill for a blocked-only stand when a brew denial is
        // active. The peek (and its scan) only runs when a refill could actually
        // fire the fuel event, so the flag-off and no-refill paths keep the original
        // refill-before-scan order.
        let fuel_refilled = if Self::brew_denial_active(world) && self.refill_blocked(world) {
            false
        } else {
            self.try_refill_fuel(world)
        };

        // Read the ingredient and scan again after any refill/event, so the state
        // transition sees the slots as they are now rather than before the event.
        let server = world.server.upgrade();
        let Ok(items) = self.items.try_read() else {
            return;
        };
        let rules = server.as_ref().map(|server| server.deny_rules_read());
        let ingredient = items[3].clone();
        let brewable = Self::scan_slots_in(&items, &items[3], world, rules.as_ref()).brewable;
        drop(rules);
        drop(items);
        let is_brewing = self.brew_time.load(Ordering::Relaxed) > 0;

        // Handle brewing state machine
        if is_brewing {
            // Decrement brew time
            let new_brew_time = self.brew_time.fetch_sub(1, Ordering::Relaxed) - 1;
            let is_done_brewing = new_brew_time == 0;

            if is_done_brewing && brewable {
                // Brewing complete
                self.do_brew(world, &ingredient);
            } else if !brewable || !self.ingredient_matches(&ingredient) {
                // Cancel brewing
                self.brew_time.store(0, Ordering::Relaxed);
                self.mark_timer_dirty();
            } else {
                // Continue brewing
                self.mark_timer_dirty();
            }
        } else if brewable && self.fuel.load(Ordering::Relaxed) > 0 {
            let server = world.server.upgrade();
            let default_ticks = self.effective_brew_ticks();
            let brew_time = if let Some(server) = server.as_ref() {
                let mut start_event =
                    crate::plugin::api::events::block::brewing_start::BrewingStartEvent::new(
                        self.position,
                        world.clone(),
                        default_ticks,
                    );
                start_event = server.plugin_manager.fire_blocking(server, start_event);
                if start_event.cancelled {
                    return;
                }
                start_event.brewing_time
            } else {
                default_ticks
            };

            // The start event runs without the inventory lock and can change the
            // slots or register a deny rule. Keep a stable deny-rule read guard with
            // the inventory lock through the scan and fuel deduction. With no BREW
            // rule, keep the pre-event decision so event mutations preserve the
            // previous vanilla behavior.
            let Ok(items) = self.items.write() else {
                return;
            };
            let rules = server.as_ref().map(|server| server.deny_rules_read());
            let has_brew_rules = Self::brew_rules_active(rules.as_ref(), world);
            let started = if has_brew_rules {
                self.fuel.load(Ordering::Relaxed) > 0
                    && Self::scan_slots_in(&items, &items[3], world, rules.as_ref()).brewable
            } else {
                true
            };
            if started {
                // Start new brewing cycle
                let ingredient_item = if has_brew_rules {
                    items[3].get_item()
                } else {
                    ingredient.get_item()
                };
                self.fuel.fetch_sub(1, Ordering::Relaxed);
                self.brew_time.store(brew_time, Ordering::Relaxed);
                self.total_brew_time.store(brew_time, Ordering::Relaxed);
                *self
                    .ingredient_item
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ingredient_item);
            }
            drop(rules);
            drop(items);
            if started || fuel_refilled {
                self.mark_timer_dirty();
            }
        } else if fuel_refilled {
            // Mark dirty if fuel was refilled to update fuel indicator
            self.mark_timer_dirty();
        }

        // Ensure clients are notified when potion slot contents (and their data) change.
        // Compute current presence bits for the three bottle slots
        let mut current: [bool; 3] = [false; 3];
        if let Ok(items_guard) = self.items.try_read() {
            for (i, slot) in items_guard.iter().take(3).enumerate() {
                // Consider a potion slot "present" when it has an item and a PotionContents component or is a glass bottle
                current[i] = !slot.is_empty() && (slot.get_data_component::<pumpkin_data::data_component_impl::PotionContentsImpl>().is_some() || slot.get_item().id == Item::GLASS_BOTTLE.id);
            }
        }

        // If potion presence changed, update block state so clients see the new bottles.
        // `last_potion_count` is only recorded once the state is actually written below, so a
        // stale entity that bails out at the block-id guard will retry on a later tick instead of
        // believing the update was already applied.
        let needs_update = {
            let last_guard = self
                .last_potion_count
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            last_guard.as_ref() != Some(&current)
        };

        if needs_update {
            // Update the block state properties for the brewing stand to reflect bottle presence
            let (block, state) = world.get_block_and_state(&self.position);
            // Use generated block properties helper to produce a new state id with the bits set
            if pumpkin_data::block_properties::BrewingStandLikeProperties::handles_block_id(
                block.id,
            ) {
                let mut props =
                    pumpkin_data::block_properties::BrewingStandLikeProperties::from_state_id(
                        state.id,
                    );
                // Generated field names use raw identifiers for clarity
                props.r#has_bottle_0 = current[0];
                props.r#has_bottle_1 = current[1];
                props.r#has_bottle_2 = current[2];

                world.set_block_state(
                    &self.position,
                    props.to_state_id(block),
                    crate::world::BlockFlags::NOTIFY_ALL,
                );

                *self
                    .last_potion_count
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(current);

                // Also mark dirty so inventory/container updates are sent to open screens.
                // The slot change that flipped these bits already flagged the comparator.
                self.mark_timer_dirty();
            }
        }
    }

    fn to_property_delegate(self: Arc<Self>) -> Option<Arc<dyn PropertyDelegate>> {
        Some(self as Arc<dyn PropertyDelegate>)
    }
}

impl PropertyDelegate for BrewingStandBlockEntity {
    fn get_property(&self, index: i32) -> i32 {
        match index {
            0 => self.brew_time.load(Ordering::Relaxed),
            1 => self.fuel.load(Ordering::Relaxed),
            2 => self.total_brew_time.load(Ordering::Relaxed),
            3 => self.total_fuel.load(Ordering::Relaxed),
            _ => 0,
        }
    }

    fn set_property(&self, index: i32, value: i32) {
        match index {
            0 => self.brew_time.store(value, Ordering::Relaxed),
            1 => self.fuel.store(value, Ordering::Relaxed),
            2 => self.total_brew_time.store(value, Ordering::Relaxed),
            3 => self.total_fuel.store(value, Ordering::Relaxed),
            _ => {}
        }
    }

    fn get_properties_size(&self) -> i32 {
        4
    }
}

/// Builds the Bedrock block-actor NBT for brewing stands.
#[must_use]
pub fn build_brewing_stand_actor(
    position: BlockPos,
    cook_time: i32,
    fuel: i32,
    custom_name: Option<&str>,
) -> NbtCompound {
    super::bedrock::BedrockBlockActorBuilder::new("BrewingStand", position)
        .custom_name(custom_name)
        .put_short("CookTime", cook_time as i16)
        .put_short("FuelAmount", fuel as i16)
        .put_short("FuelTotal", 20)
        .finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brewing_stand_actor_builder() {
        let pos = BlockPos::new(9, 64, 9);
        let nbt = build_brewing_stand_actor(pos, 200, 15, Some("Brew"));
        assert_eq!(nbt.get_string("id"), Some("BrewingStand"));
        assert_eq!(nbt.get_short("CookTime"), Some(200));
        assert_eq!(nbt.get_short("FuelAmount"), Some(15));
        assert_eq!(nbt.get_short("FuelTotal"), Some(20));
        assert_eq!(nbt.get_string("CustomName"), Some("Brew"));
    }
}
