use super::{PlayerDataError as Error, PlayerDataStorage};
use pumpkin_nbt::compound::NbtCompound;
use std::{fs, io, path::PathBuf, sync::RwLockReadGuard};
use uuid::Uuid;

const JOURNAL: &str = "shared-transfer.pending";

#[derive(Clone, Copy)]
pub struct SharedSlot<'a> {
    pub owner: &'a str,
    pub storage: u64,
    pub slot: u32,
}

impl SharedSlot<'_> {
    fn path(self, store: &PlayerDataStorage) -> Result<PathBuf, Error> {
        if self.owner.is_empty() || self.owner.len() > 96 {
            return Err(Error::Nbt("Invalid storage owner".into()));
        }
        let mut name = String::from("shared-");
        for byte in self.owner.bytes() {
            use std::fmt::Write;
            write!(name, "{byte:02x}").map_err(|_| invalid())?;
        }
        Ok(store
            .data_path
            .join(format!("{name}-{}-{}.nbt", self.storage, self.slot)))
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
    pub(super) fn ready(&self) -> Result<RwLockReadGuard<'_, bool>, Error> {
        loop {
            let guard = self.recovery_pending.read().map_err(|_| invalid())?;
            if !*guard {
                return Ok(guard);
            }
            drop(guard);
            let mut pending = self.recovery_pending.write().map_err(|_| invalid())?;
            self.recover(&mut pending)?;
        }
    }

    fn recover(&self, pending: &mut bool) -> Result<(), Error> {
        if *pending {
            // A previous transfer's directory error must never signal that a new save committed.
            if let Some(record) = Self::read_data(&self.data_path.join(JOURNAL))? {
                self.apply(&record).map_err(io::Error::other)?;
            } else if self.data_path.try_exists()? {
                self.sync_directory()?;
            }
            *pending = false;
        }
        Ok(())
    }

    fn apply(&self, record: &NbtCompound) -> Result<(), Error> {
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
        self.sync_directory()?;
        self.replace(&self.get_player_data_path(&uuid), player.clone())?;
        self.replace(&path, slot.clone())?;
        fs::remove_file(self.data_path.join(JOURNAL))?;
        self.sync_directory()?;
        Ok(())
    }

    pub fn load_shared_slot(&self, key: SharedSlot<'_>) -> Result<Option<NbtCompound>, Error> {
        if !self.save_enabled {
            return Err(invalid());
        }
        let _guard = self.ready()?;
        let data = Self::read_data(&key.path(self)?)?;
        if let Some(slot) = &data {
            revision(slot)?;
        }
        Ok(data)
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
        if !self.save_enabled || !cfg!(unix) {
            return Err(invalid());
        }
        let path = key.path(self)?;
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
        slot.put_long("Revision", current.checked_add(1).ok_or_else(invalid)?);
        let mut record = NbtCompound::new();
        record.put_string("Player", uuid.to_string());
        record.put_string("Owner", key.owner.to_owned());
        record.put_long("Storage", key.storage.cast_signed());
        record.put_int("Slot", key.slot.cast_signed());
        record.put_compound("Data", player);
        record.put_compound("Shared", slot);
        let mut staged = tempfile::NamedTempFile::new_in(&self.data_path)?;
        pumpkin_nbt::nbt_compress::write_gzip_compound_tag(record.clone(), &mut staged)
            .map_err(|e| Error::Nbt(e.to_string()))?;
        staged.as_file().sync_all()?;
        // Check the combined depth and size against the actual recovery reader.
        if Self::read_data(staged.path())?.as_ref() != Some(&record) {
            return Err(invalid());
        }
        staged
            .persist_noclobber(self.data_path.join(JOURNAL))
            .map_err(|e| e.error)?;
        *pending = true;
        self.apply(&record)
            .map_err(|e| Error::Published(Box::new(e)))?;
        *pending = false;
        Ok(true)
    }
}
