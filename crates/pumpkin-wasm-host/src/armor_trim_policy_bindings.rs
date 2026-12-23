//! Bindings for the opt-in armor trim policy interface.
#![allow(clippy::empty_enums)]

wasmtime::component::bindgen!({
    path: "../pumpkin-plugin-wit/v0.2",
    interfaces: "
        import pumpkin:plugin/armor-trim-policy@0.2.1;
    ",
    with: {
        "pumpkin:plugin/player@0.2.1": crate::pumpkin::plugin::player,
    },
    imports: { default: trappable },
});
