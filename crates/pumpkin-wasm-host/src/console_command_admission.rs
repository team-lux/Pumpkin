//! Host implementation and canonical ABI preflight for opt-in console command admission.
//!
//! The interface carries key and command bytes as `list<u8>`. The linker
//! shadows `submit-command` and `take-result` with `WasmList<u8>` parameters so
//! the generated bindings do not eagerly copy unbounded lists before the host
//! checks permission and byte-length limits. Decoding as UTF-8 happens only
//! after those preflight checks. Submission maps directly to the core per-load
//! queue; it is synchronous, reserves a queue entry and result slot, and
//! invokes no guest callback.

use std::sync::{Arc, Weak};

use pumpkin_core::plugin::{
    Context,
    console_admission::{
        ConsoleCommandDispatchResult as CoreDispatchResult,
        ConsoleCommandSubmitResult as CoreSubmitResult, MAX_CONSOLE_COMMAND_BYTES,
        MAX_CONSOLE_COMMAND_KEY_BYTES,
    },
    permissions,
};
use wasmtime::component::Linker;
use wasmtime::{StoreContextMut, component::WasmList};

use crate::{
    console_command_admission_bindings::pumpkin::plugin::console_command_admission::{
        DispatchResult as WitDispatchResult, Host, SubmitResult as WitSubmitResult,
    },
    state::PluginHostState,
};

fn console_context(state: &PluginHostState) -> Option<Arc<Context>> {
    state.mailbox_context.as_ref().and_then(Weak::upgrade)
}

fn has_permission(state: &PluginHostState) -> bool {
    state
        .permissions
        .iter()
        .any(|permission| permission == permissions::MANAGEMENT_CONSOLE_COMMAND_SUBMIT)
}

const fn valid_key_length(len: usize) -> bool {
    len > 0 && len <= MAX_CONSOLE_COMMAND_KEY_BYTES
}

impl From<CoreSubmitResult> for WitSubmitResult {
    fn from(result: CoreSubmitResult) -> Self {
        match result {
            CoreSubmitResult::Accepted => Self::Accepted,
            CoreSubmitResult::Duplicate => Self::Duplicate,
            CoreSubmitResult::Busy => Self::Busy,
            CoreSubmitResult::Denied => Self::Denied,
            CoreSubmitResult::Unavailable => Self::Unavailable,
        }
    }
}

impl From<CoreDispatchResult> for WitDispatchResult {
    fn from(result: CoreDispatchResult) -> Self {
        match result {
            CoreDispatchResult::Dispatched => Self::Dispatched,
            CoreDispatchResult::Cancelled => Self::Cancelled,
        }
    }
}

fn submit_preflight(
    state: &PluginHostState,
    key_len: usize,
    command_len: usize,
) -> Result<Arc<Context>, WitSubmitResult> {
    if !has_permission(state) {
        return Err(WitSubmitResult::Denied);
    }
    if !valid_key_length(key_len) || command_len > MAX_CONSOLE_COMMAND_BYTES {
        return Err(WitSubmitResult::Denied);
    }
    console_context(state).ok_or(WitSubmitResult::Unavailable)
}

fn submit_decoded(context: &Context, key: &[u8], command: &[u8]) -> WitSubmitResult {
    let Ok(key) = std::str::from_utf8(key) else {
        return WitSubmitResult::Denied;
    };
    let Ok(command) = std::str::from_utf8(command) else {
        return WitSubmitResult::Denied;
    };
    context.submit_console_command(key, command).into()
}

fn take_result_preflight(state: &PluginHostState, key_len: usize) -> Option<Arc<Context>> {
    if !has_permission(state) || !valid_key_length(key_len) {
        return None;
    }
    console_context(state)
}

fn take_result_decoded(context: &Context, key: &[u8]) -> Option<WitDispatchResult> {
    let key = std::str::from_utf8(key).ok()?;
    context
        .take_console_command_result(key)
        .map(WitDispatchResult::from)
}

pub(super) fn add_preflight_to_linker(
    linker: &mut Linker<PluginHostState>,
) -> wasmtime::Result<()> {
    // `WasmList` defers copying; permission and byte-length checks run before any slice access
    // or UTF-8 decoding, and the core validates before cloning.
    let mut instance = linker.instance("pumpkin:plugin/console-command-admission@0.2.1")?;
    instance.func_wrap(
        "submit-command",
        |store: StoreContextMut<'_, PluginHostState>,
         (key, command): (WasmList<u8>, WasmList<u8>)| {
            let context = match submit_preflight(store.data(), key.len(), command.len()) {
                Ok(context) => context,
                Err(result) => return Ok((result,)),
            };
            let key = key.as_le_slice(&store);
            let command = command.as_le_slice(&store);
            Ok((submit_decoded(&context, key, command),))
        },
    )?;
    instance.func_wrap(
        "take-result",
        |store: StoreContextMut<'_, PluginHostState>, (key,): (WasmList<u8>,)| {
            let Some(context) = take_result_preflight(store.data(), key.len()) else {
                return Ok((None,));
            };
            let key = key.as_le_slice(&store);
            Ok((take_result_decoded(&context, key),))
        },
    )?;
    Ok(())
}

impl Host for PluginHostState {
    fn submit_command(
        &mut self,
        key: Vec<u8>,
        command: Vec<u8>,
    ) -> wasmtime::Result<WitSubmitResult> {
        Ok(match submit_preflight(self, key.len(), command.len()) {
            Ok(context) => submit_decoded(&context, &key, &command),
            Err(result) => result,
        })
    }

    fn take_result(&mut self, key: Vec<u8>) -> wasmtime::Result<Option<WitDispatchResult>> {
        Ok(take_result_preflight(self, key.len())
            .and_then(|context| take_result_decoded(&context, &key)))
    }
}
