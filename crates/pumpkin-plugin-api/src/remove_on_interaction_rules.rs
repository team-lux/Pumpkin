//! Runtime-only registration of declarative remove-on-interaction rules.
//!
//! [`register_rule`] takes a [`RemoveOnInteractionRule`] naming a vanilla item
//! registry key and an optional named vanilla base potion
//! ([`crate::host::potions::PotionType`]). Rules are additive, in memory only,
//! and indexed by exact item key and optional base potion. Registering a rule is
//! synchronous, validates the whole rule before changing the registry, and runs
//! no guest callback. It does not remove, scan, mutate, or cancel anything, and
//! no interaction handler consults the registry in this increment, so a
//! registered rule has no gameplay effect yet.
//!
//! Matching semantics mirror item deny rules: a rule without a base potion
//! matches any stack with that exact item key, while a rule naming a vanilla base
//! potion matches only a stack whose effective named vanilla base potion is that
//! potion (custom-effect contents without a named potion id do not match). If a
//! named-potion rule could apply to a stack whose stored potion contents cannot
//! be inspected, matching fails closed and preserves the stack instead of
//! guessing. Empty stacks never match.
//!
//! A future interaction handler is expected to scope removal to Java players in
//! the Overworld, pass an exact inventory slot without resolving the selected
//! hotbar slot, inspect and remove atomically under the appropriate inventory
//! lock with no guest callback or client synchronization inside that lock,
//! replace a matched slot with an empty stack (discarding all stack data,
//! including bundle contents), and leave unrelated slots untouched. No such
//! handler exists in this increment. Existing item deny-rule and entity spawn
//! deny-rule registries are separate and unchanged.
//!
//! The item key must be a known vanilla item key of at most 128 UTF-8 bytes
//! (plain or `minecraft:`-prefixed); unknown items are rejected. Each plugin
//! store may hold at most 256 live registrations, and the server registry holds
//! at most 4096. Keep the returned [`RemoveOnInteractionRuleRegistration`] alive
//! while the rule should remain registered; dropping it removes only that
//! registration, and tearing down the plugin store removes retained
//! registrations too.

pub use crate::wit::pumpkin::plugin::remove_on_interaction_rules::{
    RemoveOnInteractionRule, RemoveOnInteractionRuleRegistration, register_rule,
};
