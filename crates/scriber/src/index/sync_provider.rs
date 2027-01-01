use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use super::IndexStore;
use super::helpers::{
    CLAUDE_PROJECT_PATH_REVISION, CLAUDE_USAGE_REVISION, CODEX_TOKEN_USAGE_REVISION,
    CURSOR_TURN_DURATION_REVISION, PROVIDER_COST_REVISION, PROVIDER_TELEMETRY_REVISION,
    backfill_cache_writes, compress_message, compute_logical_session_key, delete_session_derived,
    encode_msg_type, now_unix_secs, session_model_label,
};
use super::merge::stable_session_identity_key;
use super::sync_write::{
    RederiveState, soft_delete_missing_sessions, stamp_provider_sync_meta, write_session_derived,
};
use super::types::KnownFile;
use crate::project::ProjectResolver;
use crate::providers::{DiscoveredFile, Provider, ProviderRecord};

type ParsedMsg = (i64, Option<i64>, String, Vec<u8>);
type ParsedBatchItem = (usize, Result<(ProviderRecord, Vec<ParsedMsg>)>);

struct KnownSessions {
    by_path: HashMap<String, KnownFile>,
    by_source: HashMap<String, KnownFile>,
    by_dedup: HashMap<String, KnownFile>,
}

struct ParseTask<'a> {
    discovered: &'a DiscoveredFile,
    path_str: String,
    backfill_id: Option<i64>,
    backfill_fp: Option<String>,
    size: i64,
    mtime: i64,
}

enum ReuseDecision {
    SkipForeignHost,
    InsertNew,
    Reuse(i64),
}

struct SyncWriteCtx<'a> {
    provider_id: &'a str,
    host: &'a str,
    is_local: bool,
    now_secs: i64,
    known: &'a KnownSessions,
    discovered_paths: &'a HashSet<String>,
    seen: &'a mut HashSet<String>,
    reused_source_rows: &'a mut HashSet<i64>,
    resolver: &'a mut ProjectResolver,
}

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
        let rederive = self.compute_rederive_state(provider_id, host);
        let known = self.load_known_sessions(provider_id, host)?;

        let files = provider.enumerate()?;
        let discovered_paths: HashSet<String> = files
            .iter()
            .map(|f| f.path.to_string_lossy().into_owned())
            .collect();
        let (mut seen, unarchive_ids, parse_tasks) =
            plan_parse_tasks(provider, &files, &known.by_path, rederive.rederive_any);
        let mut resolver = self.seed_project_resolver(is_local)?;
        let now_secs = now_unix_secs() as i64;
        let mut indexed_count = 0usize;
        let mut reused_source_rows = HashSet::new();

        const WAVE_SIZE: usize = 256;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !unarchive_ids.is_empty() {
            let mut stmt = tx.prepare_cached(
                "UPDATE sessions SET present_on_disk = 1, archived_at = NULL, last_seen = ? WHERE id = ?",
            )?;
            for id in unarchive_ids {
                stmt.execute(params![now_secs, id])?;
            }
        }

        let mut ctx = SyncWriteCtx {
            provider_id,
            host,
            is_local,
            now_secs,
            known: &known,
            discovered_paths: &discovered_paths,
            seen: &mut seen,
            reused_source_rows: &mut reused_source_rows,
            resolver: &mut resolver,
        };
        for (wave_offset, wave) in parse_tasks.chunks(WAVE_SIZE).enumerate() {
            let parsed_results = parse_wave(provider, wave, wave_offset * WAVE_SIZE)?;
            for (task_idx, parsed) in &parsed_results {
                if let Ok((entry, _)) = parsed {
                    let raw = if entry.project_display.is_empty() {
                        &parse_tasks[*task_idx].discovered.project_display
                    } else {
                        &entry.project_display
                    };
                    ctx.resolver
                        .register_known_root(raw, entry.repo_remote.as_deref());
                }
            }
            for (task_idx, parsed) in parsed_results {
                let Ok((entry, precompressed_msgs)) = parsed else {
                    continue;
                };
                if apply_parsed_task(
                    &tx,
                    &parse_tasks[task_idx],
                    entry,
                    precompressed_msgs,
                    &mut ctx,
                )? {
                    indexed_count += 1;
                }
            }
        }

        if allow_soft_delete {
            soft_delete_missing_sessions(
                &tx,
                provider.root_dir(),
                &known.by_path,
                &seen,
                is_local && rederive.rederive_claude_project_paths,
                now_secs,
            )?;
        }
        stamp_provider_sync_meta(&tx, provider, host, &rederive)?;
        tx.commit()?;
        self.maybe_analyze_after_bulk_sync(indexed_count);
        Ok(indexed_count)
    }

    fn compute_rederive_state(&self, provider_id: &str, host: &str) -> RederiveState {
        let rev_key = |base: &str| {
            if host.is_empty() {
                base.to_string()
            } else {
                format!("{base}@{host}")
            }
        };
        let codex_rev_key = rev_key("codex_token_usage_revision");
        let claude_rev_key = rev_key("claude_project_path_revision");
        let claude_usage_rev_key = rev_key("claude_usage_revision");
        let cursor_rev_key = rev_key("cursor_turn_duration_revision");
        let provider_cost_rev_key = rev_key(&format!("provider_cost_revision:{provider_id}"));
        let telemetry_rev_key = rev_key(&format!("provider_telemetry_revision:{provider_id}"));
        let meta_ver = |key: &str| {
            self.meta_get(key)
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0)
        };
        let rederive_codex =
            provider_id == "codex" && meta_ver(&codex_rev_key) < CODEX_TOKEN_USAGE_REVISION;
        let rederive_claude =
            provider_id == "claude" && meta_ver(&claude_rev_key) < CLAUDE_PROJECT_PATH_REVISION;
        let rederive_claude_usage =
            provider_id == "claude" && meta_ver(&claude_usage_rev_key) < CLAUDE_USAGE_REVISION;
        let rederive_cursor =
            provider_id == "cursor" && meta_ver(&cursor_rev_key) < CURSOR_TURN_DURATION_REVISION;
        let rederive_provider_cost = matches!(provider_id, "opencode" | "kilo" | "continue")
            && meta_ver(&provider_cost_rev_key) < PROVIDER_COST_REVISION;
        let rederive_telemetry =
            provider_id != "claude" && meta_ver(&telemetry_rev_key) < PROVIDER_TELEMETRY_REVISION;
        RederiveState {
            codex_rev_key,
            claude_rev_key,
            claude_usage_rev_key,
            cursor_rev_key,
            provider_cost_rev_key,
            telemetry_rev_key,
            rederive_claude_project_paths: rederive_claude,
            rederive_cursor_turn_durations: rederive_cursor,
            rederive_provider_cost,
            rederive_any: rederive_codex
                || rederive_claude
                || rederive_claude_usage
                || rederive_cursor
                || rederive_provider_cost
                || rederive_telemetry,
        }
    }

    /// Load known file states for THIS `(provider, host)` only. `known.by_dedup`
    /// tracks stable non-path session identities so relocated sessions update in
    /// place instead of double-counting (H1).
    fn load_known_sessions(&self, provider_id: &str, host: &str) -> Result<KnownSessions> {
        let mut by_path = HashMap::new();
        let mut by_source = HashMap::new();
        let mut by_dedup = HashMap::new();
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
                    id: row.get(1)?,
                    size: row.get(2)?,
                    mtime: row.get(3)?,
                    present: row.get(4)?,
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
                by_source.insert(sk.clone(), k.clone());
            }
            if let Some(dedup) = stable_session_identity_key(
                provider_id,
                session_id.as_deref(),
                parent_session_id.as_deref(),
                source_key.as_deref(),
                &p,
            ) {
                by_dedup.insert(dedup, k.clone());
            }
            by_path.insert(p, k);
        }
        Ok(KnownSessions {
            by_path,
            by_source,
            by_dedup,
        })
    }

    fn seed_project_resolver(&self, is_local: bool) -> Result<ProjectResolver> {
        // Seed canonical project/worktree resolver with known non-worktree roots
        // and user config overrides before writing. Disable local filesystem
        // `.git` inspection for remote hosts (M3).
        let overrides = crate::config::source_config()
            .map(|c| c.projects)
            .unwrap_or_default();
        let mut resolver = ProjectResolver::with_local_fs(&overrides, is_local);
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
        Ok(resolver)
    }

    fn maybe_analyze_after_bulk_sync(&self, indexed_count: usize) {
        if indexed_count == 0 {
            return;
        }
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
                return;
            }
        }
        let _ = self.conn.execute_batch("PRAGMA optimize;");
    }
}

/// Phase A (no DB write lock held): fingerprint every discovered file,
/// separating unchanged files that only need un-archiving from changed /
/// new files that must be parsed.
fn plan_parse_tasks<'a>(
    provider: &Provider,
    files: &'a [DiscoveredFile],
    known: &HashMap<String, KnownFile>,
    rederive_provider_data: bool,
) -> (HashSet<String>, Vec<i64>, Vec<ParseTask<'a>>) {
    let mut seen = HashSet::with_capacity(files.len());
    let mut unarchive_ids = Vec::new();
    let mut parse_tasks = Vec::new();
    for discovered in files {
        let path_str = discovered.path.to_string_lossy().into_owned();
        seen.insert(path_str.clone());
        let Ok((size, mtime)) = provider.source_fingerprint(discovered) else {
            continue;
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
            discovered,
            path_str,
            backfill_id,
            backfill_fp,
            size,
            mtime,
        });
    }
    (seen, unarchive_ids, parse_tasks)
}

fn parse_one_task(
    provider: &Provider,
    task: &ParseTask<'_>,
) -> Result<(ProviderRecord, Vec<ParsedMsg>)> {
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
}

/// Phase B (parallel, bounded waves): parse changed/new files in waves of
/// 256 using `std::thread::scope`, moving message strings (`std::mem::take`)
/// instead of cloning so peak RAM stays small even on full rebuilds.
fn parse_wave(
    provider: &Provider,
    wave: &[ParseTask<'_>],
    base_idx: usize,
) -> Result<Vec<ParsedBatchItem>> {
    if wave.len() <= 2 {
        return Ok(wave
            .iter()
            .enumerate()
            .map(|(i, task)| (base_idx + i, parse_one_task(provider, task)))
            .collect());
    }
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
                    local.push((base_idx + i, parse_one_task(provider, &wave[i])));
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
    Ok(all_out)
}

fn resolve_reuse_target(
    tx: &rusqlite::Transaction<'_>,
    task: &ParseTask<'_>,
    entry: &ProviderRecord,
    ctx: &mut SyncWriteCtx<'_>,
) -> Result<ReuseDecision> {
    let path_str = &task.path_str;
    let discovered = task.discovered;
    let prior = ctx.known.by_path.get(path_str);
    // Defensive lookup inside the write transaction in case a row for
    // `file_path` already exists. If it belongs to a DIFFERENT host, skip
    // this file so local sync can never steal a remote-attributed row (H1).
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
        && existing_host != ctx.host
    {
        return Ok(ReuseDecision::SkipForeignHost);
    }
    let existing_same_host_id = existing_by_path.map(|(id, _)| id);
    let matched_by_path = prior.is_some() || existing_same_host_id.is_some();
    let mut reuse_id = match prior {
        Some(k) => Some(k.id),
        None => existing_same_host_id.or_else(|| {
            discovered
                .source_key
                .as_ref()
                .and_then(|key| ctx.known.by_source.get(key))
                .filter(|k| {
                    !ctx.discovered_paths.contains(&k.file_path)
                        && !ctx.reused_source_rows.contains(&k.id)
                })
                .map(|k| k.id)
        }),
    };

    let effective_sid = entry.session_id.clone().or_else(|| {
        discovered
            .path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
    });
    let effective_parent = entry
        .parent_session_id
        .as_deref()
        .or(discovered.parent_session_id.as_deref());
    let effective_source_key = entry
        .source_key
        .as_deref()
        .or(discovered.source_key.as_deref());

    // H1: Match relocated rows on the same host by stable non-path session identity.
    let mut matched_dedup_old_path: Option<String> = None;
    if reuse_id.is_none()
        && let Some(dedup_key) = stable_session_identity_key(
            ctx.provider_id,
            effective_sid.as_deref(),
            effective_parent,
            effective_source_key,
            path_str,
        )
        && let Some(k) = ctx.known.by_dedup.get(&dedup_key)
        && !ctx.discovered_paths.contains(&k.file_path)
        && !ctx.reused_source_rows.contains(&k.id)
    {
        reuse_id = Some(k.id);
        matched_dedup_old_path = Some(k.file_path.clone());
    }

    if ctx.provider_id == "codex"
        && !matched_by_path
        && let Some(row_id) = reuse_id
    {
        let retained_tokens: i64 = tx.query_row(
            "SELECT COALESCE(SUM(input_tokens + output_tokens + cache_creation_tokens + cache_read_tokens), 0)
             FROM token_usage WHERE session_id = ?",
            [row_id],
            |r| r.get(0),
        )?;
        let parsed_tokens: u64 = if entry.model_usage.is_empty() {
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

    let Some(row_id) = reuse_id else {
        return Ok(ReuseDecision::InsertNew);
    };
    if !matched_by_path {
        if let Some(old_path) = matched_dedup_old_path {
            ctx.seen.insert(old_path);
        } else if let Some(k) = discovered
            .source_key
            .as_ref()
            .and_then(|key| ctx.known.by_source.get(key))
        {
            ctx.seen.insert(k.file_path.clone());
        }
    }
    ctx.reused_source_rows.insert(row_id);
    delete_session_derived(tx, row_id)?;
    Ok(ReuseDecision::Reuse(row_id))
}

fn apply_parsed_task(
    tx: &rusqlite::Transaction<'_>,
    task: &ParseTask<'_>,
    mut entry: ProviderRecord,
    precompressed_msgs: Vec<ParsedMsg>,
    ctx: &mut SyncWriteCtx<'_>,
) -> Result<bool> {
    if let Some(id) = task.backfill_id {
        let updated = backfill_cache_writes(tx, id, ctx.provider_id, &entry)?;
        tx.prepare_cached("UPDATE sessions SET cache_write_backfill_fp = ?1 WHERE id = ?2")?
            .execute(params![task.backfill_fp, id])?;
        return Ok(updated);
    }

    let reuse_id = match resolve_reuse_target(tx, task, &entry, ctx)? {
        ReuseDecision::SkipForeignHost => return Ok(false),
        ReuseDecision::InsertNew => None,
        ReuseDecision::Reuse(id) => Some(id),
    };

    let discovered = task.discovered;
    let embedded_project_is_stale = ctx.is_local
        && ctx.provider_id == "claude"
        && !entry.project_display.is_empty()
        && !Path::new(&entry.project_display).exists()
        && Path::new(&discovered.project_display).exists();
    let raw_project = if entry.project_display.is_empty() || embedded_project_is_stale {
        discovered.project_display.clone()
    } else {
        entry.project_display.clone()
    };
    // Only use PR repository as a project hint for harnesses with structured
    // or command-verified PR links (never free-text assistant prose).
    let pr_repo_hint = matches!(ctx.provider_id, "claude" | "codex" | "pi" | "omp")
        .then(|| {
            entry
                .pr_links
                .iter()
                .find(|(_, _, repo, _)| !repo.is_empty())
                .map(|(_, _, repo, _)| repo.as_str())
        })
        .flatten();
    let resolved_proj = ctx
        .resolver
        .resolve(&raw_project, entry.repo_remote.as_deref().or(pr_repo_hint));
    let project_display = if resolved_proj.project_root.is_empty() {
        raw_project
    } else {
        resolved_proj.project_root
    };

    if entry.session_id.is_none() {
        entry.session_id = discovered
            .path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned());
    }
    let source_key = entry
        .source_key
        .as_deref()
        .or(discovered.source_key.as_deref());
    let parent_session_id = entry
        .parent_session_id
        .as_deref()
        .or(discovered.parent_session_id.as_deref());
    let archived_at = discovered.archived.then_some(ctx.now_secs);
    let first_ts = entry.first_timestamp.map(|d| d.timestamp_millis());
    let last_ts = entry.last_timestamp.map(|d| d.timestamp_millis());
    let session_model = session_model_label(entry.model.as_deref(), &entry.model_usage);
    let logical_key = compute_logical_session_key(
        ctx.provider_id,
        parent_session_id,
        entry.session_id.as_deref(),
        &task.path_str,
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
            task.size,
            task.mtime,
            entry.session_id,
            parent_session_id,
            first_ts,
            last_ts,
            entry.duration_ms as i64,
            entry.message_count as i64,
            session_model,
            ctx.now_secs,
            ctx.provider_id,
            archived_at,
            ctx.now_secs,
            entry.extras,
            source_key,
            &task.path_str,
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
            &task.path_str,
            task.size,
            task.mtime,
            entry.session_id,
            parent_session_id,
            first_ts,
            last_ts,
            entry.duration_ms as i64,
            entry.message_count as i64,
            session_model,
            ctx.now_secs,
            ctx.provider_id,
            archived_at,
            ctx.now_secs,
            entry.extras,
            source_key,
            resolved_proj.raw_cwd,
            resolved_proj.worktree_name,
            resolved_proj.repo_remote,
            ctx.host,
            logical_key,
        ])?;
        tx.last_insert_rowid()
    };

    write_session_derived(tx, row_id, &entry, precompressed_msgs)?;
    Ok(true)
}
