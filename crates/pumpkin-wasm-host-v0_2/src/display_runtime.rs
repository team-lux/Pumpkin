//! Runtime-only creation of plugin-owned display entities.
//!
//! `prepare` allocates the body and binds the store resource; `publish` adds it to the
//! world only while its chunk is still loaded and retained, so a guest probe that
//! loses a chunk-unload race is refused with a retryable error instead of orphaning
//! the body. The lifecycle state is shared so a guest drop, a concurrent store
//! teardown, or a lost publish future cannot orphan the body: whatever owner finishes
//! last removes the exact entity before releasing the handle. The lifecycle lock is
//! held only for state transitions; publication holds the chunk's retention guard
//! across the synchronous spawn in the blocking worker, never across the store's await
//! or a guest callback, so reentrant callbacks cannot deadlock publication.
//!
//! The body is marked runtime-only: every world save path skips it, and a chunk that
//! stops being retained removes it instead of writing it to chunk data. It cannot be a
//! vehicle or a passenger, so nothing can serialize it through a vehicle or strand a
//! persistent passenger on it. This mirrors the core hitbox lifecycle; no entity spawn
//! or removal event is fired, and the guest observes removal through `is-alive`.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use pumpkin_core::entity::EntityBase;
use pumpkin_data::entity::EntityType;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_wasm_host_common::state::PluginHostState;
use uuid::Uuid;
use wasmtime::component::{Accessor, HasSelf, Resource};

use crate::{
    pumpkin::plugin::{
        common::Position,
        display::{
            DisplayKind, Host, HostRuntimeDisplay, HostRuntimeDisplayWithStore,
            RuntimeDisplay as WitRuntimeDisplay,
        },
        world::{Entity, World as WitWorld},
    },
    run_blocking,
};

/// Vanilla's absolute world-coordinate limit, matching the command position guard.
const MAX_ABSOLUTE_COORDINATE: f64 = 30_000_000.0;

/// Outcome of the blocking publication step.
enum SpawnOutcome {
    Published,
    Released,
    Refused,
    Unavailable,
}

enum Phase {
    /// The only strong entity reference lives here: the body is not in the world yet,
    /// so the world cannot own it. This keeps `World` alive only until publication or
    /// drop and forms no cycle because `World` reaches the plugin store only through a
    /// weak server link. Publication replaces it with `Weak`, so a published body does
    /// not keep the world alive.
    Prepared {
        entity: Arc<dyn EntityBase>,
    },
    Publishing {
        entity: Weak<dyn EntityBase>,
    },
    Published {
        entity: Weak<dyn EntityBase>,
    },
    Dropped,
}

struct Lifecycle {
    id: i32,
    uuid: Uuid,
    phase: Phase,
    /// Set when the guest drops the handle; a publication in flight removes the body
    /// instead of publishing it.
    released: bool,
}

struct RuntimeDisplay {
    lifecycle: Arc<Mutex<Lifecycle>>,
}

fn lock(lifecycle: &Mutex<Lifecycle>) -> MutexGuard<'_, Lifecycle> {
    lifecycle.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Drop for RuntimeDisplay {
    fn drop(&mut self) {
        lock(&self.lifecycle).released = true;
    }
}

impl Drop for Lifecycle {
    fn drop(&mut self) {
        let phase = std::mem::replace(&mut self.phase, Phase::Dropped);
        match phase {
            // A prepared body was never added to the world.
            Phase::Prepared { entity } => drop(entity),
            Phase::Publishing { entity } | Phase::Published { entity } => {
                remove_exact(self.id, self.uuid, &entity);
            }
            Phase::Dropped => {}
        }
    }
}

fn remove_exact(id: i32, uuid: Uuid, entity: &Weak<dyn EntityBase>) {
    let Some(ours) = entity.upgrade() else {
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

fn exact_alive(id: i32, uuid: Uuid, entity: &Weak<dyn EntityBase>) -> bool {
    let Some(ours) = entity.upgrade() else {
        return false;
    };
    let world = ours.get_entity().world.load_full();
    let Some(current) = world.get_entity_by_id(id) else {
        return false;
    };
    current.get_entity().entity_uuid == uuid && Arc::ptr_eq(&ours, &current)
}

/// Returns the live handle for the body, including one that is still prepared.
fn entity_handle(lifecycle: &Arc<Mutex<Lifecycle>>) -> Option<Arc<dyn EntityBase>> {
    let life = lock(lifecycle);
    let entity = match &life.phase {
        Phase::Prepared { entity } => Some(Arc::clone(entity)),
        Phase::Publishing { entity } | Phase::Published { entity } => entity.upgrade(),
        Phase::Dropped => None,
    };
    entity.filter(|entity| !entity.get_entity().is_removed())
}

/// Completes or aborts a publication that held the `Publishing` phase.
///
/// Runs on the blocking worker that spawned the body, and again on the host path when
/// that worker fails, so exactly one caller observes `Publishing` and once released the
/// body is removed.
fn finalize_publication(lifecycle: &Arc<Mutex<Lifecycle>>, abort: bool) {
    enum Cleanup {
        Published,
        Remove {
            id: i32,
            uuid: Uuid,
            entity: Weak<dyn EntityBase>,
        },
        None,
    }

    let cleanup = {
        let mut life = lock(lifecycle);
        let released = life.released || abort;
        match std::mem::replace(&mut life.phase, Phase::Dropped) {
            Phase::Publishing { entity } | Phase::Published { entity } if released => {
                Cleanup::Remove {
                    id: life.id,
                    uuid: life.uuid,
                    entity,
                }
            }
            Phase::Publishing { entity } => {
                life.phase = Phase::Published { entity };
                Cleanup::Published
            }
            other => {
                life.phase = other;
                Cleanup::None
            }
        }
    };

    if let Cleanup::Remove { id, uuid, entity } = cleanup {
        remove_exact(id, uuid, &entity);
    }
}

fn validate_position(pos: Vector3<f64>) -> Result<(), String> {
    if !pos.x.is_finite() || !pos.y.is_finite() || !pos.z.is_finite() {
        return Err("display position must be finite".to_string());
    }
    for axis in [pos.x, pos.y, pos.z] {
        if !(-MAX_ABSOLUTE_COORDINATE..=MAX_ABSOLUTE_COORDINATE).contains(&axis) {
            return Err("display position is outside the world coordinate limit".to_string());
        }
    }
    Ok(())
}

impl Host for PluginHostState {
    fn prepare(
        &mut self,
        world: Resource<WitWorld>,
        kind: DisplayKind,
        pos: Position,
    ) -> wasmtime::Result<Result<Resource<WitRuntimeDisplay>, String>> {
        let world = self.get(&world)?.clone();
        let pos = Vector3::new(pos.0, pos.1, pos.2);
        if let Err(error) = validate_position(pos) {
            return Ok(Err(error));
        }
        let entity_type: &'static EntityType = match kind {
            DisplayKind::Text => &EntityType::TEXT_DISPLAY,
            DisplayKind::Block => &EntityType::BLOCK_DISPLAY,
            DisplayKind::Item => &EntityType::ITEM_DISPLAY,
        };
        let entity = pumpkin_core::entity::r#type::from_type(
            entity_type,
            pos,
            &world,
            Uuid::new_v4(),
        );
        entity.get_entity().mark_runtime_only();
        let id = entity.get_entity().entity_id;
        let uuid = entity.get_entity().entity_uuid;
        let lifecycle = Arc::new(Mutex::new(Lifecycle {
            id,
            uuid,
            phase: Phase::Prepared { entity },
            released: false,
        }));
        let resource = self.resource_table.push(RuntimeDisplay { lifecycle })?;
        Ok(Ok(Resource::new_own(resource.rep())))
    }
}

impl HostRuntimeDisplayWithStore<PluginHostState> for HasSelf<PluginHostState> {
    async fn publish(
        accessor: &Accessor<PluginHostState, Self>,
        resource: Resource<WitRuntimeDisplay>,
    ) -> wasmtime::Result<Result<(), String>> {
        let lifecycle = accessor.with(|mut access| -> wasmtime::Result<_> {
            let body = access
                .get()
                .resource_table
                .get(&Resource::<RuntimeDisplay>::new_borrow(resource.rep()))?;
            Ok(Arc::clone(&body.lifecycle))
        })?;

        let entity = {
            let mut life = lock(&lifecycle);
            match std::mem::replace(&mut life.phase, Phase::Dropped) {
                Phase::Prepared { entity } => {
                    let weak = Arc::downgrade(&entity);
                    life.phase = Phase::Publishing { entity: weak };
                    entity
                }
                phase => {
                    let result = match &phase {
                        Phase::Published { .. } => Ok(()),
                        Phase::Publishing { .. } => {
                            Err("display body publication is already in progress".to_string())
                        }
                        Phase::Dropped => {
                            Err("display body is no longer available".to_string())
                        }
                        Phase::Prepared { .. } => Err("display body is not prepared".to_string()),
                    };
                    life.phase = phase;
                    return Ok(result);
                }
            }
        };

        // `init_data_tracker` only writes synced data and `add_entity_silent` fires no
        // plugin event; it also re-checks removal after insertion, so a concurrent guest
        // removal cannot leave a registered body. Reentrant callbacks from the tick
        // still run through the store executor while this future awaits, which is why
        // the spawn runs off the accessor.
        //
        // The chunk guard makes checking and spawning one step. A publication that
        // starts after the guest's loaded probe but after the chunk stopped being
        // retained is refused rather than leaving a live body in an unloading chunk.
        let spawn_entity = Arc::clone(&entity);
        let finalize = Arc::clone(&lifecycle);
        let spawned = run_blocking(accessor, move || {
            let released = lock(&finalize).released;
            if released {
                finalize_publication(&finalize, true);
                return SpawnOutcome::Released;
            }
            // A handle obtained through `get-entity` can remove the prepared entity.
            if spawn_entity.get_entity().is_removed() {
                finalize_publication(&finalize, true);
                return SpawnOutcome::Released;
            }
            let world = spawn_entity.get_entity().world.load_full();
            let chunk_pos = spawn_entity.get_entity().chunk_pos.load();
            let added = world
                .level
                .with_loaded_retained_chunk(&chunk_pos, || {
                    spawn_entity.init_data_tracker();
                    world.add_entity_silent(Arc::clone(&spawn_entity))
                });
            match added {
                Some(true) => {
                    finalize_publication(&finalize, false);
                    SpawnOutcome::Published
                }
                Some(false) => {
                    finalize_publication(&finalize, true);
                    SpawnOutcome::Refused
                }
                None => {
                    finalize_publication(&finalize, true);
                    SpawnOutcome::Unavailable
                }
            }
        })
        .await;
        drop(entity);

        Ok(finish_publication(&lifecycle, spawned))
    }
}

fn finish_publication(
    lifecycle: &Arc<Mutex<Lifecycle>>,
    spawned: wasmtime::Result<SpawnOutcome>,
) -> Result<(), String> {
    match spawned {
        Ok(SpawnOutcome::Published) => {
            let life = lock(lifecycle);
            if matches!(&life.phase, Phase::Published { .. }) {
                Ok(())
            } else {
                Err("display body was released during publication".to_string())
            }
        }
        Ok(SpawnOutcome::Released) => {
            Err("display body was released during publication".to_string())
        }
        Ok(SpawnOutcome::Refused) => {
            Err("display body could not be registered; prepare a replacement".to_string())
        }
        Ok(SpawnOutcome::Unavailable) => Err(
            "display body chunk is not loaded or is unloading; retry when it is loaded".to_string(),
        ),
        Err(error) => {
            finalize_publication(lifecycle, true);
            Err(error.to_string())
        }
    }
}

impl HostRuntimeDisplay for PluginHostState {
    fn get_id(&mut self, resource: Resource<WitRuntimeDisplay>) -> wasmtime::Result<i32> {
        let body = self
            .resource_table
            .get(&Resource::<RuntimeDisplay>::new_borrow(resource.rep()))?;
        Ok(lock(&body.lifecycle).id)
    }

    fn get_entity(
        &mut self,
        resource: Resource<WitRuntimeDisplay>,
    ) -> wasmtime::Result<Option<Resource<Entity>>> {
        let lifecycle = {
            let body = self
                .resource_table
                .get(&Resource::<RuntimeDisplay>::new_borrow(resource.rep()))?;
            Arc::clone(&body.lifecycle)
        };
        let Some(entity) = entity_handle(&lifecycle) else {
            return Ok(None);
        };
        Ok(Some(self.add(entity)?))
    }

    fn is_published(&mut self, resource: Resource<WitRuntimeDisplay>) -> wasmtime::Result<bool> {
        let body = self
            .resource_table
            .get(&Resource::<RuntimeDisplay>::new_borrow(resource.rep()))?;
        let life = lock(&body.lifecycle);
        Ok(matches!(&life.phase, Phase::Published { .. }))
    }

    fn is_alive(&mut self, resource: Resource<WitRuntimeDisplay>) -> wasmtime::Result<bool> {
        let body = self
            .resource_table
            .get(&Resource::<RuntimeDisplay>::new_borrow(resource.rep()))?;
        let (id, uuid, entity) = {
            let life = lock(&body.lifecycle);
            match &life.phase {
                Phase::Publishing { entity } | Phase::Published { entity } => {
                    (life.id, life.uuid, entity.clone())
                }
                _ => return Ok(false),
            }
        };
        Ok(exact_alive(id, uuid, &entity))
    }

    fn drop(&mut self, resource: Resource<WitRuntimeDisplay>) -> wasmtime::Result<()> {
        self.resource_table
            .delete::<RuntimeDisplay>(Resource::new_own(resource.rep()))?;
        Ok(())
    }
}
