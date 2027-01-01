use std::path::Path;

use anyhow::Result;
use rusqlite::params;

use super::IndexStore;
use super::helpers::{
    CLAUDE_PROJECT_PATH_REVISION, CLAUDE_USAGE_REVISION, CODEX_FORK_MODEL_REVISION,
    CODEX_INHERIT_WRAPPER_MODEL_SQL, CODEX_TOKEN_USAGE_REVISION, CURSOR_TURN_DURATION_REVISION,
    PR_LINK_DERIVATION_REVISION, PRICING_REVISION, PROVIDER_COST_REVISION,
    PROVIDER_TELEMETRY_REVISION, STALE_SECS, codex_forked_from_id_from_file, now_unix_secs,
    parse_usage_modifiers_json,
};
use super::pr_backfill::{backfill_codex_pr_links, backfill_pi_pr_links};
use super::sync_write::repair_opencode_zero_costs_for_overrides;
use crate::providers::Provider;

impl IndexStore {
    /// Sync any provider whose index is stale. Each provider has its own
    /// staleness window and data-root stamp, so they sync independently.
    pub fn ensure_fresh(&mut self, providers: &[Provider]) -> Result<()> {
        if !providers.iter().any(|p| self.provider_is_stale(p)) {
            return Ok(());
        }

        // Serialize concurrent syncs across processes and re-check staleness
        // once the lock is held so parallel `scriber` invocations wait cleanly
        // for the first sync to finish instead of colliding on writes.
        let _lock = self.acquire_write_lock()?;
        let stale: Vec<&Provider> = providers
            .iter()
            .filter(|p| self.provider_is_stale(p))
            .collect();
        if stale.is_empty() {
            return Ok(());
        }

        let mut result = Ok(());
        for provider in stale {
            if let Err(e) = self.sync_provider_for_host_locked(provider, "", true) {
                result = Err(e);
                break;
            }
        }
        result
    }

    /// A provider is stale when it has never synced, its staleness window has
    /// elapsed, or its data root changed since the last sync — the last guards a
    /// `SCRIBER_DIR` shared across different `$HOME` values from serving rows
    /// indexed under a previous home.
    pub(super) fn provider_is_stale(&self, provider: &Provider) -> bool {
        let id = provider.id();
        let last_sync: Option<u64> = self
            .meta_get(&format!("last_sync:{id}"))
            .and_then(|s| s.parse().ok());
        let root = provider.source_stamp();
        let root_changed =
            self.meta_get(&format!("sessions_root:{id}")).as_deref() != Some(root.as_str());
        let telemetry_stale = id != "claude"
            && self
                .meta_get(&format!("provider_telemetry_revision:{id}"))
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0)
                < PROVIDER_TELEMETRY_REVISION;
        let derivation_changed = telemetry_stale
            || match id {
                "codex" => {
                    self.meta_get("codex_token_usage_revision")
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0)
                        < CODEX_TOKEN_USAGE_REVISION
                }
                "claude" => {
                    self.meta_get("claude_project_path_revision")
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0)
                        < CLAUDE_PROJECT_PATH_REVISION
                        || self
                            .meta_get("claude_usage_revision")
                            .and_then(|s| s.parse::<i64>().ok())
                            .unwrap_or(0)
                            < CLAUDE_USAGE_REVISION
                }
                "cursor" => {
                    self.meta_get("cursor_turn_duration_revision")
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0)
                        < CURSOR_TURN_DURATION_REVISION
                }
                "opencode" | "kilo" | "continue" => {
                    self.meta_get(&format!("provider_cost_revision:{id}"))
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0)
                        < PROVIDER_COST_REVISION
                }
                _ => false,
            };
        match last_sync {
            Some(ls) => {
                now_unix_secs().saturating_sub(ls) >= STALE_SECS
                    || root_changed
                    || derivation_changed
            }
            None => true,
        }
    }

    pub(super) fn meta_get(&self, key: &str) -> Option<String> {
        self.conn
            .query_row("SELECT value FROM meta WHERE key = ?", params![key], |r| {
                r.get::<_, String>(0)
            })
            .ok()
    }

    pub(super) fn pr_link_revision_key(provider_id: &str) -> String {
        format!("pr_link_derivation_revision:{provider_id}")
    }

    pub(super) fn pr_link_derivation_is_stale(&self, provider_id: &str) -> bool {
        self.meta_get(&Self::pr_link_revision_key(provider_id))
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0)
            < PR_LINK_DERIVATION_REVISION
    }

    pub(super) fn stamp_pr_link_derivation(&self, provider_id: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?, ?)",
            params![
                Self::pr_link_revision_key(provider_id),
                PR_LINK_DERIVATION_REVISION.to_string()
            ],
        )?;
        Ok(())
    }

    pub(super) fn codex_fork_model_revision_is_stale(&self) -> bool {
        self.meta_get("codex_fork_model_revision")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0)
            < CODEX_FORK_MODEL_REVISION
    }

    pub(super) fn stamp_codex_fork_model_revision(&self) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('codex_fork_model_revision', ?)",
            params![CODEX_FORK_MODEL_REVISION.to_string()],
        )?;
        Ok(())
    }

    pub(super) fn ensure_codex_fork_models_fresh(&self) -> Result<usize> {
        if !self.codex_fork_model_revision_is_stale() {
            return Ok(0);
        }
        let mut updated = 0usize;
        updated += self.backfill_codex_fork_parent_ids()?;
        updated += self.inherit_codex_exec_wrapper_models()?;
        self.stamp_codex_fork_model_revision()?;
        Ok(updated)
    }

    pub(super) fn backfill_codex_fork_parent_ids(&self) -> Result<usize> {
        let rows = {
            let mut stmt = self.conn.prepare(
                "SELECT id, file_path FROM sessions
                 WHERE provider = 'codex' AND parent_session_id IS NULL",
            )?;
            stmt.query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        if rows.is_empty() {
            return Ok(0);
        }

        let tx = self.conn.unchecked_transaction()?;
        let mut updated = 0usize;
        {
            let mut upd =
                tx.prepare_cached("UPDATE sessions SET parent_session_id = ? WHERE id = ?")?;
            for (id, file_path) in rows {
                let Some(parent_id) = codex_forked_from_id_from_file(Path::new(&file_path))? else {
                    continue;
                };
                updated += upd.execute(params![parent_id, id])?;
            }
        }
        tx.commit()?;
        Ok(updated)
    }

    pub(super) fn inherit_codex_exec_wrapper_models(&self) -> Result<usize> {
        Ok(self.conn.execute(CODEX_INHERIT_WRAPPER_MODEL_SQL, [])?)
    }

    /// Backfill provider-derived PR links without reparsing full sessions. This
    /// scans only lines containing PR URL candidates or `gh pr` markers, repairs
    /// just the `pr_links` child table, and is revisioned per provider so large
    /// histories pay the cost once.
    pub fn ensure_pr_links_fresh(&mut self, providers: &[Provider]) -> Result<usize> {
        let needs_backfill = providers.iter().any(|provider| {
            let id = provider.id();
            matches!(id, "codex" | "pi") && self.pr_link_derivation_is_stale(id)
        });
        if !needs_backfill {
            return Ok(0);
        }
        let _lock = self.acquire_write_lock()?;
        let mut total = 0usize;
        for provider in providers {
            let provider_id = provider.id();
            // Only Codex and Pi have targeted PR-link backfill scanners; every
            // other provider derives PR links at parse time, so allowlisting
            // guarantees we never wipe another provider's parsed PR links.
            if !matches!(provider_id, "codex" | "pi")
                || !self.pr_link_derivation_is_stale(provider_id)
            {
                continue;
            }
            total += self.backfill_provider_pr_links(provider_id)?;
            self.stamp_pr_link_derivation(provider_id)?;
        }
        Ok(total)
    }

    pub(super) fn backfill_provider_pr_links(&mut self, provider_id: &str) -> Result<usize> {
        let sessions = {
            let mut stmt = self
                .conn
                .prepare("SELECT id, file_path FROM sessions WHERE provider = ?")?;
            stmt.query_map(params![provider_id], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };

        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM pr_links WHERE session_rowid IN (SELECT id FROM sessions WHERE provider = ?)",
            params![provider_id],
        )?;
        let mut inserted = 0usize;
        {
            let mut insert = tx.prepare(
                "INSERT INTO pr_links (session_rowid, pr_number, pr_url, pr_repository, timestamp) VALUES (?, ?, ?, ?, ?)",
            )?;
            for (session_rowid, file_path) in sessions {
                let path = Path::new(&file_path);
                if !path.exists() {
                    continue;
                }
                let links = match provider_id {
                    "codex" => backfill_codex_pr_links(path)?,
                    "pi" => backfill_pi_pr_links(path)?,
                    _ => Vec::new(),
                };
                for (number, url, repo, timestamp) in links {
                    insert.execute(params![session_rowid, number, url, repo, timestamp])?;
                    inserted += 1;
                }
            }
        }
        tx.commit()?;
        Ok(inserted)
    }

    /// One-off, idempotent reprice keyed on `pricing_revision`. When the binary's
    /// pricing table has advanced past what this DB was last priced at, recompute
    /// every `cost_source = 'computed'` row, then stamp the new revision so it
    /// runs at most once per bump. Cheap no-op on every subsequent open.
    pub(super) fn maybe_reprice(&self) -> Result<()> {
        let stored: i64 = self
            .meta_get("pricing_revision")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let active_fp = crate::types::active_pricing_overrides_fingerprint();
        let stored_fp = self.meta_get("pricing_overrides_fp").unwrap_or_default();
        if stored >= PRICING_REVISION && stored_fp == active_fp {
            return Ok(());
        }
        if stored_fp != active_fp {
            let tx = self.conn.unchecked_transaction()?;
            let _ = repair_opencode_zero_costs_for_overrides(&tx)?;
            tx.commit()?;
        }
        self.reprice_computed_costs()?;
        self.conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('pricing_revision', ?)",
            params![PRICING_REVISION.to_string()],
        )?;
        self.conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('pricing_overrides_fp', ?)",
            params![active_fp],
        )?;
        Ok(())
    }

    /// Recompute `cost_usd` in place for every `cost_source = 'computed'` row
    /// using the current `ModelPricing` tiers, in a single transaction. Provider-
    /// supplied costs (`'provider'`) are left untouched. This is the
    /// non-destructive counterpart to `force_rebuild`: it reprices retained and
    /// archived rows too, without re-reading source transcripts (which may be
    /// gone). Returns the number of rows updated.
    pub(super) fn reprice_computed_costs(&self) -> Result<usize> {
        let tx = self.conn.unchecked_transaction()?;
        type RepriceRow = (
            i64,
            Option<String>,
            i64,
            i64,
            i64,
            i64,
            f64,
            Option<String>,
            Option<i64>,
        );
        let rows: Vec<RepriceRow> = {
            let mut stmt = tx.prepare(
                "SELECT t.rowid, t.model, t.input_tokens, t.output_tokens,
                        t.cache_creation_tokens, t.cache_read_tokens, t.cost_usd,
                        t.fast_usage, s.first_timestamp
                 FROM token_usage t
                 JOIN sessions s ON s.id = t.session_id
                 WHERE t.cost_source = 'computed'",
            )?;
            let mapped = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, f64>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<i64>>(8)?,
                ))
            })?;
            mapped.collect::<std::result::Result<Vec<_>, _>>()?
        };
        let mut updated = 0usize;
        {
            let mut upd =
                tx.prepare_cached("UPDATE token_usage SET cost_usd = ? WHERE rowid = ?")?;
            for (rowid, model, input, output, cache_w, cache_r, old_cost, fast_json, first_ts) in
                &rows
            {
                let usage = crate::types::TokenUsage {
                    input_tokens: *input as u64,
                    output_tokens: *output as u64,
                    cache_creation_tokens: *cache_w as u64,
                    cache_read_tokens: *cache_r as u64,
                };
                let mods = parse_usage_modifiers_json(fast_json.as_deref())?;
                let cost = usage.cost_with_usage_details(
                    model.as_deref(),
                    &mods.fast,
                    mods.cache_creation_1h_tokens,
                    mods.fast_cache_creation_1h_tokens,
                    *first_ts,
                );
                if !old_cost.is_finite() || (cost - *old_cost).abs() > 1e-12 {
                    upd.execute(params![cost, rowid])?;
                    updated += 1;
                }
            }
        }
        tx.commit()?;
        Ok(updated)
    }
}
