use std::{
    collections::VecDeque,
    sync::{RwLockWriteGuard, TryLockError},
};

use super::{Context, LoadedPlugin};

/// Maximum UTF-8 byte length of a mailbox plugin ID.
pub const MAX_PLUGIN_ID_BYTES: usize = 256;
/// Maximum byte length of a mailbox payload.
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024;
const MAX_MESSAGES: usize = 64;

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

pub(super) type Mailbox = VecDeque<(u64, MailboxMessage)>;

/// A dequeued message with a host-supplied sender.
pub struct MailboxMessage {
    pub sender: String,
    pub message: Vec<u8>,
}

impl Context {
    /// Opens a mailbox for this load, preserving any posts already queued.
    pub fn register_mailbox(&self) -> Result<(), MailboxError> {
        validate_plugin_id(&self.get_metadata().name)?;
        let mut plugins = self.try_mailbox_registry()?;
        let caller = self.mailbox_caller(&mut plugins)?;
        caller.mailbox.get_or_insert_with(VecDeque::new);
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

        let mut plugins = self.try_mailbox_registry()?;
        let caller = self.mailbox_caller(&mut plugins)?;
        if !caller.is_active {
            return Err(MailboxError::CallerUnavailable);
        }
        let token = caller.token;
        let mailbox = plugins
            .iter_mut()
            .find(|p| p.is_active && p.metadata.name == recipient)
            .and_then(|p| p.mailbox.as_mut())
            .ok_or(MailboxError::RecipientUnavailable)?;
        if mailbox.len() == MAX_MESSAGES {
            return Err(MailboxError::Full);
        }
        mailbox.push_back((
            token,
            MailboxMessage {
                sender: sender.clone(),
                message: message.to_vec(),
            },
        ));
        Ok(())
    }

    /// Removes the oldest message queued for this active load.
    pub fn poll_mailbox_message(&self) -> Result<Option<MailboxMessage>, MailboxError> {
        let mut plugins = self.try_mailbox_registry()?;
        let caller = self.mailbox_caller(&mut plugins)?;
        if !caller.is_active {
            return Err(MailboxError::CallerUnavailable);
        }
        let mailbox = caller.mailbox.as_mut().ok_or(MailboxError::NotRegistered)?;
        Ok(mailbox.pop_front().map(|(_, message)| message))
    }

    fn try_mailbox_registry(
        &self,
    ) -> Result<RwLockWriteGuard<'_, Vec<LoadedPlugin>>, MailboxError> {
        match self.plugin_manager.plugins.try_write() {
            Ok(plugins) => Ok(plugins),
            Err(TryLockError::WouldBlock) => Err(MailboxError::Busy),
            Err(TryLockError::Poisoned(error)) => Ok(error.into_inner()),
        }
    }

    fn mailbox_caller<'a>(
        &self,
        plugins: &'a mut [LoadedPlugin],
    ) -> Result<&'a mut LoadedPlugin, MailboxError> {
        // A retired store can outlive its load; matching the name would give it the new queue.
        plugins
            .iter_mut()
            .find(|p| !p.unloading && std::ptr::eq(p.context.as_ref(), self) && !self.is_closed())
            .ok_or(MailboxError::CallerUnavailable)
    }
}

const fn validate_plugin_id(id: &str) -> Result<(), MailboxError> {
    if id.is_empty() || id.len() > MAX_PLUGIN_ID_BYTES {
        Err(MailboxError::InvalidPluginId)
    } else {
        Ok(())
    }
}
