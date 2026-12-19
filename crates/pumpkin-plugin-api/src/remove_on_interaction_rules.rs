//! Runtime-only registration of declarative remove-on-interaction rules.
//!
//! [`register_rule`] takes a [`RemoveOnInteractionRule`] naming a vanilla item
//! registry key and an optional named vanilla base potion
//! ([`crate::host::potions::PotionType`]). Rules are additive, in memory only,
//! and indexed by exact item key and optional base potion. Registering a rule is
//! synchronous, validates the whole rule before changing the registry, and runs
//! no guest callback. It does not remove, scan, mutate, or cancel anything.
//! In this increment Java packet routes consult registered rules in the Java
//! player's current dimension: the writable-book edit/sign route, the use-item
//! packet route (right-click air/item use), the use-item-on packet route
//! (right-click block use with the packet hand), the interact packet route
//! (entity Interact/InteractAt with the packet hand, Attack with the selected
//! main hand), the attack packet route (selected main hand), started and
//! finished digging (selected main hand), and spear jab (selected main hand).
//! The writable-book
//! route validates the packet's exact source slot (hotbar or off-hand),
//! snapshots that slot, and atomically removes only that validated snapshot's
//! writable-book stack when a rule matches. Removal runs before firing the edit
//! event and cancels the edit. The use-item packet route resolves the exact
//! entry hand slot once (selected hotbar slot or fixed off-hand slot), snapshots
//! it, and atomically removes only that validated snapshot's whole stack when a
//! rule matches; removal runs before the existing banned-potion and deny guards,
//! consume/interact callbacks, statistics, active-hand preparation, and item
//! effects, cancels any active hand use owned by that exact removed snapshot
//! state, synchronizes only that exact slot, and stops the interaction. The
//! other routes take an exact hand snapshot, validate target reach and hand
//! where the packet carries them, remove before their interaction callbacks,
//! statistics, or effects, synchronize only that exact slot, and cancel the
//! click; use-item-on also resynchronizes the clicked and adjacent blocks, and
//! started and finished digging resynchronize the clicked block, acknowledge the
//! sequence, and clear active normal and delayed mining with stop break
//! animations and resynchronized stopped target blocks; finished digging
//! validates its block, break speed, and mining rules, and the current target
//! outside creative, before removal, so creative finished digging cannot break
//! while holding a matched stack. A one-shot cancelled-position marker also
//! rejects the next matching creative finish for the cancelled world position
//! without changing ordinary creative digging. Guards add no game-mode gate,
//! so creative and
//! spectator paths that
//! reach the interaction are covered; existing spectator menu and camera paths
//! are guarded before they run, while handlers that already return early for
//! spectators before validation (attack packet and spear jab) keep that no-op.
//! Cancelling does not swing the hand, open a screen, or transfer items; arm-swing
//! animation packets, inventory and container clicks or transfers, creative slot
//! changes, dropping, pickup, crafting, sign editing, bundle selection, and
//! mid-active-use transitions remain uncovered. Rules registered through this
//! canonical interface keep the Overworld-only default scope and so apply only
//! in the Overworld; an explicit dimension scope registered through
//! [`crate::remove_on_interaction_rules_with_dimension_scope`] can apply in
//! another dimension the player is in. Only Java players are matched; Bedrock
//! and simulated players are never matched. In every route the snapshot's
//! storage identity, equipment mapping, mutation generation, and stack contents
//! are verified under the same slot lock as the rule match and removal; a
//! changed slot is a conflict that removes nothing, stops that interaction, and
//! resynchronizes the exact slot instead of deleting a replacement stack, and a
//! later selected-slot change cannot redirect removal or synchronization.
//! Removed stacks are replaced with an empty stack (discarding all stack data,
//! including bundle contents), with no guest callback or client synchronization
//! under the registry, active-use, or inventory locks; only that exact slot is
//! synchronized afterwards. No inventory scan or host-side item list is
//! involved. When no rule matches, existing behavior proceeds as before, with
//! the edit/sign replacement committed only while the pre-event slot snapshot's
//! storage identity, generation, and stack remain unchanged under the slot lock
//! so callback changes are never overwritten.
//!
//! Matching semantics mirror item deny rules: a rule without a base potion
//! matches any stack with that exact item key, while a rule naming a vanilla base
//! potion matches only a stack whose effective named vanilla base potion is that
//! potion (custom-effect contents without a named potion id do not match). If a
//! named-potion rule that applies in the player's current dimension could apply
//! to a stack whose stored potion contents cannot be inspected, the stack is
//! preserved rather than guessed at or deleted, and the covered routes proceed
//! with the interaction as if no rule matched. Empty stacks never match.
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
