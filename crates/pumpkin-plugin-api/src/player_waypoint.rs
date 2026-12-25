//! Java tracked-waypoint sends and host-owned waypoint leases.
//!
//! [`try_send_waypoint`] is the stateless send for guests that already own a waypoint identity and
//! want the normal translation and `PacketSentEvent` processing. [`track_waypoint`] is the lease
//! path with a host-generated identity; [`track_waypoint_with_id`] is the narrow stable-identity
//! lease path where the guest supplies a non-nil identifier. Both lease paths record the
//! requesting store owner and a new generation with the queued track packet and return a
//! [`WaypointLease`] for updates and release. Lease packets bypass `PacketSentEvent`, so the
//! owned identity cannot be rewritten, cancelled, or injected by a packet handler. Use
//! `try_send_waypoint` when a packet must be observed or processed by handlers.
//!
//! Acceptance is not delivery. In both paths, bytes can still be lost if the connection closes or
//! the process stops before the writer flushes them; there is no retry or acknowledgement. A lease
//! is not persisted and does not survive a reconnect.
//!
//! The lease path targets Java play connections on protocol versions that have the
//! tracked-waypoint packet (1.21.6 and newer). Tracking returns an error for older connections,
//! and an existing lease refuses updates and release sends once that connection leaves the play
//! state. Colliding active, pending-cleanup, or stateless-waypoint
//! identifiers on the same connection are refused, and generic or raw player sends targeting a
//! leased or pending identifier are refused or dropped. Generic stateless Track/Update packets
//! pre-reserve ownership of their identifier (up to 1024 per connection) until a stateless Untrack,
//! with the final state applied only when the writer commits or rolls back the packet's actual
//! output; lease admission rejects a collision with an in-flight or committed stateless waypoint.
//! Waypoint extras added by `PacketSentEvent` handlers pass the same identity checks and bounded
//! transition pre-reservation as generic sends; malformed, conflicting, or over-bound extras are
//! dropped, and an accepted extra's transition commits or rolls back with its output. Untracking
//! when the outbound queue is full still releases the handle and keeps a bounded pending untrack
//! retried when the outbound writer releases capacity or another send path runs; the identifier
//! remains reserved until the writer commits the untrack output or drops it, and delivery remains
//! best effort and not promised.
//!
//! Cancellation is not a prompt release in the retained case. Synthetic component tests show
//! Wasmtime can retain the returned own resource when a guest call is cancelled before the handle
//! is held. The exact production WIT handoff is not verified; if the resource is retained, cleanup
//! waits for store teardown, and if it is not, normal resource drop performs cleanup. Dropping a
//! handle the guest received and explicit `untrack` are the prompt paths. The host registry is
//! bounded by configured limits: by default 64 active-or-pending leases per connection and a
//! capped 256 retained lease resources per plugin store. Positive server or per-plugin
//! configuration overrides those defaults; connection values are clamped to the supported maximum
//! of 1024, and store overrides are trusted operator choices. Reaching the connection bound
//! returns a connection-limit error, reaching the store bound returns a store-limit error before
//! any lease or queue commit is created, and exceeding the 1024 bounded in-flight waypoint
//! transitions returns a retryable transition-limit error after queued packets drain.
//!
//! Closing a connection does not clear records immediately and is not a barrier with the direct
//! queue; a lease operation that passed the close check can still queue one packet.

pub use crate::java_packets::{CWaypoint, WaypointIcon, WaypointTarget};
pub use crate::wit::pumpkin::plugin::player_waypoint::{
    WaypointLease, track_waypoint, track_waypoint_with_id, try_send_waypoint,
};
