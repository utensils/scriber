# How it works

A quick tour of the pieces, for when you want to understand what scriber does
under the hood — or contribute to it.

## Data flow

```
~/.claude/projects/**.jsonl       (Claude Code)        ┐
~/.codex/sessions|archived/**     (OpenAI Codex)       │
~/.gemini/antigravity*            (Antigravity)        │
Cursor state.vscdb & ~/.cursor/*  (Cursor IDE & CLI)   ├─ 24 harnesses (read-only)
~/.copilot / VS Code / Goose / Zed / Pi / OMP / ...    │
~/.qwen / ~/.continue / .aider.chat.history.md         ┘
        │
        ▼
providers::*                  — SessionProvider: enumerate + parse → ProviderRecord (24 harnesses)
        ▼
index::IndexStore             — rusqlite, bundled, schema_version = 15, additive/retentive, zstd + contentless FTS5
        ▼
api::Scriber                  — typed library facade for embedding
        │   or
        ▼
commands::<name>::run         — reads the index with a shared ResolvedFilter
        ▼
ui::SmartTable / palette      — responsive layout + owo-colors + pipe-safe output
        │   or
        ▼
--json                        — stable shape for pipelines (provider + host keys per row)
```

## Modules

scriber is a Cargo workspace:

- `crates/scriber` — reusable library crate (`scriber::api`, providers,
  parser, project resolver, remote SSH sync, index, typed report rows).
- `crates/scriber-cli` — CLI package published as `scriber-cli`, installing the
  binary named `scriber`.

| Module                              | Purpose                                                                                                                                                                                                        |
| ----------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `crates/scriber-cli/src/main.rs`    | clap parser (`cli_args.rs`, `cli_errors.rs`), dispatches to `commands::*::run`. Pre-parses `--color` from argv before `Cli::parse()` so clap-generated help/errors honor the flag.                             |
| `crates/scriber/src/providers/*.rs` | The provider abstraction covering all 24 harnesses (`SessionProvider` trait + `Provider` enum + shared `telemetry.rs` and `pr.rs`). `enabled_default()` returns every provider whose root exists.              |
| `crates/scriber/src/project/*.rs`   | 4-layer pure-Rust git-first project/worktree normalizer (`.git` walk + `remote.origin.url` → transcript remote → deleted-worktree heuristics → reversible `config.json` overrides).                            |
| `crates/scriber/src/remote/*.rs`    | Multi-host SSH/`rsync` remote transcript synchronization (`remotes.json`), single-RTT POSIX probe, SQLite WAL-safe snapshotting, and per-host mirror orchestration.                                            |
| `crates/scriber-cli/src/cli.rs`     | Clap-only `FilterArgs`, `ProviderArg`, and `skills` argument types. Resolves CLI flags into the library's `filter::ResolvedFilter`.                                                                            |
| `crates/scriber/src/api.rs`         | Preferred library facade (`Scriber`, `ScriberConfig`, `QueryFilter`, `ProviderKind`) returning typed structs.                                                                                                  |
| `crates/scriber/src/filter.rs`      | Shared provider/host/model/date/on-disk filters used by the API, CLI, SQL queries, and Claude `--no-index` fallback.                                                                                           |
| `crates/scriber/src/store.rs`       | Claude file discovery, project-directory decoding (`/.hidden` ↔ `--hidden`, `/seg` ↔ `-seg`), worktree canonicalization.                                                                                       |
| `crates/scriber/src/parser.rs`      | `SessionStats` / `ModelSessionStats` accumulators; `stream_records` reads JSONL one record at a time.                                                                                                          |
| `crates/scriber/src/types/*.rs`     | `TokenUsage`, `ModelPricing`, effective-date rate schedules (`for_model_at`), Claude 1h cache writes & fast mode, and custom `pricing_overrides`.                                                              |
| `crates/scriber/src/index/*.rs`     | `IndexStore` (SQLite, schema v15): materialized session rollups, covering indexes, zstd-compressed `messages`, contentless FTS5, incremental wave sync, in-place repricing, and read-only multi-machine merge. |
| `crates/scriber-cli/src/skill/*.rs` | `scriber skills` — generates the agent skill from the live clap tree.                                                                                                                                          |
| `crates/scriber-cli/src/ui/*.rs`    | `SmartTable`, palette, compact formatters (`fmt_cost`, `fmt_count`), `Spinner`, pipe-safe rendering, and `ColorChoice`.                                                                                        |
| `crates/scriber-cli/src/commands/*` | Streamlined CLI commands: `dashboard` (bare `scriber`), `projects`, `sessions`, `show`, `search`, `cost`, `stats`, `export`, `sync`, `mcp`, `watch`, `skills`, `completions`, and `update`.                    |

## Key invariants

### Staleness window

`STALE_SECS = 300` in `crates/scriber/src/index/helpers.rs`. Read commands call `ensure_fresh()`, which
triggers an incremental sync only if the last sync is older than five minutes.
That's enough to feel fresh without re-scanning on every shell invocation.

Force an update: `scriber sync`
Force a full rebuild: `scriber sync --rebuild`

### Providers are first-class; filtering happens at query time

All 24 providers flow through the same `IndexStore` pipeline. `ensure_fresh`
/ `sync` / `force_rebuild` take `&[Provider]`, and reports span every provider
whose data root exists. `--provider` narrows at query time — the index always
holds everything available, so switching providers never re-syncs.

### The index is additive, not a cache

A session whose source file is archived or deleted is **soft-deleted** (flagged
`present_on_disk = 0`, `archived_at` stamped) and retained with its derived rows
and FTS content. The only destructive path is `scriber sync --rebuild`. Each
provider's sync is scoped (`WHERE provider = ?`) so one provider's sync never
archives another's rows.

### Indexed read commands support `--no-index` (Claude only)

The fallback reads Claude JSONL files directly via `parser::parse_session` and
applies the shared filter in memory. The indexed path is the multi-provider one.

### Schema migrations are forward-only

Bumping `SCHEMA_VERSION` runs the `migrate_schema` ladder (guarded
`ALTER TABLE ADD COLUMN`) — never `DROP`, because retained data can't be rebuilt
from disk. Add a column to the `CREATE TABLE IF NOT EXISTS` block **and** an
additive migration step, then bump the version. The current version is **14**.

### Worktree aggregation

`SessionStore::canonical_project_path` collapses
`…/.claude/worktrees/<branch>` back to the parent project, so a session you
started from a worktree rolls up into the project it belongs to. For display,
`display_project_name` renders worktree sessions as
`"projectname (worktree)"`.

### Pricing math

Lives in `crates/scriber/src/types/pricing.rs`. Never inline per-token multipliers in a command —
always call `TokenUsage::cost_for_model_at` / `cost_with_details` / `ModelSessionStats::cost_usd`
so rate cards, effective-date transitions, fast mode, and 1-hour cache writes stay consistent.

## Streaming parser, not slurping

`parser::stream_records` reads each JSONL file one line at a time and folds
into a `SessionStats` accumulator. Memory stays O(1) in the session size, so
multi-hundred-megabyte transcripts are fine. The index ingestion path uses the
same streaming reader.

## The UI layer

Every command module outputs through `crates/scriber-cli/src/ui.rs`:

- `ui::table()` — a `comfy-table` preset with minimal borders, no header
  separator, and dynamic width via `terminal_size`.
- `ui::header(...)`, `ui::right_align(...)` — header row styling + right-align
  numeric columns.
- `cell_*` helpers (`cell_project`, `cell_cost`, `cell_count`, `cell_dim`,
  `cell_model`) — semantic colors, so swapping the palette retints every
  report at once.
- `Spinner` — TTY-gated on stderr. Never shown when stdout is a pipe.
- `fmt_cost` — `$12,345.67`, falling back to four decimals for sub-cent values
  so tiny sessions don't round to `$0.00`.
- `fmt_count` — `326,297`, grouping separators honoring the locale-agnostic
  default.

Command modules **do not** reach for `comfy-table` or `owo-colors` directly.
The invariant is: every presentation choice lives in `ui.rs`.

## Want to add a subcommand?

1. Add a `Commands::Foo { … }` variant in `crates/scriber-cli/src/main.rs` and a dispatch arm.
2. Create `crates/scriber-cli/src/commands/foo.rs` with
   `pub fn run(...) -> anyhow::Result<()>` and register it in
   `crates/scriber-cli/src/commands/mod.rs`.
3. If the command reads aggregated data, add a query method to `IndexStore`
   and a `--no-index` fallback using `parser::parse_session` over
   `SessionStore::all_session_files`.
4. Support `--json`. For human output, use `ui::table()`, `ui::header(...)`,
   `ui::right_align(...)`, and the `cell_*` helpers.
5. Add a case to `crates/scriber-cli/tests/cli_tests.rs` covering both indexed + `--no-index`
   paths and JSON output.
