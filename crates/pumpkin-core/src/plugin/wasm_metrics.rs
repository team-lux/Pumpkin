use std::{
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Instant,
};
static ACTIVE: AtomicU64 = AtomicU64::new(0);
static PEAK: AtomicU64 = AtomicU64::new(0);
static CALLS: AtomicU64 = AtomicU64::new(0);
static MICROS: AtomicU64 = AtomicU64::new(0);
static SKIPPED: AtomicU64 = AtomicU64::new(0);

pub fn skipped_translation() {
    SKIPPED.fetch_add(1, Relaxed);
}

pub struct EventTimer(Instant);
impl EventTimer {
    #[must_use]
    pub fn start() -> Self {
        PEAK.fetch_max(ACTIVE.fetch_add(1, Relaxed) + 1, Relaxed);
        Self(Instant::now())
    }
}
impl Drop for EventTimer {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Relaxed);
        MICROS.fetch_add(self.0.elapsed().as_micros() as u64, Relaxed);
        CALLS.fetch_add(1, Relaxed);
    }
}
pub(crate) fn stats() -> String {
    let calls = CALLS.load(Relaxed);
    format!(
        "Wasm events since startup: {calls} finished, {} in flight (peak {}), {} µs mean incl. waits, {} translations skipped",
        ACTIVE.load(Relaxed),
        PEAK.load(Relaxed),
        MICROS.load(Relaxed) / calls.max(1),
        SKIPPED.load(Relaxed)
    )
}
