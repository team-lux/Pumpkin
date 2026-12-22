//! Host-owned admission for plugin-submitted server console commands.
//!
//! Submission is synchronous and only reserves a bounded queue entry and result
//! slot for the calling plugin load. A detached Tokio worker, created outside
//! the guest's reentry chain, dispatches queued commands under the existing
//! console command lock. The admission state lock is never held across a guest
//! callback or command dispatch; the existing console command lock serializes
//! `ServerCommandEvent` and dispatch with normal console commands.
//!
//! After `ServerCommandEvent` returns, the worker rechecks unload and observed
//! stop cancellation under the admission lock. Unload closes the load under
//! that same lock, synchronizing the unload/dispatch boundary: entries not yet
//! committed are cancelled and never dispatched. Server stop is only observed
//! when checked under that lock, not synchronized with concurrent stop-token
//! cancellation; if stop is not observed before commit, dispatch may proceed
//! even though stop begins. Firing the event and running a plugin command can
//! call back into the guest; the admission lock is released for both. Once
//! dispatch is committed, unload and stop do not recall it, and unload does not
//! wait for an in-flight dispatch to return. The worker reports only whether
//! dispatch was committed, never that the command succeeded or had any effect.
//!
//! Queue entries, key reservations, and results belong to one plugin load.
//! Unload and observed server stop clear queued work and results without
//! replay; `take-result` also clears results when it observes server stop.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, TryLockError,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::{
    dispatch_console_command, fire_console_command_event,
    plugin::{Context, mailbox::try_read_plugins, permissions},
    server::Server,
};

/// Maximum UTF-8 byte length of an idempotency key.
pub const MAX_CONSOLE_COMMAND_KEY_BYTES: usize = 256;
/// Maximum UTF-8 byte length of a submitted command, before trimming.
pub const MAX_CONSOLE_COMMAND_BYTES: usize = 2000;
const MAX_QUEUED_COMMANDS: usize = 64;
const MAX_RESULT_RESERVATIONS: usize = 128;

/// Immediate admission result for one console command submission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleCommandSubmitResult {
    Accepted,
    Duplicate,
    Busy,
    Denied,
    Unavailable,
}

/// Outcome of one admitted command. Only dispatch commitment or cancellation is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleCommandDispatchResult {
    /// Committed to the host dispatcher after `ServerCommandEvent` returned not
    /// cancelled and unload was not closed before the dispatch boundary.
    Dispatched,
    /// Not committed to dispatch: event cancelled, unload closed the load
    /// first, or server stop was observed before the boundary.
    Cancelled,
}

struct PendingCommand {
    key: String,
    command: String,
}

enum ResultSlot {
    Queued,
    Dispatching,
    Finished(ConsoleCommandDispatchResult),
}

enum AfterEvent {
    Dispatch,
    Next,
    Stop,
}

fn resolve_after_event(
    server: &Server,
    admission: &ConsoleCommandAdmission,
    token: u64,
    key: &str,
    event_allowed: bool,
) -> AfterEvent {
    // Unload close uses this lock, so unload and dispatch commit are ordered.
    // Stop-token cancellation does not use this lock; stop is only observed here.
    let mut state = admission.lock_state();
    if state.closed || server.is_stopping() {
        if !state.closed {
            state.close();
        }
        clear_worker_token(&mut state, token);
        return AfterEvent::Stop;
    }
    if !event_allowed {
        if let Some(slot) = state.results.get_mut(key)
            && matches!(slot, ResultSlot::Queued)
        {
            *slot = ResultSlot::Finished(ConsoleCommandDispatchResult::Cancelled);
        }
        return AfterEvent::Next;
    }
    match state.results.get_mut(key) {
        Some(slot) if matches!(slot, ResultSlot::Queued) => {
            *slot = ResultSlot::Dispatching;
            AfterEvent::Dispatch
        }
        _ => {
            clear_worker_token(&mut state, token);
            AfterEvent::Stop
        }
    }
}

#[derive(Default)]
struct AdmissionState {
    queue: VecDeque<PendingCommand>,
    results: HashMap<String, ResultSlot>,
    worker_token: Option<u64>,
    closed: bool,
}

impl AdmissionState {
    fn cancel_queued(&mut self) {
        for slot in self.results.values_mut() {
            if matches!(slot, ResultSlot::Queued) {
                *slot = ResultSlot::Finished(ConsoleCommandDispatchResult::Cancelled);
            }
        }
        self.queue.clear();
    }

    fn close(&mut self) {
        self.closed = true;
        self.queue.clear();
        self.results.clear();
    }
}

/// Per-load console command queue and result reservations.
#[derive(Default)]
pub struct ConsoleCommandAdmission {
    state: Mutex<AdmissionState>,
    next_worker_token: AtomicU64,
}

impl ConsoleCommandAdmission {
    fn lock_state(&self) -> MutexGuard<'_, AdmissionState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn try_lock_state(&self) -> Result<MutexGuard<'_, AdmissionState>, ()> {
        match self.state.try_lock() {
            Ok(state) => Ok(state),
            Err(TryLockError::WouldBlock) => Err(()),
            Err(TryLockError::Poisoned(error)) => Ok(error.into_inner()),
        }
    }

    /// Cancels pending work and refuses further submissions for this load.
    pub(crate) fn close(&self) {
        self.lock_state().close();
    }
}

fn validate_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_CONSOLE_COMMAND_KEY_BYTES
        && !key.chars().any(char::is_control)
}

fn validated_command(command: &str) -> Option<String> {
    if command.len() > MAX_CONSOLE_COMMAND_BYTES || command.chars().any(char::is_control) {
        return None;
    }
    let command = command.trim();
    (!command.is_empty()).then(|| command.to_owned())
}

fn permission_granted(context: &Context) -> bool {
    permissions::optional_permission_granted(
        &context.server.advanced_config.plugins,
        context.get_metadata(),
        permissions::MANAGEMENT_CONSOLE_COMMAND_SUBMIT,
    )
}

impl Context {
    /// Submits one console command without blocking or invoking a guest callback.
    #[must_use]
    pub fn submit_console_command(&self, key: &str, command: &str) -> ConsoleCommandSubmitResult {
        if !permission_granted(self) {
            return ConsoleCommandSubmitResult::Denied;
        }
        if !validate_key(key) {
            return ConsoleCommandSubmitResult::Denied;
        }
        let Some(command) = validated_command(command) else {
            return ConsoleCommandSubmitResult::Denied;
        };
        let server = &self.server;
        if server.is_stopping() {
            return ConsoleCommandSubmitResult::Unavailable;
        }

        let (admission, worker_token) = {
            let Ok(plugins) = try_read_plugins(&self.plugin_manager) else {
                return ConsoleCommandSubmitResult::Busy;
            };
            let Some(index) = self.active_caller_index(&plugins) else {
                return ConsoleCommandSubmitResult::Unavailable;
            };
            let plugin = &plugins[index];
            if !plugin.is_active {
                return ConsoleCommandSubmitResult::Unavailable;
            }
            let admission = Arc::clone(&plugin.console_admission);
            let Ok(mut state) = admission.try_lock_state() else {
                return ConsoleCommandSubmitResult::Busy;
            };
            if state.closed {
                return ConsoleCommandSubmitResult::Unavailable;
            }
            if state.results.contains_key(key) {
                return ConsoleCommandSubmitResult::Duplicate;
            }
            if state.queue.len() >= MAX_QUEUED_COMMANDS
                || state.results.len() >= MAX_RESULT_RESERVATIONS
            {
                return ConsoleCommandSubmitResult::Busy;
            }
            state.results.insert(key.to_owned(), ResultSlot::Queued);
            state.queue.push_back(PendingCommand {
                key: key.to_owned(),
                command,
            });
            let worker_token = state.worker_token.is_none().then(|| {
                let token = admission.next_worker_token.fetch_add(1, Ordering::Relaxed) + 1;
                state.worker_token = Some(token);
                token
            });
            drop(state);
            (admission, worker_token)
        };

        if let Some(token) = worker_token {
            // A fresh Tokio task does not inherit the guest's reentry context.
            server
                .runtime
                .spawn(run_worker(Arc::clone(server), admission, token));
        }
        ConsoleCommandSubmitResult::Accepted
    }

    /// Takes a completed dispatch result, if any, and releases its reservation.
    #[must_use]
    pub fn take_console_command_result(&self, key: &str) -> Option<ConsoleCommandDispatchResult> {
        if !permission_granted(self) || !validate_key(key) {
            return None;
        }
        let plugins = try_read_plugins(&self.plugin_manager).ok()?;
        let index = self.active_caller_index(&plugins)?;
        let plugin = &plugins[index];
        if !plugin.is_active {
            return None;
        }
        let admission = Arc::clone(&plugin.console_admission);
        let mut state = admission.try_lock_state().ok()?;
        if self.server.is_stopping() {
            state.close();
            return None;
        }
        match state.results.get(key) {
            Some(ResultSlot::Finished(result)) => {
                let result = *result;
                state.results.remove(key);
                Some(result)
            }
            Some(ResultSlot::Queued | ResultSlot::Dispatching) | None => None,
        }
    }
}

struct WorkerGuard {
    admission: Arc<ConsoleCommandAdmission>,
    token: u64,
    current: Option<String>,
}

impl WorkerGuard {
    const fn new(admission: Arc<ConsoleCommandAdmission>, token: u64) -> Self {
        Self {
            admission,
            token,
            current: None,
        }
    }

    fn enter(&mut self, key: &str) {
        self.current = Some(key.to_owned());
    }

    fn leave(&mut self) {
        self.current = None;
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        let mut state = self.admission.lock_state();
        if state.worker_token != Some(self.token) {
            return;
        }
        if let Some(key) = self.current.take()
            && let Some(slot) = state.results.get_mut(&key)
        {
            match slot {
                ResultSlot::Queued => {
                    *slot = ResultSlot::Finished(ConsoleCommandDispatchResult::Cancelled);
                }
                ResultSlot::Dispatching => {
                    *slot = ResultSlot::Finished(ConsoleCommandDispatchResult::Dispatched);
                }
                ResultSlot::Finished(_) => {}
            }
        }
        // The worker ended abnormally: cancel queued work rather than leave it pending or replay it.
        state.cancel_queued();
        state.worker_token = None;
    }
}

fn clear_worker_token(state: &mut AdmissionState, token: u64) {
    if state.worker_token == Some(token) {
        state.worker_token = None;
    }
}

async fn run_worker(server: Arc<Server>, admission: Arc<ConsoleCommandAdmission>, token: u64) {
    let mut worker = WorkerGuard::new(Arc::clone(&admission), token);
    loop {
        let entry = {
            let mut state = admission.lock_state();
            if state.closed || server.is_stopping() {
                if !state.closed {
                    state.close();
                }
                clear_worker_token(&mut state, token);
                return;
            }
            let Some(entry) = state.queue.pop_front() else {
                clear_worker_token(&mut state, token);
                return;
            };
            entry
        };
        worker.enter(&entry.key);

        let console_guard = tokio::select! {
            biased;
            () = server.stop_token.cancelled() => None,
            guard = server.console_command_lock.lock() => Some(guard),
        };
        let Some(console_guard) = console_guard else {
            let mut state = admission.lock_state();
            state.close();
            clear_worker_token(&mut state, token);
            worker.leave();
            return;
        };

        let ready = {
            let mut state = admission.lock_state();
            if state.closed || server.is_stopping() {
                if !state.closed {
                    state.close();
                }
                clear_worker_token(&mut state, token);
                false
            } else if matches!(state.results.get(&entry.key), Some(ResultSlot::Queued)) {
                true
            } else {
                clear_worker_token(&mut state, token);
                false
            }
        };
        if !ready {
            worker.leave();
            drop(console_guard);
            return;
        }

        let event_allowed = fire_console_command_event(&server, &entry.command).await;
        let outcome = resolve_after_event(&server, &admission, token, &entry.key, event_allowed);
        match outcome {
            AfterEvent::Dispatch => {}
            AfterEvent::Next => {
                worker.leave();
                drop(console_guard);
                continue;
            }
            AfterEvent::Stop => {
                worker.leave();
                drop(console_guard);
                return;
            }
        }

        dispatch_console_command(&server, &entry.command);
        {
            let mut state = admission.lock_state();
            if state.closed || server.is_stopping() {
                if !state.closed {
                    state.close();
                }
                clear_worker_token(&mut state, token);
            } else if let Some(slot) = state.results.get_mut(&entry.key)
                && matches!(slot, ResultSlot::Dispatching)
            {
                *slot = ResultSlot::Finished(ConsoleCommandDispatchResult::Dispatched);
            }
        }
        worker.leave();
        drop(console_guard);
    }
}
