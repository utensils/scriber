use anyhow::Result;
use rusqlite::params_from_iter;
use rusqlite::types::Value as SqlValue;

use super::IndexStore;
use super::helpers::{
    MSG_TYPE_ASSISTANT, MSG_TYPE_USER, build_snippet, decode_msg_type, decompress_message,
    fts_escape, opt_like,
};
use super::types::{IndexedSession, SearchHit};
use crate::filter::ResolvedFilter;

impl IndexStore {
    /// Stream sessions lazily in bounded keyset-paginated batches (`O(batch_size)`
    /// memory) instead of materializing every matching session into a `Vec`.
    pub fn query_sessions_iter<'a>(
        &'a self,
        project_filter: Option<&str>,
        file_filter: Option<&str>,
        filter: &ResolvedFilter,
        limit: Option<usize>,
    ) -> SessionIter<'a> {
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        SessionIter {
            store: self,
            project_filter: project_filter.map(ToOwned::to_owned),
            file_filter: file_filter.map(ToOwned::to_owned),
            pred,
            pred_params,
            batch_size: 256,
            cursor: None,
            remaining: limit,
            buffer: std::collections::VecDeque::new(),
            done: false,
        }
    }

    /// Stream full-text search hits lazily in bounded pages (`O(batch_size)`
    /// memory). Ideal for library callers scanning large result sets.
    pub fn search_fts_iter<'a>(
        &'a self,
        query: &str,
        project_filter: Option<&str>,
        filter: &ResolvedFilter,
        role_filter: Option<&str>,
        context: usize,
        limit: Option<usize>,
    ) -> SearchIter<'a> {
        let fts_query = fts_escape(query);
        let (pred, pred_params) = filter.sql_predicates_for_local_host("s", &self.local_host);
        SearchIter {
            store: self,
            raw_query: query.to_string(),
            fts_query,
            project_filter: project_filter.map(ToOwned::to_owned),
            role_filter: role_filter.map(ToOwned::to_owned),
            pred,
            pred_params,
            context,
            batch_size: 100,
            offset: 0,
            remaining: limit,
            buffer: std::collections::VecDeque::new(),
            done: false,
        }
    }
}

/// Keyset-paginated lazy iterator over [`IndexedSession`] rows.
pub struct SessionIter<'a> {
    store: &'a IndexStore,
    project_filter: Option<String>,
    file_filter: Option<String>,
    pred: String,
    pred_params: Vec<SqlValue>,
    batch_size: usize,
    /// Keyset cursor: `(first_timestamp, id)` of the last yielded row.
    cursor: Option<(Option<i64>, i64)>,
    remaining: Option<usize>,
    buffer: std::collections::VecDeque<IndexedSession>,
    done: bool,
}

impl SessionIter<'_> {
    fn fetch_next_batch(&mut self) -> Result<()> {
        let take = match self.remaining {
            Some(0) => {
                self.done = true;
                return Ok(());
            }
            Some(rem) => rem.min(self.batch_size),
            None => self.batch_size,
        };
        let project = opt_like(self.project_filter.as_deref());
        let file = opt_like(self.file_filter.as_deref());
        // Direct `ORDER BY s.first_timestamp DESC, s.id DESC` preserves SQLite
        // index usage on `idx_sessions_timestamp` (NULLs sort last in DESC).
        let cursor_clause = match self.cursor {
            None => "",
            Some((Some(_), _)) => {
                " AND (s.first_timestamp < ? OR (s.first_timestamp = ? AND s.id < ?) OR s.first_timestamp IS NULL)"
            }
            Some((None, _)) => " AND (s.first_timestamp IS NULL AND s.id < ?)",
        };
        let sql = format!(
            r#"SELECT s.id, s.host, s.provider, s.project_name, s.session_id, s.file_path,
                      s.first_timestamp, s.last_timestamp, s.message_count, s.duration_ms,
                      s.model, s.extras, s.present_on_disk, s.archived_at
               FROM sessions s
               WHERE (? IS NULL OR s.project_name LIKE ? OR s.file_path LIKE ?)
                 AND (? IS NULL OR EXISTS (
                       SELECT 1 FROM file_modifications fm
                       WHERE fm.session_rowid = s.id AND fm.file_path LIKE ?
                 )){}{cursor_clause}
               ORDER BY s.first_timestamp DESC, s.id DESC
               LIMIT ?"#,
            self.pred
        );
        let mut binds: Vec<SqlValue> = vec![
            project.clone(),
            project.clone(),
            project,
            file.clone(),
            file,
        ];
        binds.extend(self.pred_params.clone());
        match self.cursor {
            Some((Some(ts), id)) => {
                binds.push(SqlValue::Integer(ts));
                binds.push(SqlValue::Integer(ts));
                binds.push(SqlValue::Integer(id));
            }
            Some((None, id)) => {
                binds.push(SqlValue::Integer(id));
            }
            None => {}
        }
        binds.push(SqlValue::Integer(take as i64));

        let mut stmt = self.store.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(binds), |row| {
            let raw_host: String = row.get(1)?;
            Ok(IndexedSession {
                rowid: row.get(0)?,
                host: self.store.resolve_display_host(raw_host),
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
        })?;
        let mut count = 0usize;
        for row in rows {
            let item = row?;
            self.cursor = Some((item.first_timestamp_ms, item.rowid));
            self.buffer.push_back(item);
            count += 1;
        }
        if count < take {
            self.done = true;
        }
        Ok(())
    }
}

impl Iterator for SessionIter<'_> {
    type Item = Result<IndexedSession>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.buffer.is_empty()
            && !self.done
            && let Err(err) = self.fetch_next_batch()
        {
            self.done = true;
            return Some(Err(err));
        }
        let item = self.buffer.pop_front()?;
        if let Some(rem) = &mut self.remaining {
            *rem = rem.saturating_sub(1);
            if *rem == 0 {
                self.done = true;
            }
        }
        Some(Ok(item))
    }
}

/// Paginated lazy iterator over full-text [`SearchHit`] rows.
pub struct SearchIter<'a> {
    store: &'a IndexStore,
    raw_query: String,
    fts_query: String,
    project_filter: Option<String>,
    role_filter: Option<String>,
    pred: String,
    pred_params: Vec<SqlValue>,
    context: usize,
    batch_size: usize,
    offset: usize,
    remaining: Option<usize>,
    buffer: std::collections::VecDeque<SearchHit>,
    done: bool,
}

impl SearchIter<'_> {
    fn fetch_next_batch(&mut self) -> Result<()> {
        if self.fts_query.is_empty() {
            self.done = true;
            return Ok(());
        }
        let take = match self.remaining {
            Some(0) => {
                self.done = true;
                return Ok(());
            }
            Some(rem) => rem.min(self.batch_size),
            None => self.batch_size,
        };
        let fp = opt_like(self.project_filter.as_deref());
        let role_code: SqlValue = match self
            .role_filter
            .as_deref()
            .map(|r| r.trim().to_ascii_lowercase())
        {
            Some(ref r) if r == "user" => SqlValue::Integer(MSG_TYPE_USER),
            Some(ref r) if r == "assistant" => SqlValue::Integer(MSG_TYPE_ASSISTANT),
            Some(_) => SqlValue::Integer(-1),
            None => SqlValue::Null,
        };
        let sql = format!(
            r#"SELECT s.id, m.id, s.host, s.provider, s.project_name, s.session_id, m.timestamp,
                      m.message_type, m.content_zstd, bm25(messages_fts)
               FROM messages_fts
               JOIN messages m ON m.id = messages_fts.rowid
               JOIN sessions s ON s.id = m.session_id
               WHERE messages_fts MATCH ?
                 AND (? IS NULL OR s.project_name LIKE ? OR s.file_path LIKE ? OR COALESCE(s.raw_cwd, '') LIKE ?)
                 AND (? IS NULL OR m.message_type = ?){}
               ORDER BY bm25(messages_fts), m.id ASC
               LIMIT ? OFFSET ?"#,
            self.pred
        );
        let mut binds: Vec<SqlValue> = vec![
            SqlValue::Text(self.fts_query.clone()),
            fp.clone(),
            fp.clone(),
            fp.clone(),
            fp,
            role_code.clone(),
            role_code,
        ];
        binds.extend(self.pred_params.clone());
        binds.push(SqlValue::Integer(take as i64));
        binds.push(SqlValue::Integer(self.offset as i64));

        let mut stmt = self.store.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(binds), |row| {
            let raw_host: String = row.get(2)?;
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                self.store.resolve_display_host(raw_host),
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<i64>>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, Vec<u8>>(8)?,
                row.get::<_, f64>(9)?,
            ))
        })?;
        let mut count = 0usize;
        for row in rows {
            let (
                session_rowid,
                msg_id,
                host,
                provider,
                project_name,
                session_id,
                ts,
                role_code,
                blob,
                rank,
            ) = row?;
            let content = decompress_message(&blob);
            let snippet = build_snippet(&content, &self.raw_query, 20, false);
            let (context_before, context_after) = if self.context > 0 {
                (
                    self.store
                        .search_context(session_rowid, msg_id, self.context, true)?,
                    self.store
                        .search_context(session_rowid, msg_id, self.context, false)?,
                )
            } else {
                (Vec::new(), Vec::new())
            };
            self.buffer.push_back(SearchHit {
                session_rowid,
                message_rowid: msg_id,
                host,
                provider,
                project_name,
                session_id,
                message_timestamp_ms: ts,
                message_type: decode_msg_type(role_code).to_string(),
                snippet,
                rank,
                context_before,
                context_after,
            });
            count += 1;
        }
        self.offset += count;
        if count < take {
            self.done = true;
        }
        Ok(())
    }
}

impl Iterator for SearchIter<'_> {
    type Item = Result<SearchHit>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.buffer.is_empty()
            && !self.done
            && let Err(err) = self.fetch_next_batch()
        {
            self.done = true;
            return Some(Err(err));
        }
        let item = self.buffer.pop_front()?;
        if let Some(rem) = &mut self.remaining {
            *rem = rem.saturating_sub(1);
            if *rem == 0 {
                self.done = true;
            }
        }
        Some(Ok(item))
    }
}
