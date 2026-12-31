# What is scriber?

scriber is a Rust CLI, library, and MCP server that reads local session
transcripts from **24 coding agents** — **Claude Code**, **OpenAI Codex**,
**Antigravity**, **Cursor** (IDE & CLI), **GitHub Copilot CLI**, **VS Code
Copilot Chat**, **Goose**, **Zed**, **Pi**, **OMP**, **Gemini CLI**,
**OpenCode**, **Cline**, **Roo Code**, **Kilo Code**, **Factory Droid**,
**Kiro / Amazon Q**, **Mistral Vibe**, **Crush**, **OpenHands**, **OpenClaw**,
**Qwen Code**, **Continue**, and **Aider** — ingests them into a single
zstd-compressed SQLite + FTS5 index at `~/.scriber/index.db`, and exposes fast
reports as subcommands.

Each agent persists every conversation — every user message, every assistant
reply, every tool call, every token-usage block, every file edit, every PR link.
Those files are flat logs in several different formats, hard to query by hand.
scriber normalizes them into one store you can actually _ask questions of_,
across every provider.

## The shape of the tool

```
 ~/.claude/projects/**.jsonl       (Claude Code)        ┐
 ~/.codex/sessions|archived/**     (OpenAI Codex)       │
 ~/.gemini/antigravity*            (Antigravity)        │
 Cursor state.vscdb & ~/.cursor/*  (Cursor IDE & CLI)   ├─ 24 provider transcripts
 ~/.copilot / VS Code / Goose / Zed / Pi / OMP / ...    │
 ~/.qwen / ~/.continue / .aider.chat.history.md         ┘
         │
         ▼
 scriber sync --status  →  SQLite + FTS5 index (~/.scriber/index.db)
         │
         ▼
 scriber <subcommand>  →  table + palette on TTY, --json for pipelines
```

Every read command:

- Spans all 24 providers by default (every provider whose data root exists);
  narrow with the shared [filter flags](/guide/providers) (`--provider`,
  `--host`, `--model`, `--since`/`--until`, …).
- Supports `--json` to emit a stable, machine-readable shape (with a `provider`
  key on every row).
- Honors `--color auto|always|never` (and `NO_COLOR`) for color output.
- Uses the index by default (per-provider incremental sync, 5-minute staleness
  window).

The index is **additive**: sessions you archive or delete from disk are
retained. Most telemetry views (`scriber stats --files/--prs/--turns`,
`scriber cost --by model/provider/host`) are derived from the index; the
`--no-index` fallback (where offered) scans Claude transcripts directly. See
the [commands overview](/commands/) for the per-command breakdown.

## Who is it for?

You use one or more of the 24 supported coding agents and want to:

- Understand where your token spend is going (per-provider, per-project,
  per-session, per-model).
- Search across past conversations from every agent without grepping logs.
- See which files get modified the most across all your projects.
- Track how sessions turn into PRs.
- Measure turn latency (avg, p50, p95, max).
- Export a past session as Markdown or JSON.

If you've never run any of the supported agents locally, there's nothing for
scriber to read — the provider directories will be empty.

## What it isn't

- **Not a launcher for Claude Code.** You still start sessions with `claude`;
  scriber just reads what those sessions wrote.
- **Not a cloud service.** Everything stays local in `~/.scriber/index.db`.
  Optional multi-host sync runs directly over your own SSH connections
  (`scriber sync --remote <host>`).
- **Not authoritative pricing.** Costs are _approximate_ — they apply published
  Anthropic, OpenAI, Google Gemini, xAI Grok, and cloud-namespaced vendor rate
  cards to the token-usage blocks in each record (trusting provider-reported
  costs when present). See [Pricing model](/reference/pricing).

## Where to go next

- [Installation](/guide/installation) — Cargo, Nix flake, from source.
- [Quickstart](/guide/quickstart) — the five commands you'll run in the first
  minute.
- [How it works](/guide/architecture) — parser, store, index, and how fallbacks
  stay in sync.
- [Commands overview](/commands/) — every subcommand, with flags and examples.
