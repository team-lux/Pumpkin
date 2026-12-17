//! Runtime-only registration of declarative item deny rules.
//!
//! [`register_rule`] takes a [`DenyRule`] naming a vanilla item registry key,
//! an optional named vanilla base potion, and one or more action labels
//! ([`DenyAction`]). Rules are additive, in memory only, and indexed by item key
//! and optional base potion. The host consults them locally, with no guest
//! callback, for Java player login carried-item cleanup (`LoginCleanup`) in the
//! Overworld only. Other action labels are data only; Bedrock players, simulated
//! players, other dimensions, and continuous inventory scanning are not covered.
//! The existing opt-in banned-potion login guard remains separate and unchanged.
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
