//! Runtime-only registration of declarative item deny rules.
//!
//! [`register_rule`] takes a [`DenyRule`] naming a vanilla item registry key,
//! an optional named vanilla base potion, and one or more action labels
//! ([`DenyAction`]). Rules are additive, in memory only, and indexed by item key
//! and optional base potion. Registering a rule itself does not deny, remove,
//! scan, or change anything. The host consults registered rules locally, with no
//! guest callback, for five actions only: `Use` only for Java Overworld players
//! using the three vanilla potion item types (`potion`, `splash_potion`,
//! `lingering_potion`) at item-use entry, authoritative active-drink completion,
//! splash/lingering throw, and potion-specific use-on-block behavior after
//! ordinary block interaction; `Craft` on Java Overworld player crafting
//! outputs; `PlayerPickup` on direct Java Overworld item pickup; `Brew` on
//! Overworld brewing stand outputs; and `LoginCleanup` on Java player login
//! carried-item cleanup in the Overworld. Other item types and item-use routes,
//! and other routes such as dispensers, creative slots, and continuous
//! inventory scanning are not covered. Pickup matches only the item entity's
//! top-level stack and does not scan nested containers. Player-facing guards
//! never cover Bedrock or simulated players or other dimensions; the brew guard
//! does not cover other dimensions. Each action decision is evaluated at one
//! point in time; a rule registered after that decision may apply to the next
//! action, and a read guard is not held across a plugin callback. The existing
//! opt-in banned-potion login and brewing guards and the legacy hardcoded
//! banned-potion use guard remain separate and unchanged.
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
