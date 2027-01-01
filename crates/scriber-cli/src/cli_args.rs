use std::str::FromStr;

use clap::builder::ValueHint;
use clap::{Parser, Subcommand, ValueEnum};

use scriber::plan::Plan;
use scriber_cli::cli::{FilterArgs, ProviderArg, RemoteModeArg, SkillArgs, SkillCommand};
use scriber_cli::cli_help;
use scriber_cli::commands::cost::CostGroupBy;
use scriber_cli::ui::ColorChoice;

#[derive(Parser)]
#[command(
    name = "scriber",
    about = "Query, search, and analyze coding agent sessions across 24 harnesses",
    version,
    after_long_help = cli_help::ROOT_EXAMPLES
)]
pub(crate) struct Cli {
    /// Control terminal color output [auto, always, never]
    #[arg(
        long,
        value_enum,
        hide_possible_values = true,
        default_value_t = ColorChoice::Auto,
        global = true,
        help_heading = "Global Options"
    )]
    pub(crate) color: ColorChoice,

    /// Show exact unrounded token counts instead of compact units (K/M/B)
    #[arg(long, global = true, help_heading = "Global Options")]
    pub(crate) exact: bool,

    /// Read source directories and project overrides from a JSON configuration file
    #[arg(
        long,
        global = true,
        value_name = "FILE",
        help_heading = "Global Options"
    )]
    pub(crate) config: Option<std::path::PathBuf>,

    /// Read remote host definitions from a JSON configuration file (default: ~/.scriber/remotes.json)
    #[arg(
        long,
        global = true,
        value_name = "FILE",
        help_heading = "Global Options"
    )]
    pub(crate) remotes_config: Option<std::path::PathBuf>,

    /// Add a transcript directory (repeatable, PROVIDER=PATH)
    #[arg(
        long,
        global = true,
        value_name = "PROVIDER=PATH",
        help_heading = "Global Options"
    )]
    pub(crate) session_dir: Vec<String>,

    #[command(subcommand)]
    pub(crate) command: Option<Commands>,
}

#[derive(Subcommand)]
pub(crate) enum Commands {
    /// Canonical project rollup across worktrees, subdirectories, and providers
    #[command(after_long_help = cli_help::PROJECTS_EXAMPLES)]
    Projects {
        /// Filter by project name, path, or git remote (substring match)
        #[arg(short, long)]
        project: Option<String>,
        /// Expand each canonical project to show individual worktrees and paths
        #[arg(long)]
        worktrees: bool,
        /// Maximum number of projects to show
        #[arg(short, long, default_value = "20", value_parser = parse_positive_limit)]
        limit: usize,
        /// Output as JSON
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        filter: FilterArgs,
    },
    /// Browse and filter coding sessions
    #[command(after_long_help = cli_help::SESSIONS_EXAMPLES)]
    Sessions {
        /// Filter by project name (substring match on path)
        #[arg(short, long)]
        project: Option<String>,
        /// Only show sessions that touched a matching file path
        #[arg(long)]
        file: Option<String>,
        /// Maximum number of results to show
        #[arg(short, long, default_value = "20", value_parser = parse_positive_limit)]
        limit: usize,
        /// Output as JSON
        #[arg(long)]
        json: bool,
        /// Skip index, scan Claude files directly
        #[arg(long)]
        no_index: bool,
        #[command(flatten)]
        filter: FilterArgs,
    },
    /// Inspect one session in full detail (tokens, models, tools, files, PRs, messages)
    #[command(after_long_help = cli_help::SHOW_EXAMPLES)]
    Show {
        /// Session ID prefix or project name to inspect
        selector: String,
        /// Filter candidate sessions by project name (substring match on path)
        #[arg(short, long)]
        project: Option<String>,
        /// Restrict candidate sessions to a specific provider
        #[arg(long, value_enum)]
        provider: Option<ProviderArg>,
        /// Restrict candidate sessions to a specific host (e.g. `hal9000` or `local`)
        #[arg(long)]
        host: Option<String>,
        /// Include full conversation messages from the compressed index
        #[arg(long)]
        messages: bool,
        /// Output as JSON
        #[arg(long)]
        json: bool,
        /// Skip index, scan Claude files directly
        #[arg(long)]
        no_index: bool,
    },
    /// Full-text search across all indexed session messages
    #[command(after_long_help = cli_help::SEARCH_EXAMPLES)]
    Search {
        /// Text to search for
        query: String,
        /// Filter by project name (substring match on path)
        #[arg(short, long)]
        project: Option<String>,
        /// Maximum number of matching messages to show
        #[arg(short, long, default_value = "20", value_parser = parse_positive_limit)]
        limit: usize,
        /// Output as JSON
        #[arg(long)]
        json: bool,
        /// Case-sensitive matching across all providers
        #[arg(long)]
        case_sensitive: bool,
        /// Only match user or assistant messages
        #[arg(long, value_parser = ["user", "assistant"])]
        role: Option<String>,
        /// Only sessions that used a matching tool name
        #[arg(long)]
        tool: Option<String>,
        /// Only sessions that touched a matching file path
        #[arg(long)]
        file: Option<String>,
        /// Only sessions linked to a matching PR URL, repository, or number
        #[arg(long)]
        pr: Option<String>,
        /// Include N neighboring messages before and after each indexed hit
        #[arg(long, default_value = "0")]
        context: usize,
        /// Skip index, scan Claude files directly
        #[arg(long)]
        no_index: bool,
        #[command(flatten)]
        filter: FilterArgs,
    },
    /// Spend, token, model, and monthly budget analytics
    #[command(after_long_help = cli_help::COST_EXAMPLES)]
    Cost {
        /// Filter by project name (substring match on path)
        #[arg(short, long)]
        project: Option<String>,
        /// Breakdown dimension
        #[arg(long, value_enum, default_value_t = CostGroupBy::Project)]
        by: CostGroupBy,
        /// Monthly budget pacing in USD (omit value to use monthly_budget_usd in config.json)
        #[arg(
            long,
            value_name = "USD",
            num_args = 0..=1,
            default_missing_value = "__config_budget__",
            value_parser = validate_budget_arg
        )]
        budget: Option<String>,
        /// Subscription plan (`api` or `flat-monthly:USD`, e.g. `flat-monthly:250`)
        #[arg(long, value_parser = Plan::from_str, default_value = "api")]
        plan: Plan,
        /// Maximum number of results to show
        #[arg(short, long, default_value = "20", value_parser = parse_positive_limit)]
        limit: usize,
        /// Output as JSON
        #[arg(long)]
        json: bool,
        /// Skip index, scan Claude files directly
        #[arg(long)]
        no_index: bool,
        #[command(flatten)]
        filter: FilterArgs,
    },
    /// Activity summary and telemetry (tools, files, PRs, turns, timeline, activity)
    #[command(after_long_help = cli_help::STATS_EXAMPLES)]
    Stats {
        /// Filter by project name (substring match on path)
        #[arg(short, long)]
        project: Option<String>,
        /// Show tool call frequency breakdown
        #[arg(long, conflicts_with_all = ["files", "prs", "turns", "timeline", "activity"])]
        tools: bool,
        /// Show most frequently modified files
        #[arg(long, conflicts_with_all = ["tools", "prs", "turns", "timeline", "activity"])]
        files: bool,
        /// Show sessions linked to GitHub pull requests
        #[arg(long, conflicts_with_all = ["tools", "files", "turns", "timeline", "activity"])]
        prs: bool,
        /// Show per-turn duration percentiles (avg, p50, p95, max)
        #[arg(long, conflicts_with_all = ["tools", "files", "prs", "timeline", "activity"])]
        turns: bool,
        /// Show daily usage trend (combine with --weekly for weekly buckets)
        #[arg(long, conflicts_with_all = ["tools", "files", "prs", "turns", "activity"])]
        timeline: bool,
        /// Group timeline buckets by week instead of day
        #[arg(long)]
        weekly: bool,
        /// Show recent sessions, PRs, hot files, and slowest projects
        #[arg(long, conflicts_with_all = ["tools", "files", "prs", "turns", "timeline"])]
        activity: bool,
        /// Break down --tools per session instead of aggregating
        #[arg(long)]
        per_session: bool,
        /// Normalize harness-specific tool names and stop reasons into canonical families
        #[arg(long)]
        canonical: bool,
        /// Substring filter on modified file paths (used with --files)
        #[arg(long)]
        path: Option<String>,
        /// Subscription plan for summary view (`api` or `flat-monthly:USD`)
        #[arg(long, value_parser = Plan::from_str, default_value = "api")]
        plan: Plan,
        /// Maximum number of results to show
        #[arg(short, long, default_value = "20", value_parser = parse_positive_limit)]
        limit: usize,
        /// Output as JSON
        #[arg(long)]
        json: bool,
        /// Skip index, scan Claude files directly
        #[arg(long)]
        no_index: bool,
        #[command(flatten)]
        filter: FilterArgs,
    },
    /// Export session transcripts to Markdown or JSON (including retained sessions)
    #[command(after_long_help = cli_help::EXPORT_EXAMPLES)]
    Export {
        /// Session ID prefix or project name to export
        selector: String,
        /// Output format: markdown or json
        #[arg(long, value_enum, default_value_t = ExportFormat::Markdown)]
        format: ExportFormat,
        /// Shorthand for `--format json`
        #[arg(long)]
        json: bool,
        /// Write output to a file instead of stdout
        #[arg(short, long, value_hint = ValueHint::FilePath)]
        output: Option<String>,
        /// Filter by project name (substring match on path)
        #[arg(short, long)]
        project: Option<String>,
    },
    /// Sync local or remote session indexes, inspect host/provider health, or prune/vacuum
    #[command(after_long_help = cli_help::SYNC_EXAMPLES)]
    Sync {
        /// Sync one or more remote hosts over SSH (repeatable or comma-separated; use `all` for every remote in remotes.json)
        #[arg(long, value_name = "SSH_HOST", value_delimiter = ',')]
        remote: Vec<String>,
        /// Transport mode for `--remote`: `transcripts` (default, zero remote install) or `index`
        #[arg(long, value_enum)]
        remote_mode: Option<RemoteModeArg>,
        /// Sync only local providers and skip `auto_sync` remotes from remotes.json
        #[arg(long)]
        local_only: bool,
        /// Rebuild local host (or `--remote` host) from scratch; combine with `--all-hosts` to wipe every host
        #[arg(long)]
        rebuild: bool,
        /// With `--rebuild`, wipe all hosts (local + remote) instead of only the local host
        #[arg(long)]
        all_hosts: bool,
        /// Read-only index retention summary, per-host status, and per-provider health table
        #[arg(long)]
        status: bool,
        /// Parse every discovered transcript across providers and count parse failures
        #[arg(long)]
        deep: bool,
        /// Delete retained off-disk sessions older than this many days
        #[arg(long, value_name = "DAYS")]
        prune: Option<u64>,
        /// Merge sessions and compressed messages from another scriber/claudex index.db (read-only)
        #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath)]
        merge: Option<std::path::PathBuf>,
        /// Attribute local rows in `--merge <PATH>` to this host label
        #[arg(long, value_name = "HOST")]
        merge_host: Option<String>,
        /// Reassign `sessions.host` to `<HOST>` for rows under `--path-prefix`
        #[arg(long, value_name = "HOST")]
        reassign_host: Option<String>,
        /// Directory prefix matched by `--reassign-host` (exact directory boundary)
        #[arg(long, value_name = "PREFIX", value_hint = ValueHint::DirPath)]
        path_prefix: Option<String>,
        /// Run SQLite VACUUM after index maintenance
        #[arg(long)]
        vacuum: bool,
        /// Non-destructively recompute materialized token/cost rollups from token_usage (preserves retained history)
        #[arg(long)]
        repair_rollups: bool,
        /// Output as JSON
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        filter: FilterArgs,
    },
    /// Run a read-only stdio MCP server exposing scriber tools to coding agents
    #[command(after_long_help = cli_help::MCP_HELP)]
    Mcp,
    /// Tail Claude Code's debug log in real time and optionally watch monthly budget alerts
    #[command(after_long_help = cli_help::WATCH_HELP)]
    Watch {
        /// Disable formatting, show raw output
        #[arg(long)]
        raw: bool,
        /// Tail this file instead of ~/.scriber/debug/latest.log
        #[arg(long, value_hint = ValueHint::FilePath)]
        follow: Option<String>,
        /// Monthly budget in USD for spend threshold alerts (defaults to config.json monthly_budget_usd)
        #[arg(long, value_name = "USD")]
        budget: Option<f64>,
        /// Budget percentage threshold(s) to alert on (repeatable or comma-separated, e.g. 75,90,100)
        #[arg(long = "alert-threshold", value_delimiter = ',', value_name = "PCT")]
        alert_thresholds: Vec<f64>,
        /// Shell command to run when a budget threshold is crossed (SCRIBER_ALERT_* env vars set)
        #[arg(long, value_name = "CMD")]
        alert_cmd: Option<String>,
        /// Send native desktop notifications when a budget threshold is crossed
        #[arg(long)]
        notify: bool,
        /// Evaluate monthly budget alerts once and exit (ideal for cron/CI)
        #[arg(long)]
        check_alerts: bool,
        /// Seconds between background budget checks (and --sync-only local freshness checks) (default: 300)
        #[arg(long, default_value = "300", value_name = "SECS")]
        alert_interval: u64,
        /// Periodically sync enabled SSH remotes from remotes.json while watching (or before --check-alerts)
        #[arg(long)]
        remotes: bool,
        /// Seconds between background remote SSH sync runs when --remotes is set (default: 900, min: 30)
        #[arg(long, default_value = "900", value_name = "SECS")]
        remote_interval: u64,
        /// Run headless periodic local/remote sync and budget checks without tailing a debug log
        #[arg(long)]
        sync_only: bool,
        /// Emit --check-alerts output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Install or update the scriber agent skill across coding harnesses
    #[command(after_long_help = cli_help::SKILLS_EXAMPLES)]
    Skills {
        #[command(flatten)]
        args: SkillArgs,
        #[command(subcommand)]
        command: Option<SkillCommand>,
    },
    /// Generate shell completions
    #[command(after_long_help = cli_help::COMPLETIONS_HELP)]
    Completions {
        /// Shell to generate completions for (bash, zsh, fish, elvish, powershell)
        #[arg(value_enum)]
        shell: CompletionShell,
    },
    /// Self-update to the latest scriber release (or a specific tag)
    #[command(after_long_help = cli_help::UPDATE_HELP)]
    Update {
        /// Report whether an update is available without writing to disk
        #[arg(long)]
        check: bool,
        /// Reinstall or downgrade even when the target matches the current version
        #[arg(long)]
        force: bool,
        /// Install a specific tag (e.g. v0.17.0) instead of the latest release
        #[arg(long)]
        version: Option<String>,
        /// Output check/status information as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Clone, Debug, ValueEnum)]
pub(crate) enum ExportFormat {
    Markdown,
    Json,
}

impl ExportFormat {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            ExportFormat::Markdown => "markdown",
            ExportFormat::Json => "json",
        }
    }
}

impl std::fmt::Display for ExportFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, ValueEnum)]
pub(crate) enum CompletionShell {
    Bash,
    Zsh,
    Fish,
    Elvish,
    Powershell,
}

impl CompletionShell {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            CompletionShell::Bash => "bash",
            CompletionShell::Zsh => "zsh",
            CompletionShell::Fish => "fish",
            CompletionShell::Elvish => "elvish",
            CompletionShell::Powershell => "powershell",
        }
    }
}

pub(crate) fn parse_positive_limit(raw: &str) -> std::result::Result<usize, String> {
    let trimmed = raw.trim();
    match trimmed.parse::<usize>() {
        Ok(n) if n >= 1 => Ok(n),
        _ => Err("expected an integer >= 1".to_string()),
    }
}

pub(crate) fn validate_budget_arg(raw: &str) -> std::result::Result<String, String> {
    if raw == "__config_budget__" {
        return Ok(raw.to_string());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("must be a positive USD number".to_string());
    }
    match trimmed.parse::<f64>() {
        Ok(v) if v.is_finite() && v > 0.0 => Ok(trimmed.to_string()),
        Ok(_) => Err("--budget must be greater than 0".to_string()),
        Err(_) => Err("must be a positive USD number".to_string()),
    }
}

pub(crate) fn preparse_color_choice() -> ColorChoice {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if let Some(val) = arg.strip_prefix("--color=") {
            return parse_color(val).unwrap_or(ColorChoice::Auto);
        }
        if arg == "--color"
            && let Some(val) = args.next()
        {
            return parse_color(&val).unwrap_or(ColorChoice::Auto);
        }
    }
    ColorChoice::Auto
}

pub(crate) fn parse_color(s: &str) -> Option<ColorChoice> {
    match s {
        "always" => Some(ColorChoice::Always),
        "never" => Some(ColorChoice::Never),
        "auto" => Some(ColorChoice::Auto),
        _ => None,
    }
}

pub(crate) fn clap_color_choice(c: ColorChoice) -> clap::ColorChoice {
    match c {
        ColorChoice::Always => clap::ColorChoice::Always,
        ColorChoice::Never => clap::ColorChoice::Never,
        ColorChoice::Auto => clap::ColorChoice::Auto,
    }
}
