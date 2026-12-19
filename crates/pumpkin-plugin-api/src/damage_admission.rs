//! Opt-in damage-admission export.
//!
//! Enable the `damage-admission` feature and implement
//! [`Plugin::admit_damage`](crate::Plugin::admit_damage) to export the
//! `admit-damage` function. The canonical plugin world is unchanged; guests
//! built without the feature do not export it.
//!
//! The v0.2 host detects this export only for Wasm guests in this increment.
//! Native guests stay on the canonical world.
//!
//! Returning `false` refuses the hit, like a cancelled damage event. Returning
//! `true` reports success to the caller while skipping the native target effects;
//! caller-side success effects still run.

pub use crate::DamageType;
pub use crate::wit::pumpkin::plugin::uuid::Uuid;

/// One hit aimed at a registered living non-player target.
#[derive(Clone, Debug)]
pub struct DamageRequest {
    /// Name of the world containing the target.
    pub world_name: String,
    /// Dimension of the world containing the target.
    pub dimension: String,
    /// Runtime entity ID of the target.
    pub target_id: i32,
    /// Resolved attacking player, when the host could attribute the hit.
    pub attacker: Option<Uuid>,
    /// Damage after the damage events edited it, before native target armor,
    /// cooldown, and effects.
    pub damage: f32,
    /// Damage type the host attributes the hit to.
    pub damage_type: DamageType,
}
