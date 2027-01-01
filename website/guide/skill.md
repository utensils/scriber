# Agent Skill

scriber ships an [agent skill](https://docs.anthropic.com/en/docs/claude-code/skills) that lets
Claude Code, OpenAI Codex, Antigravity, Cursor, Goose, Pi, OMP, OpenCode, Copilot, OpenClaw,
Qwen Code, Droid, Cline, Roo, Kilo, Continue, Vibe, and Kiro run scriber commands on your behalf
without extra setup. Install or update it with [`scriber skills`](/commands/skills).

## What is a skill?

A skill is a `SKILL.md` file that teaches coding agents how to use a tool. When the skill is
loaded, the agent knows every subcommand, flag, and JSON output shape for scriber. It can answer
questions like "which project cost the most this week?" or "find sessions where I worked on the auth
middleware" by running the right `scriber` command and interpreting the result.

## Installing and updating the skill

The easiest way is the built-in [`skills`](/commands/skills) command, which
generates the skill from the live CLI (so it never drifts) and installs or
updates it in place for your installed harnesses:

```bash
scriber skills --global                                  # auto-detect every installed harness under ~/
scriber skills --global --dry-run                        # preview without writing
scriber skills --global --target claude-code,codex,goose # explicit harnesses
scriber skills                                           # install in the current project (auto --global in $HOME)
```

Unmodified scriber-managed skill files embed a SHA-256 fingerprint, so re-running
`scriber skills --global` after an upgrade updates them automatically **without
needing `--force`**. Any file with local customizations is protected unless you
explicitly pass `--force`.

Upgrading from `claudex`? `scriber skills` automatically removes legacy
`claudex` skill directories (and replaces any `<!-- claudex:start -->` block in
`AGENTS.md`) for the target harnesses you install so agents never load both
skills side by side.

### Manual install

If you'd rather not run scriber, fetch the committed skill directly:

```bash
mkdir -p ~/.claude/skills/scriber
curl -sL https://raw.githubusercontent.com/utensils/scriber/main/.claude/skills/scriber/SKILL.md \
  -o ~/.claude/skills/scriber/SKILL.md
```

Use `.claude/skills/scriber/` (no `~`) instead for a project-local skill.

## Using the skill

Once installed, you can invoke it directly:

```
/scriber projects --worktrees
/scriber search "schema migration"
/scriber cost --by model --project myrepo
```

Or just ask naturally — your agent will invoke the skill automatically when your question is about
session history, costs, or tool usage:

> "How much have I spent on the utensils project this week?"
> "Find all sessions where I worked on the auth middleware."
> "What are my most-used tools across all projects?"

## For agents (openclaw and others)

The skill is designed so autonomous agents can extract structured data reliably. Every subcommand
that produces output supports `--json`, and the skill documents the exact JSON shape for each
command. Agents should:

1. Run `scriber <subcommand> --json` to get machine-readable output.
2. Pipe to `jq` (or parse in-process) for the specific field they need.
3. Never rely on the human-readable table output — column widths and formatting are
   terminal-dependent.

Example agent pattern — find the most expensive project:

```bash
scriber cost --json | jq 'max_by(.cost_usd) | {project, cost_usd}'
```

## Keeping the skill up to date

After upgrading `scriber`, refresh all your detected harnesses in one command (no `--force` needed):

```bash
scriber skills --global
```

## Skill source

The canonical skill lives at
[`.claude/skills/scriber/SKILL.md`](https://github.com/utensils/scriber/blob/main/.claude/skills/scriber/SKILL.md)
in the repository.
