//! Stored host Tab list state getters for the opt-in Wasm interface.
//!
//! Each getter reads the player's existing stored atomics: order, latency, and
//! listed. They return the value currently stored on the host, not a guarantee
//! that every client has received or applied it; the host setters store before
//! broadcasting, concurrent broadcasts are not serialized, and readers and
//! writers use relaxed atomics.

use std::sync::atomic::Ordering;

use wasmtime::component::Resource;

use crate::{
    player_tab_state_bindings::pumpkin::plugin::player_tab_state::Host,
    pumpkin::plugin::player::Player, state::PluginHostState,
};

impl Host for PluginHostState {
    fn get_tab_list_order(&mut self, player: Resource<Player>) -> wasmtime::Result<i32> {
        let player = self.get(&player)?;
        Ok(player.tab_list_order.load(Ordering::Relaxed))
    }

    fn get_tab_list_latency(&mut self, player: Resource<Player>) -> wasmtime::Result<i32> {
        let player = self.get(&player)?;
        Ok(player.tab_list_latency.load(Ordering::Relaxed))
    }

    fn get_tab_list_listed(&mut self, player: Resource<Player>) -> wasmtime::Result<bool> {
        let player = self.get(&player)?;
        Ok(player.tab_list_listed.load(Ordering::Relaxed))
    }
}
