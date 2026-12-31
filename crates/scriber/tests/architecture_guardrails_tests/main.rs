//! Architectural & performance regression guardrails (issue #123).
//!
//! 1. Hard `<= 800` LOC cap across EVERY `.rs` file in `crates/` (zero allowlist).
//! 2. Zero `#[allow(...)]` attributes across `crates/*/src/` and acyclic
//!    `index/` vs `remote/` module boundaries.
//! 3. Schema v14 covering indexes, redundant prefix index cleanup, versioned
//!    triggers (including automatic backfill on trigger upgrade), full 11-column
//!    rollup drift detection, non-destructive `repair_rollups()`, and exact
//!    fresh-vs-migrated `sqlite_master` parity.
//! 4. Alias-proof production-SQL `EXPLAIN QUERY PLAN` assertions across all 20
//!    hot report queries (pre- and post-`ANALYZE`, unfiltered, provider/date,
//!    and `--model`-filtered), unfiltered superseded parity, and deterministic
//!    tie-breaking parity.

mod plans_and_parity;
mod rollups_and_triggers;

use std::fs;
use std::path::{Path, PathBuf};

use scriber::index::IndexStore;
use scriber::providers::{ClaudeProvider, Provider};
use scriber::store::SessionStore;
use tempfile::TempDir;

const MAX_RUST_FILE_LINES: usize = 800;

pub(crate) fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("scriber crate lives under <workspace>/crates/scriber")
        .to_path_buf()
}

pub(crate) fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n == "target") {
                continue;
            }
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

pub(crate) fn seed_store_with_sessions(count: usize) -> (TempDir, PathBuf, IndexStore) {
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    let proj_dir = projects.join("-tmp-demo-repo");
    fs::create_dir_all(&proj_dir).unwrap();

    for i in 0..count {
        let sid = format!("11111111-2222-3333-4444-{i:012}");
        let day = (i % 28) + 1;
        let ts = format!("2026-04-{day:02}T12:00:00Z");
        let lines = [
            format!(
                r#"{{"type":"user","sessionId":"{sid}","timestamp":"{ts}","cwd":"/tmp/demo-repo","message":{{"role":"user","content":"hello {i}"}}}}"#
            ),
            format!(
                r#"{{"type":"assistant","sessionId":"{sid}","timestamp":"{ts}","cwd":"/tmp/demo-repo","message":{{"role":"assistant","model":"claude-sonnet-4-5-20250929","content":[{{"type":"text","text":"reply {i}"}}],"usage":{{"input_tokens":1000,"output_tokens":200,"cache_creation_input_tokens":50,"cache_read_input_tokens":100}}}}}}"#
            ),
        ];
        fs::write(proj_dir.join(format!("{sid}.jsonl")), lines.join("\n")).unwrap();
    }

    let db_path = tmp.path().join("index.db");
    let mut store = IndexStore::open_at(&db_path).unwrap();
    let providers = vec![Provider::Claude(ClaudeProvider::at(SessionStore::at(
        projects,
    )))];
    let indexed = store.sync_now(&providers).unwrap();
    assert_eq!(indexed, count);
    (tmp, db_path, store)
}

#[test]
fn no_rust_file_exceeds_800_lines() {
    let root = workspace_root();
    let crates_dir = root.join("crates");
    let mut files = Vec::new();
    collect_rs_files(&crates_dir, &mut files);
    assert!(
        !files.is_empty(),
        "expected Rust source files under {}",
        crates_dir.display()
    );

    let mut offenders: Vec<(usize, String)> = Vec::new();
    for path in files {
        let content = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed reading {}: {e}", path.display()));
        let line_count = content.lines().count();
        if line_count > MAX_RUST_FILE_LINES {
            let rel = path
                .strip_prefix(&root)
                .unwrap_or(&path)
                .display()
                .to_string();
            offenders.push((line_count, rel));
        }
    }

    offenders.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    assert!(
        offenders.is_empty(),
        "Found {} Rust file(s) exceeding the hard {MAX_RUST_FILE_LINES}-LOC guardrail \
         (zero allowlist — split large modules by responsibility):\n{}",
        offenders.len(),
        offenders
            .iter()
            .map(|(n, p)| format!("  {n:5} LOC  {p}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn production_sources_have_zero_allow_attributes_and_acyclic_index_remote() {
    let root = workspace_root();
    let mut src_files = Vec::new();
    collect_rs_files(&root.join("crates/scriber/src"), &mut src_files);
    collect_rs_files(&root.join("crates/scriber-cli/src"), &mut src_files);

    let mut allow_hits = Vec::new();
    for path in &src_files {
        let content = fs::read_to_string(path).unwrap();
        for (idx, line) in content.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("#[allow(")
                || trimmed.starts_with("#![allow(")
                || trimmed.starts_with("#[expect(")
                || trimmed.starts_with("#![expect(")
                || (trimmed.starts_with("#[cfg_attr(") && trimmed.contains("allow("))
            {
                let rel = path.strip_prefix(&root).unwrap_or(path);
                allow_hits.push(format!("{}:{}: {trimmed}", rel.display(), idx + 1));
            }
        }
    }
    assert!(
        allow_hits.is_empty(),
        "Found forbidden `allow` attribute(s) in production sources (refactor instead):\n{}",
        allow_hits.join("\n")
    );

    let mut index_files = Vec::new();
    collect_rs_files(&root.join("crates/scriber/src/index"), &mut index_files);
    index_files.push(root.join("crates/scriber/src/lib.rs"));
    let mut cycle_hits = Vec::new();
    for path in &index_files {
        let content = fs::read_to_string(path).unwrap();
        for (idx, line) in content.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            if line.contains("crate::remote")
                || (path.ends_with("lib.rs") && trimmed.contains("remote::"))
            {
                let rel = path.strip_prefix(&root).unwrap_or(path);
                cycle_hits.push(format!("{}:{}: {}", rel.display(), idx + 1, trimmed));
            }
        }
    }
    assert!(
        cycle_hits.is_empty(),
        "`index/` and `lib.rs` must remain strictly acyclic and never call into `remote`:\n{}",
        cycle_hits.join("\n")
    );
}
