//! Request/reply IPC and fire-and-forget mailboxes.

pub use crate::host::ipc::{
    IpcMessage, MailboxError, MailboxMessage, PluginId, poll_message, register_mailbox,
    send_ipc_message,
};

/// Enqueues a message without invoking the recipient.
pub fn post_message(recipient: &str, message: &[u8]) -> Result<(), MailboxError> {
    crate::host::ipc::post_message(recipient.as_bytes(), message)
}
