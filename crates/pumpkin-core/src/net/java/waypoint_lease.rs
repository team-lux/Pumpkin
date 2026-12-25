//! Host-owned tracked-waypoint identities on one Java connection.
//!
//! A lease exists only for the packets this module queued itself. It is never derived from packet
//! contents, and generic packets cannot create, change, or release a lease: the generic queue
//! rejects a waypoint packet whose identifier an active lease or pending cleanup reserves.
//! Generic Track, Update, and Untrack packets pre-reserve their identifier and record a pending
//! transition; lease admission and new generic sends observe that reservation against interleaving
//! until the writer commits or rolls the transition back on the packet's final outcome.
//! Stateless ownership is bounded per connection, and lease admission rejects an identifier with
//! existing stateless ownership so the two paths cannot collide.
//!
//! Lease packets bypass `PacketSentEvent` and use the direct, already-encoded queue. That is what
//! keeps the host-assigned identity authoritative: a handler cannot cancel, rewrite, or inject
//! the identity a lease owns. Generic sends targeting another identity stay observed and
//! event-processed, including the stateless `try-send-waypoint` import. Waypoint extras added by
//! `PacketSentEvent` handlers pass the same identity checks and bounded transition pre-reservation
//! as generic sends; malformed, conflicting, or over-bound extras are dropped, and an accepted
//! extra's transition commits or rolls back with its final writer output.
//!
//! When the server configures `plugins.waypoint_owner`, generic and unleased waypoint packets are
//! dropped on every connection, including handled `PacketSentEvent` replacements and extras.
//! The named plugin's admitted leases keep their direct track, update, untrack, and cleanup paths.
//!
//! Registry changes for one identity happen under the registry lock, and the lock order is always
//! Play gate then registry when the gate is needed. A Play-state transition takes the gate's write
//! side. Final output transitions apply under the registry lock from the writer, without holding
//! the Play gate.
//!
//! Closing is not a synchronization point with the direct queue. A lease operation that passed
//! the close check can still commit one packet, and `close` does not clear the registry. Records
//! are bounded per connection by the configured limit (default 64, supported maximum 1024) and by
//! the host's per-store limit, and are removed by lease release, lease drop, or `JavaClient` drop.
//! They are not a permanent leak.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use bytes::Bytes;
use pumpkin_protocol::{
    ConnectionState, MultiVersionJavaPacket, java::client::play::CWaypoint, ser::NetworkReadExt,
};
use pumpkin_util::version::JavaMinecraftVersion;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    JavaClient,
    outgoing::{OutgoingPacket, try_reserve_bytes},
};
use crate::net::{ClientPlatform, decrement_pending_bytes};

/// Default maximum tracked waypoints one Java connection may hold through leases.
///
/// The bound is per connection and shared by every plugin store, so a guest cannot grow the
/// registry without limit and repeated failed cleanup cannot accumulate records. The server-wide
/// `plugins.waypoint_leases_per_connection` setting overrides this default per connection;
/// omitted or zero uses this value.
pub const MAX_WAYPOINT_LEASES_PER_CONNECTION: usize = 64;

/// Hard supported maximum for the configured per-connection lease limit.
///
/// Matches the per-connection stateless identifier and pending transition bounds so linear
/// registry scans and transition bookkeeping stay bounded to the same finite size. Configured
/// values above this are clamped to it.
pub const MAX_SUPPORTED_WAYPOINT_LEASES_PER_CONNECTION: usize = 1024;

/// Most stateless/generic waypoint identifiers one connection tracks for collision checks.
///
/// Every accepted stateless Track or Update records its identifier until a stateless Untrack
/// releases it, so lease admission can reject a collision with an existing waypoint. The bound
/// keeps that ownership set finite; beyond it, new stateless identifiers are refused rather than
/// untracked.
pub const MAX_STATELESS_WAYPOINTS_PER_CONNECTION: usize = 1024;

/// Most waypoint state transitions that may be in flight for one connection.
///
/// Each queued waypoint packet that changes registry state holds one transition guard until the
/// writer writes or drops it. The bound keeps malformed or excessive senders from growing the
/// transition bookkeeping without limit.
pub const MAX_PENDING_WAYPOINT_TRANSITIONS: usize = 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WaypointOperation {
    Track,
    Untrack,
    Update,
}

/// Whether an outgoing packet is a tracked-waypoint packet and what identity it targets.
pub(super) enum WaypointPacketTarget {
    NotWaypoint,
    Malformed,
    Waypoint {
        identifier: Uuid,
        operation: WaypointOperation,
    },
}

/// Whether clients on `version` have the tracked-waypoint packet (1.21.6 and newer).
pub(super) fn has_waypoint_packet(version: JavaMinecraftVersion) -> bool {
    <CWaypoint<'_> as MultiVersionJavaPacket>::to_id(version) != -1
}

fn expected_waypoint_packet_id(version: JavaMinecraftVersion) -> Option<i32> {
    let id = <CWaypoint<'_> as MultiVersionJavaPacket>::to_id(version);
    (id != -1).then_some(id)
}

pub(super) fn waypoint_packet_id(data: &[u8]) -> Option<i32> {
    let mut reader = data;
    reader.get_var_int().ok().map(|id| id.0)
}

pub(super) fn is_waypoint_packet(data: &[u8], version: JavaMinecraftVersion) -> bool {
    expected_waypoint_packet_id(version)
        .is_some_and(|expected| waypoint_packet_id(data) == Some(expected))
}

pub(super) fn waypoint_packet_target(
    data: &[u8],
    version: JavaMinecraftVersion,
) -> WaypointPacketTarget {
    let mut reader = data;
    let Ok(packet_id) = reader.get_var_int() else {
        return WaypointPacketTarget::NotWaypoint;
    };
    if expected_waypoint_packet_id(version) != Some(packet_id.0) {
        return WaypointPacketTarget::NotWaypoint;
    }
    let Ok(operation) = reader.get_var_int() else {
        return WaypointPacketTarget::Malformed;
    };
    let operation = match operation.0 {
        0 => WaypointOperation::Track,
        1 => WaypointOperation::Untrack,
        2 => WaypointOperation::Update,
        _ => return WaypointPacketTarget::Malformed,
    };
    // Lease ownership is keyed by UUID, not the string branch of the wire identifier.
    let Some(reader) = reader.strip_prefix(&[1]) else {
        return WaypointPacketTarget::Malformed;
    };
    let Some(identifier) = reader.get(..16) else {
        return WaypointPacketTarget::Malformed;
    };
    let Ok(identifier) = <[u8; 16]>::try_from(identifier) else {
        return WaypointPacketTarget::Malformed;
    };
    WaypointPacketTarget::Waypoint {
        identifier: Uuid::from_bytes(identifier),
        operation,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingUntrackState {
    Pending,
    Queued,
}

#[derive(Clone)]
struct PendingWaypointUntrack {
    identifier: Uuid,
    packet: Bytes,
    state: PendingUntrackState,
}

struct StatelessWaypointState {
    active: bool,
    pending: usize,
}

struct WaypointLeaseRecord {
    generation: u64,
    owner: u64,
}

#[derive(Clone, Copy)]
enum WaypointTransitionRecord {
    Stateless {
        identifier: Uuid,
        operation: WaypointOperation,
    },
    LeaseTrack {
        identifier: Uuid,
        generation: u64,
        owner: u64,
    },
    LeaseUntrack {
        identifier: Uuid,
    },
}

/// One queued packet's waypoint state transition.
///
/// Commit on successful final writer output; any drop before commit rolls the reservation back.
pub(super) struct WaypointOutput {
    shared: Arc<WaypointShared>,
    transition: Option<WaypointTransitionRecord>,
}

impl WaypointOutput {
    const fn new(shared: Arc<WaypointShared>, transition: WaypointTransitionRecord) -> Self {
        Self {
            shared,
            transition: Some(transition),
        }
    }

    pub(super) fn commit(mut self) {
        if let Some(transition) = self.transition.take() {
            self.shared.complete_waypoint_transition(transition, true);
        }
    }
}

impl Drop for WaypointOutput {
    fn drop(&mut self) {
        if let Some(transition) = self.transition.take() {
            self.shared.complete_waypoint_transition(transition, false);
        }
    }
}

#[derive(Default)]
pub(super) struct WaypointRegistry {
    leases: HashMap<Uuid, WaypointLeaseRecord>,
    pending_untracks: VecDeque<PendingWaypointUntrack>,
    stateless: HashMap<Uuid, StatelessWaypointState>,
    pending_transitions: usize,
}

impl WaypointRegistry {
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.leases.len()
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.leases.is_empty()
    }

    #[cfg(test)]
    pub(super) fn contains_key(&self, identifier: &Uuid) -> bool {
        self.leases.contains_key(identifier)
    }

    fn used(&self) -> usize {
        self.leases.len() + self.pending_untracks.len()
    }

    fn is_lease_reserved(&self, identifier: &Uuid) -> bool {
        self.leases.contains_key(identifier)
            || self
                .pending_untracks
                .iter()
                .any(|pending| pending.identifier == *identifier)
    }

    fn is_identifier_reserved(&self, identifier: &Uuid) -> bool {
        self.is_lease_reserved(identifier) || self.stateless.contains_key(identifier)
    }

    fn stateless_can_pre_reserve(&self, identifier: &Uuid) -> bool {
        self.stateless.contains_key(identifier)
            || self.stateless.len() < MAX_STATELESS_WAYPOINTS_PER_CONNECTION
    }

    const fn can_begin_transition(&self) -> bool {
        self.pending_transitions < MAX_PENDING_WAYPOINT_TRANSITIONS
    }

    fn begin_stateless_transition(&mut self, identifier: Uuid) {
        self.pending_transitions += 1;
        let state = self
            .stateless
            .entry(identifier)
            .or_insert(StatelessWaypointState {
                active: false,
                pending: 0,
            });
        state.pending += 1;
    }

    fn reserve_stateless_transition(
        &mut self,
        data: &[u8],
        version: JavaMinecraftVersion,
    ) -> Result<Option<WaypointTransitionRecord>, ()> {
        match waypoint_packet_target(data, version) {
            WaypointPacketTarget::NotWaypoint => Ok(None),
            WaypointPacketTarget::Malformed => Err(()),
            WaypointPacketTarget::Waypoint {
                identifier,
                operation,
            } => {
                if self.is_lease_reserved(&identifier)
                    || !self.stateless_can_pre_reserve(&identifier)
                    || !self.can_begin_transition()
                {
                    Err(())
                } else {
                    self.begin_stateless_transition(identifier);
                    Ok(Some(WaypointTransitionRecord::Stateless {
                        identifier,
                        operation,
                    }))
                }
            }
        }
    }

    fn complete_stateless_transition(
        &mut self,
        identifier: Uuid,
        operation: WaypointOperation,
        committed: bool,
    ) {
        self.pending_transitions = self.pending_transitions.saturating_sub(1);
        let remove = if let Some(state) = self.stateless.get_mut(&identifier) {
            state.pending = state.pending.saturating_sub(1);
            if committed {
                match operation {
                    WaypointOperation::Track | WaypointOperation::Update => state.active = true,
                    WaypointOperation::Untrack => state.active = false,
                }
            }
            state.pending == 0 && !state.active
        } else {
            false
        };
        if remove {
            self.stateless.remove(&identifier);
        }
    }

    fn holds(&self, identifier: &Uuid, generation: u64, owner: u64) -> bool {
        self.leases
            .get(identifier)
            .is_some_and(|record| record.generation == generation && record.owner == owner)
    }
}

/// State shared by the client and its outgoing writer for lease cleanup and packet filtering.
pub(super) struct WaypointShared {
    leases: Mutex<WaypointRegistry>,
    has_pending_untracks: AtomicBool,
    play_gate: RwLock<()>,
    /// Whether the connection is a Play connection on a version with the waypoint packet, where
    /// leases can be active. Updated on Play transitions and whenever a lease commit is accepted.
    protocol_active: AtomicBool,
    /// Whether the server configured a single plugin as the locator waypoint owner, which blocks
    /// generic and unleased waypoint packets on this connection.
    generic_waypoints_blocked: AtomicBool,
    /// Effective per-connection active-or-pending lease limit, fixed before lease admission.
    lease_limit: AtomicUsize,
}

impl WaypointShared {
    pub(super) fn new(protocol_active: bool) -> Self {
        Self {
            leases: Mutex::new(WaypointRegistry::default()),
            has_pending_untracks: AtomicBool::new(false),
            play_gate: RwLock::new(()),
            protocol_active: AtomicBool::new(protocol_active),
            generic_waypoints_blocked: AtomicBool::new(false),
            lease_limit: AtomicUsize::new(MAX_WAYPOINT_LEASES_PER_CONNECTION),
        }
    }

    fn generic_waypoints_blocked(&self) -> bool {
        self.generic_waypoints_blocked.load(Ordering::Acquire)
    }

    fn set_generic_waypoints_blocked(&self, blocked: bool) {
        self.generic_waypoints_blocked
            .store(blocked, Ordering::Release);
    }

    fn lease_limit(&self) -> usize {
        self.lease_limit.load(Ordering::Acquire)
    }

    fn set_lease_limit(&self, limit: usize) {
        self.lease_limit.store(limit, Ordering::Release);
    }

    fn leases(&self) -> MutexGuard<'_, WaypointRegistry> {
        self.leases.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn play_gate(&self) -> RwLockReadGuard<'_, ()> {
        self.play_gate
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn play_gate_write(&self) -> RwLockWriteGuard<'_, ()> {
        self.play_gate
            .write()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn has_pending(&self) -> bool {
        self.has_pending_untracks.load(Ordering::Acquire)
    }

    fn set_protocol_active(&self, active: bool) {
        self.protocol_active.store(active, Ordering::Release);
    }

    fn mark_protocol_active(&self) {
        self.protocol_active.store(true, Ordering::Release);
    }

    fn protocol_active(&self) -> bool {
        self.protocol_active.load(Ordering::Acquire)
    }

    /// Returns true when a framed outgoing packet would touch a lease-reserved identity, or when
    /// generic waypoints are blocked by the configured locator owner.
    pub(super) fn rejects_waypoint_packet(
        &self,
        data: &[u8],
        version: JavaMinecraftVersion,
    ) -> bool {
        let target = waypoint_packet_target(data, version);
        if matches!(&target, WaypointPacketTarget::NotWaypoint) {
            return false;
        }
        if self.generic_waypoints_blocked() {
            return true;
        }
        if !self.protocol_active() {
            return false;
        }
        let _gate = self.play_gate();
        if !self.protocol_active() {
            return false;
        }
        let leases = self.leases();
        match target {
            WaypointPacketTarget::NotWaypoint => false,
            WaypointPacketTarget::Malformed => true,
            WaypointPacketTarget::Waypoint { identifier, .. } => {
                leases.is_lease_reserved(&identifier)
            }
        }
    }

    /// Applies identity checks to a `PacketSentEvent` waypoint extra and pre-reserves its state
    /// transition. `Err(())` means the extra must be dropped; the writer commits or rolls back the
    /// returned guard with the extra's final output.
    pub(super) fn prepare_waypoint_extra(
        self: &Arc<Self>,
        data: &[u8],
        version: JavaMinecraftVersion,
    ) -> Result<Option<WaypointOutput>, ()> {
        if self.generic_waypoints_blocked() {
            return Err(());
        }
        let _gate = self.play_gate();
        let active = self.protocol_active();
        let record = {
            let mut leases = self.leases();
            if active {
                leases.reserve_stateless_transition(data, version)
            } else {
                Ok(None)
            }
        };
        match record {
            Ok(Some(record)) => Ok(Some(WaypointOutput::new(Arc::clone(self), record))),
            Ok(None) => Ok(None),
            Err(()) => Err(()),
        }
    }

    fn complete_waypoint_transition(&self, transition: WaypointTransitionRecord, committed: bool) {
        let mut leases = self.leases();
        match transition {
            WaypointTransitionRecord::Stateless {
                identifier,
                operation,
            } => {
                leases.complete_stateless_transition(identifier, operation, committed);
            }
            WaypointTransitionRecord::LeaseTrack {
                identifier,
                generation,
                owner,
            } => {
                leases.pending_transitions = leases.pending_transitions.saturating_sub(1);
                if !committed && leases.holds(&identifier, generation, owner) {
                    leases.leases.remove(&identifier);
                }
            }
            WaypointTransitionRecord::LeaseUntrack { identifier } => {
                leases.pending_transitions = leases.pending_transitions.saturating_sub(1);
                if let Some(pos) = leases
                    .pending_untracks
                    .iter()
                    .position(|pending| pending.identifier == identifier)
                {
                    if committed {
                        leases.pending_untracks.remove(pos);
                    } else if let Some(pending) = leases.pending_untracks.get_mut(pos) {
                        pending.state = PendingUntrackState::Pending;
                    }
                }
                let has_pending = leases
                    .pending_untracks
                    .iter()
                    .any(|pending| pending.state == PendingUntrackState::Pending);
                self.has_pending_untracks
                    .store(has_pending, Ordering::Release);
            }
        }
    }

    /// Retries pending untracks while the outbound queue has capacity.
    ///
    /// The writer invokes this after releasing bytes, so cleanup does not depend on a later send.
    /// The registry lock is taken even when no cleanup looks pending, serializing publication
    /// against a concurrent writer release that observed the queue before the pending record was
    /// pushed.
    pub(super) fn drain_pending_waypoint_untracks(
        shared: &Arc<Self>,
        sender: &UnboundedSender<OutgoingPacket>,
        pending_bytes: &AtomicUsize,
        close_token: &CancellationToken,
    ) {
        let _gate = shared.play_gate();
        let accepts = !close_token.is_cancelled() && shared.protocol_active();
        Self::drain_pending_waypoint_untracks_locked(
            shared,
            accepts,
            sender,
            pending_bytes,
            close_token,
        );
    }

    fn drain_pending_waypoint_untracks_locked(
        shared: &Arc<Self>,
        accepts: bool,
        sender: &UnboundedSender<OutgoingPacket>,
        pending_bytes: &AtomicUsize,
        close_token: &CancellationToken,
    ) {
        loop {
            let next = {
                let mut leases = shared.leases();
                if !accepts {
                    leases
                        .pending_untracks
                        .retain(|pending| pending.state == PendingUntrackState::Queued);
                    shared.has_pending_untracks.store(false, Ordering::Release);
                    return;
                }
                let Some(pos) = leases
                    .pending_untracks
                    .iter()
                    .position(|pending| pending.state == PendingUntrackState::Pending)
                else {
                    shared.has_pending_untracks.store(false, Ordering::Release);
                    return;
                };
                if !leases.can_begin_transition() {
                    return;
                }
                let identifier = leases.pending_untracks[pos].identifier;
                let packet = leases.pending_untracks[pos].packet.clone();
                let Some(packet_len) = try_reserve_bytes(pending_bytes, packet.len()) else {
                    return;
                };
                leases.pending_untracks[pos].state = PendingUntrackState::Queued;
                leases.pending_transitions += 1;
                let waypoint = WaypointOutput::new(
                    Arc::clone(shared),
                    WaypointTransitionRecord::LeaseUntrack { identifier },
                );
                (
                    OutgoingPacket::normal(packet).with_waypoint_output(Some(waypoint)),
                    packet_len,
                )
            };
            let (packet, packet_len) = next;
            if sender.send(packet).is_err() {
                decrement_pending_bytes(pending_bytes, packet_len);
                if !close_token.is_cancelled() {
                    close_token.cancel();
                }
                let mut leases = shared.leases();
                leases.pending_untracks.clear();
                shared.has_pending_untracks.store(false, Ordering::Release);
                return;
            }
        }
    }
}

/// Why a waypoint lease could not be created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaypointLeaseError {
    /// The identifier was nil.
    InvalidIdentifier,
    /// The identifier already has an active lease, pending cleanup, or stateless waypoint on
    /// this connection.
    IdentifierInUse,
    /// The connection reached its configured per-connection lease bound.
    LimitReached,
    /// The connection is closed, outside Play, or refused the packet.
    NotQueued,
    /// The connection already has its bounded waypoint transitions in flight; retry after queued
    /// packets are written or dropped.
    TransitionLimitReached,
}

/// A tracked waypoint whose identifier the host keeps for one connection and owner.
///
/// The identifier is either host-generated or supplied by the guest request. The record is
/// reserved in the same critical section that prepares the track packet. Every attempt gets a new
/// generation and records the requesting store owner; a stale handle can never release or update
/// a later record that reuses the same identifier. Dropping this handle releases its own generation
/// and publishes one untrack reservation. If the outbound queue refuses that packet, the host keeps
/// a bounded pending-untrack record and retries it when outbound capacity returns; a new track
/// with the same identifier is refused while that cleanup or queued untrack is pending, until the
/// writer commits the untrack output or rolls it back on drop.
pub struct WaypointLease {
    client: Weak<ClientPlatform>,
    identifier: Uuid,
    generation: u64,
    owner: u64,
}

impl WaypointLease {
    /// Queues `packet_data` as the track packet for a host-generated identity.
    ///
    /// Returns `None`, leaving no record and queueing nothing, unless the packet was accepted by
    /// the connection.
    #[must_use]
    pub fn commit(
        client: &Arc<ClientPlatform>,
        packet_data: Bytes,
        identifier: Uuid,
    ) -> Option<Self> {
        Self::commit_for_owner(client, packet_data, identifier, 0)
    }

    /// Queues `packet_data` as the track packet for `identifier` owned by `owner`.
    ///
    /// Returns `None`, leaving no record and queueing nothing, unless the packet was accepted by
    /// the connection.
    #[must_use]
    pub fn commit_for_owner(
        client: &Arc<ClientPlatform>,
        packet_data: Bytes,
        identifier: Uuid,
        owner: u64,
    ) -> Option<Self> {
        Self::try_commit_for_owner(client, packet_data, identifier, owner).ok()
    }

    /// Queues `packet_data` as the track packet for a caller-supplied identifier.
    ///
    /// The identifier must be non-nil and must not collide with an active lease, pending cleanup,
    /// or stateless waypoint on the same connection. `owner` scopes the committed record so only
    /// the same owner and generation can update or release it.
    pub fn try_commit_for_owner(
        client: &Arc<ClientPlatform>,
        packet_data: Bytes,
        identifier: Uuid,
        owner: u64,
    ) -> Result<Self, WaypointLeaseError> {
        if identifier.is_nil() {
            return Err(WaypointLeaseError::InvalidIdentifier);
        }
        let java = client.java().ok_or(WaypointLeaseError::NotQueued)?;
        let _gate = java.play_gate();
        java.drain_pending_waypoint_untracks_locked();
        let generation = java.try_commit_waypoint_track(packet_data, identifier, owner)?;
        Ok(Self {
            client: Arc::downgrade(client),
            identifier,
            generation,
            owner,
        })
    }

    /// The lease's identifier. Host code uses it to encode this lease's packets.
    #[must_use]
    pub const fn identifier(&self) -> Uuid {
        self.identifier
    }

    /// The protocol version of the lease's connection, for encoding its packets.
    /// `None` once the connection is gone.
    #[must_use]
    pub fn connection_version(&self) -> Option<JavaMinecraftVersion> {
        self.client.upgrade().map(|client| client.java_version())
    }

    /// Queues an update for this lease. `false` when the lease is already released or the packet
    /// was not accepted.
    pub fn update(&self, packet_data: Bytes) -> bool {
        let Some(client) = self.client.upgrade() else {
            return false;
        };
        let Some(java) = client.java() else {
            return false;
        };
        let _gate = java.play_gate();
        java.try_enqueue_waypoint_update(packet_data, self.identifier, self.generation, self.owner)
    }

    /// Queues the untrack packet and releases this generation.
    ///
    /// Returns `true` only when the untrack was queued immediately. A `false` result still
    /// releases the handle; if the outbound queue was full, a bounded pending untrack is retained
    /// for later best-effort retry. In both cases the identifier stays reserved on the connection
    /// until the writer commits the untrack output or drops the packet; a concurrent new lease
    /// for the same identifier is refused until then.
    #[must_use]
    pub fn untrack(&self) -> bool {
        let Some(client) = self.client.upgrade() else {
            return false;
        };
        let Some(java) = client.java() else {
            return false;
        };
        let _gate = java.play_gate();
        java.release_waypoint_lease(
            self.identifier,
            self.generation,
            self.owner,
            JavaClient::serialize_packet_for_version(
                &CWaypoint::remove(self.identifier),
                java.version.load(),
            )
            .ok(),
        )
    }
}

impl Drop for WaypointLease {
    fn drop(&mut self) {
        let Some(client) = self.client.upgrade() else {
            return;
        };
        let Some(java) = client.java() else {
            return;
        };
        let _gate = java.play_gate();
        // Remove this generation even when the connection is no longer playing: the record must
        // not outlive the handle, but there is nowhere to send an untrack once Play is gone.
        java.release_waypoint_lease(
            self.identifier,
            self.generation,
            self.owner,
            JavaClient::serialize_packet_for_version(
                &CWaypoint::remove(self.identifier),
                java.version.load(),
            )
            .ok(),
        );
    }
}

impl JavaClient {
    fn play_gate(&self) -> RwLockReadGuard<'_, ()> {
        self.waypoint.play_gate()
    }

    /// Stores a state that gates waypoint leases while lease operations complete.
    ///
    /// Lease commits and releases hold the read side from before their state check through the
    /// queue commit, so a transition here cannot land between the check and the packet.
    pub(crate) fn store_play_state(&self, state: ConnectionState) {
        let _gate = self.waypoint.play_gate_write();
        self.connection_state.store(state);
        self.waypoint.set_protocol_active(
            state == ConnectionState::Play && has_waypoint_packet(self.version.load()),
        );
    }

    fn waypoint_leases(&self) -> MutexGuard<'_, WaypointRegistry> {
        self.waypoint.leases()
    }

    /// Rejects a generic waypoint packet that targets an identity reserved by a lease or pending
    /// cleanup, or that cannot be parsed. A valid stateless packet pre-reserves its identifier and
    /// records a pending transition; the writer commits or rolls it back on final output.
    pub(super) fn queue_outgoing_checked_waypoint(
        &self,
        packet: OutgoingPacket,
        packet_len: usize,
    ) -> bool {
        let OutgoingPacket::Data { data, .. } = &packet else {
            return self.queue_outgoing_raw(packet, packet_len);
        };
        if self.waypoint.generic_waypoints_blocked() {
            decrement_pending_bytes(&self.pending_bytes, packet_len);
            self.notify_capacity_released();
            return false;
        }
        let gate = self.play_gate();
        let record = {
            let mut leases = self.waypoint_leases();
            let version = self.version.load();
            let active = has_waypoint_packet(version)
                && self.connection_state.load() == ConnectionState::Play;
            if active {
                leases.reserve_stateless_transition(data.as_ref(), version)
            } else {
                Ok(None)
            }
        }; // drop registry lock
        let Ok(record) = record else {
            drop(gate);
            decrement_pending_bytes(&self.pending_bytes, packet_len);
            self.notify_capacity_released();
            return false;
        };
        let waypoint = record.map(|record| WaypointOutput::new(Arc::clone(&self.waypoint), record));
        let queued = self.queue_outgoing_raw(packet.with_waypoint_output(waypoint), packet_len);
        drop(gate);
        if !queued {
            self.notify_capacity_released();
        }
        queued
    }

    /// Applies the server-wide per-connection lease limit before leases can be admitted.
    /// Omitted, zero, or unconvertible values keep the built-in default; positive values above
    /// [`MAX_SUPPORTED_WAYPOINT_LEASES_PER_CONNECTION`] are clamped to the supported maximum.
    pub(crate) fn configure_waypoint_lease_limit(&self, configured: Option<u32>) {
        let limit = configured
            .filter(|limit| *limit > 0)
            .and_then(|limit| usize::try_from(limit).ok())
            .unwrap_or(MAX_WAYPOINT_LEASES_PER_CONNECTION)
            .min(MAX_SUPPORTED_WAYPOINT_LEASES_PER_CONNECTION);
        self.waypoint.set_lease_limit(limit);
    }

    /// When active, generic and unleased waypoint packets are dropped on this connection while
    /// admitted leases keep their direct track, update, untrack, and cleanup paths.
    pub(crate) fn configure_waypoint_owner_filter(&self, active: bool) {
        self.waypoint.set_generic_waypoints_blocked(active);
    }

    /// Leases target Java play connections whose version has the waypoint packet, where the
    /// direct queue cannot translate or observe the packet behind the host's back. Callers hold
    /// [`Self::play_gate`].
    fn accepts_waypoint_lease(&self) -> bool {
        !self.close_token.is_cancelled()
            && has_waypoint_packet(self.version.load())
            && self.connection_state.load() == ConnectionState::Play
    }

    fn reserve_waypoint_bytes(&self, len: usize) -> Option<usize> {
        try_reserve_bytes(&self.pending_bytes, len)
    }

    /// Re-runs cleanup after a producer-side byte release. The caller must not hold the Play gate
    /// or registry lock.
    pub(super) fn notify_capacity_released(&self) {
        WaypointShared::drain_pending_waypoint_untracks(
            &self.waypoint,
            &self.outgoing_packet_queue_send,
            &self.pending_bytes,
            &self.close_token,
        );
    }

    /// Retries pending untracks while the outbound queue has capacity.
    fn drain_pending_waypoint_untracks_locked(&self) {
        let accepts = self.accepts_waypoint_lease();
        WaypointShared::drain_pending_waypoint_untracks_locked(
            &self.waypoint,
            accepts,
            &self.outgoing_packet_queue_send,
            &self.pending_bytes,
            &self.close_token,
        );
    }

    /// Retries pending waypoint untracks from paths that do not already hold the Play gate.
    pub(super) fn drain_pending_waypoint_untracks(&self) {
        if !self.waypoint.has_pending() {
            return;
        }
        let _gate = self.play_gate();
        self.drain_pending_waypoint_untracks_locked();
    }

    /// Returns the committed generation. Callers hold [`Self::play_gate`].
    fn try_commit_waypoint_track(
        &self,
        packet_data: Bytes,
        identifier: Uuid,
        owner: u64,
    ) -> Result<u64, WaypointLeaseError> {
        if !self.accepts_waypoint_lease() {
            return Err(WaypointLeaseError::NotQueued);
        }
        self.waypoint.mark_protocol_active();
        let generation = self
            .next_waypoint_lease_generation
            .fetch_add(1, Ordering::Relaxed);
        let packet_len = self
            .reserve_waypoint_bytes(packet_data.len())
            .ok_or(WaypointLeaseError::NotQueued)?;

        let record = {
            let mut leases = self.waypoint_leases();
            if leases.is_identifier_reserved(&identifier) {
                drop(leases);
                decrement_pending_bytes(&self.pending_bytes, packet_len);
                self.drain_pending_waypoint_untracks_locked();
                return Err(WaypointLeaseError::IdentifierInUse);
            }
            if leases.used() >= self.waypoint.lease_limit() {
                drop(leases);
                decrement_pending_bytes(&self.pending_bytes, packet_len);
                self.drain_pending_waypoint_untracks_locked();
                return Err(WaypointLeaseError::LimitReached);
            }
            if !self.accepts_waypoint_lease() {
                drop(leases);
                decrement_pending_bytes(&self.pending_bytes, packet_len);
                self.drain_pending_waypoint_untracks_locked();
                return Err(WaypointLeaseError::NotQueued);
            }
            if !leases.can_begin_transition() {
                drop(leases);
                decrement_pending_bytes(&self.pending_bytes, packet_len);
                self.drain_pending_waypoint_untracks_locked();
                return Err(WaypointLeaseError::TransitionLimitReached);
            }
            leases
                .leases
                .insert(identifier, WaypointLeaseRecord { generation, owner });
            leases.pending_transitions += 1;
            WaypointTransitionRecord::LeaseTrack {
                identifier,
                generation,
                owner,
            }
        };
        let waypoint = WaypointOutput::new(Arc::clone(&self.waypoint), record);
        let queued = self.queue_outgoing_raw(
            OutgoingPacket::normal(packet_data).with_waypoint_output(Some(waypoint)),
            packet_len,
        );
        if !queued {
            self.drain_pending_waypoint_untracks_locked();
            return Err(WaypointLeaseError::NotQueued);
        }
        Ok(generation)
    }

    /// Callers hold [`Self::play_gate`].
    fn try_enqueue_waypoint_update(
        &self,
        packet_data: Bytes,
        identifier: Uuid,
        generation: u64,
        owner: u64,
    ) -> bool {
        if !self.accepts_waypoint_lease()
            || !self.waypoint_leases().holds(&identifier, generation, owner)
        {
            return false;
        }

        let Some(packet_len) = self.reserve_waypoint_bytes(packet_data.len()) else {
            return false;
        };

        let leases = self.waypoint_leases();
        if !leases.holds(&identifier, generation, owner) || !self.accepts_waypoint_lease() {
            drop(leases);
            decrement_pending_bytes(&self.pending_bytes, packet_len);
            self.drain_pending_waypoint_untracks_locked();
            return false;
        }
        // The registry lock is held across the commit so a release cannot land between the check
        // and the queue. No callback runs on this path.
        let queued = self.queue_outgoing_raw(OutgoingPacket::normal(packet_data), packet_len);
        drop(leases);
        if !queued {
            self.drain_pending_waypoint_untracks_locked();
        }
        queued
    }

    /// Removes this generation and publishes its untrack reservation until final writer output.
    ///
    /// A released generation never removes a newer record. Callers hold [`Self::play_gate`].
    /// Publication and the optional first enqueue happen under the same registry lock, so a
    /// concurrent capacity callback cannot drain the new pending record between the two and turn
    /// an immediate enqueue into a `false` result.
    fn release_waypoint_lease(
        &self,
        identifier: Uuid,
        generation: u64,
        owner: u64,
        packet_data: Option<Bytes>,
    ) -> bool {
        let queued = {
            let mut leases = self.waypoint_leases();
            if !leases.holds(&identifier, generation, owner) {
                return false;
            }
            if !self.accepts_waypoint_lease() {
                leases.leases.remove(&identifier);
                return false;
            }
            let Some(packet_data) = packet_data else {
                leases.leases.remove(&identifier);
                return false;
            };
            leases.leases.remove(&identifier);
            if let Some(pending) = leases
                .pending_untracks
                .iter()
                .find(|pending| pending.identifier == identifier)
            {
                return pending.state == PendingUntrackState::Queued;
            }
            if leases.can_begin_transition()
                && let Some(packet_len) = try_reserve_bytes(&self.pending_bytes, packet_data.len())
            {
                leases.pending_untracks.push_back(PendingWaypointUntrack {
                    identifier,
                    packet: packet_data.clone(),
                    state: PendingUntrackState::Queued,
                });
                leases.pending_transitions += 1;
                let waypoint = WaypointOutput::new(
                    Arc::clone(&self.waypoint),
                    WaypointTransitionRecord::LeaseUntrack { identifier },
                );
                let packet =
                    OutgoingPacket::normal(packet_data).with_waypoint_output(Some(waypoint));
                self.store_has_pending(&leases);
                Some((packet, packet_len))
            } else {
                leases.pending_untracks.push_back(PendingWaypointUntrack {
                    identifier,
                    packet: packet_data,
                    state: PendingUntrackState::Pending,
                });
                self.store_has_pending(&leases);
                None
            }
        };
        let Some((packet, packet_len)) = queued else {
            return false;
        };
        if self.outgoing_packet_queue_send.send(packet).is_err() {
            decrement_pending_bytes(&self.pending_bytes, packet_len);
            if !self.close_token.is_cancelled() {
                self.close_token.cancel();
            }
            let mut leases = self.waypoint_leases();
            leases.pending_untracks.clear();
            self.waypoint
                .has_pending_untracks
                .store(false, Ordering::Release);
            return false;
        }
        // Retry any older pending records opportunistically; this one is already queued and the
        // writer owns its final commit or rollback.
        self.drain_pending_waypoint_untracks_locked();
        true
    }

    fn store_has_pending(&self, leases: &WaypointRegistry) {
        let has_pending = leases
            .pending_untracks
            .iter()
            .any(|pending| pending.state == PendingUntrackState::Pending);
        self.waypoint
            .has_pending_untracks
            .store(has_pending, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use arc_swap::ArcSwap;
    use tokio::io::duplex;

    use super::*;
    use crate::net::java::pending::PendingConnection;
    use crate::net::{GameProfile, PacketRateLimiter, PlayerConfig};

    fn test_client() -> Arc<ClientPlatform> {
        Arc::new(ClientPlatform::Java(test_java()))
    }

    fn test_java() -> JavaClient {
        let (read, write) = duplex(1024);
        let pending = PendingConnection::from_transport(
            Box::new(read),
            Box::new(write),
            SocketAddr::from(([127, 0, 0, 1], 25565)),
            1,
            PacketRateLimiter::new(false, 0.0, 0.0),
            Weak::new(),
        );
        let profile = GameProfile {
            id: Uuid::new_v4(),
            name: "waypoint-test".into(),
            properties: ArcSwap::from_pointee(Vec::new()),
            profile_actions: None,
        };
        let java = JavaClient::from_pending(pending, profile, PlayerConfig::default());
        java.store_play_state(ConnectionState::Play);
        java
    }

    #[tokio::test]
    async fn commit_is_atomic_with_queue_and_bounded() {
        let client = test_client();
        let java = client.java().unwrap();

        let mut leases = Vec::new();
        for _ in 0..MAX_WAYPOINT_LEASES_PER_CONNECTION {
            let lease = WaypointLease::commit(&client, Bytes::from_static(&[0]), Uuid::new_v4());
            assert!(lease.is_some());
            leases.extend(lease);
        }
        assert_eq!(
            java.waypoint_leases().len(),
            MAX_WAYPOINT_LEASES_PER_CONNECTION
        );

        let bytes_before_overflow = client.pending_bytes();
        let overflow = WaypointLease::commit(&client, Bytes::from_static(&[0]), Uuid::new_v4());
        assert!(overflow.is_none());
        assert_eq!(
            java.waypoint_leases().len(),
            MAX_WAYPOINT_LEASES_PER_CONNECTION
        );
        assert_eq!(client.pending_bytes(), bytes_before_overflow);

        // A live identifier is never tracked twice; there is no second queue commit for it.
        let duplicate = leases
            .first()
            .map(WaypointLease::identifier)
            .expect("the loop above committed at least one lease");
        assert!(WaypointLease::commit(&client, Bytes::from_static(&[0]), duplicate).is_none());

        drop(leases);
        assert!(java.waypoint_leases().is_empty());
    }

    #[tokio::test]
    async fn closed_connection_commits_no_lease() {
        let client = test_client();
        client.java().unwrap().close();
        let before = client.pending_bytes();

        assert!(WaypointLease::commit(&client, Bytes::from_static(&[0]), Uuid::new_v4()).is_none());
        assert_eq!(client.pending_bytes(), before);
        assert!(client.java().unwrap().waypoint_leases().is_empty());
    }

    #[tokio::test]
    async fn close_after_commit_leaves_the_record_for_release() {
        let client = test_client();
        let identifier = Uuid::new_v4();
        let lease = WaypointLease::commit(&client, Bytes::from_static(&[0]), identifier)
            .expect("commit before close");
        client.java().unwrap().close();

        // Close does not clear the registry; a later operation or drop releases the record.
        assert!(
            client
                .java()
                .unwrap()
                .waypoint_leases()
                .contains_key(&identifier)
        );
        assert!(!lease.update(Bytes::from_static(&[1])));
        assert!(!lease.untrack());
        assert!(
            !client
                .java()
                .unwrap()
                .waypoint_leases()
                .contains_key(&identifier)
        );
    }

    #[tokio::test]
    async fn leaving_play_releases_and_refuses_lease_packets() {
        let client = test_client();
        let identifier = Uuid::new_v4();
        let lease = WaypointLease::commit(&client, Bytes::from_static(&[0]), identifier)
            .expect("commit a lease before leaving Play");

        client
            .java()
            .unwrap()
            .store_play_state(ConnectionState::Config);

        assert!(!lease.update(Bytes::from_static(&[1])));
        assert!(!lease.untrack());
        assert!(
            !client
                .java()
                .unwrap()
                .waypoint_leases()
                .contains_key(&identifier)
        );
    }

    #[tokio::test]
    async fn update_and_untrack_are_refused_after_release() {
        let client = test_client();
        let java = client.java().unwrap();
        let identifier = Uuid::new_v4();
        let lease = WaypointLease::commit(&client, Bytes::from_static(&[0]), identifier)
            .expect("commit a lease before release");

        assert!(lease.update(Bytes::from_static(&[1])));
        assert!(lease.untrack());
        assert!(!java.waypoint_leases().contains_key(&identifier));
        assert!(!lease.update(Bytes::from_static(&[1])));
        assert!(!lease.untrack());
    }

    #[tokio::test]
    async fn reused_identifier_does_not_adopt_a_stale_generation() {
        let mut java = test_java();
        let mut queue = java
            .outgoing_packet_queue_recv
            .take()
            .expect("test queue is not drained by a writer");
        let client = Arc::new(ClientPlatform::Java(java));
        let identifier = Uuid::new_v4();

        let old = WaypointLease::commit(&client, Bytes::from_static(&[0]), identifier)
            .expect("first lease");
        assert_eq!(
            complete_queued(queue.try_recv().expect("first track")),
            Bytes::from_static(&[0])
        );
        assert!(old.untrack());
        let untrack = complete_queued(queue.try_recv().expect("old untrack"));
        assert_ne!(untrack, Bytes::from_static(&[0]));
        let new = WaypointLease::commit(&client, Bytes::from_static(&[0]), identifier)
            .expect("second lease with the same identifier");

        // The old handle no longer owns this identifier in the registry.
        drop(old);
        assert!(
            client
                .java()
                .unwrap()
                .waypoint_leases()
                .contains_key(&identifier)
        );
        assert!(new.update(Bytes::from_static(&[1])));
        assert!(new.untrack());
        assert!(
            !client
                .java()
                .unwrap()
                .waypoint_leases()
                .contains_key(&identifier)
        );
    }

    #[tokio::test]
    async fn reused_identifier_waits_for_queued_untrack_output() {
        let mut java = test_java();
        let mut queue = java
            .outgoing_packet_queue_recv
            .take()
            .expect("test queue is not drained by a writer");
        let client = Arc::new(ClientPlatform::Java(java));
        let identifier = Uuid::new_v4();
        let old = WaypointLease::commit(&client, Bytes::from_static(&[1]), identifier)
            .expect("first lease");
        assert_eq!(
            complete_queued(queue.try_recv().expect("old track")),
            Bytes::from_static(&[1])
        );
        assert!(old.untrack());
        let untrack_packet = queue.try_recv().expect("old untrack");
        let untrack = queued_data(&untrack_packet);
        assert_ne!(untrack, Bytes::from_static(&[1]));
        assert_ne!(untrack, Bytes::from_static(&[2]));
        assert!(
            WaypointLease::commit(&client, Bytes::from_static(&[2]), identifier).is_none(),
            "queued untrack keeps the identifier reserved until final writer output"
        );
        commit_queued_packet(untrack_packet);
        let new = WaypointLease::commit(&client, Bytes::from_static(&[2]), identifier)
            .expect("second lease after untrack output");
        assert_eq!(
            complete_queued(queue.try_recv().expect("new track")),
            Bytes::from_static(&[2])
        );
        assert!(queue.try_recv().is_err());
        drop(old);
        drop(new);
    }

    fn queued_data(packet: &OutgoingPacket) -> Bytes {
        match packet {
            OutgoingPacket::Data { data, .. } => data.clone(),
            OutgoingPacket::Flush => panic!("lease operations never queue a flush"),
        }
    }

    fn commit_queued_packet(packet: OutgoingPacket) {
        match packet {
            OutgoingPacket::Data { waypoint, .. } => {
                if let Some(waypoint) = waypoint {
                    waypoint.commit();
                }
            }
            OutgoingPacket::Flush => panic!("lease operations never queue a flush"),
        }
    }

    fn complete_queued(packet: OutgoingPacket) -> Bytes {
        let data = queued_data(&packet);
        commit_queued_packet(packet);
        data
    }

    #[tokio::test]
    async fn dropping_a_committed_lease_removes_it_and_queues_untrack() {
        let client = test_client();
        let identifier = Uuid::new_v4();
        let before;
        {
            let java = client.java().unwrap();
            let lease = WaypointLease::commit(&client, Bytes::from_static(&[0]), identifier);
            assert!(lease.is_some());
            assert!(java.waypoint_leases().contains_key(&identifier));
            before = client.pending_bytes();
        };

        assert!(
            !client
                .java()
                .unwrap()
                .waypoint_leases()
                .contains_key(&identifier)
        );
        assert!(
            client.pending_bytes() > before,
            "dropping the lease must queue its untrack packet"
        );
    }

    #[tokio::test]
    async fn dropping_an_uncommitted_lease_is_a_noop() {
        let client = test_client();
        let before = client.pending_bytes();
        let lease = WaypointLease {
            client: Arc::downgrade(&client),
            identifier: Uuid::new_v4(),
            generation: 0,
            owner: 0,
        };
        drop(lease);
        assert_eq!(client.pending_bytes(), before);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_commits_respect_the_connection_bound() {
        let client = test_client();
        let identifiers: Vec<_> = (0..MAX_WAYPOINT_LEASES_PER_CONNECTION + 8)
            .map(|_| Uuid::new_v4())
            .collect();
        let successes = AtomicUsize::new(0);

        let leases: Vec<_> = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for identifier in &identifiers {
                let client = Arc::clone(&client);
                let successes = &successes;
                handles.push(scope.spawn(move || {
                    let lease =
                        WaypointLease::commit(&client, Bytes::from_static(&[0]), *identifier);
                    if lease.is_some() {
                        successes.fetch_add(1, Ordering::Relaxed);
                    }
                    lease
                }));
            }
            handles
                .into_iter()
                .filter_map(|handle| handle.join().ok().flatten())
                .collect()
        });

        assert_eq!(
            successes.load(Ordering::Relaxed),
            MAX_WAYPOINT_LEASES_PER_CONNECTION
        );
        assert_eq!(leases.len(), MAX_WAYPOINT_LEASES_PER_CONNECTION);
        assert_eq!(
            client.java().unwrap().waypoint_leases().len(),
            MAX_WAYPOINT_LEASES_PER_CONNECTION
        );
        drop(leases);
        assert!(client.java().unwrap().waypoint_leases().is_empty());
    }

    #[test]
    fn waypoint_recognition_matches_the_connection_version() {
        use pumpkin_util::version::JavaMinecraftVersion as V;

        // VarInt packet id + Track operation + UUID identifier branch + 16 uuid bytes.
        let framed = |id: u8| {
            let mut data = vec![0x80 | (id & 0x7f), id >> 7, 0, 1];
            data.extend_from_slice(&[7u8; 16]);
            data
        };
        let identifier = Uuid::from_bytes([7u8; 16]);

        for (version, byte, expected) in [
            (V::V_1_21_6, 131u8, true),
            (V::V_1_21_9, 136u8, true),
            (V::V_26_1, 138u8, true),
            (V::V_26_3, 141u8, true),
            (V::V_26_4_1, 142u8, true),
            (V::V_1_21_5, 131u8, false),
        ] {
            assert_eq!(
                is_waypoint_packet(&framed(byte), version),
                expected,
                "{version}"
            );
            assert_eq!(has_waypoint_packet(version), expected, "{version}");
        }
        // Another version's waypoint id is a different packet on this connection.
        assert!(!is_waypoint_packet(&framed(131), V::V_26_4_1));
        assert!(matches!(
            waypoint_packet_target(&framed(136), V::V_1_21_9),
            WaypointPacketTarget::Waypoint { identifier: id, operation: WaypointOperation::Track } if id == identifier
        ));
        assert!(matches!(
            waypoint_packet_target(&framed(136), V::V_1_21_6),
            WaypointPacketTarget::NotWaypoint
        ));
    }
}
