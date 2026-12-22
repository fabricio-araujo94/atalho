//! On-disk persistence and lightweight in-memory test doubles.

use atalho_core::{
    AppConfig, AppEntry, AppError, CacheMetadata, Config, History, IndexCache, Persistence, Result,
};
use bincode::Options;
use serde::de::{SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
#[cfg(any(test, feature = "test-utils"))]
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

const INDEX_FILE: &str = "index.bin.zst";
const INDEX_MAGIC: &[u8; 8] = b"ATIDX001";
const INDEX_HEADER_SIZE: usize = 16;
const MAX_INDEX_COMPRESSED_BYTES: usize = 64 * 1024 * 1024;
const MAX_INDEX_UNCOMPRESSED_BYTES: usize = 256 * 1024 * 1024;
const MAX_INDEX_ENTRY_COUNT: usize = MAX_INDEX_UNCOMPRESSED_BYTES / std::mem::size_of::<AppEntry>();
const HISTORY_FILE: &str = "history.bin";
const ROTATED_HISTORY_FILE: &str = "history.1.bin";
const CONFIG_FILE: &str = "config.toml";
const HISTORY_ROTATE_ENTRIES: u64 = 10_000;
const HISTORY_RECORD_SIZE: usize = 24;

struct BoundedApps(Vec<AppEntry>);

impl<'de> Deserialize<'de> for BoundedApps {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct AppsVisitor;

        impl<'de> Visitor<'de> for AppsVisitor {
            type Value = BoundedApps;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a bounded sequence of application entries")
            }

            fn visit_seq<A>(self, mut sequence: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let count = sequence.size_hint().unwrap_or(0);
                if count > MAX_INDEX_ENTRY_COUNT {
                    return Err(serde::de::Error::custom(
                        "application entry count exceeds the limit",
                    ));
                }
                let mut entries = Vec::with_capacity(count);
                while let Some(entry) = sequence.next_element::<PersistedAppEntry>()? {
                    if entries.len() == MAX_INDEX_ENTRY_COUNT {
                        return Err(serde::de::Error::custom(
                            "application entry count exceeds the limit",
                        ));
                    }
                    entries.push(entry.into());
                }
                Ok(BoundedApps(entries))
            }
        }

        deserializer.deserialize_seq(AppsVisitor)
    }
}

#[derive(Deserialize)]
struct PersistedAppEntry {
    id: uuid::Uuid,
    name: String,
    normalized_name: String,
    executable_path: PathBuf,
    arguments: Option<String>,
    icon_path: Option<PathBuf>,
    source: atalho_core::AppSource,
    shortcut_path: Option<PathBuf>,
    requires_admin: bool,
    description: Option<String>,
    keywords: BoundedKeywords,
}

impl From<PersistedAppEntry> for AppEntry {
    fn from(entry: PersistedAppEntry) -> Self {
        Self {
            id: entry.id,
            name: entry.name,
            normalized_name: entry.normalized_name,
            executable_path: entry.executable_path,
            arguments: entry.arguments,
            icon_path: entry.icon_path,
            source: entry.source,
            shortcut_path: entry.shortcut_path,
            requires_admin: entry.requires_admin,
            description: entry.description,
            keywords: entry.keywords.0,
        }
    }
}

struct BoundedKeywords(Vec<String>);

impl<'de> Deserialize<'de> for BoundedKeywords {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct KeywordsVisitor;

        impl<'de> Visitor<'de> for KeywordsVisitor {
            type Value = BoundedKeywords;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a bounded sequence of application keywords")
            }

            fn visit_seq<A>(self, mut sequence: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let count = sequence.size_hint().unwrap_or(0);
                if count > MAX_INDEX_ENTRY_COUNT {
                    return Err(serde::de::Error::custom(
                        "application keyword count exceeds the limit",
                    ));
                }
                let mut keywords = Vec::with_capacity(count);
                while let Some(keyword) = sequence.next_element()? {
                    if keywords.len() == MAX_INDEX_ENTRY_COUNT {
                        return Err(serde::de::Error::custom(
                            "application keyword count exceeds the limit",
                        ));
                    }
                    keywords.push(keyword);
                }
                Ok(BoundedKeywords(keywords))
            }
        }

        deserializer.deserialize_seq(KeywordsVisitor)
    }
}

#[derive(Debug, Clone, Copy)]
struct HistoryRecord {
    id: Uuid,
}

/// Persistent storage rooted in `%LOCALAPPDATA%\\Atalho`.
///
/// Use [`FilePersistence::from_dir`] to select a custom directory, for example in tests.
pub struct FilePersistence {
    root: PathBuf,
    cache_lock: AsyncMutex<()>,
    index_count: Mutex<Option<usize>>,
    history_lock: AsyncMutex<()>,
    history_frequency: Mutex<Option<HashMap<Uuid, u32>>>,
    config_lock: Mutex<()>,
}

impl std::fmt::Debug for FilePersistence {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FilePersistence")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl FilePersistence {
    /// Resolves the platform-specific application data directory.
    ///
    /// # Errors
    /// Returns an I/O error with path context if `LOCALAPPDATA` is unavailable.
    pub fn new() -> Result<Self> {
        let local_app_data = std::env::var_os("LOCALAPPDATA").ok_or_else(|| {
            AppError::io_failed("LOCALAPPDATA is not set; cannot resolve persistence directory")
        })?;
        Ok(Self::from_dir(PathBuf::from(local_app_data).join("Atalho")))
    }

    /// Creates persistence rooted at the supplied directory.
    #[must_use]
    pub fn from_dir(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            cache_lock: AsyncMutex::new(()),
            index_count: Mutex::new(None),
            history_lock: AsyncMutex::new(()),
            history_frequency: Mutex::new(None),
            config_lock: Mutex::new(()),
        }
    }

    fn file_path(&self, file_name: &str) -> PathBuf {
        self.root.join(file_name)
    }

    /// Loads the saved configuration, returning `None` when no config file exists.
    ///
    /// # Errors
    /// Returns an I/O error when the configuration file cannot be read or parsed.
    pub fn load_optional_config(&self) -> Result<Option<AppConfig>> {
        let _guard = self
            .config_lock
            .lock()
            .map_err(|error| AppError::io_failed(format!("config lock: {error}")))?;
        let path = self.file_path(CONFIG_FILE);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(path_error(&path, error)),
        };
        let contents = String::from_utf8(bytes).map_err(|error| {
            AppError::io_failed(format!("{}: config is not UTF-8: {error}", path.display()))
        })?;
        toml::from_str(&contents).map(Some).map_err(|error| {
            AppError::io_failed(format!("{}: parse TOML: {error}", path.display()))
        })
    }

    fn cached_index_count(&self) -> Result<Option<usize>> {
        self.index_count
            .lock()
            .map(|count| *count)
            .map_err(|error| AppError::io_failed(format!("index count lock: {error}")))
    }

    fn cache_index_count(&self, count: usize) -> Result<()> {
        *self
            .index_count
            .lock()
            .map_err(|error| AppError::io_failed(format!("index count lock: {error}")))? =
            Some(count);
        Ok(())
    }

    async fn save_index(&self, entries: &[AppEntry]) -> Result<()> {
        let path = self.file_path(INDEX_FILE);
        let path_context = path.display().to_string();
        let entries = entries.to_vec();
        let bytes = tokio::task::spawn_blocking(move || {
            let serialized = bincode::serialize(&entries).map_err(|error| {
                AppError::io_failed(format!("{path_context}: serialize index: {error}"))
            })?;
            if serialized.len() > MAX_INDEX_UNCOMPRESSED_BYTES {
                return Err(invalid_index_data(
                    Path::new(&path_context),
                    "serialized index exceeds the 256 MiB limit",
                ));
            }
            let compressed =
                zstd::stream::encode_all(serialized.as_slice(), 0).map_err(|error| {
                    AppError::io_failed(format!("{path_context}: compress index: {error}"))
                })?;
            if compressed.len() > MAX_INDEX_COMPRESSED_BYTES {
                return Err(invalid_index_data(
                    Path::new(&path_context),
                    "compressed index exceeds the 64 MiB limit",
                ));
            }
            let count = u64::try_from(entries.len()).map_err(|error| {
                AppError::io_failed(format!("{path_context}: index entry count: {error}"))
            })?;
            let mut index = Vec::with_capacity(INDEX_HEADER_SIZE + compressed.len());
            index.extend_from_slice(INDEX_MAGIC);
            index.extend_from_slice(&count.to_le_bytes());
            index.extend_from_slice(&compressed);
            Ok::<Vec<u8>, AppError>(index)
        })
        .await
        .map_err(|error| {
            AppError::io_failed(format!("index compression task failed: {error}"))
        })??;
        atomic_write(&path, &bytes).await
    }

    async fn load_index(&self) -> Result<Option<Vec<AppEntry>>> {
        let path = self.file_path(INDEX_FILE);
        let file = match tokio::fs::File::open(&path).await {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(path_error(&path, error)),
        };
        let mut compressed = Vec::new();
        file.take(u64::try_from(MAX_INDEX_COMPRESSED_BYTES + 1).unwrap_or(u64::MAX))
            .read_to_end(&mut compressed)
            .await
            .map_err(|error| path_error(&path, error))?;
        if compressed.len() > MAX_INDEX_COMPRESSED_BYTES {
            return Err(invalid_index_data(
                &path,
                "compressed index exceeds the 64 MiB limit",
            ));
        }
        let expected_count = if compressed.starts_with(INDEX_MAGIC) {
            if compressed.len() < INDEX_HEADER_SIZE {
                return Err(invalid_index_data(&path, "incomplete index header"));
            }
            let count_bytes: [u8; 8] = compressed[INDEX_MAGIC.len()..INDEX_HEADER_SIZE]
                .try_into()
                .map_err(|_| invalid_index_data(&path, "invalid index count"))?;
            let count = usize::try_from(u64::from_le_bytes(count_bytes)).map_err(|error| {
                invalid_index_data(&path, format!("invalid index count: {error}"))
            })?;
            if count > MAX_INDEX_ENTRY_COUNT {
                return Err(invalid_index_data(
                    &path,
                    "index entry count exceeds the limit",
                ));
            }
            Some(count)
        } else {
            None
        };
        let payload_start = if expected_count.is_some() {
            INDEX_HEADER_SIZE
        } else {
            0
        };
        tokio::task::spawn_blocking(move || {
            let payload = &compressed[payload_start..];
            let decompressed = decompress_index(payload, &path, MAX_INDEX_UNCOMPRESSED_BYTES)?;
            let payload_count = read_payload_entry_count(&decompressed, &path)?;
            if payload_count > MAX_INDEX_ENTRY_COUNT {
                return Err(invalid_index_data(
                    &path,
                    "index entry count exceeds the limit",
                ));
            }
            if expected_count.is_some_and(|count| count != payload_count) {
                return Err(invalid_index_data(
                    &path,
                    "index entry count does not match header",
                ));
            }
            let entries: BoundedApps = bincode::DefaultOptions::new()
                .with_fixint_encoding()
                .allow_trailing_bytes()
                .with_limit(MAX_INDEX_UNCOMPRESSED_BYTES as u64)
                .deserialize(&decompressed)
                .map_err(|error| invalid_index_data(&path, format!("deserialize: {error}")))?;
            if expected_count.is_some_and(|count| count != entries.0.len()) {
                return Err(invalid_index_data(
                    &path,
                    "index entry count does not match header",
                ));
            }
            Ok(Some(entries.0))
        })
        .await
        .map_err(|error| AppError::io_failed(format!("index decompression task failed: {error}")))?
    }

    async fn history_records(&self) -> Result<Vec<HistoryRecord>> {
        let mut records = Vec::new();
        for file_name in [ROTATED_HISTORY_FILE, HISTORY_FILE] {
            let path = self.file_path(file_name);
            let mut bytes = match tokio::fs::read(&path).await {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(path_error(&path, error)),
            };
            let remainder = bytes.len() % HISTORY_RECORD_SIZE;
            if remainder != 0 {
                truncate_partial_history_file(&path).await?;
                bytes.truncate(bytes.len() - remainder);
            }
            let (chunks, _) = bytes.as_chunks::<HISTORY_RECORD_SIZE>();
            records.extend(chunks.iter().map(|chunk| {
                let id = Uuid::from_bytes(chunk[8..].try_into().unwrap_or([0; 16]));
                HistoryRecord { id }
            }));
        }
        Ok(records)
    }

    async fn record_history(&self, entry_id: Uuid) -> Result<()> {
        let path = self.file_path(HISTORY_FILE);
        tokio::fs::create_dir_all(&self.root)
            .await
            .map_err(|error| path_error(&self.root, error))?;
        truncate_partial_history_file(&path).await?;
        let count = match tokio::fs::metadata(&path).await {
            Ok(metadata) => metadata.len() / HISTORY_RECORD_SIZE as u64,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => return Err(path_error(&path, error)),
        };
        let rotated_history = count >= HISTORY_ROTATE_ENTRIES;
        if rotated_history {
            *self
                .history_frequency
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            let rotated = self.file_path(ROTATED_HISTORY_FILE);
            match tokio::fs::remove_file(&rotated).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(path_error(&rotated, error)),
            }
            tokio::fs::rename(&path, &rotated)
                .await
                .map_err(|error| path_error(&rotated, error))?;
        }

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| AppError::io_failed(format!("system clock: {error}")))?
            .as_secs();
        let mut record = [0_u8; HISTORY_RECORD_SIZE];
        record[..8].copy_from_slice(&timestamp.to_le_bytes());
        record[8..].copy_from_slice(entry_id.as_bytes());
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .await
            .map_err(|error| path_error(&path, error))?;
        file.write_all(&record)
            .await
            .map_err(|error| path_error(&path, error))?;
        file.flush()
            .await
            .map_err(|error| path_error(&path, error))?;
        file.sync_all()
            .await
            .map_err(|error| path_error(&path, error))
    }
}

#[async_trait::async_trait]
impl IndexCache for FilePersistence {
    async fn load(&self) -> Result<Option<Vec<AppEntry>>> {
        let _guard = self.cache_lock.lock().await;
        let entries = self.load_index().await?;
        self.cache_index_count(entries.as_ref().map_or(0, Vec::len))?;
        Ok(entries)
    }

    async fn save(&self, entries: &[AppEntry]) -> Result<()> {
        let _guard = self.cache_lock.lock().await;
        self.save_index(entries).await?;
        self.cache_index_count(entries.len())
    }

    async fn metadata(&self) -> Result<CacheMetadata> {
        let _guard = self.cache_lock.lock().await;
        let path = self.file_path(INDEX_FILE);
        let file_metadata = match tokio::fs::metadata(&path).await {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(path_error(&path, error)),
        };
        let timestamp = match &file_metadata {
            Some(metadata) => metadata
                .modified()
                .map_err(|error| path_error(&path, error))?,
            None => UNIX_EPOCH,
        };
        let count = if file_metadata.is_none() {
            0
        } else if let Some(count) = self.cached_index_count()? {
            count
        } else {
            let mut file = tokio::fs::File::open(&path)
                .await
                .map_err(|error| path_error(&path, error))?;
            let mut magic = [0; INDEX_MAGIC.len()];
            let has_header = file.read_exact(&mut magic).await.is_ok() && &magic == INDEX_MAGIC;
            let count = if has_header {
                let mut count_bytes = [0; 8];
                if let Err(error) = file.read_exact(&mut count_bytes).await {
                    if error.kind() == std::io::ErrorKind::UnexpectedEof {
                        return Err(invalid_index_data(&path, "incomplete index header"));
                    }
                    return Err(path_error(&path, error));
                }
                let count = usize::try_from(u64::from_le_bytes(count_bytes)).map_err(|error| {
                    invalid_index_data(&path, format!("invalid index count: {error}"))
                })?;
                if count > MAX_INDEX_ENTRY_COUNT {
                    return Err(invalid_index_data(
                        &path,
                        "index entry count exceeds the limit",
                    ));
                }
                count
            } else {
                self.load_index().await?.map_or(0, |entries| entries.len())
            };
            self.cache_index_count(count)?;
            count
        };
        Ok(CacheMetadata { timestamp, count })
    }
}

#[async_trait::async_trait]
impl History for FilePersistence {
    async fn record(&self, entry_id: Uuid) -> Result<()> {
        let _guard = self.history_lock.lock().await;
        self.record_history(entry_id).await?;
        let mut cache = self
            .history_frequency
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(frequency) = cache.as_mut() {
            let count = frequency.entry(entry_id).or_insert(0_u32);
            *count = count.saturating_add(1);
        }
        drop(cache);
        Ok(())
    }

    async fn recent(&self, limit: usize) -> Result<Vec<Uuid>> {
        let _guard = self.history_lock.lock().await;
        let records = self.history_records().await?;
        Ok(records
            .into_iter()
            .rev()
            .take(limit)
            .map(|record| record.id)
            .collect())
    }

    async fn frequency(&self) -> Result<HashMap<Uuid, u32>> {
        let _guard = self.history_lock.lock().await;
        let cached = self
            .history_frequency
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(frequency) = cached {
            return Ok(frequency);
        }
        let mut counts = HashMap::new();
        for record in self.history_records().await? {
            let count = counts.entry(record.id).or_insert(0_u32);
            *count = count.saturating_add(1);
        }
        *self
            .history_frequency
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(counts.clone());
        Ok(counts)
    }

    async fn flush(&self) -> Result<()> {
        let _guard = self.history_lock.lock().await;
        for file_name in [ROTATED_HISTORY_FILE, HISTORY_FILE] {
            let path = self.file_path(file_name);
            let mut file = match tokio::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .await
            {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(path_error(&path, error)),
            };
            file.flush()
                .await
                .map_err(|error| path_error(&path, error))?;
            file.sync_all()
                .await
                .map_err(|error| path_error(&path, error))?;
        }
        Ok(())
    }
}

impl Config for FilePersistence {
    fn load(&self) -> Result<AppConfig> {
        Ok(self.load_optional_config()?.unwrap_or_default())
    }

    fn save(&self, cfg: &AppConfig) -> Result<()> {
        let _guard = self
            .config_lock
            .lock()
            .map_err(|error| AppError::io_failed(format!("config lock: {error}")))?;
        let serialized = toml::to_string_pretty(cfg).map_err(|error| {
            AppError::io_failed(format!(
                "{}: serialize config TOML: {error}",
                self.file_path(CONFIG_FILE).display()
            ))
        })?;
        atomic_write_sync(&self.file_path(CONFIG_FILE), serialized.as_bytes())
    }
}

#[async_trait::async_trait]
impl Persistence for FilePersistence {
    async fn save_apps(&self, apps: &[AppEntry]) -> Result<()> {
        IndexCache::save(self, apps).await
    }

    async fn load_apps(&self) -> Result<Vec<AppEntry>> {
        Ok(IndexCache::load(self).await?.unwrap_or_default())
    }

    async fn apps_last_updated(&self) -> Result<Option<SystemTime>> {
        let metadata = IndexCache::metadata(self).await?;
        Ok((metadata.count > 0).then_some(metadata.timestamp))
    }

    async fn record_launch(&self, entry_id: &str) -> Result<()> {
        let id = Uuid::parse_str(entry_id).map_err(|error| {
            AppError::io_failed(format!(
                "{}: invalid history entry ID: {error}",
                self.file_path(HISTORY_FILE).display()
            ))
        })?;
        History::record(self, id).await
    }
}

/// In-memory implementation of [`IndexCache`] for tests and ephemeral use.
#[cfg(any(test, feature = "test-utils"))]
#[derive(Debug, Default)]
pub struct InMemoryCache {
    entries: RwLock<Option<Vec<AppEntry>>>,
    timestamp: RwLock<Option<SystemTime>>,
}

#[cfg(any(test, feature = "test-utils"))]
#[async_trait::async_trait]
impl IndexCache for InMemoryCache {
    async fn load(&self) -> Result<Option<Vec<AppEntry>>> {
        self.entries
            .read()
            .map(|guard| guard.clone())
            .map_err(|error| AppError::io_failed(format!("memory cache lock: {error}")))
    }

    async fn save(&self, entries: &[AppEntry]) -> Result<()> {
        *self
            .entries
            .write()
            .map_err(|error| AppError::io_failed(format!("memory cache lock: {error}")))? =
            Some(entries.to_vec());
        *self
            .timestamp
            .write()
            .map_err(|error| AppError::io_failed(format!("memory cache lock: {error}")))? =
            Some(SystemTime::now());
        Ok(())
    }

    async fn metadata(&self) -> Result<CacheMetadata> {
        let entries = self.load().await?;
        let timestamp = self
            .timestamp
            .read()
            .map_err(|error| AppError::io_failed(format!("memory cache lock: {error}")))?
            .unwrap_or(UNIX_EPOCH);
        Ok(CacheMetadata {
            timestamp,
            count: entries.map_or(0, |entries| entries.len()),
        })
    }
}

/// In-memory implementation of [`History`] for tests and ephemeral use.
#[cfg(any(test, feature = "test-utils"))]
#[derive(Debug, Default)]
pub struct InMemoryHistory {
    records: RwLock<Vec<(SystemTime, Uuid)>>,
}

async fn truncate_partial_history_file(path: &Path) -> Result<()> {
    let len = match tokio::fs::metadata(path).await {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(path_error(path, error)),
    };
    let remainder = len
        % u64::try_from(HISTORY_RECORD_SIZE).map_err(|error| {
            AppError::io_failed(format!(
                "{}: invalid history record size: {error}",
                path.display()
            ))
        })?;
    if remainder == 0 {
        return Ok(());
    }
    let truncated = len - remainder;
    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .await
        .map_err(|error| path_error(path, error))?;
    file.set_len(truncated)
        .await
        .map_err(|error| path_error(path, error))?;
    file.sync_all()
        .await
        .map_err(|error| path_error(path, error))?;
    Ok(())
}

#[cfg(any(test, feature = "test-utils"))]
#[async_trait::async_trait]
impl History for InMemoryHistory {
    async fn record(&self, entry_id: Uuid) -> Result<()> {
        self.records
            .write()
            .map_err(|error| AppError::io_failed(format!("memory history lock: {error}")))?
            .push((SystemTime::now(), entry_id));
        Ok(())
    }

    async fn recent(&self, limit: usize) -> Result<Vec<Uuid>> {
        let records = self
            .records
            .read()
            .map_err(|error| AppError::io_failed(format!("memory history lock: {error}")))?;
        Ok(records
            .iter()
            .rev()
            .take(limit)
            .map(|(_, id)| *id)
            .collect())
    }

    async fn frequency(&self) -> Result<HashMap<Uuid, u32>> {
        let records = self
            .records
            .read()
            .map_err(|error| AppError::io_failed(format!("memory history lock: {error}")))?;
        let mut counts = HashMap::new();
        for (_, id) in records.iter() {
            let count = counts.entry(*id).or_insert(0_u32);
            *count = count.saturating_add(1);
        }
        drop(records);
        Ok(counts)
    }
}

async fn atomic_write(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path.parent().ok_or_else(|| {
        AppError::io_failed(format!(
            "{}: target has no parent directory",
            path.display()
        ))
    })?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|error| path_error(parent, error))?;
    let mut temporary_name = path
        .file_name()
        .ok_or_else(|| AppError::io_failed(format!("{}: target has no file name", path.display())))?
        .to_os_string();
    temporary_name.push(format!(".{}.tmp", Uuid::new_v4()));
    let temporary_path = parent.join(temporary_name);
    let mut temporary_file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary_path)
        .await
        .map_err(|error| path_error(&temporary_path, error))?;
    if let Err(error) = temporary_file.write_all(contents).await {
        drop(temporary_file);
        return Err(
            cleanup_temp_async(&temporary_path, &temporary_path, error, "temporary file").await,
        );
    }
    if let Err(error) = temporary_file.sync_all().await {
        drop(temporary_file);
        return Err(
            cleanup_temp_async(&temporary_path, &temporary_path, error, "temporary file").await,
        );
    }
    drop(temporary_file);
    if let Err(error) = tokio::fs::rename(&temporary_path, path).await {
        let cleanup_context = temporary_path.display().to_string();
        return Err(cleanup_temp_async(path, &temporary_path, error, &cleanup_context).await);
    }
    Ok(())
}

fn atomic_write_sync(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path.parent().ok_or_else(|| {
        AppError::io_failed(format!(
            "{}: target has no parent directory",
            path.display()
        ))
    })?;
    std::fs::create_dir_all(parent).map_err(|error| path_error(parent, error))?;
    let mut temporary_name = path
        .file_name()
        .ok_or_else(|| AppError::io_failed(format!("{}: target has no file name", path.display())))?
        .to_os_string();
    temporary_name.push(format!(".{}.tmp", Uuid::new_v4()));
    let temporary_path = parent.join(temporary_name);
    let mut temporary_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary_path)
        .map_err(|error| path_error(&temporary_path, error))?;
    if let Err(error) = temporary_file.write_all(contents) {
        drop(temporary_file);
        let cleanup_context = temporary_path.display().to_string();
        return Err(cleanup_temp_sync(
            &temporary_path,
            &temporary_path,
            error,
            &cleanup_context,
        ));
    }
    if let Err(error) = temporary_file.sync_all() {
        drop(temporary_file);
        let cleanup_context = temporary_path.display().to_string();
        return Err(cleanup_temp_sync(
            &temporary_path,
            &temporary_path,
            error,
            &cleanup_context,
        ));
    }
    drop(temporary_file);
    std::fs::rename(&temporary_path, path).map_err(|error| {
        let cleanup_context = temporary_path.display().to_string();
        cleanup_temp_sync(path, &temporary_path, error, &cleanup_context)
    })
}

async fn cleanup_temp_async(
    target: &Path,
    temporary_path: &Path,
    error: std::io::Error,
    cleanup_context: &str,
) -> AppError {
    let cleanup_result = tokio::fs::remove_file(temporary_path).await;
    cleanup_temp_error(target, error, cleanup_result, cleanup_context)
}

fn cleanup_temp_sync(
    target: &Path,
    temporary_path: &Path,
    error: std::io::Error,
    cleanup_context: &str,
) -> AppError {
    let cleanup_result = std::fs::remove_file(temporary_path);
    cleanup_temp_error(target, error, cleanup_result, cleanup_context)
}

fn cleanup_temp_error(
    target: &Path,
    error: std::io::Error,
    cleanup_result: std::io::Result<()>,
    cleanup_context: &str,
) -> AppError {
    match cleanup_result {
        Ok(()) => path_error(target, error),
        Err(cleanup_error) if cleanup_error.kind() == std::io::ErrorKind::NotFound => {
            path_error(target, error)
        }
        Err(cleanup_error) => AppError::io_failed(format!(
            "{}: {}; cleanup of {cleanup_context} also failed: {cleanup_error}",
            target.display(),
            error
        )),
    }
}

#[allow(clippy::needless_pass_by_value)]
fn path_error(path: &Path, error: std::io::Error) -> AppError {
    let kind = error.kind();
    let message = error.to_string();
    AppError::from(std::io::Error::new(
        kind,
        format!("{}: {message}", path.display()),
    ))
}

fn invalid_index_data(path: &Path, message: impl std::fmt::Display) -> AppError {
    AppError::from(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("{}: {message}", path.display()),
    ))
}

fn read_payload_entry_count(payload: &[u8], path: &Path) -> Result<usize> {
    let count_bytes: [u8; 8] = payload
        .get(..8)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| invalid_index_data(path, "incomplete serialized index"))?;
    usize::try_from(u64::from_le_bytes(count_bytes))
        .map_err(|error| invalid_index_data(path, format!("invalid index entry count: {error}")))
}

fn decompress_index(payload: &[u8], path: &Path, max_size: usize) -> Result<Vec<u8>> {
    let decompressor = zstd::stream::read::Decoder::new(payload)
        .map_err(|error| invalid_index_data(path, format!("decompress: {error}")))?;
    let mut decompressed = Vec::new();
    decompressor
        .take(u64::try_from(max_size.saturating_add(1)).unwrap_or(u64::MAX))
        .read_to_end(&mut decompressed)
        .map_err(|error| invalid_index_data(path, format!("decompress: {error}")))?;
    if decompressed.len() > max_size {
        return Err(invalid_index_data(
            path,
            format!("decompressed index exceeds the {max_size} byte limit"),
        ));
    }
    Ok(decompressed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use atalho_core::{AppSource, ThemeName};

    fn test_directory() -> PathBuf {
        std::env::temp_dir().join(format!("atalho-persistence-{}", Uuid::new_v4()))
    }

    #[tokio::test]
    async fn index_cache_round_trips_and_reports_metadata() {
        let directory = test_directory();
        let persistence = FilePersistence::from_dir(&directory);
        let apps = vec![AppEntry::new(
            "Editor",
            "C:\\Apps\\editor.exe",
            AppSource::Path,
        )];

        assert_eq!(
            IndexCache::load(&persistence).await.unwrap_or_default(),
            None
        );
        assert!(IndexCache::save(&persistence, &apps).await.is_ok());
        assert_eq!(
            IndexCache::load(&persistence).await.unwrap_or_default(),
            Some(apps.clone())
        );
        let metadata = IndexCache::metadata(&persistence).await;
        assert_eq!(metadata.map(|value| value.count).ok(), Some(1));
        let bytes = tokio::fs::read(directory.join(INDEX_FILE))
            .await
            .unwrap_or_default();
        assert!(bytes.starts_with(INDEX_MAGIC));
        assert!(
            tokio::fs::try_exists(directory.join(INDEX_FILE))
                .await
                .unwrap_or(false)
        );
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test]
    async fn index_cache_reads_legacy_format() {
        let directory = test_directory();
        let persistence = FilePersistence::from_dir(&directory);
        let apps = vec![AppEntry::new(
            "Editor",
            "C:\\Apps\\editor.exe",
            AppSource::Path,
        )];
        let serialized = bincode::serialize(&apps).unwrap_or_default();
        let compressed = zstd::stream::encode_all(serialized.as_slice(), 0).unwrap_or_default();
        assert!(tokio::fs::create_dir_all(&directory).await.is_ok());
        assert!(
            tokio::fs::write(directory.join(INDEX_FILE), compressed)
                .await
                .is_ok()
        );

        assert_eq!(IndexCache::load(&persistence).await.ok(), Some(Some(apps)));
        assert_eq!(
            IndexCache::metadata(&persistence)
                .await
                .map(|metadata| metadata.count)
                .ok(),
            Some(1)
        );
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test]
    async fn index_cache_rejects_legacy_schema_missing_current_fields() {
        #[derive(serde::Serialize)]
        struct LegacyAppEntry {
            id: Uuid,
            name: String,
            normalized_name: String,
            executable_path: PathBuf,
            arguments: Option<String>,
            icon_path: Option<PathBuf>,
            source: AppSource,
            description: Option<String>,
            keywords: Vec<String>,
        }

        let directory = test_directory();
        let persistence = FilePersistence::from_dir(&directory);
        let app =
            AppEntry::new("Editor", "editor.exe", AppSource::Path).with_description("Legacy entry");
        let legacy = LegacyAppEntry {
            id: app.id,
            name: app.name,
            normalized_name: app.normalized_name,
            executable_path: app.executable_path,
            arguments: app.arguments,
            icon_path: app.icon_path,
            source: app.source,
            description: app.description,
            keywords: app.keywords,
        };
        let serialized = bincode::serialize(&vec![legacy]).expect("legacy data should serialize");
        let compressed = zstd::stream::encode_all(serialized.as_slice(), 0)
            .expect("legacy data should compress");
        tokio::fs::create_dir_all(&directory)
            .await
            .expect("test directory should be created");
        tokio::fs::write(directory.join(INDEX_FILE), compressed)
            .await
            .expect("legacy data should be written");

        let result = IndexCache::load(&persistence).await;
        assert!(matches!(
            result,
            Err(AppError::IoFailed(error))
                if error.kind() == std::io::ErrorKind::InvalidData
        ));
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test]
    async fn index_cache_rejects_oversized_compressed_file() {
        let directory = test_directory();
        let persistence = FilePersistence::from_dir(&directory);
        tokio::fs::create_dir_all(&directory)
            .await
            .expect("test directory should be created");
        let file = tokio::fs::File::create(directory.join(INDEX_FILE))
            .await
            .expect("index file should be created");
        file.set_len(u64::try_from(MAX_INDEX_COMPRESSED_BYTES + 1).unwrap_or(u64::MAX))
            .await
            .expect("index file should be enlarged");

        let result = IndexCache::load(&persistence).await;
        assert!(matches!(
            result,
            Err(AppError::IoFailed(error))
                if error.kind() == std::io::ErrorKind::InvalidData
        ));
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[test]
    fn index_decompression_stops_at_the_configured_limit() {
        let payload = vec![0_u8; 1024];
        let compressed =
            zstd::stream::encode_all(payload.as_slice(), 0).expect("data should compress");

        let result = decompress_index(&compressed, Path::new(INDEX_FILE), 128);
        assert!(matches!(
            result,
            Err(AppError::IoFailed(error))
                if error.kind() == std::io::ErrorKind::InvalidData
        ));
    }

    #[tokio::test]
    async fn index_cache_rejects_untrusted_legacy_entry_count_before_deserialization() {
        let directory = test_directory();
        let persistence = FilePersistence::from_dir(&directory);
        let serialized_count = u64::MAX.to_le_bytes();
        let compressed = zstd::stream::encode_all(serialized_count.as_slice(), 0)
            .expect("count should compress");
        tokio::fs::create_dir_all(&directory)
            .await
            .expect("test directory should be created");
        tokio::fs::write(directory.join(INDEX_FILE), compressed)
            .await
            .expect("index should be written");

        let result = IndexCache::load(&persistence).await;
        assert!(matches!(
            result,
            Err(AppError::IoFailed(error))
                if error.kind() == std::io::ErrorKind::InvalidData
        ));
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test]
    async fn index_cache_rejects_untrusted_keyword_count_before_deserialization() {
        let directory = test_directory();
        let persistence = FilePersistence::from_dir(&directory);
        let entry = AppEntry::new("Editor", "editor.exe", AppSource::Path);
        let mut serialized =
            bincode::serialize(&vec![entry]).expect("application should serialize");
        let keywords_count_offset = serialized.len() - std::mem::size_of::<u64>();
        serialized[keywords_count_offset..].copy_from_slice(&u64::MAX.to_le_bytes());
        let compressed = zstd::stream::encode_all(serialized.as_slice(), 0)
            .expect("application should compress");
        tokio::fs::create_dir_all(&directory)
            .await
            .expect("test directory should be created");
        tokio::fs::write(directory.join(INDEX_FILE), compressed)
            .await
            .expect("index should be written");

        let result = IndexCache::load(&persistence).await;
        assert!(matches!(
            result,
            Err(AppError::IoFailed(error))
                if error.kind() == std::io::ErrorKind::InvalidData
        ));
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test]
    async fn history_records_recent_order_and_frequency() {
        let directory = test_directory();
        let persistence = FilePersistence::from_dir(&directory);
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();

        assert!(History::record(&persistence, first).await.is_ok());
        assert!(History::record(&persistence, second).await.is_ok());
        assert!(History::record(&persistence, first).await.is_ok());
        assert_eq!(
            History::recent(&persistence, 2).await.ok(),
            Some(vec![first, second])
        );
        assert_eq!(
            History::frequency(&persistence)
                .await
                .ok()
                .and_then(|counts| counts.get(&first).copied()),
            Some(2)
        );
        assert!(History::record(&persistence, first).await.is_ok());
        assert_eq!(
            History::frequency(&persistence)
                .await
                .ok()
                .and_then(|counts| counts.get(&first).copied()),
            Some(3)
        );
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test]
    async fn history_rotates_after_ten_thousand_records() {
        let directory = test_directory();
        let persistence = FilePersistence::from_dir(&directory);
        let current = Uuid::new_v4();
        let history_path = directory.join(HISTORY_FILE);
        let contents = vec![0_u8; HISTORY_RECORD_SIZE * 10_000];
        assert!(tokio::fs::create_dir_all(&directory).await.is_ok());
        assert!(tokio::fs::write(&history_path, contents).await.is_ok());

        assert!(History::record(&persistence, current).await.is_ok());
        let active_len = tokio::fs::metadata(history_path)
            .await
            .map(|metadata| metadata.len())
            .ok();
        let rotated_len = tokio::fs::metadata(directory.join(ROTATED_HISTORY_FILE))
            .await
            .map(|metadata| metadata.len())
            .ok();
        let record_size = u64::try_from(HISTORY_RECORD_SIZE).unwrap_or(u64::MAX);
        assert_eq!(active_len, Some(record_size));
        assert_eq!(rotated_len, Some(record_size * HISTORY_ROTATE_ENTRIES));
        assert_eq!(
            History::recent(&persistence, 1).await.ok(),
            Some(vec![current])
        );
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test]
    async fn history_rotation_invalidates_frequency_cache_after_discarding_old_file() {
        let directory = test_directory();
        let persistence = FilePersistence::from_dir(&directory);
        let discarded = Uuid::new_v4();
        let active = Uuid::new_v4();
        let newest = Uuid::new_v4();
        let active_path = directory.join(HISTORY_FILE);
        let rotated_path = directory.join(ROTATED_HISTORY_FILE);
        let record_size = HISTORY_RECORD_SIZE;
        let active_record_count = usize::try_from(HISTORY_ROTATE_ENTRIES).unwrap_or(usize::MAX);
        let mut active_contents = vec![0_u8; record_size * active_record_count];
        for record in active_contents.chunks_exact_mut(record_size) {
            record[8..].copy_from_slice(active.as_bytes());
        }
        let mut rotated_contents = vec![0_u8; record_size * 2];
        for record in rotated_contents.chunks_exact_mut(record_size) {
            record[8..].copy_from_slice(discarded.as_bytes());
        }

        assert!(tokio::fs::create_dir_all(&directory).await.is_ok());
        assert!(
            tokio::fs::write(&active_path, active_contents)
                .await
                .is_ok()
        );
        assert!(
            tokio::fs::write(&rotated_path, rotated_contents)
                .await
                .is_ok()
        );
        let initial_frequency = History::frequency(&persistence)
            .await
            .expect("initial history frequencies should load");
        assert_eq!(initial_frequency.get(&discarded), Some(&2));
        assert_eq!(
            initial_frequency.get(&active),
            Some(&u32::try_from(HISTORY_ROTATE_ENTRIES).unwrap_or(u32::MAX))
        );

        assert!(History::record(&persistence, newest).await.is_ok());
        let updated_frequency = History::frequency(&persistence)
            .await
            .expect("frequencies should be rebuilt after rotation");

        assert!(!updated_frequency.contains_key(&discarded));
        assert_eq!(
            updated_frequency.get(&active),
            Some(&u32::try_from(HISTORY_ROTATE_ENTRIES).unwrap_or(u32::MAX))
        );
        assert_eq!(updated_frequency.get(&newest), Some(&1));
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test]
    async fn history_truncates_partial_record_instead_of_failing() {
        let directory = test_directory();
        let persistence = FilePersistence::from_dir(&directory);
        let existing = Uuid::new_v4();
        let latest = Uuid::new_v4();
        let history_path = directory.join(HISTORY_FILE);
        let mut valid_record = [0_u8; HISTORY_RECORD_SIZE];
        valid_record[..8].copy_from_slice(&(1_u64).to_le_bytes());
        valid_record[8..].copy_from_slice(existing.as_bytes());
        let invalid_tail = [1_u8, 2, 3, 4, 5];

        assert!(tokio::fs::create_dir_all(&directory).await.is_ok());
        assert!(
            tokio::fs::write(
                &history_path,
                [valid_record.as_slice(), invalid_tail.as_slice()].concat()
            )
            .await
            .is_ok()
        );

        assert_eq!(
            History::recent(&persistence, 1).await.ok(),
            Some(vec![existing])
        );
        assert_eq!(
            tokio::fs::metadata(&history_path)
                .await
                .map(|metadata| metadata.len())
                .ok(),
            Some(u64::try_from(HISTORY_RECORD_SIZE).unwrap_or(u64::MAX))
        );

        assert!(History::record(&persistence, latest).await.is_ok());
        assert_eq!(
            History::recent(&persistence, 2).await.ok(),
            Some(vec![latest, existing])
        );
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test]
    async fn config_defaults_and_toml_round_trip() {
        let directory = test_directory();
        let persistence = FilePersistence::from_dir(&directory);
        assert_eq!(persistence.load_optional_config().ok(), Some(None));
        assert_eq!(Config::load(&persistence).ok(), Some(AppConfig::default()));

        let config = AppConfig {
            theme: ThemeName::Solarized,
            max_results: 12,
            ..AppConfig::default()
        };
        assert!(Config::save(&persistence, &config).is_ok());
        assert_eq!(
            persistence.load_optional_config().ok(),
            Some(Some(config.clone()))
        );
        assert_eq!(Config::load(&persistence).ok(), Some(config));
        let contents = tokio::fs::read_to_string(directory.join(CONFIG_FILE)).await;
        assert!(contents.is_ok_and(|contents| contents.contains("Solarized")));
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test]
    async fn in_memory_implementations_cover_core_contracts() {
        let cache = InMemoryCache::default();
        let history = InMemoryHistory::default();
        let entry = AppEntry::new("Editor", "editor.exe", AppSource::Path);
        let id = entry.id;

        assert!(
            IndexCache::save(&cache, std::slice::from_ref(&entry))
                .await
                .is_ok()
        );
        assert_eq!(IndexCache::load(&cache).await.ok(), Some(Some(vec![entry])));
        assert!(History::record(&history, id).await.is_ok());
        assert_eq!(History::recent(&history, 1).await.ok(), Some(vec![id]));
    }
}
