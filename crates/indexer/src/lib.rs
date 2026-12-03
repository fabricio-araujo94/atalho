//! Application and command indexing engine for Atalho.
//!
//! Discovers launchable applications from Windows Start Menu, PATH, and Desktop sources,
//! producing normalized and deduplicated lists of [`atalho_core::AppEntry`].

pub mod composite;
pub mod desktop;
pub mod path;
pub mod shortcut;
pub mod start_menu;

pub use composite::CompositeIndexer;
pub use desktop::DesktopIndexer;
pub use path::PathIndexer;
pub use shortcut::ShortcutInfo;
pub use start_menu::StartMenuIndexer;

use atalho_core::{AppEntry, CommandEntry, Indexer, Result};
use tokio_util::sync::CancellationToken;

/// Default application indexer combining concrete system indexers with optional in-memory caching.
#[derive(Debug, Default, Clone)]
pub struct DefaultIndexer {
    composite: CompositeIndexer,
    preloaded_apps: Vec<AppEntry>,
}

impl DefaultIndexer {
    /// Creates a new, empty [`DefaultIndexer`] backed by [`CompositeIndexer`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a new [`DefaultIndexer`] pre-populated with provided entries (useful for testing).
    #[must_use]
    pub fn with_entries(apps: Vec<AppEntry>, _commands: Vec<CommandEntry>) -> Self {
        Self {
            composite: CompositeIndexer::default(),
            preloaded_apps: apps,
        }
    }

    /// Creates an indexer limited to the requested application sources.
    #[must_use]
    pub fn from_sources(sources: &[atalho_core::AppSource]) -> Self {
        Self {
            composite: CompositeIndexer::from_sources(sources),
            preloaded_apps: Vec::new(),
        }
    }
}

#[async_trait::async_trait]
impl Indexer for DefaultIndexer {
    async fn scan(&self) -> Result<Vec<AppEntry>> {
        Ok(self
            .scan_with_cancellation(CancellationToken::new())
            .await?
            .unwrap_or_default())
    }

    async fn scan_with_cancellation(
        &self,
        token: CancellationToken,
    ) -> Result<Option<Vec<AppEntry>>> {
        if token.is_cancelled() {
            return Ok(None);
        }
        if !self.preloaded_apps.is_empty() {
            return Ok(Some(self.preloaded_apps.clone()));
        }
        self.composite.scan_with_cancellation(token).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atalho_core::AppSource;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TestTempDir(PathBuf);

    impl TestTempDir {
        async fn create() -> Self {
            static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

            for _ in 0..100 {
                let path = std::env::temp_dir().join(format!(
                    "atalho_test_path_indexer_{}_{}",
                    std::process::id(),
                    NEXT_ID.fetch_add(1, Ordering::Relaxed)
                ));
                match tokio::fs::create_dir(&path).await {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => {
                        panic!(
                            "failed to create test directory {}: {error}",
                            path.display()
                        );
                    }
                }
            }

            panic!("failed to create a unique test directory");
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            if let Err(error) = std::fs::remove_dir_all(&self.0) {
                eprintln!(
                    "failed to remove test directory {}: {error}",
                    self.0.display()
                );
            }
        }
    }

    struct MockIndexer {
        apps: Vec<AppEntry>,
    }

    #[async_trait::async_trait]
    impl Indexer for MockIndexer {
        async fn scan(&self) -> Result<Vec<AppEntry>> {
            Ok(self.apps.clone())
        }
    }

    #[tokio::test]
    async fn test_composite_indexer_deduplication() {
        let path = PathBuf::from("C:\\Windows\\notepad.exe");
        let app1 = AppEntry::new("Notepad", &path, AppSource::StartMenu);
        let app2 = AppEntry::new("notepad", &path, AppSource::Path);
        let app4 = AppEntry::new("Notepad", "C:\\Tools\\notepad.exe", AppSource::Path);
        let app3 = AppEntry::new("Calculator", "C:\\Windows\\calc.exe", AppSource::StartMenu);

        let indexer1 = MockIndexer {
            apps: vec![app1.clone()],
        };
        let indexer2 = MockIndexer {
            apps: vec![app2.clone(), app3.clone(), app4.clone()],
        };

        let composite = CompositeIndexer::new(vec![Arc::new(indexer1), Arc::new(indexer2)]);
        let results = composite.scan().await.unwrap_or_default();

        // Notepad should be deduplicated (StartMenu preferred over Path)
        assert_eq!(results.len(), 3);
        assert!(
            results
                .iter()
                .any(|entry| entry.executable_path == path && entry.source == AppSource::StartMenu)
        );
        assert!(
            results
                .iter()
                .any(|entry| entry.executable_path == app4.executable_path)
        );
    }

    #[tokio::test]
    async fn test_default_indexer_returns_preloaded_apps() {
        let app = AppEntry::new("Calculator", "C:\\Windows\\calc.exe", AppSource::Path);
        let indexer = DefaultIndexer::with_entries(vec![app.clone()], Vec::new());

        let results = indexer.scan().await.expect("preloaded scan should succeed");

        assert_eq!(results, vec![app]);
    }

    #[tokio::test]
    async fn test_default_indexer_cancelled_scan_returns_none() {
        let app = AppEntry::new("Calculator", "C:\\Windows\\calc.exe", AppSource::Path);
        let indexer = DefaultIndexer::with_entries(vec![app], Vec::new());
        let token = CancellationToken::new();
        token.cancel();

        assert!(
            indexer
                .scan_with_cancellation(token)
                .await
                .expect("cancelled scan should not fail")
                .is_none()
        );
    }

    #[tokio::test]
    async fn test_path_indexer_scans_executables() {
        let temp_dir = TestTempDir::create().await;
        for (file_name, contents) in [
            ("test_app.exe", b"binary".as_slice()),
            ("run_script.bat", b"@echo off"),
            ("run_command.cmd", b"@echo off"),
            ("tool.msc", b"console"),
            ("readme.txt", b"notes"),
        ] {
            tokio::fs::write(temp_dir.0.join(file_name), contents)
                .await
                .unwrap_or_else(|error| {
                    panic!("failed to create test file {file_name}: {error}");
                });
        }

        let indexer = PathIndexer::with_paths(vec![temp_dir.0.clone()]);
        let results = indexer
            .scan()
            .await
            .expect("path indexer scan should succeed");

        let names: Vec<String> = results.into_iter().map(|app| app.name).collect();
        assert_eq!(names.len(), 4);
        assert!(names.contains(&"test_app".to_string()));
        assert!(names.contains(&"run_script".to_string()));
        assert!(names.contains(&"run_command".to_string()));
        assert!(names.contains(&"tool".to_string()));
        assert!(!names.contains(&"readme".to_string()));
    }
}
