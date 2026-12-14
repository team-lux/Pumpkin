use super::in_active_context;
use crate::RequireServer;
use crate::pumpkin::{
    self,
    plugin::ipc::{IpcMessage, MailboxError, MailboxMessage, PluginId},
};
use pumpkin_core::plugin::{
    Context,
    mailbox::{MAX_MESSAGE_BYTES, MAX_PLUGIN_ID_BYTES, MailboxError as HostMailboxError},
};
use pumpkin_wasm_host_common::state::PluginHostState;
use std::sync::{Arc, Weak};
use wasmtime::StoreContextMut;
use wasmtime::component::{Accessor, HasSelf, Linker, WasmList};

impl From<HostMailboxError> for MailboxError {
    fn from(error: HostMailboxError) -> Self {
        match error {
            HostMailboxError::Busy => Self::Busy,
            HostMailboxError::CallerUnavailable => Self::CallerUnavailable,
            HostMailboxError::RecipientUnavailable => Self::RecipientUnavailable,
            HostMailboxError::NotRegistered => Self::NotRegistered,
            HostMailboxError::InvalidPluginId => Self::InvalidPluginId,
            HostMailboxError::MessageTooLarge => Self::MessageTooLarge,
            HostMailboxError::Full => Self::Full,
        }
    }
}

fn mailbox_context(state: &PluginHostState) -> Result<Arc<Context>, MailboxError> {
    state
        .mailbox_context
        .as_ref()
        .and_then(Weak::upgrade)
        .ok_or(MailboxError::CallerUnavailable)
}

fn post_length_error<E>(
    recipient: usize,
    message: usize,
    invalid_id: E,
    message_too_large: E,
) -> Option<E> {
    if recipient == 0 || recipient > MAX_PLUGIN_ID_BYTES {
        Some(invalid_id)
    } else if message > MAX_MESSAGE_BYTES {
        Some(message_too_large)
    } else {
        None
    }
}

pub(super) fn native_post_preflight(
    recipient: usize,
    message: usize,
) -> Option<crate::bindings::native::pumpkin::plugin::ipc::MailboxError> {
    use crate::bindings::native::pumpkin::plugin::ipc::MailboxError as NativeError;
    post_length_error(
        recipient,
        message,
        NativeError::InvalidPluginId,
        NativeError::MessageTooLarge,
    )
}

pub(super) fn add_post_to_linker(linker: &mut Linker<PluginHostState>) -> wasmtime::Result<()> {
    linker.instance("pumpkin:plugin/ipc@0.2.0")?.func_wrap(
        "post-message",
        |store: StoreContextMut<'_, PluginHostState>,
         (recipient, message): (WasmList<u8>, WasmList<u8>)| {
            if let Some(error) = post_length_error(
                recipient.len(),
                message.len(),
                MailboxError::InvalidPluginId,
                MailboxError::MessageTooLarge,
            ) {
                return Ok((Err(error),));
            }
            Ok((post(
                store.data(),
                recipient.as_le_slice(&store),
                message.as_le_slice(&store),
            ),))
        },
    )
}

fn post(state: &PluginHostState, recipient: &[u8], message: &[u8]) -> Result<(), MailboxError> {
    let recipient = str::from_utf8(recipient).map_err(|_| MailboxError::InvalidPluginId)?;
    mailbox_context(state)?
        .post_mailbox_message(recipient, message)
        .map_err(Into::into)
}

impl pumpkin::plugin::ipc::Host for PluginHostState {
    fn register_mailbox(&mut self) -> wasmtime::Result<Result<(), MailboxError>> {
        Ok(
            mailbox_context(self)
                .and_then(|context| context.register_mailbox().map_err(Into::into)),
        )
    }

    fn post_message(
        &mut self,
        recipient: Vec<u8>,
        message: IpcMessage,
    ) -> wasmtime::Result<Result<(), MailboxError>> {
        Ok(post(self, &recipient, &message))
    }

    fn poll_message(&mut self) -> wasmtime::Result<Result<Option<MailboxMessage>, MailboxError>> {
        Ok(mailbox_context(self).and_then(|context| {
            Ok(context
                .poll_mailbox_message()?
                .map(|message| MailboxMessage {
                    sender: message.sender,
                    message: message.message,
                }))
        }))
    }
}

impl pumpkin::plugin::ipc::HostWithStore<PluginHostState> for HasSelf<PluginHostState> {
    async fn send_ipc_message(
        accessor: &Accessor<PluginHostState, Self>,
        recipient: PluginId,
        message: IpcMessage,
    ) -> wasmtime::Result<Result<Result<IpcMessage, String>, ()>> {
        let (server, name) = accessor.with(|mut host| -> wasmtime::Result<_> {
            let state = host.get();
            let server = state.require_server().cloned()?;
            let name = state
                .name
                .clone()
                .ok_or_else(|| wasmtime::Error::msg("Plugin name not available"))?;
            state
                .plugin
                .as_ref()
                .and_then(std::sync::Weak::upgrade)
                .ok_or_else(|| wasmtime::Error::msg("Plugin instance not available"))?;
            Ok((server, name))
        })?;

        let outbound = server
            .plugin_manager
            .send_message(&name, &recipient, &message);
        in_active_context(accessor, outbound).await
    }
}
