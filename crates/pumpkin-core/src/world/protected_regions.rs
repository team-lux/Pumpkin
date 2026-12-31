//! Per-world protected block volumes.
//!
//! Regions tagged by the trusted `lux-core` plugin may be passed by direct player
//! breaks and placements when the host verifies the exact bypass attachments.
//! Environmental, secondary, and non-player paths use the untagged authorization
//! and never bypass.

use std::sync::{PoisonError, RwLock};

use pumpkin_util::math::position::BlockPos;
use rustc_hash::FxHashMap;
use thiserror::Error;

/// Permission attachment required for a player to bypass `lux-core` regions.
pub(super) const CORE_BYPASS_ACTIVE_PERMISSION: &str = "lux-core:bypass.active";
/// Rank attachments that allow bypassing `lux-core` regions.
pub(super) const CORE_BYPASS_RANK_MANAGER_PERMISSION: &str = "lux-ranks:rank.manager";
pub(super) const CORE_BYPASS_RANK_ADMIN_PERMISSION: &str = "lux-ranks:rank.admin";

/// Trusted plugin tag attached to a protected region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtectedRegionTag {
    /// A region that direct player bypass never applies to.
    Untagged,
    /// A region registered by the trusted `lux-core` plugin.
    LuxCore,
}

impl ProtectedRegionTag {
    #[must_use]
    const fn allows_core_bypass(self) -> bool {
        matches!(self, Self::LuxCore)
    }
}

/// An inclusive block volume registered as protected in one world.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProtectedRegion {
    min: BlockPos,
    max: BlockPos,
    tag: ProtectedRegionTag,
}

impl ProtectedRegion {
    /// Creates an untagged region from two inclusive corners, in any order.
    #[must_use]
    pub fn new(first: BlockPos, second: BlockPos) -> Self {
        Self::new_tagged(first, second, ProtectedRegionTag::Untagged)
    }

    /// Creates a region tagged with the trusted plugin that registered it.
    #[must_use]
    pub fn new_tagged(first: BlockPos, second: BlockPos, tag: ProtectedRegionTag) -> Self {
        Self {
            min: BlockPos::min(first, second),
            max: BlockPos::max(first, second),
            tag,
        }
    }

    /// Returns whether direct player breaks and placements may bypass this region
    /// when the host's exact bypass attachments are present.
    #[must_use]
    const fn allows_core_bypass(&self) -> bool {
        self.tag.allows_core_bypass()
    }

    /// Returns whether `position` is inside this region.
    #[must_use]
    pub const fn contains(&self, position: &BlockPos) -> bool {
        position.0.x >= self.min.0.x
            && position.0.x <= self.max.0.x
            && position.0.y >= self.min.0.y
            && position.0.y <= self.max.0.y
            && position.0.z >= self.min.0.z
            && position.0.z <= self.max.0.z
    }
}

/// Identifies a registration in one world.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct ProtectedRegionId(u64);

/// A failure to register a protected region.
#[derive(Debug, Error)]
pub enum ProtectedRegionRegistrationError {
    /// A break of a block inside the region is still running. Registration can be
    /// retried after that break finishes.
    #[error("a block change is in progress inside the region")]
    BreakInProgress,
}

/// Per-world protected block volumes.
///
/// Registration and the break check are serialized by `inner`. Every allowed
/// break keeps a reservation from that check until its side effects finish, so a
/// registration that overlaps an in-flight break fails instead of racing it.
#[derive(Default)]
pub(super) struct ProtectedRegions {
    inner: RwLock<Inner>,
}

#[derive(Default)]
struct Inner {
    next_id: u64,
    regions: Vec<(ProtectedRegionId, ProtectedRegion)>,
    /// Block positions of breaks that passed the check and have not finished all
    /// writes and callbacks yet.
    in_flight_breaks: FxHashMap<BlockPos, usize>,
}

impl ProtectedRegions {
    /// Registers `region` and returns its identifier.
    ///
    /// Fails while a break inside the region is in flight, because that break may
    /// still write into the region. The caller can retry after the break completes.
    pub(super) fn register(
        &self,
        region: ProtectedRegion,
    ) -> Result<ProtectedRegionId, ProtectedRegionRegistrationError> {
        let mut inner = self.lock_write();
        if inner
            .in_flight_breaks
            .keys()
            .any(|position| region.contains(position))
        {
            return Err(ProtectedRegionRegistrationError::BreakInProgress);
        }

        let id = ProtectedRegionId(inner.next_id);
        inner.next_id += 1;
        inner.regions.push((id, region));
        Ok(id)
    }

    /// Removes a registration. Returns whether it existed.
    #[must_use]
    pub(super) fn unregister(&self, id: ProtectedRegionId) -> bool {
        let mut inner = self.lock_write();
        let Some(index) = inner
            .regions
            .iter()
            .position(|(region_id, _)| *region_id == id)
        else {
            return false;
        };
        inner.regions.swap_remove(index);
        true
    }

    /// Returns whether `position` is inside a registered region.
    #[must_use]
    pub(super) fn is_protected(&self, position: &BlockPos) -> bool {
        self.lock_read()
            .regions
            .iter()
            .any(|(_, region)| region.contains(position))
    }

    /// Checks protection for a break and returns a permit for the caller to hold
    /// until every break side effect has run. Returns `None` when the break must be
    /// denied.
    ///
    /// Every allowed break reserves its position in the same write critical section
    /// as the protection check, so registration cannot complete for that position
    /// until the permit drops. No lock is held while the caller fires plugin
    /// callbacks or writes blocks, so a callback can reenter registration:
    /// registration does not wait for in-flight breaks, it fails if one intersects
    /// instead.
    pub(super) fn authorize_break(&self, position: &BlockPos) -> Option<BreakPermit<'_>> {
        self.authorize_break_with_bypass(position, false)
    }

    pub(super) fn authorize_core_edit(&self, position: &BlockPos) -> Option<BreakPermit<'_>> {
        self.authorize_break_with_bypass(position, true)
    }

    fn authorize_break_with_bypass(
        &self,
        position: &BlockPos,
        allow_core_bypass: bool,
    ) -> Option<BreakPermit<'_>> {
        let mut inner = self.lock_write();
        if inner.regions.iter().any(|(_, region)| {
            region.contains(position) && !(allow_core_bypass && region.allows_core_bypass())
        }) {
            return None;
        }

        *inner.in_flight_breaks.entry(*position).or_insert(0) += 1;
        Some(BreakPermit::reserved(self, *position))
    }

    fn lock_write(&self) -> std::sync::RwLockWriteGuard<'_, Inner> {
        self.inner.write().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_read(&self) -> std::sync::RwLockReadGuard<'_, Inner> {
        self.inner.read().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Keeps a break reserved until its side effects have finished.
pub struct BreakPermit<'a> {
    regions: &'a ProtectedRegions,
    position: BlockPos,
}

impl<'a> BreakPermit<'a> {
    #[must_use]
    const fn reserved(regions: &'a ProtectedRegions, position: BlockPos) -> Self {
        Self { regions, position }
    }
}

impl Drop for BreakPermit<'_> {
    fn drop(&mut self) {
        let mut inner = self.regions.lock_write();
        let last = inner
            .in_flight_breaks
            .get_mut(&self.position)
            .is_some_and(|count| {
                *count -= 1;
                *count == 0
            });
        if last {
            inner.in_flight_breaks.remove(&self.position);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;

    use pumpkin_util::math::position::BlockPos;

    use super::{ProtectedRegion, ProtectedRegionRegistrationError, ProtectedRegions};

    fn pos(x: i32, y: i32, z: i32) -> BlockPos {
        BlockPos::new(x, y, z)
    }

    fn region(min: BlockPos, max: BlockPos) -> ProtectedRegion {
        ProtectedRegion::new(min, max)
    }

    #[test]
    fn registration_rejects_break_reserved_before_first_region() {
        let protected = ProtectedRegions::default();
        let position = pos(2, 3, 4);
        let permit = protected.authorize_break(&position).unwrap();

        assert!(matches!(
            protected.register(region(position, position)),
            Err(ProtectedRegionRegistrationError::BreakInProgress)
        ));

        drop(permit);
        assert!(protected.register(region(position, position)).is_ok());
    }

    #[test]
    fn protected_region_includes_its_boundary() {
        let protected = ProtectedRegions::default();
        protected
            .register(region(pos(1, 2, 3), pos(4, 5, 6)))
            .unwrap();

        assert!(protected.is_protected(&pos(1, 2, 3)));
        assert!(protected.is_protected(&pos(4, 5, 6)));
        assert!(!protected.is_protected(&pos(0, 2, 3)));
        assert!(protected.authorize_break(&pos(4, 5, 6)).is_none());
    }

    #[test]
    fn registration_waits_for_all_concurrent_breaks_at_position() {
        let protected = ProtectedRegions::default();
        let position = pos(7, 8, 9);
        let first = protected.authorize_break(&position).unwrap();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        thread::scope(|scope| {
            let regions = &protected;
            scope.spawn(move || {
                let second = regions.authorize_break(&position).unwrap();
                ready_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                drop(second);
            });

            ready_rx.recv().unwrap();
            assert!(matches!(
                protected.register(region(position, position)),
                Err(ProtectedRegionRegistrationError::BreakInProgress)
            ));

            drop(first);
            assert!(matches!(
                protected.register(region(position, position)),
                Err(ProtectedRegionRegistrationError::BreakInProgress)
            ));

            release_tx.send(()).unwrap();
        });

        assert!(protected.register(region(position, position)).is_ok());
    }

    #[test]
    fn reentrant_registration_returns_busy_while_break_is_reserved() {
        let protected = ProtectedRegions::default();
        let position = pos(3, 4, 5);
        let _permit = protected.authorize_break(&position).unwrap();

        assert!(matches!(
            protected.register(region(position, position)),
            Err(ProtectedRegionRegistrationError::BreakInProgress)
        ));
    }
}
