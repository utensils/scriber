use anyhow::Result;
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter};

use super::super::IndexStore;
use super::super::helpers::{
    MSG_TYPE_ASSISTANT, MSG_TYPE_USER, build_snippet, decode_msg_type, decompress_message,
    fts_escape, opt_like,
};
use super::super::types::{SearchContextMessage, SearchFtsOptions, SearchHit, StoredMessage};

impl IndexStore {
    pub fn search_fts(&self, opts: SearchFtsOptions<'_>) -> Result<Vec<SearchHit>> {
        self.search_fts_inner(opts, false)
    }

    /// Full-text search with optional case-sensitive post-filtering across ALL
    /// indexed providers (using the decompressed `messages` table directly).
    pub fn search_fts_case_sensitive(&self, opts: SearchFtsOptions<'_>) -> Result<Vec<SearchHit>> {
        self.search_fts_inner(opts, true)
    }

    fn search_fts_inner(
        &self,
        opts: SearchFtsOptions<'_>,
        case_sensitive: bool,
    ) -> Result<Vec<SearchHit>> {
        let fts_query = fts_escape(opts.query);
        if fts_query.is_empty() {
            return Ok(Vec::new());
        }
        let fp = opt_like(opts.project_filter);
        let role_code: SqlValue = match opts.role_filter.map(|r| r.trim().to_ascii_lowercase()) {
            Some(ref r) if r == "user" => SqlValue::Integer(MSG_TYPE_USER),
            Some(ref r) if r == "assistant" => SqlValue::Integer(MSG_TYPE_ASSISTANT),
            Some(_) => SqlValue::Integer(-1),
            None => SqlValue::Null,
        };
        let tool = opt_like(opts.tool_filter);
        let file = opt_like(opts.file_filter);
        let pr = opt_like(opts.pr_filter);
        let (pred, pred_params) = opts
            .filter
            .sql_predicates_for_local_host("s", &self.local_host);
        // For case-sensitive search, stream BM25-ranked candidates without a
        // small SQL LIMIT so common words (e.g. `Error` vs `error`) never miss
        // exact matches; the Rust loop breaks immediately once `opts.limit` hits
        // are collected.
        let limit_clause = if case_sensitive { "" } else { " LIMIT ?" };
        let sql = format!(
            r#"SELECT s.id, m.id, s.host, s.provider, s.project_name, s.session_id, m.timestamp,
                      m.message_type, m.content_zstd, bm25(messages_fts)
               FROM messages_fts
               JOIN messages m ON m.id = messages_fts.rowid
               JOIN sessions s ON s.id = m.session_id
               WHERE messages_fts MATCH ?
                 AND (? IS NULL OR s.project_name LIKE ? OR s.file_path LIKE ? OR COALESCE(s.raw_cwd, '') LIKE ?)
                 AND (? IS NULL OR m.message_type = ?)
                 AND (? IS NULL OR EXISTS (
                       SELECT 1 FROM tool_calls tc
                       WHERE tc.session_id = s.id AND tc.tool_name LIKE ?
                 ))
                 AND (? IS NULL OR EXISTS (
                       SELECT 1 FROM file_modifications fm
                       WHERE fm.session_rowid = s.id AND fm.file_path LIKE ?
                 ))
                 AND (? IS NULL OR EXISTS (
                       SELECT 1 FROM pr_links pl
                       WHERE pl.session_rowid = s.id
                         AND (pl.pr_url LIKE ? OR pl.pr_repository LIKE ? OR CAST(pl.pr_number AS TEXT) LIKE ?)
                 )){pred}
               ORDER BY bm25(messages_fts){limit_clause}"#
        );
        let mut binds: Vec<SqlValue> = vec![
            SqlValue::Text(fts_query),
            fp.clone(),
            fp.clone(),
            fp.clone(),
            fp,
            role_code.clone(),
            role_code,
            tool.clone(),
            tool,
            file.clone(),
            file,
            pr.clone(),
            pr.clone(),
            pr.clone(),
            pr,
        ];
        binds.extend(pred_params);
        if !case_sensitive {
            binds.push(SqlValue::Integer(opts.limit as i64));
        }
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(binds), |row| {
            let raw_host: String = row.get(2)?;
            let msg_type_code: i64 = row.get(7)?;
            let blob: Vec<u8> = row.get(8)?;
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                self.resolve_display_host(raw_host),
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<i64>>(6)?,
                decode_msg_type(msg_type_code).to_string(),
                blob,
                row.get::<_, f64>(9)?,
            ))
        })?;
        let mut hits = Vec::new();
        for row in rows {
            let (
                session_rowid,
                message_rowid,
                host,
                provider,
                project_name,
                session_id,
                message_timestamp_ms,
                message_type,
                blob,
                rank,
            ) = row?;
            let content = decompress_message(&blob);
            if case_sensitive && !content.contains(opts.query) {
                continue;
            }
            let snippet = build_snippet(&content, opts.query, 20, case_sensitive);
            hits.push(SearchHit {
                session_rowid,
                message_rowid,
                host,
                provider,
                project_name,
                session_id,
                message_timestamp_ms,
                message_type,
                snippet,
                rank,
                context_before: Vec::new(),
                context_after: Vec::new(),
            });
            if hits.len() >= opts.limit {
                break;
            }
        }
        if opts.context > 0 {
            for hit in &mut hits {
                hit.context_before =
                    self.search_context(hit.session_rowid, hit.message_rowid, opts.context, true)?;
                hit.context_after =
                    self.search_context(hit.session_rowid, hit.message_rowid, opts.context, false)?;
            }
        }
        Ok(hits)
    }

    pub(in super::super) fn search_context(
        &self,
        session_rowid: i64,
        message_rowid: i64,
        limit: usize,
        before: bool,
    ) -> Result<Vec<SearchContextMessage>> {
        let sql = if before {
            "SELECT message_type, content_zstd, timestamp
             FROM messages
             WHERE session_id = ? AND id < ?
             ORDER BY id DESC
             LIMIT ?"
        } else {
            "SELECT message_type, content_zstd, timestamp
             FROM messages
             WHERE session_id = ? AND id > ?
             ORDER BY id ASC
             LIMIT ?"
        };
        let mut stmt = self.conn.prepare_cached(sql)?;
        let rows = stmt.query_map(params![session_rowid, message_rowid, limit as i64], |row| {
            let code: i64 = row.get(0)?;
            let blob: Vec<u8> = row.get(1)?;
            Ok(SearchContextMessage {
                message_type: decode_msg_type(code).to_string(),
                content: decompress_message(&blob),
                timestamp_ms: row.get(2)?,
            })
        })?;
        let mut out = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        if before {
            out.reverse();
        }
        Ok(out)
    }

    /// Retrieve all stored messages for a session (enables exporting retained
    /// off-disk sessions whose original transcript file is gone).
    pub fn query_session_messages(&self, session_rowid: i64) -> Result<Vec<StoredMessage>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT message_type, content_zstd, timestamp
             FROM messages
             WHERE session_id = ?
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![session_rowid], |row| {
            let code: i64 = row.get(0)?;
            let blob: Vec<u8> = row.get(1)?;
            Ok(StoredMessage {
                message_type: decode_msg_type(code).to_string(),
                content: decompress_message(&blob),
                timestamp_ms: row.get(2)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }
}
