use std::{
    collections::VecDeque,
    sync::{
        Mutex, TryLockError,
        atomic::{AtomicU64, Ordering},
    },
};

use super::{Context, LoadedPlugin, PluginManager};
use crate::plugin::permissions;
use pumpkin_config::PluginsConfig;

/// Maximum UTF-8 byte length of a mailbox plugin ID.
pub const MAX_PLUGIN_ID_BYTES: usize = 256;
/// Maximum byte length of a mailbox payload.
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024;
/// Reserved sender identity for host-originated mailbox messages.
pub const HOST_SENDER: &str = "pumpkin";
/// Maximum byte length of a host-originated mailbox payload.
pub const MAX_HOST_MESSAGE_BYTES: usize = 2047;
const MAX_MESSAGES: usize = 64;
const MAX_HOST_MESSAGES: usize = 64;
const MAX_HOST_CONSOLE_MESSAGES: usize = 256;

/// Why a mailbox operation was rejected.
#[derive(Debug, Clone, Copy)]
pub enum MailboxError {
    Busy,
    CallerUnavailable,
    RecipientUnavailable,
    NotRegistered,
    InvalidPluginId,
    MessageTooLarge,
    Full,
}

pub(super) enum MailboxOrigin {
    Plugin(u64),
    Host,
}

struct QueuedMessage {
    sequence: u64,
    origin: MailboxOrigin,
    message: MailboxMessage,
}

/// Three bounded FIFO queues per plugin load: plugin-to-plugin IPC keeps its 64-slot
/// reservation, host notifications use a separate 64-slot queue, and captured console
/// output uses a third 256-slot queue. None can displace pending messages in another.
/// All are drained in enqueue order by `poll-message`.
#[derive(Default)]
pub(super) struct Mailbox {
    ipc: VecDeque<QueuedMessage>,
    host: VecDeque<QueuedMessage>,
    console: VecDeque<QueuedMessage>,
    next_sequence: u64,
}

impl Mailbox {
    const fn next_sequence(&mut self) -> u64 {
        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.wrapping_add(1);
        sequence
    }

    fn push_ipc(&mut self, token: u64, message: MailboxMessage) -> Result<(), MailboxError> {
        if self.ipc.len() >= MAX_MESSAGES {
            return Err(MailboxError::Full);
        }
        let sequence = self.next_sequence();
        self.ipc.push_back(QueuedMessage {
            sequence,
            origin: MailboxOrigin::Plugin(token),
            message,
        });
        Ok(())
    }

    fn push_host(&mut self, message: MailboxMessage) -> Result<(), MailboxError> {
        if self.host.len() >= MAX_HOST_MESSAGES {
            return Err(MailboxError::Full);
        }
        let sequence = self.next_sequence();
        self.host.push_back(QueuedMessage {
            sequence,
            origin: MailboxOrigin::Host,
            message,
        });
        Ok(())
    }

    fn push_host_console(&mut self, message: MailboxMessage) -> Result<(), MailboxError> {
        if self.console.len() >= MAX_HOST_CONSOLE_MESSAGES {
            return Err(MailboxError::Full);
        }
        let sequence = self.next_sequence();
        self.console.push_back(QueuedMessage {
            sequence,
            origin: MailboxOrigin::Host,
            message,
        });
        Ok(())
    }

    fn pop(&mut self) -> Option<MailboxMessage> {
        let ipc_sequence = self.ipc.front().map(|queued| queued.sequence);
        let host_sequence = self.host.front().map(|queued| queued.sequence);
        let console_sequence = self.console.front().map(|queued| queued.sequence);
        let next = [ipc_sequence, host_sequence, console_sequence]
            .into_iter()
            .flatten()
            .min()?;
        if ipc_sequence == Some(next) {
            self.ipc.pop_front().map(|queued| queued.message)
        } else if host_sequence == Some(next) {
            self.host.pop_front().map(|queued| queued.message)
        } else {
            self.console.pop_front().map(|queued| queued.message)
        }
    }

    pub(super) fn remove_sender(&mut self, token: u64) {
        self.ipc.retain(
            |queued| !matches!(queued.origin, MailboxOrigin::Plugin(sender) if sender == token),
        );
    }
}

#[derive(Clone, Copy)]
enum HostQueueKind {
    Notice,
    Console,
}

/// Bounded host-notification drop counters. A single warning per category makes
/// the first drop visible without logging every event on a hot path. Console
/// capture drops only advance counters: warnings emitted on that path can log
/// recursively into the console writer, so its gaps in `seq` report the loss.
#[derive(Default)]
pub(crate) struct HostMailboxLosses {
    registry_busy: AtomicU64,
    recipient_busy: AtomicU64,
    recipient_full: AtomicU64,
    console_registry_busy: AtomicU64,
    console_recipient_busy: AtomicU64,
    console_recipient_full: AtomicU64,
}

impl HostMailboxLosses {
    fn record(counter: &AtomicU64, reason: &'static str) {
        if counter.fetch_add(1, Ordering::Relaxed) == 0 {
            tracing::warn!(
                "Host mailbox notification dropped ({reason}); further drops are counted"
            );
        }
    }

    fn count(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    fn registry_busy(&self, kind: HostQueueKind) {
        match kind {
            HostQueueKind::Notice => {
                Self::record(&self.registry_busy, "mailbox registry busy");
            }
            HostQueueKind::Console => Self::count(&self.console_registry_busy),
        }
    }

    fn recipient_busy(&self, kind: HostQueueKind) {
        match kind {
            HostQueueKind::Notice => {
                Self::record(&self.recipient_busy, "recipient mailbox busy");
            }
            HostQueueKind::Console => Self::count(&self.console_recipient_busy),
        }
    }

    fn recipient_full(&self, kind: HostQueueKind) {
        match kind {
            HostQueueKind::Notice => {
                Self::record(&self.recipient_full, "recipient host queue full");
            }
            HostQueueKind::Console => Self::count(&self.console_recipient_full),
        }
    }
}

/// A dequeued message with a host-supplied sender.
pub struct MailboxMessage {
    pub sender: String,
    pub message: Vec<u8>,
}

impl Context {
    /// Opens a mailbox for this load, preserving any posts already queued.
    pub fn register_mailbox(&self) -> Result<(), MailboxError> {
        validate_plugin_id(&self.get_metadata().name)?;
        let mut plugins = try_write_plugins(&self.plugin_manager)?;
        let index = self
            .active_caller_index(&plugins)
            .ok_or(MailboxError::CallerUnavailable)?;
        plugins[index]
            .mailbox
            .get_or_insert_with(|| Mutex::new(Mailbox::default()));
        Ok(())
    }

    /// Enqueues a message for an active, opted-in recipient without invoking it.
    pub fn post_mailbox_message(
        &self,
        recipient: &str,
        message: &[u8],
    ) -> Result<(), MailboxError> {
        validate_plugin_id(recipient)?;
        let sender = &self.get_metadata().name;
        validate_plugin_id(sender)?;
        if message.len() > MAX_MESSAGE_BYTES {
            return Err(MailboxError::MessageTooLarge);
        }

        let plugins = try_read_plugins(&self.plugin_manager)?;
        let caller = &plugins[self
            .active_caller_index(&plugins)
            .ok_or(MailboxError::CallerUnavailable)?];
        if !caller.is_active {
            return Err(MailboxError::CallerUnavailable);
        }
        let token = caller.token;
        let target = plugins
            .iter()
            .find(|p| p.is_active && p.metadata.name == recipient)
            .and_then(|p| p.mailbox.as_ref())
            .ok_or(MailboxError::RecipientUnavailable)?;
        let mut mailbox = try_lock_mailbox(target)?;
        mailbox.push_ipc(
            token,
            MailboxMessage {
                sender: sender.clone(),
                message: message.to_vec(),
            },
        )
    }

    /// Removes the oldest message queued for this active load.
    pub fn poll_mailbox_message(&self) -> Result<Option<MailboxMessage>, MailboxError> {
        let plugins = try_read_plugins(&self.plugin_manager)?;
        let caller = &plugins[self
            .active_caller_index(&plugins)
            .ok_or(MailboxError::CallerUnavailable)?];
        if !caller.is_active {
            return Err(MailboxError::CallerUnavailable);
        }
        let slot = caller.mailbox.as_ref().ok_or(MailboxError::NotRegistered)?;
        Ok(try_lock_mailbox(slot)?.pop())
    }

    pub(super) fn active_caller_index(&self, plugins: &[LoadedPlugin]) -> Option<usize> {
        // A retired store can outlive its load; matching the name would give it the new queue.
        plugins.iter().position(|p| {
            !p.unloading && std::ptr::eq(p.context.as_ref(), self) && !self.is_closed()
        })
    }
}

impl PluginManager {
    /// Enqueues a host-originated notification for every active, opted-in plugin whose
    /// metadata requests `permission` and whose configuration explicitly allows it.
    pub(crate) fn publish_host_mailbox_message(
        &self,
        plugins_config: &PluginsConfig,
        permission: &str,
        message: &[u8],
    ) -> usize {
        self.publish_host_message(
            plugins_config,
            permission,
            message,
            HostQueueKind::Notice,
            None,
        )
    }

    /// Enqueues a host-originated notification, using `alternate_message` for recipients
    /// explicitly granted both `permission` and `alternate_permission`.
    pub(crate) fn publish_host_mailbox_message_alternate(
        &self,
        plugins_config: &PluginsConfig,
        permission: &str,
        alternate_permission: &str,
        message: &[u8],
        alternate_message: Option<&[u8]>,
    ) -> usize {
        self.publish_host_message(
            plugins_config,
            permission,
            message,
            HostQueueKind::Notice,
            alternate_message.map(|alternate| (alternate_permission, alternate)),
        )
    }

    /// Enqueues captured console output on the separate host console subqueue.
    pub(crate) fn publish_host_console_message(
        &self,
        plugins_config: &PluginsConfig,
        permission: &str,
        message: &[u8],
    ) -> usize {
        self.publish_host_message(
            plugins_config,
            permission,
            message,
            HostQueueKind::Console,
            None,
        )
    }

    /// Returns whether any active, opted-in plugin would accept a host mailbox post.
    /// Registry contention returns `true` so the caller records a dropped capture with
    /// a sequence gap instead of silently consuming the sequence number.
    pub(crate) fn has_host_mailbox_recipient(
        &self,
        plugins_config: &PluginsConfig,
        permission: &str,
    ) -> bool {
        if !permissions::is_optional_permission(permission) {
            return false;
        }
        match try_read_plugins(self) {
            Ok(plugins) => plugins
                .iter()
                .any(|plugin| accepts_host_message(plugin, plugins_config, permission)),
            Err(MailboxError::Busy) => true,
            Err(_) => false,
        }
    }

    fn publish_host_message(
        &self,
        plugins_config: &PluginsConfig,
        permission: &str,
        message: &[u8],
        kind: HostQueueKind,
        alternate: Option<(&str, &[u8])>,
    ) -> usize {
        if !permissions::is_optional_permission(permission)
            || message.len() > MAX_HOST_MESSAGE_BYTES
            || alternate.is_some_and(|(alternate_permission, alternate_message)| {
                !permissions::is_optional_permission(alternate_permission)
                    || alternate_message.len() > MAX_HOST_MESSAGE_BYTES
            })
        {
            return 0;
        }
        let Ok(plugins) = try_read_plugins(self) else {
            self.host_mailbox_losses.registry_busy(kind);
            return 0;
        };
        let mut delivered = 0;
        for plugin in plugins.iter() {
            if !accepts_host_message(plugin, plugins_config, permission) {
                continue;
            }
            let Some(slot) = plugin.mailbox.as_ref() else {
                continue;
            };
            let payload = match alternate {
                Some((alternate_permission, alternate_message))
                    if permissions::optional_permission_granted(
                        plugins_config,
                        &plugin.metadata,
                        alternate_permission,
                    ) =>
                {
                    alternate_message
                }
                _ => message,
            };
            let mut mailbox = match slot.try_lock() {
                Ok(mailbox) => mailbox,
                Err(TryLockError::WouldBlock) => {
                    self.host_mailbox_losses.recipient_busy(kind);
                    continue;
                }
                Err(TryLockError::Poisoned(error)) => error.into_inner(),
            };
            let push_result = match kind {
                HostQueueKind::Notice => mailbox.push_host(MailboxMessage {
                    sender: HOST_SENDER.to_owned(),
                    message: payload.to_vec(),
                }),
                HostQueueKind::Console => mailbox.push_host_console(MailboxMessage {
                    sender: HOST_SENDER.to_owned(),
                    message: payload.to_vec(),
                }),
            };
            match push_result {
                Ok(()) => delivered += 1,
                Err(MailboxError::Full) => self.host_mailbox_losses.recipient_full(kind),
                Err(_) => {}
            }
        }
        delivered
    }
}

fn accepts_host_message(
    plugin: &LoadedPlugin,
    plugins_config: &PluginsConfig,
    permission: &str,
) -> bool {
    plugin.is_active
        && !plugin.unloading
        && plugin.mailbox.is_some()
        && permissions::optional_permission_granted(plugins_config, &plugin.metadata, permission)
}

fn try_lock_mailbox(
    slot: &Mutex<Mailbox>,
) -> Result<std::sync::MutexGuard<'_, Mailbox>, MailboxError> {
    match slot.try_lock() {
        Ok(mailbox) => Ok(mailbox),
        Err(TryLockError::WouldBlock) => Err(MailboxError::Busy),
        Err(TryLockError::Poisoned(error)) => Ok(error.into_inner()),
    }
}

pub(super) fn try_read_plugins(
    manager: &PluginManager,
) -> Result<std::sync::RwLockReadGuard<'_, Vec<LoadedPlugin>>, MailboxError> {
    match manager.plugins.try_read() {
        Ok(plugins) => Ok(plugins),
        Err(TryLockError::WouldBlock) => Err(MailboxError::Busy),
        Err(TryLockError::Poisoned(error)) => Ok(error.into_inner()),
    }
}

fn try_write_plugins(
    manager: &PluginManager,
) -> Result<std::sync::RwLockWriteGuard<'_, Vec<LoadedPlugin>>, MailboxError> {
    match manager.plugins.try_write() {
        Ok(plugins) => Ok(plugins),
        Err(TryLockError::WouldBlock) => Err(MailboxError::Busy),
        Err(TryLockError::Poisoned(error)) => Ok(error.into_inner()),
    }
}

fn validate_plugin_id(id: &str) -> Result<(), MailboxError> {
    if id.is_empty() || id.len() > MAX_PLUGIN_ID_BYTES || id == HOST_SENDER {
        Err(MailboxError::InvalidPluginId)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(sender: &str, body: &[u8]) -> MailboxMessage {
        MailboxMessage {
            sender: sender.to_owned(),
            message: body.to_vec(),
        }
    }

    #[test]
    fn host_and_ipc_queues_are_bounded_separately_and_keep_enqueue_order() {
        let mut mailbox = Mailbox::default();
        for _ in 0..MAX_HOST_MESSAGES {
            assert!(mailbox.push_host(message(HOST_SENDER, b"h")).is_ok());
        }
        assert!(matches!(
            mailbox.push_host(message(HOST_SENDER, b"h")),
            Err(MailboxError::Full)
        ));
        for _ in 0..MAX_MESSAGES {
            assert!(mailbox.push_ipc(7, message("plugin", b"p")).is_ok());
        }
        assert!(matches!(
            mailbox.push_ipc(7, message("plugin", b"p")),
            Err(MailboxError::Full)
        ));
        mailbox.remove_sender(7);
        assert!(mailbox.ipc.is_empty());
        assert_eq!(mailbox.host.len(), MAX_HOST_MESSAGES);

        let mut mailbox = Mailbox::default();
        mailbox.push_host(message(HOST_SENDER, b"h1")).unwrap();
        mailbox.push_ipc(1, message("plugin", b"p1")).unwrap();
        mailbox.push_host(message(HOST_SENDER, b"h2")).unwrap();
        assert_eq!(
            [
                mailbox.pop().unwrap().message,
                mailbox.pop().unwrap().message,
                mailbox.pop().unwrap().message,
            ],
            [b"h1".to_vec(), b"p1".to_vec(), b"h2".to_vec()]
        );
    }
}
