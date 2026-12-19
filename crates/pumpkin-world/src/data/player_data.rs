use pumpkin_nbt::compound::NbtCompound;
use std::fs::{File, create_dir_all};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use tracing::{debug, error};
use uuid::Uuid;

mod shared;
pub use shared::SharedSlot;

/// Manages the storage and retrieval of player data from disk and memory cache.
///
/// This struct provides functions to load and save player data to/from NBT files,
/// with a memory cache to handle player disconnections temporarily.
pub struct PlayerDataStorage {
    /// Path to the directory where player data is stored
    data_path: PathBuf,
    /// Whether player data saving is enabled
    save_enabled: bool,
    recovery_pending: RwLock<shared::Recovery>,
    shared_index: std::sync::Mutex<Option<shared::SlotIndex>>,
}

#[derive(Debug, thiserror::Error)]
pub enum PlayerDataError {
    #[error("IO error: {0}")]
    Io(#[from] io::Error),
    #[error("NBT error: {0}")]
    Nbt(String),
    #[error("player data replaced but directory sync failed: {0}")]
    DirectorySync(#[source] io::Error),
    #[error("shared transfer published but durability unconfirmed: {0}")]
    Published(#[source] Box<Self>),
}

impl PlayerDataStorage {
    /// Creates a new `PlayerDataStorage` with the specified data path and cache expiration time.
    pub fn new(data_path: impl Into<PathBuf>, enabled: bool) -> Self {
        let path = data_path.into();
        if !path.exists()
            && let Err(e) = create_dir_all(&path)
        {
            error!(
                "Failed to create player data directory at {}: {e}",
                path.display()
            );
        }

        Self {
            data_path: path,
            save_enabled: enabled,
            recovery_pending: RwLock::new(shared::Recovery::Unknown),
            shared_index: std::sync::Mutex::default(),
        }
    }

    #[must_use]
    pub const fn get_data_path(&self) -> &PathBuf {
        &self.data_path
    }

    #[must_use]
    pub const fn is_save_enabled(&self) -> bool {
        self.save_enabled
    }

    pub const fn set_save_enabled(&mut self, enabled: bool) {
        self.save_enabled = enabled;
    }

    /// Returns the path for a player's data file based on their UUID.
    #[must_use]
    pub fn get_player_data_path(&self, uuid: &Uuid) -> PathBuf {
        self.get_data_path().join(format!("{uuid}.dat"))
    }

    /// Loads player data from NBT file or cache.
    ///
    /// This function first checks if player data exists in the cache.
    /// If not, it attempts to load the data from a .dat file on disk.
    ///
    /// # Arguments
    ///
    /// * `uuid` - The UUID of the player to load data for.
    ///
    /// # Returns
    ///
    /// A Result containing either the player's NBT data or an error.
    pub fn load_player_data(&self, uuid: &Uuid) -> Result<(bool, NbtCompound), PlayerDataError> {
        // If player data saving is disabled, return empty data
        if !self.is_save_enabled() {
            return Ok((false, NbtCompound::new()));
        }

        let _guard = self.ready(Some(*uuid))?;
        let path = self.get_player_data_path(uuid);
        let data = Self::read_data(&path)?;
        Ok((data.is_some(), data.unwrap_or_default()))
    }

    fn read_data(path: &Path) -> Result<Option<NbtCompound>, PlayerDataError> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(e) => {
                error!("Failed to open {}: {e}", path.display());
                return Err(PlayerDataError::Io(e));
            }
        };

        match pumpkin_nbt::nbt_compress::read_gzip_compound_tag(file) {
            Ok(nbt) => Ok(Some(nbt)),
            Err(e) => {
                error!("Failed to read {}: {e}", path.display());
                Err(PlayerDataError::Nbt(e.to_string()))
            }
        }
    }

    /// Saves player data to NBT file and updates cache.
    ///
    /// This function saves the player's data to a .dat file on disk and also
    /// updates the in-memory cache with the latest data.
    ///
    /// # Arguments
    ///
    /// * `uuid` - The UUID of the player to save data for.
    /// * `data` - The NBT compound data to save.
    ///
    /// # Returns
    ///
    /// A Result indicating success or the error that occurred.
    pub fn save_player_data(&self, uuid: &Uuid, data: NbtCompound) -> Result<(), PlayerDataError> {
        // Skip saving if disabled in config
        if !self.is_save_enabled() {
            return Ok(());
        }

        create_dir_all(&self.data_path)?;
        let staged = self.stage(data)?;
        let _guard = self.ready(Some(*uuid))?;
        self.install(&self.get_player_data_path(uuid), staged)?;
        debug!("Saved player data for {uuid} to disk");
        Ok(())
    }

    fn stage(&self, data: NbtCompound) -> Result<tempfile::NamedTempFile, PlayerDataError> {
        let mut pending = tempfile::NamedTempFile::new_in(&self.data_path)?;
        pumpkin_nbt::nbt_compress::write_gzip_compound_tag(data, &mut pending)
            .map_err(|e| PlayerDataError::Nbt(e.to_string()))?;
        pending.as_file().sync_all()?;
        Ok(pending)
    }

    fn install(
        &self,
        path: &Path,
        pending: tempfile::NamedTempFile,
    ) -> Result<(), PlayerDataError> {
        pending.persist(path).map_err(|e| e.error)?;
        self.sync_directory()
            .map_err(PlayerDataError::DirectorySync)
    }

    fn sync_directory(&self) -> io::Result<()> {
        #[cfg(unix)]
        File::open(&self.data_path)?.sync_all()?;
        Ok(())
    }
}
