//! Optional guest export for the dedicated server-stopping notification.
//!
//! The canonical `plugin` world does not require this export. A Wasm guest that
//! opted in declares an opt-in world exporting `pumpkin:plugin/server-stopping`;
//! the host detects the export after instantiation and leaves legacy guests and
//! native WIT guests alone.
//!
//! Each call receives a borrowed server resource and returns `true` when the
//! guest needs another dedicated poll of the same stopping notification, or
//! `false` when it has finished. The host polls about every 25ms until done or
//! the bounded window expires.
//!
//! Stopping callbacks run on an engine compiled with epoch interruption. A
//! per-call epoch deadline plus an independent wall-clock timer thread traps a
//! non-yielding guest loop even when every Tokio worker is busy. Normal plugin
//! operations use the far-future deadline set when the store is created and
//! never observe the stopping deadline.

use std::sync::{
    Arc, Condvar, Mutex, PoisonError, Weak,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use wasmtime::component::types::ComponentItem;
use wasmtime::component::{Func, Instance, Resource};
use wasmtime::{EngineWeak, Store};

use crate::plugin::WasmPlugin;
use crate::{Plugin, pumpkin::plugin::server::Server as WitServer, state::PluginHostState};
use pumpkin_core::plugin::{BoxFuture, ServerStoppingHandler};
use pumpkin_core::server::Server;

const EXPORT: &str = "pumpkin:plugin/server-stopping@0.2.1";
const POLL: &str = "on-server-stopping";

/// Far-future epoch deadline used for normal store execution.
pub(crate) const NORMAL_EPOCH_DEADLINE: u64 = u64::MAX / 2;
// A spinning guest must not monopolize the shared root permit for the whole window.
const SERVER_STOPPING_CALL_TIMEOUT: Duration = Duration::from_millis(250);

type Params = (Resource<WitServer>,);

/// A loaded `on-server-stopping` export.
#[derive(Clone, Copy)]
pub struct ServerStopping {
    func: Func,
}

impl ServerStopping {
    /// Looks up the optional export on an instantiated Wasm component.
    ///
    /// A missing export is the legacy-guest case and returns `Ok(None)`. An
    /// export that is not an instance or lacks the function is ignored with a
    /// warning. A function with the wrong signature fails loading.
    pub(crate) fn detect(
        store: &mut Store<PluginHostState>,
        instance: &Instance,
    ) -> wasmtime::Result<Option<Self>> {
        let Some((item, interface)) = instance.get_export(&mut *store, None, EXPORT) else {
            return Ok(None);
        };
        if !matches!(item, ComponentItem::ComponentInstance(_)) {
            tracing::warn!(
                export = EXPORT,
                "Ignoring server-stopping export because it is not an instance"
            );
            return Ok(None);
        }

        let Some((item, function)) = instance.get_export(&mut *store, Some(&interface), POLL)
        else {
            tracing::warn!(
                export = EXPORT,
                function = POLL,
                "Ignoring server-stopping export because the function is missing"
            );
            return Ok(None);
        };
        if !matches!(item, ComponentItem::ComponentFunc(_)) {
            tracing::warn!(
                export = EXPORT,
                function = POLL,
                "Ignoring server-stopping export because it is not a function"
            );
            return Ok(None);
        }
        let Some(func) = instance.get_func(&mut *store, function) else {
            tracing::warn!(
                export = EXPORT,
                function = POLL,
                "Ignoring server-stopping export because the function could not be loaded"
            );
            return Ok(None);
        };

        func.typed::<Params, (bool,)>(&*store)?;
        Ok(Some(Self { func }))
    }
}

/// Independent wall-clock timer that increments the engine epoch at its deadline.
///
/// The timer thread is not a Tokio task, so it still fires when a non-yielding
/// guest loop occupies the runtime worker. Dropping the guard disarms the timer
/// before the normal far-future epoch deadline is restored.
struct StoppingInterrupt {
    stop: Arc<(Mutex<bool>, Condvar)>,
}

impl StoppingInterrupt {
    fn start(engine: EngineWeak, deadline: Instant) -> std::io::Result<Self> {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let thread_stop = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("plugin-stopping-interrupt".into())
            .spawn(move || {
                let (lock, condvar) = &*thread_stop;
                let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                let (guard, wait) = condvar
                    .wait_timeout_while(
                        guard,
                        deadline.saturating_duration_since(Instant::now()),
                        |stopped| !*stopped,
                    )
                    .unwrap_or_else(PoisonError::into_inner);
                if !*guard
                    && wait.timed_out()
                    && let Some(engine) = engine.upgrade()
                {
                    engine.increment_epoch();
                }
                drop(guard);
            })?;
        Ok(Self { stop })
    }
}

impl Drop for StoppingInterrupt {
    fn drop(&mut self) {
        let (lock, condvar) = &*self.stop;
        *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
        condvar.notify_all();
    }
}

/// Calls the optional stopping export for `plugin` once.
///
/// Returns `false` when the guest did not opt in or has finished; `true` asks
/// for another dedicated poll of the same stopping notification.
async fn call_server_stopping(
    plugin: &WasmPlugin,
    server: Arc<Server>,
    deadline: Instant,
    entered: Arc<AtomicBool>,
) -> wasmtime::Result<bool> {
    let Some(stopping) = plugin.instance::<Plugin>().server_stopping() else {
        return Ok(false);
    };
    let engine = plugin.engine.weak();
    let store_handle = plugin.store.handle();

    plugin
        .store
        .call_guest(move |mut guest| {
            Box::pin(async move {
                if entered.swap(true, Ordering::AcqRel) {
                    return Ok(false);
                }
                let (server_resource, server_rep) = guest.with(|mut store| {
                    let resource: Resource<WitServer> = store.data_mut().add(server)?;
                    let rep = resource.rep();
                    Ok::<_, wasmtime::Error>((resource, rep))
                })?;

                guest.set_epoch_deadline(1);
                if store_handle.is_aborted() || Instant::now() >= deadline {
                    guest.set_epoch_deadline(NORMAL_EPOCH_DEADLINE);
                    let cleanup = guest.with(|mut store| store.data_mut().drop(server_resource));
                    cleanup?;
                    return Ok(false);
                }
                let interrupt = match StoppingInterrupt::start(
                    engine,
                    deadline.min(Instant::now() + SERVER_STOPPING_CALL_TIMEOUT),
                ) {
                    Ok(timer) => timer,
                    Err(error) => {
                        guest.set_epoch_deadline(NORMAL_EPOCH_DEADLINE);
                        guest.with(|mut store| store.data_mut().drop(server_resource))?;
                        return Err(error.into());
                    }
                };
                let result = guest
                    .call_func::<Params, (bool,)>(
                        stopping.func,
                        (Resource::new_borrow(server_rep),),
                    )
                    .await;
                drop(interrupt);
                guest.set_epoch_deadline(NORMAL_EPOCH_DEADLINE);

                let cleanup = guest.with(|mut store| store.data_mut().drop(server_resource));

                let (needs_another_poll,) = result?;
                cleanup?;
                Ok(needs_another_poll)
            })
        })
        .await
}

/// Host handler registered for one opted-in Wasm plugin load.
pub struct WasmServerStopping {
    plugin: Weak<WasmPlugin>,
    entered: Arc<AtomicBool>,
}

impl WasmServerStopping {
    #[must_use]
    pub fn new(plugin: &Arc<WasmPlugin>) -> Self {
        Self {
            plugin: Arc::downgrade(plugin),
            entered: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl ServerStoppingHandler for WasmServerStopping {
    fn poll<'a>(
        &'a self,
        server: &'a Arc<Server>,
        deadline: Instant,
    ) -> BoxFuture<'a, Result<bool, String>> {
        let plugin = self.plugin.upgrade();
        let server = Arc::clone(server);
        let entered = Arc::clone(&self.entered);
        entered.store(false, Ordering::Release);
        Box::pin(async move {
            let Some(plugin) = plugin else {
                return Ok(false);
            };
            call_server_stopping(&plugin, server, deadline, entered)
                .await
                .map_err(|error| format!("{error:#}"))
        })
    }

    fn abort(&self) {
        // If still waiting for root admission, cancel the queued call without
        // destroying a healthy store or skipping its normal unload.
        if !self.entered.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(plugin) = self.plugin.upgrade() {
            plugin.task_scheduler.disable_plugin(&plugin);
            plugin.store.abort();
            plugin.engine.increment_epoch();
        }
    }
}
