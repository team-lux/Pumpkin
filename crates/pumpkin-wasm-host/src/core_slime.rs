//! Runtime-only creation of the ephemeral slime that gives a structure core its hitbox.
//!
//! `prepare` allocates the body, installs the damage registration, and binds the store
//! resource; `publish` adds the body to the world only while its chunk is still loaded
//! and retained, so a guest probe that loses a chunk-unload race is refused with a
//! retryable error instead of orphaning the body. The lifecycle state is shared so a
//! guest drop, a concurrent store teardown, or a lost publish future cannot orphan the
//! body: whatever owner finishes last removes the exact entity before releasing the
//! lease. The lifecycle lock is held only for state transitions; publication holds the
//! chunk's retention guard across the synchronous spawn in the blocking worker, never
//! across the store's await or a guest callback, so reentrant admission callbacks cannot
//! deadlock publication.
//!
//! The v0.2 host supports this only for the opted-in Wasm world with its
//! `damage-admission` export. A canonical native guest is still refused up front.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use crate::state::PluginHostState;
use pumpkin_core::entity::EntityBase;
use pumpkin_core::entity::mob::slime::SlimeEntity;
use pumpkin_core::world::{TargetDamageLease, World};
use pumpkin_data::dimension::Dimension;
use pumpkin_util::math::vector3::Vector3;
use uuid::Uuid;
use wasmtime::component::{Accessor, HasSelf, Resource};

use crate::{
    Plugin, damage_target,
    pumpkin::plugin::{
        common::Position,
        core_slime::{CoreBody as WitCoreBody, Host},
        world::World as WitWorld,
    },
    run_blocking,
};

/// Core structure edge the hitbox fronts; the host owns sizing, not the guest.
const CORE_EDGE: f32 = 7.0;
/// Vanilla's absolute world-coordinate limit, matching the command position guard.
const MAX_ABSOLUTE_COORDINATE: f64 = 30_000_000.0;

/// Outcome of the blocking publication step.
enum SpawnOutcome {
    Published,
    Released,
    Unavailable,
}

enum Phase {
    /// The only strong entity reference lives here: the body is not in the world yet,
    /// so the world cannot own it. This keeps `World` alive only until publication or
    /// drop and forms no cycle because `World` reaches the plugin store only through a
    /// weak server link. Publication replaces it with `Weak`, so a published body does
    /// not keep the world alive.
    Prepared {
        core: Arc<SlimeEntity>,
    },
    Publishing {
        core: Weak<dyn EntityBase>,
    },
    Published {
        core: Weak<dyn EntityBase>,
    },
    Dropped,
}

struct Lifecycle {
    id: i32,
    uuid: Uuid,
    phase: Phase,
    lease: Option<TargetDamageLease>,
    /// Set when the guest drops the handle; a publication in flight removes the body
    /// instead of publishing it.
    released: bool,
}

struct CoreBody {
    lifecycle: Arc<Mutex<Lifecycle>>,
}

fn lock(lifecycle: &Mutex<Lifecycle>) -> MutexGuard<'_, Lifecycle> {
    lifecycle.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Drop for CoreBody {
    fn drop(&mut self) {
        lock(&self.lifecycle).released = true;
    }
}

impl Drop for Lifecycle {
    fn drop(&mut self) {
        let phase = std::mem::replace(&mut self.phase, Phase::Dropped);
        let lease = self.lease.take();
        match phase {
            // A prepared body was never added to the world.
            Phase::Prepared { core } => drop(core),
            Phase::Publishing { core } | Phase::Published { core } => {
                remove_exact(self.id, self.uuid, &core);
            }
            Phase::Dropped => {}
        }
        // Remove the body before the registration is released.
        drop(lease);
    }
}

fn remove_exact(id: i32, uuid: Uuid, core: &Weak<dyn EntityBase>) {
    let Some(ours) = core.upgrade() else {
        return;
    };
    // The body's current world, not its creation world, so a moved body stays exact.
    let world = ours.get_entity().world.load_full();
    let Some(current) = world.get_entity_by_id(id) else {
        return;
    };
    let exact = current.get_entity().entity_uuid == uuid && Arc::ptr_eq(&ours, &current);
    if exact {
        world.remove_entity(current.as_ref());
    }
}

fn exact_alive(id: i32, uuid: Uuid, core: &Weak<dyn EntityBase>) -> bool {
    let Some(ours) = core.upgrade() else {
        return false;
    };
    let world = ours.get_entity().world.load_full();
    let Some(current) = world.get_entity_by_id(id) else {
        return false;
    };
    current.get_entity().entity_uuid == uuid && Arc::ptr_eq(&ours, &current)
}

/// Completes or aborts a publication that held the `Publishing` phase.
///
/// Runs on the blocking worker that spawned the body, and again on the host path when
/// that worker fails, so exactly one caller observes `Publishing` and once released the
/// body is removed before the lease is dropped.
fn finalize_publication(lifecycle: &Arc<Mutex<Lifecycle>>, abort: bool) {
    enum Cleanup {
        Published,
        Remove {
            id: i32,
            uuid: Uuid,
            core: Weak<dyn EntityBase>,
        },
        None,
    }

    let (cleanup, lease) = {
        let mut life = lock(lifecycle);
        let released = life.released || abort;
        match std::mem::replace(&mut life.phase, Phase::Dropped) {
            Phase::Publishing { core } | Phase::Published { core } if released => {
                let cleanup = Cleanup::Remove {
                    id: life.id,
                    uuid: life.uuid,
                    core,
                };
                (cleanup, life.lease.take())
            }
            Phase::Publishing { core } => {
                life.phase = Phase::Published { core };
                (Cleanup::Published, None)
            }
            other => {
                life.phase = other;
                (Cleanup::None, None)
            }
        }
    };

    match cleanup {
        Cleanup::Published | Cleanup::None => {}
        Cleanup::Remove { id, uuid, core } => remove_exact(id, uuid, &core),
    }
    drop(lease);
}

fn validate_extent(world: &World, center: Vector3<f64>, half: f64) -> Result<(), String> {
    if !center.x.is_finite() || !center.y.is_finite() || !center.z.is_finite() {
        return Err("core center must be finite".to_string());
    }
    let min_y = f64::from(world.dimension.min_y);
    let max_y = min_y + f64::from(world.dimension.height);
    if center.y - half < min_y || center.y + half > max_y {
        return Err("core hitbox extent is outside the world build height".to_string());
    }
    for axis in [center.x, center.z] {
        if axis - half < -MAX_ABSOLUTE_COORDINATE || axis + half > MAX_ABSOLUTE_COORDINATE {
            return Err("core hitbox extent is outside the world coordinate limit".to_string());
        }
    }
    Ok(())
}

impl Host for PluginHostState {
    fn prepare(
        &mut self,
        world: Resource<WitWorld>,
        center: Position,
    ) -> wasmtime::Result<Result<Resource<WitCoreBody>, String>> {
        let world = self.get(&world)?.clone();
        let Some(plugin) = self.plugin.as_ref().and_then(Weak::upgrade) else {
            return Ok(Err("plugin instance is unavailable".to_string()));
        };
        let host_plugin = plugin.instance::<Plugin>();
        if host_plugin.damage_admission().is_none() {
            return Ok(Err("plugin does not export damage-admission".to_string()));
        }
        let Some(owner) = host_plugin.target_damage_owner() else {
            return Ok(Err("plugin has no damage-target owner".to_string()));
        };
        if world.dimension != Dimension::OVERWORLD {
            return Ok(Err(
                "core hitboxes are supported only in the Overworld".to_string()
            ));
        }
        let width = SlimeEntity::core_hitbox_width(CORE_EDGE);
        let center = Vector3::new(center.0, center.1, center.2);
        if let Err(error) = validate_extent(&world, center, f64::from(width) / 2.0) {
            return Ok(Err(error));
        }
        let Some(server) = world.server.upgrade() else {
            return Ok(Err("target world is not attached to a server".to_string()));
        };
        let Some(core) = SlimeEntity::new_core_at_center(world.clone(), center, width) else {
            return Ok(Err(
                "core hitbox width is outside the scale attribute's range".to_string(),
            ));
        };
        let id = core.get_entity().entity_id;
        let uuid = core.get_entity().entity_uuid;
        let lease = match world.register_damage_target(
            owner,
            id,
            damage_target::target_admission(&plugin, &server),
        ) {
            Ok(lease) => lease,
            Err(error) => return Ok(Err(error.to_string())),
        };
        let lifecycle = Arc::new(Mutex::new(Lifecycle {
            id,
            uuid,
            phase: Phase::Prepared { core },
            lease: Some(lease),
            released: false,
        }));
        let resource = self.resource_table.push(CoreBody { lifecycle })?;
        Ok(Ok(Resource::new_own(resource.rep())))
    }
}

impl crate::pumpkin::plugin::core_slime::HostCoreBodyWithStore<PluginHostState>
    for HasSelf<PluginHostState>
{
    async fn publish(
        accessor: &Accessor<PluginHostState, Self>,
        resource: Resource<WitCoreBody>,
    ) -> wasmtime::Result<Result<(), String>> {
        let lifecycle = accessor.with(|mut access| -> wasmtime::Result<_> {
            let body = access
                .get()
                .resource_table
                .get(&Resource::<CoreBody>::new_borrow(resource.rep()))?;
            Ok(Arc::clone(&body.lifecycle))
        })?;

        let core = {
            let mut life = lock(&lifecycle);
            match std::mem::replace(&mut life.phase, Phase::Dropped) {
                Phase::Prepared { core } => {
                    let entity: Arc<dyn EntityBase> = core.clone();
                    life.phase = Phase::Publishing {
                        core: Arc::downgrade(&entity),
                    };
                    core
                }
                phase => {
                    let result = match &phase {
                        Phase::Published { .. } => Ok(()),
                        Phase::Publishing { .. } => {
                            Err("core body publication is already in progress".to_string())
                        }
                        Phase::Dropped => Err("core body is no longer available".to_string()),
                        Phase::Prepared { .. } => Err("core body is not prepared".to_string()),
                    };
                    life.phase = phase;
                    return Ok(result);
                }
            }
        };

        // `spawn_core` only touches the world tracker: `init_data_tracker` is a no-op
        // for a size-1 slime and `spawn_entity_non_save` fires no plugin event, so the
        // blocking worker cannot re-enter the guest. Reentrant admission callbacks from
        // the tick still run through the store executor while this future awaits, which
        // is why the spawn runs off the accessor.
        //
        // The chunk guard makes checking and spawning one step. A publication that
        // starts after the guest's loaded probe but after the chunk stopped being
        // retained is refused rather than leaving a live body in an unloading chunk.
        let spawn_core = Arc::clone(&core);
        let finalize = Arc::clone(&lifecycle);
        let spawned = run_blocking(accessor, move || {
            let released = lock(&finalize).released;
            if released {
                finalize_publication(&finalize, true);
                return SpawnOutcome::Released;
            }
            let world = spawn_core.get_entity().world.load_full();
            let chunk_pos = spawn_core.get_entity().chunk_pos.load();
            let published = world
                .level
                .with_loaded_retained_chunk(&chunk_pos, || spawn_core.spawn_core())
                .is_some();
            finalize_publication(&finalize, !published);
            if published {
                SpawnOutcome::Published
            } else {
                SpawnOutcome::Unavailable
            }
        })
        .await;
        drop(core);

        match spawned {
            Ok(SpawnOutcome::Published) => {
                let life = lock(&lifecycle);
                if matches!(&life.phase, Phase::Published { .. }) {
                    Ok(Ok(()))
                } else {
                    Ok(Err("core body was released during publication".to_string()))
                }
            }
            Ok(SpawnOutcome::Released) => {
                Ok(Err("core body was released during publication".to_string()))
            }
            Ok(SpawnOutcome::Unavailable) => Ok(Err(
                "core body chunk is not loaded or is unloading; retry when it is loaded"
                    .to_string(),
            )),
            Err(error) => {
                finalize_publication(&lifecycle, true);
                Ok(Err(error.to_string()))
            }
        }
    }
}

impl crate::pumpkin::plugin::core_slime::HostCoreBody for PluginHostState {
    fn get_id(&mut self, resource: Resource<WitCoreBody>) -> wasmtime::Result<i32> {
        let body = self
            .resource_table
            .get(&Resource::<CoreBody>::new_borrow(resource.rep()))?;
        Ok(lock(&body.lifecycle).id)
    }

    fn is_published(&mut self, resource: Resource<WitCoreBody>) -> wasmtime::Result<bool> {
        let body = self
            .resource_table
            .get(&Resource::<CoreBody>::new_borrow(resource.rep()))?;
        let life = lock(&body.lifecycle);
        Ok(matches!(&life.phase, Phase::Published { .. }))
    }

    fn is_alive(&mut self, resource: Resource<WitCoreBody>) -> wasmtime::Result<bool> {
        let body = self
            .resource_table
            .get(&Resource::<CoreBody>::new_borrow(resource.rep()))?;
        let (id, uuid, core) = {
            let life = lock(&body.lifecycle);
            match &life.phase {
                Phase::Publishing { core } | Phase::Published { core } => {
                    (life.id, life.uuid, core.clone())
                }
                _ => return Ok(false),
            }
        };
        Ok(exact_alive(id, uuid, &core))
    }

    fn drop(&mut self, resource: Resource<WitCoreBody>) -> wasmtime::Result<()> {
        self.resource_table
            .delete::<CoreBody>(Resource::new_own(resource.rep()))?;
        Ok(())
    }
}
