# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

# scriber — Architecture & Development Guide

> Query, search, and analyze Claude Code sessions from the command line.

scriber is a Rust workspace (edition 2024, MSRV 1.95) with a reusable
`scriber` library crate and a `scriber-cli` package that installs a binary
named `scriber`. The project reads local agent transcripts, ingests them into
a SQLite index at `~/.scriber/index.db`, and exposes both typed library queries
and CLI reports.

## Build & Development Commands

### Nix (preferred)

```bash
nix build          # Build scriber (uses crane)
nix run            # Run scriber
nix develop        # Enter devshell (auto via direnv)
nix fmt            # Format Nix + Rust (nixfmt + rustfmt)
nix flake check    # Validate formatting + flake
```

### Devshell commands (inside `nix develop`)

| Category | Command | Description |
|----------|---------|-------------|
| build | `build` / `build-release` | `cargo build -p scriber-cli --bin scriber` / release variant |
| check | `check` / `clippy` / `fmt` / `fmt-check` | Individual checks |
| check | `run-tests` | `cargo test --workspace` |
| check | `ci-local` | fmt-check → check → clippy → test → build (mirrors CI exactly) |
| check | `coverage` | `cargo llvm-cov --workspace --summary-only` (pass `--html` for browsable report) |
| run | `scriber` | `cargo run -p scriber-cli --bin scriber -- "$@"` |
| docs | `docs-dev` / `docs-build` / `docs-preview` | VitePress dev server / static build / preview of `website/` |
| docs | `docs-fmt` / `docs-fmt-check` | prettier format / check (`docs-fmt-check` matches the CI `docs` job) |

### Running a single test

```bash
cargo test store::tests::decode_hidden_dir          # one unit test
cargo test -p scriber --test index_tests -- name_of_test_fn
cargo test -p scriber-cli --test cli_tests -- name_of_test_fn
cargo test decode_                                  # all tests whose name contains decode_
```

### CI (GitHub Actions, `.github/workflows/`)

Four workflows:

| Workflow | Trigger | Purpose |
|----------|---------|---------|
| `ci.yml` | push to `main`, pull_request to `main` | `docs` (bun fmt:check + build), workspace `fmt`, `check`, `clippy -D warnings`, `test`, `cargo build --release -p scriber-cli --bin scriber`, and package checks. Plus non-blocking `coverage` (cargo llvm-cov → Codecov). |
| `pages.yml` | push to `main` touching `website/**` | Builds VitePress and deploys to GitHub Pages via `actions/deploy-pages@v5`. Base path `/scriber/`. |
| `release-plz.yml` | push to `main` | Maintains the product release PR and creates the single `vX.Y.Z` tag after that PR merges. |
| `release.yml` | push of `vX.Y.Z`, or manual `workflow_dispatch` with required `tag` input | Builds prebuilt binaries (4 targets), publishes crates.io packages, publishes the GitHub Release, and pushes to the AUR. See [Release process](#release-process). |

Run `ci-local` (devshell) before pushing — mirrors the Rust-side checks
exactly.

## Release process

Releases are driven by [release-plz](https://release-plz.dev/)
(`.github/workflows/release-plz.yml` + `release-plz.toml`). **There is no manual
version bump and no `release/vX.Y.Z` branch.** Both crates inherit one product
version from root `[workspace.package]`. `scriber-cli` is the designated product
package because it depends on the library, so a change in either package moves
the shipped CLI. It owns the one root `CHANGELOG.md` (including `scriber`
commits) and the one unprefixed `vX.Y.Z` tag. There are no package-local
changelogs.

This is intentionally the same release shape as Mold: the generated PR title is
`chore: release vX.Y.Z`, the body contains one product changelog, and workspace
crate mechanics do not appear as separate release sections.
`scripts/release/check-release-contract.sh`
guards these invariants in CI.

### Cutting a release

1. Land PRs to `main` using Conventional Commits (`feat:`, `fix:`,
   `feat!:`/`BREAKING CHANGE:` for major). release-plz derives the next
   semver and changelog from those commit messages.
2. release-plz keeps a standing **release PR** open against `main`. It bumps
   root `[workspace.package].version`, both inherited crate versions, the
   internal dependency, `Cargo.lock`, and root `CHANGELOG.md`. The workflow's
   bot-authored sync commit updates documentation version surfaces.
3. **Merge the release PR.** release-plz creates the single `vX.Y.Z` tag.
   That tag triggers `release.yml`, which builds the four target binaries,
   publishes `scriber` then `scriber-cli` to crates.io, creates a draft GitHub
   Release from the exact root changelog entry, attaches assets + `SHA256SUMS`,
   lifts the release, and publishes to the AUR.

`features_always_increment_minor` is set, so pre-1.0 a `feat:` bumps the minor.
`release_always = false` ensures ordinary pushes to `main` cannot cut a tag;
only merging a `release-plz-*` release PR can do so.

To **re-build/re-publish an existing tag** (e.g. a flaked runner), use the
workflow's `workflow_dispatch` with the `tag` input (`vX.Y.Z`). That path
rebuilds assets, refreshes the GitHub Release, and idempotently resumes
crates.io publishing for any workspace crates that are still missing for that
version. Already-published crates are skipped. It republishes to the AUR
only when the tag is the current latest GitHub release, so historical
rebuilds can never downgrade the AUR packages.

### Version bump — where it lands (all automatic)

release-plz and the bot sync step rewrite these inside the release PR; do not hand-edit for a
release:

| Surface | Field | How |
|---------|-------|-----|
| root `Cargo.toml` | `[workspace.package].version` | release-plz workspace version |
| `crates/scriber*/Cargo.toml` | `version.workspace = true`; internal path dependency requirement | inherited version + release-plz dependency update |
| `Cargo.lock` | the `scriber` / `scriber-cli` `[[package]]` blocks | release-plz/Cargo update |
| root `CHANGELOG.md` | authoritative project history; one product version section | `scriber-cli` changelog with `changelog_include = ["scriber"]` |
| `flake.nix` | nothing — reads the root workspace version and CLI description via `fromTOML` | n/a |
| `website/.vitepress/config.ts` | `text: 'vX.Y.Z'` nav entry | bot sync + `// x-release-plz-version` marker |
| `README.md` and crate READMEs | `SCRIBER_VERSION=vX.Y.Z`, `scriber = "X.Y.Z"`, and `--version X.Y.Z` snippets | bot sync + release-plz markers |
| `website/reference/library.md` | library install snippet | bot sync + release-plz marker |
| `packaging/aur/*/PKGBUILD` | `pkgver` + `sha256sums` | CI runs `scripts/aur/update-pkgbuild.sh` (`scriber-bin`/`scriber`); `scriber-git` hand-bumped only |

**The `x-release-plz-version` markers are load-bearing.** The sync script only
rewrites explicitly marked snippets, and CI runs the script plus a clean-diff
assertion. The `config.ts` trailing marker must survive Prettier.

### What the release workflows do

`release-plz.yml` maintains the PR and cuts the tag. `release.yml` handles the
tag: `resolve-tag` → `build` → `publish-crates` → `publish-release` →
`publish-aur`. `publish-crates` checks crates.io with an explicit user agent,
skips versions already visible, and publishes missing crates. Manual rebuilds
remain idempotent and cannot downgrade AUR packages.

Build matrix targets (4):

- `aarch64-apple-darwin` on `macos-15`
- `x86_64-apple-darwin`  on `macos-15` (cross-compile from Apple Silicon)
- `x86_64-unknown-linux-gnu`  on `ubuntu-22.04`
- `aarch64-unknown-linux-gnu` on `ubuntu-22.04-arm`

Per-target: `cargo build --release -p scriber-cli --bin scriber --target <t>
--locked`, strip, ad-hoc codesign on macOS (strip first — it invalidates the
signature; unsigned Apple Silicon binaries get SIGKILLed at launch), tar.
Linux runners are pinned to `ubuntu-22.04` so the glibc ABI floor stays stable
across runner image upgrades.

On real releases, crates.io publishing must complete before `publish-release`
creates the draft, aggregates artifacts, generates `SHA256SUMS`, sets the notes
to the **exact root changelog section plus a curated Install template**
(idempotent via a `<!-- scriber-install-instructions -->` marker), uploads
assets, then lifts the draft — which makes it "latest" (what `install.sh` /
`scriber update` resolve via `/releases/latest`).

### The install script

`install.sh` in the repo root pulls the canonical
`/releases/latest/download/<asset>` redirect from GitHub — **no dependency
on `api.github.com`**, so it works in environments where the REST API is
blocked or rate-limited. Verifies against `SHA256SUMS` from the same
release, installs to `$SCRIBER_INSTALL_DIR` (default `~/.local/bin`),
clears macOS quarantine. Override tag with `SCRIBER_VERSION=v0.2.0`.

### Three supported install paths

All documented in `website/guide/installation.md`:

1. **`install.sh`** — prebuilt tarball from GitHub Releases (fastest).
2. **Cargo** — `cargo install scriber-cli` or `cargo install scriber-cli --version X.Y.Z`.
3. **Nix flake** — `nix run`, `nix profile install`, or as a flake input.
   `packages.default` and `apps.default` both carry populated `meta`
   sourced from `Cargo.toml` via `fromTOML`.

### AUR

PKGBUILDs live in [`packaging/aur/`](./packaging/aur/) as the source
of truth. The AUR git repos (`ssh://aur@aur.archlinux.org/<pkg>.git`)
are downstream mirrors that CI force-publishes to on every release,
via the `publish-aur` matrix job in `release.yml` and the
`KSXGitHub/github-actions-deploy-aur` action. See
[`packaging/aur/README.md`](./packaging/aur/README.md) for the full
release flow and one-time bootstrap.

Three invariants worth knowing:

- `scripts/aur/update-pkgbuild.sh` does **not** regenerate `.SRCINFO` —
  the deploy action does that inside its own Arch container after the
  PKGBUILD is refreshed. Local hand-bumps need
  `makepkg --printsrcinfo > .SRCINFO` (or just let the AUR push fail
  loudly).
- `scriber-git` is hand-bumped only. `update-pkgbuild.sh` refuses to
  touch it; the `publish-aur` matrix excludes it.
- The `publish-aur` job is gated on `AUR_SSH_PRIVATE_KEY` being set
  as a repo secret (the maintainer's primary ed25519 key,
  registered with the AUR account). Without it, the job logs a
  skip line and exits cleanly — no red Xs.

### Docs deploy

`pages.yml` redeploys automatically on pushes to `main` that touch
`website/**`. No manual step. Canonical URL:
<https://utensils.io/scriber/> (org CNAME; `utensils.github.io/scriber/`
301-redirects here).

## Architecture

### Data flow

```
~/.claude/projects/**.jsonl      (Claude Code)        ┐
~/.codex/sessions|archived/**     (OpenAI Codex)       │
~/.copilot/session-state/**       (GitHub Copilot CLI) ├─ source transcripts
VS Code workspaceStorage/**       (VS Code Copilot)    │
~/.pi/agent/sessions/**           (Pi)                 │
~/.omp/agent/sessions/**          (OMP)                │
~/.gemini/tmp/**/chats/**         (Gemini CLI)         │
~/.local/share/opencode/**        (OpenCode DB/JSON)   │
~/.trajectory/** + state files     (OpenClaw)           ┘
        │
        ▼   scriber::providers::* (SessionProvider: enumerate + parse → ProviderRecord)
        ▼
~/.scriber/index.db  (SQLite, created on demand)
        │   additive/retentive: archived or deleted sessions are RETAINED (present_on_disk=0),
        │   non-destructive ALTER-TABLE migrations, per-provider incremental sync.
        ▼   scriber::index::IndexStore or scriber::api::Scriber
        ▼
scriber-cli::commands::<name>::run(&ResolvedFilter)  →  stdout (tables + palette via ui, JSON via --json)
```

### Module layout

- Root `Cargo.toml` — virtual workspace only. The product version, shared
  edition, MSRV, and metadata live under `workspace.package`; dependency
  versions live under `workspace.dependencies`. Both crate manifests inherit
  the product version, which release-plz maintains in the workspace.
- `crates/scriber/src/lib.rs` — reusable library entrypoint. Re-exports
  `api`, `filter`, `index`, `parser`, `plan`, `providers`, `stats`, `store`,
  `time_utils`, and `types`, plus `scriber_dir()` → `~/.scriber`
  (`SCRIBER_DIR` wins unconditionally when set).
- `crates/scriber/src/api.rs` — preferred public facade (`Scriber`,
  `ScriberConfig`, `QueryFilter`, `ProviderKind`) returning typed report
  structs. Keep terminal rendering and progress UI out of this crate.
- `crates/scriber/src/filter.rs` — shared provider/model/date/on-disk filter
  logic. CLI clap types convert into these library filters instead of
  duplicating business rules.
- `crates/scriber/src/providers/{mod,claude,codex,copilot,copilot_vscode,openclaw/,pi,omp,gemini,opencode,cline,antigravity,cursor,cursor_cli,goose,zed,kilo,droid,kiro,vibe,crush,openhands,qwen,continue_dev,aider,telemetry,additional}.rs`
  — provider abstraction covering all 24 harnesses. `SessionProvider` + `Provider` enum discover each agent's
  transcripts and normalize them to `ProviderRecord`. `providers/pr.rs` is the
  crate-internal GitHub PR link extractor and `providers/telemetry.rs` provides shared file-edit,
  derived turn-duration, and message PR-link extraction.
- `crates/scriber/src/project/{mod,git,heuristics,tests}.rs` — 4-layer pure-Rust git-first project/worktree
  normalizer (`.git` file/dir walk + `remote.origin.url` → transcript remote →
  multi-provider deleted-worktree path heuristics → reversible `config.json` `projects` overrides).
- `crates/scriber/src/remote/{mod,config,specs,ssh,probe,transport,mirror,sync,tests}.rs` — multi-host
  SSH/rsync remote transcript synchronization (`remotes.json`), strictly acyclic DAG (`specs` →
  `config` → `ssh` → `probe`/`transport`/`mirror` → `sync`), single-RTT POSIX probe, SQLite
  WAL-safe snapshotting, and per-host mirror orchestration.
- `crates/scriber/src/store.rs` — Claude session file discovery, project path
  decoding, and worktree canonicalization. `SessionStore::at(path)` is a
  test-only constructor.
- `crates/scriber/src/parser.rs` — Claude JSONL transcript parser and
  `SessionStats` accumulator; `stream_records` reads one record at a time.
- `crates/scriber/src/types/{mod,pricing,matchers,tests_claude,tests_other}.rs` — token usage and
  pricing math. `cost_for_model` is the single source of truth for computed costs.
- `crates/scriber/src/index/` — `IndexStore` (SQLite via `rusqlite`, bundled) decomposed into
  focused modules: `mod.rs`, `types.rs`, `helpers.rs`, `dedup.rs`, `pr_backfill.rs`, `project_overrides.rs`, `schema.rs`, `migrate.rs`,
  `reprice.rs`, `sync_ops.rs`, `sync_provider.rs`, `sync_write.rs`, `merge.rs`, `merge_copy.rs`,
  `iter.rs`, and `queries/{mod,sessions,costs,projects,search,detail,stats,summary,status}.rs`.
  `IndexStore::open_at(path)` is a test-only constructor.
- `crates/scriber-cli/src/{main,cli_args,cli_errors}.rs` — clap parser, friendly error/suggestion
  rendering, completions, and dispatch. Pre-parses `--color` before `Cli::parse()` so clap-generated
  help/errors honor it too. `lib.rs` re-exports the CLI modules so integration tests can use them as a
  library.
- `crates/scriber-cli/src/cli.rs` — clap-only `FilterArgs` / `ProviderArg`,
  skill clap types, and conversion into `scriber::filter::ResolvedFilter`.
- `crates/scriber-cli/src/cli_help.rs` — single home for CLI usage examples and
  parse-error hints wired into clap.
- `crates/scriber-cli/src/skill/{mod,targets,templates}.rs` — unified `scriber
  skills` installer/updater with `--target auto` detection across 20 harnesses,
  SHA-256 managed auto-updates (no `--force` needed unless locally customized),
  `--dry-run`, `$HOME` auto-global, and hidden `install`/`generate` aliases. The
  committed `.claude/skills/scriber/SKILL.md` is a generated artifact
  (regenerate: `scriber skills --target claude-code --dir .`; a drift-guard test
  enforces it).
- `crates/scriber-cli/src/ui/{mod,table,table_cell,text,format,widgets,tests}.rs` — single home
  for every presentation concern: responsive `SmartTable` layout, palette, spinner, compact number
  formatters, pipe-safe rendering, and color choice.
- `crates/scriber-cli/src/commands/` — streamlined CLI modules (8 core + 5 system):
  bare `scriber` (`dashboard`), `projects`, `sessions`, `show` (`session/`),
  `search/` (`mod`, `render`), `cost/` (with `--by project|model|provider|host|session|day|week`,
  `--budget`, `--plan`), `stats` (`summary/`/`tools`/`--canonical`/`files`/`prs`/
  `turns`/`timeline`/`activity`), `export`, `sync/` (with read-only `--status`/
  `--deep`, `--remote`, `--merge <db>`, `--prune`, `--vacuum`, `--rebuild`), plus System
  commands `mcp/` (`mod`, `tools`), `watch/` (`mod`, `alerts`; with `--check-alerts`/`--alert-cmd`/`--notify`/`--remotes`/`--remote-interval`/`--sync-only`),
  `skills`, `completions`, and `update/`.
- `crates/scriber/tests/` — library, index, provider, retention, multi-host, and
  `architecture_guardrails_tests/` integration suites (large suites use `tests/<suite>/main.rs`
  with domain submodules).
- `crates/scriber-cli/tests/` — end-to-end subprocess (`cli_tests/main.rs` + domain submodules),
  completions, custom sources, migration, UI layout, and skill-template tests. `CARGO_BIN_EXE_scriber`
  stays valid because the binary target is still named `scriber`.

### Key invariants

- **Providers are first-class and additive (24 harnesses).** Claude, Codex,
  Copilot (CLI and VS Code), Pi, OMP, Gemini CLI, OpenCode, Cline, Roo Code,
  OpenClaw, Antigravity, Cursor (IDE & CLI), Goose, Zed, Kilo Code, Factory Droid,
  Kiro / Amazon Q, Mistral Vibe, Crush, OpenHands, Qwen Code, Continue, and Aider
  flow through the same `IndexStore` pipeline.
  `ensure_fresh` / `sync_now` / `force_rebuild` take provider lists; default
  reporting spans every provider whose root exists (`providers::enabled_default()`).
  Filtering happens at query time (`--provider`), never at sync time — the index
  always holds everything available.
- **Schema v15 + materialized session rollups, covering indexes, & contentless FTS5.**
  `messages` stores zstd-compressed blobs (`content_zstd`) paired with a contentless FTS5 table
  (`content='', contentless_delete=1`) and `AFTER DELETE` trigger; `sessions` stores `raw_cwd`,
  `worktree_name`, `repo_remote`, `base_project_name`, `host`, `is_usage_primary`, `logical_session_key`, and
  trigger-maintained per-session token/cost/coverage/model rollups (`trg_tu_ai`/`au`/`ad`,
  `trg_sessions_lsk_ai`/`au`) backed by covering indexes (`idx_sessions_active_primary`,
  `idx_sessions_active_ts`, `idx_sessions_active_sid`, `idx_token_usage_covering`, and
  per-derived-table covering indexes with superseded prefix indexes removed). `IndexStore::open_at`
  takes a fast read-only check path when schema/triggers/revisions/pricing overrides are current;
  `sync --status --deep` runs `check_rollup_drift()` to verify rollup integrity; ingestion uses
  bounded parallel waves (256 files/wave) and `BEGIN IMMEDIATE` transactions. `IndexStore::merge_from`
  supports read-only multi-machine merging from v9+ and legacy v5–v8 databases.
- **Hard architecture & complexity guardrails (zero allowlist).**
  - Every `.rs` file under `crates/` must stay `<= 800` lines, enforced automatically by
    `crates/scriber/tests/architecture_guardrails_tests/` alongside production-SQL
    `EXPLAIN QUERY PLAN` assertions (pre- and post-`ANALYZE`) and trigger/rollup invariants.
  - `[workspace.lints.clippy]` denies `too_many_lines` (`<= 150` lines) and `cognitive_complexity`
    (`<= 30`) via `clippy.toml` across every library, binary, and test target in the workspace.
- **Cache writes** keep numeric `cache_creation_tokens` separate from
  `cache_write_coverage`. Normal sync backfills nullable legacy counters from
  matching sources without rewriting messages or provider costs.
- **Extra session directories are additive.** `config::SourceConfig` loads `config.json` from the state directory, `SCRIBER_CONFIG`, or CLI `--config`; repeatable global `--session-dir PROVIDER=PATH` adds directories for every provider. Relative config paths resolve beside the file. `AdditionalProvider` unions and deduplicates all sources before retention reconciliation; the complete root list stamps freshness. Database-backed providers override `source_fingerprint` for virtual session paths. Library callers can use `Scriber::with_sources`.
- **The index is retentive, not a cache.** A session whose source file is archived or deleted is soft-deleted (`present_on_disk=0`, `archived_at` stamped) and RETAINED with its derived rows + FTS. The ONLY destructive path is `scriber sync --rebuild` (`force_rebuild`). Per-provider sync scoping (`WHERE provider = ?`) is mandatory so one provider's sync never archives another's rows.
- **Index staleness window = 300 s** (`STALE_SECS`), tracked per provider (`last_sync:<id>` / `sessions_root:<id>` meta keys). `scriber sync` forces sync; `scriber sync --rebuild` wipes and rebuilds; `scriber sync --status` is strictly read-only.
- **Schema migrations are forward-only and non-destructive.** Bumping `SCHEMA_VERSION` runs the `migrate_schema` ladder (guarded `ALTER TABLE ADD COLUMN`) — never `DROP`, because retained data can't be rebuilt from disk. Add columns to the `CREATE TABLE IF NOT EXISTS` block AND an additive migration step, then bump the version.
- **Every Claude read command still supports `--no-index`**, falling back to `parser::parse_session` with `ResolvedFilter::matches` applied in memory. The indexed path is the multi-provider one; `--no-index` is a Claude-only escape hatch.
- **Filtering is centralized in `crates/scriber/src/filter.rs`.** The CLI owns
  clap parsing in `crates/scriber-cli/src/cli.rs`, then converts to
  `ResolvedFilter`. Reporting commands pass `&ResolvedFilter` to query methods,
  which append `sql_predicates(alias)`. Don't hand-roll provider/date
  predicates in a command.
- **Worktree aggregation**: always key on `canonical_project_path(&decoded)` when grouping by project, and use `display_project_name` for user-facing labels (renders worktree sessions as `"projectname (worktree)"`).
- **Pricing math lives in `types/` (`types/pricing.rs`)**. Do not inline per-token multipliers in commands — call `TokenUsage::cost_for_model` (Claude, GPT-6, GPT-5.6, legacy GPT, supported Gemini, and Grok 4.x tiers). Providers reporting their own cost set `embedded_cost`, which the insert loop stores with `cost_source='provider'` (everything else is `'computed'`). Copilot is premium-request billed, so its computed USD is an API-equivalent estimate (premium-request counts live in `sessions.extras`); VS Code Copilot Chat stores no token counts and indexes at $0.
- Claude `usage.speed="fast"` is priced per tagged token subset through `TokenUsage::cost_with_fast_usage`; preserve `ModelSessionStats::fast_usage` and the stored `token_usage.fast_usage` JSON when aggregating or repricing. Codex speed is not inferred from current configuration. Codex own rollout UUIDs are billing identities; `parent_session_id` is ancestry only.
- **Stored costs are repriced automatically.** `cost_usd` is materialized at ingest, so changing `cost_for_model` would leave old rows stale. When you change the rate card, bump `PRICING_REVISION` (`index/helpers.rs`): the next open reprices every `cost_source='computed'` row in place via `reprice_computed_costs` (keyed on the `pricing_revision` meta value, runs once per bump). `'provider'` rows are never touched by `PRICING_REVISION` (targeted provider parser cost fixes use `PROVIDER_COST_REVISION`, which also upgrades retained off-disk OpenCode/Kilo `$0` priced-cloud rows). This is the non-destructive way to refresh retained/archived rows — unlike `sync --rebuild`, which drops them. Use `sync --repair-rollups` to non-destructively recompute materialized rollups from `token_usage`.

### Adding a new subcommand

1. Add a `Commands::Foo { … }` variant in `crates/scriber-cli/src/cli_args.rs` and a dispatch arm in `crates/scriber-cli/src/main.rs`.
2. Create `crates/scriber-cli/src/commands/foo.rs` (or `foo/mod.rs`) with `pub fn run(...) -> anyhow::Result<()>` and register it in `crates/scriber-cli/src/commands/mod.rs`.
3. If the command reads aggregated data, add a query method to `crates/scriber/src/index/queries/` and an `--no-index` fallback that uses `parser::parse_session` over `SessionStore::all_session_files`.
4. Support `--json` output for machine-readable results. For human output use `ui::SmartTable`, `ui::Col`, `ui::SmartCell`, and the semantic palette helpers — **never** call `owo-colors` directly from a command module.
5. Add an end-to-end case to `crates/scriber-cli/tests/cli_tests/` covering both the indexed path and (if applicable) the `--no-index` fallback, plus JSON output shape.

## Conventions

- Conventional Commits (`feat(scope):`, `fix(scope):`, `test:`, `refactor:`). Recent commits in `git log` are the authoritative style guide.
- Two-space indent for Nix (`nixfmt`); `rustfmt` defaults for Rust. `nix fmt` runs both.
- `clippy -D warnings` is enforced — no new clippy lints in CI.
- `AGENTS.md` is a symlink to `CLAUDE.md` (so Codex/other agents read the same guide) — edit `CLAUDE.md`, never `AGENTS.md` directly.
