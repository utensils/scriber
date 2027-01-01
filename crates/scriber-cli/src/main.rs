use clap::CommandFactory;

use scriber::filter::ProviderKind;
use scriber_cli::commands;
use scriber_cli::skill;
use scriber_cli::ui;

mod cli_args;
mod cli_errors;

use cli_args::{Cli, Commands, clap_color_choice, preparse_color_choice};
use cli_errors::{generate_completions, render_cli_error};

/// Restore the default SIGPIPE disposition so `scriber … | head` exits quietly
/// like other Unix tools.
#[cfg(unix)]
fn restore_default_sigpipe() {
    // SAFETY: called first thing in `main`, before any threads exist, with a
    // valid signal number and disposition.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[cfg(not(unix))]
fn restore_default_sigpipe() {}

fn parse_budget_arg(raw: Option<String>) -> anyhow::Result<Option<Option<f64>>> {
    match raw {
        None => Ok(None),
        Some(s) if s == "__config_budget__" => Ok(Some(None)),
        Some(s) => {
            let val: f64 = s.trim().parse().map_err(|_| {
                anyhow::anyhow!("invalid --budget value {s:?}; expected a positive number")
            })?;
            Ok(Some(Some(val)))
        }
    }
}

fn main() {
    restore_default_sigpipe();
    clap_complete::CompleteEnv::with_factory(Cli::command).complete();
    let migrated_exe = commands::update::maybe_migrate_legacy_invocation();
    let choice = preparse_color_choice();
    ui::apply_color_choice(choice);
    let cli = Cli::command()
        .color(clap_color_choice(choice))
        .term_width(ui::term_width())
        .try_get_matches()
        .and_then(|m| <Cli as clap::FromArgMatches>::from_arg_matches(&m));
    let cli = match cli {
        Ok(cli) => cli,
        Err(e) => render_cli_error(e, choice),
    };
    ui::set_exact_numbers(cli.exact);
    if let Err(error) = scriber::config::configure_cli(cli.config.as_deref(), &cli.session_dir) {
        eprintln!("error: {error:#}");
        std::process::exit(1);
    }
    if let Err(error) = scriber::remote::configure_cli_remotes(cli.remotes_config.as_deref()) {
        eprintln!("error: {error:#}");
        std::process::exit(1);
    }
    if let Err(e) = dispatch_command(cli.command, migrated_exe) {
        report_error(e);
    }
}

fn dispatch_command(
    command: Option<Commands>,
    migrated_exe: Option<std::path::PathBuf>,
) -> anyhow::Result<()> {
    let Some(command) = command else {
        return commands::dashboard::run();
    };
    match command {
        Commands::Projects {
            project,
            worktrees,
            limit,
            json,
            filter,
        } => filter
            .resolve()
            .and_then(|f| commands::projects::run(project.as_deref(), worktrees, limit, json, &f)),
        Commands::Sessions {
            project,
            file,
            limit,
            json,
            no_index,
            filter,
        } => filter.resolve().and_then(|f| {
            commands::sessions::run(
                project.as_deref(),
                file.as_deref(),
                limit,
                json,
                no_index,
                &f,
            )
        }),
        Commands::Show {
            selector,
            project,
            provider,
            host,
            messages,
            json,
            no_index,
        } => commands::session::run_show(commands::session::ShowOptions {
            selector: &selector,
            project_filter: project.as_deref(),
            provider_filter: provider.map(|p| ProviderKind::from(p).id()),
            host_filter: host.as_deref(),
            messages,
            json,
            no_index,
        }),
        Commands::Search {
            query,
            project,
            limit,
            json,
            case_sensitive,
            role,
            tool,
            file,
            pr,
            context,
            no_index,
            filter,
        } => filter.resolve().and_then(|f| {
            commands::search::run(commands::search::SearchCommand {
                query: &query,
                project: project.as_deref(),
                limit,
                json,
                case_sensitive,
                role: role.as_deref(),
                tool: tool.as_deref(),
                file: file.as_deref(),
                pr: pr.as_deref(),
                context,
                no_index,
                filter: &f,
            })
        }),
        Commands::Cost {
            project,
            by,
            budget,
            plan,
            limit,
            json,
            no_index,
            filter,
        } => parse_budget_arg(budget).and_then(|b| {
            filter.resolve().and_then(|f| {
                commands::cost::run_grouped(commands::cost::CostOptions {
                    project: project.as_deref(),
                    by,
                    budget: b,
                    plan,
                    limit,
                    json,
                    no_index,
                    filter: &f,
                })
            })
        }),
        other => dispatch_remaining_command(other, migrated_exe),
    }
}

fn dispatch_remaining_command(
    command: Commands,
    migrated_exe: Option<std::path::PathBuf>,
) -> anyhow::Result<()> {
    match command {
        Commands::Stats {
            project,
            tools,
            files,
            prs,
            turns,
            timeline,
            weekly,
            activity,
            per_session,
            canonical,
            path,
            plan,
            limit,
            json,
            no_index,
            filter,
        } => filter.resolve().and_then(|f| {
            commands::stats::run(commands::stats::StatsOptions {
                project: project.as_deref(),
                tools,
                files,
                prs,
                turns,
                timeline,
                weekly,
                activity,
                per_session,
                canonical,
                path: path.as_deref(),
                plan,
                limit,
                json,
                no_index,
                filter: &f,
            })
        }),
        Commands::Export {
            selector,
            format,
            json,
            output,
            project,
        } => {
            let fmt = if json { "json" } else { format.as_str() };
            commands::export::run(&selector, fmt, output.as_deref(), project.as_deref())
        }
        Commands::Sync {
            remote,
            remote_mode,
            local_only,
            rebuild,
            all_hosts,
            status,
            deep,
            prune,
            merge,
            merge_host,
            reassign_host,
            path_prefix,
            vacuum,
            repair_rollups,
            json,
            filter,
        } => filter.resolve().and_then(|f| {
            commands::sync::run(commands::sync::SyncOptions {
                remotes: &remote,
                remote_mode: remote_mode.map(Into::into),
                local_only,
                rebuild,
                all_hosts,
                status,
                deep,
                prune_days: prune,
                merge: merge.as_deref(),
                merge_host: merge_host.as_deref(),
                reassign_host: reassign_host.as_deref(),
                path_prefix: path_prefix.as_deref(),
                vacuum,
                repair_rollups,
                json,
                filter: &f,
            })
        }),
        Commands::Mcp => commands::mcp::run(),
        Commands::Watch {
            raw,
            follow,
            budget,
            alert_thresholds,
            alert_cmd,
            notify,
            check_alerts,
            alert_interval,
            remotes,
            remote_interval,
            sync_only,
            json,
        } => commands::watch::run(commands::watch::WatchOptions {
            raw,
            follow: follow.as_deref(),
            budget,
            alert_thresholds,
            alert_cmd: alert_cmd.as_deref(),
            notify,
            check_alerts,
            alert_interval_secs: alert_interval,
            remotes,
            remote_interval_secs: remote_interval,
            sync_only,
            json,
        }),
        Commands::Skills { args, command } => {
            skill::execute_or_default(command, args, &Cli::command())
        }
        Commands::Completions { shell } => generate_completions(shell.as_str()),
        Commands::Update {
            check,
            force,
            version,
            json,
        } => commands::update::run(check, force, version, json, migrated_exe),
        Commands::Projects { .. }
        | Commands::Sessions { .. }
        | Commands::Show { .. }
        | Commands::Search { .. }
        | Commands::Cost { .. } => unreachable!("handled in dispatch_command"),
    }
}

fn report_error(e: anyhow::Error) -> ! {
    let prefix = if ui::stderr_color_on() {
        "\x1b[1;31merror:\x1b[0m"
    } else {
        "error:"
    };
    let msg = format!("{e:#}");
    let width = ui::term_width();
    for (idx, para) in msg.split("\n\n").enumerate() {
        if idx == 0 {
            eprintln!("{prefix} {para}");
        } else {
            eprintln!();
            for line in para.lines() {
                if line.contains('\n') || ui::char_width(line) <= width {
                    eprintln!("{line}");
                } else {
                    for wrapped in ui::wrap_text(line, width) {
                        eprintln!("{wrapped}");
                    }
                }
            }
        }
    }
    std::process::exit(1);
}
