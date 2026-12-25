//! Bounded host console-output capture for plugin mailbox notifications.
//!
//! The host captures rendered tracing lines from the console writer and
//! `CommandSender::Console` feedback, strips ANSI escapes and control
//! characters, and enqueues a version 1 `console_output` envelope on each
//! permission-granted plugin's separate host console queue. Publication uses
//! only nonblocking try-locks and never logs from the capture path.

use std::{
    cell::Cell,
    iter::Peekable,
    str::Chars,
    sync::{
        Arc, LazyLock, Mutex, TryLockError, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use arc_swap::ArcSwapOption;
use serde::Serialize;

use crate::{
    logging,
    plugin::{mailbox::MAX_HOST_MESSAGE_BYTES, permissions},
    server::Server,
};

const HOST_NOTIFICATION_VERSION: u8 = 1;
const OP_CONSOLE_OUTPUT: &str = "console_output";
const STREAM_STDOUT: &str = "stdout";
pub(crate) const MAX_CONSOLE_INPUT_BYTES: usize = 4096;
const MAX_CONSOLE_TEXT_BYTES: usize = 900;
const TRUNCATION_SUFFIX: &str = " [truncated]";
/// Plugin-origin logs listed here are not fed back through console capture.
const EXCLUDED_PLUGIN_ORIGINS: &[&str] = &["lux-discord"];

#[derive(Serialize)]
struct ConsoleOutputEnvelope<'a> {
    v: u8,
    op: &'static str,
    seq: u64,
    stream: &'static str,
    text: &'a str,
}

struct CaptureBinding {
    server: Weak<Server>,
}

static CAPTURE_TARGET: LazyLock<ArcSwapOption<CaptureBinding>> =
    LazyLock::new(ArcSwapOption::empty);
static CAPTURE_ORDER: Mutex<u64> = Mutex::new(0);
static CONTENTION_DROPS: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static CAPTURING: Cell<bool> = const { Cell::new(false) };
}

struct CaptureGuard;

impl CaptureGuard {
    fn enter() -> Option<Self> {
        CAPTURING.with(|capturing| {
            if capturing.replace(true) {
                None
            } else {
                Some(Self)
            }
        })
    }
}

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        CAPTURING.with(|capturing| capturing.set(false));
    }
}

/// Registers the server whose plugins receive captured console output.
pub fn register_server(server: &Arc<Server>) {
    CAPTURE_TARGET.store(Some(Arc::new(CaptureBinding {
        server: Arc::downgrade(server),
    })));
}

/// Captures one rendered tracing line written to the console.
pub fn capture_tracing_line(buf: &[u8]) {
    let Some((_guard, server)) = capture_target() else {
        return;
    };
    let upto = buf.len().min(MAX_CONSOLE_INPUT_BYTES);
    match std::str::from_utf8(&buf[..upto]) {
        Ok(text) => publish_capture(&server, text, upto < buf.len()),
        Err(error) => {
            let Ok(text) = std::str::from_utf8(&buf[..error.valid_up_to()]) else {
                return;
            };
            publish_capture(&server, text, true);
        }
    }
}

/// Captures console `CommandSender` feedback as printed to stdout.
pub fn capture_console_feedback(text: &str) {
    let Some((_guard, server)) = capture_target() else {
        return;
    };
    publish_capture(&server, text, false);
}

fn capture_target() -> Option<(CaptureGuard, Arc<Server>)> {
    let guard = CaptureGuard::enter()?;
    if logging::with_current_plugin_log(|origin| {
        origin.is_some_and(|name| EXCLUDED_PLUGIN_ORIGINS.contains(&name))
    }) {
        return None;
    }
    let server = current_server()?;
    let permission = permissions::MANAGEMENT_CONSOLE_OUTPUT_RECEIVE;
    server
        .plugin_manager
        .has_host_mailbox_recipient(&server.advanced_config.plugins, permission)
        .then_some((guard, server))
}

fn publish_capture(server: &Server, input: &str, input_truncated: bool) {
    let Some(text) = bounded_console_text(input, input_truncated) else {
        return;
    };
    let mut next_sequence = match CAPTURE_ORDER.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::WouldBlock) => {
            CONTENTION_DROPS.fetch_add(1, Ordering::Relaxed);
            return;
        }
        Err(TryLockError::Poisoned(error)) => error.into_inner(),
    };
    let seq = next_sequence.wrapping_add(CONTENTION_DROPS.swap(0, Ordering::Relaxed));
    *next_sequence = seq.wrapping_add(1);
    let Some(payload) = encode_console_output(seq, &text) else {
        return;
    };
    let permission = permissions::MANAGEMENT_CONSOLE_OUTPUT_RECEIVE;
    let _ = server.plugin_manager.publish_host_console_message(
        &server.advanced_config.plugins,
        permission,
        &payload,
    );
}

fn current_server() -> Option<Arc<Server>> {
    CAPTURE_TARGET
        .load()
        .as_ref()
        .and_then(|binding| binding.server.upgrade())
}

fn encode_console_output(seq: u64, text: &str) -> Option<Vec<u8>> {
    let encoded = serde_json::to_vec(&ConsoleOutputEnvelope {
        v: HOST_NOTIFICATION_VERSION,
        op: OP_CONSOLE_OUTPUT,
        seq,
        stream: STREAM_STDOUT,
        text,
    })
    .ok()?;
    (encoded.len() <= MAX_HOST_MESSAGE_BYTES).then_some(encoded)
}

fn bounded_console_text(input: &str, input_truncated: bool) -> Option<String> {
    const CONTENT_LIMIT: usize = MAX_CONSOLE_TEXT_BYTES - TRUNCATION_SUFFIX.len();
    let mut cutoff = input.len().min(MAX_CONSOLE_INPUT_BYTES);
    while cutoff > 0 && !input.is_char_boundary(cutoff) {
        cutoff -= 1;
    }
    let mut truncated = input_truncated || cutoff < input.len();
    let mut text = String::new();
    let mut chars = input[..cutoff].chars().peekable();
    while let Some(character) = chars.next() {
        if character == '\u{1b}' {
            skip_escape_sequence(&mut chars);
            continue;
        }
        if character != '\n' && character != '\t' && character.is_control() {
            continue;
        }
        if text.len() + character.len_utf8() > CONTENT_LIMIT {
            truncated = true;
            break;
        }
        text.push(character);
    }
    text.truncate(text.trim_end_matches(['\r', '\n']).len());
    if !truncated && text.trim().is_empty() {
        return None;
    }
    if truncated {
        text.push_str(TRUNCATION_SUFFIX);
    }
    Some(text)
}

fn skip_escape_sequence(chars: &mut Peekable<Chars<'_>>) {
    match chars.next() {
        Some('[') => {
            for character in chars.by_ref() {
                if ('@'..='~').contains(&character) {
                    break;
                }
            }
        }
        Some(']' | 'P' | 'X' | '^' | '_') => {
            while let Some(character) = chars.next() {
                if character == '\x07' {
                    break;
                }
                if character == '\u{1b}' {
                    if chars.peek() == Some(&'\\') {
                        chars.next();
                    }
                    break;
                }
            }
        }
        Some(_) | None => {}
    }
}
