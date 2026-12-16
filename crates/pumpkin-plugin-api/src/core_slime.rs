//! Preparing and publishing the disposable slime that gives a structure core its hitbox.
//!
//! `prepare` creates one dedicated, inert core slime centered on a position, registers
//! it as a damage target, and returns a handle without adding it to the world. Bind
//! `CoreBody::get_id` first, then call `CoreBody::publish` to make the body visible:
//! the host routes accepted hits to the guest's `damage-admission` export. The host
//! fixes the entity type, the 7.02-block cubic hitbox, and all behavior; no generic
//! entity can be spawned through this interface, and the body is never persisted.
//!
//! Only the Overworld is supported, and the full hitbox extent must fit the world's
//! build height and coordinate limit. This requires the opted-in Wasm world and its
//! `damage-admission` export; a canonical guest is refused up front. The hitbox is a
//! Java-edition attack target; it is invisible, and a mixed Java/Bedrock server is not
//! refused.
//!
//! Keep the returned `CoreBody` alive for as long as the core exists. Dropping it
//! before publication releases the registration and discards the body; dropping it
//! after publication removes the exact slime and releases the registration, and
//! tearing down the plugin store does both too, for example after a trap. A failed
//! `publish` releases the prepared body, so prepare a replacement.
//! `CoreBody::is_published` reports whether publication completed, and
//! `CoreBody::is_alive` reports whether the exact slime is still present, so a body
//! removed by a chunk unload can be detected and rebuilt.

pub use crate::wit::pumpkin::plugin::core_slime::{CoreBody, prepare};
