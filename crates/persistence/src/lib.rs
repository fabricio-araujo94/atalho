//! State, preferences, and history persistence layer for Atalho.
//!
//! Provides implementations of [`atalho_core::Persistence`] for storing application lists,
//! search cache, and launch metrics.

use atalho_core::{AppConfig, AppEntry, AppError, Config, History, Persistence, Result};
use std::collections::HashMap;
use std::sync::RwLock;
use std::time::SystemTime;

mod disk;
pub use disk::FilePersistence;
#[cfg(any(test, feature = "test-utils"))]
pub use disk::{InMemoryCache, InMemoryHistory};

/// In-memory thread-safe implementation of [`Persistence`].
#[derive(Debug, Default)]
pub struct InMemoryPersistence {
    apps: RwLock<Vec<AppEntry>>,
    apps_updated_at: RwLock<Option<SystemTime>>,
    typed_history: RwLock<Vec<uuid::Uuid>>,
    config: RwLock<AppConfig>,
}

#[async_trait::async_trait]
impl History for InMemoryPersistence {
    async fn record(&self, entry_id: uuid::Uuid) -> Result<()> {
        self.typed_history
            .write()
            .map_err(|err| AppError::io_failed(format!("Lock acquisition error: {err}")))?
            .push(entry_id);
        Ok(())
    }

    async fn recent(&self, limit: usize) -> Result<Vec<uuid::Uuid>> {
        let history = self
            .typed_history
            .read()
            .map_err(|err| AppError::io_failed(format!("Lock acquisition error: {err}")))?;
        Ok(history.iter().rev().take(limit).copied().collect())
    }

    async fn frequency(&self) -> Result<HashMap<uuid::Uuid, u32>> {
        let frequency = {
            let history = self
                .typed_history
                .read()
                .map_err(|err| AppError::io_failed(format!("Lock acquisition error: {err}")))?;
            let mut frequency = HashMap::new();
            for id in history.iter() {
                let count = frequency.entry(*id).or_insert(0_u32);
                *count = count.saturating_add(1);
            }
            drop(history);
            frequency
        };
        Ok(frequency)
    }
}

impl InMemoryPersistence {
    /// Creates a new, empty [`InMemoryPersistence`] instance.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl Config for InMemoryPersistence {
    fn load(&self) -> Result<AppConfig> {
        self.config
            .read()
            .map(|config| config.clone())
            .map_err(|error| AppError::io_failed(format!("Config lock acquisition error: {error}")))
    }

    fn save(&self, config: &AppConfig) -> Result<()> {
        *self.config.write().map_err(|error| {
            AppError::io_failed(format!("Config lock acquisition error: {error}"))
        })? = config.clone();
        Ok(())
    }
}

#[async_trait::async_trait]
impl Persistence for InMemoryPersistence {
    async fn save_apps(&self, apps: &[AppEntry]) -> Result<()> {
        let mut guard = self
            .apps
            .write()
            .map_err(|err| AppError::io_failed(format!("Lock acquisition error: {err}")))?;
        guard.clear();
        guard.extend_from_slice(apps);
        drop(guard);
        *self
            .apps_updated_at
            .write()
            .map_err(|err| AppError::io_failed(format!("Lock acquisition error: {err}")))? =
            Some(SystemTime::now());
        Ok(())
    }

    async fn load_apps(&self) -> Result<Vec<AppEntry>> {
        let guard = self
            .apps
            .read()
            .map_err(|err| AppError::io_failed(format!("Lock acquisition error: {err}")))?;
        Ok(guard.clone())
    }

    async fn apps_last_updated(&self) -> Result<Option<SystemTime>> {
        self.apps_updated_at
            .read()
            .map(|guard| *guard)
            .map_err(|err| AppError::io_failed(format!("Lock acquisition error: {err}")))
    }

    async fn record_launch(&self, entry_id: &str) -> Result<()> {
        let id = uuid::Uuid::parse_str(entry_id)
            .map_err(|error| AppError::io_failed(format!("invalid history entry ID: {error}")))?;
        History::record(self, id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_save_and_load_apps() {
        let persistence = InMemoryPersistence::new();
        let apps = vec![AppEntry::new(
            "Editor",
            "/bin/editor",
            atalho_core::AppSource::Path,
        )];

        persistence
            .save_apps(&apps)
            .await
            .expect("saving apps should succeed");
        let loaded = persistence
            .load_apps()
            .await
            .expect("loading apps should succeed");
        assert_eq!(loaded, apps);
        assert!(
            persistence
                .apps_last_updated()
                .await
                .expect("reading app update timestamp should succeed")
                .is_some()
        );
    }

    #[tokio::test]
    async fn test_history_and_record_launch() {
        let persistence = InMemoryPersistence::new();
        let first = uuid::Uuid::new_v4();
        let second = uuid::Uuid::new_v4();
        let first_id = first.to_string();
        let repeated_first_id = first.to_string();
        persistence
            .record_launch(&first_id)
            .await
            .expect("recording launch should succeed");
        History::record(&persistence, second)
            .await
            .expect("recording second typed history entry should succeed");
        persistence
            .record_launch(&repeated_first_id)
            .await
            .expect("recording repeated launch should succeed");

        assert_eq!(
            History::recent(&persistence, 2)
                .await
                .expect("reading recent history should succeed"),
            vec![first, second]
        );
        assert_eq!(
            History::recent(&persistence, 0)
                .await
                .expect("reading empty recent history should succeed"),
            Vec::<uuid::Uuid>::new()
        );
        let frequency = History::frequency(&persistence)
            .await
            .expect("reading history frequency should succeed");
        assert_eq!(frequency.get(&first), Some(&2));
        assert_eq!(frequency.get(&second), Some(&1));

        let error = persistence
            .record_launch("editor")
            .await
            .expect_err("invalid history entry ID should be rejected");
        assert!(matches!(error, AppError::IoFailed(_)));
        assert_eq!(
            History::recent(&persistence, 2)
                .await
                .expect("reading history after invalid ID should succeed"),
            vec![first, second]
        );
    }

    #[test]
    fn test_config_save_and_load() {
        let persistence = InMemoryPersistence::new();
        let config = AppConfig {
            hotkey: "Ctrl+Space".to_owned(),
            max_results: 12,
            ..AppConfig::default()
        };

        persistence
            .save(&config)
            .expect("saving config should succeed");

        assert_eq!(
            persistence.load().expect("loading config should succeed"),
            config
        );
    }
}
