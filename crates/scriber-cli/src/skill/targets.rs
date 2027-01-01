//! Harness target specifications, auto-detection, artifact planning, and
//! legacy `claudex` skill cleanup paths for `scriber skills`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::templates::{self, Flavor};
use super::{Artifact, Content, LegacyCleanup, Mode};
use crate::cli::{SkillArgs, SkillTarget};

/// All concrete harness targets (excluding meta targets `Auto`, `All`, `Plugin`).
const ALL_HARNESS_TARGETS: &[SkillTarget] = &[
    SkillTarget::ClaudeCode,
    SkillTarget::Agents,
    SkillTarget::Codex,
    SkillTarget::Antigravity,
    SkillTarget::OpenCode,
    SkillTarget::Copilot,
    SkillTarget::Cursor,
    SkillTarget::Omp,
    SkillTarget::Pi,
    SkillTarget::OpenClaw,
    SkillTarget::Goose,
    SkillTarget::Qwen,
    SkillTarget::Droid,
    SkillTarget::Cline,
    SkillTarget::Roo,
    SkillTarget::Kilo,
    SkillTarget::Continue,
    SkillTarget::Vibe,
    SkillTarget::Kiro,
    SkillTarget::AgentsMd,
];

/// Portable core targets always included in project/staging `auto` mode.
const PROJECT_CORE_TARGETS: &[SkillTarget] = &[
    SkillTarget::ClaudeCode,
    SkillTarget::Agents,
    SkillTarget::Antigravity,
    SkillTarget::Pi,
    SkillTarget::OpenClaw,
    SkillTarget::AgentsMd,
];

/// Harness specification: project prefix, global prefix, global probe dir, flavor.
struct TargetSpec {
    project_prefix: &'static str,
    global_prefix: &'static str,
    global_probe: &'static str,
    project_probe: &'static str,
    flavor: Flavor,
}

fn spec_for(target: SkillTarget) -> Option<TargetSpec> {
    Some(match target {
        SkillTarget::ClaudeCode => TargetSpec {
            project_prefix: ".claude",
            global_prefix: ".claude",
            global_probe: ".claude",
            project_probe: ".claude",
            flavor: Flavor::ClaudeCode,
        },
        SkillTarget::Agents => TargetSpec {
            project_prefix: ".agents",
            global_prefix: ".agents",
            global_probe: ".agents",
            project_probe: ".agents",
            flavor: Flavor::AgentSkills,
        },
        SkillTarget::Codex => TargetSpec {
            project_prefix: ".codex",
            global_prefix: ".codex",
            global_probe: ".codex",
            project_probe: ".codex",
            flavor: Flavor::AgentSkills,
        },
        SkillTarget::Antigravity => TargetSpec {
            project_prefix: ".gemini",
            global_prefix: ".gemini",
            global_probe: ".gemini",
            project_probe: ".gemini",
            flavor: Flavor::AgentSkills,
        },
        SkillTarget::OpenCode => TargetSpec {
            project_prefix: ".opencode",
            global_prefix: ".config/opencode",
            global_probe: ".config/opencode",
            project_probe: ".opencode",
            flavor: Flavor::AgentSkills,
        },
        SkillTarget::Copilot => TargetSpec {
            project_prefix: ".github",
            global_prefix: ".copilot",
            global_probe: ".copilot",
            project_probe: ".github",
            flavor: Flavor::AgentSkills,
        },
        SkillTarget::Cursor => TargetSpec {
            project_prefix: ".cursor",
            global_prefix: ".cursor",
            global_probe: ".cursor",
            project_probe: ".cursor",
            flavor: Flavor::AgentSkills,
        },
        SkillTarget::Omp => TargetSpec {
            project_prefix: ".omp/agent",
            global_prefix: ".omp/agent",
            global_probe: ".omp",
            project_probe: ".omp",
            flavor: Flavor::Pi,
        },
        SkillTarget::Pi => TargetSpec {
            project_prefix: ".pi",
            global_prefix: ".pi/agent",
            global_probe: ".pi",
            project_probe: ".pi",
            flavor: Flavor::Pi,
        },
        SkillTarget::Goose => TargetSpec {
            project_prefix: ".goose",
            global_prefix: ".config/goose",
            global_probe: ".config/goose",
            project_probe: ".goose",
            flavor: Flavor::AgentSkills,
        },
        SkillTarget::Qwen => TargetSpec {
            project_prefix: ".qwen",
            global_prefix: ".qwen",
            global_probe: ".qwen",
            project_probe: ".qwen",
            flavor: Flavor::AgentSkills,
        },
        SkillTarget::Droid => TargetSpec {
            project_prefix: ".factory",
            global_prefix: ".factory",
            global_probe: ".factory",
            project_probe: ".factory",
            flavor: Flavor::AgentSkills,
        },
        SkillTarget::Cline => TargetSpec {
            project_prefix: ".cline",
            global_prefix: ".cline",
            global_probe: ".cline",
            project_probe: ".cline",
            flavor: Flavor::AgentSkills,
        },
        SkillTarget::Roo => TargetSpec {
            project_prefix: ".roo",
            global_prefix: ".roo",
            global_probe: ".roo",
            project_probe: ".roo",
            flavor: Flavor::AgentSkills,
        },
        SkillTarget::Kilo => TargetSpec {
            project_prefix: ".kilocode",
            global_prefix: ".kilocode",
            global_probe: ".kilocode",
            project_probe: ".kilocode",
            flavor: Flavor::AgentSkills,
        },
        SkillTarget::Continue => TargetSpec {
            project_prefix: ".continue",
            global_prefix: ".continue",
            global_probe: ".continue",
            project_probe: ".continue",
            flavor: Flavor::AgentSkills,
        },
        SkillTarget::Vibe => TargetSpec {
            project_prefix: ".vibe",
            global_prefix: ".vibe",
            global_probe: ".vibe",
            project_probe: ".vibe",
            flavor: Flavor::AgentSkills,
        },
        SkillTarget::Kiro => TargetSpec {
            project_prefix: ".kiro",
            global_prefix: ".kiro",
            global_probe: ".kiro",
            project_probe: ".kiro",
            flavor: Flavor::AgentSkills,
        },
        _ => return None,
    })
}

/// Expand `Auto` and `All` and deduplicate while preserving order.
pub(super) fn expand_targets(mode: Mode, args: &SkillArgs) -> Result<Vec<SkillTarget>> {
    let mut targets = Vec::new();
    let mut push = |target: SkillTarget| {
        if !targets.contains(&target) {
            targets.push(target);
        }
    };

    for &target in &args.target {
        match target {
            SkillTarget::All => {
                for &t in ALL_HARNESS_TARGETS {
                    push(t);
                }
            }
            SkillTarget::Auto => {
                for t in detect_auto_targets(mode, args)? {
                    push(t);
                }
            }
            other => push(other),
        }
    }
    Ok(targets)
}

fn detect_auto_targets(mode: Mode, args: &SkillArgs) -> Result<Vec<SkillTarget>> {
    if mode == Mode::Install && args.global {
        let root = match &args.dir {
            Some(dir) => dir.clone(),
            None => home_dir()?,
        };
        let mut found = Vec::new();
        for &target in ALL_HARNESS_TARGETS {
            let exists = match target {
                SkillTarget::OpenClaw => {
                    if args.dir.is_some() {
                        root.join(".openclaw").exists()
                    } else {
                        openclaw_global_dir(args)?.exists()
                    }
                }
                SkillTarget::AgentsMd => root.join(".codex").exists(),
                t => spec_for(t).is_some_and(|s| root.join(s.global_probe).exists()),
            };
            if exists {
                found.push(target);
            }
        }
        if found.is_empty() {
            // Fresh machine with no harness directories yet: seed the two
            // universal Agent Skills + Claude Code locations.
            return Ok(vec![SkillTarget::ClaudeCode, SkillTarget::Agents]);
        }
        return Ok(found);
    }

    // Project / staging directory mode: portable core + any additional
    // harness whose project config directory already exists in the target root.
    let root = match mode {
        Mode::Generate => args
            .dir
            .clone()
            .unwrap_or_else(|| PathBuf::from("scriber-skills")),
        Mode::Install => args.dir.clone().unwrap_or_else(|| PathBuf::from(".")),
    };
    let mut out: Vec<SkillTarget> = PROJECT_CORE_TARGETS.to_vec();
    for &target in ALL_HARNESS_TARGETS {
        if out.contains(&target) {
            continue;
        }
        let detected = match target {
            // Avoid treating every GitHub repo (`.github/workflows`) as Copilot;
            // only auto-detect Copilot when Copilot-specific files/dirs exist.
            SkillTarget::Copilot => [
                ".github/copilot-instructions.md",
                ".github/skills",
                ".github/instructions",
            ]
            .iter()
            .any(|p| root.join(p).exists()),
            other => spec_for(other).is_some_and(|spec| root.join(spec.project_probe).exists()),
        };
        if detected {
            out.push(target);
        }
    }
    Ok(out)
}

/// Build the artifacts for one concrete target.
pub(super) fn plan_target(
    target: SkillTarget,
    mode: Mode,
    args: &SkillArgs,
    command_list: &str,
) -> Result<Vec<Artifact>> {
    if let Some(spec) = spec_for(target) {
        let base = base_dir(mode, args, spec.project_prefix, spec.global_prefix)?;
        return Ok(vec![Artifact {
            path: base.join("skills").join("scriber").join("SKILL.md"),
            content: Content::Text(templates::skill_md(spec.flavor, command_list)),
        }]);
    }
    match target {
        SkillTarget::OpenClaw => {
            let base = openclaw_base_dir(mode, args)?;
            Ok(vec![Artifact {
                path: base.join("skills").join("scriber").join("SKILL.md"),
                content: Content::Text(templates::skill_md(Flavor::OpenClaw, command_list)),
            }])
        }
        SkillTarget::AgentsMd => {
            let base = base_dir(mode, args, "", ".codex")?;
            Ok(vec![Artifact {
                path: base.join("AGENTS.md"),
                content: Content::AgentsBlock(templates::agents_block(command_list)),
            }])
        }
        SkillTarget::Plugin => {
            let base = bundle_base(mode, args).join("scriber");
            Ok(vec![
                Artifact {
                    path: base.join(".claude-plugin").join("plugin.json"),
                    content: Content::Text(templates::plugin_json()),
                },
                Artifact {
                    path: base.join("skills").join("scriber").join("SKILL.md"),
                    content: Content::Text(templates::skill_md(Flavor::ClaudeCode, command_list)),
                },
            ])
        }
        SkillTarget::Auto | SkillTarget::All => unreachable!("expand_targets removes Auto/All"),
        _ => unreachable!("handled by spec_for"),
    }
}

/// Plan legacy `claudex` skill/plugin paths to remove after installing `scriber`.
pub(super) fn plan_legacy_cleanup(
    target: SkillTarget,
    args: &SkillArgs,
) -> Result<Vec<LegacyCleanup>> {
    if let Some(spec) = spec_for(target) {
        let base = base_dir(Mode::Install, args, spec.project_prefix, spec.global_prefix)?;
        let mut dirs = vec![LegacyCleanup::SkillDir(base.join("skills").join("claudex"))];
        if target == SkillTarget::Agents && args.global {
            let codex = base_dir(Mode::Install, args, ".codex", ".codex")?;
            dirs.push(LegacyCleanup::SkillDir(
                codex.join("skills").join("claudex"),
            ));
        }
        if target == SkillTarget::Pi && args.global {
            // Early `claudex skills install --global --target pi` wrote `~/.pi/skills/claudex`.
            let legacy_pi = base_dir(Mode::Install, args, ".pi", ".pi")?;
            dirs.push(LegacyCleanup::SkillDir(
                legacy_pi.join("skills").join("claudex"),
            ));
        }
        return Ok(dirs);
    }
    match target {
        SkillTarget::OpenClaw => {
            let base = openclaw_base_dir(Mode::Install, args)?;
            Ok(vec![LegacyCleanup::SkillDir(
                base.join("skills").join("claudex"),
            )])
        }
        SkillTarget::Plugin => {
            let base = bundle_base(Mode::Install, args).join("claudex");
            Ok(vec![LegacyCleanup::PluginDir(base)])
        }
        // `splice_agents` already replaces legacy `<!-- claudex:start -->` blocks in place.
        SkillTarget::AgentsMd => Ok(Vec::new()),
        SkillTarget::Auto | SkillTarget::All => unreachable!("expand_targets removes Auto/All"),
        _ => unreachable!("handled by spec_for"),
    }
}

fn base_dir(
    mode: Mode,
    args: &SkillArgs,
    project_prefix: &str,
    global_prefix: &str,
) -> Result<PathBuf> {
    match mode {
        Mode::Generate => {
            let root = args
                .dir
                .clone()
                .unwrap_or_else(|| PathBuf::from("scriber-skills"));
            Ok(join_prefix(root, project_prefix))
        }
        Mode::Install if args.global => {
            let root = match &args.dir {
                Some(dir) => dir.clone(),
                None => home_dir()?,
            };
            Ok(join_prefix(root, global_prefix))
        }
        Mode::Install => {
            let root = args.dir.clone().unwrap_or_else(|| PathBuf::from("."));
            Ok(join_prefix(root, project_prefix))
        }
    }
}

fn bundle_base(mode: Mode, args: &SkillArgs) -> PathBuf {
    let default = match mode {
        Mode::Generate => PathBuf::from("scriber-skills"),
        Mode::Install => PathBuf::from("."),
    };
    args.dir.clone().unwrap_or(default)
}

fn openclaw_global_dir(args: &SkillArgs) -> Result<PathBuf> {
    if let Some(dir) = &args.dir {
        if args.target.contains(&SkillTarget::OpenClaw) {
            return Ok(dir.clone());
        }
        return Ok(dir.join(".openclaw"));
    }
    if let Ok(state_dir) = std::env::var("OPENCLAW_STATE_DIR")
        && !state_dir.trim().is_empty()
    {
        return expand_home(state_dir.trim());
    }
    Ok(home_dir()?.join(".openclaw"))
}

/// Path where `--target agents` installs `SKILL.md` for the given mode/args
/// (used to emit a migration note when a user explicitly passes `--target codex`
/// without `agents` and an older `.agents/skills/scriber/SKILL.md` already exists).
pub(super) fn agents_skill_path(mode: Mode, args: &SkillArgs) -> Result<PathBuf> {
    Ok(base_dir(mode, args, ".agents", ".agents")?
        .join("skills")
        .join("scriber")
        .join("SKILL.md"))
}

/// Legacy `~/.codex/skills/claudex` directory path (used to suppress cross-target
/// cleanup queued by `agents` when `codex` itself failed).
pub(super) fn codex_legacy_claudex_dir(args: &SkillArgs) -> Result<PathBuf> {
    Ok(base_dir(Mode::Install, args, ".codex", ".codex")?
        .join("skills")
        .join("claudex"))
}

/// Active `~/.codex/skills/scriber/SKILL.md` path (protected during cross-target
/// `agents` legacy cleanup even when `codex` is not in the current run).
pub(super) fn codex_skill_path(args: &SkillArgs) -> Result<PathBuf> {
    Ok(base_dir(Mode::Install, args, ".codex", ".codex")?
        .join("skills")
        .join("scriber")
        .join("SKILL.md"))
}

fn openclaw_base_dir(mode: Mode, args: &SkillArgs) -> Result<PathBuf> {
    match mode {
        Mode::Generate => Ok(args
            .dir
            .clone()
            .unwrap_or_else(|| PathBuf::from("scriber-skills"))),
        Mode::Install if args.global => openclaw_global_dir(args),
        Mode::Install => Ok(args.dir.clone().unwrap_or_else(|| PathBuf::from("."))),
    }
}

fn join_prefix(root: PathBuf, prefix: &str) -> PathBuf {
    if prefix.is_empty() {
        root
    } else {
        root.join(prefix)
    }
}

pub(super) fn home_dir() -> Result<PathBuf> {
    dirs::home_dir().context("could not determine your home directory for --global install")
}

fn expand_home(value: &str) -> Result<PathBuf> {
    if let Some(rest) = value.strip_prefix("~/") {
        Ok(home_dir()?.join(rest))
    } else if value == "~" {
        home_dir()
    } else {
        Ok(PathBuf::from(value))
    }
}

/// Return `true` when the process's current working directory is the user's
/// `$HOME` directory (so bare `scriber skills` from `~` can auto-select
/// `--global` instead of dropping project-shaped files into `$HOME`).
pub(super) fn cwd_is_home() -> bool {
    let (Ok(cwd), Ok(home)) = (std::env::current_dir(), home_dir()) else {
        return false;
    };
    match (fs_canon(&cwd), fs_canon(&home)) {
        (Some(c), Some(h)) => c == h,
        _ => cwd == home,
    }
}

fn fs_canon(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok()
}
