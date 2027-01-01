# `watch`

Tail Claude Code's debug log in real time with formatted output.

## Usage

```bash
scriber watch [--follow <path>] [--raw] [--budget <USD>] [--alert-threshold <PCT,...>] [--alert-cmd <CMD>] [--notify] [--check-alerts] [--alert-interval <SECS>] [--remotes] [--remote-interval <SECS>] [--sync-only] [--json]
```

## Flags

| Flag                          | Default                       | Description                                                                                            |
| ----------------------------- | ----------------------------- | ------------------------------------------------------------------------------------------------------ |
| `--follow <path>`             | `~/.scriber/debug/latest.log` | Tail this file instead.                                                                                |
| `--raw`                       | off                           | Disable formatting; emit raw log lines.                                                                |
| `--budget <USD>`              | `config.json`                 | Monthly budget target in USD for spend threshold alerts.                                               |
| `--alert-threshold <PCT,...>` | `75,90,100`                   | Comma-separated or repeatable budget percentage thresholds (each fires once per calendar month).       |
| `--alert-cmd <CMD>`           | off                           | Shell command run on threshold crossing (`SCRIBER_ALERT_*` environment variables populated).           |
| `--notify`                    | off                           | Send native desktop notifications (`osascript` on macOS, `notify-send` on Linux).                      |
| `--check-alerts`              | off                           | Evaluate monthly budget thresholds once and exit (ideal for cron/CI).                                  |
| `--alert-interval <SECS>`     | `300`                         | Seconds between background budget checks (and `--sync-only` local freshness checks).                   |
| `--remotes`                   | off                           | Periodically sync enabled SSH remotes from `remotes.json` while watching (or before `--check-alerts`). |
| `--remote-interval <SECS>`    | `900`                         | Seconds between background remote SSH sync runs when `--remotes` is set (minimum `30`).                |
| `--sync-only`                 | off                           | Run headless periodic local/remote sync and budget checks without tailing a debug log.                 |
| `--json`                      | off                           | Emit `--check-alerts` triggered/evaluated events as JSON.                                              |

## The two-terminal pattern

```bash
# Terminal 1 — starts watching
scriber watch

# Terminal 2 — starts Claude Code pointing at the same log
claude --debug-file ~/.scriber/debug/latest.log
```

**Claude Code does not write to `~/.scriber/debug/latest.log` on its own.**
You have to point it there with `--debug-file`.

Each new `claude` invocation truncates the file. `scriber watch` detects this
(size-shrink or inode change) and prints a banner so new sessions are obvious.

The directory is created on first run, so you can start `scriber watch` before
launching `claude`.

## Custom path

```bash
scriber watch --follow /tmp/my-session.log
claude        --debug-file /tmp/my-session.log
```

## Raw mode

```bash
scriber watch --raw
```

Passes log lines through unchanged. Useful when the formatter is hiding
something you need to debug.

## What gets formatted

- **Tool calls** — tool name + compact argument preview.
- **Session starts** — banner with timestamp.
- **Plain log lines** — passed through lightly.

## Relationship to the index

When tailing a log file without `--remotes` or budget alerts, `watch` reads the
log _file_ directly without updating `~/.scriber/index.db`. When `--remotes`,
`--sync-only`, or budget alerts are enabled, `watch` periodically refreshes
local providers and/or configured SSH remotes in `~/.scriber/index.db`.

## Headless multi-host sync daemon

```bash
# Keep local providers and configured SSH remotes fresh automatically
scriber watch --sync-only --remotes --remote-interval 900

# Combine with monthly budget alerts (syncs remotes before evaluating alerts)
scriber watch --sync-only --remotes --budget 250 --notify
```

Ideal for a macOS `LaunchAgent` or Linux `systemd --user` service so remote
hosts stay fresh in `~/.scriber/index.db` without manual `scriber sync` runs.

## Notes

- **Budget alert hooks:** Scriber populates `SCRIBER_ALERT_MONTH`, `SCRIBER_ALERT_THRESHOLD_PCT`, `SCRIBER_ALERT_USED_PCT`, `SCRIBER_ALERT_SPENT_USD`, `SCRIBER_ALERT_BUDGET_USD`, and `SCRIBER_ALERT_PROJECTED_USD` in the environment of `--alert-cmd` (or configure `watch_alerts` in `config.json`).
- **One-shot mode:** Use `scriber watch --check-alerts --remotes --json` in cron jobs or shell prompts.
- **Remote logs vs. remote index sync:** Log tailing (`--follow`) reads a local
  file (mount over SSHFS/NFS or run `scriber watch` on the remote host to tail a
  remote debug log). Pass `--remotes` to sync remote _sessions_ into
  `~/.scriber/index.db` over SSH from `remotes.json`.
- **Terminal width.** The formatter adapts to `COLUMNS`; long tool args wrap.
- **See also:** [Watch mode guide](/guide/watch) for the broader ergonomics.
