use crate::entity::player::Player;
use std::sync::{Arc, Mutex, Weak};
use uuid::Uuid;

pub struct StorageGrant {
    id: u64,
    owner: String,
    issuer: Weak<()>,
    delegate: String,
    player: Weak<Player>,
    uuid: Uuid,
    storage: u64,
}

impl StorageGrant {
    pub(super) fn key(&self, slot: u32) -> super::SharedSlot<'_> {
        super::SharedSlot {
            owner: &self.owner,
            storage: self.storage,
            slot,
        }
    }

    pub(super) fn matches_player(&self, player: &Player) -> bool {
        std::ptr::eq(self.player.as_ptr(), player) && !player.client.closed()
    }
}

#[derive(Default)]
struct Registry {
    next: u64,
    entries: Vec<Arc<StorageGrant>>,
}

#[derive(Default)]
pub struct StorageGrants(Mutex<Registry>);

impl StorageGrants {
    pub fn issue(
        &self,
        owner: &str,
        issuer: &Arc<()>,
        delegate: &str,
        player: &Arc<Player>,
        storage: u64,
    ) -> Option<u64> {
        if owner.is_empty() || owner.len() > 96 || delegate.is_empty() || delegate.len() > 96 {
            return None;
        }
        let mut registry = self.0.lock().ok()?;
        registry.entries.retain(|entry| {
            Arc::strong_count(entry) > 1
                || (entry.issuer.strong_count() > 0 && entry.player.strong_count() > 0)
        });
        let session = Arc::downgrade(player);
        let instance = Arc::downgrade(issuer);
        if let Some(existing) = registry.entries.iter().find(|e| {
            e.owner == owner
                && e.storage == storage
                && e.delegate == delegate
                && e.player.ptr_eq(&session)
                && e.issuer.ptr_eq(&instance)
        }) {
            return Some(existing.id);
        }
        if registry.entries.len() >= 4096 {
            return None;
        }
        let id = registry.next.checked_add(1)?;
        registry.next = id;
        registry.entries.push(Arc::new(StorageGrant {
            id,
            owner: owner.into(),
            issuer: instance,
            delegate: delegate.into(),
            player: session,
            uuid: player.gameprofile.id,
            storage,
        }));
        Some(id)
    }

    /// Keep the returned reference on the blocking worker through the final disk write.
    pub fn acquire(
        &self,
        id: u64,
        delegate: &str,
        player: &Arc<Player>,
    ) -> Option<Arc<StorageGrant>> {
        let registry = self.0.lock().ok()?;
        let entry = registry.entries.iter().find(|e| e.id == id)?;
        (entry.delegate == delegate
            && entry.matches_player(player)
            && entry.issuer.strong_count() > 0)
            .then(|| entry.clone())
    }

    /// No guest callback or disk wait while the issuer holds its membership lock.
    pub fn revoke(&self, owner: &str, storage: Option<u64>, player: Option<Uuid>) -> bool {
        let Ok(mut registry) = self.0.lock() else {
            return false;
        };
        let matches = |e: &Arc<StorageGrant>| {
            e.owner == owner
                && storage.is_none_or(|id| id == e.storage)
                && player.is_none_or(|id| id == e.uuid)
        };
        if registry
            .entries
            .iter()
            .any(|e| matches(e) && Arc::strong_count(e) > 1)
        {
            return false;
        }
        registry.entries.retain(|e| !matches(e));
        true
    }
}
