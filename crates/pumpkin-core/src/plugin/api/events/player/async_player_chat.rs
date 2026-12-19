use pumpkin_macros::{Event, cancellable};
use pumpkin_util::text::TextComponent;
use std::sync::Arc;

use super::PlayerEvent;
use crate::entity::player::Player;

/// An asynchronous event that occurs when a player sends a chat message.
#[cancellable]
#[derive(Event, Clone)]
pub struct AsyncPlayerChatEvent {
    /// The player sending the message.
    pub player: Arc<Player>,

    message: String,

    /// The formatted chat message.
    pub format: TextComponent,
}

impl AsyncPlayerChatEvent {
    /// Creates a new instance of `AsyncPlayerChatEvent`.
    #[must_use]
    pub const fn new(player: Arc<Player>, message: String, format: TextComponent) -> Self {
        Self {
            player,
            message,
            format,
            cancelled: false,
        }
    }

    /// The chat message content before chat formatting. Read-only.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl PlayerEvent for AsyncPlayerChatEvent {
    fn get_player(&self) -> &Arc<Player> {
        &self.player
    }
}
