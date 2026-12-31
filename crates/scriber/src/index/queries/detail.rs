use anyhow::Result;
use rusqlite::params;

use super::super::IndexStore;
use super::super::helpers::{COVERAGE_SQL, id_filter, read_coverage, split_joined_values};
use super::super::types::{
    AttachmentRow, PermissionChangeRow, PrLinkRow, SessionDetail, SessionModelUsageRow, SessionRow,
    StopReasonRow, ToolRow, TurnStatsRow,
};
use crate::stats::percentile_sorted;
use crate::types::CacheWriteCoverage;

impl IndexStore {
    pub fn query_session_detail(&self, file_path: &str) -> Result<Option<SessionDetail>> {
        let session_row: Option<SessionRow> = self
            .conn
            .query_row(
                r#"SELECT id, host, provider, project_name, file_path, session_id, parent_session_id,
                          first_timestamp, last_timestamp, duration_ms, message_count, model,
                          extras, present_on_disk, archived_at
                   FROM sessions
                   WHERE file_path = ?"#,
                params![file_path],
                |row| {
                    let raw_host: String = row.get(1)?;
                    Ok((
                        row.get(0)?,
                        self.resolve_display_host(raw_host),
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                        row.get(9)?,
                        row.get(10)?,
                        row.get(11)?,
                        row.get(12)?,
                        row.get(13)?,
                        row.get(14)?,
                    ))
                },
            )
            .ok();

        let Some((
            session_rowid,
            host,
            provider,
            project,
            file_path,
            session_id,
            parent_session_id,
            _first_timestamp_ms,
            _last_timestamp_ms,
            _duration_ms,
            _message_count,
            model,
            extras,
            present_on_disk,
            archived_at,
        )) = session_row
        else {
            return Ok(None);
        };

        let (row_ids, subagent_files) = self.collect_detail_row_ids(
            session_rowid,
            parent_session_id.as_deref(),
            session_id.as_deref(),
        )?;
        let token_filter = id_filter(&row_ids, "session_id");
        let row_filter = id_filter(&row_ids, "session_rowid");

        let (first_timestamp_ms, last_timestamp_ms, duration_ms, message_count) =
            self.query_detail_session_span(&row_ids)?;
        let (
            input_tokens,
            output_tokens,
            cache_creation_tokens,
            cache_read_tokens,
            cost_usd,
            cache_write_coverage,
        ) = self.query_detail_token_totals(&token_filter)?;
        let thinking_block_count: i64 = self
            .conn
            .query_row(
                &format!(
                    "SELECT COALESCE(SUM(thinking_blocks), 0) FROM thinking_usage WHERE {row_filter}"
                ),
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);

        let tools = self.query_detail_tools(&token_filter)?;
        let pr_links =
            self.query_detail_pr_links(&row_filter, &host, &project, session_id.as_deref())?;
        let files_modified = self.query_detail_files_modified(&row_filter)?;
        let turn_stats = self.query_detail_turn_stats(&row_filter, &project)?;
        let stop_reasons = self.query_detail_stop_reasons(&row_filter)?;
        let attachments = self.query_detail_attachments(&row_filter)?;
        let permission_changes = self.query_detail_permission_changes(&row_filter)?;
        let model_usage = self.query_detail_model_usage(&token_filter)?;

        Ok(Some(SessionDetail {
            host,
            provider,
            project,
            file_path,
            session_id,
            first_timestamp_ms,
            last_timestamp_ms,
            duration_ms,
            message_count,
            model,
            input_tokens,
            output_tokens,
            cache_creation_tokens,
            cache_write_coverage,
            cache_read_tokens,
            cost_usd,
            thinking_block_count,
            files_modified,
            tools,
            pr_links,
            turn_stats,
            stop_reasons,
            attachments,
            permission_changes,
            model_usage,
            subagent_files,
            extras,
            present_on_disk: present_on_disk != 0,
            archived_at,
        }))
    }

    fn collect_detail_row_ids(
        &self,
        session_rowid: i64,
        parent_session_id: Option<&str>,
        session_id: Option<&str>,
    ) -> Result<(Vec<i64>, Vec<String>)> {
        let mut row_ids = vec![session_rowid];
        let mut subagent_files = Vec::new();
        if parent_session_id.is_none()
            && let Some(parent) = session_id
        {
            let mut stmt = self.conn.prepare(
                "SELECT id, file_path FROM sessions WHERE parent_session_id = ? AND superseded_by IS NULL ORDER BY first_timestamp, file_path",
            )?;
            let child_rows = stmt
                .query_map(params![parent], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for (id, path) in child_rows {
                row_ids.push(id);
                subagent_files.push(path);
            }
        }
        Ok((row_ids, subagent_files))
    }

    fn query_detail_session_span(
        &self,
        row_ids: &[i64],
    ) -> Result<(Option<i64>, Option<i64>, i64, i64)> {
        self.conn
            .query_row(
                &format!(
                    r#"SELECT MIN(first_timestamp), MAX(last_timestamp),
                              COALESCE(SUM(duration_ms), 0), COALESCE(SUM(message_count), 0)
                       FROM sessions
                       WHERE {}"#,
                    id_filter(row_ids, "id")
                ),
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .map_err(Into::into)
    }

    fn query_detail_token_totals(
        &self,
        token_filter: &str,
    ) -> Result<(i64, i64, i64, i64, f64, CacheWriteCoverage)> {
        self.conn
            .query_row(
                &format!(
                    r#"SELECT COALESCE(SUM(input_tokens), 0),
                              COALESCE(SUM(output_tokens), 0),
                              COALESCE(SUM(cache_creation_tokens), 0),
                              COALESCE(SUM(cache_read_tokens), 0),
                              COALESCE(SUM(cost_usd), 0),
                              {COVERAGE_SQL}
                       FROM token_usage t
                       WHERE {token_filter}"#,
                ),
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        read_coverage(row, 5)?,
                    ))
                },
            )
            .map_err(Into::into)
    }

    fn query_detail_tools(&self, token_filter: &str) -> Result<Vec<ToolRow>> {
        let mut stmt = self.conn.prepare(&format!(
            r#"SELECT tool_name, SUM(count) AS total
               FROM tool_calls
               WHERE {token_filter}
               GROUP BY tool_name
               ORDER BY total DESC, tool_name ASC"#
        ))?;
        stmt.query_map([], |row| {
            Ok(ToolRow {
                tool_name: row.get(0)?,
                count: row.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
    }

    fn query_detail_pr_links(
        &self,
        row_filter: &str,
        host: &str,
        project: &str,
        session_id: Option<&str>,
    ) -> Result<Vec<PrLinkRow>> {
        let mut stmt = self.conn.prepare(&format!(
            r#"SELECT ?, ?, pr_number, pr_url, pr_repository, COALESCE(timestamp, '')
               FROM pr_links
               WHERE {row_filter}
               ORDER BY timestamp DESC, pr_url ASC"#
        ))?;
        stmt.query_map(params![project, session_id], |row| {
            Ok(PrLinkRow {
                // Session-detail PRs are not rendered with a host/provider column.
                host: host.to_string(),
                provider: String::new(),
                project: row.get(0)?,
                session_id: row.get(1)?,
                pr_number: row.get(2)?,
                pr_url: row.get(3)?,
                pr_repository: row.get(4)?,
                timestamp: row.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
    }

    fn query_detail_files_modified(&self, row_filter: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(&format!(
            r#"SELECT DISTINCT file_path
               FROM file_modifications
               WHERE {row_filter}
               ORDER BY file_path ASC"#
        ))?;
        stmt.query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    fn query_detail_turn_stats(
        &self,
        row_filter: &str,
        project: &str,
    ) -> Result<Option<TurnStatsRow>> {
        let mut stmt = self.conn.prepare(&format!(
            r#"SELECT duration_ms
               FROM turn_durations
               WHERE {row_filter}
               ORDER BY duration_ms ASC"#
        ))?;
        let durations = stmt
            .query_map([], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if durations.is_empty() {
            return Ok(None);
        }
        let turn_count = durations.len() as i64;
        let avg_duration_ms = durations.iter().sum::<i64>() as f64 / turn_count as f64;
        Ok(Some(TurnStatsRow {
            project: project.to_string(),
            turn_count,
            avg_duration_ms,
            p50_duration_ms: percentile_sorted(&durations, 50),
            p95_duration_ms: percentile_sorted(&durations, 95),
            max_duration_ms: *durations.last().unwrap_or(&0),
        }))
    }

    fn query_detail_stop_reasons(&self, row_filter: &str) -> Result<Vec<StopReasonRow>> {
        let mut stmt = self.conn.prepare(&format!(
            r#"SELECT stop_reason, SUM(count) AS total
               FROM stop_reasons
               WHERE {row_filter}
               GROUP BY stop_reason
               ORDER BY total DESC, stop_reason ASC"#
        ))?;
        stmt.query_map([], |row| {
            Ok(StopReasonRow {
                stop_reason: row.get(0)?,
                count: row.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
    }

    fn query_detail_attachments(&self, row_filter: &str) -> Result<Vec<AttachmentRow>> {
        let mut stmt = self.conn.prepare(&format!(
            r#"SELECT filename, mime_type
               FROM attachments
               WHERE {row_filter}
               ORDER BY filename ASC, mime_type ASC"#
        ))?;
        stmt.query_map([], |row| {
            Ok(AttachmentRow {
                filename: row.get(0)?,
                mime_type: row.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
    }

    fn query_detail_permission_changes(
        &self,
        row_filter: &str,
    ) -> Result<Vec<PermissionChangeRow>> {
        let mut stmt = self.conn.prepare(&format!(
            r#"SELECT mode, COALESCE(timestamp, '')
               FROM permission_changes
               WHERE {row_filter}
               ORDER BY timestamp ASC, mode ASC"#
        ))?;
        stmt.query_map([], |row| {
            Ok(PermissionChangeRow {
                mode: row.get(0)?,
                timestamp: row.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
    }

    fn query_detail_model_usage(&self, token_filter: &str) -> Result<Vec<SessionModelUsageRow>> {
        let mut stmt = self.conn.prepare(&format!(
            r#"SELECT model,
                      SUM(assistant_message_count),
                      SUM(input_tokens),
                      SUM(output_tokens),
                      SUM(cache_creation_tokens),
                      SUM(cache_read_tokens),
                      SUM(cost_usd),
                      GROUP_CONCAT(DISTINCT inference_geo),
                      GROUP_CONCAT(DISTINCT service_tier),
                      AVG(speed),
                      SUM(iterations),
                      {COVERAGE_SQL}
               FROM token_usage t
               WHERE {token_filter}
               GROUP BY model
               ORDER BY SUM(cost_usd) DESC, model ASC"#
        ))?;
        stmt.query_map([], |row| {
            Ok(SessionModelUsageRow {
                model: row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                assistant_message_count: row.get(1)?,
                input_tokens: row.get(2)?,
                output_tokens: row.get(3)?,
                cache_creation_tokens: row.get(4)?,
                cache_write_coverage: read_coverage(row, 11)?,
                cache_read_tokens: row.get(5)?,
                cost_usd: row.get(6)?,
                inference_geos: split_joined_values(row.get::<_, Option<String>>(7)?.as_deref()),
                service_tiers: split_joined_values(row.get::<_, Option<String>>(8)?.as_deref()),
                avg_speed: row.get(9)?,
                iterations: row.get(10)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
    }
}
