//! Host-originated mailbox notifications for public chat, dispatched commands,
//! and player notices.
//!
//! The host posts JSON envelopes with sender [`crate::plugin::mailbox::HOST_SENDER`]
//! and no trailing newline. The exact version 1 contract is:
//!
//! - `{"v":1,"op":"global_chat","id":"<uuid>","name":"<name>","message":"<message>"}`
//! - `{"v":2,"op":"global_chat","id":"<uuid>","name":"<name>","message":"<message>","prefix":"<prefix>","suffix":"<suffix>"}`
//! - `{"v":1,"op":"command_dispatched","source":"player","id":"<uuid>","name":"<name>","command":"<command>"}`
//! - `{"v":1,"op":"command_dispatched","source":"console","command":"<command>"}`
//! - `{"v":1,"op":"player_join","id":"<uuid>","name":"<name>","timestamp_ms":<u64>}`
//! - `{"v":1,"op":"player_leave","id":"<uuid>","name":"<name>","timestamp_ms":<u64>}`
//! - `{"v":1,"op":"player_death","id":"<uuid>","name":"<name>","message":"<death message>","timestamp_ms":<u64>}`
//! - `{"v":1,"op":"player_advancement","id":"<uuid>","name":"<name>","advancement_id":"<advancement id>","title":"<title>","icon":"<item id>","timestamp_ms":<u64>}`
//!
//! Version 2 `global_chat` is sent instead to recipients granted both
//! `management.global-chat.receive` and `management.global-chat.receive.v2`
//! when a provider attached at least one valid prefix or suffix to that event.
//! Its `prefix` and `suffix` fields are optional and omitted when absent; all
//! other eligible recipients keep the exact version 1 envelope.
//!
//! `timestamp_ms` is the checked UTC Unix-epoch millisecond time when the notice
//! is published. It is wall-clock time, not a shared monotonic clock; consumers
//! coalescing intervals must tolerate clock steps. `icon` is omitted when no
//! actual display item icon is available.
//!
//! `command` is the full string handed to the dispatcher, including any
//! arguments and player preprocess-event edits. It is not redacted and can
//! contain private text such as nation-chat messages. If the envelope would
//! exceed 2,047 bytes it is truncated on a UTF-8 character boundary with the
//! exact suffix ` [truncated]` appended, using the actual envelope fields to
//! choose the cut; the separate local event stream retains its root-only
//! redaction. Envelopes are UTF-8 JSON of at most 2,047 bytes.

use serde::Serialize;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

use crate::{
    net::java::play::ChatError,
    plugin::{
        events::player::async_player_chat::{ChatDecoration, is_valid_chat_decoration_text},
        mailbox::MAX_HOST_MESSAGE_BYTES,
        permissions,
    },
    server::Server,
};

const HOST_NOTIFICATION_VERSION: u8 = 1;
const HOST_NOTIFICATION_V2_VERSION: u8 = 2;
pub(super) const MAX_PLAYER_NAME_BYTES: usize = 256;
// Used by the Linux-only local event stream and the notification unit tests.
#[cfg(any(target_os = "linux", test))]
pub(super) const MAX_COMMAND_BYTES: usize = 512;
pub(super) const MAX_DEATH_MESSAGE_BYTES: usize = 512;
pub(super) const MAX_ADVANCEMENT_ID_BYTES: usize = 256;
pub(super) const MAX_ADVANCEMENT_TITLE_BYTES: usize = 128;
const MAX_ADVANCEMENT_ICON_BYTES: usize = 256;
#[cfg(target_os = "linux")]
pub(super) const COMMAND_ARGUMENTS_OMITTED: &str = " [arguments omitted]";
const COMMAND_TRUNCATED_SUFFIX: &str = " [truncated]";
const OP_GLOBAL_CHAT: &str = "global_chat";
const OP_COMMAND_DISPATCHED: &str = "command_dispatched";
const OP_PLAYER_JOIN: &str = "player_join";
const OP_PLAYER_LEAVE: &str = "player_leave";
const OP_PLAYER_DEATH: &str = "player_death";
const OP_PLAYER_ADVANCEMENT: &str = "player_advancement";

#[derive(Serialize)]
struct GlobalChatEnvelope<'a> {
    v: u8,
    op: &'static str,
    id: Uuid,
    name: &'a str,
    message: &'a str,
}

#[derive(Serialize)]
struct GlobalChatV2Envelope<'a> {
    v: u8,
    op: &'static str,
    id: Uuid,
    name: &'a str,
    message: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    prefix: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    suffix: Option<&'a str>,
}

#[derive(Serialize)]
struct PlayerPresenceEnvelope<'a> {
    v: u8,
    op: &'static str,
    id: Uuid,
    name: &'a str,
    timestamp_ms: u64,
}

#[derive(Serialize)]
struct PlayerDeathEnvelope<'a> {
    v: u8,
    op: &'static str,
    id: Uuid,
    name: &'a str,
    message: &'a str,
    timestamp_ms: u64,
}

#[derive(Serialize)]
struct PlayerAdvancementEnvelope<'a> {
    v: u8,
    op: &'static str,
    id: Uuid,
    name: &'a str,
    advancement_id: &'a str,
    title: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    icon: Option<&'a str>,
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

/// Reduces a dispatched command to its root token for the legacy local event stream.
///
/// Wrapper arguments can hold private text, for example `execute run nc <message>`,
/// so only the first whitespace-separated token is published there.
#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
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

fn encode_global_chat_v2(
    id: Uuid,
    name: &str,
    message: &str,
    decoration: &ChatDecoration,
) -> Option<Vec<u8>> {
    if !is_valid_player_name(name) || !is_valid_chat_body(message) {
        return None;
    }
    let prefix = decoration.prefix();
    let suffix = decoration.suffix();
    if prefix.is_none() && suffix.is_none() {
        return None;
    }
    if prefix.is_some_and(|text| !is_valid_chat_decoration_text(text))
        || suffix.is_some_and(|text| !is_valid_chat_decoration_text(text))
    {
        return None;
    }
    bounded(&GlobalChatV2Envelope {
        v: HOST_NOTIFICATION_V2_VERSION,
        op: OP_GLOBAL_CHAT,
        id,
        name,
        message,
        prefix,
        suffix,
    })
}

fn encode_player_presence(
    op: &'static str,
    id: Uuid,
    name: &str,
    timestamp_ms: u64,
) -> Option<Vec<u8>> {
    if !is_valid_player_name(name) {
        return None;
    }
    bounded(&PlayerPresenceEnvelope {
        v: HOST_NOTIFICATION_VERSION,
        op,
        id,
        name,
        timestamp_ms,
    })
}

fn encode_player_join(id: Uuid, name: &str, timestamp_ms: u64) -> Option<Vec<u8>> {
    encode_player_presence(OP_PLAYER_JOIN, id, name, timestamp_ms)
}

fn encode_player_leave(id: Uuid, name: &str, timestamp_ms: u64) -> Option<Vec<u8>> {
    encode_player_presence(OP_PLAYER_LEAVE, id, name, timestamp_ms)
}

fn encode_player_death(id: Uuid, name: &str, message: &str, timestamp_ms: u64) -> Option<Vec<u8>> {
    if !is_valid_player_name(name) || !is_valid_event_text(message, MAX_DEATH_MESSAGE_BYTES) {
        return None;
    }
    bounded(&PlayerDeathEnvelope {
        v: HOST_NOTIFICATION_VERSION,
        op: OP_PLAYER_DEATH,
        id,
        name,
        message,
        timestamp_ms,
    })
}

fn encode_player_advancement(
    id: Uuid,
    name: &str,
    advancement_id: &str,
    title: &str,
    icon: Option<&str>,
    timestamp_ms: u64,
) -> Option<Vec<u8>> {
    if !is_valid_player_name(name)
        || !is_valid_event_text(advancement_id, MAX_ADVANCEMENT_ID_BYTES)
        || !is_valid_event_text(title, MAX_ADVANCEMENT_TITLE_BYTES)
        || icon.is_some_and(|icon| !is_valid_event_text(icon, MAX_ADVANCEMENT_ICON_BYTES))
    {
        return None;
    }
    bounded(&PlayerAdvancementEnvelope {
        v: HOST_NOTIFICATION_VERSION,
        op: OP_PLAYER_ADVANCEMENT,
        id,
        name,
        advancement_id,
        title,
        icon,
        timestamp_ms,
    })
}

fn current_epoch_ms() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
}

const fn json_escaped_char_len(character: char) -> usize {
    match character {
        '"' | '\\' => 2,
        _ => character.len_utf8(),
    }
}

fn command_json_len(command: &str) -> usize {
    command.chars().map(json_escaped_char_len).sum()
}

fn encode_command_dispatched(
    source: &'static str,
    id: Option<Uuid>,
    name: Option<&str>,
    command: &str,
) -> Option<Vec<u8>> {
    if command.is_empty() || command.chars().any(char::is_control) {
        return None;
    }
    let mut envelope = CommandDispatchedEnvelope {
        v: HOST_NOTIFICATION_VERSION,
        op: OP_COMMAND_DISPATCHED,
        source,
        id,
        name,
        command: String::new(),
    };
    let base_len = serde_json::to_vec(&envelope).ok()?.len();
    let budget = MAX_HOST_MESSAGE_BYTES.checked_sub(base_len)?;
    if command_json_len(command) <= budget {
        command.clone_into(&mut envelope.command);
    } else {
        let content_budget = budget.checked_sub(command_json_len(COMMAND_TRUNCATED_SUFFIX))?;
        let mut used = 0;
        let mut end = 0;
        for (index, character) in command.char_indices() {
            let next = used + json_escaped_char_len(character);
            if next > content_budget {
                break;
            }
            used = next;
            end = index + character.len_utf8();
        }
        envelope.command = String::with_capacity(end + COMMAND_TRUNCATED_SUFFIX.len());
        envelope.command.push_str(&command[..end]);
        envelope.command.push_str(COMMAND_TRUNCATED_SUFFIX);
    }
    bounded(&envelope)
}

fn encode_player_command(id: Uuid, name: &str, command: &str) -> Option<Vec<u8>> {
    if !is_valid_player_name(name) {
        return None;
    }
    encode_command_dispatched("player", Some(id), Some(name), command)
}

fn encode_console_command(command: &str) -> Option<Vec<u8>> {
    encode_command_dispatched("console", None, None, command)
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

    pub(crate) fn publish_plugin_global_chat_with_decoration(
        &self,
        id: Uuid,
        name: &str,
        message: &str,
        decoration: &ChatDecoration,
    ) {
        let Some(payload) = encode_global_chat(id, name, message) else {
            return;
        };
        let v2_payload = encode_global_chat_v2(id, name, message, decoration);
        self.plugin_manager.publish_host_mailbox_message_alternate(
            &self.advanced_config.plugins,
            permissions::MANAGEMENT_GLOBAL_CHAT_RECEIVE,
            permissions::MANAGEMENT_GLOBAL_CHAT_RECEIVE_V2,
            &payload,
            v2_payload.as_deref(),
        );
    }

    fn publish_plugin_player_notice(&self, payload: &[u8]) {
        self.plugin_manager.publish_host_mailbox_message(
            &self.advanced_config.plugins,
            permissions::MANAGEMENT_PLAYER_NOTICES_RECEIVE,
            payload,
        );
    }

    pub(crate) fn publish_plugin_player_join(&self, id: Uuid, name: &str) {
        let Some(timestamp_ms) = current_epoch_ms() else {
            return;
        };
        let Some(payload) = encode_player_join(id, name, timestamp_ms) else {
            return;
        };
        self.publish_plugin_player_notice(&payload);
    }

    pub(crate) fn publish_plugin_player_leave(&self, id: Uuid, name: &str) {
        let Some(timestamp_ms) = current_epoch_ms() else {
            return;
        };
        let Some(payload) = encode_player_leave(id, name, timestamp_ms) else {
            return;
        };
        self.publish_plugin_player_notice(&payload);
    }

    pub(crate) fn publish_plugin_player_death(&self, id: Uuid, name: &str, message: &str) {
        let Some(timestamp_ms) = current_epoch_ms() else {
            return;
        };
        let Some(payload) = encode_player_death(id, name, message, timestamp_ms) else {
            return;
        };
        self.plugin_manager.publish_host_mailbox_message(
            &self.advanced_config.plugins,
            permissions::MANAGEMENT_PLAYER_NOTICES_RECEIVE,
            &payload,
        );
    }

    pub(crate) fn publish_plugin_player_advancement(
        &self,
        id: Uuid,
        name: &str,
        advancement_id: &str,
        title: &str,
        icon: Option<&str>,
    ) {
        let Some(timestamp_ms) = current_epoch_ms() else {
            return;
        };
        let Some(payload) =
            encode_player_advancement(id, name, advancement_id, title, icon, timestamp_ms)
        else {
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
            r#"{"v":1,"op":"command_dispatched","source":"player","id":"00000000-0000-0000-0000-000000000001","name":"Alex","command":"/execute run nc secret"}"#
        );
        assert_eq!(
            String::from_utf8(encode_console_command("say hi").unwrap()).unwrap(),
            r#"{"v":1,"op":"command_dispatched","source":"console","command":"say hi"}"#
        );
        assert_eq!(
            String::from_utf8(encode_player_join(id, "Alex", 1_700_000_000_123).unwrap()).unwrap(),
            r#"{"v":1,"op":"player_join","id":"00000000-0000-0000-0000-000000000001","name":"Alex","timestamp_ms":1700000000123}"#
        );
        assert_eq!(
            String::from_utf8(
                encode_player_death(id, "Alex", "Alex was slain by Zombie", 1_700_000_000_123)
                    .unwrap()
            )
            .unwrap(),
            r#"{"v":1,"op":"player_death","id":"00000000-0000-0000-0000-000000000001","name":"Alex","message":"Alex was slain by Zombie","timestamp_ms":1700000000123}"#
        );
        assert_eq!(
            String::from_utf8(
                encode_player_advancement(
                    id,
                    "Alex",
                    "minecraft:story/root",
                    "Minecraft",
                    Some("minecraft:map"),
                    1_700_000_000_123,
                )
                .unwrap()
            )
            .unwrap(),
            r#"{"v":1,"op":"player_advancement","id":"00000000-0000-0000-0000-000000000001","name":"Alex","advancement_id":"minecraft:story/root","title":"Minecraft","icon":"minecraft:map","timestamp_ms":1700000000123}"#
        );
        assert_eq!(
            String::from_utf8(
                encode_player_advancement(
                    id,
                    "Alex",
                    "minecraft:story/root",
                    "Minecraft",
                    None,
                    1_700_000_000_123,
                )
                .unwrap()
            )
            .unwrap(),
            r#"{"v":1,"op":"player_advancement","id":"00000000-0000-0000-0000-000000000001","name":"Alex","advancement_id":"minecraft:story/root","title":"Minecraft","timestamp_ms":1700000000123}"#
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
        let full = format!("say {}", "x".repeat(MAX_COMMAND_BYTES));
        let decoded: serde_json::Value =
            serde_json::from_slice(&encode_console_command(&full).unwrap()).unwrap();
        assert_eq!(decoded["command"], full);
        let truncated: serde_json::Value = serde_json::from_slice(
            &encode_console_command(&"é".repeat(MAX_HOST_MESSAGE_BYTES)).unwrap(),
        )
        .unwrap();
        let command = truncated["command"].as_str().unwrap();
        assert!(command.ends_with(COMMAND_TRUNCATED_SUFFIX));
        assert!(serde_json::to_vec(&truncated).unwrap().len() <= MAX_HOST_MESSAGE_BYTES);
        assert!(encode_player_death(id, "", "died", 1).is_none());
        assert!(encode_player_death(id, "Alex", "line\nbreak", 1).is_none());
        assert!(
            encode_player_death(id, "Alex", &"x".repeat(MAX_DEATH_MESSAGE_BYTES + 1), 1).is_none()
        );
        assert!(
            encode_player_advancement(id, "Alex", "minecraft:story/root", "", None, 1).is_none()
        );
        assert!(
            encode_player_advancement(
                id,
                "Alex",
                &"x".repeat(MAX_ADVANCEMENT_ID_BYTES + 1),
                "Title",
                None,
                1
            )
            .is_none()
        );
        assert!(
            encode_player_advancement(
                id,
                "Alex",
                "minecraft:story/root",
                &"x".repeat(MAX_ADVANCEMENT_TITLE_BYTES + 1),
                None,
                1
            )
            .is_none()
        );
        assert!(
            encode_player_advancement(
                id,
                "Alex",
                "minecraft:story/root",
                "Title",
                Some(&"x".repeat(MAX_ADVANCEMENT_ICON_BYTES + 1)),
                1
            )
            .is_none()
        );
    }

    #[test]
    fn player_notice_worst_cases_fit_host_limit() {
        let id = Uuid::from_u128(1);
        let name = "\"".repeat(MAX_PLAYER_NAME_BYTES);
        assert!(
            encode_player_death(id, &name, &"\"".repeat(MAX_DEATH_MESSAGE_BYTES), u64::MAX)
                .unwrap()
                .len()
                <= MAX_HOST_MESSAGE_BYTES
        );
        assert!(
            encode_player_advancement(
                id,
                &name,
                &"\"".repeat(MAX_ADVANCEMENT_ID_BYTES),
                &"\"".repeat(MAX_ADVANCEMENT_TITLE_BYTES),
                Some(&"\"".repeat(MAX_ADVANCEMENT_ICON_BYTES)),
                u64::MAX,
            )
            .unwrap()
            .len()
                <= MAX_HOST_MESSAGE_BYTES
        );
    }
}
