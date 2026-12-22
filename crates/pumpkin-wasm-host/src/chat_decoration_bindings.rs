//! Host bindings for the opt-in chat decoration interface.
//!
//! This interface is imported only by the opt-in guest worlds and is linked
//! alongside the canonical `plugin` world. The canonical world, its generated
//! bindings, and the native WIT ABI do not import or require it.

wasmtime::component::bindgen!({
    path: "../pumpkin-plugin-wit/v0.2",
    interfaces: "
        import pumpkin:plugin/chat-decoration@0.2.1;
    ",
    with: {
        "pumpkin:plugin/event@0.2.1": crate::pumpkin::plugin::event,
    },
    imports: { default: trappable },
});
