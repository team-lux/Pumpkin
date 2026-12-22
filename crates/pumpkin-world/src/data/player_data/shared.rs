use super::{PlayerDataError as Error, PlayerDataStorage};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::{fs, io, path::PathBuf, sync::RwLockReadGuard};
use uuid::Uuid;

pub(super) type SlotIndex = HashMap<String, BTreeSet<u32>>;

const JOURNAL: &str = "shared-transfer.pending";

pub(super) enum Recovery {
    Unknown,
    Player(Uuid),
    Buffered {
        player: Uuid,
        prefix: String,
        slots: BTreeMap<u32, NbtCompound>,
    },
    Clean,
}

impl Recovery {
    fn unrelated(&self, player: Option<Uuid>) -> bool {
        matches!((self, player), (Self::Player(owner) | Self::Buffered { player: owner, .. }, Some(id)) if *owner != id)
    }

    fn slot(&self, key: SharedSlot<'_>) -> Result<Option<&NbtCompound>, Error> {
        if let Self::Buffered { prefix, slots, .. } = self
            && key.prefix()? == *prefix
        {
            return Ok(slots.get(&key.slot));
        }
        Ok(None)
    }
}

#[derive(Clone, Copy)]
pub struct SharedSlot<'a> {
    pub owner: &'a str,
    pub storage: u64,
    pub slot: u32,
}

impl SharedSlot<'_> {
    fn prefix(self) -> Result<String, Error> {
        if self.owner.is_empty() || self.owner.len() > 96 {
            return Err(Error::Nbt("Invalid storage owner".into()));
        }
        let mut name = String::from("shared-");
        for byte in self.owner.bytes() {
            use std::fmt::Write;
            write!(name, "{byte:02x}").map_err(|_| invalid())?;
        }
        Ok(format!("{name}-{}", self.storage))
    }
    fn path(self, store: &PlayerDataStorage) -> Result<PathBuf, Error> {
        Ok(store
            .data_path
            .join(format!("{}-{}.nbt", self.prefix()?, self.slot)))
    }
}

fn invalid() -> Error {
    Error::Nbt("Invalid shared slot or transfer record".into())
}

fn revision(data: &NbtCompound) -> Result<i64, Error> {
    data.get_long("Revision")
        .filter(|v| *v > 0)
        .ok_or_else(invalid)
}

fn decode_entry<'a>(
    source: &'a NbtCompound,
    store: &PlayerDataStorage,
) -> Result<(SharedSlot<'a>, &'a NbtCompound, PathBuf), Error> {
    let key = SharedSlot {
        owner: source.get_string("Owner").ok_or_else(invalid)?,
        storage: source
            .get_long("Storage")
            .ok_or_else(invalid)?
            .cast_unsigned(),
        slot: source.get_int("Slot").ok_or_else(invalid)?.cast_unsigned(),
    };
    let path = key.path(store)?;
    let slot = source.get_compound("Shared").ok_or_else(invalid)?;
    revision(slot)?;
    Ok((key, slot, path))
}

fn decode_entries<'a>(
    record: &'a NbtCompound,
    store: &PlayerDataStorage,
) -> Result<Vec<(SharedSlot<'a>, &'a NbtCompound, PathBuf)>, Error> {
    let mut entries = Vec::new();
    if let Some(updates) = record.get("Updates") {
        let updates = updates.extract_list().ok_or_else(invalid)?;
        if updates.is_empty() || updates.len() > 54 {
            return Err(invalid());
        }
        for update in updates {
            let update = update.extract_compound().ok_or_else(invalid)?;
            entries.push(decode_entry(update, store)?);
        }
    } else {
        entries.push(decode_entry(record, store)?);
    }
    let first = entries[0].0;
    let mut seen = BTreeSet::new();
    for (key, ..) in &entries {
        if key.owner != first.owner || key.storage != first.storage || !seen.insert(key.slot) {
            return Err(invalid());
        }
    }
    Ok(entries)
}

impl PlayerDataStorage {
    pub(super) fn ready(
        &self,
        player: Option<Uuid>,
    ) -> Result<RwLockReadGuard<'_, Recovery>, Error> {
        loop {
            let guard = self.recovery_pending.read().map_err(|_| invalid())?;
            if matches!(*guard, Recovery::Clean)
                || guard.unrelated(player)
                || (player.is_none() && matches!(*guard, Recovery::Buffered { .. }))
            {
                return Ok(guard);
            }
            drop(guard);
            let mut pending = self.recovery_pending.write().map_err(|_| invalid())?;
            if let Err(error) = self.recover(&mut pending)
                && !pending.unrelated(player)
            {
                return Err(error);
            }
        }
    }

    fn recover(&self, pending: &mut Recovery) -> Result<(), Error> {
        if !matches!(pending, Recovery::Clean) {
            // A previous transfer's directory error must never signal that a new save committed.
            if let Some(record) = Self::read_data(&self.data_path.join(JOURNAL))? {
                let owner = Uuid::parse_str(record.get_string("Player").ok_or_else(invalid)?)
                    .map_err(|_| invalid())?;
                if matches!(pending, Recovery::Player(id) | Recovery::Buffered {player: id, ..} if *id != owner)
                {
                    *pending = Recovery::Unknown;
                    return Err(invalid());
                }
                *pending = Recovery::Player(owner);
                self.apply(&record).map_err(io::Error::other)?;
            } else if matches!(pending, Recovery::Buffered { .. }) {
                return Err(invalid());
            } else if self.data_path.try_exists()? {
                self.sync_directory()?;
            }
            *pending = Recovery::Clean;
        }
        Ok(())
    }

    fn apply(&self, record: &NbtCompound) -> Result<(), Error> {
        let uuid = Uuid::parse_str(record.get_string("Player").ok_or_else(invalid)?)
            .map_err(|_| invalid())?;
        let entries = decode_entries(record, self)?;
        let player = record.get_compound("Data").ok_or_else(invalid)?;
        let player_file = self.stage(player.clone())?;
        let mut slot_files = Vec::with_capacity(entries.len());
        for (_, slot, _) in &entries {
            slot_files.push(self.stage((*slot).clone())?);
        }
        self.sync_directory()?;
        // All replacements share the journal directory. Keep the durable
        // record until one directory sync has covered every rename.
        player_file
            .persist(self.get_player_data_path(&uuid))
            .map_err(|e| e.error)?;
        for (slot_file, (_, _, path)) in slot_files.into_iter().zip(&entries) {
            slot_file.persist(path).map_err(|e| e.error)?;
        }
        self.sync_directory()?;
        if let Some(index) = self.shared_index.lock().map_err(|_| invalid())?.as_mut() {
            for (key, slot, _) in &entries {
                let slots = index.entry(key.prefix()?).or_default();
                if slot.get("Item").is_some() {
                    slots.insert(key.slot);
                } else {
                    slots.remove(&key.slot);
                }
            }
        }
        fs::remove_file(self.data_path.join(JOURNAL))?;
        self.sync_directory()?;
        Ok(())
    }

    pub fn load_shared_slot(&self, key: SharedSlot<'_>) -> Result<Option<NbtCompound>, Error> {
        if !self.save_enabled {
            return Err(invalid());
        }
        let guard = self.ready(None)?;
        self.read_slot(&guard, key)
    }

    fn read_slot(
        &self,
        guard: &Recovery,
        key: SharedSlot<'_>,
    ) -> Result<Option<NbtCompound>, Error> {
        if let Some(slot) = guard.slot(key)? {
            return Ok(Some(slot.clone()));
        }
        let data = Self::read_data(&key.path(self)?)?;
        if let Some(slot) = &data {
            revision(slot)?;
        }
        Ok(data)
    }

    /// Count nonempty ranges beyond the configured capacity, returning the requested range start.
    pub fn shared_ranges(
        &self,
        key: SharedSlot<'_>,
        width: u8,
        ordinal: u32,
    ) -> Result<(u32, Option<u32>), Error> {
        if !self.save_enabled || width == 0 {
            return Err(invalid());
        }
        let guard = self.ready(None)?;
        let mut cache = self.shared_index.lock().map_err(|_| invalid())?;
        if cache.is_none() {
            let mut index = SlotIndex::new();
            for file in fs::read_dir(&self.data_path)? {
                let name = file?.file_name();
                if let Some((prefix, number)) = name
                    .to_str()
                    .and_then(|s| s.strip_suffix(".nbt"))
                    .and_then(|s| s.rsplit_once('-'))
                    && prefix.starts_with("shared-")
                    && let Ok(slot) = number.parse::<u32>()
                {
                    index.entry(prefix.to_owned()).or_default().insert(slot);
                }
            }
            *cache = Some(index);
        }
        let prefix = key.prefix()?;
        if let Recovery::Buffered {
            prefix: active,
            slots,
            ..
        } = &*guard
            && active == &prefix
        {
            cache
                .as_mut()
                .ok_or_else(invalid)?
                .entry(prefix.clone())
                .or_default()
                .extend(slots.keys().copied());
        }
        let Some(slots) = cache.as_mut().and_then(|index| index.get_mut(&prefix)) else {
            return Ok((0, None));
        };
        let mut count = 0u32;
        let mut requested = None;
        let mut last = None;
        let mut empty = Vec::new();
        for &slot in slots.range(key.slot..) {
            let first = slot - (slot - key.slot) % u32::from(width);
            if last == Some(first) {
                continue;
            }
            let data = self
                .read_slot(&guard, SharedSlot { slot, ..key })?
                .ok_or_else(invalid)?;
            revision(&data)?;
            if data.get("Item").is_none() {
                empty.push(slot);
                continue;
            }
            last = Some(first);
            if count == ordinal {
                requested = Some(first);
            }
            count = count.checked_add(1).ok_or_else(invalid)?;
        }
        for slot in empty {
            slots.remove(&slot);
        }
        Ok((count, requested))
    }

    /// A published record owns every after-image, even if installation must finish on restart.
    pub fn save_shared_slots(
        &self,
        uuid: Uuid,
        player: NbtCompound,
        updates: Vec<(SharedSlot<'_>, i64, NbtCompound)>,
    ) -> Result<bool, Error> {
        if !self.save_enabled || !cfg!(unix) || updates.is_empty() || updates.len() > 54 {
            return Err(invalid());
        }
        let owner = updates[0].0.owner;
        let storage = updates[0].0.storage;
        let mut seen = BTreeSet::new();
        for (key, expected, _) in &updates {
            if key.owner != owner
                || key.storage != storage
                || *expected < 0
                || !seen.insert(key.slot)
            {
                return Err(invalid());
            }
            key.path(self)?;
        }
        let prefix = updates[0].0.prefix()?;
        let mut pending = self.recovery_pending.write().map_err(|_| invalid())?;
        // Keep the existing replay format: one player, one vault, at most 54 cells.
        let mut slots = match &*pending {
            Recovery::Buffered {
                player,
                prefix: active,
                slots,
            } if *player == uuid
                && *active == prefix
                && slots.len()
                    + seen
                        .iter()
                        .filter(|slot| !slots.contains_key(*slot))
                        .count()
                    <= 54 =>
            {
                slots.clone()
            }
            _ => {
                self.recover(&mut pending)?;
                BTreeMap::new()
            }
        };
        for (key, expected, mut slot) in updates {
            let current = self
                .read_slot(&pending, key)?
                .as_ref()
                .map(revision)
                .transpose()?
                .unwrap_or(0);
            if current != expected {
                return Ok(false);
            }
            slot.put_long("Revision", expected.checked_add(1).ok_or_else(invalid)?);
            slots.insert(key.slot, slot);
        }
        let mut entries = Vec::with_capacity(slots.len());
        for (&number, slot) in &slots {
            let mut entry = NbtCompound::new();
            entry.put_string("Owner", owner.to_owned());
            entry.put_long("Storage", storage.cast_signed());
            entry.put_int("Slot", number.cast_signed());
            entry.put_compound("Shared", slot.clone());
            entries.push(entry);
        }
        let mut record = NbtCompound::new();
        record.put_string("Player", uuid.to_string());
        record.put_compound("Data", player);
        if entries.len() == 1 {
            record
                .child_tags
                .extend(entries.pop().ok_or_else(invalid)?.child_tags);
        } else {
            record.put_list(
                "Updates",
                entries.into_iter().map(NbtTag::Compound).collect(),
            );
        }
        let staged = self.stage(record.clone())?;
        // Check the combined depth and size against the actual recovery reader.
        if Self::read_data(staged.path())?.as_ref() != Some(&record) {
            return Err(invalid());
        }
        let path = self.data_path.join(JOURNAL);
        if matches!(*pending, Recovery::Buffered { .. }) {
            staged.persist(path).map_err(|e| e.error)?;
        } else {
            staged.persist_noclobber(path).map_err(|e| e.error)?;
        }
        *pending = Recovery::Player(uuid);
        self.sync_directory()
            .map_err(|e| Error::Published(Box::new(e.into())))?;
        *pending = Recovery::Buffered {
            player: uuid,
            prefix,
            slots,
        };
        Ok(true)
    }

    pub fn save_shared_slot(
        &self,
        uuid: Uuid,
        player: NbtCompound,
        key: SharedSlot<'_>,
        expected: i64,
        slot: NbtCompound,
    ) -> Result<bool, Error> {
        self.save_shared_slots(uuid, player, vec![(key, expected, slot)])
    }
}
