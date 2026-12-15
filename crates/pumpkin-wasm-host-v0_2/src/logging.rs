use crate::pumpkin;
use pumpkin_core::logging::PluginLogOrigin;
use pumpkin_wasm_host_common::{logging::log_tracing, state::PluginHostState};

impl pumpkin::plugin::logging::Host for PluginHostState {
    fn log(
        &mut self,
        level: pumpkin::plugin::logging::Level,
        message: String,
    ) -> wasmtime::Result<()> {
        let name = self.name.clone();
        let _origin = PluginLogOrigin::enter(name.as_deref().unwrap_or_default());
        match level {
            pumpkin::plugin::logging::Level::Trace => tracing::trace!("[plugin] {message}"),
            pumpkin::plugin::logging::Level::Debug => tracing::debug!("[plugin] {message}"),
            pumpkin::plugin::logging::Level::Info => tracing::info!("[plugin] {message}"),
            pumpkin::plugin::logging::Level::Warn => tracing::warn!("[plugin] {message}"),
            pumpkin::plugin::logging::Level::Error => tracing::error!("[plugin] {message}"),
        }
        Ok(())
    }

    fn log_tracing(&mut self, event: Vec<u8>) -> wasmtime::Result<()> {
        let name = self.name.clone();
        let _origin = PluginLogOrigin::enter(name.as_deref().unwrap_or_default());
        log_tracing(&event);
        Ok(())
    }
}
