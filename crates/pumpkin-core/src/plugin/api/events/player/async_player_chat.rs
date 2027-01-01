use pumpkin_macros::{Event, cancellable};
use pumpkin_util::text::TextComponent;
use std::sync::Arc;

use super::PlayerEvent;
use crate::entity::player::Player;

/// Maximum UTF-8 byte length of one plain chat prefix or suffix.
pub const MAX_CHAT_DECORATION_BYTES: usize = 128;

/// Returns whether `text` is a bounded plain chat prefix or suffix.
#[must_use]
pub fn is_valid_chat_decoration_text(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_CHAT_DECORATION_BYTES
        && !text
            .chars()
            .any(|character| character.is_control() || character == '§')
}

/// Optional plain prefix and suffix attached to one chat event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatDecoration {
    prefix: Option<String>,
    suffix: Option<String>,
    format: TextComponent,
}

impl ChatDecoration {
    #[must_use]
    pub fn prefix(&self) -> Option<&str> {
        self.prefix.as_deref()
    }

    #[must_use]
    pub fn suffix(&self) -> Option<&str> {
        self.suffix.as_deref()
    }
}

/// An asynchronous event that occurs when a player sends a chat message.
#[cancellable]
#[derive(Event, Clone)]
#[event(writeback = "selective")]
pub struct AsyncPlayerChatEvent {
    /// The player sending the message.
    pub player: Arc<Player>,

    message: String,

    /// The formatted chat message.
    #[event(writable)]
    pub format: TextComponent,

    decoration: Option<ChatDecoration>,
}

impl AsyncPlayerChatEvent {
    /// Creates a new instance of `AsyncPlayerChatEvent`.
    #[must_use]
    pub const fn new(player: Arc<Player>, message: String, format: TextComponent) -> Self {
        Self {
            player,
            message,
            format,
            decoration: None,
            cancelled: false,
        }
    }

    /// The chat message content before chat formatting. Read-only.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Replaces the formatted component, invalidating any attached decoration
    /// when the format changes.
    pub fn set_format(&mut self, format: TextComponent) {
        if self.format != format {
            self.decoration = None;
        }
        self.format = format;
    }

    /// Attaches optional plain prefix and suffix text to this event. Passing
    /// neither clears the decoration.
    pub fn set_chat_decoration(&mut self, prefix: Option<String>, suffix: Option<String>) {
        if prefix.is_none() && suffix.is_none() {
            self.decoration = None;
            return;
        }
        self.decoration = Some(ChatDecoration {
            prefix,
            suffix,
            format: self.format.clone(),
        });
    }

    /// The attached decoration, only while it still matches the event format.
    #[must_use]
    pub fn chat_decoration(&self) -> Option<&ChatDecoration> {
        self.decoration
            .as_ref()
            .filter(|decoration| decoration.format == self.format)
    }
}

impl PlayerEvent for AsyncPlayerChatEvent {
    fn get_player(&self) -> &Arc<Player> {
        &self.player
    }
}
