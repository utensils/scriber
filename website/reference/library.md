# Library API

The `scriber` crate exposes the same provider discovery, indexing, retention,
and report queries used by the CLI, but returns typed Rust structs instead of
terminal-rendered strings.

## Install

```toml
[dependencies]
scriber = "0.23.0" # x-release-plz-version
```

## Facade

Use `scriber::api` for the supported embedding surface:

```rust
use scriber::api::{Scriber, Filter};

fn main() -> anyhow::Result<()> {
    let mut scriber = Scriber::new()?;
    let summary = scriber.summary(Filter::default())?;

    println!("{} sessions", summary.total_sessions);
    Ok(())
}
```

Key types:

- `Scriber` — owns an index handle and the configured providers.
- `ScriberConfig` — optional state directory, provider list, and custom `pricing_overrides` (`BTreeMap<String, ModelPricing>`).
- `QueryFilter` / `Filter` — provider, host, model, date, and on-disk filters.
- `ProviderKind` / `Provider` — all 24 harnesses (`Claude`, `Codex`, `Copilot`, `CopilotVscode`, `OpenClaw`, `Pi`, `Omp`, `Gemini`, `OpenCode`, `Cline`, `Roo`, `Antigravity`, `Cursor`, `Goose`, `Zed`, `Kilo`, `Droid`, `Kiro`, `Vibe`, `Crush`, `OpenHands`, `Qwen`, `Continue`, `Aider`).

## Additional sources

`Scriber::new()` and `Scriber::with_config()` load the same source configuration
as the CLI. For explicit embedding, supply `SourceConfig` directly:

```rust
use scriber::api::{Scriber, ScriberConfig};
use scriber::config::SourceConfig;

let mut sources = SourceConfig::default();
sources.add_directory("omp=/path/to/sessions")?;
let mut cx = Scriber::with_sources(ScriberConfig::default(), &sources)?;
cx.sync_now()?;
```

Sources add to standard discovery. Relative paths in JSON files resolve beside
the configuration file; programmatic/CLI additions resolve from cwd.

## Query Pattern

Report methods ensure the index is fresh, resolve the filter, and return typed
rows:

```rust
use scriber::api::{Scriber, Filter, Provider};

let mut cx = Scriber::new()?;
let filter = Filter {
    providers: vec![Provider::Codex],
    since: Some("30d".to_string()),
    ..Default::default()
};

let sessions = cx.sessions(None, None, filter, 20)?;
```

The facade includes `projects`, `summary`, `sessions`, `sessions_iter`, `search`, `search_iter`, `merge_index`, `merge_index_for_host`, `sync_all`, `sync_remote`, `sync_remote_by_name`, `sync_configured_remotes`, `reassign_host_by_path_prefix`, `hosts`, `host_status`, `costs_by_project`, `costs_by_provider`, `costs_by_host`, `costs_per_session`, `tools`, `models`, `timeline`,
`activity`, `provider_status`, `retention_stats`, `prs`, `files`, `turns`, `session_matches`, and `session_detail`.

### Streaming, Remote Sync & Multi-Machine Merging

- `sessions_iter(...)` and `search_iter(...)` lazily stream `Result<IndexedSession>` / `Result<SearchHit>` in bounded keyset/paginated batches (`O(batch_size)` memory) for large multi-harness databases.
- `sync_remote(&target)` / `sync_remote_by_name("hal9000")` / `sync_all()` mirror remote hosts over SSH/`rsync` (or pull remote `index.db` in `RemoteSyncMode::Index`) and attribute sessions to their canonical host.
- `costs_by_host(...)`, `host_status(...)`, `hosts()`, and `Filter { hosts: vec!["hal9000".into()], ..Default::default() }` support querying across multiple hosts.
- `merge_index(&path)` and `merge_index_for_host(&path, Some("hal9000"))` merge deduplicated sessions, derived analytics, and compressed messages from another `scriber` or legacy `claudex` `index.db` (opened read-only).
- `ScriberConfig::pricing_overrides` (or `pricing_overrides` in `config.json`) lets callers define custom per-million-token rates for private/self-hosted models or negotiated enterprise tiers, with automatic in-place repricing whenever overrides change.

## Sync Behavior

`ensure_fresh()` uses the same five-minute provider staleness window as the CLI.
`sync_now()` forces an incremental sync, and `force_rebuild()` is the destructive
rebuild path that drops retained rows before re-indexing.

The library does not draw spinners, tables, colors, shell completions, or update
prompts. Those terminal concerns intentionally live in `scriber-cli`.
