use std::sync::Arc;
use std::sync::atomic::Ordering;

use pumpkin_data::attributes::Attributes;
use pumpkin_data::damage::DamageType;
use pumpkin_data::entity::EntityType;
use pumpkin_data::sound::Sound;
use pumpkin_data::tag::{self, Taggable, WorldgenBiome};
use pumpkin_util::Difficulty;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::random::RandomImpl;
use rand::RngExt;

use crate::entity::custom_sound::CustomSound;
use crate::entity::{
    Entity, EntityBase,
    mob::{
        Mob, MobEntity,
        cube_mob::{self, CubeMob, CubeMobData},
        spawn::{EntitySpawnReason, SpawnGroupData, SpawnRuleLevel},
    },
};
use crate::world::World;

const PASSENGER_SINK_PER_SIZE: f64 = 0.015_625;
const CORE_LOGICAL_SIZE: i32 = 1;

/// Empty space this primitive adds outside every face of a core hitbox, in blocks.
pub const CORE_FACE_CLEARANCE: f32 = 0.01;

/// Damage core hitboxes accept through the normal living-entity damage pipeline:
/// player melee, mob melee, and projectiles. Everything else is refused before health
/// is touched. Refusing only skips the damage application, not the caller's own effects
/// such as fall distance, fire ticks or block collision callbacks.
fn accepts_core_damage(damage_type: DamageType) -> bool {
    damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_PLAYER_ATTACK)
        || damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_PROJECTILE)
        || damage_type == DamageType::MOB_ATTACK
        || damage_type == DamageType::MOB_ATTACK_NO_AGGRO
        || damage_type == DamageType::STING
        || damage_type == DamageType::SPIT
        || damage_type == DamageType::FIREWORKS
}

pub struct SlimeEntity {
    entity: Arc<MobEntity>,
    cube: CubeMobData,
    core: bool,
}

impl SlimeEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        let slime = Arc::new(Self::without_goals(entity));
        cube_mob::register_hostile_cube_goals(&slime);
        slime
    }

    /// The shared state of slimes and magma cubes, for the owner to register its own goals.
    pub(super) fn without_goals(entity: Entity) -> Self {
        Self::construct(entity, false)
    }

    fn construct(entity: Entity, core: bool) -> Self {
        let slime = Self {
            entity: Arc::new(MobEntity::new(entity)),
            cube: CubeMobData::default(),
            core,
        };
        slime.get_entity().data.store(1, Ordering::Relaxed);
        slime
    }

    /// Full edge length of a cubic core hitbox for a core of `core_edge`, with
    /// [`CORE_FACE_CLEARANCE`] outside every face.
    #[must_use]
    pub const fn core_hitbox_width(core_edge: f32) -> f32 {
        core_edge + 2.0 * CORE_FACE_CLEARANCE
    }

    /// Builds an inert, invisible core slime whose cubic hitbox is centered on `center`.
    ///
    /// `width` is the full edge length of the hitbox on all three axes, not the slime's
    /// logical size, which stays pinned to 1. The scale attribute carries the size
    /// (`width / 0.52`), so the hitbox is `width` wide and tall and `get_size()` returns 1.
    /// Returns `None` when `width` is not finite or falls outside the scale attribute's
    /// range (`0.0325..=8.32`). The entity is not spawned; call [`Self::spawn_core`].
    pub fn new_core_at_center(
        world: Arc<World>,
        center: Vector3<f64>,
        width: f32,
    ) -> Option<Arc<Self>> {
        let (scale, width) = Self::core_scale(width)?;
        Some(Self::new_core(
            world,
            Vector3::new(center.x, center.y - f64::from(width) / 2.0, center.z),
            scale,
        ))
    }

    /// Builds an inert, invisible core slime whose cubic hitbox bottom-center is `bottom`.
    ///
    /// `width` has the same contract as [`Self::new_core_at_center`].
    pub fn new_core_at_bottom(
        world: Arc<World>,
        bottom: Vector3<f64>,
        width: f32,
    ) -> Option<Arc<Self>> {
        let (scale, _) = Self::core_scale(width)?;
        Some(Self::new_core(world, bottom, scale))
    }

    /// Returns the scale and the resulting hitbox width, or `None` outside the
    /// scale attribute's bounds.
    fn core_scale(width: f32) -> Option<(f32, f32)> {
        if !width.is_finite() {
            return None;
        }
        let base_width = EntityType::SLIME.dimension[0];
        let scale = width / base_width;
        let min = Attributes::SCALE.min_value as f32;
        let max = Attributes::SCALE.max_value as f32;
        (min..=max)
            .contains(&scale)
            .then_some((scale, base_width * scale))
    }

    fn new_core(world: Arc<World>, bottom: Vector3<f64>, scale: f32) -> Arc<Self> {
        let entity = Entity::new(world, bottom, &EntityType::SLIME);
        let slime = Arc::new(Self::construct(entity, true));
        slime.set_size(CORE_LOGICAL_SIZE, true);
        slime
            .entity
            .living_entity
            .set_attribute_base(&Attributes::SCALE, f64::from(scale));
        slime.entity.living_entity.entity.scale.store(scale);
        slime.entity.living_entity.entity.refresh_dimensions();
        slime.entity.set_no_ai(true);
        slime.entity.set_persistence_required();
        slime.entity.living_entity.entity.set_invisible(true);
        slime.entity.living_entity.entity.set_silent(true);
        slime
    }

    /// Adds this core slime to its stored world as a live, unsaved hitbox.
    ///
    /// `spawn_entity_non_save` skips only the immediate chunk write; the save path also
    /// skips core slimes, which is what keeps them out of chunk data. This runs the data
    /// tracker setup that `spawn_entity_non_save` omits. The core is marked
    /// persistence-required, and the world tick exempts it from a Peaceful sweep. Java
    /// scale sync happens when the entity tracker pairs a client, so the spawn does not
    /// need to broadcast it.
    pub fn spawn_core(self: &Arc<Self>) {
        let world = self.entity.living_entity.entity.world.load_full();
        let entity: Arc<dyn EntityBase> = self.clone();
        entity.init_data_tracker();
        world.spawn_entity_non_save(entity);
    }

    /// Whether this is a disposable core hitbox rather than an ordinary slime.
    #[must_use]
    pub const fn is_core(&self) -> bool {
        self.core
    }

    pub fn set_size(&self, size: i32, update_health: bool) {
        let actual_size = cube_mob::set_cube_mob_size(self, size, update_health);
        self.entity
            .living_entity
            .set_attribute_base(&Attributes::ATTACK_DAMAGE, f64::from(actual_size));
    }

    pub fn check_slime_spawn_rules(
        entity_type: &'static EntityType,
        world: &dyn SpawnRuleLevel,
        pos: &BlockPos,
        reason: EntitySpawnReason,
    ) -> bool {
        if world.world().level_info.load().difficulty == Difficulty::Peaceful {
            return false;
        }
        if reason.is_spawner() {
            return MobEntity::check_mob_spawn_rules(entity_type, world, pos, reason);
        }

        let mut rng = rand::rng();
        if world
            .get_biome(pos)
            .has_tag(&WorldgenBiome::MINECRAFT_ALLOWS_SURFACE_SLIME_SPAWNS)
            && pos.0.y > 50
            && pos.0.y < 70
        {
            let surface_slime_spawn_chance = world.world().surface_slime_spawn_chance(pos);
            if rng.random::<f32>() < surface_slime_spawn_chance
                && world.get_max_local_raw_brightness(pos) <= rng.random_range(0..8)
            {
                return MobEntity::check_mob_spawn_rules(entity_type, world, pos, reason);
            }
        }

        let chunk_pos = pos.chunk_position();
        let world_seed = world.world().level.seed.0;
        let slime_seed = pumpkin_util::random::seed_slime_chunk(
            chunk_pos.x,
            chunk_pos.y,
            world_seed,
            987_234_911,
        );
        let mut slime_rand = pumpkin_util::random::legacy_rand::LegacyRand::from_seed(slime_seed);

        if rng.random_range(0..10) == 0 && slime_rand.next_bounded_i32(10) == 0 && pos.0.y < 40 {
            return MobEntity::check_mob_spawn_rules(entity_type, world, pos, reason);
        }

        false
    }
}

impl CubeMob for SlimeEntity {
    fn cube_data(&self) -> &CubeMobData {
        &self.cube
    }

    fn get_jump_sound(&self) -> Sound {
        if self.is_tiny() {
            Sound::EntitySlimeJumpSmall
        } else {
            Sound::EntitySlimeJump
        }
    }

    fn get_squish_sound(&self) -> Sound {
        if self.is_tiny() {
            Sound::EntitySlimeSquishSmall
        } else {
            Sound::EntitySlimeSquish
        }
    }

    fn set_size(&self, size: i32, update_health: bool) {
        self.set_size(size, update_health);
    }
}

impl CustomSound for SlimeEntity {
    fn death_sound(&self) -> Option<Sound> {
        Some(if self.is_tiny() {
            Sound::EntitySlimeDeathSmall
        } else {
            Sound::EntitySlimeDeath
        })
    }
    fn hurt_sound(&self) -> Option<Sound> {
        Some(if self.is_tiny() {
            Sound::EntitySlimeHurtSmall
        } else {
            Sound::EntitySlimeHurt
        })
    }
    fn sound_volume(&self) -> f32 {
        self.get_sound_volume()
    }
}

impl Mob for SlimeEntity {
    fn is_monster_class(&self) -> bool {
        false
    }

    fn xp_reward(&self) -> u32 {
        if self.core {
            0
        } else {
            u32::try_from(self.get_size()).unwrap_or(0)
        }
    }

    fn should_drop_loot(&self) -> bool {
        // Slimes are not monster-class, so the default gate is the living-entity one.
        !self.core && self.entity.living_entity.should_drop_loot()
    }

    fn as_custom_sound(&self) -> Option<&dyn crate::entity::custom_sound::CustomSound> {
        Some(self)
    }

    fn as_cube_mob(&self) -> Option<&dyn CubeMob> {
        Some(self)
    }

    fn get_max_look_pitch_change(&self) -> f32 {
        0.0
    }

    fn get_mob_entity(&self) -> &MobEntity {
        &self.entity
    }

    fn mob_passenger_attachment_point(
        &self,
        _passenger: &dyn EntityBase,
        _index: usize,
    ) -> Option<Vector3<f64>> {
        let living = &self.entity.living_entity;
        let scale = living.get_attribute_value(&Attributes::SCALE);
        Some(Vector3::new(
            0.0,
            f64::from(living.entity.height())
                - PASSENGER_SINK_PER_SIZE * f64::from(self.get_size()) * scale,
            0.0,
        ))
    }

    fn mob_metadata(&self) -> Option<crate::entity::mob::MobMetadata> {
        let metadata = crate::entity::mob::MobMetadata::new().slime_size(self.get_size());
        Some(if self.core {
            metadata.no_ai(true)
        } else {
            metadata
        })
    }

    fn mob_hurt_server(
        &self,
        _amount: f32,
        damage_type: DamageType,
        _position: Option<Vector3<f64>>,
        _source: Option<&dyn EntityBase>,
        _cause: Option<&dyn EntityBase>,
    ) -> Option<bool> {
        // The hitbox overlaps the solid core blocks, so suffocation would destroy it
        // immediately. Refuse every non-attack type; accepted hits still run through
        // LivingEntity::damage_with_context and its plugin events.
        (self.core && !accepts_core_damage(damage_type)).then_some(false)
    }

    fn finalize_spawn(
        &self,
        world: &Arc<World>,
        _reason: EntitySpawnReason,
        group_data: Option<SpawnGroupData>,
    ) -> Option<SpawnGroupData> {
        cube_mob::finalize_hostile_cube_spawn(self, world, group_data)
    }

    fn mob_receives_player_touch(&self) -> bool {
        !self.core
    }

    fn mob_player_collision(&self, player: &Arc<crate::entity::player::Player>) {
        if !self.core {
            cube_mob::player_touch(self, player.as_ref());
        }
    }

    fn mob_push(&self, entity: &dyn EntityBase) {
        if !self.core {
            cube_mob::push(self, entity);
        }
    }

    fn mob_is_pushable(&self) -> bool {
        !self.core
            && self
                .get_mob_entity()
                .living_entity
                .can_be_pushed(Mob::on_climbable(self))
    }

    fn pushes_entities(&self) -> bool {
        !self.core
    }

    fn post_tick(&self) {
        // Core hitboxes are embedded in their structure and never move, so skip the
        // squish/jump sound tick that would otherwise bypass the silent flag.
        if !self.core {
            cube_mob::tick_cube_mob(self);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use pumpkin_nbt::compound::NbtCompound;

    use super::*;
    use crate::entity::ai::test_support::world;
    use crate::plugin::{
        BoxFuture, EventRwHandler,
        api::events::{EventPriority, entity::entity_dismount::EntityDismountEvent},
    };
    use crate::server::Server;

    struct CancelDismount(AtomicUsize);

    impl EventRwHandler<EntityDismountEvent> for CancelDismount {
        fn handle<'a>(
            &'a self,
            _server: &'a Arc<Server>,
            event: &'a mut EntityDismountEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                self.0.fetch_add(1, Ordering::Relaxed);
                event.cancelled = true;
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn split_attempts_dismount_once() -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = crate::entity::ai::test_support::server(&folder).await?;
        let world = server.get_world_from_dimension(&pumpkin_data::dimension::Dimension::OVERWORLD);
        let listener = Arc::new(CancelDismount(AtomicUsize::new(0)));
        server
            .plugin_manager
            .register_blocking::<EntityDismountEvent, _>(
                listener.clone(),
                EventPriority::Normal,
                None,
            );
        let pos = Vector3::new(0.0, 64.0, 0.0);
        let slime = SlimeEntity::new(Entity::new(world.clone(), pos, &EntityType::SLIME));
        let rider = SlimeEntity::new(Entity::new(world.clone(), pos, &EntityType::SLIME));
        slime.set_size(4, true);
        world.add_entity_silent(slime.clone());
        slime
            .get_entity()
            .add_passenger_silently(slime.clone(), rider);
        slime.entity.living_entity.set_health(0.0);
        world.remove_entity(slime.as_ref());
        let children = world
            .entities
            .load()
            .iter()
            .filter(|child| child.get_entity().entity_type == &EntityType::SLIME)
            .count();
        server.shutdown().await;
        assert!((2..=4).contains(&children));
        assert_eq!(listener.0.load(Ordering::Relaxed), 1);
        Ok(())
    }

    #[tokio::test]
    async fn zero_speed_requests_are_consumed_as_movement_operations()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let slime = SlimeEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.0, 64.0, 0.0),
            &EntityType::SLIME,
        ));
        let living = &slime.entity.living_entity;
        living.entity.on_ground.store(true, Ordering::Relaxed);
        slime.cube.jump_delay.store(10, Ordering::Relaxed);
        slime.entity.set_speed(0.5);
        let (speed, delay, pending) = {
            let mut control = slime
                .entity
                .move_control
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            control.set_wanted_position(0.0, 64.0, 8.0, 0.0);
            control.tick(&*slime);
            (
                living.get_speed(),
                slime.cube.jump_delay.load(Ordering::Relaxed),
                control.has_wanted(),
            )
        };
        slime.entity.set_speed(0.5);
        let waiting_speed = {
            let mut control = slime
                .entity
                .move_control
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            control.tick(&*slime);
            living.get_speed()
        };
        world.level.shutdown().await;
        assert_eq!((speed, delay, pending), (0.0, 9, false));
        assert_eq!(waiting_speed, 0.5);
        assert_eq!(living.movement_input.load().z, 0.0);
        Ok(())
    }

    #[tokio::test]
    async fn size_is_loaded_before_the_health() -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let slime = SlimeEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.0, 64.0, 0.0),
            &EntityType::SLIME,
        ));
        let mut nbt = NbtCompound::new();
        nbt.put_byte("Size", 3);
        let health = &slime.entity.living_entity.health;
        slime.read_nbt_non_mut(&nbt);
        let default_health = health.load();
        nbt.put_float("Health", 10.0);
        slime.read_nbt_non_mut(&nbt);
        world.level.shutdown().await;
        assert_eq!(slime.get_size(), 4);
        assert_eq!((default_health, health.load()), (16.0, 10.0));
        Ok(())
    }
}
