//! OpenClaw provider: indexes session transcripts under
//! `$OPENCLAW_STATE_DIR/agents/*/sessions/` (default `~/.openclaw`) and merges
//! runtime trajectory sidecars when present.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde_json::Value;

use super::{DiscoveredFile, ProviderRecord, SessionProvider, expand_home};

mod classic;
mod trajectory;

use classic::parse_classic;
use trajectory::{
    enrich_from_store, merge_trajectory_metadata, parse_trajectory, trajectory_paths,
};

pub struct OpenClawProvider {
    state_dir: PathBuf,
    trajectory_dir: Option<PathBuf>,
}

impl OpenClawProvider {
    pub fn new() -> Result<Self> {
        let state_dir = match std::env::var("OPENCLAW_STATE_DIR") {
            Ok(v) if !v.trim().is_empty() => expand_home(v.trim())?,
            _ => {
                let home = dirs::home_dir().context("could not find home directory")?;
                home.join(".openclaw")
            }
        };
        let trajectory_dir = std::env::var("OPENCLAW_TRAJECTORY_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(|v| expand_home(v.trim()))
            .transpose()?;
        Ok(Self {
            state_dir,
            trajectory_dir,
        })
    }

    pub fn at(state_dir: PathBuf) -> Self {
        Self {
            state_dir,
            trajectory_dir: None,
        }
    }

    pub fn at_with_trajectory_dir(state_dir: PathBuf, trajectory_dir: PathBuf) -> Self {
        Self {
            state_dir,
            trajectory_dir: Some(trajectory_dir),
        }
    }
}

impl SessionProvider for OpenClawProvider {
    fn id(&self) -> &'static str {
        "openclaw"
    }

    fn root_dir(&self) -> &Path {
        &self.state_dir
    }

    fn enumerate(&self) -> Result<Vec<DiscoveredFile>> {
        let mut files = Vec::new();
        let agents_dir = self.state_dir.join("agents");
        if !agents_dir.exists() {
            return Ok(files);
        }

        for agent in std::fs::read_dir(&agents_dir)
            .with_context(|| format!("reading {}", agents_dir.display()))?
        {
            let agent = agent?;
            let agent_dir = agent.path();
            if !agent_dir.is_dir() {
                continue;
            }
            let agent_id = agent.file_name().to_string_lossy().into_owned();
            let sessions_dir = agent_dir.join("sessions");
            if !sessions_dir.exists() {
                continue;
            }
            let store = read_sessions_store(&sessions_dir.join("sessions.json"));
            let mut classic_ids = BTreeSet::new();
            let mut dir_entries = Vec::new();
            for entry in std::fs::read_dir(&sessions_dir)
                .with_context(|| format!("reading {}", sessions_dir.display()))?
            {
                let path = entry?.path();
                if path.is_file() {
                    dir_entries.push(path);
                }
            }
            dir_entries.sort();

            for path in &dir_entries {
                let name = file_name(path);
                if let Some((session_id, archived)) = usage_counted_session_id(&name) {
                    classic_ids.insert(session_id.clone());
                    files.push(discovered(path.clone(), &agent_id, &session_id, archived));
                }
            }

            for path in &dir_entries {
                let name = file_name(path);
                if let Some(session_id) = trajectory_session_id(&name)
                    && !classic_ids.contains(&session_id)
                {
                    files.push(discovered(path.clone(), &agent_id, &session_id, false));
                }
            }

            if let Some(trajectory_dir) = &self.trajectory_dir
                && trajectory_dir.exists()
            {
                for (session_key, entry) in &store.entries {
                    let Some(session_id) = entry["sessionId"].as_str() else {
                        continue;
                    };
                    if classic_ids.contains(session_id) {
                        continue;
                    }
                    let path = trajectory_dir
                        .join(format!("{}.jsonl", safe_session_file_name(session_id)));
                    if path.exists() {
                        let mut f = discovered(path, &agent_id, session_id, false);
                        f.project_display = entry["workspaceDir"]
                            .as_str()
                            .or_else(|| entry["cwd"].as_str())
                            .unwrap_or(session_key)
                            .to_string();
                        files.push(f);
                    }
                }
            }
        }

        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(files)
    }

    fn parse(&self, file: &DiscoveredFile) -> Result<ProviderRecord> {
        parse_openclaw_session(&file.path, &self.state_dir, self.trajectory_dir.as_deref())
    }
}

fn discovered(path: PathBuf, agent_id: &str, session_id: &str, archived: bool) -> DiscoveredFile {
    DiscoveredFile {
        path,
        project_display: String::new(),
        parent_session_id: None,
        archived,
        source_key: Some(source_key(agent_id, session_id)),
    }
}

fn source_key(agent_id: &str, session_id: &str) -> String {
    format!("agent:{agent_id}:session:{session_id}")
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn usage_counted_session_id(name: &str) -> Option<(String, bool)> {
    if name == "sessions.json"
        || !name.contains(".jsonl")
        || name.ends_with(".trajectory.jsonl")
        || name.ends_with(".trajectory-path.json")
        || name.contains(".checkpoint.")
        || name.contains(".bak.")
    {
        return None;
    }
    if let Some(id) = name.strip_suffix(".jsonl") {
        return valid_session_id(id).then(|| (id.to_string(), false));
    }
    for marker in [".jsonl.deleted.", ".jsonl.reset."] {
        if let Some((id, ts)) = name.split_once(marker)
            && valid_session_id(id)
            && looks_like_archive_timestamp(ts)
        {
            return Some((id.to_string(), true));
        }
    }
    None
}

fn trajectory_session_id(name: &str) -> Option<String> {
    let id = name.strip_suffix(".trajectory.jsonl")?;
    valid_session_id(id).then(|| id.to_string())
}

fn valid_session_id(id: &str) -> bool {
    let mut chars = id.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn looks_like_archive_timestamp(ts: &str) -> bool {
    let bytes = ts.as_bytes();
    bytes.len() >= 20
        && bytes.get(4) == Some(&b'-')
        && bytes.get(7) == Some(&b'-')
        && bytes.get(10) == Some(&b'T')
        && ts.ends_with('Z')
}

pub(super) fn safe_session_file_name(session_id: &str) -> String {
    let safe: String = session_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(120)
        .collect();
    if safe.chars().any(|c| c.is_ascii_alphanumeric()) {
        safe
    } else {
        "session".to_string()
    }
}

#[derive(Default)]
pub(super) struct SessionStoreMeta {
    entries: BTreeMap<String, Value>,
}

fn read_sessions_store(path: &Path) -> SessionStoreMeta {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return SessionStoreMeta::default();
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) else {
        return SessionStoreMeta::default();
    };
    SessionStoreMeta {
        entries: map.into_iter().collect(),
    }
}

fn parse_openclaw_session(
    path: &Path,
    state_dir: &Path,
    trajectory_dir: Option<&Path>,
) -> Result<ProviderRecord> {
    let context = FileContext::from_path(path, state_dir);
    let store = context
        .sessions_dir
        .as_ref()
        .map(|dir| read_sessions_store(&dir.join("sessions.json")))
        .unwrap_or_default();
    let is_classic = usage_counted_session_id(&file_name(path)).is_some();

    let mut entry = if is_classic {
        parse_classic(path)?
    } else {
        parse_trajectory(path)?
    };

    let session_id = entry.session_id.clone().or(context.session_id);
    if let Some(session_id) = &session_id {
        entry.session_id = Some(session_id.clone());
        if let Some(agent_id) = &context.agent_id {
            entry.source_key = Some(source_key(agent_id, session_id));
        }
    }

    enrich_from_store(&mut entry, &store, context.agent_id.as_deref());

    if is_classic && let Some(session_id) = entry.session_id.as_deref() {
        for sidecar in trajectory_paths(path, session_id, trajectory_dir) {
            if sidecar.exists() {
                let trajectory = parse_trajectory(&sidecar)?;
                merge_trajectory_metadata(&mut entry, trajectory, &sidecar);
            }
        }
    }

    if entry.duration_ms == 0
        && let (Some(first), Some(last)) = (entry.first_timestamp, entry.last_timestamp)
    {
        entry.duration_ms = last.signed_duration_since(first).num_milliseconds().max(0) as u64;
    }

    Ok(entry)
}

struct FileContext {
    agent_id: Option<String>,
    sessions_dir: Option<PathBuf>,
    session_id: Option<String>,
}

impl FileContext {
    fn from_path(path: &Path, state_dir: &Path) -> Self {
        let name = file_name(path);
        let session_id = usage_counted_session_id(&name)
            .map(|(id, _)| id)
            .or_else(|| trajectory_session_id(&name));
        let parts: Vec<String> = path
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        let mut agent_id = None;
        let mut sessions_dir = None;
        for window in parts.windows(3) {
            if window[0] == "agents" && window[2] == "sessions" {
                agent_id = Some(window[1].clone());
                sessions_dir = path.parent().map(Path::to_path_buf);
                break;
            }
        }
        if sessions_dir.is_none() && path.starts_with(state_dir) {
            sessions_dir = path.parent().map(Path::to_path_buf);
        }
        Self {
            agent_id,
            sessions_dir,
            session_id,
        }
    }
}

pub(super) fn parse_ts(ts: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(ts)
        .map(|dt| dt.with_timezone(&Utc))
        .ok()
}

/// archive naming and classic/trajectory precedence from standard discovery.
pub(crate) fn additional_file(path: PathBuf) -> Option<DiscoveredFile> {
    let name = file_name(&path);
    let (id, archived) = if let Some(classic) = usage_counted_session_id(&name) {
        classic
    } else {
        let id = trajectory_session_id(&name)?;
        let parent = path.parent()?;
        if std::fs::read_dir(parent)
            .ok()?
            .filter_map(Result::ok)
            .any(|item| {
                usage_counted_session_id(&item.file_name().to_string_lossy())
                    .is_some_and(|(classic, _)| classic == id)
            })
        {
            return None;
        }
        (id, false)
    };
    let parent = std::fs::canonicalize(path.parent()?).ok()?;
    Some(DiscoveredFile {
        path,
        project_display: String::new(),
        parent_session_id: None,
        archived,
        source_key: Some(format!("directory:{}:session:{id}", parent.display())),
    })
}
