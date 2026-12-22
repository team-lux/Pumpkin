//! Host implementation and canonical ABI preflight for opt-in chat decoration.
//!
//! The interface carries prefix and suffix bytes as `option<list<u8>>`. The
//! linker shadows `set-async-player-chat-decoration` with `WasmList<u8>`
//! parameters so the generated bindings do not eagerly copy unbounded lists
//! before the host checks permission and byte-length limits. Decoding as UTF-8
//! happens only after those preflight checks. The target is exactly the live
//! event resource passed by the handler; no callback, extra await, or
//! per-player state is involved.

use wasmtime::StoreContextMut;
use wasmtime::component::{Linker, Resource, WasmList};

use pumpkin_core::plugin::{
    events::player::async_player_chat::{
        AsyncPlayerChatEvent, MAX_CHAT_DECORATION_BYTES, is_valid_chat_decoration_text,
    },
    permissions,
};

use crate::{
    chat_decoration_bindings::pumpkin::plugin::chat_decoration::{ChatDecorationError, Host},
    pumpkin::plugin::event::Event,
    state::PluginHostState,
};

fn has_permission(state: &PluginHostState) -> bool {
    state
        .permissions
        .iter()
        .any(|permission| permission == permissions::MANAGEMENT_GLOBAL_CHAT_DECORATE)
}

const fn valid_side_length(len: Option<usize>) -> bool {
    match len {
        Some(len) => len > 0 && len <= MAX_CHAT_DECORATION_BYTES,
        None => true,
    }
}

fn decode_side(bytes: Option<&[u8]>) -> Result<Option<String>, ChatDecorationError> {
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    if bytes.is_empty() || bytes.len() > MAX_CHAT_DECORATION_BYTES {
        return Err(ChatDecorationError::Invalid);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| ChatDecorationError::Invalid)?;
    if !is_valid_chat_decoration_text(text) {
        return Err(ChatDecorationError::Invalid);
    }
    Ok(Some(text.to_owned()))
}

fn apply_decoration(
    state: &mut PluginHostState,
    event: &Resource<Event>,
    prefix: Option<String>,
    suffix: Option<String>,
) -> Result<(), ChatDecorationError> {
    let Ok(slot) = state.get_mut(event) else {
        return Err(ChatDecorationError::Unavailable);
    };
    let Some(queued) = slot.as_mut() else {
        return Err(ChatDecorationError::Unavailable);
    };
    let Some(chat) = queued.write::<AsyncPlayerChatEvent>() else {
        return Err(ChatDecorationError::Unavailable);
    };
    chat.set_chat_decoration(prefix, suffix);
    Ok(())
}

fn apply_bytes(
    state: &mut PluginHostState,
    event: &Resource<Event>,
    prefix: Option<&[u8]>,
    suffix: Option<&[u8]>,
) -> Result<(), ChatDecorationError> {
    let prefix = decode_side(prefix)?;
    let suffix = decode_side(suffix)?;
    apply_decoration(state, event, prefix, suffix)
}

pub(super) fn add_preflight_to_linker(
    linker: &mut Linker<PluginHostState>,
) -> wasmtime::Result<()> {
    let mut instance = linker.instance("pumpkin:plugin/chat-decoration@0.2.1")?;
    instance.func_wrap(
        "set-async-player-chat-decoration",
        |mut store: StoreContextMut<'_, PluginHostState>,
         (event, prefix, suffix): (
            Resource<Event>,
            Option<WasmList<u8>>,
            Option<WasmList<u8>>,
        )| {
            if !has_permission(store.data()) {
                return Ok((Err(ChatDecorationError::Denied),));
            }
            if !valid_side_length(prefix.as_ref().map(WasmList::len))
                || !valid_side_length(suffix.as_ref().map(WasmList::len))
            {
                return Ok((Err(ChatDecorationError::Invalid),));
            }
            let prefix = match prefix {
                Some(list) => match decode_side(Some(list.as_le_slice(&store))) {
                    Ok(value) => value,
                    Err(error) => return Ok((Err(error),)),
                },
                None => None,
            };
            let suffix = match suffix {
                Some(list) => match decode_side(Some(list.as_le_slice(&store))) {
                    Ok(value) => value,
                    Err(error) => return Ok((Err(error),)),
                },
                None => None,
            };
            Ok((apply_decoration(store.data_mut(), &event, prefix, suffix),))
        },
    )?;
    Ok(())
}

impl Host for PluginHostState {
    fn set_async_player_chat_decoration(
        &mut self,
        event: Resource<Event>,
        prefix: Option<Vec<u8>>,
        suffix: Option<Vec<u8>>,
    ) -> wasmtime::Result<Result<(), ChatDecorationError>> {
        if !has_permission(self) {
            return Ok(Err(ChatDecorationError::Denied));
        }
        Ok(apply_bytes(
            self,
            &event,
            prefix.as_deref(),
            suffix.as_deref(),
        ))
    }
}
