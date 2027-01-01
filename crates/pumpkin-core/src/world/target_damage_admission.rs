//! Runtime-only admissions for plugin-owned living targets.
//!
//! A world owns the registrations and a lease keeps one alive. The owner id lets a host
//! remove every registration of a plugin runtime before releasing it.
//!
//! A lookup clones the callback, so a call can outlive its registration. Unregistration
//! deactivates the registration first, which refuses calls that have not entered the
//! callback yet; a call already inside the callback is not interrupted. A host adapter must
//! therefore hold a runtime handle that stays valid, or upgrade a `Weak` and check a
//! shutdown gate, instead of assuming the registration keeps the guest alive.
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock, Weak};

use pumpkin_data::damage::DamageType;
use rustc_hash::FxHashMap;
use thiserror::Error;
use uuid::Uuid;

use crate::world::World;

/// Registration ids are unique across worlds, so a lease cannot remove another world's
/// registration by id.
static NEXT_REGISTRATION_ID: AtomicU64 = AtomicU64::new(0);

/// Identifies the plugin runtime that owns a target admission.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct TargetDamageOwnerId(u64);

impl TargetDamageOwnerId {
    /// Creates an owner identifier from a runtime-unique value.
    #[must_use]
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    /// Returns the runtime value this owner was created with.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Identifies one target admission registration across all worlds.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct TargetDamageRegistrationId(u64);

/// A hit a registered target's owner decides on.
#[derive(Clone, Copy, Debug)]
pub struct TargetDamageRequest<'a> {
    /// Name of the world containing the target.
    pub world_name: &'a str,
    /// Dimension identifier of the world containing the target.
    pub dimension: &'a str,
    /// Runtime entity id of the target.
    pub target_id: i32,
    /// Resolved attacking player, when the host can attribute the hit to one.
    pub attacker: Option<Uuid>,
    /// Damage after the damage events edited it, as seen at the admission hook.
    pub amount: f32,
    /// Type the host attributes the hit to.
    pub damage_type: DamageType,
}

/// Decides whether a hit aimed at a registered target is admitted.
///
/// Runs synchronously in the damage path, with no registry lock held. Player, entity and
/// block-entity ticks can reach it, so calls may run concurrently. The callback may outlive
/// its registration for one in-flight hit, so it must not assume the registration is still
/// present.
pub trait TargetDamageAdmission: Send + Sync {
    /// Returns whether the hit is admitted.
    ///
    /// A refused hit stops exactly like a cancelled damage event. An admitted hit is
    /// reported to the attacker without the native target effects.
    fn admit_damage(&self, request: TargetDamageRequest<'_>) -> bool;
}

/// A looked-up admission plus the registration's active gate.
///
/// The gate refuses a call that looked up before its registration was removed but has not
/// entered the callback yet. A call that passes the gate may still run while the
/// registration is being removed; it is not interrupted.
pub struct TargetDamageAdmissionHandle {
    admission: Arc<dyn TargetDamageAdmission>,
    active: Arc<AtomicBool>,
}

impl TargetDamageAdmissionHandle {
    /// Runs the callback unless the registration was removed after the lookup.
    #[must_use]
    pub fn admit_damage(&self, request: TargetDamageRequest<'_>) -> bool {
        if !self.active.load(Ordering::Acquire) {
            return false;
        }
        self.admission.admit_damage(request)
    }
}

/// A failure to register a target admission.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum TargetDamageRegistrationError {
    /// Another plugin runtime already owns the target.
    #[error("target {target_id} is registered by another plugin runtime")]
    OwnedByAnotherOwner {
        /// The runtime entity id that is already registered.
        target_id: i32,
    },
}

/// Per-world target admissions.
#[derive(Default)]
pub struct TargetDamageAdmissions {
    inner: RwLock<Inner>,
}

#[derive(Default)]
struct Inner {
    targets: FxHashMap<i32, Registration>,
}

struct Registration {
    id: TargetDamageRegistrationId,
    owner: TargetDamageOwnerId,
    admission: Arc<dyn TargetDamageAdmission>,
    active: Arc<AtomicBool>,
}

fn next_registration_id() -> TargetDamageRegistrationId {
    TargetDamageRegistrationId(NEXT_REGISTRATION_ID.fetch_add(1, Ordering::Relaxed))
}

impl TargetDamageAdmissions {
    pub(crate) fn register(
        &self,
        world: &Arc<World>,
        owner: TargetDamageOwnerId,
        target_id: i32,
        admission: Arc<dyn TargetDamageAdmission>,
    ) -> Result<TargetDamageLease, TargetDamageRegistrationError> {
        let id = next_registration_id();
        let active = Arc::new(AtomicBool::new(true));
        let mut inner = self.lock_write();
        if inner
            .targets
            .get(&target_id)
            .is_some_and(|registration| registration.owner != owner)
        {
            drop(inner);
            // A callback destructor can reenter this registry, so it runs after the lock.
            drop(admission);
            return Err(TargetDamageRegistrationError::OwnedByAnotherOwner { target_id });
        }

        // The same owner replaces its own registration; the older lease keeps a different id
        // and can no longer remove the replacement when it drops.
        let replaced = inner.targets.insert(
            target_id,
            Registration {
                id,
                owner,
                admission,
                active,
            },
        );
        if let Some(registration) = &replaced {
            registration.active.store(false, Ordering::Release);
        }
        drop(inner);
        drop(replaced);
        Ok(TargetDamageLease {
            world: Arc::downgrade(world),
            id,
        })
    }

    pub(crate) fn get(&self, target_id: i32) -> Option<TargetDamageAdmissionHandle> {
        self.lock_read()
            .targets
            .get(&target_id)
            .map(|registration| TargetDamageAdmissionHandle {
                admission: Arc::clone(&registration.admission),
                active: Arc::clone(&registration.active),
            })
    }

    pub(crate) fn unregister(&self, id: TargetDamageRegistrationId) -> bool {
        let mut inner = self.lock_write();
        let Some(target_id) = inner
            .targets
            .iter()
            .find(|(_, registration)| registration.id == id)
            .map(|(target_id, _)| *target_id)
        else {
            return false;
        };
        let removed = inner.targets.remove(&target_id);
        if let Some(registration) = &removed {
            registration.active.store(false, Ordering::Release);
        }
        drop(inner);
        let existed = removed.is_some();
        drop(removed);
        existed
    }

    pub(crate) fn unregister_owned(&self, owner: TargetDamageOwnerId) -> usize {
        let mut inner = self.lock_write();
        let removed: Vec<Registration> = inner
            .targets
            .extract_if(|_, registration| {
                let owned = registration.owner == owner;
                if owned {
                    registration.active.store(false, Ordering::Release);
                }
                owned
            })
            .map(|(_, registration)| registration)
            .collect();
        drop(inner);
        let count = removed.len();
        drop(removed);
        count
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.lock_read().targets.is_empty()
    }

    pub(super) fn target_ids(&self) -> Vec<i32> {
        self.lock_read().targets.keys().copied().collect()
    }

    fn lock_write(&self) -> std::sync::RwLockWriteGuard<'_, Inner> {
        self.inner.write().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_read(&self) -> std::sync::RwLockReadGuard<'_, Inner> {
        self.inner.read().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Keeps a target admission registered until dropped.
///
/// Dropping the lease removes the registration. A lease whose world or registration is
/// already gone is a no-op, so an unload does not have to order the world and the plugin.
#[must_use = "dropping the lease unregisters the target"]
pub struct TargetDamageLease {
    world: Weak<World>,
    id: TargetDamageRegistrationId,
}

impl TargetDamageLease {
    /// Returns the registration this lease keeps alive.
    #[must_use]
    pub const fn id(&self) -> TargetDamageRegistrationId {
        self.id
    }
}

impl Drop for TargetDamageLease {
    fn drop(&mut self) {
        if let Some(world) = self.world.upgrade() {
            let _ = world.unregister_damage_target(self.id);
        }
    }
}
