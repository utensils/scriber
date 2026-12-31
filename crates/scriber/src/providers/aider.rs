//! Aider CLI provider.
//!
//! Aider writes plain Markdown chat transcripts (`.aider.chat.history.md`) into
//! each Git repository root, appending `# aider chat started at YYYY-MM-DD HH:MM:SS`
//! sections for each session. Each section is emitted as an independent session
//! with a stable virtual path (`<file>/<start-slug>`) and per-section fingerprint
//! so appending new sessions never merges months of history into one row.
//!
//! By default, `AiderProvider` checks `~/.aider.chat.history.md` (so we never
//! crawl all of `$HOME`); point it at workspace root(s) via `SCRIBER_AIDER_DIR`,
//! `--session-dir aider=~/Projects`, or `config.json` `providers.aider.session_dirs`.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};

use super::{DiscoveredFile, MessageForFts, ProviderRecord, SessionProvider, expand_home};

const AIDER_HISTORY_FILE: &str = ".aider.chat.history.md";
const AIDER_HEADER_PREFIX: &str = "# aider chat started at ";
const MAX_SCAN_DEPTH: usize = 5;

pub struct AiderProvider {
    root: PathBuf,
    scan_subdirs: bool,
    fingerprints: Mutex<HashMap<PathBuf, (i64, i64)>>,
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
            fingerprints: Mutex::new(HashMap::new()),
        })
    }

    /// Root at an explicit directory (recursively discovers `.aider.chat.history.md`
    /// up to 5 levels deep, skipping `.git`, `target`, `node_modules`) or directly
    /// at a `.aider.chat.history.md` file.
    pub fn at(root: PathBuf) -> Self {
        let scan_subdirs = root.is_dir();
        Self {
            root,
            scan_subdirs,
            fingerprints: Mutex::new(HashMap::new()),
        }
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
        let mut history_files = Vec::new();
        if self.root.is_file() {
            history_files.push(self.root.clone());
        } else if self.root.is_dir() {
            let mut visited = BTreeSet::new();
            collect_aider_files(&self.root, 0, &mut visited, &mut history_files);
        }

        let mut files = Vec::new();
        let mut fp_cache = HashMap::new();
        for hist_path in history_files {
            enumerate_history_sections(&hist_path, &mut files, &mut fp_cache);
        }
        if let Ok(mut guard) = self.fingerprints.lock() {
            *guard = fp_cache;
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(files)
    }

    fn source_fingerprint(&self, file: &DiscoveredFile) -> Result<(i64, i64)> {
        if let Ok(guard) = self.fingerprints.lock()
            && let Some(&fp) = guard.get(&file.path)
        {
            return Ok(fp);
        }
        let real = resolve_real_history_path(&file.path);
        let meta = std::fs::metadata(&real)?;
        let mtime = meta
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs() as i64;
        Ok((meta.len() as i64, mtime))
    }

    fn parse(&self, file: &DiscoveredFile) -> Result<ProviderRecord> {
        let (real_path, target_slug) = split_virtual_path(&file.path);
        let text = std::fs::read_to_string(&real_path)?;
        let sections = split_aider_sections(&text);
        let section = match target_slug {
            Some(slug) => sections
                .into_iter()
                .find(|s| s.slug == slug)
                .unwrap_or_default(),
            None => sections.into_iter().next().unwrap_or_default(),
        };

        let mut record = ProviderRecord {
            session_id: file
                .source_key
                .clone()
                .or_else(|| Some(aider_session_id(&real_path, &section.slug))),
            source_key: file.source_key.clone(),
            project_display: file.project_display.clone(),
            ..Default::default()
        };
        if let Some(dt) = section.started_at {
            record.first_timestamp = Some(dt);
            record.last_timestamp = Some(dt);
        }

        parse_section_body(&mut record, &section.body, section.started_at);
        Ok(record)
    }
}

#[derive(Default)]
struct AiderSection {
    slug: String,
    started_at: Option<DateTime<Utc>>,
    body: String,
}

fn split_aider_sections(text: &str) -> Vec<AiderSection> {
    let mut sections: Vec<AiderSection> = Vec::new();
    let mut slug_counts: HashMap<String, usize> = HashMap::new();
    let mut current: Option<AiderSection> = None;

    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(AIDER_HEADER_PREFIX) {
            if let Some(sec) = current.take() {
                sections.push(sec);
            }
            let raw_ts = rest.trim();
            let base_slug = sanitize_slug(raw_ts);
            let count = slug_counts.entry(base_slug.clone()).or_insert(0);
            *count += 1;
            let slug = if *count == 1 {
                base_slug
            } else {
                format!("{base_slug}-{}", *count)
            };
            current = Some(AiderSection {
                slug,
                started_at: parse_aider_local_ts(raw_ts),
                body: String::new(),
            });
            continue;
        }
        let sec = current.get_or_insert_with(|| AiderSection {
            slug: "session-1".to_string(),
            started_at: None,
            body: String::new(),
        });
        if !sec.body.is_empty() {
            sec.body.push('\n');
        }
        sec.body.push_str(line);
    }
    if let Some(sec) = current {
        sections.push(sec);
    }
    sections
}

fn enumerate_history_sections(
    hist_path: &Path,
    out: &mut Vec<DiscoveredFile>,
    fp_cache: &mut HashMap<PathBuf, (i64, i64)>,
) {
    let Ok(text) = std::fs::read_to_string(hist_path) else {
        return;
    };
    let mtime = std::fs::metadata(hist_path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let project_display = hist_path
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let sections = split_aider_sections(&text);
    for sec in sections {
        if sec.body.trim().is_empty() {
            continue;
        }
        let virtual_path = hist_path.join(&sec.slug);
        let sid = aider_session_id(hist_path, &sec.slug);
        fp_cache.insert(virtual_path.clone(), (sec.body.len() as i64, mtime));
        out.push(DiscoveredFile {
            path: virtual_path,
            project_display: project_display.clone(),
            parent_session_id: None,
            archived: false,
            source_key: Some(sid),
        });
    }
}

fn parse_section_body(record: &mut ProviderRecord, body: &str, ts: Option<DateTime<Utc>>) {
    let mut user_buf = String::new();
    let mut assistant_buf = String::new();
    let mut seen_files = BTreeSet::new();
    let mut pending_session_cost: Option<f64> = None;
    let mut sum_msg_cost = 0.0f64;
    let mut saw_msg_cost = false;

    for line in body.lines() {
        if let Some(prompt) = line.strip_prefix("#### ") {
            flush_buf(record, "assistant", &mut assistant_buf, ts);
            if !user_buf.is_empty() {
                user_buf.push('\n');
            }
            user_buf.push_str(prompt);
            continue;
        }
        if let Some(meta_line) = line.strip_prefix("> ") {
            flush_buf(record, "user", &mut user_buf, ts);
            flush_buf(record, "assistant", &mut assistant_buf, ts);
            parse_aider_meta_line(
                record,
                meta_line,
                &mut seen_files,
                &mut sum_msg_cost,
                &mut saw_msg_cost,
                &mut pending_session_cost,
            );
            continue;
        }
        flush_buf(record, "user", &mut user_buf, ts);
        if !line.trim().is_empty() {
            if !assistant_buf.is_empty() {
                assistant_buf.push('\n');
            }
            assistant_buf.push_str(line);
        }
    }
    flush_buf(record, "user", &mut user_buf, ts);
    flush_buf(record, "assistant", &mut assistant_buf, ts);

    let embedded_cost = if saw_msg_cost {
        Some(sum_msg_cost)
    } else {
        pending_session_cost
    };
    if let Some(cost) = embedded_cost {
        if record.model_usage.len() == 1 {
            if let Some((_, stats)) = record.model_usage.iter_mut().next() {
                stats.embedded_cost = Some(cost);
            }
        } else if record.model_usage.is_empty() {
            record.embedded_cost = Some(cost);
        }
    }
}

fn parse_aider_meta_line(
    record: &mut ProviderRecord,
    meta: &str,
    seen_files: &mut BTreeSet<String>,
    sum_msg_cost: &mut f64,
    saw_msg_cost: &mut bool,
    pending_session_cost: &mut Option<f64>,
) {
    if let Some(rest) = meta
        .strip_prefix("Main model:")
        .or_else(|| meta.strip_prefix("Model:"))
    {
        if let Some(m) = rest.split_whitespace().next()
            && !m.is_empty()
        {
            record.model = Some(m.trim_end_matches(',').to_string());
        }
        return;
    }
    if let Some(rest) = meta
        .strip_prefix("Applied edit to ")
        .or_else(|| meta.strip_prefix("Wrote "))
    {
        let p = rest.trim().trim_end_matches('.');
        if !p.is_empty() && seen_files.insert(p.to_string()) {
            record.file_paths_modified.push(p.to_string());
        }
        return;
    }
    if let Some(rest) = meta.strip_prefix("Tokens:") {
        parse_aider_tokens_and_cost(
            record,
            rest,
            sum_msg_cost,
            saw_msg_cost,
            pending_session_cost,
        );
    }
}

/// Parse Aider's token & cost summary lines, e.g.:
/// `3.2k sent, 412 received. Cost: $0.01 message, $0.04 session.`
/// `1.5k sent, 2.0k cache write, 10k cache hit, 500 received. Cost: $0.02 message, $0.12 session.`
fn parse_aider_tokens_and_cost(
    record: &mut ProviderRecord,
    rest: &str,
    sum_msg_cost: &mut f64,
    saw_msg_cost: &mut bool,
    pending_session_cost: &mut Option<f64>,
) {
    let (tok_part, cost_part) = rest.split_once("Cost:").unwrap_or((rest, ""));
    let mut sent = 0u64;
    let mut cw = 0u64;
    let mut cr = 0u64;
    let mut recv = 0u64;
    for seg in tok_part.split(',') {
        let s = seg.trim().trim_end_matches('.');
        let lower = s.to_ascii_lowercase();
        if let Some(num) = lower.split_whitespace().next().and_then(parse_aider_count) {
            if lower.contains("cache write") {
                cw += num;
            } else if lower.contains("cache hit") || lower.contains("cache read") {
                cr += num;
            } else if lower.contains("sent") {
                sent += num;
            } else if lower.contains("received") {
                recv += num;
            }
        }
    }
    let mut msg_cost: Option<f64> = None;
    for seg in cost_part.split(',') {
        let s = seg.trim().trim_end_matches('.');
        let lower = s.to_ascii_lowercase();
        if let Some(dollar_idx) = lower.find('$') {
            let num_str: String = lower[dollar_idx + 1..]
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            if let Ok(val) = num_str.parse::<f64>()
                && val.is_finite()
            {
                if lower.contains("message") {
                    msg_cost = Some(val);
                    *sum_msg_cost += val;
                    *saw_msg_cost = true;
                } else if lower.contains("session") {
                    *pending_session_cost = Some(val);
                }
            }
        }
    }
    if sent == 0 && cw == 0 && cr == 0 && recv == 0 && msg_cost.is_none() {
        return;
    }
    let model_key = record.model.clone().unwrap_or_else(|| "aider".to_string());
    let stats = record.model_usage.entry(model_key).or_default();
    stats.usage.input_tokens += sent;
    stats.usage.cache_creation_tokens += cw;
    stats.usage.cache_read_tokens += cr;
    stats.usage.output_tokens += recv;
    stats.assistant_message_count += 1;
    if let Some(c) = msg_cost {
        stats.embedded_cost = Some(stats.embedded_cost.unwrap_or(0.0) + c);
    }
    record.usage.input_tokens += sent;
    record.usage.cache_creation_tokens += cw;
    record.usage.cache_read_tokens += cr;
    record.usage.output_tokens += recv;
}

fn parse_aider_count(raw: &str) -> Option<u64> {
    let cleaned = raw.trim().replace(',', "");
    if let Some(num) = cleaned.strip_suffix('k') {
        num.parse::<f64>()
            .ok()
            .map(|v| (v * 1_000.0).round() as u64)
    } else if let Some(num) = cleaned.strip_suffix('m') {
        num.parse::<f64>()
            .ok()
            .map(|v| (v * 1_000_000.0).round() as u64)
    } else {
        cleaned.parse::<u64>().ok()
    }
}

fn flush_buf(record: &mut ProviderRecord, role: &str, buf: &mut String, ts: Option<DateTime<Utc>>) {
    let trimmed = buf.trim();
    if !trimmed.is_empty() {
        record.message_count += 1;
        record.messages.push(MessageForFts {
            msg_type: role.to_string(),
            content: trimmed.to_string(),
            timestamp_ms: ts.map(|d| d.timestamp_millis()),
        });
    }
    buf.clear();
}

fn resolve_real_history_path(path: &Path) -> PathBuf {
    if path.is_file() {
        return path.to_path_buf();
    }
    if let Some(parent) = path.parent()
        && parent.is_file()
    {
        return parent.to_path_buf();
    }
    path.to_path_buf()
}

fn split_virtual_path(path: &Path) -> (PathBuf, Option<String>) {
    if path.is_file() {
        return (path.to_path_buf(), None);
    }
    if let (Some(parent), Some(slug)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
        && parent.is_file()
    {
        return (parent.to_path_buf(), Some(slug.to_string()));
    }
    (path.to_path_buf(), None)
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else if matches!(ch, '-' | '_' | ':' | ' ') && !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "session".to_string()
    } else {
        trimmed.to_string()
    }
}

fn aider_session_id(real_path: &Path, slug: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in real_path
        .to_string_lossy()
        .bytes()
        .chain(b"#".iter().copied())
        .chain(slug.bytes())
    {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("aider-{hash:016x}")
}

fn parse_aider_local_ts(raw: &str) -> Option<DateTime<Utc>> {
    let ndt = NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S").ok()?;
    Local
        .from_local_datetime(&ndt)
        .earliest()
        .map(|dt| dt.with_timezone(&Utc))
        .or_else(|| Some(ndt.and_utc()))
}

fn collect_aider_files(
    dir: &Path,
    depth: usize,
    visited: &mut BTreeSet<PathBuf>,
    out: &mut Vec<PathBuf>,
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
        out.push(candidate);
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
