//! Dedicated server-stopping delivery for opted-in plugins.
//!
//! A plugin registers a handler after a successful load. Delivery runs at most
//! once per server during shutdown, before scheduler teardown, and is never
//! started by reload or ordinary unload. Each handler returns `true` to
//! request another poll of the same stopping
//! notification after the poll interval, until it returns `false` or the bounded
//! delivery window expires. Scheduled plugin tasks are suspended during the
//! window, and no save operation is run by the delivery itself.

use std::{
    sync::{
        Arc, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::sync::watch;
use tracing::warn;

use super::{BoxFuture, Context, PluginManager};
use crate::server::Server;

/// Bounded wall-clock window for dedicated server-stopping delivery.
pub const SERVER_STOPPING_WINDOW: Duration = Duration::from_secs(2);
/// Delay between dedicated polls for plugins that asked for another poll.
pub const SERVER_STOPPING_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// A runtime handler invoked for a plugin that opted in to stopping delivery.
pub trait ServerStoppingHandler: Send + Sync {
    /// Runs one dedicated stopping poll for `server`.
    ///
    /// `Ok(true)` requests another poll of the same stopping notification.
    fn poll<'a>(
        &'a self,
        server: &'a Arc<Server>,
        deadline: Instant,
    ) -> BoxFuture<'a, Result<bool, String>>;

    /// Releases store work left behind by a poll that outlived the delivery window.
    fn abort(&self) {}
}

pub(super) struct ServerStoppingState {
    started: AtomicBool,
    done: watch::Sender<bool>,
}

impl ServerStoppingState {
    pub(super) fn new() -> Self {
        let (done, _) = watch::channel(false);
        Self {
            started: AtomicBool::new(false),
            done,
        }
    }
}

struct DeliveryTarget {
    token: u64,
    name: String,
    context: Arc<Context>,
    handler: Arc<dyn ServerStoppingHandler>,
}

struct DeliveryDoneGuard {
    manager: Arc<PluginManager>,
}

impl Drop for DeliveryDoneGuard {
    fn drop(&mut self) {
        self.manager.server_stopping.done.send_replace(true);
    }
}

impl PluginManager {
    /// Registers a stopping handler for the loading plugin that owns `context`.
    ///
    /// Registration is refused once unload has closed the context or claimed
    /// the plugin record. The handler stays with that load only.
    pub fn register_server_stopping(
        &self,
        context: &Context,
        handler: Arc<dyn ServerStoppingHandler>,
    ) {
        if context.is_closed() {
            return;
        }
        let mut plugins = self.plugins.write().unwrap_or_else(PoisonError::into_inner);
        let Some(plugin) = plugins
            .iter_mut()
            .find(|plugin| std::ptr::eq(plugin.context.as_ref(), context) && !plugin.unloading)
        else {
            return;
        };
        plugin.server_stopping = Some(handler);
    }

    /// Delivers the server-stopping notification once for this server.
    ///
    /// Concurrent callers share the same delivery task and wait for it to
    /// finish, so a shutdown race cannot deliver twice or tear the scheduler
    /// down while the dedicated window is still running.
    pub(crate) async fn deliver_server_stopping(self: &Arc<Self>, server: &Arc<Server>) {
        let mut done = self.server_stopping.done.subscribe();
        if !self.server_stopping.started.swap(true, Ordering::AcqRel) {
            let guard = DeliveryDoneGuard {
                manager: Arc::clone(self),
            };
            let deadline = Instant::now() + SERVER_STOPPING_WINDOW;
            let server = Arc::clone(server);
            let runtime = server.runtime.clone();
            runtime.spawn(async move {
                guard.manager.run_server_stopping(&server, deadline).await;
            });
        }
        if !*done.borrow() {
            let _ = done.changed().await;
        }
    }

    fn is_server_stopping_target_active(&self, target: &DeliveryTarget) -> bool {
        let plugins = self.plugins.read().unwrap_or_else(PoisonError::into_inner);
        plugins.iter().any(|plugin| {
            plugin.token == target.token
                && plugin.is_active
                && !plugin.unloading
                && plugin.instance.is_some()
                && std::ptr::eq(plugin.context.as_ref(), target.context.as_ref())
                && !plugin.context.is_closed()
        })
    }

    async fn run_server_stopping(&self, server: &Arc<Server>, deadline: Instant) {
        let targets: Vec<DeliveryTarget> = {
            let plugins = self.plugins.read().unwrap_or_else(PoisonError::into_inner);
            plugins
                .iter()
                .filter(|plugin| {
                    plugin.is_active
                        && !plugin.unloading
                        && plugin.instance.is_some()
                        && !plugin.context.is_closed()
                        && plugin.server_stopping.is_some()
                })
                .filter_map(|plugin| {
                    plugin
                        .server_stopping
                        .as_ref()
                        .map(|handler| DeliveryTarget {
                            token: plugin.token,
                            name: plugin.metadata.name.clone(),
                            context: Arc::clone(&plugin.context),
                            handler: Arc::clone(handler),
                        })
                })
                .collect()
        };

        futures::future::join_all(targets.into_iter().map(|target| async move {
            while self.is_server_stopping_target_active(&target) {
                let now = Instant::now();
                if now >= deadline {
                    warn!(plugin = %target.name, "Plugin server-stopping delivery window expired");
                    return;
                }
                let remaining = deadline.saturating_duration_since(now);
                match tokio::time::timeout(remaining, target.handler.poll(server, deadline)).await {
                    Ok(Ok(true)) => {}
                    Ok(Ok(false)) => return,
                    Ok(Err(error)) => {
                        warn!(
                            plugin = %target.name,
                            %error,
                            "Plugin server-stopping handler failed"
                        );
                        return;
                    }
                    Err(_) => {
                        target.handler.abort();
                        warn!(
                            plugin = %target.name,
                            "Plugin server-stopping handler timed out"
                        );
                        return;
                    }
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                tokio::time::sleep(remaining.min(SERVER_STOPPING_POLL_INTERVAL)).await;
            }
        }))
        .await;
    }
}
