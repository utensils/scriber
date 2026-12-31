use std::path::Path;

use anyhow::Result;
use rusqlite::params_from_iter;
use rusqlite::types::Value as SqlValue;

use super::super::IndexStore;
use super::super::helpers::{looks_like_session_id_prefix, opt_like};
use super::super::types::IndexedSession;
use crate::filter::ResolvedFilter;

impl IndexStore {
    pub(super) fn sql_sessions(pred: &str, has_project: bool, has_file: bool) -> String {
        let proj_clause = if has_project {
            " AND (s.project_name LIKE ? OR s.file_path LIKE ?)"
        } else {
            ""
        };
        let file_clause = if has_file {
            " AND EXISTS (SELECT 1 FROM file_modifications fm WHERE fm.session_rowid = s.id AND fm.file_path LIKE ?)"
        } else {
            ""
        };
        format!(
            r#"SELECT s.id, s.host, s.provider, s.project_name, s.session_id, s.file_path,
                      s.first_timestamp, s.last_timestamp, s.message_count, s.duration_ms,
                      s.model, s.extras, s.present_on_disk, s.archived_at,
                      s.total_cost_usd
               FROM sessions s
               WHERE s.superseded_by IS NULL{proj_clause}{file_clause}{pred}
               ORDER BY s.first_timestamp DESC, s.id ASC
               LIMIT ?"#
        )
    }

    pub fn query_sessions(
        &self,
        project_filter: Option<&str>,
        file_filter: Option<&str>,
        filter: &ResolvedFilter,
        limit: usize,
    ) -> Result<Vec<IndexedSession>> {
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        let sql = Self::sql_sessions(&pred, project_filter.is_some(), file_filter.is_some());
        let mut binds: Vec<SqlValue> = Vec::new();
        if let Some(p) = project_filter {
            let pat = SqlValue::Text(format!("%{p}%"));
            binds.push(pat.clone());
            binds.push(pat);
        }
        if let Some(f) = file_filter {
            binds.push(SqlValue::Text(format!("%{f}%")));
        }
        binds.extend(pred_params);
        binds.push(SqlValue::Integer(limit as i64));
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(binds), |row| {
            let raw_host: String = row.get(1)?;
            Ok(IndexedSession {
                rowid: row.get(0)?,
                host: self.resolve_display_host(raw_host),
                provider: row.get(2)?,
                project_name: row.get(3)?,
                session_id: row.get(4)?,
                file_path: row.get(5)?,
                first_timestamp_ms: row.get(6)?,
                last_timestamp_ms: row.get(7)?,
                message_count: row.get(8)?,
                duration_ms: row.get(9)?,
                model: row.get(10)?,
                extras: row.get(11)?,
                present_on_disk: row.get::<_, i64>(12)? != 0,
                archived_at: row.get(13)?,
                cost_usd: row.get(14)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn query_sessions_count(
        &self,
        project_filter: Option<&str>,
        file_filter: Option<&str>,
        filter: &ResolvedFilter,
    ) -> Result<i64> {
        let project = opt_like(project_filter);
        let file = opt_like(file_filter);
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        let sql = format!(
            r#"SELECT COUNT(*)
               FROM sessions s
               WHERE (? IS NULL OR s.project_name LIKE ? OR s.file_path LIKE ?)
                 AND (? IS NULL OR EXISTS (
                       SELECT 1
                       FROM file_modifications fm
                       WHERE fm.session_rowid = s.id
                         AND fm.file_path LIKE ?
                 )){pred}"#
        );
        let mut binds: Vec<SqlValue> = vec![
            project.clone(),
            project.clone(),
            project,
            file.clone(),
            file,
        ];
        binds.extend(pred_params);
        let count: i64 = self
            .conn
            .query_row(&sql, params_from_iter(binds), |r| r.get(0))?;
        Ok(count)
    }

    /// Whether the entire index contains sessions from more than one host.
    pub fn has_multiple_hosts(&self) -> bool {
        self.conn
            .query_row("SELECT COUNT(DISTINCT host) FROM sessions", [], |r| {
                r.get::<_, i64>(0)
            })
            .map(|c| c > 1)
            .unwrap_or(false)
    }

    /// Whether the entire index contains sessions from more than one provider.
    pub fn has_multiple_providers(&self) -> bool {
        self.conn
            .query_row("SELECT COUNT(DISTINCT provider) FROM sessions", [], |r| {
                r.get::<_, i64>(0)
            })
            .map(|c| c > 1)
            .unwrap_or(false)
    }

    pub(super) const SQL_UNIQUE_SHORT_ID_PREV: &'static str = "SELECT session_id FROM sessions \
         WHERE superseded_by IS NULL AND session_id IS NOT NULL AND session_id < ?1 \
         ORDER BY session_id DESC LIMIT 1";

    /// Return the shortest unique prefix (`>= 8` chars) of `session_id` among
    /// all active sessions, using two O(log N) B-tree neighbor seeks on
    /// `idx_sessions_active_sid`. Guarantees that time-ordered UUIDv7 IDs
    /// (e.g. Codex) are always long enough to copy straight into `scriber show`.
    pub fn unique_short_session_id(&self, session_id: Option<&str>) -> String {
        let Some(sid) = session_id.filter(|s| !s.is_empty()) else {
            return "-".to_string();
        };
        let prev: Option<String> = self
            .conn
            .query_row(Self::SQL_UNIQUE_SHORT_ID_PREV, [sid], |r| r.get(0))
            .ok();
        let next: Option<String> = self
            .conn
            .query_row(
                "SELECT session_id FROM sessions \
                 WHERE superseded_by IS NULL AND session_id IS NOT NULL AND session_id > ?1 \
                 ORDER BY session_id ASC LIMIT 1",
                [sid],
                |r| r.get(0),
            )
            .ok();

        let mut lcp = 0usize;
        for neighbor in prev.iter().chain(next.iter()) {
            let shared = sid
                .chars()
                .zip(neighbor.chars())
                .take_while(|(a, b)| a.eq_ignore_ascii_case(b))
                .count();
            lcp = lcp.max(shared);
        }
        let sid_len = sid.chars().count();
        let need = if lcp < sid_len {
            (lcp + 1).max(8)
        } else {
            sid_len
        };
        sid.chars().take(need).collect()
    }

    pub fn query_session_matches(
        &self,
        selector: &str,
        project_filter: Option<&str>,
    ) -> Result<Vec<IndexedSession>> {
        let selector_lower = selector.to_lowercase();
        let project_lower = project_filter.map(str::to_lowercase);
        let proj_pat = opt_like(project_filter);
        let id_prefix_pat = format!("{selector}%");
        let path_stem_pat = format!("%{selector}%");

        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<IndexedSession> {
            let raw_host: String = row.get(1)?;
            Ok(IndexedSession {
                rowid: row.get(0)?,
                host: self.resolve_display_host(raw_host),
                provider: row.get(2)?,
                project_name: row.get(3)?,
                session_id: row.get(4)?,
                file_path: row.get(5)?,
                first_timestamp_ms: row.get(6)?,
                last_timestamp_ms: row.get(7)?,
                message_count: row.get(8)?,
                duration_ms: row.get(9)?,
                model: row.get(10)?,
                extras: row.get(11)?,
                present_on_disk: row.get::<_, i64>(12)? != 0,
                archived_at: row.get(13)?,
                cost_usd: 0.0,
            })
        };

        // Pass 1: push session_id prefix and file_path stem filtering into SQL
        // instead of loading all 46k+ sessions into Rust memory.
        let mut id_stmt = self.conn.prepare(
            r#"SELECT id, host, provider, project_name, session_id, file_path, first_timestamp,
                      last_timestamp, message_count, duration_ms, model, extras,
                      present_on_disk, archived_at
               FROM sessions
               WHERE superseded_by IS NULL
                 AND (?1 IS NULL OR project_name LIKE ?1)
                 AND (session_id LIKE ?2 OR file_path LIKE ?3)
               ORDER BY first_timestamp DESC, file_path ASC"#,
        )?;
        let candidates = id_stmt
            .query_map(
                params_from_iter([
                    proj_pat.clone(),
                    SqlValue::Text(id_prefix_pat),
                    SqlValue::Text(path_stem_pat),
                ]),
                map_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let id_matches: Vec<_> = candidates
            .into_iter()
            .filter(|row| {
                project_lower
                    .as_deref()
                    .is_none_or(|p| row.project_name.to_lowercase().contains(p))
            })
            .filter(|row| {
                row.session_id
                    .as_deref()
                    .is_some_and(|id| id.to_lowercase().starts_with(&selector_lower))
                    || Path::new(&row.file_path)
                        .file_stem()
                        .map(|stem| {
                            stem.to_string_lossy()
                                .to_lowercase()
                                .starts_with(&selector_lower)
                        })
                        .unwrap_or(false)
            })
            .collect();

        if !id_matches.is_empty() || looks_like_session_id_prefix(&selector_lower) {
            return Ok(id_matches);
        }

        // Pass 2: fallback to project-name substring match in SQL.
        let sel_pat = format!("%{selector}%");
        let mut proj_stmt = self.conn.prepare(
            r#"SELECT id, host, provider, project_name, session_id, file_path, first_timestamp,
                      last_timestamp, message_count, duration_ms, model, extras,
                      present_on_disk, archived_at
               FROM sessions
               WHERE superseded_by IS NULL
                 AND (?1 IS NULL OR project_name LIKE ?1)
                 AND project_name LIKE ?2
               ORDER BY first_timestamp DESC, file_path ASC"#,
        )?;
        let proj_rows = proj_stmt
            .query_map(
                params_from_iter([proj_pat, SqlValue::Text(sel_pat)]),
                map_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(proj_rows
            .into_iter()
            .filter(|row| {
                project_lower
                    .as_deref()
                    .is_none_or(|p| row.project_name.to_lowercase().contains(p))
                    && row.project_name.to_lowercase().contains(&selector_lower)
            })
            .collect())
    }
}
