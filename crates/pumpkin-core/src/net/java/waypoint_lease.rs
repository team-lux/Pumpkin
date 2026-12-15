//! Host-owned tracked-waypoint identities on one Java connection.
//!
//! A lease exists only for the packets this module queued itself. It is not derived from packet
//! contents and it never observes the generic packet paths, so a `PacketSentEvent` handler cannot
//! rewrite a lease's identity into the registry or make a generic send into a lease.
//!
//! Lease packets bypass `PacketSentEvent` and use the direct, already-encoded queue. That is what
//! keeps the host-assigned identity authoritative: a handler cannot cancel, rewrite, or inject
//! the identity a lease owns. The stateless `try-send-waypoint` import remains the observed,
//! event-processed send for guests that own their identity.
//!
//! Registry and queue changes for one identity happen under the same lock, and the lock order is
//! always Play gate then registry. A Play-state transition takes the gate's write side, so a
//! lease operation either completes against the old state or observes the new one. No callback
//! runs while either lock is held.
//!
//! Closing is not a synchronization point with the direct queue. A lease operation that passed
//! the close check can still commit one packet, and `close` does not clear the registry. Records
//! are bounded per connection and by the host's per-store limit, and are removed by lease release,
//! lease drop, or `JavaClient` drop. They are not a permanent leak.

use std::{
    collections::HashMap,
    sync::{Arc, MutexGuard, PoisonError, RwLockReadGuard, Weak, atomic::Ordering},
};

use bytes::Bytes;
use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_protocol::{ConnectionState, java::client::play::CWaypoint};
use uuid::Uuid;

use super::{JavaClient, outgoing::OutgoingPacket};
use crate::net::{ClientPlatform, decrement_pending_bytes};

/// Most tracked waypoints one Java connection may hold through leases.
///
/// The bound is per connection and shared by every plugin store, so a guest cannot grow the
/// registry without limit and repeated failed cleanup cannot accumulate records.
pub const MAX_WAYPOINT_LEASES_PER_CONNECTION: usize = 64;

/// A tracked waypoint whose identifier the host assigned and keeps.
///
/// The record is committed in the same critical section that queues the track packet. Every
/// attempt gets a new generation; a stale handle can never release or update a later record that
/// reuses the same identifier. Dropping this handle releases its own generation and attempts one
/// untrack, best effort. A guest call cancelled before the guest holds the handle can leave the
/// resource in the store; if it does, cleanup waits for store teardown rather than running at
/// cancellation. The host's synthetic ownership tests cover that retained case, not the exact
/// production WIT handoff.
pub struct WaypointLease {
    client: Weak<ClientPlatform>,
    identifier: Uuid,
    generation: u64,
}

impl WaypointLease {
    /// Queues `packet_data` as the track packet for a new host-owned identity.
    ///
    /// Returns `None`, leaving no record and queueing nothing, unless the packet was accepted by
    /// the connection. The caller must not reuse `identifier` after this returns `None`; hosts
    /// generate a fresh identifier per attempt.
    #[must_use]
    pub fn commit(
        client: &Arc<ClientPlatform>,
        packet_data: Bytes,
        identifier: Uuid,
    ) -> Option<Self> {
        let java = client.java()?;
        let _gate = java.play_gate();
        let generation = java.try_commit_waypoint_track(packet_data, identifier)?;
        Some(Self {
            client: Arc::downgrade(client),
            identifier,
            generation,
        })
    }

    /// The host-assigned identifier. Host code uses it to encode this lease's packets; the guest
    /// API never exposes it.
    #[must_use]
    pub const fn identifier(&self) -> Uuid {
        self.identifier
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
        java.try_enqueue_waypoint_update(packet_data, self.identifier, self.generation)
    }

    /// Queues the untrack packet and releases this generation.
    ///
    /// Returns `false` when the lease was already released or the untrack was not accepted. The
    /// release itself is one-way even on `false`.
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
            JavaClient::serialize_packet_for_version(
                &CWaypoint::remove(self.identifier),
                CURRENT_MC_VERSION,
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
            JavaClient::serialize_packet_for_version(
                &CWaypoint::remove(self.identifier),
                CURRENT_MC_VERSION,
            )
            .ok(),
        );
    }
}

impl JavaClient {
    fn play_gate(&self) -> RwLockReadGuard<'_, ()> {
        self.play_gate
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Stores a state that gates waypoint leases while lease operations complete.
    ///
    /// Lease commits and releases hold the read side from before their state check through the
    /// queue commit, so a transition here cannot land between the check and the packet.
    pub(crate) fn store_play_state(&self, state: ConnectionState) {
        let _gate = self
            .play_gate
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        self.connection_state.store(state);
    }

    fn waypoint_leases(&self) -> MutexGuard<'_, HashMap<Uuid, u64>> {
        self.waypoint_leases
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Leases target only current-version Java play connections, where the direct queue cannot
    /// translate or observe the packet behind the host's back. Callers hold [`Self::play_gate`].
    fn accepts_waypoint_lease(&self) -> bool {
        !self.close_token.is_cancelled()
            && self.version.load() == CURRENT_MC_VERSION
            && self.connection_state.load() == ConnectionState::Play
    }

    /// Returns the committed generation. Callers hold [`Self::play_gate`].
    fn try_commit_waypoint_track(&self, packet_data: Bytes, identifier: Uuid) -> Option<u64> {
        if !self.accepts_waypoint_lease() {
            return None;
        }
        let generation = self
            .next_waypoint_lease_generation
            .fetch_add(1, Ordering::Relaxed);
        // Reject before reserving, so a full registry does not disturb the connection.
        {
            let leases = self.waypoint_leases();
            if leases.len() >= MAX_WAYPOINT_LEASES_PER_CONNECTION
                || leases.contains_key(&identifier)
            {
                return None;
            }
        }

        let packet_len = self.reserve_bytes(packet_data.len())?;

        let mut leases = self.waypoint_leases();
        // The registry may have filled, or the connection may have closed, while the packet was
        // being reserved. The close check is repeated here to narrow the unavoidable window
        // before the direct queue.
        if leases.len() >= MAX_WAYPOINT_LEASES_PER_CONNECTION
            || leases.contains_key(&identifier)
            || !self.accepts_waypoint_lease()
        {
            drop(leases);
            decrement_pending_bytes(&self.pending_bytes, packet_len);
            return None;
        }

        let queued = self.queue_outgoing(OutgoingPacket::normal(packet_data), packet_len);
        if queued {
            // Same critical section as the queue commit: an accepted track always has a record,
            // and no other lease operation can observe the identifier before this insert.
            leases.insert(identifier, generation);
        }
        queued.then_some(generation)
    }

    /// Callers hold [`Self::play_gate`].
    fn try_enqueue_waypoint_update(
        &self,
        packet_data: Bytes,
        identifier: Uuid,
        generation: u64,
    ) -> bool {
        if !self.accepts_waypoint_lease()
            || self.waypoint_leases().get(&identifier).copied() != Some(generation)
        {
            return false;
        }

        let Some(packet_len) = self.reserve_bytes(packet_data.len()) else {
            return false;
        };

        let leases = self.waypoint_leases();
        if leases.get(&identifier).copied() != Some(generation) || !self.accepts_waypoint_lease() {
            drop(leases);
            decrement_pending_bytes(&self.pending_bytes, packet_len);
            return false;
        }
        // The registry lock is held across the commit so a release cannot land between the check
        // and the queue. No callback runs on this path.
        self.queue_outgoing(OutgoingPacket::normal(packet_data), packet_len)
    }

    /// Removes this generation and queues its untrack under the same registry lock.
    ///
    /// Holding the lock across both steps keeps a later track that reuses the identifier after the
    /// untrack in queue order. A released generation never removes a newer record. Callers hold
    /// [`Self::play_gate`].
    fn release_waypoint_lease(
        &self,
        identifier: Uuid,
        generation: u64,
        packet_data: Option<Bytes>,
    ) -> bool {
        let mut leases = self.waypoint_leases();
        if leases.get(&identifier).copied() != Some(generation) {
            return false;
        }
        leases.remove(&identifier);

        if !self.accepts_waypoint_lease() {
            return false;
        }
        let Some(packet_data) = packet_data else {
            return false;
        };
        let Some(packet_len) = self.reserve_bytes(packet_data.len()) else {
            return false;
        };
        self.queue_outgoing(OutgoingPacket::normal(packet_data), packet_len)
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
        let client = test_client();
        let java = client.java().unwrap();
        let identifier = Uuid::new_v4();

        let old = WaypointLease::commit(&client, Bytes::from_static(&[0]), identifier)
            .expect("first lease");
        assert!(old.untrack());
        let new = WaypointLease::commit(&client, Bytes::from_static(&[0]), identifier)
            .expect("second lease with the same identifier");

        // The old handle no longer owns this identifier in the registry.
        drop(old);
        assert!(java.waypoint_leases().contains_key(&identifier));
        assert!(new.update(Bytes::from_static(&[1])));
        assert!(new.untrack());
        assert!(!java.waypoint_leases().contains_key(&identifier));
    }

    #[tokio::test]
    async fn reused_identifier_queues_untrack_before_the_new_track() {
        let mut java = test_java();
        let mut queue = java
            .outgoing_packet_queue_recv
            .take()
            .expect("test queue is not drained by a writer");
        let client = Arc::new(ClientPlatform::Java(java));
        let identifier = Uuid::new_v4();
        let old = WaypointLease::commit(&client, Bytes::from_static(&[1]), identifier)
            .expect("first lease");
        assert!(old.untrack());
        let new = WaypointLease::commit(&client, Bytes::from_static(&[2]), identifier)
            .expect("second lease with the same identifier");
        drop(old);

        assert_eq!(
            queued_data(queue.try_recv().expect("old track")),
            Bytes::from_static(&[1])
        );
        let untrack = queued_data(queue.try_recv().expect("old untrack"));
        assert_ne!(untrack, Bytes::from_static(&[1]));
        assert_ne!(untrack, Bytes::from_static(&[2]));
        assert_eq!(
            queued_data(queue.try_recv().expect("new track")),
            Bytes::from_static(&[2])
        );
        assert!(queue.try_recv().is_err());
        drop(new);
    }

    fn queued_data(packet: OutgoingPacket) -> Bytes {
        match packet {
            OutgoingPacket::Data { data, .. } => data,
            OutgoingPacket::Flush => panic!("lease operations never queue a flush"),
        }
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
}
