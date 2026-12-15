//! Host-originated mailbox notifications for public chat and dispatched commands.
//!
//! The host posts JSON envelopes with sender [`crate::plugin::mailbox::HOST_SENDER`]
//! and no trailing newline. The exact version 1 contract is:
//!
//! - `{"v":1,"op":"global_chat","id":"<uuid>","name":"<name>","message":"<message>"}`
//! - `{"v":1,"op":"command_dispatched","source":"player","id":"<uuid>","name":"<name>","command":"<summary>"}`
//! - `{"v":1,"op":"command_dispatched","source":"console","command":"<summary>"}`
//! - `{"v":1,"op":"player_join","id":"<uuid>","name":"<name>","timestamp_ms":<u64>}`
//!
//! `timestamp_ms` is the checked UTC Unix-epoch millisecond time when the join
//! notice is published. It is wall-clock time, not a shared monotonic clock;
//! consumers coalescing intervals must tolerate clock steps.
//!
//! `command` is the root token only, followed by ` [arguments omitted]` when the
//! dispatched text had further tokens. Envelopes are UTF-8 JSON of at most
//! 2,047 bytes.

use serde::Serialize;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

use crate::{
    net::java::play::ChatError,
    plugin::{mailbox::MAX_HOST_MESSAGE_BYTES, permissions},
    server::Server,
};

const HOST_NOTIFICATION_VERSION: u8 = 1;
pub(super) const MAX_PLAYER_NAME_BYTES: usize = 256;
pub(super) const MAX_COMMAND_BYTES: usize = 512;
pub(super) const COMMAND_ARGUMENTS_OMITTED: &str = " [arguments omitted]";
const OP_GLOBAL_CHAT: &str = "global_chat";
const OP_COMMAND_DISPATCHED: &str = "command_dispatched";
const OP_PLAYER_JOIN: &str = "player_join";

#[derive(Serialize)]
struct GlobalChatEnvelope<'a> {
    v: u8,
    op: &'static str,
    id: Uuid,
    name: &'a str,
    message: &'a str,
}

#[derive(Serialize)]
struct PlayerJoinEnvelope<'a> {
    v: u8,
    op: &'static str,
    id: Uuid,
    name: &'a str,
    timestamp_ms: u64,
}

#[derive(Serialize)]
struct CommandDispatchedEnvelope<'a> {
    v: u8,
    op: &'static str,
    source: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    command: String,
}

pub(super) fn is_valid_player_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_PLAYER_NAME_BYTES && !name.chars().any(char::is_control)
}

pub(super) fn is_valid_event_text(text: &str, max_bytes: usize) -> bool {
    !text.is_empty()
        && text.len() <= max_bytes
        && !text
            .chars()
            .any(|character| character.is_control() || character == '§')
}

pub(super) fn is_valid_chat_body(message: &str) -> bool {
    ChatError::validate_plain_text(message).is_ok()
}

/// Reduces a dispatched command to its root token, dropping every argument.
///
/// Wrapper arguments can hold private text, for example `execute run nc <message>`,
/// so only the first whitespace-separated token is published.
pub(super) fn command_summary(command: &str) -> Option<String> {
    let mut tokens = command.split_whitespace();
    let root = tokens.next()?;
    let summary = if tokens.next().is_some() {
        format!("{root}{COMMAND_ARGUMENTS_OMITTED}")
    } else {
        root.to_owned()
    };
    is_valid_command(&summary).then_some(summary)
}

fn is_valid_command(command: &str) -> bool {
    !command.is_empty()
        && command.len() <= MAX_COMMAND_BYTES
        && !command.chars().any(char::is_control)
}

fn bounded<T: Serialize>(envelope: &T) -> Option<Vec<u8>> {
    let encoded = serde_json::to_vec(envelope).ok()?;
    (encoded.len() <= MAX_HOST_MESSAGE_BYTES).then_some(encoded)
}

fn encode_global_chat(id: Uuid, name: &str, message: &str) -> Option<Vec<u8>> {
    if !is_valid_player_name(name) || !is_valid_chat_body(message) {
        return None;
    }
    bounded(&GlobalChatEnvelope {
        v: HOST_NOTIFICATION_VERSION,
        op: OP_GLOBAL_CHAT,
        id,
        name,
        message,
    })
}

fn encode_player_join(id: Uuid, name: &str, timestamp_ms: u64) -> Option<Vec<u8>> {
    if !is_valid_player_name(name) {
        return None;
    }
    bounded(&PlayerJoinEnvelope {
        v: HOST_NOTIFICATION_VERSION,
        op: OP_PLAYER_JOIN,
        id,
        name,
        timestamp_ms,
    })
}

fn current_epoch_ms() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
}

fn encode_player_command(id: Uuid, name: &str, command: &str) -> Option<Vec<u8>> {
    let command = command_summary(command)?;
    if !is_valid_player_name(name) {
        return None;
    }
    bounded(&CommandDispatchedEnvelope {
        v: HOST_NOTIFICATION_VERSION,
        op: OP_COMMAND_DISPATCHED,
        source: "player",
        id: Some(id),
        name: Some(name),
        command,
    })
}

fn encode_console_command(command: &str) -> Option<Vec<u8>> {
    let command = command_summary(command)?;
    bounded(&CommandDispatchedEnvelope {
        v: HOST_NOTIFICATION_VERSION,
        op: OP_COMMAND_DISPATCHED,
        source: "console",
        id: None,
        name: None,
        command,
    })
}

impl Server {
    pub(crate) fn publish_plugin_global_chat(&self, id: Uuid, name: &str, message: &str) {
        let Some(payload) = encode_global_chat(id, name, message) else {
            return;
        };
        self.plugin_manager.publish_host_mailbox_message(
            &self.advanced_config.plugins,
            permissions::MANAGEMENT_GLOBAL_CHAT_RECEIVE,
            &payload,
        );
    }

    pub(crate) fn publish_plugin_player_join(&self, id: Uuid, name: &str) {
        let Some(timestamp_ms) = current_epoch_ms() else {
            return;
        };
        let Some(payload) = encode_player_join(id, name, timestamp_ms) else {
            return;
        };
        self.plugin_manager.publish_host_mailbox_message(
            &self.advanced_config.plugins,
            permissions::MANAGEMENT_PLAYER_NOTICES_RECEIVE,
            &payload,
        );
    }

    pub(crate) fn publish_plugin_player_command(&self, id: Uuid, name: &str, command: &str) {
        let Some(payload) = encode_player_command(id, name, command) else {
            return;
        };
        self.plugin_manager.publish_host_mailbox_message(
            &self.advanced_config.plugins,
            permissions::MANAGEMENT_COMMANDS_RECEIVE,
            &payload,
        );
    }

    pub(crate) fn publish_plugin_console_command(&self, command: &str) {
        let Some(payload) = encode_console_command(command) else {
            return;
        };
        self.plugin_manager.publish_host_mailbox_message(
            &self.advanced_config.plugins,
            permissions::MANAGEMENT_COMMANDS_RECEIVE,
            &payload,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_mailbox_notifications_have_an_exact_versioned_contract() {
        let id = Uuid::from_u128(1);
        assert_eq!(
            String::from_utf8(encode_global_chat(id, "Alex", "hello").unwrap()).unwrap(),
            r#"{"v":1,"op":"global_chat","id":"00000000-0000-0000-0000-000000000001","name":"Alex","message":"hello"}"#
        );
        assert_eq!(
            String::from_utf8(encode_player_command(id, "Alex", "/execute run nc secret").unwrap())
                .unwrap(),
            r#"{"v":1,"op":"command_dispatched","source":"player","id":"00000000-0000-0000-0000-000000000001","name":"Alex","command":"/execute [arguments omitted]"}"#
        );
        assert_eq!(
            String::from_utf8(encode_console_command("say hi").unwrap()).unwrap(),
            r#"{"v":1,"op":"command_dispatched","source":"console","command":"say [arguments omitted]"}"#
        );
        assert_eq!(
            String::from_utf8(encode_player_join(id, "Alex", 1_700_000_000_123).unwrap()).unwrap(),
            r#"{"v":1,"op":"player_join","id":"00000000-0000-0000-0000-000000000001","name":"Alex","timestamp_ms":1700000000123}"#
        );
    }

    #[test]
    fn host_mailbox_notifications_reject_invalid_or_oversized_fields() {
        let id = Uuid::from_u128(1);
        assert!(encode_global_chat(id, "", "hello").is_none());
        assert!(encode_global_chat(id, "Alex", "line\nbreak").is_none());
        assert!(encode_global_chat(id, "Alex", &"x".repeat(257)).is_none());
        assert!(encode_player_command(id, "Alex", "").is_none());
        assert!(encode_player_command(id, "", "say hi").is_none());
        assert!(encode_player_join(id, "", 1).is_none());
        assert!(encode_player_join(id, "Alex\nJoin", 1).is_none());
        assert!(encode_console_command("say\u{7}hi").is_none());
        assert!(encode_console_command(&"x".repeat(MAX_COMMAND_BYTES + 1)).is_none());
    }
}
