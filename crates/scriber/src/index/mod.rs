//! Retentive SQLite index (`~/.scriber/index.db`) and multi-provider query engine.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::{Connection, params};

use crate::providers::Provider;

mod dedup;
mod helpers;
mod iter;
mod merge;
mod merge_copy;
mod migrate;
mod pr_backfill;
mod project_overrides;
mod queries;
mod reprice;
mod schema;
mod sync_ops;
mod sync_provider;
mod sync_write;
mod types;

pub use helpers::PRICING_REVISION;
pub use iter::{SearchIter, SessionIter};
pub use types::{
    ActivityData, AttachmentRow, CostSummary, DashboardKpis, DatabaseInfo, FileModRow, HostCostRow,
    HostStatusRow, IndexedSession, MergeReport, ModelUsageRow, MostRecentSession,
    PermissionChangeRow, PrLinkRow, ProjectCostRow, ProjectSummaryRow, ProviderCostRow,
    ProviderStatusRow, RetentionStats, SearchContextMessage, SearchFtsOptions, SearchHit,
    SessionCostRow, SessionDetail, SessionModelUsageRow, SessionToolRow, SpendTotals,
    StopReasonRow, StoredMessage, SummaryData, TimelineRow, ToolRow, TurnStatsRow,
    WorktreeSummaryRow,
};

pub struct IndexStore {
    conn: Connection,
    db_path: PathBuf,
    local_host: String,
}

/// Exclusive advisory file lock guard for mutating index operations
/// (schema initialization/migration, sync, rebuild, prune, merge, vacuum).
/// Prevents concurrent `scriber` processes from reading stale `sessions`
/// snapshots and colliding on `UNIQUE(file_path)` or duplicating parse work.
pub(super) struct IndexLockGuard {
    file: std::fs::File,
}

impl Drop for IndexLockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

// --- Public result types ---

impl IndexStore {
    pub fn open() -> Result<Self> {
        let dir = crate::scriber_dir()?;
        Self::open_at(&dir.join("index.db"))
    }

    /// Open (or create) an index at an explicit path. Used by integration
    /// tests so they don't have to mutate `$HOME`.
    pub fn open_at(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }

        // If the DB file doesn't exist yet (or is empty), serialize cold-start
        // initialization BEFORE opening SQLite so concurrent processes don't
        // deadlock upgrading SHARED → EXCLUSIVE during `PRAGMA journal_mode=WAL`.
        let needs_init_lock = db_path != Path::new(":memory:")
            && !db_path.as_os_str().is_empty()
            && std::fs::metadata(db_path).map(|m| m.len()).unwrap_or(0) == 0;
        let init_lock = if needs_init_lock {
            Self::acquire_write_lock_at(db_path)?
        } else {
            None
        };

        let conn = Connection::open(db_path)?;
        // Apply connection-local pragmas first (with busy_timeout=30000) so no
        // write lock is taken during warm opens.
        conn.execute_batch(
            "PRAGMA busy_timeout=30000;
             PRAGMA synchronous=NORMAL;
             PRAGMA foreign_keys=ON;
             PRAGMA temp_store=MEMORY;
             PRAGMA cache_size=-65536;
             PRAGMA mmap_size=268435456;
             PRAGMA journal_size_limit=67108864;",
        )?;
        let local_host = crate::local_host_name();
        let store = Self {
            conn,
            db_path: db_path.to_path_buf(),
            local_host,
        };
        store.ensure_wal_and_schema(init_lock)?;
        Ok(store)
    }

    /// Display host label for local rows (stored as `host = ''` in SQLite).
    pub fn local_host(&self) -> &str {
        &self.local_host
    }

    /// Directory containing this index database (`None` for `:memory:`).
    pub fn state_dir(&self) -> Option<&Path> {
        if self.db_path == Path::new(":memory:") || self.db_path.as_os_str().is_empty() {
            return None;
        }
        self.db_path.parent().filter(|p| !p.as_os_str().is_empty())
    }

    pub(super) fn resolve_display_host(&self, stored: String) -> String {
        if stored.is_empty() {
            self.local_host.clone()
        } else {
            stored
        }
    }

    pub(super) fn acquire_write_lock_at(db_path: &Path) -> Result<Option<IndexLockGuard>> {
        if db_path == Path::new(":memory:") || db_path.as_os_str().is_empty() {
            return Ok(None);
        }
        let mut lock_os = db_path.as_os_str().to_os_string();
        lock_os.push(".lock");
        let lock_path = PathBuf::from(lock_os);
        if let Some(parent) = lock_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .with_context(|| format!("opening index lock {}", lock_path.display()))?;
        file.lock()
            .with_context(|| format!("locking index lock {}", lock_path.display()))?;
        Ok(Some(IndexLockGuard { file }))
    }

    pub(super) fn acquire_write_lock(&self) -> Result<Option<IndexLockGuard>> {
        Self::acquire_write_lock_at(&self.db_path)
    }

    /// Read a key from the index `meta` table.
    pub fn meta_get_value(&self, key: &str) -> Option<String> {
        self.meta_get(key)
    }

    /// Persist a key/value pair into the index `meta` table.
    pub fn meta_set_value(&self, key: &str, value: &str) -> Result<()> {
        let _lock = self.acquire_write_lock()?;
        self.conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?, ?)",
            params![key, value],
        )?;
        Ok(())
    }

    /// Returns true if any enabled provider is due for an incremental sync.
    pub fn is_any_stale(&self, providers: &[Provider]) -> bool {
        providers.iter().any(|p| self.provider_is_stale(p))
    }
}
