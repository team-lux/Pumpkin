//! Opt-in registration of declarative item deny rules with an explicit dimension
//! scope.
//!
//! Enable the `rule-dimension-scope` feature to target the opt-in
//! `plugin-with-rule-dimension-scope` world. [`register_rule`] takes a
//! [`DenyRule`] from [`crate::deny_rules`] plus a [`RuleDimensionScope`]:
//! `overworld` applies only in the Overworld and `all-dimensions` applies in
//! every dimension. The canonical `plugin` world and [`crate::deny_rules`] are
//! unchanged, including the Overworld-only default of
//! [`crate::deny_rules::register_rule`].
//!
//! Registration shares the canonical deny-rule registry, plugin-store owner,
//! per-store and server limits, validation, and canonical
//! [`DenyRuleRegistration`] handle with [`crate::deny_rules`]. Dropping the
//! returned handle removes only that registration, and tearing down the plugin
//! store removes retained registrations too. Registration is synchronous,
//! validates the whole rule before changing the registry, and runs no guest
//! callback.
//!
//! A scoped guest requires a host that provides the separate scoped interfaces;
//! older hosts that only provide the canonical `plugin` world reject the opt-in
//! world. This increment supports the opt-in world for Wasm guests only; native
//! WIT guests stay on the canonical `plugin` world. The item-use, crafting
//! output, direct player pickup, and brewing stand output guards honor the
//! rule's dimension scope, so an `all-dimensions` rule applies in every
//! dimension and an `overworld` rule applies only in the Overworld. The item-use
//! guard includes the Java entry and post-consume checks and the potion-only
//! post-interact, active-use, throw, and water-to-mud routes, and still excludes
//! Bedrock and simulated players. The crafting output guard covers Java player
//! crafting outputs and still excludes Bedrock and simulated players. The pickup
//! guard covers direct Java player pickup of an item entity's top-level stack
//! and still excludes Bedrock and simulated players. The login carried-item
//! cleanup guard remains Java Overworld scoped and matches rules whose dimension
//! scope includes the Overworld, so an `all-dimensions` rule also applies at
//! that guard in the Overworld, but no other dimension is enforced there.

pub use crate::wit::pumpkin::plugin::deny_rules_with_dimension_scope::{
    DenyRule, DenyRuleRegistration, RuleDimensionScope, register_rule,
};
