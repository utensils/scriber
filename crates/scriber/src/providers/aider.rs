//! Aider CLI provider.
//!
//! Aider writes plain Markdown chat transcripts (`.aider.chat.history.md`) into
//! each Git repository root rather than a single home dot-folder. By default,
//! `AiderProvider` checks `~/.aider.chat.history.md` (so we never crawl all of
//! `$HOME`); point it at your workspace root(s) via `SCRIBER_AIDER_DIR`,
//! `--session-dir aider=~/Projects`, or `config.json` `providers.aider.session_dirs`
//! to discover `.aider.chat.history.md` across repositories.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDateTime, Utc};

use super::telemetry::extract_pr_links_from_messages;
use super::{DiscoveredFile, MessageForFts, ProviderRecord, SessionProvider, expand_home};

const AIDER_HISTORY_FILE: &str = ".aider.chat.history.md";
const MAX_SCAN_DEPTH: usize = 5;

pub struct AiderProvider {
    root: PathBuf,
    scan_subdirs: bool,
}

impl AiderProvider {
    pub fn new() -> Result<Self> {
        if let Ok(v) = std::env::var("SCRIBER_AIDER_DIR")
            && !v.trim().is_empty()
        {
            return Ok(Self::at(expand_home(v.trim())?));
        }
        let home = dirs::home_dir().context("could not find home directory")?;
        Ok(Self {
            root: home.join(AIDER_HISTORY_FILE),
            scan_subdirs: false,
        })
    }

    /// Root at an explicit directory (recursively discovers `.aider.chat.history.md`
    /// up to 5 levels deep, skipping `.git`, `target`, `node_modules`) or directly
    /// at a `.aider.chat.history.md` file.
    pub fn at(root: PathBuf) -> Self {
        let scan_subdirs = root.is_dir();
        Self { root, scan_subdirs }
    }
}

impl SessionProvider for AiderProvider {
    fn id(&self) -> &'static str {
        "aider"
    }

    fn root_dir(&self) -> &Path {
        &self.root
    }

    fn enabled(&self) -> bool {
        if self.scan_subdirs {
            self.root.is_dir()
        } else {
            self.root.is_file()
        }
    }

    fn enumerate(&self) -> Result<Vec<DiscoveredFile>> {
        let mut files = Vec::new();
        if self.root.is_file() {
            files.push(make_discovered(self.root.clone()));
            return Ok(files);
        }
        if !self.root.is_dir() {
            return Ok(files);
        }
        let mut visited = BTreeSet::new();
        collect_aider_files(&self.root, 0, &mut visited, &mut files);
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(files)
    }

    fn parse(&self, file: &DiscoveredFile) -> Result<ProviderRecord> {
        let text = std::fs::read_to_string(&file.path)?;
        let mut record = ProviderRecord {
            session_id: Some(aider_session_id(&file.path)),
            project_display: file.project_display.clone(),
            ..Default::default()
        };
        record.source_key = record.session_id.clone();

        let mut current_ts: Option<DateTime<Utc>> = None;
        let mut assistant_buf = String::new();
        let mut seen_files = BTreeSet::new();

        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("# aider chat started at ") {
                flush_assistant(&mut record, &mut assistant_buf, current_ts);
                if let Some(dt) = parse_aider_ts(rest.trim()) {
                    current_ts = Some(dt);
                    record.first_timestamp = Some(record.first_timestamp.map_or(dt, |p| p.min(dt)));
                    record.last_timestamp = Some(record.last_timestamp.map_or(dt, |p| p.max(dt)));
                }
                continue;
            }
            if let Some(prompt) = line.strip_prefix("#### ") {
                flush_assistant(&mut record, &mut assistant_buf, current_ts);
                let trimmed = prompt.trim();
                if !trimmed.is_empty() {
                    record.message_count += 1;
                    record.messages.push(MessageForFts {
                        msg_type: "user".to_string(),
                        content: trimmed.to_string(),
                        timestamp_ms: current_ts.map(|d| d.timestamp_millis()),
                    });
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("> Main model:") {
                if let Some(m) = rest.split_whitespace().next()
                    && !m.is_empty()
                {
                    record.model = Some(m.trim_end_matches(',').to_string());
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("> Applied edit to ") {
                let p = rest.trim().trim_end_matches('.');
                if !p.is_empty() && seen_files.insert(p.to_string()) {
                    record.file_paths_modified.push(p.to_string());
                }
                continue;
            }
            if !line.starts_with("> ") && !line.trim().is_empty() {
                if !assistant_buf.is_empty() {
                    assistant_buf.push('\n');
                }
                assistant_buf.push_str(line);
            }
        }
        flush_assistant(&mut record, &mut assistant_buf, current_ts);

        if record.duration_ms == 0
            && let (Some(first), Some(last)) = (record.first_timestamp, record.last_timestamp)
        {
            record.duration_ms = last.signed_duration_since(first).num_milliseconds().max(0) as u64;
        }
        extract_pr_links_from_messages(&mut record);
        Ok(record)
    }
}

fn flush_assistant(record: &mut ProviderRecord, buf: &mut String, ts: Option<DateTime<Utc>>) {
    let trimmed = buf.trim();
    if !trimmed.is_empty() {
        record.message_count += 1;
        record.messages.push(MessageForFts {
            msg_type: "assistant".to_string(),
            content: trimmed.to_string(),
            timestamp_ms: ts.map(|d| d.timestamp_millis()),
        });
    }
    buf.clear();
}

fn make_discovered(path: PathBuf) -> DiscoveredFile {
    let project_display = path
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    DiscoveredFile {
        source_key: Some(aider_session_id(&path)),
        path,
        project_display,
        parent_session_id: None,
        archived: false,
    }
}

fn aider_session_id(path: &Path) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in path.to_string_lossy().bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("aider-{hash:016x}")
}

fn parse_aider_ts(raw: &str) -> Option<DateTime<Utc>> {
    NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S")
        .ok()
        .map(|ndt| ndt.and_utc())
}

fn collect_aider_files(
    dir: &Path,
    depth: usize,
    visited: &mut BTreeSet<PathBuf>,
    out: &mut Vec<DiscoveredFile>,
) {
    if depth > MAX_SCAN_DEPTH {
        return;
    }
    let canon = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if !visited.insert(canon) {
        return;
    }
    let candidate = dir.join(AIDER_HISTORY_FILE);
    if candidate.is_file() {
        out.push(make_discovered(candidate));
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if name.starts_with('.')
            || matches!(
                name,
                "target" | "node_modules" | "dist" | "build" | ".venv" | "vendor"
            )
        {
            continue;
        }
        collect_aider_files(&path, depth + 1, visited, out);
    }
}
