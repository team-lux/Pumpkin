use super::{PlayerDataError as Error, PlayerDataStorage};
use pumpkin_nbt::compound::NbtCompound;
use std::collections::{BTreeSet, HashMap};
use std::{fs, io, path::PathBuf, sync::RwLockReadGuard};
use tempfile::NamedTempFile;
use uuid::Uuid;

pub(super) type SlotIndex = HashMap<String, BTreeSet<u32>>;

const JOURNAL: &str = "shared-transfer.pending";

pub(super) enum Recovery {
    Unknown,
    Player(Uuid),
    Clean,
}

impl Recovery {
    fn unrelated(&self, player: Option<Uuid>) -> bool {
        matches!((self, player), (Self::Player(owner), Some(id)) if *owner != id)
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

impl PlayerDataStorage {
    pub(super) fn ready(
        &self,
        player: Option<Uuid>,
    ) -> Result<RwLockReadGuard<'_, Recovery>, Error> {
        loop {
            let guard = self.recovery_pending.read().map_err(|_| invalid())?;
            if matches!(*guard, Recovery::Clean) || guard.unrelated(player) {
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
                if matches!(pending, Recovery::Player(id) if *id != owner) {
                    *pending = Recovery::Unknown;
                    return Err(invalid());
                }
                *pending = Recovery::Player(owner);
                self.apply(&record, None).map_err(io::Error::other)?;
            } else if self.data_path.try_exists()? {
                self.sync_directory()?;
            }
            *pending = Recovery::Clean;
        }
        Ok(())
    }

    fn apply(
        &self,
        record: &NbtCompound,
        prepared: Option<(NamedTempFile, NamedTempFile)>,
    ) -> Result<(), Error> {
        let uuid = Uuid::parse_str(record.get_string("Player").ok_or_else(invalid)?)
            .map_err(|_| invalid())?;
        let key = SharedSlot {
            owner: record.get_string("Owner").ok_or_else(invalid)?,
            storage: record
                .get_long("Storage")
                .ok_or_else(invalid)?
                .cast_unsigned(),
            slot: record.get_int("Slot").ok_or_else(invalid)?.cast_unsigned(),
        };
        let path = key.path(self)?;
        let player = record.get_compound("Data").ok_or_else(invalid)?;
        let slot = record.get_compound("Shared").ok_or_else(invalid)?;
        revision(slot)?;
        let (player_file, slot_file) = match prepared {
            Some(files) => files,
            None => (self.stage(player.clone())?, self.stage(slot.clone())?),
        };
        self.sync_directory()?;
        // Both replacements share the journal directory. Keep the durable
        // record until one directory sync has covered both renames.
        player_file
            .persist(self.get_player_data_path(&uuid))
            .map_err(|e| e.error)?;
        slot_file.persist(&path).map_err(|e| e.error)?;
        self.sync_directory()?;
        if let Some(index) = self.shared_index.lock().map_err(|_| invalid())?.as_mut() {
            let slots = index.entry(key.prefix()?).or_default();
            if slot.get("Item").is_some() {
                slots.insert(key.slot);
            } else {
                slots.remove(&key.slot);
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
        let _guard = self.ready(None)?;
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
        let _guard = self.ready(None)?;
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
            let data =
                Self::read_data(&SharedSlot { slot, ..key }.path(self)?)?.ok_or_else(invalid)?;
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

    /// A published record owns both after-images, even if installation must finish on restart.
    pub fn save_shared_slot(
        &self,
        uuid: Uuid,
        player: NbtCompound,
        key: SharedSlot<'_>,
        expected: i64,
        mut slot: NbtCompound,
    ) -> Result<bool, Error> {
        if !self.save_enabled || !cfg!(unix) || expected < 0 {
            return Err(invalid());
        }
        let path = key.path(self)?;
        slot.put_long("Revision", expected.checked_add(1).ok_or_else(invalid)?);
        // Stage privately before serializing publication; only a matching revision may install.
        let prepared = (self.stage(player.clone())?, self.stage(slot.clone())?);
        let mut record = NbtCompound::new();
        record.put_string("Player", uuid.to_string());
        record.put_string("Owner", key.owner.to_owned());
        record.put_long("Storage", key.storage.cast_signed());
        record.put_int("Slot", key.slot.cast_signed());
        record.put_compound("Data", player);
        record.put_compound("Shared", slot);
        let staged = self.stage(record.clone())?;
        // Check the combined depth and size against the actual recovery reader.
        if Self::read_data(staged.path())?.as_ref() != Some(&record) {
            return Err(invalid());
        }
        let mut pending = self.recovery_pending.write().map_err(|_| invalid())?;
        self.recover(&mut pending)?;
        let current = Self::read_data(&path)?
            .as_ref()
            .map(revision)
            .transpose()?
            .unwrap_or(0);
        if current != expected {
            return Ok(false);
        }
        staged
            .persist_noclobber(self.data_path.join(JOURNAL))
            .map_err(|e| e.error)?;
        *pending = Recovery::Player(uuid);
        self.apply(&record, Some(prepared))
            .map_err(|e| Error::Published(Box::new(e)))?;
        *pending = Recovery::Clean;
        Ok(true)
    }
}
