use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use super::IndexStore;
use super::helpers::{
    CLAUDE_PROJECT_PATH_REVISION, CODEX_TOKEN_USAGE_REVISION, CORRUPT_EPOCH_DURATION_THRESHOLD_MS,
    CURSOR_TURN_DURATION_REVISION, backfill_cache_writes, claude_project_from_stored_path,
    compress_message, compute_logical_session_key, delete_session_derived, encode_msg_type,
    inherit_codex_exec_wrapper_models_tx, now_unix_secs, reconcile_codex_copies,
    session_model_label,
};
use super::merge::stable_session_identity_key;
use super::sync_write::write_session_derived;
use super::types::KnownFile;
use crate::project::ProjectResolver;
use crate::providers::Provider;

impl IndexStore {
    /// Incrementally sync one provider's transcripts for `host` (`""` for local,
    /// or canonical remote host label). Every reconciliation query is scoped to
    /// `(provider.id(), host)` so a provider's sync never archives another
    /// provider's or host's rows. Callers must hold `acquire_write_lock()`.
    pub(super) fn sync_provider_for_host_locked(
        &mut self,
        provider: &Provider,
        host: &str,
        allow_soft_delete: bool,
    ) -> Result<usize> {
        let provider_id = provider.id();
        let is_local = host.is_empty();
        let rev_key = |base: &str| -> String {
            if is_local {
                base.to_string()
            } else {
                format!("{base}@{host}")
            }
        };
        let codex_rev_key = rev_key("codex_token_usage_revision");
        let claude_rev_key = rev_key("claude_project_path_revision");
        let cursor_rev_key = rev_key("cursor_turn_duration_revision");

        let rederive_codex_tokens = provider_id == "codex"
            && self
                .meta_get(&codex_rev_key)
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0)
                < CODEX_TOKEN_USAGE_REVISION;
        let rederive_claude_project_paths = provider_id == "claude"
            && self
                .meta_get(&claude_rev_key)
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0)
                < CLAUDE_PROJECT_PATH_REVISION;
        let rederive_cursor_turn_durations = provider_id == "cursor"
            && self
                .meta_get(&cursor_rev_key)
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0)
                < CURSOR_TURN_DURATION_REVISION;
        let rederive_provider_data = rederive_codex_tokens
            || rederive_claude_project_paths
            || rederive_cursor_turn_durations;

        // Load known file states for THIS `(provider, host)` only. `id` and
        // `present_on_disk` let us re-index in place and un-archive a file that
        // reappears without ever touching other hosts' rows. `known_by_dedup`
        // tracks stable non-path session identities so relocated sessions (e.g.
        // after `--reassign-host`, `--merge --merge-host`, or switching from
        // `index` to `transcripts` mode) update in place instead of
        // double-counting (H1).
        let mut known: HashMap<String, KnownFile> = HashMap::new();
        let mut known_by_source: HashMap<String, KnownFile> = HashMap::new();
        let mut known_by_dedup: HashMap<String, KnownFile> = HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT file_path, id, file_size, file_mtime, present_on_disk, source_key,
                        EXISTS (SELECT 1 FROM token_usage t WHERE t.session_id = sessions.id
                                AND t.cache_write_reported IS NULL),
                        cache_write_backfill_fp, session_id, parent_session_id
                 FROM sessions
                 WHERE provider = ? AND host = ?
                 ORDER BY superseded_by IS NULL",
            )?;
            let rows = stmt.query_map(params![provider_id, host], |row| {
                let file_path = row.get::<_, String>(0)?;
                Ok((
                    file_path.clone(),
                    KnownFile {
                        id: row.get::<_, i64>(1)?,
                        size: row.get::<_, i64>(2)?,
                        mtime: row.get::<_, i64>(3)?,
                        present: row.get::<_, i64>(4)?,
                        needs_coverage: row.get(6)?,
                        backfill_fp: row.get(7)?,
                        file_path,
                    },
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, Option<String>>(9)?,
                ))
            })?;
            for row in rows {
                let (p, k, source_key, session_id, parent_session_id) = row?;
                if let Some(ref sk) = source_key {
                    known_by_source.insert(sk.clone(), k.clone());
                }
                if let Some(dedup) = stable_session_identity_key(
                    provider_id,
                    session_id.as_deref(),
                    parent_session_id.as_deref(),
                    source_key.as_deref(),
                    &p,
                ) {
                    known_by_dedup.insert(dedup, k.clone());
                }
                known.insert(p, k);
            }
        }

        let files = provider.enumerate()?;
        let discovered_paths: HashSet<String> = files
            .iter()
            .map(|f| f.path.to_string_lossy().into_owned())
            .collect();
        let mut seen: HashSet<String> = HashSet::with_capacity(files.len());
        let now_secs = now_unix_secs() as i64;
        let mut indexed_count = 0usize;
        let mut reused_source_rows = HashSet::new();

        // Phase A (no DB write lock held): fingerprint every discovered file,
        // separating unchanged files that only need un-archiving from changed /
        // new files that must be parsed.
        struct ParseTask<'a> {
            discovered: &'a crate::providers::DiscoveredFile,
            path_str: String,
            backfill_id: Option<i64>,
            backfill_fp: Option<String>,
            size: i64,
            mtime: i64,
        }
        let mut unarchive_ids: Vec<i64> = Vec::new();
        let mut parse_tasks: Vec<ParseTask<'_>> = Vec::new();

        for discovered in &files {
            let path_str = discovered.path.to_string_lossy().into_owned();
            seen.insert(path_str.clone());
            let (size, mtime) = match provider.source_fingerprint(discovered) {
                Ok(fingerprint) => fingerprint,
                Err(_) => continue,
            };
            let mut backfill_id = None;
            let mut backfill_fp = None;
            if let Some(k) = known.get(&path_str)
                && k.size == size
                && k.mtime == mtime
                && !rederive_provider_data
            {
                if k.present == 0 {
                    unarchive_ids.push(k.id);
                }
                // Attempt each (size, mtime) at most once: legacy rows whose
                // retained counters can never match a fresh parse stay NULL
                // (unknown coverage) but must not be re-parsed on every sync.
                let fp = format!("{size}:{mtime}");
                if !k.needs_coverage || k.backfill_fp.as_deref() == Some(fp.as_str()) {
                    continue;
                }
                backfill_id = Some(k.id);
                backfill_fp = Some(fp);
            }
            parse_tasks.push(ParseTask {
                backfill_id,
                backfill_fp,
                discovered,
                path_str,
                size,
                mtime,
            });
        }

        // Phase B (parallel, bounded waves): parse changed/new files in waves of
        // 256 using `std::thread::scope`, moving message strings (`std::mem::take`)
        // instead of cloning so peak RAM stays small even on full rebuilds.
        // Worker panics propagate as errors.
        type ParsedMsg = (i64, Option<i64>, String, Vec<u8>);
        type ParsedBatchItem = (
            usize,
            Result<(crate::providers::ProviderRecord, Vec<ParsedMsg>)>,
        );
        let parse_one =
            |task: &ParseTask| -> Result<(crate::providers::ProviderRecord, Vec<ParsedMsg>)> {
                let mut entry = provider.parse(task.discovered)?;
                if task.backfill_id.is_some() {
                    entry.messages.clear();
                    return Ok((entry, Vec::new()));
                }
                let raw_msgs = std::mem::take(&mut entry.messages);
                let mut msgs = Vec::with_capacity(raw_msgs.len());
                for m in raw_msgs {
                    let blob = compress_message(&m.content)?;
                    msgs.push((
                        encode_msg_type(&m.msg_type),
                        m.timestamp_ms,
                        m.content,
                        blob,
                    ));
                }
                Ok((entry, msgs))
            };

        // Seed canonical project/worktree resolver with known non-worktree roots
        // and user config overrides before writing. Disable local filesystem
        // `.git` inspection for remote hosts (M3).
        let overrides = crate::config::source_config()
            .map(|c| c.projects)
            .unwrap_or_default();
        let mut resolver = ProjectResolver::with_local_fs(&overrides, is_local);
        {
            let mut stmt = self.conn.prepare(
                "SELECT project_name, repo_remote
                 FROM sessions
                 WHERE worktree_name IS NULL
                 GROUP BY project_name
                 ORDER BY COUNT(*) DESC, LENGTH(project_name) ASC, project_name ASC",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })?;
            for row in rows.flatten() {
                resolver.register_known_root(&row.0, row.1.as_deref());
            }
        }

        const WAVE_SIZE: usize = 256;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        if !unarchive_ids.is_empty() {
            let mut stmt = tx.prepare_cached(
                "UPDATE sessions
                 SET present_on_disk = 1, archived_at = NULL, last_seen = ?
                 WHERE id = ?",
            )?;
            for id in unarchive_ids {
                stmt.execute(params![now_secs, id])?;
            }
        }

        for (wave_offset, wave) in parse_tasks.chunks(WAVE_SIZE).enumerate() {
            let base_idx = wave_offset * WAVE_SIZE;
            let parsed_results: Vec<ParsedBatchItem> = if wave.len() <= 2 {
                wave.iter()
                    .enumerate()
                    .map(|(i, task)| (base_idx + i, parse_one(task)))
                    .collect()
            } else {
                let workers = std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(4)
                    .min(8)
                    .min(wave.len());
                let next_idx = std::sync::atomic::AtomicUsize::new(0);
                let mut all_out: Vec<ParsedBatchItem> = Vec::with_capacity(wave.len());
                let mut worker_panicked = false;
                std::thread::scope(|s| {
                    let mut handles = Vec::with_capacity(workers);
                    for _ in 0..workers {
                        handles.push(s.spawn(|| {
                            let mut local = Vec::new();
                            loop {
                                let i = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                if i >= wave.len() {
                                    break;
                                }
                                local.push((base_idx + i, parse_one(&wave[i])));
                            }
                            local
                        }));
                    }
                    for h in handles {
                        match h.join() {
                            Ok(part) => all_out.extend(part),
                            Err(_) => worker_panicked = true,
                        }
                    }
                });
                if worker_panicked {
                    anyhow::bail!("parallel transcript parser worker panicked during sync");
                }
                all_out.sort_by_key(|(i, _)| *i);
                all_out
            };

            // Pre-seed resolver with non-worktree entries from this wave so
            // worktrees discovered in the same batch link immediately.
            for (task_idx, parsed) in &parsed_results {
                if let Ok((entry, _)) = parsed {
                    let raw = if entry.project_display.is_empty() {
                        &parse_tasks[*task_idx].discovered.project_display
                    } else {
                        &entry.project_display
                    };
                    resolver.register_known_root(raw, entry.repo_remote.as_deref());
                }
            }

            for (task_idx, parsed) in parsed_results {
                let task = &parse_tasks[task_idx];
                let discovered = task.discovered;
                let file_path = &discovered.path;
                let path_str = &task.path_str;
                let size = task.size;
                let mtime = task.mtime;

                let Ok((mut entry, precompressed_msgs)) = parsed else {
                    continue;
                };

                if let Some(id) = task.backfill_id {
                    if backfill_cache_writes(&tx, id, provider_id, &entry)? {
                        indexed_count += 1;
                    }
                    tx.prepare_cached(
                        "UPDATE sessions SET cache_write_backfill_fp = ?1 WHERE id = ?2",
                    )?
                    .execute(params![task.backfill_fp, id])?;
                    continue;
                }

                let discovered_source_key = discovered.source_key.clone();
                let prior = known.get(path_str);
                // Defensive lookup inside the write transaction in case a row
                // for `file_path` already exists. If it belongs to a DIFFERENT
                // host, skip this file so local sync can never steal a
                // remote-attributed row (H1).
                let existing_by_path: Option<(i64, String)> = if prior.is_some() {
                    None
                } else {
                    tx.prepare_cached("SELECT id, host FROM sessions WHERE file_path = ?")?
                        .query_row(params![path_str], |r| {
                            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                        })
                        .optional()?
                };
                if let Some((_, existing_host)) = &existing_by_path
                    && existing_host != host
                {
                    continue;
                }
                let existing_same_host_id = existing_by_path.map(|(id, _)| id);
                let matched_by_path = prior.is_some() || existing_same_host_id.is_some();
                let mut reuse_id = match prior {
                    Some(k) => Some(k.id),
                    None => existing_same_host_id.or_else(|| {
                        discovered_source_key
                            .as_ref()
                            .and_then(|key| known_by_source.get(key))
                            .filter(|k| {
                                !discovered_paths.contains(&k.file_path)
                                    && !reused_source_rows.contains(&k.id)
                            })
                            .map(|k| k.id)
                    }),
                };

                let discovered_parent_session_id = discovered.parent_session_id.clone();
                let effective_sid = entry.session_id.clone().or_else(|| {
                    file_path
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                });
                let effective_parent = entry
                    .parent_session_id
                    .as_deref()
                    .or(discovered_parent_session_id.as_deref());
                let effective_source_key = entry
                    .source_key
                    .as_deref()
                    .or(discovered_source_key.as_deref());

                // H1: For providers without a discovery-time `source_key` (e.g.
                // Claude, OMP, Pi, Gemini), match relocated rows on the same
                // host by stable non-path session identity so `--reassign-host`
                // or `--merge --merge-host` followed by `--remote` reuses the
                // row in place instead of double-counting.
                let mut matched_dedup_old_path: Option<String> = None;
                if reuse_id.is_none()
                    && let Some(dedup_key) = stable_session_identity_key(
                        provider_id,
                        effective_sid.as_deref(),
                        effective_parent,
                        effective_source_key,
                        path_str,
                    )
                    && let Some(k) = known_by_dedup.get(&dedup_key)
                    && !discovered_paths.contains(&k.file_path)
                    && !reused_source_rows.contains(&k.id)
                {
                    reuse_id = Some(k.id);
                    matched_dedup_old_path = Some(k.file_path.clone());
                }

                if provider_id == "codex"
                    && !matched_by_path
                    && let Some(row_id) = reuse_id
                {
                    let retained_tokens: i64 = tx.query_row(
                    "SELECT COALESCE(SUM(input_tokens + output_tokens + cache_creation_tokens + cache_read_tokens), 0)
                     FROM token_usage WHERE session_id = ?", [row_id], |r| r.get(0))?;
                    let parsed_tokens = if entry.model_usage.is_empty() {
                        entry.usage.total_tokens()
                    } else {
                        entry
                            .model_usage
                            .values()
                            .map(|m| m.usage.total_tokens())
                            .sum()
                    };
                    if parsed_tokens < retained_tokens as u64 {
                        reuse_id = None;
                        matched_dedup_old_path = None;
                    }
                }

                if let Some(row_id) = reuse_id {
                    if !matched_by_path {
                        if let Some(old_path) = matched_dedup_old_path {
                            seen.insert(old_path);
                        } else if let Some(k) = discovered_source_key
                            .as_ref()
                            .and_then(|key| known_by_source.get(key))
                        {
                            seen.insert(k.file_path.clone());
                        }
                    }
                    reused_source_rows.insert(row_id);
                    delete_session_derived(&tx, row_id)?;
                }

                let embedded_project_is_stale = is_local
                    && provider_id == "claude"
                    && !entry.project_display.is_empty()
                    && !Path::new(&entry.project_display).exists()
                    && Path::new(&discovered.project_display).exists();
                let raw_project = if entry.project_display.is_empty() || embedded_project_is_stale {
                    discovered.project_display.clone()
                } else {
                    entry.project_display.clone()
                };
                let pr_repo_hint = entry
                    .pr_links
                    .iter()
                    .find(|(_, _, repo, _)| !repo.is_empty())
                    .map(|(_, _, repo, _)| repo.as_str());
                let repo_hint = entry.repo_remote.as_deref().or(pr_repo_hint);
                let resolved_proj = resolver.resolve(&raw_project, repo_hint);
                let project_display = if resolved_proj.project_root.is_empty() {
                    raw_project.clone()
                } else {
                    resolved_proj.project_root
                };

                if entry.session_id.is_none() {
                    entry.session_id = file_path
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned());
                }
                let source_key = entry
                    .source_key
                    .as_deref()
                    .or(discovered_source_key.as_deref());
                let parent_session_id = entry
                    .parent_session_id
                    .as_deref()
                    .or(discovered_parent_session_id.as_deref());

                let archived_at: Option<i64> = if discovered.archived {
                    Some(now_secs)
                } else {
                    None
                };

                let first_ts = entry.first_timestamp.map(|d| d.timestamp_millis());
                let last_ts = entry.last_timestamp.map(|d| d.timestamp_millis());
                let session_model = session_model_label(entry.model.as_deref(), &entry.model_usage);
                let logical_key = compute_logical_session_key(
                    provider_id,
                    parent_session_id,
                    entry.session_id.as_deref(),
                    path_str,
                );

                let row_id = if let Some(old_id) = reuse_id {
                    let mut stmt = tx.prepare_cached(
                    r#"UPDATE sessions SET
                           project_name = ?, file_size = ?, file_mtime = ?, session_id = ?,
                           parent_session_id = ?, first_timestamp = ?, last_timestamp = ?,
                           duration_ms = ?, message_count = ?, model = ?, indexed_at = ?,
                           provider = ?, present_on_disk = 1, archived_at = ?, last_seen = ?, extras = ?,
                           source_key = ?, file_path = ?, raw_cwd = ?, worktree_name = ?, repo_remote = ?,
                           cache_write_backfill_fp = NULL, logical_session_key = ?
                       WHERE id = ?"#,
                )?;
                    stmt.execute(params![
                        project_display,
                        size,
                        mtime,
                        entry.session_id,
                        parent_session_id,
                        first_ts,
                        last_ts,
                        entry.duration_ms as i64,
                        entry.message_count as i64,
                        session_model,
                        now_secs,
                        provider_id,
                        archived_at,
                        now_secs,
                        entry.extras,
                        source_key,
                        path_str,
                        resolved_proj.raw_cwd,
                        resolved_proj.worktree_name,
                        resolved_proj.repo_remote,
                        logical_key,
                        old_id,
                    ])?;
                    old_id
                } else {
                    let mut stmt = tx.prepare_cached(
                    r#"INSERT INTO sessions
                       (project_name, file_path, file_size, file_mtime, session_id, parent_session_id,
                        first_timestamp, last_timestamp, duration_ms, message_count, model, indexed_at,
                        provider, present_on_disk, archived_at, last_seen, extras, source_key,
                        raw_cwd, worktree_name, repo_remote, host, logical_session_key)
                       VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 1, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
                )?;
                    stmt.execute(params![
                        project_display,
                        path_str,
                        size,
                        mtime,
                        entry.session_id,
                        parent_session_id,
                        first_ts,
                        last_ts,
                        entry.duration_ms as i64,
                        entry.message_count as i64,
                        session_model,
                        now_secs,
                        provider_id,
                        archived_at,
                        now_secs,
                        entry.extras,
                        source_key,
                        resolved_proj.raw_cwd,
                        resolved_proj.worktree_name,
                        resolved_proj.repo_remote,
                        host,
                        logical_key,
                    ])?;
                    tx.last_insert_rowid()
                };

                write_session_derived(&tx, row_id, &entry, precompressed_msgs)?;

                indexed_count += 1;
            }
        }

        // Soft-delete entries whose source file is gone (skipped when a remote
        // transfer was partial so vanished/unreadable files are never archived).
        if allow_soft_delete {
            let mut upd_proj =
                tx.prepare_cached("UPDATE sessions SET project_name = ? WHERE id = ?")?;
            let mut upd_soft = tx.prepare_cached(
                "UPDATE sessions
                 SET present_on_disk = 0, archived_at = COALESCE(archived_at, ?)
                 WHERE id = ?",
            )?;
            for (path, k) in &known {
                if is_local
                    && rederive_claude_project_paths
                    && !seen.contains(path)
                    && let Some(project) =
                        claude_project_from_stored_path(provider.root_dir(), path)
                {
                    upd_proj.execute(params![project, k.id])?;
                }
                if !seen.contains(path) && k.present == 1 {
                    upd_soft.execute(params![now_secs, k.id])?;
                }
            }
        }

        if provider_id == "codex" {
            reconcile_codex_copies(&tx)?;
            inherit_codex_exec_wrapper_models_tx(&tx)?;
            tx.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES (?, ?)",
                params![codex_rev_key, CODEX_TOKEN_USAGE_REVISION.to_string()],
            )?;
        } else if provider_id == "claude" {
            tx.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES (?, ?)",
                params![claude_rev_key, CLAUDE_PROJECT_PATH_REVISION.to_string()],
            )?;
        } else if provider_id == "cursor" {
            if rederive_cursor_turn_durations {
                // Clean any remaining epoch-corrupted turns on retained-only or
                // unparseable Cursor sessions scoped to THIS host (H2).
                tx.execute(
                    "DELETE FROM turn_durations
                     WHERE (duration_ms >= ? OR duration_ms < 0)
                       AND session_rowid IN (
                           SELECT id FROM sessions WHERE provider = 'cursor' AND host = ?
                       )",
                    params![CORRUPT_EPOCH_DURATION_THRESHOLD_MS, host],
                )?;
            }
            tx.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES (?, ?)",
                params![cursor_rev_key, CURSOR_TURN_DURATION_REVISION.to_string()],
            )?;
        }

        if is_local {
            tx.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES (?, ?)",
                params![
                    format!("last_sync:{provider_id}"),
                    now_unix_secs().to_string()
                ],
            )?;
            // Stamp the provider's data root so `provider_is_stale` can invalidate
            // the staleness shortcut when the root changes (e.g. a different $HOME
            // sharing one `SCRIBER_DIR`).
            tx.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES (?, ?)",
                params![
                    format!("sessions_root:{provider_id}"),
                    provider.source_stamp()
                ],
            )?;
        } else {
            tx.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES (?, ?)",
                params![
                    format!("last_sync_host:{host}:{provider_id}"),
                    now_unix_secs().to_string()
                ],
            )?;
        }
        tx.commit()?;

        // Populate SQLite query planner statistics once after a fresh DB's
        // initial bulk sync so newly created databases match upgraded DB plans.
        if indexed_count >= 50 {
            let has_stats: bool = self
                .conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sqlite_stat1')",
                    [],
                    |r| r.get(0),
                )
                .unwrap_or(false);
            if !has_stats {
                let _ = self.conn.execute_batch("ANALYZE;");
            }
        }

        Ok(indexed_count)
    }

    // --- Query methods ---
}
