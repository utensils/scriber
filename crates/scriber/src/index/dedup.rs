//! Non-destructive cross-host and multi-source session deduplication.
//!
//! When the same physical session is indexed from multiple locations — such as
//! a historical manual import (`~/.scriber/sources/...`), a copied worktree, a
//! Pi branch snapshot, or a live SSH remote mirror (`~/.scriber/remotes/<host>/`)
//! — every copy and its derived history stay retained in SQLite, while only the
//! single authoritative copy remains active (`superseded_by IS NULL`,
//! `is_usage_primary = 1`). All verified duplicate copies point
//! `superseded_by = canonical_id` so spend, tokens, and session counts are
//! never double-counted.
//!
//! Safety invariants:
//! - Legacy `~/.claudex/` twins never beat live/native `.scriber/` copies and
//!   never resurrect while their active superseding target still exists.
//! - More complete copies (`message_count DESC`) beat truncated partial
//!   snapshots, and for equal message counts live (`present_on_disk = 1`)
//!   copies beat stale off-disk copies.
//! - Before superseding a non-legacy copy, start times must match (within 2s),
//!   the candidate's token total must not exceed the canonical copy's, and its
//!   decompressed message hashes and tool-call counts must be subsets of the
//!   canonical copy's — preventing diverged branches with distinct messages,
//!   higher token totals, or extra tool calls from being hidden.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::Path;

use anyhow::Result;
use rusqlite::params;

use super::helpers::{decompress_message, reconcile_codex_copies, refresh_usage_primary};
use super::merge::{is_generic_filename_stem, is_path_independent_key};

/// One-time open-time reconciliation revision for non-Codex cross-source
/// duplicate sessions.
pub(super) const SESSION_DEDUP_REVISION: i64 = 1;

/// Maximum start-time difference (ms) for two copies of the same transcript.
const MAX_START_SKEW_MS: i64 = 2_000;
/// Maximum end-time overrun (ms) a superseded copy may have past the canonical
/// copy before we treat it as having diverged with unique messages.
const MAX_END_OVERRUN_MS: i64 = 5_000;

struct DedupCandidate {
    id: i64,
    provider: String,
    session_id: Option<String>,
    parent_session_id: Option<String>,
    source_key: Option<String>,
    file_path: String,
    present_on_disk: i64,
    message_count: i64,
    total_tokens: i64,
    first_ts: Option<i64>,
    last_ts: Option<i64>,
    sort_ts: i64,
    superseded_by: Option<i64>,
}

/// Returns `true` when `id` has enough structure/entropy to uniquely identify a
/// session across directories and machines (rejects generic filename stems,
/// path-like strings, short names, purely numeric IDs, and human-typed
/// kebab/snake names like `fix-bug-2` or `task_fix_login_bug`).
pub(super) fn is_globally_unique_session_id(id: &str) -> bool {
    let trimmed = id.trim();
    if trimmed.len() < 8 || !is_path_independent_key(trimmed) {
        return false;
    }
    if trimmed
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b == b':')
    {
        return false;
    }
    if is_generic_filename_stem(trimmed) {
        return false;
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }

    // Standard UUID (32 hex chars or 36 hyphenated hex chars 8-4-4-4-12).
    let is_uuid = (trimmed.len() == 36
        && trimmed.as_bytes()[8] == b'-'
        && trimmed.as_bytes()[13] == b'-'
        && trimmed.as_bytes()[18] == b'-'
        && trimmed.as_bytes()[23] == b'-'
        && trimmed
            .bytes()
            .enumerate()
            .all(|(i, b)| matches!(i, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit()))
        || (trimmed.len() == 32 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()));
    if is_uuid {
        return true;
    }

    // Structured provider prefixes (e.g. OpenCode/Kilo `ses_07c55942cffe...`):
    // require >= 16 chars, purely alphanumeric + `_`, and at least one digit
    // in the suffix (rejects human snake_case names like `task_fix_login_bug`).
    for prefix in ["ses_", "sess_", "task_", "conv_", "thread_"] {
        if let Some(rest) = trimmed.strip_prefix(prefix)
            && trimmed.len() >= 16
            && rest.bytes().any(|b| b.is_ascii_digit())
            && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return true;
        }
    }

    // High-entropy base62 alphanumeric tokens (e.g. Goose `051oeBK5` / `zyRrmQ61`):
    // strictly alphanumeric (rejects `fix-bug-2` / `my_task_1`) and mixes
    // uppercase + lowercase + digits.
    let pure_alnum = trimmed.bytes().all(|b| b.is_ascii_alphanumeric());
    let has_digit = trimmed.bytes().any(|b| b.is_ascii_digit());
    let has_lower = trimmed.bytes().any(|b| b.is_ascii_lowercase());
    let has_upper = trimmed.bytes().any(|b| b.is_ascii_uppercase());
    pure_alnum && has_digit && has_lower && has_upper
}

/// Compute a stable cross-host/cross-directory deduplication key for a
/// non-Codex session row, or `None` if the row lacks a globally unique identity.
pub(super) fn stable_dedup_key(
    provider: &str,
    session_id: Option<&str>,
    parent_session_id: Option<&str>,
    source_key: Option<&str>,
    file_path: &str,
) -> Option<String> {
    if matches!(provider, "codex" | "aider") {
        return None;
    }
    let sid = session_id.map(str::trim).filter(|s| !s.is_empty());
    let parent = parent_session_id.map(str::trim).filter(|s| !s.is_empty());
    let skey = source_key.map(str::trim).filter(|s| !s.is_empty());
    let file_name = Path::new(file_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(file_path);

    // OpenClaw `.jsonl.reset.*` archives are rotated pre-reset snapshots with
    // distinct history from the active transcript; never collapse them into the
    // live file.
    if provider == "openclaw" && file_name.contains(".reset.") {
        return None;
    }

    if let Some(p) = parent {
        if matches!(provider, "omp" | "antigravity" | "opencode" | "kilo")
            && let Some(id) = sid
            && id != p
            && is_globally_unique_session_id(id)
        {
            return Some(id.to_string());
        }
        if is_globally_unique_session_id(p) {
            let leaf = skey
                .filter(|k| is_path_independent_key(k) && *k != p)
                .unwrap_or(file_name);
            if !leaf.is_empty() {
                return Some(format!("{p}::sub::{leaf}"));
            }
        }
        return None;
    }

    // Legacy root-level Claude `agent-*.jsonl` beside its parent `<uuid>.jsonl`:
    // carries the parent's `sessionId` with `parent_session_id = NULL`.
    if provider == "claude"
        && file_name.starts_with("agent-")
        && let Some(id) = sid.filter(|id| is_globally_unique_session_id(id))
    {
        return Some(format!("{id}::sub::{file_name}"));
    }

    sid.filter(|id| is_globally_unique_session_id(id))
        .map(ToOwned::to_owned)
}

fn is_legacy_claudex_path(file_path: &str) -> bool {
    file_path.contains("/.claudex/") || file_path.contains("\\.claudex\\")
}

fn is_exact_claudex_path_twin(legacy_path: &str, canonical_path: &str) -> bool {
    if let Some((prefix, rest)) = legacy_path.split_once("/.claudex/") {
        return canonical_path == format!("{prefix}/.scriber/{rest}");
    }
    if let Some((prefix, rest)) = legacy_path.split_once("\\.claudex\\") {
        return canonical_path == format!("{prefix}\\.scriber\\{rest}");
    }
    false
}

/// Follow `superseded_by` hops to find the final active root target for a
/// legacy `.claudex/` row whose direct target may itself have been superseded
/// by a third copy (prevents M2 chain resurrection and `superseded_by` chains).
fn resolve_active_target(tx: &rusqlite::Transaction<'_>, start_id: i64) -> Result<Option<i64>> {
    let mut cur = start_id;
    let mut seen = HashSet::new();
    let mut stmt = tx.prepare_cached("SELECT superseded_by FROM sessions WHERE id = ?1")?;
    while seen.insert(cur) {
        let next: Option<Option<i64>> = stmt
            .query_row(params![cur], |r| r.get::<_, Option<i64>>(0))
            .ok();
        match next {
            None => return Ok(None),
            Some(None) => return Ok(Some(cur)),
            Some(Some(parent)) => cur = parent,
        }
    }
    Ok(None)
}

/// Prefer canonical live/remote-mirrored transcripts over manual imports under
/// `/.scriber/sources/` and legacy `/.claudex/` paths when completeness and
/// live status are tied.
fn source_path_tier(file_path: &str) -> u8 {
    if is_legacy_claudex_path(file_path) {
        0
    } else if file_path.contains("/.scriber/sources/")
        || file_path.contains("\\.scriber\\sources\\")
    {
        1
    } else {
        2
    }
}

fn hash_msg(msg_type: i64, content: &str) -> (i64, u64) {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    content.trim().hash(&mut h);
    (msg_type, h.finish())
}

fn load_message_fingerprints(
    tx: &rusqlite::Transaction<'_>,
    cache: &mut HashMap<i64, HashSet<(i64, u64)>>,
    session_id: i64,
) -> Result<()> {
    if cache.contains_key(&session_id) {
        return Ok(());
    }
    let mut stmt =
        tx.prepare_cached("SELECT message_type, content_zstd FROM messages WHERE session_id = ?1")?;
    let rows = stmt.query_map(params![session_id], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
    })?;
    let mut set = HashSet::new();
    for row in rows {
        let (mtype, blob) = row?;
        let text = decompress_message(&blob);
        set.insert(hash_msg(mtype, &text));
    }
    cache.insert(session_id, set);
    Ok(())
}

fn load_tool_counts(
    tx: &rusqlite::Transaction<'_>,
    cache: &mut HashMap<i64, HashMap<String, i64>>,
    session_id: i64,
) -> Result<()> {
    if cache.contains_key(&session_id) {
        return Ok(());
    }
    let mut stmt =
        tx.prepare_cached("SELECT tool_name, count FROM tool_calls WHERE session_id = ?1")?;
    let rows = stmt.query_map(params![session_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
    })?;
    let mut map = HashMap::new();
    for row in rows {
        let (name, cnt) = row?;
        *map.entry(name).or_insert(0) += cnt;
    }
    cache.insert(session_id, map);
    Ok(())
}

fn is_true_copy_of(
    tx: &rusqlite::Transaction<'_>,
    msg_cache: &mut HashMap<i64, HashSet<(i64, u64)>>,
    tool_cache: &mut HashMap<i64, HashMap<String, i64>>,
    dup: &DedupCandidate,
    canonical: &DedupCandidate,
) -> Result<bool> {
    // Only bypass content checks for exact `/.claudex/` → `/.scriber/` path
    // twins (the same physical path migrated across state dirs). All other
    // legacy rows go through the full start-time + token + message + tool checks.
    if is_exact_claudex_path_twin(&dup.file_path, &canonical.file_path) {
        return Ok(true);
    }
    // Never let a lower-token copy hide a higher-token non-twin copy (protects
    // tool-only turns that are not stored in `messages`, M3).
    if dup.total_tokens > canonical.total_tokens {
        return Ok(false);
    }
    // Start times must match (within 2s tolerance). If both start timestamps
    // are missing, require identical file basenames so unrelated timestamp-less
    // stubs never collapse.
    let start_matches = match (dup.first_ts, canonical.first_ts) {
        (Some(a), Some(b)) => (a - b).abs() <= MAX_START_SKEW_MS,
        (None, None) => {
            Path::new(&dup.file_path).file_name() == Path::new(&canonical.file_path).file_name()
        }
        _ => false,
    };
    if !start_matches {
        return Ok(false);
    }
    // Fast-path reject when `dup` has strictly newer activity past `canonical`.
    if let (Some(dup_end), Some(canon_end)) = (dup.last_ts, canonical.last_ts)
        && dup_end > canon_end + MAX_END_OVERRUN_MS
    {
        return Ok(false);
    }
    // Verify message-level subset membership so diverged branches (e.g. a copy
    // resumed independently on two hosts where one branch stops earlier) are
    // NEVER hidden.
    load_message_fingerprints(tx, msg_cache, dup.id)?;
    let dup_empty = msg_cache.get(&dup.id).is_none_or(HashSet::is_empty);
    if !dup_empty {
        load_message_fingerprints(tx, msg_cache, canonical.id)?;
        let msg_subset = match (msg_cache.get(&dup.id), msg_cache.get(&canonical.id)) {
            (Some(d), Some(c)) => d.is_subset(c),
            _ => false,
        };
        if !msg_subset {
            return Ok(false);
        }
    }
    // Also verify tool-call counts are a subset to catch tool-only diverged
    // turns (which are not written to `messages`) with extra tool invocations.
    load_tool_counts(tx, tool_cache, dup.id)?;
    if tool_cache.get(&dup.id).is_some_and(|m| !m.is_empty()) {
        load_tool_counts(tx, tool_cache, canonical.id)?;
        if let Some(dup_tools) = tool_cache.get(&dup.id) {
            let canon_tools = tool_cache.get(&canonical.id);
            for (tool, &dup_cnt) in dup_tools {
                let canon_cnt = canon_tools.and_then(|m| m.get(tool)).copied().unwrap_or(0);
                if dup_cnt > canon_cnt {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

/// Reconcile Codex rollouts AND cross-source/cross-host duplicates for all
/// other providers in one transaction, refreshing materialized
/// `is_usage_primary`.
pub(super) fn reconcile_all_session_copies(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    reconcile_codex_copies(tx)?;
    let _ = reconcile_duplicate_sessions(tx, None)?;
    Ok(())
}

/// Non-destructively reconcile duplicate non-Codex sessions sharing the same
/// `(provider, stable_dedup_key)` and verified message-subset equivalence.
pub(super) fn reconcile_duplicate_sessions(
    tx: &rusqlite::Transaction<'_>,
    provider_filter: Option<&str>,
) -> Result<usize> {
    if provider_filter.is_some_and(|p| matches!(p, "codex" | "aider")) {
        return Ok(0);
    }

    let candidates = load_dedup_candidates(tx, provider_filter)?;
    if candidates.is_empty() {
        return Ok(0);
    }

    let mut groups: HashMap<(String, String), Vec<DedupCandidate>> = HashMap::new();
    for c in candidates {
        let Some(key) = stable_dedup_key(
            &c.provider,
            c.session_id.as_deref(),
            c.parent_session_id.as_deref(),
            c.source_key.as_deref(),
            &c.file_path,
        ) else {
            continue;
        };
        groups.entry((c.provider.clone(), key)).or_default().push(c);
    }

    let mut updates: Vec<(Option<i64>, i64)> = Vec::new();
    let mut msg_cache: HashMap<i64, HashSet<(i64, u64)>> = HashMap::new();
    let mut tool_cache: HashMap<i64, HashMap<String, i64>> = HashMap::new();
    for mut rows in groups.into_values() {
        if rows.len() == 1 {
            let only = &rows[0];
            if let Some(cur_sup) = only.superseded_by {
                if is_legacy_claudex_path(&only.file_path) {
                    if let Some(root_target) = resolve_active_target(tx, cur_sup)? {
                        if root_target != cur_sup {
                            updates.push((Some(root_target), only.id));
                        }
                    } else {
                        updates.push((None, only.id));
                    }
                } else {
                    updates.push((None, only.id));
                }
            }
            continue;
        }
        rows.sort_by(|a, b| {
            let a_not_legacy = u8::from(!is_legacy_claudex_path(&a.file_path));
            let b_not_legacy = u8::from(!is_legacy_claudex_path(&b.file_path));
            b_not_legacy
                .cmp(&a_not_legacy)
                .then_with(|| b.message_count.cmp(&a.message_count))
                .then_with(|| b.present_on_disk.cmp(&a.present_on_disk))
                .then_with(|| b.total_tokens.cmp(&a.total_tokens))
                .then_with(|| b.sort_ts.cmp(&a.sort_ts))
                .then_with(|| source_path_tier(&b.file_path).cmp(&source_path_tier(&a.file_path)))
                .then_with(|| a.id.cmp(&b.id))
        });

        let mut active_indices: Vec<usize> = Vec::new();
        for i in 0..rows.len() {
            let mut sup_target = None;
            for &canon_idx in &active_indices {
                if is_true_copy_of(
                    tx,
                    &mut msg_cache,
                    &mut tool_cache,
                    &rows[i],
                    &rows[canon_idx],
                )? {
                    sup_target = Some(rows[canon_idx].id);
                    break;
                }
            }
            if let Some(target_id) = sup_target {
                if rows[i].superseded_by != Some(target_id) {
                    updates.push((Some(target_id), rows[i].id));
                }
            } else if is_legacy_claudex_path(&rows[i].file_path)
                && let Some(cur_sup) = rows[i].superseded_by
                && let Some(root_target) = resolve_active_target(tx, cur_sup)?
            {
                if root_target != cur_sup {
                    updates.push((Some(root_target), rows[i].id));
                }
            } else {
                active_indices.push(i);
                if rows[i].superseded_by.is_some() {
                    updates.push((None, rows[i].id));
                }
            }
        }
    }

    if updates.is_empty() {
        return Ok(0);
    }
    let mut upd = tx.prepare_cached("UPDATE sessions SET superseded_by = ?1 WHERE id = ?2")?;
    for (target, id) in &updates {
        upd.execute(params![target, id])?;
    }
    // Flatten any transient `legacy -> A -> C` chains within the same pass so
    // `superseded_by` always points directly to an active row (m1).
    for _ in 0..8 {
        let flattened = tx.execute(
            "UPDATE sessions
             SET superseded_by = (
                 SELECT t.superseded_by FROM sessions t WHERE t.id = sessions.superseded_by
             )
             WHERE superseded_by IS NOT NULL
               AND superseded_by IN (SELECT id FROM sessions WHERE superseded_by IS NOT NULL)",
            [],
        )?;
        if flattened == 0 {
            break;
        }
    }
    refresh_usage_primary(tx)?;
    Ok(updates.len())
}

fn load_dedup_candidates(
    tx: &rusqlite::Transaction<'_>,
    provider_filter: Option<&str>,
) -> Result<Vec<DedupCandidate>> {
    let map_row = |r: &rusqlite::Row<'_>| {
        let first_ts: Option<i64> = r.get(9)?;
        let last_ts: Option<i64> = r.get(10)?;
        Ok(DedupCandidate {
            id: r.get(0)?,
            provider: r.get(1)?,
            session_id: r.get(2)?,
            parent_session_id: r.get(3)?,
            source_key: r.get(4)?,
            file_path: r.get(5)?,
            present_on_disk: r.get(6)?,
            message_count: r.get(7)?,
            total_tokens: r.get(8)?,
            first_ts,
            last_ts,
            sort_ts: last_ts.or(first_ts).unwrap_or(0),
            superseded_by: r.get(11)?,
        })
    };

    if let Some(provider) = provider_filter {
        let mut stmt = tx.prepare(
            "SELECT s.id, s.provider, s.session_id, s.parent_session_id, s.source_key, s.file_path,
                    s.present_on_disk, s.message_count,
                    (s.total_input_tokens + s.total_output_tokens
                     + s.total_cache_creation_tokens + s.total_cache_read_tokens),
                    s.first_timestamp, s.last_timestamp, s.superseded_by
             FROM sessions s
             WHERE s.provider = ?1
               AND (
                   s.session_id IN (
                       SELECT session_id FROM sessions
                       WHERE provider = ?1 AND session_id IS NOT NULL
                       GROUP BY session_id
                       HAVING COUNT(*) > 1
                   )
                   OR s.superseded_by IS NOT NULL
               )",
        )?;
        let rows = stmt
            .query_map(params![provider], map_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    } else {
        let mut stmt = tx.prepare(
            "SELECT s.id, s.provider, s.session_id, s.parent_session_id, s.source_key, s.file_path,
                    s.present_on_disk, s.message_count,
                    (s.total_input_tokens + s.total_output_tokens
                     + s.total_cache_creation_tokens + s.total_cache_read_tokens),
                    s.first_timestamp, s.last_timestamp, s.superseded_by
             FROM sessions s
             WHERE s.provider NOT IN ('codex', 'aider')
               AND (
                   (s.provider, s.session_id) IN (
                       SELECT provider, session_id FROM sessions
                       WHERE provider NOT IN ('codex', 'aider') AND session_id IS NOT NULL
                       GROUP BY provider, session_id
                       HAVING COUNT(*) > 1
                   )
                   OR s.superseded_by IS NOT NULL
               )",
        )?;
        let rows = stmt
            .query_map([], map_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}
