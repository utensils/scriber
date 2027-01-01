# Index schema

The SQLite index at `~/.scriber/index.db`. **Schema version: 15.**

::: warning Not a stable surface
Table and column names may change between releases. Use `scriber <cmd> --json`
for automation. This page is for curiosity and debugging.
:::

## `meta`

Single-row key/value scratchpad.

| Column  | Type    | Notes                                          |
| ------- | ------- | ---------------------------------------------- |
| `key`   | TEXT PK | e.g. `schema_version`, `last_sync:<provider>`. |
| `value` | TEXT    | Stringified value.                             |

`schema_version` drives the forward-only migration ladder; `last_sync:<id>` and
`sessions_root:<id>` track each provider's incremental sync independently;
`pricing_revision` records the rate-card version this index was last priced at
(drives the automatic one-off reprice — see [Pricing](/reference/pricing#repricing-existing-data)).

## `sessions`

One row per transcript file, across every provider. Codex uses its own rollout
UUID as `source_key`; archive/compression moves update the existing row.
Legacy copies retain all physical rows and derived data. `superseded_by` points
to the most complete indexed token snapshot; standard reports exclude aliases.
For direct SQL totals, add `sessions.superseded_by IS NULL` when joining usage.
Fork ancestry does not merge Codex billing identities.

| Column                                                       | Type              | Notes                                                                                                                                                                                                                                                                           |
| ------------------------------------------------------------ | ----------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `id`                                                         | INTEGER PK        | Surrogate key.                                                                                                                                                                                                                                                                  |
| `project_name`                                               | TEXT              | Decoded project name, with `(worktree)` for worktree sessions.                                                                                                                                                                                                                  |
| `file_path`                                                  | TEXT UNIQUE       | Absolute path to the transcript.                                                                                                                                                                                                                                                |
| `file_size`                                                  | INTEGER           | Bytes. Part of the incremental-sync key.                                                                                                                                                                                                                                        |
| `file_mtime`                                                 | INTEGER           | Unix seconds. Part of the sync key.                                                                                                                                                                                                                                             |
| `session_id`                                                 | TEXT              | Session id from the provider.                                                                                                                                                                                                                                                   |
| `parent_session_id`                                          | TEXT              | Set for Claude subagent transcripts (roll up to parent).                                                                                                                                                                                                                        |
| `first_timestamp`                                            | INTEGER           | Unix ms.                                                                                                                                                                                                                                                                        |
| `last_timestamp`                                             | INTEGER           | Unix ms.                                                                                                                                                                                                                                                                        |
| `duration_ms`                                                | INTEGER           | Last minus first.                                                                                                                                                                                                                                                               |
| `message_count`                                              | INTEGER           | User + assistant.                                                                                                                                                                                                                                                               |
| `model`                                                      | TEXT              | Sole model tag, or `mixed` when a session switched models.                                                                                                                                                                                                                      |
| `indexed_at`                                                 | INTEGER           | Unix seconds.                                                                                                                                                                                                                                                                   |
| `provider`                                                   | TEXT              | One of the 24 supported harnesses (`claude`, `codex`, `copilot`, `copilot-vscode`, `pi`, `omp`, `gemini`, `opencode`, `cline`, `roo`, `openclaw`, `antigravity`, `cursor`, `goose`, `zed`, `kilo`, `droid`, `kiro`, `vibe`, `crush`, `openhands`, `qwen`, `continue`, `aider`). |
| `present_on_disk`                                            | INTEGER           | `1` if the source file still exists, `0` if retained-after-delete.                                                                                                                                                                                                              |
| `archived_at`                                                | INTEGER           | Unix seconds when the file was archived/removed (NULL if live).                                                                                                                                                                                                                 |
| `last_seen`                                                  | INTEGER           | Unix seconds of the last sync that observed the file.                                                                                                                                                                                                                           |
| `extras`                                                     | TEXT              | Provider-specific metadata as a JSON object (cli_version, git, …).                                                                                                                                                                                                              |
| `source_key`                                                 | TEXT              | Provider-scoped logical source id; OpenClaw uses this to de-duplicate trajectory-only rows with later transcripts.                                                                                                                                                              |
| `raw_cwd`                                                    | TEXT              | Original working directory recorded in the transcript before canonical repo resolution.                                                                                                                                                                                         |
| `worktree_name`                                              | TEXT              | Linked or ephemeral git worktree name (NULL for main checkouts).                                                                                                                                                                                                                |
| `repo_remote`                                                | TEXT              | Normalized git `origin` remote (`owner/repo`) when available.                                                                                                                                                                                                                   |
| `base_project_name`                                          | TEXT              | Pre-override canonical project path when a `config.json` `projects` override is active (NULL otherwise), allowing overrides to be retargeted or removed losslessly.                                                                                                             |
| `cache_write_backfill_fp`                                    | TEXT              | Last `(size, mtime)` fingerprint attempted for legacy cache-write coverage backfill.                                                                                                                                                                                            |
| `host`                                                       | TEXT              | Host label (`''` sentinel for local machine, resolved to `local_host` at query time; remote host label such as `hal9000` or `plato`).                                                                                                                                           |
| `superseded_by`                                              | INTEGER           | Points to the canonical `sessions.id` when an older/smaller copy of a Codex rollout or a cross-source/multi-host duplicate transcript is superseded (NULL for active rows).                                                                                                     |
| `is_usage_primary`                                           | INTEGER           | `1` for every active non-Codex row and the primary copy of each Codex rollout; `0` for superseded or duplicate-rank copies.                                                                                                                                                     |
| `logical_session_key`                                        | TEXT              | Precomputed provider-scoped logical key (`provider\x1f<parent_or_session_or_path>`), trigger-maintained (`trg_sessions_lsk_*`).                                                                                                                                                 |
| `total_cost_usd`, `total_*_tokens`, `cw_*`, `models_summary` | REAL / INT / TEXT | Trigger-maintained per-session rollups (`trg_tu_ai`/`au`/`ad`) backed by `token_usage`, verifiable with `sync --status --deep` and repairable non-destructively with `sync --repair-rollups`.                                                                                   |

Indexes: `idx_sessions_project`, `idx_sessions_timestamp`, `idx_sessions_parent`,
`idx_sessions_session_id`, `idx_sessions_present`, `idx_sessions_source`,
`idx_sessions_host_provider`, `idx_sessions_active_primary`, `idx_sessions_active_ts`,
`idx_sessions_active_sid`, `idx_sessions_active_provider_ts`,
`idx_sessions_activity_ts`, `idx_sessions_active_activity`.

## `token_usage`

One row per `(session, model)` pair. A session that switched models has
multiple rows.

| Column                                                                        | Notes                                                                                                                                       |
| ----------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------- |
| `session_id`                                                                  | FK → `sessions.id` (ON DELETE CASCADE).                                                                                                     |
| `model`                                                                       | Model tag.                                                                                                                                  |
| `assistant_message_count`                                                     | Assistant messages contributing to the row.                                                                                                 |
| `input_tokens`, `output_tokens`, `cache_creation_tokens`, `cache_read_tokens` | Four counters.                                                                                                                              |
| `cost_usd`                                                                    | Pre-computed cost for this row.                                                                                                             |
| `cost_source`                                                                 | `computed` (priced from the tier table) or `provider` (a provider-reported cost, e.g. Pi/OpenClaw). Repricing only touches `computed` rows. |
| `inference_geo`                                                               | Distinct reported regions for the row, joined with ASCII Unit Separator (`\u001f`) in the raw DB value.                                     |
| `speed`                                                                       | Average tokens/sec for the session-model row, if reported.                                                                                  |
| `service_tier`                                                                | Distinct reported service tiers for the row, joined with ASCII Unit Separator (`\u001f`) in the raw DB value.                               |
| `iterations`                                                                  | Count of messages contributing to the row.                                                                                                  |
| `cache_write_reported`, `cache_write_unreported`                              | Nullable legacy cache-write coverage counters (`NULL` preserves unknown coverage on retained rows).                                         |

`fast_usage` is nullable JSON containing the four token counters explicitly
recorded as Claude fast usage. Repricing uses it to preserve mixed-speed costs.

Indexes: `idx_token_usage_covering`, `idx_token_usage_cost_source`, `idx_token_usage_model_session`.

## `tool_calls`

One row per `(session, tool_name)` pair.

| Column       | Notes                                                     |
| ------------ | --------------------------------------------------------- |
| `session_id` | FK.                                                       |
| `tool_name`  | Tool name as reported (e.g. `Edit`, `Bash`, `mcp__*__*`). |
| `count`      | Invocations.                                              |

Index: `idx_tool_calls_session_covering`.

## `turn_durations`

One row per turn.

| Column          | Notes                                            |
| --------------- | ------------------------------------------------ |
| `session_rowid` | FK.                                              |
| `turn_number`   | 1-based.                                         |
| `duration_ms`   | Wall-clock from user message to assistant reply. |
| `timestamp`     | ISO-8601 string of the user message.             |

Indexes: `idx_turn_durations_session_covering`, `idx_turn_durations_duration`.

## `pr_links`

One row per PR URL detected in the session.

| Column          | Notes                  |
| --------------- | ---------------------- |
| `session_rowid` | FK.                    |
| `pr_number`     | Parsed from URL.       |
| `pr_url`        | Full URL.              |
| `pr_repository` | `owner/repo`.          |
| `timestamp`     | When the URL appeared. |

Indexes: `idx_pr_links_session_covering`, `idx_pr_links_url`.

## `file_modifications`

One row per file edit event.

| Column               | Notes                                           |
| -------------------- | ----------------------------------------------- |
| `session_rowid`      | FK.                                             |
| `file_path`          | As recorded.                                    |
| `is_snapshot_update` | 1 for standard Edit/Write; 0 for special cases. |

Indexes: `idx_file_mods_session_covering`, `idx_file_mods_path`.

## `thinking_usage`

| Column            | Notes                              |
| ----------------- | ---------------------------------- |
| `session_rowid`   | FK.                                |
| `thinking_blocks` | Count of extended-thinking blocks. |
| `thinking_tokens` | Token count, if available.         |

## `stop_reasons`

| Column          | Notes                                      |
| --------------- | ------------------------------------------ |
| `session_rowid` | FK.                                        |
| `stop_reason`   | `end_turn`, `tool_use`, `max_tokens`, etc. |
| `count`         | Number of messages with this reason.       |

## `attachments`

| Column          | Notes        |
| --------------- | ------------ |
| `session_rowid` | FK.          |
| `filename`      | As attached. |
| `mime_type`     | If recorded. |

## `permission_changes`

| Column          | Notes                          |
| --------------- | ------------------------------ |
| `session_rowid` | FK.                            |
| `mode`          | Permission mode switched into. |
| `timestamp`     | ISO-8601.                      |

## `messages`

Zstd-compressed user and assistant messages referenced by `messages_fts`.

| Column         | Type       | Notes                                         |
| -------------- | ---------- | --------------------------------------------- |
| `id`           | INTEGER PK | Shared rowid with `messages_fts`.             |
| `session_id`   | INTEGER    | FK → `sessions.id` (ON DELETE CASCADE).       |
| `message_type` | INTEGER    | `0` = user, `1` = assistant.                  |
| `timestamp`    | INTEGER    | Unix ms (nullable).                           |
| `content_zstd` | BLOB       | Zstd-compressed UTF-8 message text (level 3). |

Index: `idx_messages_session`. Trigger: `trg_messages_ad` deletes the matching
`messages_fts` posting on `DELETE` (including `ON DELETE CASCADE`).

## `messages_fts` (virtual)

Contentless FTS5 virtual table over every user + assistant message (`rowid`
matches `messages.id`).

```sql
CREATE VIRTUAL TABLE messages_fts USING fts5(
    content,
    content = '',
    contentless_delete = 1,
    tokenize = 'porter unicode61'
);
```

Used by [`search`](/commands/search). Storing compressed text in `messages`
with a contentless FTS5 index cuts multi-GB index size by ~40% while keeping
the `porter` stemmer (`migrat` matches `migration`, `migrated`, `migrates`).

### Read vs. write trade-off

Schema v15 is intentionally read-optimized: targeted covering and composite
indexes plus trigger-maintained per-session rollups (`trg_tu_ai` incremental
insert, `trg_tu_au`/`trg_tu_ad` update/delete) add ~32%–45% bulk cold-ingest
overhead (52 ms → 69 ms on 500 3-model sessions) and ~1.6% live-page growth on
existing multi-GB indexes in exchange for eliminating `token_usage` joins on
hot dashboard, project, cost, and summary reports (up to 10× faster dashboards
and 2.35× faster across the 22-command report suite).

## Migration strategy

Migrations are **forward-only and non-destructive**. Bumping `SCHEMA_VERSION`
runs a migration ladder of guarded `ALTER TABLE ADD COLUMN` steps — it never
drops tables, because the index retains sessions that have left disk and those
rows can't be rebuilt. Add a column to the `CREATE TABLE IF NOT EXISTS` block
**and** an additive migration step, then bump the version. The only destructive
path is `scriber sync --rebuild`.

Cost values are versioned separately by `pricing_revision`: when the rate card
(`ModelPricing::for_model`) changes, that constant is bumped and the next open
reprices every `cost_source = 'computed'` row in place — non-destructively, so
retained/archived rows are corrected too. See
[Pricing → Repricing](/reference/pricing#repricing-existing-data).
