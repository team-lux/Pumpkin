//! Host-owned transient glow leases for players and entities.
//!
//! [`acquire_glow_lease`] returns a [`GlowLease`] handle for one entity (for a player, use
//! `player.as_entity()`). While held, the entity glows through its normal glowing metadata flag.
//! The lease is independent of the persistent `Glowing` NBT tag and the Glowing status effect:
//! releasing it never clears either source, and those sources keep the entity glowing when the
//! lease ends.
//!
//! Leases can overlap on the same entity, including across plugin stores. Each handle releases
//! only its own lease, and the entity stays glowing until the last lease ends. Lease state is not
//! saved in entity NBT; saving while only a lease is active does not write `Glowing`, and a
//! reloaded entity starts without leases.
//!
//! Entity removal clears its leases, covering player disconnects and chunk or world unloads;
//! tearing down the plugin store drops retained handles and releases their leases too. Each
//! store has a bounded retained-lease quota, defaulting to 256 resources and configurable with
//! `plugins.glow_leases_per_store` or a per-plugin `glow_leases_per_store` override. The quota
//! slot is reserved before a lease or handle is allocated and released when the handle drops or
//! the store tears down. Dropping the handle releases the lease. Acquisition is synchronous, so
//! cancellation cannot leave a partially acquired lease; an error means the entity was already
//! removed or the store quota was reached, and nothing changed.

pub use crate::wit::pumpkin::plugin::entity_glow::{GlowLease, acquire_glow_lease};
