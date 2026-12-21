//! Per-player custom-scoreboard presence getter for the opt-in Wasm interface.
//!
//! `has_custom_scoreboard` reads the existing
//! `Player::custom_scoreboard: Mutex<Option<CustomScoreboard>>` option under
//! that mutex. It returns true for `Some(_)` in either edition, including an
//! active custom board with no objectives or teams, and never creates a board
//! or counts objectives or teams. The result is a point-in-time option check
//! that can change under concurrent scoreboard updates; there is no separate
//! cache or lock.

use wasmtime::component::Resource;

use crate::{
    LockIgnorePoison,
    player_scoreboard_state_bindings::pumpkin::plugin::player_scoreboard_state::Host,
    pumpkin::plugin::player::Player, state::PluginHostState,
};

impl Host for PluginHostState {
    fn has_custom_scoreboard(&mut self, player: Resource<Player>) -> wasmtime::Result<bool> {
        let player = self.get(&player)?;
        Ok(player.custom_scoreboard.lock_ignore_poison().is_some())
    }
}
