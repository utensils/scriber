use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

use crate::ui;
use scriber::index::{IndexStore, SessionDetail};
use scriber::store::{
    SessionStore, decode_project_name, display_project_name, find_matching_sessions,
};

use super::render::short_session_id;

pub(super) fn resolve_one_session(
    store: &SessionStore,
    selector: &str,
    project_filter: Option<&str>,
) -> Result<(String, PathBuf)> {
    let all_files = store.all_session_files(project_filter)?;
    let matches = find_matching_sessions(&all_files, selector);
    match matches.as_slice() {
        [] => bail!(
            "no sessions found matching {:?}\n\nTry 'scriber sessions' or 'scriber search <query>' to find a session.",
            selector
        ),
        [single] => Ok((single.0.clone(), single.1.clone())),
        many => {
            let mut preview = Vec::new();
            for (project_raw, path) in many.iter().take(8) {
                let sid = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "?".to_string());
                preview.push(format!(
                    "{}  {}",
                    short_session_id(Some(&sid)),
                    ui::display_project(&display_project_name(&decode_project_name(project_raw))),
                ));
            }
            bail!(
                "selector {:?} matched {} sessions; refine it:\n{}",
                selector,
                many.len(),
                preview.join("\n")
            )
        }
    }
}

pub(super) fn resolve_indexed_session(
    idx: &IndexStore,
    selector: &str,
    project_filter: Option<&str>,
    provider_filter: Option<&str>,
    host_filter: Option<&str>,
) -> Result<Option<(i64, SessionDetail)>> {
    let mut matches = idx.query_session_matches(selector, project_filter)?;
    if let Some(prov) = provider_filter {
        matches.retain(|row| row.provider == prov);
    }
    if let Some(host_raw) = host_filter {
        let norm = scriber::normalize_host_name(host_raw)?;
        let local = idx.local_host();
        matches.retain(|row| row.host == norm || (norm == "local" && row.host == local));
    }
    // When a parent session has Claude subagent transcripts sharing its UUID,
    // selecting the shared UUID should open the parent session directly (which
    // already lists its subagents) instead of failing as ambiguous.
    if matches.len() > 1 {
        let first_sid = matches[0].session_id.as_deref();
        if first_sid.is_some() && matches.iter().all(|m| m.session_id.as_deref() == first_sid) {
            let parents: Vec<_> = matches
                .iter()
                .filter(|m| !is_subagent_file(&m.file_path))
                .cloned()
                .collect();
            if parents.len() == 1 {
                matches = parents;
            }
        }
    }

    let selected = match matches.as_slice() {
        [] => return Ok(None),
        [single] => single,
        many => {
            let shown = many.len().min(8);
            let mut preview = Vec::new();
            let mut has_subagents = false;
            for row in many.iter().take(shown) {
                let date = row
                    .first_timestamp_ms
                    .map(ui::fmt_date_local)
                    .unwrap_or_else(|| "-".to_string());
                let stem = Path::new(&row.file_path)
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let is_sub = is_subagent_file(&row.file_path);
                if is_sub {
                    has_subagents = true;
                }
                let display_id = if is_sub && !stem.is_empty() {
                    stem
                } else {
                    idx.unique_short_session_id(row.session_id.as_deref())
                };
                let proj = ui::truncate_project(&ui::display_project(&row.project_name), 24);
                preview.push(format!(
                    "  {display_id:<18}  {:<10}  {:<11}  {proj:<24}  {date}",
                    ui::truncate_end(&row.host, 10),
                    ui::truncate_end(&row.provider, 11),
                ));
            }
            let suffix = if many.len() > shown {
                format!(
                    "\n  ... and {} more",
                    ui::fmt_count((many.len() - shown) as u64)
                )
            } else {
                String::new()
            };
            let hint = if has_subagents {
                "pass an agent-… ID, a longer ID prefix, --host, or --provider"
            } else {
                "pass a longer ID prefix, --host, or --provider"
            };
            bail!(
                "selector {:?} matched {} sessions (showing {shown}); {hint}:\n{}{suffix}",
                selector,
                ui::fmt_count(many.len() as u64),
                preview.join("\n")
            )
        }
    };
    Ok(idx
        .query_session_detail(&selected.file_path)?
        .map(|detail| (selected.rowid, detail)))
}

pub(super) fn is_subagent_file(file_path: &str) -> bool {
    if file_path.contains("/subagents/") || file_path.contains("\\subagents\\") {
        return true;
    }
    Path::new(file_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|stem| stem.starts_with("agent-"))
}
