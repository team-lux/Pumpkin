//! Non-reused identities and mutation generations for tracked inventory storage.

use std::sync::atomic::{AtomicU64, Ordering};

/// Process-unique identity for one tracked storage instance.
///
/// Identities are never reused. If the process-local counter exhausts, the
/// process aborts rather than hand out a previously used identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StorageIdentity(u64);

static NEXT_STORAGE_IDENTITY: AtomicU64 = AtomicU64::new(1);

impl StorageIdentity {
    pub fn next() -> Self {
        let identity = NEXT_STORAGE_IDENTITY
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                current.checked_add(1)
            })
            .unwrap_or_else(|_| std::process::abort());
        Self(identity)
    }
}

/// Advances a per-slot mutation generation without wrapping.
///
/// Wrapping could make a stale snapshot generation match again; aborting at
/// exhaustion keeps token comparison fail-closed.
pub fn next_generation(generation: u64) -> u64 {
    generation
        .checked_add(1)
        .unwrap_or_else(|| -> u64 { std::process::abort() })
}
