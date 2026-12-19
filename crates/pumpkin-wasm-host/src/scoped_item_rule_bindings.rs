//! Host bindings for the opt-in dimension-scoped item-rule interfaces.
//!
//! These interfaces are imported only by the opt-in guest worlds and are linked
//! alongside the canonical `plugin` world. The canonical world, its generated
//! bindings, and its WIT metadata do not import or require them.

wasmtime::component::bindgen!({
    path: "../pumpkin-plugin-wit/v0.2",
    interfaces: "
        import pumpkin:plugin/deny-rules-with-dimension-scope@0.2.0;
        import pumpkin:plugin/remove-on-interaction-rules-with-dimension-scope@0.2.0;
    ",
    with: {
        "pumpkin:plugin/deny-rules@0.2.0": crate::pumpkin::plugin::deny_rules,
        "pumpkin:plugin/remove-on-interaction-rules@0.2.0": crate::pumpkin::plugin::remove_on_interaction_rules,
    },
    imports: { default: trappable },
});
