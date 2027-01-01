//! Shared command-line filtering: the cross-cutting `--provider/--model/
//! --since/--until/--on-disk-only` flags every reporting command accepts,
//! resolved into a [`ResolvedFilter`] that the index queries (and the
//! `--no-index` fallback) apply uniformly.

use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, Subcommand, ValueEnum};
pub use scriber::filter::ResolvedFilter;
use scriber::filter::{ProviderKind, parse_when};

/// Provider selector accepted on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ProviderArg {
    Claude,
    Codex,
    Copilot,
    #[value(name = "copilot-vscode")]
    CopilotVscode,
    #[value(name = "openclaw")]
    OpenClaw,
    Pi,
    Omp,
    Gemini,
    #[value(name = "opencode")]
    OpenCode,
    Cline,
    Roo,
    Antigravity,
    Cursor,
    Goose,
    Zed,
    Kilo,
    Droid,
    Kiro,
    Vibe,
    Crush,
    #[value(name = "openhands")]
    OpenHands,
    Qwen,
    Continue,
    Aider,
}

impl From<ProviderArg> for ProviderKind {
    fn from(provider: ProviderArg) -> Self {
        match provider {
            ProviderArg::Claude => ProviderKind::Claude,
            ProviderArg::Codex => ProviderKind::Codex,
            ProviderArg::Copilot => ProviderKind::Copilot,
            ProviderArg::CopilotVscode => ProviderKind::CopilotVscode,
            ProviderArg::OpenClaw => ProviderKind::OpenClaw,
            ProviderArg::Pi => ProviderKind::Pi,
            ProviderArg::Omp => ProviderKind::Omp,
            ProviderArg::Gemini => ProviderKind::Gemini,
            ProviderArg::OpenCode => ProviderKind::OpenCode,
            ProviderArg::Cline => ProviderKind::Cline,
            ProviderArg::Roo => ProviderKind::Roo,
            ProviderArg::Antigravity => ProviderKind::Antigravity,
            ProviderArg::Cursor => ProviderKind::Cursor,
            ProviderArg::Goose => ProviderKind::Goose,
            ProviderArg::Zed => ProviderKind::Zed,
            ProviderArg::Kilo => ProviderKind::Kilo,
            ProviderArg::Droid => ProviderKind::Droid,
            ProviderArg::Kiro => ProviderKind::Kiro,
            ProviderArg::Vibe => ProviderKind::Vibe,
            ProviderArg::Crush => ProviderKind::Crush,
            ProviderArg::OpenHands => ProviderKind::OpenHands,
            ProviderArg::Qwen => ProviderKind::Qwen,
            ProviderArg::Continue => ProviderKind::Continue,
            ProviderArg::Aider => ProviderKind::Aider,
        }
    }
}

/// Transport mode selector for `scriber sync --remote`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RemoteModeArg {
    /// Mirror narrow transcript files via SSH/rsync and parse locally (default; zero remote install).
    Transcripts,
    /// Pull and merge the remote host's `~/.scriber/index.db`.
    Index,
}

impl From<RemoteModeArg> for scriber::remote::RemoteSyncMode {
    fn from(mode: RemoteModeArg) -> Self {
        match mode {
            RemoteModeArg::Transcripts => scriber::remote::RemoteSyncMode::Transcripts,
            RemoteModeArg::Index => scriber::remote::RemoteSyncMode::Index,
        }
    }
}

/// Cross-cutting filter flags shared by every reporting command. Flattened into
/// each command alongside its own options (`--project`, `--limit`, …).
#[derive(Args, Clone, Debug, Default)]
#[command(next_help_heading = "Filters")]
pub struct FilterArgs {
    /// Restrict to one or more providers (comma-separated; e.g. claude,codex,antigravity)
    #[arg(
        long,
        value_enum,
        value_delimiter = ',',
        hide_possible_values = true,
        value_name = "PROVIDER"
    )]
    pub provider: Vec<ProviderArg>,
    /// Restrict to one or more hosts (repeatable or comma-separated, e.g. `hal9000`, `local`)
    #[arg(long, value_delimiter = ',')]
    pub host: Vec<String>,
    /// Only sessions whose model matches this substring (e.g. `opus`, `gpt-5`)
    #[arg(long)]
    pub model: Option<String>,
    /// Only sessions at/after this time (`YYYY-MM-DD`, RFC3339, `today`, `yesterday`, `mtd`, `12h`, `7d`, `2w`, `1mo`)
    #[arg(long, value_parser = validate_when_arg)]
    pub since: Option<String>,
    /// Only sessions at/before this time (same formats as `--since`)
    #[arg(long, value_parser = validate_when_arg)]
    pub until: Option<String>,
    /// Exclude sessions whose source file was archived or deleted from disk
    #[arg(long)]
    pub on_disk_only: bool,
}

impl FilterArgs {
    pub fn resolve(&self) -> Result<ResolvedFilter> {
        let mut providers: Vec<String> = self
            .provider
            .iter()
            .map(|p| ProviderKind::from(*p).id().to_string())
            .collect();
        providers.sort();
        providers.dedup();
        let mut hosts = Vec::with_capacity(self.host.len());
        for raw in &self.host {
            hosts.push(scriber::normalize_host_name(raw)?);
        }
        hosts.sort();
        hosts.dedup();
        Ok(ResolvedFilter {
            providers,
            hosts,
            model: self.model.clone(),
            since_ms: self
                .since
                .as_deref()
                .map(|s| parse_when(s, false))
                .transpose()?,
            until_ms: self
                .until
                .as_deref()
                .map(|s| parse_when(s, true))
                .transpose()?,
            on_disk_only: self.on_disk_only,
        })
    }
}

// --- `scriber skills` ---

/// Legacy compatibility subcommands (`scriber skills install` / `generate`).
/// Primary UX is bare `scriber skills [OPTIONS]`.
#[derive(Subcommand, Debug)]
pub enum SkillCommand {
    /// Deprecated alias: write skill files to a staging directory (default ./scriber-skills)
    #[command(hide = true, after_long_help = crate::cli_help::SKILLS_GENERATE_EXAMPLES)]
    Generate(SkillArgs),
    /// Alias for bare `scriber skills`: install or update skill files
    #[command(hide = true, after_long_help = crate::cli_help::SKILLS_INSTALL_EXAMPLES)]
    Install(SkillArgs),
}

/// Options for `scriber skills` (and compatibility aliases `install`/`generate`).
#[derive(Args, Debug, Clone)]
pub struct SkillArgs {
    /// Harness target(s) to install for (default: `auto` — installed harnesses in --global mode, portable core + detected dirs in projects).
    #[arg(long, value_enum, value_delimiter = ',', default_value = "auto")]
    pub target: Vec<SkillTarget>,
    /// Stage or install into this base directory instead of the current project or ~/.
    #[arg(long)]
    pub dir: Option<PathBuf>,
    /// Install to user-level config (~/) instead of the current project (automatic when run from $HOME).
    #[arg(long)]
    pub global: bool,
    /// Preview files that would be created, updated, or removed without writing to disk.
    #[arg(long)]
    pub dry_run: bool,
    /// Overwrite files even if they contain local user customizations.
    #[arg(long)]
    pub force: bool,
    /// Output the summary as JSON.
    #[arg(long)]
    pub json: bool,
}

/// Harness flavor a skill is written for.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillTarget {
    /// Auto-detect installed harnesses (--global) or portable project targets + existing harness dirs
    Auto,
    /// Claude Code — `.claude/skills/scriber/SKILL.md`
    ClaudeCode,
    /// Shared Agent Skills directory — `.agents/skills/scriber/SKILL.md`
    Agents,
    /// OpenAI Codex — `.codex/skills/scriber/SKILL.md`
    Codex,
    /// Antigravity / Gemini CLI — `.gemini/skills/scriber/SKILL.md`
    #[value(alias = "gemini")]
    Antigravity,
    /// OpenCode — `.opencode/skills/scriber/SKILL.md` (`~/.config/opencode/skills/` with `--global`)
    #[value(name = "opencode")]
    OpenCode,
    /// GitHub Copilot — `.github/skills/scriber/SKILL.md` (`~/.copilot/skills/` with `--global`)
    Copilot,
    /// Cursor — `.cursor/skills/scriber/SKILL.md`
    Cursor,
    /// OMP — `.omp/agent/skills/scriber/SKILL.md`
    Omp,
    /// Pi — `.pi/skills/scriber/SKILL.md` (`~/.pi/agent/skills/` with `--global`)
    Pi,
    /// OpenClaw — `skills/scriber/SKILL.md` (`$OPENCLAW_STATE_DIR` or `~/.openclaw/skills/` with `--global`)
    #[value(name = "openclaw")]
    OpenClaw,
    /// Goose — `.goose/skills/scriber/SKILL.md` (`~/.config/goose/skills/` with `--global`)
    Goose,
    /// Qwen Code — `.qwen/skills/scriber/SKILL.md`
    Qwen,
    /// Factory Droid — `.factory/skills/scriber/SKILL.md`
    Droid,
    /// Cline — `.cline/skills/scriber/SKILL.md`
    Cline,
    /// Roo Code — `.roo/skills/scriber/SKILL.md`
    Roo,
    /// Kilo Code — `.kilocode/skills/scriber/SKILL.md`
    Kilo,
    /// Continue — `.continue/skills/scriber/SKILL.md`
    Continue,
    /// Mistral Vibe — `.vibe/skills/scriber/SKILL.md`
    Vibe,
    /// Kiro — `.kiro/skills/scriber/SKILL.md`
    Kiro,
    /// Idempotent block spliced into `AGENTS.md` (`~/.codex/AGENTS.md` with `--global`)
    AgentsMd,
    /// Claude Code plugin — `.claude-plugin/plugin.json` + skill
    Plugin,
    /// Install for all supported harnesses + `AGENTS.md`
    All,
}

pub fn validate_when_arg(value: &str) -> std::result::Result<String, String> {
    parse_when(value, false)
        .map(|_| value.to_string())
        .map_err(|_| format!("invalid date/time '{value}'"))
}
