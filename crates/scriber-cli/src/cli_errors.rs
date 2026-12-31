use clap::CommandFactory;

use crate::cli_args::{Cli, clap_color_choice};
use scriber_cli::cli_help;
use scriber_cli::ui::{self, ColorChoice};

pub(crate) fn render_cli_error(err: clap::Error, choice: ColorChoice) -> ! {
    use clap::error::ErrorKind;

    if matches!(
        err.kind(),
        ErrorKind::DisplayHelp
            | ErrorKind::DisplayVersion
            | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
    ) {
        err.exit();
    }

    let code = err.exit_code();
    let mut cmd = Cli::command()
        .color(clap_color_choice(choice))
        .term_width(ui::term_width());
    cmd.build();
    let mut scoped = resolve_invoked_command(&cmd).clone();
    let bin = scoped
        .get_bin_name()
        .unwrap_or_else(|| scoped.get_name())
        .to_string();
    let usage = scoped.render_usage().to_string();

    let width = ui::term_width();
    let plain_err = err.render().to_string();
    let mut out = if let Some(clean) = format_friendly_clap_error(&err, &plain_err, width) {
        clean
    } else {
        let rendered_err = if ui::stderr_color_on() {
            err.render().ansi().to_string()
        } else {
            plain_err.clone()
        };
        strip_help_footer(&rendered_err)
    };
    if !out.contains("Usage:") {
        out.push_str("\n\n");
        out.push_str(usage.trim_end());
    }
    out.push_str(&cli_help::error_help_for_message(&bin, &plain_err));
    out.push_str(&format!("\n\nFor more information, try '{bin} --help'."));

    eprintln!("{out}");
    std::process::exit(code);
}

/// Clean up noisy clap parse errors (`--provider` 184-char possible-values
/// dumps + bogus fuzzy suggestions, or raw Rust `invalid digit found in string`
/// on `--limit`) so every error stays <= terminal width and prints values once.
pub(crate) fn format_friendly_clap_error(
    err: &clap::Error,
    plain_err: &str,
    width: usize,
) -> Option<String> {
    use clap::error::{ContextKind, ErrorKind};

    let err_prefix = if ui::stderr_color_on() {
        "\x1b[1;31merror:\x1b[0m"
    } else {
        "error:"
    };

    if err.kind() == ErrorKind::InvalidValue && plain_err.contains("--provider") {
        let bad_val = err
            .get(ContextKind::InvalidValue)
            .map(|v| v.to_string())
            .unwrap_or_else(|| "?".to_string());
        let providers = [
            "claude",
            "codex",
            "copilot",
            "copilot-vscode",
            "openclaw",
            "pi",
            "omp",
            "gemini",
            "opencode",
            "cline",
            "roo",
            "antigravity",
            "cursor",
            "goose",
            "zed",
            "kilo",
            "droid",
            "kiro",
            "vibe",
            "crush",
            "openhands",
            "qwen",
            "continue",
            "aider",
        ];
        let joined = providers.join(", ");
        let wrapped = ui::wrap_text(&joined, width.saturating_sub(2).max(40));
        let mut msg =
            format!("{err_prefix} invalid provider '{bad_val}' for '--provider <PROVIDER>'");
        // Suggest a close typo only when edit distance is small (e.g. `clade` -> `claude`,
        // never `foo` -> `roo`).
        let bad_lower = bad_val.to_ascii_lowercase();
        if let Some((&best, dist)) = providers
            .iter()
            .map(|p| (p, edit_distance(&bad_lower, p)))
            .min_by_key(|&(_, d)| d)
            && dist <= 2
            && bad_lower.len() >= 4
        {
            msg.push_str(&format!("\n\n  tip: did you mean '{best}'?"));
        }
        msg.push_str("\n\nAccepted providers:\n");
        for line in wrapped {
            msg.push_str("  ");
            msg.push_str(&line);
            msg.push('\n');
        }
        return Some(msg.trim_end().to_string());
    }

    if err.kind() == ErrorKind::ValueValidation
        && plain_err.contains("invalid digit found in string")
    {
        let flag = err
            .get(ContextKind::InvalidArg)
            .map(|v| v.to_string())
            .unwrap_or_else(|| "option".to_string());
        let bad_val = err
            .get(ContextKind::InvalidValue)
            .map(|v| v.to_string())
            .unwrap_or_else(|| "?".to_string());
        return Some(format!(
            "{err_prefix} invalid value '{bad_val}' for '{flag}': expected an integer >= 1"
        ));
    }

    None
}

pub(crate) fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// Walk argv to find the deepest subcommand the user actually invoked, skipping
/// global flags and their value arguments (`--color`, `--config`, `--remotes-config`, `--session-dir`).
pub(crate) fn resolve_invoked_command(cmd: &clap::Command) -> &clap::Command {
    let mut current = cmd;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if matches!(
            arg.as_str(),
            "--color" | "--config" | "--remotes-config" | "--session-dir"
        ) {
            let _ = args.next();
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        match current.find_subcommand(&arg) {
            Some(sub) => current = sub,
            None => break,
        }
    }
    current
}

pub(crate) fn strip_help_footer(rendered: &str) -> String {
    match rendered.find("For more information") {
        Some(pos) => rendered[..pos].trim_end().to_string(),
        None => rendered.trim_end().to_string(),
    }
}

pub(crate) fn generate_completions(shell: &str) -> anyhow::Result<()> {
    if shell == "zsh" {
        let bin = std::env::args()
            .next()
            .unwrap_or_else(|| "scriber".to_string());
        print!(
            r##"#compdef scriber
function _clap_dynamic_completer_scriber() {{
    local _CLAP_COMPLETE_INDEX=$(expr $CURRENT - 1)
    local _CLAP_IFS=$'\n'

    # File-path flags: fall back to zsh native _files for tilde expansion,
    # directory traversal, and proper path completion.
    local prev_word="${{words[$(( CURRENT - 1 ))]}}"
    case "$prev_word" in
        --output|-o|--follow|--config)
            _files
            return
            ;;
    esac

    local completions=("${{(@f)$( \
        _CLAP_IFS="$_CLAP_IFS" \
        _CLAP_COMPLETE_INDEX="$_CLAP_COMPLETE_INDEX" \
        COMPLETE="zsh" \
        {bin} -- "${{words[@]}}" 2>/dev/null \
    )}}")

    if [[ -n $completions ]]; then
        local -a flags=()
        local -a values=()
        local completion
        for completion in $completions; do
            local value="${{completion%%:*}}"
            if [[ "$value" == -* ]]; then
                flags+=("$completion")
            elif [[ "$value" == */ ]]; then
                local dir_no_slash="${{value%/}}"
                if [[ "$completion" == *:* ]]; then
                    local desc="${{completion#*:}}"
                    values+=("$dir_no_slash:$desc")
                else
                    values+=("$dir_no_slash")
                fi
            else
                values+=("$completion")
            fi
        done

        if [[ "${{words[$CURRENT]}}" == -* ]]; then
            [[ -n $flags ]] && _describe 'options' flags
        else
            [[ -n $values ]] && _describe 'values' values
        fi
    fi
}}

compdef _clap_dynamic_completer_scriber scriber
"##,
            bin = bin,
        );
        return Ok(());
    }

    let shells = clap_complete::env::Shells::builtins();
    let completer = match shells.completer(shell) {
        Some(c) => c,
        None => {
            let names: Vec<_> = shells.names().collect();
            anyhow::bail!(
                "unknown shell '{}', expected one of: {}",
                shell,
                names.join(", ")
            );
        }
    };
    let bin = std::env::args()
        .next()
        .unwrap_or_else(|| "scriber".to_string());
    let mut out = std::io::stdout();
    completer.write_registration("COMPLETE", "scriber", "scriber", &bin, &mut out)?;
    Ok(())
}
