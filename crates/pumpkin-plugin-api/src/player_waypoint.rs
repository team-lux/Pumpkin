//! Java tracked-waypoint sends and host-owned waypoint leases.
//!
//! [`try_send_waypoint`] is the stateless send for guests that already own a waypoint identity and
//! want the normal translation and `PacketSentEvent` processing. [`track_waypoint`] is the opt-in
//! lease path: the host assigns the identity, records it with the queued track packet, and returns
//! a [`WaypointLease`] for updates and release. Lease packets bypass `PacketSentEvent`, so the
//! host-assigned identity cannot be rewritten, cancelled, or injected by a packet handler. Use
//! `try_send_waypoint` when a packet must be observed or processed by handlers.
//!
//! Acceptance is not delivery. In both paths, bytes can still be lost if the connection closes or
//! the process stops before the writer flushes them; there is no retry or acknowledgement. A lease
//! is not persisted and does not survive a reconnect.
//!
//! The lease path currently targets current-version Java play connections only. Tracking returns
//! an error for any other connection, and an existing lease refuses updates and release sends once
//! that connection leaves the play state.
//!
//! Cancellation is not a prompt release in the retained case. Synthetic component tests show
//! Wasmtime can retain the returned own resource when a guest call is cancelled before the handle
//! is held. The exact production WIT handoff is not verified; if the resource is retained, cleanup
//! waits for store teardown, and if it is not, normal resource drop performs cleanup. Dropping a
//! handle the guest received and explicit `untrack` are the prompt paths. The host registry is
//! bounded at 64 leases per connection, and at most 256 lease resources may be retained per
//! plugin store, so repeated cancellation and reconnects cannot grow it without limit.
//!
//! Closing a connection does not clear records immediately and is not a barrier with the direct
//! queue; a lease operation that passed the close check can still queue one packet.

pub use crate::java_packets::{CWaypoint, WaypointIcon, WaypointTarget};
pub use crate::wit::pumpkin::plugin::player_waypoint::{
    WaypointLease, track_waypoint, try_send_waypoint,
};
