use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::Result;
use rusqlite::{Connection, params};

use super::IndexStore;
use super::helpers::{
    compute_logical_session_key, delete_session_derived, now_unix_secs, reconcile_codex_copies,
};
use super::merge_copy::{
    MergeTableFlags, copy_legacy_fts_messages, copy_session_derived, reprice_merged_sessions,
};
use super::types::MergeReport;
use crate::project::ProjectResolver;

impl IndexStore {
    /// Merge sessions, derived analytics, compressed messages, and FTS5 postings
    /// from another scriber/claudex SQLite index (opened strictly read-only).
    ///
    /// Preserves each source row's `host` when present; source rows stored with
    /// the local sentinel `host = ''` are attributed to the source database's
    /// `meta.local_host` (or filename stem fallback). Use [`Self::merge_from_host`]
    /// to specify an explicit host label for the source database's local rows.
    pub fn merge_from(&mut self, source_db: &Path) -> Result<MergeReport> {
        self.merge_from_host(source_db, None)
    }

    /// Like [`Self::merge_from`], stamping source rows that were local on the
    /// source machine (`host = ''`) with `host_override` when provided. Rows
    /// that already carry a non-empty remote host label in a v13+ source
    /// database keep their original host, and updating an existing destination
    /// row never overwrites its host (M4).
    pub fn merge_from_host(
        &mut self,
        source_db: &Path,
        host_override: Option<&str>,
    ) -> Result<MergeReport> {
        self.merge_from_host_with_options(source_db, host_override, None)
    }

    /// Transactional rebuild + merge for `RemoteSyncMode::Index` (`--rebuild`):
    /// deletes `replace_host`'s rows and merges `source_db` in a single
    /// `IMMEDIATE` transaction so a failed merge rolls back cleanly and never
    /// leaves the host empty (C1).
    pub fn merge_from_host_replacing(
        &mut self,
        source_db: &Path,
        host: &str,
    ) -> Result<MergeReport> {
        let host = crate::remote::normalize_remote_host_label(host)?;
        self.merge_from_host_with_options(source_db, Some(&host), Some(&host))
    }

    pub(super) fn merge_from_host_with_options(
        &mut self,
        source_db: &Path,
        host_override: Option<&str>,
        replace_host: Option<&str>,
    ) -> Result<MergeReport> {
        let _lock = self.acquire_write_lock()?;
        let normalized_override = match host_override {
            Some(h) if !h.trim().is_empty() => {
                if h.eq_ignore_ascii_case("local") || h.eq_ignore_ascii_case(&self.local_host) {
                    Some(String::new())
                } else {
                    Some(crate::remote::normalize_remote_host_label(h)?)
                }
            }
            _ => None,
        };
        if !source_db.is_file() {
            anyhow::bail!("merge source database not found: {}", source_db.display());
        }
        if let (Some(dst_path), Ok(src_canon)) = (
            self.conn.path().and_then(|p| std::fs::canonicalize(p).ok()),
            std::fs::canonicalize(source_db),
        ) && dst_path == src_canon
        {
            anyhow::bail!("cannot merge an index database into itself");
        }

        let src = Connection::open_with_flags(
            source_db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let src_has_sessions: bool = src
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sessions')",
                [],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if !src_has_sessions {
            anyhow::bail!(
                "source database {} does not contain a scriber/claudex sessions table",
                source_db.display()
            );
        }

        let src_sess_cols = table_columns(&src, "sessions")?;
        let src_tu_cols = table_columns(&src, "token_usage")?;
        let src_fts_sql: Option<String> = src
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'messages_fts'",
                [],
                |r| r.get(0),
            )
            .ok();
        let src_has_legacy_fts = src_fts_sql
            .as_deref()
            .is_some_and(|sql| sql.contains("session_id"));
        let src_has_messages = !src_has_legacy_fts && table_exists(&src, "messages");
        let col_or_null = |name: &str| {
            if src_sess_cols.contains(name) {
                name.to_string()
            } else {
                "NULL".to_string()
            }
        };
        let provider_expr = if src_sess_cols.contains("provider") {
            "provider"
        } else {
            "'claude'"
        };
        let host_expr = if src_sess_cols.contains("host") {
            "COALESCE(host, '')"
        } else {
            "''"
        };
        let superseded_where = if src_sess_cols.contains("superseded_by") {
            "WHERE superseded_by IS NULL"
        } else {
            ""
        };
        let src_tag = source_db
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("merged");
        let src_meta_local_host: Option<String> = src
            .query_row("SELECT value FROM meta WHERE key = 'local_host'", [], |r| {
                r.get::<_, String>(0)
            })
            .ok()
            .and_then(|s| crate::normalize_host_name(&s).ok());
        let default_src_local_host = if let Some(ref ov) = normalized_override {
            ov.clone()
        } else if let Some(ref lh) = src_meta_local_host {
            if lh == &self.local_host {
                String::new()
            } else {
                lh.clone()
            }
        } else {
            crate::normalize_host_name(src_tag).unwrap_or_else(|_| "merged".to_string())
        };
        let now = now_unix_secs() as i64;

        let present_expr = if src_sess_cols.contains("present_on_disk") {
            "COALESCE(present_on_disk, 1)"
        } else {
            "1"
        };
        let src_select = format!(
            "SELECT id, project_name, file_path, file_size, file_mtime,
                    session_id, {}, first_timestamp, last_timestamp,
                    duration_ms, message_count, model, indexed_at,
                    {provider_expr}, {}, {}, {}, {}, {}, {}, {host_expr}, {present_expr}
             FROM sessions {superseded_where}
             ORDER BY id ASC",
            col_or_null("parent_session_id"),
            col_or_null("archived_at"),
            col_or_null("last_seen"),
            col_or_null("extras"),
            col_or_null("source_key"),
            col_or_null("raw_cwd"),
            col_or_null("worktree_name"),
        );
        let src_has_remote = src_sess_cols.contains("repo_remote");
        let src_remotes: HashMap<i64, Option<String>> = if src_has_remote {
            let mut st = src.prepare("SELECT id, repo_remote FROM sessions")?;
            let mapped = st.query_map([], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
            })?;
            mapped.collect::<rusqlite::Result<HashMap<_, _>>>()?
        } else {
            HashMap::new()
        };

        let src_has_token_usage = table_exists(&src, "token_usage");
        let src_token_totals: HashMap<i64, i64> = if src_has_token_usage {
            let mut st = src.prepare(
                "SELECT session_id, COALESCE(SUM(input_tokens + output_tokens + cache_creation_tokens + cache_read_tokens), 0)
                 FROM token_usage GROUP BY session_id",
            )?;
            let mapped = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
            mapped.collect::<rusqlite::Result<HashMap<_, _>>>()?
        } else {
            HashMap::new()
        };

        #[allow(clippy::type_complexity)]
        struct SrcSession {
            id: i64,
            project_name: String,
            file_path: String,
            file_size: i64,
            file_mtime: i64,
            session_id: Option<String>,
            parent_session_id: Option<String>,
            first_timestamp: Option<i64>,
            last_timestamp: Option<i64>,
            duration_ms: i64,
            message_count: i64,
            model: Option<String>,
            indexed_at: i64,
            provider: String,
            archived_at: Option<i64>,
            last_seen: Option<i64>,
            extras: Option<String>,
            source_key: Option<String>,
            raw_cwd: Option<String>,
            worktree_name: Option<String>,
            repo_remote: Option<String>,
            host: String,
            present_on_disk: bool,
        }

        let src_sessions: Vec<SrcSession> = {
            let mut st = src.prepare(&src_select)?;
            let mapped = st.query_map([], |r| {
                let id: i64 = r.get(0)?;
                Ok(SrcSession {
                    id,
                    project_name: r.get(1)?,
                    file_path: r.get(2)?,
                    file_size: r.get(3)?,
                    file_mtime: r.get(4)?,
                    session_id: r.get(5)?,
                    parent_session_id: r.get(6)?,
                    first_timestamp: r.get(7)?,
                    last_timestamp: r.get(8)?,
                    duration_ms: r.get(9)?,
                    message_count: r.get(10)?,
                    model: r.get(11)?,
                    indexed_at: r.get(12)?,
                    provider: r.get(13)?,
                    archived_at: r.get(14)?,
                    last_seen: r.get(15)?,
                    extras: r.get(16)?,
                    source_key: r.get(17)?,
                    raw_cwd: r.get(18)?,
                    worktree_name: r.get(19)?,
                    repo_remote: src_remotes.get(&id).cloned().flatten(),
                    host: r.get::<_, String>(20)?,
                    present_on_disk: r.get::<_, i64>(21)? != 0,
                })
            })?;
            mapped.collect::<rusqlite::Result<Vec<_>>>()?
        };

        let mut existing: HashMap<(String, String), (i64, i64, i64, i64)> = HashMap::new();
        // Load ALL file_paths (including superseded rows) except rows about to
        // be replaced in `replace_host`, so UNIQUE(file_path) collision detection
        // never misses a superseded destination copy.
        let mut used_paths: HashSet<String> = {
            let mut st = match replace_host {
                Some(_) => self
                    .conn
                    .prepare("SELECT file_path FROM sessions WHERE host != ?")?,
                None => self.conn.prepare("SELECT file_path FROM sessions")?,
            };
            match replace_host {
                Some(rh) => st
                    .query_map(params![rh], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<HashSet<_>>>()?,
                None => st
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<HashSet<_>>>()?,
            }
        };
        {
            let mut st = self.conn.prepare(
                "SELECT s.id, s.provider, s.session_id, s.parent_session_id, s.source_key,
                        s.file_path, s.message_count,
                        COALESCE(s.last_timestamp, s.first_timestamp, 0),
                        COALESCE((SELECT SUM(input_tokens + output_tokens + cache_creation_tokens + cache_read_tokens)
                                  FROM token_usage tu WHERE tu.session_id = s.id), 0),
                        s.host
                 FROM sessions s
                 WHERE s.superseded_by IS NULL",
            )?;
            let rows = st.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, i64>(8)?,
                    r.get::<_, String>(9)?,
                ))
            })?;
            for row in rows {
                let (id, prov, sid, parent_sid, source_key, fpath, msgs, ts, toks, row_host) = row?;
                if replace_host.is_some_and(|rh| row_host == rh) {
                    continue;
                }
                let key = merge_dedup_key(
                    &prov,
                    sid.as_deref(),
                    parent_sid.as_deref(),
                    source_key.as_deref(),
                    &fpath,
                    &row_host,
                );
                existing
                    .entry(key)
                    .and_modify(|e| {
                        if (toks, msgs, ts) > (e.3, e.1, e.2) {
                            *e = (id, msgs, ts, toks);
                        }
                    })
                    .or_insert((id, msgs, ts, toks));
            }
        }

        let src_has_cost_source = src_tu_cols.contains("cost_source");
        let tu_cost_source_expr = if src_has_cost_source {
            "cost_source"
        } else {
            "'computed'"
        };
        let tu_fast_expr = if src_tu_cols.contains("fast_usage") {
            "fast_usage"
        } else {
            "NULL"
        };
        let coverage_expr = if src_tu_cols.contains("cache_write_reported")
            && src_tu_cols.contains("cache_write_unreported")
        {
            "cache_write_reported, cache_write_unreported"
        } else {
            "NULL, NULL"
        };
        let src_tu_sql = format!(
            "SELECT model, assistant_message_count, input_tokens, output_tokens,
                    cache_creation_tokens, cache_read_tokens, cost_usd,
                    inference_geo, speed, service_tier, iterations,
                    {tu_cost_source_expr}, {tu_fast_expr}, {coverage_expr}
             FROM token_usage WHERE session_id = ?"
        );
        let has_tool_calls = table_exists(&src, "tool_calls");
        let has_turn_durations = table_exists(&src, "turn_durations");
        let has_pr_links = table_exists(&src, "pr_links");
        let has_file_mods = table_exists(&src, "file_modifications");
        let has_thinking = table_exists(&src, "thinking_usage");
        let has_stop_reasons = table_exists(&src, "stop_reasons");
        let has_attachments = table_exists(&src, "attachments");
        let has_perms = table_exists(&src, "permission_changes");

        let known_roots: Vec<(String, Option<String>)> = {
            let mut st = self.conn.prepare(
                "SELECT project_name, repo_remote FROM sessions
                 WHERE worktree_name IS NULL AND project_name != ''
                 GROUP BY project_name
                 ORDER BY COUNT(*) DESC, LENGTH(project_name) ASC, project_name ASC",
            )?;
            let mapped = st.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })?;
            mapped.collect::<rusqlite::Result<Vec<_>>>()?
        };

        let mut report = MergeReport::default();
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // C1 transactional replacement for `--remote <H> --remote-mode index --rebuild`:
        // delete inside the same IMMEDIATE transaction so any merge error rolls back.
        if let Some(rh) = replace_host {
            let del_ids: Vec<i64> = {
                let mut st = tx.prepare("SELECT id FROM sessions WHERE host = ?")?;
                st.query_map(params![rh], |r| r.get::<_, i64>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            for id in del_ids {
                delete_session_derived(&tx, id)?;
                tx.execute("DELETE FROM sessions WHERE id = ?", params![id])?;
            }
            tx.execute(
                "UPDATE sessions SET superseded_by = NULL
                 WHERE superseded_by IS NOT NULL
                   AND superseded_by NOT IN (SELECT id FROM sessions)",
                [],
            )?;
        }
        let project_overrides = crate::config::source_config()
            .map(|c| c.projects)
            .unwrap_or_default();
        let mut resolver = ProjectResolver::new_remote(&project_overrides);
        for (root, remote) in &known_roots {
            resolver.register_known_root(root, remote.as_deref());
        }

        let mut merged_dst_rowids: Vec<i64> = Vec::new();
        let mut legacy_src_to_dst: HashMap<i64, i64> = HashMap::new();

        for s in &src_sessions {
            // Resolve target host for this source row (M4): preserve non-empty
            // source remote host labels; apply `default_src_local_host` only to
            // rows that were local (`host = ''`) on the source.
            let inserted_host = if s.host.is_empty() {
                default_src_local_host.clone()
            } else if s.host == self.local_host {
                String::new()
            } else {
                s.host.clone()
            };
            let dedup_key = merge_dedup_key(
                &s.provider,
                s.session_id.as_deref(),
                s.parent_session_id.as_deref(),
                s.source_key.as_deref(),
                &s.file_path,
                &inserted_host,
            );
            let src_tokens = *src_token_totals.get(&s.id).unwrap_or(&0);
            let src_ts = s.last_timestamp.or(s.first_timestamp).unwrap_or(0);

            let (dst_rowid, is_update) = if let Some(&(dst_id, dst_msgs, dst_ts, dst_tokens)) =
                existing.get(&dedup_key)
            {
                // Lexicographic richness ordering prevents a partial/truncated
                // copy with minor clock skew from wiping a complete session.
                let richer = (src_tokens, s.message_count, src_ts) > (dst_tokens, dst_msgs, dst_ts);
                if !richer {
                    report.skipped += 1;
                    continue;
                }
                delete_session_derived(&tx, dst_id)?;
                tx.execute(
                    "UPDATE sessions
                     SET first_timestamp = CASE
                             WHEN first_timestamp IS NULL THEN ?1
                             WHEN ?1 IS NULL THEN first_timestamp
                             ELSE MIN(first_timestamp, ?1)
                         END,
                         last_timestamp  = CASE
                             WHEN last_timestamp IS NULL THEN ?2
                             WHEN ?2 IS NULL THEN last_timestamp
                             ELSE MAX(last_timestamp, ?2)
                         END,
                         duration_ms     = MAX(duration_ms, ?3),
                         message_count   = ?4,
                         model           = COALESCE(?5, model),
                         extras          = COALESCE(?6, extras),
                         raw_cwd         = COALESCE(?7, raw_cwd),
                         worktree_name   = COALESCE(?8, worktree_name),
                         repo_remote     = COALESCE(?9, repo_remote)
                     WHERE id = ?10",
                    params![
                        s.first_timestamp,
                        s.last_timestamp,
                        s.duration_ms,
                        s.message_count,
                        s.model,
                        s.extras,
                        s.raw_cwd,
                        s.worktree_name,
                        s.repo_remote,
                        dst_id,
                    ],
                )?;
                existing.insert(dedup_key, (dst_id, s.message_count, src_ts, src_tokens));
                (dst_id, true)
            } else {
                let mut fpath = s.file_path.clone();
                let mut collision = false;
                if used_paths.contains(&fpath) {
                    collision = true;
                    fpath = format!("merged::{src_tag}::{}::{}", s.id, s.file_path);
                    let mut suffix = 1usize;
                    while used_paths.contains(&fpath) {
                        fpath = format!("merged::{src_tag}::{}::{suffix}::{}", s.id, s.file_path);
                        suffix += 1;
                    }
                }
                used_paths.insert(fpath.clone());

                // M2: For remote rows (`!inserted_host.is_empty()`), preserve the
                // source's `present_on_disk` / `archived_at` instead of probing
                // the remote path on the local disk (which falsely marked every
                // index-mode remote session as archived/retained).
                let (on_disk, archived_at) = if !inserted_host.is_empty() {
                    let live = s.present_on_disk;
                    let arch = if live {
                        s.archived_at
                    } else {
                        Some(s.archived_at.unwrap_or(now))
                    };
                    (live, arch)
                } else {
                    let live = !collision && Path::new(&fpath).exists();
                    let arch = if live {
                        None
                    } else {
                        Some(s.archived_at.unwrap_or(now))
                    };
                    (live, arch)
                };

                let (project_name, worktree_name, repo_remote) =
                    if s.repo_remote.is_some() || s.worktree_name.is_some() {
                        (
                            s.project_name.clone(),
                            s.worktree_name.clone(),
                            s.repo_remote.clone(),
                        )
                    } else {
                        let raw = s.raw_cwd.as_deref().unwrap_or(&s.project_name);
                        let norm = resolver.resolve(raw, s.repo_remote.as_deref());
                        (norm.project_root, norm.worktree_name, norm.repo_remote)
                    };

                let logical_key = compute_logical_session_key(
                    &s.provider,
                    s.parent_session_id.as_deref(),
                    s.session_id.as_deref(),
                    &fpath,
                );
                tx.execute(
                    "INSERT INTO sessions (
                        project_name, file_path, file_size, file_mtime,
                        session_id, parent_session_id, first_timestamp, last_timestamp,
                        duration_ms, message_count, model, indexed_at,
                        provider, present_on_disk, archived_at, last_seen,
                        extras, superseded_by, source_key, raw_cwd, worktree_name, repo_remote, host,
                        logical_session_key
                     ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, ?, ?, ?, ?, ?, ?)",
                    params![
                        project_name,
                        fpath,
                        s.file_size,
                        s.file_mtime,
                        s.session_id,
                        s.parent_session_id,
                        s.first_timestamp,
                        s.last_timestamp,
                        s.duration_ms,
                        s.message_count,
                        s.model,
                        s.indexed_at,
                        s.provider,
                        i64::from(on_disk),
                        archived_at,
                        s.last_seen.unwrap_or(now),
                        s.extras,
                        s.source_key,
                        s.raw_cwd.as_deref().unwrap_or(&s.project_name),
                        worktree_name,
                        repo_remote,
                        inserted_host,
                        logical_key,
                    ],
                )?;
                let new_id = tx.last_insert_rowid();
                existing.insert(dedup_key, (new_id, s.message_count, src_ts, src_tokens));
                (new_id, false)
            };

            let flags = MergeTableFlags {
                src_has_token_usage,
                src_has_cost_source,
                has_tool_calls,
                has_turn_durations,
                has_pr_links,
                has_file_mods,
                has_thinking,
                has_stop_reasons,
                has_attachments,
                has_perms,
                src_has_messages,
                src_has_legacy_fts,
            };
            copy_session_derived(
                &src,
                &tx,
                s.id,
                dst_rowid,
                &s.provider,
                &src_tu_sql,
                &flags,
                &mut legacy_src_to_dst,
                &mut report,
            )?;

            merged_dst_rowids.push(dst_rowid);
            if is_update {
                report.updated += 1;
            } else {
                report.inserted += 1;
            }
        }

        if src_has_legacy_fts && !legacy_src_to_dst.is_empty() {
            copy_legacy_fts_messages(&src, &tx, &legacy_src_to_dst, &mut report)?;
        }

        if report.inserted > 0 || report.updated > 0 {
            reconcile_codex_copies(&tx)?;
            reprice_merged_sessions(&tx, &merged_dst_rowids)?;
        }
        tx.commit()?;
        Ok(report)
    }
}

/// Build a deduplication key for [`IndexStore::merge_from`] that:
/// 1. Keeps Claude subagent transcripts distinct from their parent session,
/// 2. Prefers a non-generic `session_id` FIRST (preserving OpenCode/OpenClaw
///    cross-path deduplication, H2),
/// 3. Falls back to a path-independent `source_key`, and
/// 4. Scopes path-based fallbacks (including generic stems like OMP's
///    `changes.jsonl` -> `"changes"`) by `host` so two hosts sharing a path
///    never overwrite each other (C2, H3).
fn merge_dedup_key(
    provider: &str,
    session_id: Option<&str>,
    parent_session_id: Option<&str>,
    source_key: Option<&str>,
    file_path: &str,
    host: &str,
) -> (String, String) {
    if let Some(stable) = stable_session_identity_key(
        provider,
        session_id,
        parent_session_id,
        source_key,
        file_path,
    ) {
        return (provider.to_string(), stable);
    }
    (provider.to_string(), format!("{host}::{file_path}"))
}

/// Stable, path-independent identity key for a session (returns `None` when
/// only a path-based or generic filename stem is available). Shared by both
/// `merge_dedup_key` and same-host relocation matching in `sync_provider_for_host_locked` (H1).
pub(super) fn stable_session_identity_key(
    provider: &str,
    session_id: Option<&str>,
    parent_session_id: Option<&str>,
    source_key: Option<&str>,
    file_path: &str,
) -> Option<String> {
    let sid = session_id.map(str::trim).filter(|s| !s.is_empty());
    let parent = parent_session_id.map(str::trim).filter(|s| !s.is_empty());
    let skey = source_key.map(str::trim).filter(|s| !s.is_empty());

    // Claude subagents carry their parent's sessionId + parent_session_id; use
    // a stable discriminator (path-independent source_key or subagent filename)
    // so they neither overwrite the parent nor collapse into one another.
    if provider != "codex" && parent.is_some() {
        let leaf = skey
            .filter(|k| is_path_independent_key(k))
            .unwrap_or_else(|| {
                Path::new(file_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(file_path)
            });
        let parent_id = parent.unwrap_or_default();
        return Some(format!("{parent_id}::sub::{leaf}"));
    }

    // Prefer non-generic `session_id` FIRST (H2: OpenCode/OpenClaw source_keys
    // embed absolute DB/file paths).
    if let Some(id) = sid {
        let stem = Path::new(file_path).file_stem().and_then(|n| n.to_str());
        let is_generic_stem = stem == Some(id) && is_generic_filename_stem(id);
        if !is_generic_stem {
            return Some(id.to_string());
        }
    }

    // Fall back to `source_key` only when it is path-independent.
    if let Some(k) = skey
        && is_path_independent_key(k)
    {
        return Some(k.to_string());
    }

    None
}

fn is_path_independent_key(key: &str) -> bool {
    !key.starts_with('/') && !key.contains('/') && !key.contains('\\') && !key.contains("://")
}

pub(super) fn paths_overlap(a: &Path, b: &Path) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}

fn is_generic_filename_stem(stem: &str) -> bool {
    matches!(
        stem.to_ascii_lowercase().as_str(),
        "changes"
            | "events"
            | "messages"
            | "transcript"
            | "session"
            | "sessions"
            | "history"
            | "chat"
            | "index"
            | "base_state"
            | "ui_messages"
            | "api_conversation_history"
    )
}

fn table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?)",
        params![table],
        |r| r.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

fn table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let cols = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    Ok(cols)
}
