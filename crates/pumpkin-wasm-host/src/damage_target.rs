//! Runtime registration of living non-player damage targets for one plugin.
//!
//! A registration hands the target's hits to the plugin's optional
//! `damage-admission` export. While the native lease lives, a callback that
//! returns false, fails, or traps refuses that hit. Dropping the guest handle
//! deletes the resource and drops the native lease, and tearing down the plugin
//! store drops it too, for example after a trap leaves the store unusable; once
//! the lease is gone, later hits follow the normal vanilla damage path again. The
//! admission itself only keeps weak references and refuses the hit when the
//! plugin or server has gone away, or when the plugin did not export the
//! callback.

use std::sync::{Arc, Weak};

use crate::{plugin::WasmPlugin, state::PluginHostState};
use pumpkin_core::server::Server;
use pumpkin_core::world::{TargetDamageAdmission, TargetDamageLease, TargetDamageRequest};
use pumpkin_data::damage::DamageType as NativeDamageType;
use pumpkin_data::entity::EntityType;
use wasmtime::component::Resource;

use crate::{
    Plugin, damage_admission,
    pumpkin::plugin::{
        damage_target::{Host, TargetRegistration as WitTargetRegistration},
        damage_types::DamageType as WitDamageType,
        uuid::Uuid as WitUuid,
        world::Entity,
    },
    uuid::UuidExt,
};

/// Native damage types this bridge carries, paired with the WIT variant the
/// guest receives. A type absent here is refused rather than guessed.
const DAMAGE_TYPES: &[(u8, WitDamageType)] = &[
    (NativeDamageType::ARROW.id, WitDamageType::Arrow),
    (
        NativeDamageType::BAD_RESPAWN_POINT.id,
        WitDamageType::BadRespawnPoint,
    ),
    (NativeDamageType::CACTUS.id, WitDamageType::Cactus),
    (NativeDamageType::CAMPFIRE.id, WitDamageType::Campfire),
    (NativeDamageType::CRAMMING.id, WitDamageType::Cramming),
    (
        NativeDamageType::DRAGON_BREATH.id,
        WitDamageType::DragonBreath,
    ),
    (NativeDamageType::DROWN.id, WitDamageType::Drown),
    (NativeDamageType::DRY_OUT.id, WitDamageType::DryOut),
    (NativeDamageType::ENDER_PEARL.id, WitDamageType::EnderPearl),
    (NativeDamageType::EXPLOSION.id, WitDamageType::Explosion),
    (NativeDamageType::FALL.id, WitDamageType::Fall),
    (
        NativeDamageType::FALLING_ANVIL.id,
        WitDamageType::FallingAnvil,
    ),
    (
        NativeDamageType::FALLING_BLOCK.id,
        WitDamageType::FallingBlock,
    ),
    (
        NativeDamageType::FALLING_STALACTITE.id,
        WitDamageType::FallingStalactite,
    ),
    (NativeDamageType::FIREBALL.id, WitDamageType::Fireball),
    (NativeDamageType::FIREWORKS.id, WitDamageType::Fireworks),
    (
        NativeDamageType::FLY_INTO_WALL.id,
        WitDamageType::FlyIntoWall,
    ),
    (NativeDamageType::FREEZE.id, WitDamageType::Freeze),
    (NativeDamageType::GENERIC.id, WitDamageType::Generic),
    (
        NativeDamageType::GENERIC_KILL.id,
        WitDamageType::GenericKill,
    ),
    (NativeDamageType::HOT_FLOOR.id, WitDamageType::HotFloor),
    (NativeDamageType::IN_FIRE.id, WitDamageType::InFire),
    (NativeDamageType::IN_WALL.id, WitDamageType::InWall),
    (
        NativeDamageType::INDIRECT_MAGIC.id,
        WitDamageType::IndirectMagic,
    ),
    (NativeDamageType::LAVA.id, WitDamageType::Lava),
    (
        NativeDamageType::LIGHTNING_BOLT.id,
        WitDamageType::LightningBolt,
    ),
    (NativeDamageType::MACE_SMASH.id, WitDamageType::MaceSmash),
    (NativeDamageType::MAGIC.id, WitDamageType::Magic),
    (NativeDamageType::MOB_ATTACK.id, WitDamageType::MobAttack),
    (
        NativeDamageType::MOB_ATTACK_NO_AGGRO.id,
        WitDamageType::MobAttackNoAggro,
    ),
    (
        NativeDamageType::MOB_PROJECTILE.id,
        WitDamageType::MobProjectile,
    ),
    (NativeDamageType::ON_FIRE.id, WitDamageType::OnFire),
    (NativeDamageType::OUT_OF_WORLD.id, WitDamageType::OutOfWorld),
    (
        NativeDamageType::OUTSIDE_BORDER.id,
        WitDamageType::OutsideBorder,
    ),
    (
        NativeDamageType::PLAYER_ATTACK.id,
        WitDamageType::PlayerAttack,
    ),
    (
        NativeDamageType::PLAYER_EXPLOSION.id,
        WitDamageType::PlayerExplosion,
    ),
    (NativeDamageType::SONIC_BOOM.id, WitDamageType::SonicBoom),
    (NativeDamageType::SPEAR.id, WitDamageType::Spear),
    (NativeDamageType::SPIT.id, WitDamageType::Spit),
    (NativeDamageType::STALAGMITE.id, WitDamageType::Stalagmite),
    (NativeDamageType::STARVE.id, WitDamageType::Starve),
    (NativeDamageType::STING.id, WitDamageType::Sting),
    (
        NativeDamageType::SULFUR_CUBE_HOT.id,
        WitDamageType::SulfurCubeHot,
    ),
    (
        NativeDamageType::SWEET_BERRY_BUSH.id,
        WitDamageType::SweetBerryBush,
    ),
    (NativeDamageType::THORNS.id, WitDamageType::Thorns),
    (NativeDamageType::THROWN.id, WitDamageType::Thrown),
    (NativeDamageType::TRIDENT.id, WitDamageType::Trident),
    (
        NativeDamageType::UNATTRIBUTED_FIREBALL.id,
        WitDamageType::UnattributedFireball,
    ),
    (NativeDamageType::WIND_CHARGE.id, WitDamageType::WindCharge),
    (NativeDamageType::WITHER.id, WitDamageType::Wither),
    (
        NativeDamageType::WITHER_SKULL.id,
        WitDamageType::WitherSkull,
    ),
];

fn active_plugin(state: &PluginHostState) -> wasmtime::Result<Arc<WasmPlugin>> {
    state
        .plugin
        .as_ref()
        .and_then(Weak::upgrade)
        .ok_or_else(|| wasmtime::Error::msg("Plugin instance not available"))
}

struct Registration {
    _lease: TargetDamageLease,
}

struct TargetAdmission {
    plugin: Weak<WasmPlugin>,
    server: Weak<Server>,
}

/// Builds the admission adapter for hits on targets this runtime registers.
///
/// A core body and a guest-registered target decide hits through the same optional
/// `damage-admission` export, so both adapters stay weak and identically gated.
pub(crate) fn target_admission(
    plugin: &Arc<WasmPlugin>,
    server: &Arc<Server>,
) -> Arc<dyn TargetDamageAdmission> {
    Arc::new(TargetAdmission {
        plugin: Arc::downgrade(plugin),
        server: Arc::downgrade(server),
    })
}

impl TargetDamageAdmission for TargetAdmission {
    fn admit_damage(&self, request: TargetDamageRequest<'_>) -> bool {
        let Some(plugin) = self.plugin.upgrade() else {
            return false;
        };
        let Some(server) = self.server.upgrade() else {
            return false;
        };
        let Some(damage_type) = checked_damage_type(&request.damage_type) else {
            return false;
        };
        let request = damage_admission::DamageRequest {
            world_name: request.world_name.to_owned(),
            dimension: request.dimension.to_owned(),
            target_id: request.target_id,
            attacker: request.attacker.map(|uuid| WitUuid::to_wit(&uuid)),
            damage: request.amount,
            damage_type,
        };
        let run = async move {
            match damage_admission::call_damage_admission(&plugin, request).await {
                Ok(Some(admitted)) => admitted,
                Ok(None) => false,
                Err(error) => {
                    tracing::warn!(%error, "Wasm damage-admission callback failed");
                    false
                }
            }
        };

        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::block_in_place(|| {
                pumpkin_plugin_runtime::block_on_with_region(&server.runtime, run)
            })
        } else {
            pumpkin_plugin_runtime::block_on_with_region(&server.runtime, run)
        }
    }
}

impl Host for PluginHostState {
    fn register_target(
        &mut self,
        target: Resource<Entity>,
    ) -> wasmtime::Result<Result<Resource<WitTargetRegistration>, String>> {
        let entity = self.get(&target)?.clone();
        let base = entity.get_entity();
        if base.entity_type == &EntityType::PLAYER || entity.get_living_entity().is_none() {
            return Ok(Err("target must be a living non-player entity".to_string()));
        }

        let world = base.world.load_full();
        let target_id = base.entity_id;
        let Some(current) = world.get_entity_by_id(target_id) else {
            return Ok(Err("target is not present in its world".to_string()));
        };
        if !Arc::ptr_eq(&current, &entity) {
            return Ok(Err(
                "target does not match the world's entity for its id".to_string()
            ));
        }

        let Ok(plugin) = active_plugin(self) else {
            return Ok(Err("plugin instance is unavailable".to_string()));
        };
        let host_plugin = plugin.instance::<Plugin>();
        if host_plugin.damage_admission().is_none() {
            return Ok(Err("plugin does not export damage-admission".to_string()));
        }
        let Some(owner) = host_plugin.target_damage_owner() else {
            return Ok(Err("plugin has no damage-target owner".to_string()));
        };
        let Some(server) = world.server.upgrade() else {
            return Ok(Err("target world is not attached to a server".to_string()));
        };

        let admission = target_admission(&plugin, &server);
        let lease = match world.register_damage_target(owner, target_id, admission) {
            Ok(lease) => lease,
            Err(error) => return Ok(Err(error.to_string())),
        };
        let resource = self.resource_table.push(Registration { _lease: lease })?;
        Ok(Ok(Resource::new_own(resource.rep())))
    }
}

impl crate::pumpkin::plugin::damage_target::HostTargetRegistration for PluginHostState {
    fn drop(&mut self, resource: Resource<WitTargetRegistration>) -> wasmtime::Result<()> {
        self.resource_table
            .delete::<Registration>(Resource::new_own(resource.rep()))?;
        Ok(())
    }
}

/// Picks the WIT variant for a native damage type from the named-constant table.
///
/// This never derives a WIT discriminant from the native id, so a changed or
/// unknown native type is refused instead of becoming an unrelated variant.
fn checked_damage_type(damage_type: &NativeDamageType) -> Option<WitDamageType> {
    DAMAGE_TYPES
        .iter()
        .find_map(|(id, wit)| (*id == damage_type.id).then_some(*wit))
}
