//! Runtime-only registration of declarative remove-on-interaction rules.
//!
//! [`register_rule`] takes a [`RemoveOnInteractionRule`] naming a vanilla item
//! registry key and an optional named vanilla base potion
//! ([`crate::host::potions::PotionType`]). Rules are additive, in memory only,
//! and indexed by exact item key and optional base potion. Registering a rule is
//! synchronous, validates the whole rule before changing the registry, and runs
//! no guest callback. It does not remove, scan, mutate, or cancel anything.
//! In this increment the Java writable-book edit/sign packet route consults
//! registered rules in the Java player's current dimension: it validates the
//! packet's exact source slot (hotbar or off-hand), snapshots that slot, and
//! atomically removes only that validated snapshot's writable-book stack when a
//! rule matches. Rules registered through this canonical interface keep the
//! Overworld-only default scope and so apply only in the Overworld; an explicit
//! dimension scope registered through
//! [`crate::remove_on_interaction_rules_with_dimension_scope`] can apply in another
//! dimension the player is in. Only Java players are matched; Bedrock and
//! simulated players are never matched. The snapshot's storage identity,
//! equipment mapping, mutation generation, and stack contents are verified under
//! the same slot lock as the rule match and removal; a changed slot is a
//! conflict that removes nothing and resynchronizes the exact slot instead of
//! deleting a replacement stack. Removal runs before firing the edit event; a
//! removed stack is replaced with an empty stack (discarding all stack data,
//! including bundle contents), only that exact slot is synchronized afterwards
//! after the registry and inventory locks are released, and the edit is
//! cancelled. No inventory scan or host-side item list is involved. Other
//! interaction routes are not covered, and when no rule matches the edit/sign
//! event and replacement proceed as before, with the replacement committed only
//! while the pre-event slot snapshot's storage identity, generation, and stack
//! remain unchanged under the slot lock so callback changes are never
//! overwritten.
//!
//! Matching semantics mirror item deny rules: a rule without a base potion
//! matches any stack with that exact item key, while a rule naming a vanilla base
//! potion matches only a stack whose effective named vanilla base potion is that
//! potion (custom-effect contents without a named potion id do not match). If a
//! named-potion rule that applies in the player's current dimension could apply
//! to a stack whose stored potion contents cannot be inspected, matching fails
//! closed and preserves the stack instead of guessing. Empty stacks never match.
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
