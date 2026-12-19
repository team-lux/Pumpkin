//! Opt-in registration of declarative remove-on-interaction rules with an
//! explicit dimension scope.
//!
//! Enable the `rule-dimension-scope` feature to target the opt-in
//! `plugin-with-rule-dimension-scope` world. [`register_rule`] takes a
//! [`RemoveOnInteractionRule`] from
//! [`crate::remove_on_interaction_rules`] plus a [`RuleDimensionScope`]:
//! `overworld` applies only in the Overworld and `all-dimensions` applies in
//! every dimension. The canonical `plugin` world and
//! [`crate::remove_on_interaction_rules`] are unchanged, including the
//! Overworld-only default of [`crate::remove_on_interaction_rules::register_rule`].
//!
//! Registration shares the canonical remove-on-interaction registry,
//! plugin-store owner, per-store and server limits, validation, and canonical
//! [`RemoveOnInteractionRuleRegistration`] handle with
//! [`crate::remove_on_interaction_rules`]. Dropping the returned handle removes
//! only that registration, and tearing down the plugin store removes retained
//! registrations too. Registration is synchronous, validates the whole rule
//! before changing the registry, and runs no guest callback.
//!
//! A scoped guest requires a host that provides the separate scoped interfaces;
//! older hosts that only provide the canonical `plugin` world reject the opt-in
//! world. This increment supports the opt-in world for Wasm guests only; native
//! WIT guests stay on the canonical `plugin` world. The Java writable-book
//! edit/sign and use-item packet routes honor the rule's dimension scope in the
//! Java player's current dimension, so an `overworld` rule applies only in the
//! Overworld and an `all-dimensions` rule applies in every dimension. Only Java
//! players are matched; Bedrock and simulated players are never matched. Other
//! routes remain unchanged.

pub use crate::wit::pumpkin::plugin::remove_on_interaction_rules_with_dimension_scope::{
    RemoveOnInteractionRule, RemoveOnInteractionRuleRegistration, RuleDimensionScope, register_rule,
};
