use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::Result;
use rusqlite::{Connection, params};

use super::IndexStore;
use super::dedup::reconcile_all_session_copies;
use super::helpers::{compute_logical_session_key, delete_session_derived, now_unix_secs};
use super::merge_copy::{
    CopySessionCtx, SrcSession, copy_legacy_fts_messages, copy_session_derived,
    inspect_merge_source, load_source_sessions, reprice_merged_sessions, table_exists,
};
use super::sync_write::reconcile_opencode_costs_for_sessions;
use super::types::MergeReport;
use crate::project::ProjectResolver;

#[derive(Clone, Copy)]
struct ExistingSession {
    id: i64,
    message_count: i64,
    timestamp: i64,
    tokens: i64,
}

struct DestinationState {
    existing: HashMap<(String, String), ExistingSession>,
    used_paths: HashSet<String>,
    known_roots: Vec<(String, Option<String>)>,
}

struct MergeState {
    existing: HashMap<(String, String), ExistingSession>,
    used_paths: HashSet<String>,
    resolver: ProjectResolver,
}

struct MergeEnv<'a> {
    local_host: &'a str,
    default_src_local_host: &'a str,
    src_tag: &'a str,
    now: i64,
}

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
        let host = crate::normalize_remote_host_label(host)?;
        self.merge_from_host_with_options(source_db, Some(&host), Some(&host))
    }

    pub(super) fn merge_from_host_with_options(
        &mut self,
        source_db: &Path,
        host_override: Option<&str>,
        replace_host: Option<&str>,
    ) -> Result<MergeReport> {
        let _lock = self.acquire_write_lock()?;
        let normalized_override = self.normalize_host_override(host_override)?;
        let src = self.open_merge_source(source_db)?;
        let meta = inspect_merge_source(
            &src,
            source_db,
            &self.local_host,
            normalized_override.as_deref(),
        )?;
        let (src_sessions, src_token_totals) = load_source_sessions(&src, &meta)?;
        let dst_state = self.load_destination_state(replace_host)?;

        let project_overrides = crate::config::source_config()
            .map(|c| c.projects)
            .unwrap_or_default();
        let mut resolver = ProjectResolver::new_remote(&project_overrides);
        for (root, remote) in &dst_state.known_roots {
            resolver.register_known_root(root, remote.as_deref());
        }

        let local_host = self.local_host.clone();
        let env = MergeEnv {
            local_host: &local_host,
            default_src_local_host: &meta.default_src_local_host,
            src_tag: &meta.src_tag,
            now: now_unix_secs() as i64,
        };
        let mut state = MergeState {
            existing: dst_state.existing,
            used_paths: dst_state.used_paths,
            resolver,
        };
        let mut report = MergeReport::default();
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(rh) = replace_host {
            delete_host_in_tx(&tx, rh)?;
        }

        let copy_ctx = CopySessionCtx {
            src: &src,
            tx: &tx,
            src_tu_sql: &meta.src_tu_sql,
            flags: &meta.flags,
        };
        let mut merged_dst_rowids: Vec<i64> = Vec::new();
        let mut legacy_src_to_dst: HashMap<i64, i64> = HashMap::new();

        for s in &src_sessions {
            let src_tokens = *src_token_totals.get(&s.id).unwrap_or(&0);
            let Some((dst_rowid, is_update)) =
                upsert_merged_session(&tx, s, src_tokens, &env, &mut state)?
            else {
                report.skipped += 1;
                continue;
            };
            copy_session_derived(
                &copy_ctx,
                s.id,
                dst_rowid,
                &s.provider,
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

        if meta.flags.src_has_legacy_fts && !legacy_src_to_dst.is_empty() {
            copy_legacy_fts_messages(&src, &tx, &legacy_src_to_dst, &mut report)?;
        }
        if report.inserted > 0 || report.updated > 0 {
            reconcile_all_session_copies(&tx)?;
            let _ = reconcile_opencode_costs_for_sessions(&tx, &merged_dst_rowids)?;
            reprice_merged_sessions(&tx, &merged_dst_rowids)?;
        }
        tx.commit()?;
        Ok(report)
    }

    fn normalize_host_override(&self, host_override: Option<&str>) -> Result<Option<String>> {
        match host_override {
            Some(h) if !h.trim().is_empty() => {
                if h.eq_ignore_ascii_case("local") || h.eq_ignore_ascii_case(&self.local_host) {
                    Ok(Some(String::new()))
                } else {
                    Ok(Some(crate::normalize_remote_host_label(h)?))
                }
            }
            _ => Ok(None),
        }
    }

    fn open_merge_source(&self, source_db: &Path) -> Result<Connection> {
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
        if !table_exists(&src, "sessions") {
            anyhow::bail!(
                "source database {} does not contain a scriber/claudex sessions table",
                source_db.display()
            );
        }
        Ok(src)
    }

    fn load_destination_state(&self, replace_host: Option<&str>) -> Result<DestinationState> {
        // Load ALL file_paths (including superseded rows) except rows about to
        // be replaced in `replace_host`, so UNIQUE(file_path) collision detection
        // never misses a superseded destination copy.
        let used_paths: HashSet<String> = match replace_host {
            Some(rh) => {
                let mut st = self
                    .conn
                    .prepare("SELECT file_path FROM sessions WHERE host != ?")?;
                st.query_map(params![rh], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<HashSet<_>>>()?
            }
            None => {
                let mut st = self.conn.prepare("SELECT file_path FROM sessions")?;
                st.query_map([], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<HashSet<_>>>()?
            }
        };

        let mut existing: HashMap<(String, String), ExistingSession> = HashMap::new();
        {
            struct DstRow {
                id: i64,
                prov: String,
                sid: Option<String>,
                parent_sid: Option<String>,
                source_key: Option<String>,
                fpath: String,
                msgs: i64,
                ts: i64,
                toks: i64,
                row_host: String,
            }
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
                Ok(DstRow {
                    id: r.get(0)?,
                    prov: r.get(1)?,
                    sid: r.get(2)?,
                    parent_sid: r.get(3)?,
                    source_key: r.get(4)?,
                    fpath: r.get(5)?,
                    msgs: r.get(6)?,
                    ts: r.get(7)?,
                    toks: r.get(8)?,
                    row_host: r.get(9)?,
                })
            })?;
            for row in rows {
                let row = row?;
                if replace_host.is_some_and(|rh| row.row_host == rh) {
                    continue;
                }
                let key = merge_dedup_key(
                    &row.prov,
                    row.sid.as_deref(),
                    row.parent_sid.as_deref(),
                    row.source_key.as_deref(),
                    &row.fpath,
                    &row.row_host,
                );
                let cand = ExistingSession {
                    id: row.id,
                    message_count: row.msgs,
                    timestamp: row.ts,
                    tokens: row.toks,
                };
                existing
                    .entry(key)
                    .and_modify(|e| {
                        if (cand.tokens, cand.message_count, cand.timestamp)
                            > (e.tokens, e.message_count, e.timestamp)
                        {
                            *e = cand;
                        }
                    })
                    .or_insert(cand);
            }
        }

        let known_roots: Vec<(String, Option<String>)> = {
            let mut st = self
                .conn
                .prepare(super::project_overrides::SEED_CANONICAL_ROOTS_SQL)?;
            let mapped = st.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })?;
            mapped.collect::<rusqlite::Result<Vec<_>>>()?
        };

        Ok(DestinationState {
            existing,
            used_paths,
            known_roots,
        })
    }
}

/// C1 transactional replacement for `--remote <H> --remote-mode index --rebuild`:
/// delete inside the same IMMEDIATE transaction so any merge error rolls back.
fn delete_host_in_tx(tx: &rusqlite::Transaction<'_>, replace_host: &str) -> Result<()> {
    let del_ids: Vec<i64> = {
        let mut st = tx.prepare("SELECT id FROM sessions WHERE host = ?")?;
        st.query_map(params![replace_host], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for id in del_ids {
        delete_session_derived(tx, id)?;
        tx.execute("DELETE FROM sessions WHERE id = ?", params![id])?;
    }
    tx.execute(
        "UPDATE sessions SET superseded_by = NULL
         WHERE superseded_by IS NOT NULL
           AND superseded_by NOT IN (SELECT id FROM sessions)",
        [],
    )?;
    Ok(())
}

fn upsert_merged_session(
    tx: &rusqlite::Transaction<'_>,
    s: &SrcSession,
    src_tokens: i64,
    env: &MergeEnv<'_>,
    state: &mut MergeState,
) -> Result<Option<(i64, bool)>> {
    // Resolve target host for this source row (M4): preserve non-empty
    // source remote host labels; apply `default_src_local_host` only to
    // rows that were local (`host = ''`) on the source.
    let inserted_host = if s.host.is_empty() {
        env.default_src_local_host.to_string()
    } else if s.host == env.local_host {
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
    let src_ts = s.last_timestamp.or(s.first_timestamp).unwrap_or(0);

    if let Some(&dst) = state.existing.get(&dedup_key) {
        // Lexicographic richness ordering prevents a partial/truncated
        // copy with minor clock skew from wiping a complete session.
        let richer =
            (src_tokens, s.message_count, src_ts) > (dst.tokens, dst.message_count, dst.timestamp);
        if !richer {
            return Ok(None);
        }
        delete_session_derived(tx, dst.id)?;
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
                dst.id,
            ],
        )?;
        state.existing.insert(
            dedup_key,
            ExistingSession {
                id: dst.id,
                message_count: s.message_count,
                timestamp: src_ts,
                tokens: src_tokens,
            },
        );
        return Ok(Some((dst.id, true)));
    }

    let new_id = insert_new_merged_session(tx, s, &inserted_host, env, state)?;
    state.existing.insert(
        dedup_key,
        ExistingSession {
            id: new_id,
            message_count: s.message_count,
            timestamp: src_ts,
            tokens: src_tokens,
        },
    );
    Ok(Some((new_id, false)))
}

fn insert_new_merged_session(
    tx: &rusqlite::Transaction<'_>,
    s: &SrcSession,
    inserted_host: &str,
    env: &MergeEnv<'_>,
    state: &mut MergeState,
) -> Result<i64> {
    let mut fpath = s.file_path.clone();
    let mut collision = false;
    if state.used_paths.contains(&fpath) {
        collision = true;
        fpath = format!("merged::{}::{}::{}", env.src_tag, s.id, s.file_path);
        let mut suffix = 1usize;
        while state.used_paths.contains(&fpath) {
            fpath = format!(
                "merged::{}::{}::{suffix}::{}",
                env.src_tag, s.id, s.file_path
            );
            suffix += 1;
        }
    }
    state.used_paths.insert(fpath.clone());

    // M2: For remote rows (`!inserted_host.is_empty()`), preserve the
    // source's `present_on_disk` / `archived_at` instead of probing
    // the remote path on the local disk (which falsely marked every
    // index-mode remote session as archived/retained).
    let (on_disk, archived_at) = if !inserted_host.is_empty() {
        let live = s.present_on_disk;
        let arch = if live {
            s.archived_at
        } else {
            Some(s.archived_at.unwrap_or(env.now))
        };
        (live, arch)
    } else {
        let live = !collision && Path::new(&fpath).exists();
        let arch = if live {
            None
        } else {
            Some(s.archived_at.unwrap_or(env.now))
        };
        (live, arch)
    };

    let src_base = s.base_project_name.as_deref().unwrap_or(&s.project_name);
    let raw = s.raw_cwd.as_deref().unwrap_or(src_base);
    let clean_raw = crate::project::clean_path_str(raw);
    let clean_base = crate::project::clean_path_str(src_base);
    let restored_src_wt = super::project_overrides::restore_worktree_name(
        &s.worktree_name,
        s.base_project_name.is_some(),
        &clean_raw,
        &clean_base,
    );
    let (project_name, base_project_name, worktree_name, repo_remote) =
        if s.repo_remote.is_some() || restored_src_wt.is_some() {
            match state.resolver.apply_override(raw, src_base) {
                Some(target) => (
                    target,
                    Some(src_base.to_string()),
                    s.worktree_name.clone(),
                    s.repo_remote.clone(),
                ),
                None => (
                    src_base.to_string(),
                    None,
                    restored_src_wt,
                    s.repo_remote.clone(),
                ),
            }
        } else {
            let norm = state.resolver.resolve(raw, s.repo_remote.as_deref());
            (
                norm.project_root,
                norm.pre_override_root,
                norm.worktree_name,
                norm.repo_remote,
            )
        };

    let logical_key = compute_logical_session_key(
        &s.provider,
        s.parent_session_id.as_deref(),
        s.session_id.as_deref(),
        &fpath,
    );
    tx.execute(
        "INSERT INTO sessions (
            project_name, base_project_name, file_path, file_size, file_mtime,
            session_id, parent_session_id, first_timestamp, last_timestamp,
            duration_ms, message_count, model, indexed_at,
            provider, present_on_disk, archived_at, last_seen,
            extras, superseded_by, source_key, raw_cwd, worktree_name, repo_remote, host,
            logical_session_key
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, ?, ?, ?, ?, ?, ?)",
        params![
            project_name,
            base_project_name,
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
            s.last_seen.unwrap_or(env.now),
            s.extras,
            s.source_key,
            s.raw_cwd.as_deref().unwrap_or(&s.project_name),
            worktree_name,
            repo_remote,
            inserted_host,
            logical_key,
        ],
    )?;
    Ok(tx.last_insert_rowid())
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

    // Subagent transcripts:
    // - Claude subagents ALWAYS key under `<parent>::sub::<leaf>` so a
    //   subagent can never collide with or overwrite a retained top-level
    //   session even if its `sessionId` differs from its parent directory.
    // - Harnesses whose subagents carry their own globally unique non-generic
    //   `session_id != parent_session_id` (`omp`, `antigravity`, `opencode`,
    //   `kilo`) key by their own `session_id`.
    if provider != "codex"
        && let Some(parent_id) = parent
    {
        if matches!(provider, "omp" | "antigravity" | "opencode" | "kilo")
            && let Some(id) = sid
            && id != parent_id
        {
            let stem = Path::new(file_path).file_stem().and_then(|n| n.to_str());
            let is_generic_stem = stem == Some(id) && is_generic_filename_stem(id);
            if !is_generic_stem {
                return Some(id.to_string());
            }
        }
        let leaf = skey
            .filter(|k| is_path_independent_key(k) && *k != parent_id)
            .unwrap_or_else(|| {
                Path::new(file_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(file_path)
            });
        return Some(format!("{parent_id}::sub::{leaf}"));
    }

    // Legacy root-level Claude `agent-*.jsonl` beside its parent `<uuid>.jsonl`
    // carries the parent's `sessionId` with `parent_session_id = None`; scope
    // by filename so it never collides with the parent session row.
    if provider == "claude"
        && let Some(id) = sid
        && let Some(fname) = Path::new(file_path).file_name().and_then(|n| n.to_str())
        && fname.starts_with("agent-")
    {
        return Some(format!("{id}::sub::{fname}"));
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

pub(super) fn is_path_independent_key(key: &str) -> bool {
    !key.starts_with('/') && !key.contains('/') && !key.contains('\\') && !key.contains("://")
}

pub(super) fn paths_overlap(a: &Path, b: &Path) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}

pub(super) fn is_generic_filename_stem(stem: &str) -> bool {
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
