# `scriber skills`

Install or update the `scriber` agent skill so coding-agent harnesses know every command, flag, and JSON output shape out of the box.

## Usage

```bash
scriber skills [OPTIONS]
```

## Smart defaults & managed updates

- **Single command**: Run `scriber skills` in a project or `scriber skills --global` for user-level config. (Running bare `scriber skills` from `$HOME` automatically switches to `--global` so project-shaped files are never dropped into `~`.)
- **Auto-detection (`--target auto`, default)**:
  - With `--global`, detects every installed harness config directory under `~/` and installs only for those harnesses (falling back to `claude-code` + `agents` on a fresh machine).
  - In a project directory, installs the portable core targets plus any additional harness directory already present in the repo (for Copilot, checks `.github/copilot-instructions.md`, `.github/skills`, or `.github/instructions` rather than bare `.github`).
- **No `--force` needed for updates**: Generated `SKILL.md` files embed a managed SHA-256 comment (`<!-- scriber:managed sha256:... -->`) and `plugin.json` embeds a `"_scriber_managed"` field. Future runs update unmodified scriber-managed files automatically without `--force`, while refusing to overwrite locally customized files unless `--force` is passed.
- **Symlink deduplication**: If two harness skill directories point to the same physical path (for example `~/.codex/skills/scriber` symlinked to `~/.agents/skills/scriber`), scriber writes it once.
- **Legacy cleanup**: Automatically removes legacy `claudex` skill directories (only for targets whose `scriber` skill succeeded; `--global --target agents` also cleans `~/.codex/skills/claudex` unless `codex` failed, and any `claudex` symlink still referenced by an active `scriber` skill is preserved) and replaces `<!-- claudex:start -->` blocks in `AGENTS.md`.
- **Compatibility aliases**: Hidden `scriber skills install` and deprecated `scriber skills generate` subcommands remain accepted for existing scripts.

## Targets (`--target`)

| Target                         | Project Path                         | Global Path (`--global`)                                                |
| ------------------------------ | ------------------------------------ | ----------------------------------------------------------------------- |
| `auto` (default)               | Portable core + detected repo dirs   | Every installed harness under `~/`                                      |
| `all`                          | All 20 concrete targets below        | All 20 concrete targets below                                           |
| `claude-code`                  | `.claude/skills/scriber/SKILL.md`    | `~/.claude/skills/scriber/SKILL.md`                                     |
| `agents`                       | `.agents/skills/scriber/SKILL.md`    | `~/.agents/skills/scriber/SKILL.md`                                     |
| `codex`                        | `.codex/skills/scriber/SKILL.md`     | `~/.codex/skills/scriber/SKILL.md` (distinct from `agents` since v0.24) |
| `antigravity` (alias `gemini`) | `.gemini/skills/scriber/SKILL.md`    | `~/.gemini/skills/scriber/SKILL.md`                                     |
| `opencode`                     | `.opencode/skills/scriber/SKILL.md`  | `~/.config/opencode/skills/scriber/SKILL.md`                            |
| `copilot`                      | `.github/skills/scriber/SKILL.md`    | `~/.copilot/skills/scriber/SKILL.md`                                    |
| `cursor`                       | `.cursor/skills/scriber/SKILL.md`    | `~/.cursor/skills/scriber/SKILL.md`                                     |
| `omp`                          | `.omp/agent/skills/scriber/SKILL.md` | `~/.omp/agent/skills/scriber/SKILL.md`                                  |
| `pi`                           | `.pi/skills/scriber/SKILL.md`        | `~/.pi/agent/skills/scriber/SKILL.md`                                   |
| `openclaw`                     | `skills/scriber/SKILL.md`            | `${OPENCLAW_STATE_DIR:-~/.openclaw}/skills/scriber/SKILL.md`            |
| `goose`                        | `.goose/skills/scriber/SKILL.md`     | `~/.config/goose/skills/scriber/SKILL.md`                               |
| `qwen`                         | `.qwen/skills/scriber/SKILL.md`      | `~/.qwen/skills/scriber/SKILL.md`                                       |
| `droid`                        | `.factory/skills/scriber/SKILL.md`   | `~/.factory/skills/scriber/SKILL.md`                                    |
| `cline`                        | `.cline/skills/scriber/SKILL.md`     | `~/.cline/skills/scriber/SKILL.md`                                      |
| `roo`                          | `.roo/skills/scriber/SKILL.md`       | `~/.roo/skills/scriber/SKILL.md`                                        |
| `kilo`                         | `.kilocode/skills/scriber/SKILL.md`  | `~/.kilocode/skills/scriber/SKILL.md`                                   |
| `continue`                     | `.continue/skills/scriber/SKILL.md`  | `~/.continue/skills/scriber/SKILL.md`                                   |
| `vibe`                         | `.vibe/skills/scriber/SKILL.md`      | `~/.vibe/skills/scriber/SKILL.md`                                       |
| `kiro`                         | `.kiro/skills/scriber/SKILL.md`      | `~/.kiro/skills/scriber/SKILL.md`                                       |
| `agents-md`                    | `AGENTS.md` (idempotent block)       | `~/.codex/AGENTS.md`                                                    |
| `plugin`                       | `scriber/.claude-plugin/plugin.json` | —                                                                       |

## Options

- `--target <TARGET[,TARGET...]>` — repeatable or comma-separated (default: `auto`)
- `--dir <DIR>` — install or stage into a custom base directory
- `--global` — install to user-level config (`~/...`) instead of the current project
- `--dry-run` — preview what would be created, updated, or removed without writing to disk
- `--force` — overwrite files even if they contain local user customizations
- `--json` — emit structured summary (`mode`, `global`, `dry_run`, `created`, `updated`, `unchanged`, `written`, plus `conflicts`, `errors`, and `removed` when non-empty)

## Examples

```bash
scriber skills                                           # install/update in current project (or --global in $HOME)
scriber skills --global                                  # auto-detect and update all installed user harnesses
scriber skills --global --dry-run                        # preview changes without writing
scriber skills --global --target claude-code,codex,goose # explicit harnesses
scriber skills --dir ./staging --target all              # stage every supported harness for review
```
