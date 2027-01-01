use std::path::Path;

use anyhow::Result;
use rusqlite::types::Value as SqlValue;
use rusqlite::{OptionalExtension, params, params_from_iter};

use super::IndexStore;
use super::dedup::reconcile_all_session_copies;
use super::helpers::delete_session_derived;
use super::merge::paths_overlap;
use crate::providers::Provider;

impl IndexStore {
    /// Force a full rebuild of the local host's providers, preserving any
    /// synced remote-host sessions (H3). Use [`Self::force_rebuild_all_hosts`]
    /// to wipe every host.
    pub fn force_rebuild(&mut self, providers: &[Provider]) -> Result<usize> {
        let _lock = self.acquire_write_lock()?;
        self.delete_host_sessions_locked("")?;
        self.conn.execute(
            "DELETE FROM meta
             WHERE key LIKE 'last_sync:%'
                OR key LIKE 'sessions_root:%'
                OR key LIKE 'pr_link_derivation_revision:%'
                OR key = 'project_normalization_revision'",
            [],
        )?;
        let count = self.sync_locked_for_host(providers, "", true)?;
        self.maybe_normalize_projects()?;
        let _ = self
            .conn
            .execute_batch("INSERT INTO messages_fts(messages_fts) VALUES('optimize');");
        Ok(count)
    }

    /// Destructively wipe every session across ALL hosts (local + remote) and
    /// rebuild local providers from scratch.
    pub fn force_rebuild_all_hosts(&mut self, providers: &[Provider]) -> Result<usize> {
        let _lock = self.acquire_write_lock()?;
        self.conn.execute_batch(
            "DELETE FROM messages_fts; DELETE FROM messages; DELETE FROM sessions;",
        )?;
        self.conn.execute(
            "DELETE FROM meta
             WHERE key LIKE 'last_sync:%'
                OR key LIKE 'last_sync_host:%'
                OR key LIKE 'remote_last_sync:%'
                OR key LIKE 'remote_ssh:%'
                OR key LIKE 'remote_mirror:%'
                OR key LIKE 'remote_machine_id:%'
                OR key LIKE 'sessions_root:%'
                OR key LIKE 'pr_link_derivation_revision:%'
                OR key LIKE '%@%'
                OR key = 'project_normalization_revision'",
            [],
        )?;
        let count = self.sync_locked_for_host(providers, "", true)?;
        self.maybe_normalize_projects()?;
        let _ = self
            .conn
            .execute_batch("INSERT INTO messages_fts(messages_fts) VALUES('optimize');");
        Ok(count)
    }

    /// Wipe and rebuild ONLY the given `(host, provider)` combinations for
    /// remote `host` (`host` must be non-empty). Preserves local sessions, all
    /// other remote hosts, AND any providers on `host` that are not in
    /// `providers` (C1). Uses exact `meta` key matching (never `LIKE` with `_`, L6).
    pub fn force_rebuild_host(&mut self, providers: &[Provider], host: &str) -> Result<usize> {
        let host = crate::normalize_remote_host_label(host)?;
        if providers.is_empty() {
            return Ok(0);
        }
        let _lock = self.acquire_write_lock()?;
        let provider_ids: Vec<&str> = providers.iter().map(|p| p.id()).collect();
        self.delete_host_provider_sessions_locked(&host, &provider_ids)?;
        for pid in &provider_ids {
            self.conn.execute(
                "DELETE FROM meta WHERE key = ?1",
                params![format!("last_sync_host:{host}:{pid}")],
            )?;
            let rev_base = match *pid {
                "codex" => Some("codex_token_usage_revision"),
                "claude" => Some("claude_project_path_revision"),
                "cursor" => Some("cursor_turn_duration_revision"),
                _ => None,
            };
            if let Some(base) = rev_base {
                self.conn.execute(
                    "DELETE FROM meta WHERE key = ?1",
                    params![format!("{base}@{host}")],
                )?;
            }
        }
        let count = self.sync_locked_for_host(providers, &host, true)?;
        let _ = self
            .conn
            .execute_batch("INSERT INTO messages_fts(messages_fts) VALUES('optimize');");
        Ok(count)
    }

    /// Delete every session belonging to `host` (`""` for local, or remote host
    /// label), cleaning up derived rows, FTS postings, and dangling
    /// `superseded_by` references, and re-reconciling Codex copies.
    pub fn delete_host_sessions(&mut self, host: &str) -> Result<usize> {
        let _lock = self.acquire_write_lock()?;
        self.delete_host_sessions_locked(host)
    }

    /// Soft-delete (`present_on_disk = 0`) any still-active sessions for
    /// `(host, provider_id)` when the remote mirror pruned the provider's last
    /// mirrored transcript (e.g. deleted `~/.aider.chat.history.md`).
    pub fn soft_delete_host_provider(&mut self, host: &str, provider_id: &str) -> Result<usize> {
        let _lock = self.acquire_write_lock()?;
        let now_secs = crate::time_utils::now_unix_secs() as i64;
        let updated = self.conn.execute(
            "UPDATE sessions SET present_on_disk = 0, archived_at = COALESCE(archived_at, ?1)
             WHERE host = ?2 AND provider = ?3 AND present_on_disk = 1",
            params![now_secs, host, provider_id],
        )?;
        Ok(updated)
    }

    pub(super) fn delete_host_sessions_locked(&mut self, host: &str) -> Result<usize> {
        let ids: Vec<i64> = {
            let mut stmt = self
                .conn
                .prepare("SELECT id FROM sessions WHERE host = ?")?;
            stmt.query_map(params![host], |r| r.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        if ids.is_empty() {
            return Ok(0);
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        for id in &ids {
            delete_session_derived(&tx, *id)?;
            tx.execute("DELETE FROM sessions WHERE id = ?", params![id])?;
        }
        tx.execute(
            "UPDATE sessions SET superseded_by = NULL
             WHERE superseded_by IS NOT NULL
               AND superseded_by NOT IN (SELECT id FROM sessions)",
            [],
        )?;
        reconcile_all_session_copies(&tx)?;
        tx.commit()?;
        Ok(ids.len())
    }

    pub(super) fn delete_host_provider_sessions_locked(
        &mut self,
        host: &str,
        provider_ids: &[&str],
    ) -> Result<usize> {
        if provider_ids.is_empty() {
            return Ok(0);
        }
        let placeholders = vec!["?"; provider_ids.len()].join(", ");
        let sql =
            format!("SELECT id FROM sessions WHERE host = ? AND provider IN ({placeholders})");
        let mut binds: Vec<SqlValue> = vec![SqlValue::Text(host.to_string())];
        binds.extend(
            provider_ids
                .iter()
                .map(|p| SqlValue::Text((*p).to_string())),
        );
        let ids: Vec<i64> = {
            let mut stmt = self.conn.prepare(&sql)?;
            stmt.query_map(params_from_iter(binds), |r| r.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        if ids.is_empty() {
            return Ok(0);
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        for id in &ids {
            delete_session_derived(&tx, *id)?;
            tx.execute("DELETE FROM sessions WHERE id = ?", params![id])?;
        }
        tx.execute(
            "UPDATE sessions SET superseded_by = NULL
             WHERE superseded_by IS NOT NULL
               AND superseded_by NOT IN (SELECT id FROM sessions)",
            [],
        )?;
        reconcile_all_session_copies(&tx)?;
        tx.commit()?;
        Ok(ids.len())
    }

    /// Run an incremental sync of every local provider now (bypass staleness check).
    pub fn sync_now(&mut self, providers: &[Provider]) -> Result<usize> {
        let _lock = self.acquire_write_lock()?;
        self.sync_locked_for_host(providers, "", true)
    }

    /// Run an incremental sync of mirrored providers belonging to remote `host`.
    pub fn sync_providers_for_host(&mut self, providers: &[Provider], host: &str) -> Result<usize> {
        self.sync_providers_for_host_with_options(providers, host, true)
    }

    /// Like [`Self::sync_providers_for_host`], with explicit control over
    /// whether missing files are soft-deleted (set `allow_soft_delete = false`
    /// after a partial network transfer so vanished files are never archived).
    pub fn sync_providers_for_host_with_options(
        &mut self,
        providers: &[Provider],
        host: &str,
        allow_soft_delete: bool,
    ) -> Result<usize> {
        let host = crate::normalize_remote_host_label(host)?;
        let _lock = self.acquire_write_lock()?;
        self.sync_locked_for_host(providers, &host, allow_soft_delete)
    }

    pub(super) fn sync_locked_for_host(
        &mut self,
        providers: &[Provider],
        host: &str,
        allow_soft_delete: bool,
    ) -> Result<usize> {
        let mut total = 0;
        for provider in providers {
            total += self.sync_provider_for_host_locked(provider, host, allow_soft_delete)?;
        }
        Ok(total)
    }

    /// Reassign `sessions.host` for every session whose `file_path` lies under
    /// `path_prefix` (exact directory boundary match, never `LIKE`). Useful for
    /// migrating previously imported directories (such as
    /// `~/.scriber/sources/hal9000-codex`) before switching to
    /// `scriber sync --remote <host>`. Also matches `~/.claudex/` alias paths
    /// when `path_prefix` points inside `~/.scriber/`.
    pub fn reassign_host_by_path_prefix(
        &mut self,
        path_prefix: &str,
        new_host: &str,
    ) -> Result<usize> {
        let target_host = if new_host.is_empty()
            || new_host.eq_ignore_ascii_case("local")
            || new_host.eq_ignore_ascii_case(&self.local_host)
        {
            String::new()
        } else {
            crate::normalize_remote_host_label(new_host)?
        };
        let expanded = crate::providers::expand_home(path_prefix.trim())?;
        let mut prefixes: Vec<String> = Vec::new();
        let push_prefix = |prefixes: &mut Vec<String>, p: &Path| {
            let s = p.to_string_lossy().trim_end_matches('/').to_string();
            if !s.is_empty() && !prefixes.contains(&s) {
                prefixes.push(s);
            }
        };
        push_prefix(&mut prefixes, &expanded);
        if let Ok(canon) = std::fs::canonicalize(&expanded) {
            push_prefix(&mut prefixes, &canon);
        }
        // Also match legacy ~/.claudex/... alias if the prefix is under ~/.scriber/...
        if let Some(home) = dirs::home_dir() {
            let scriber_base = format!("{}/.scriber/", home.display());
            let claudex_base = format!("{}/.claudex/", home.display());
            let existing = prefixes.clone();
            for p in existing {
                if let Some(rest) = p.strip_prefix(&scriber_base) {
                    let alt = format!("{claudex_base}{rest}");
                    if !prefixes.contains(&alt) {
                        prefixes.push(alt);
                    }
                } else if let Some(rest) = p.strip_prefix(&claudex_base) {
                    let alt = format!("{scriber_base}{rest}");
                    if !prefixes.contains(&alt) {
                        prefixes.push(alt);
                    }
                }
            }
        }
        if prefixes.is_empty() {
            anyhow::bail!("path prefix must not be empty");
        }

        // Library-level active-root safety guard (M1):
        // - Reassigning a managed remote mirror under `<state_dir>/remotes/` to
        //   local breaks remote sync; refuse it.
        // - Reassigning an active local provider root or configured `session_dir`
        //   to a remote host causes future local syncs to skip updates forever;
        //   refuse it.
        let target_canon = std::fs::canonicalize(&expanded).unwrap_or_else(|_| expanded.clone());
        let state_base = self
            .state_dir()
            .map(Path::to_path_buf)
            .or_else(|| crate::scriber_dir().ok());
        if target_host.is_empty()
            && let Some(ref base) = state_base
        {
            let remotes_dir = base.join("remotes");
            let remotes_canon = std::fs::canonicalize(&remotes_dir).unwrap_or(remotes_dir);
            if paths_overlap(&target_canon, &remotes_canon) {
                anyhow::bail!(
                    "path prefix {} lies inside managed remote mirrors ({}); refusing to reassign remote mirror sessions to local",
                    target_canon.display(),
                    remotes_canon.display()
                );
            }
        }
        if !target_host.is_empty()
            && let Ok(local_providers) = crate::providers::enabled_default()
        {
            for provider in &local_providers {
                for root in provider.root_dirs() {
                    let root_canon = std::fs::canonicalize(&root).unwrap_or(root);
                    if paths_overlap(&target_canon, &root_canon) {
                        anyhow::bail!(
                            "path prefix {} overlaps active local provider root {} ({}); remove it from local config before reassigning to remote host {target_host:?}",
                            target_canon.display(),
                            root_canon.display(),
                            provider.id()
                        );
                    }
                }
            }
        }

        let _lock = self.acquire_write_lock()?;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut updated = 0usize;
        for prefix in &prefixes {
            let slash_prefix = format!("{prefix}/");
            updated += tx.execute(
                "UPDATE sessions
                 SET host = ?1
                 WHERE (file_path = ?2 OR substr(file_path, 1, length(?3)) = ?3)
                   AND host != ?1",
                params![target_host, prefix, slash_prefix],
            )?;
        }
        reconcile_all_session_copies(&tx)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Look up whether a composite remote identity (`machine_id|home`) is
    /// already associated with a host label in `meta` (`remote_identity:<host>`).
    pub fn find_remote_host_by_identity(&self, identity: &str) -> Result<Option<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT key FROM meta WHERE key LIKE 'remote_identity:%' AND value = ? LIMIT 1",
        )?;
        let key: Option<String> = stmt.query_row(params![identity], |r| r.get(0)).optional()?;
        Ok(key.and_then(|k| k.strip_prefix("remote_identity:").map(ToOwned::to_owned)))
    }

    /// Look up whether a remote machine ID is already associated with a host
    /// label in `meta` (`remote_machine_id:<host>`).
    pub fn find_remote_host_by_machine_id(&self, machine_id: &str) -> Result<Option<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT key FROM meta WHERE key LIKE 'remote_machine_id:%' AND value = ? LIMIT 1",
        )?;
        let key: Option<String> = stmt
            .query_row(params![machine_id], |r| r.get(0))
            .optional()?;
        Ok(key.and_then(|k| k.strip_prefix("remote_machine_id:").map(ToOwned::to_owned)))
    }

    /// Distinct host display labels currently present in the index (local host
    /// first when present, followed by remote hosts sorted alphabetically).
    pub fn known_hosts(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT host FROM sessions WHERE superseded_by IS NULL ORDER BY host ASC",
        )?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut out = Vec::new();
        for raw in rows {
            let label = self.resolve_display_host(raw);
            if !out.contains(&label) {
                out.push(label);
            }
        }
        Ok(out)
    }
}
