# `scriber sync`

Manage the SQLite index, sync remote hosts over SSH, and inspect host/provider health.

## Usage

```bash
scriber sync [OPTIONS]
```

## Options

- _(no flags)_ — incremental sync across all enabled local providers, plus any `auto_sync: true` remotes configured in `~/.scriber/remotes.json`
- `--remote <SSH_HOST[,SSH_HOST...]>` — sync one or more remote hosts over SSH (repeatable or comma-separated; use `all` for every host in `remotes.json`)
- `--remote-mode <transcripts|index>` — transport mode for `--remote`: `transcripts` (default; mirrors narrow transcript files via SSH/`rsync` with zero remote install) or `index` (pulls and merges remote `~/.scriber/index.db`)
- `--local-only` — sync only local providers and skip `auto_sync` remotes
- `--status` — **read-only** index database path/size summary, retention totals, per-host status table, and per-provider health table (never triggers a sync)
- `--deep` — parse every discovered transcript across providers, count parse failures, and verify all 11 materialized session rollup columns against `token_usage` (`rollup_drift_sessions`)
- `--repair-rollups` — non-destructively recompute materialized `sessions` token/cost/coverage/model rollups, `logical_session_key`, and `is_usage_primary` from `token_usage` and refresh triggers without deleting retained off-disk history
- `--prune <DAYS>` — delete retained off-disk sessions older than `<DAYS>` days
- `--merge <PATH>` — merge sessions, derived analytics, compressed messages, and FTS5 postings from another `scriber`/`claudex` `index.db` (opened strictly read-only; deduplicates and keeps richer copies; supports legacy v5–v8 databases too)
- `--merge-host <HOST>` — attribute local rows in `--merge <PATH>` to `<HOST>`
- `--reassign-host <HOST>` + `--path-prefix <PREFIX>` — reassign `sessions.host` for previously imported sessions under `<PREFIX>` (exact directory boundary match; refuses active local `config.json` `session_dirs`)
- `--vacuum` — run SQLite `VACUUM` after maintenance
- `--rebuild` — rebuild the local host (or `--remote <HOST>`) from scratch; combine with `--all-hosts` to wipe every host
- `--json` — emit structured JSON
- Shared filters: `--provider`, `--host`, `--model`, `--since`, `--until`, `--on-disk-only`

## Multi-Host Configuration (`~/.scriber/remotes.json`)

Configure remote hosts in `~/.scriber/remotes.json` (or `$SCRIBER_REMOTES_CONFIG` / `--remotes-config FILE`) so bare `scriber sync` keeps every host up to date. Optional fields include `sudo_user` (runs remote probe, `rsync`, and SQLite snapshots via non-interactive `sudo -n -u <user> -H` for service accounts), `remote_home` (explicit absolute base directory override), and `extra_dirs` (`$HOME`-relative, `~/...`, or absolute `/...` paths keyed by provider ID):

```json
{
  "local_host": "halcyon",
  "remotes": {
    "hal9000": { "ssh": "hal9000", "auto_sync": true },
    "plato": { "ssh": "plato", "auto_sync": true },
    "loader-dev": {
      "ssh": "loader-dev",
      "sudo_user": "omp-factory",
      "extra_dirs": {
        "omp": [".omp/agent/sessions-factory"],
        "antigravity": [".omp/antigravity-cli/gemini/<profile>/antigravity-cli"]
      },
      "auto_sync": true
    }
  }
}
```

### Automatic Cross-Source Deduplication

When the same session appears in both a historical manual import (such as `~/.scriber/sources/...`) and a live remote mirror or copied worktree, scriber automatically deduplicates copies non-destructively via `superseded_by` — verifying matching start times, token/tool-call monotonicity, and message-hash subset equivalence so diverged branches are preserved while keeping the authoritative copy active and preventing double-counting.

> **Note on `sudo_user` / `remote_home`:** Adding or changing `sudo_user` or `remote_home` on an already-synced host changes its remote identity (`machine_id|user|home`). Use a distinct host label (e.g. `loader-dev-factory`) when syncing multiple accounts on the same machine so their session sets never collide.

## Examples

```bash
scriber sync
scriber sync --local-only
scriber sync --remote hal9000
scriber sync --remote hal9000,plato
scriber sync --remote all
scriber sync --status
scriber sync --status --deep --json
scriber sync --repair-rollups
scriber sync --merge /path/to/other-machine/index.db --merge-host hal9000
scriber sync --reassign-host hal9000 --path-prefix ~/.scriber/sources/hal9000-codex
scriber sync --prune 180 --vacuum
scriber sync --rebuild
```
