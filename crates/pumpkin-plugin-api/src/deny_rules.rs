//! Runtime-only registration of declarative item deny rules.
//!
//! [`register_rule`] takes a [`DenyRule`] naming a vanilla item registry key,
//! an optional named vanilla base potion, and one or more action labels
//! ([`DenyAction`]). Rules are additive, in memory only, and indexed by item key
//! and optional base potion. Registering a rule itself does not deny, remove,
//! scan, or change anything. The host consults registered rules locally, with no
//! guest callback, for four actions only: `Craft` on Java Overworld player
//! crafting outputs, `PlayerPickup` on direct Java Overworld item pickup,
//! `Brew` on Overworld brewing stand outputs, and `LoginCleanup` on Java player
//! login carried-item cleanup in the Overworld. Other action labels (including
//! item use and use on block) and other routes such as dispensers, creative
//! slots, and continuous inventory scanning are not covered. Pickup matches only
//! the item entity's top-level stack and does not scan nested containers.
//! Player-facing guards never cover Bedrock or simulated players or other
//! dimensions; the brew guard does not cover other dimensions. The existing
//! opt-in banned-potion login and brewing guards remain separate and unchanged.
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
