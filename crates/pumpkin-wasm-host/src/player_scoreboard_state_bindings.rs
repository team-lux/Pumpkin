//! Host bindings for the opt-in custom-scoreboard presence interface.
//!
//! This interface is imported only by the opt-in guest worlds and is linked
//! alongside the canonical `plugin` world. The canonical world, the published
//! Tab state interface, and the native WIT ABI do not import or require it.

wasmtime::component::bindgen!({
    path: "../pumpkin-plugin-wit/v0.2",
    interfaces: "
        import pumpkin:plugin/player-scoreboard-state@0.2.1;
    ",
    with: {
        "pumpkin:plugin/player@0.2.1": crate::pumpkin::plugin::player,
    },
    imports: { default: trappable },
});
