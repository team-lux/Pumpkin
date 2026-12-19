//! Runtime-only registration of declarative item deny rules.
//!
//! [`register_rule`] takes a [`DenyRule`] naming a vanilla item registry key,
//! an optional named vanilla base potion, and one or more action labels
//! ([`DenyAction`]). Rules are additive, in memory only, and indexed by item key
//! and optional base potion. Registering a rule itself does not deny, remove,
//! scan, or change anything. The host consults registered rules locally, with no
//! guest callback, for five actions only: `Use` for Java players in each
//! dimension the rule's dimension scope includes (rules registered through this
//! interface default to Overworld-only) at right-click item-use entry and after
//! `PlayerItemConsumeEvent` before item preparation, for any item type: entry
//! checks the held stack, and the post-consume boundary checks captured and
//! current hand stacks and resyncs the hand when denied. For the three vanilla
//! potion item types (`potion`, `splash_potion`, `lingering_potion`), `Use` is
//! also enforced in the same dimension scope at the
//! post-`PlayerInteractEvent` boundary before item use (clearing the active hand
//! and resyncing the hand), at active-use ticks and authoritative active-drink
//! completion (cancelling and resyncing a denied active drink after a rule
//! change), on splash and lingering throws before spawning or decrementing, and
//! for potion-specific water-to-mud use-on-block behavior after ordinary block
//! interaction. `Craft` on Java player crafting outputs in each dimension the
//! rule's dimension scope includes; `PlayerPickup` on direct Java player item
//! pickup in each dimension the rule's dimension scope includes; `Brew` on
//! brewing stand outputs in each dimension the rule's dimension scope includes,
//! with rules registered through this interface using the Overworld-only
//! default; and `LoginCleanup` on Java player login carried-item cleanup in the
//! Overworld.
//! Generic `Use` is partial: for non-potion items,
//! rule changes or hand mutations during `PlayerFishEvent` or
//! `PlayerInteractEvent` are not rechecked before item use. Other item-use routes
//! are not covered, including use-on-block for other items, use-on-entity,
//! active-use ticks and completion for non-potion items, attacks, book editing,
//! and bundle active-use or selection interactions. Other routes such as
//! dispensers, creative slots, and continuous inventory scanning are not covered.
//! Right-click entry denial stops server-side item use handling; client-local
//! effects such as a writable book UI and edit-book packets are not covered.
//! Pickup matches only the item entity's top-level stack and does not scan
//! nested containers. Player-facing guards never cover Bedrock or simulated
//! players. The `Use`, `Craft`, `PlayerPickup`, and `Brew` guards honor a rule's
//! explicit dimension scope, including `all-dimensions`, while rules registered
//! through this interface default to Overworld-only and the `LoginCleanup`
//! guard remains Java Overworld-only.
//! Each action decision is evaluated at one point in time; a rule registered
//! after that decision may apply to a later check or the next action, and a read
//! guard is not held across a plugin callback. The existing opt-in banned-potion
//! login and brewing guards and the legacy hardcoded banned-potion use guard
//! remain separate and unchanged.
//!
//! Registration is synchronous and validates the complete rule before changing
//! the registry: the item key must be a known vanilla item key of at most 128
//! UTF-8 bytes (plain or `minecraft:`-prefixed), and the action list must be
//! non-empty, duplicate-free, and at most five entries. Each plugin store may
//! hold at most 256 live registrations, and the server registry holds at most
//! 4096. Keep the returned [`DenyRuleRegistration`] alive while the rule should
//! remain registered; dropping it removes only that registration, and tearing
//! down the plugin store removes retained registrations too.

pub use crate::wit::pumpkin::plugin::deny_rules::{
    DenyAction, DenyRule, DenyRuleRegistration, register_rule,
};
