use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;

use super::config::RemoteOs;
use super::specs::{REMOTE_PROVIDER_SPECS, validate_remote_rel_path};
use crate::filter::ProviderKind;
use crate::providers::{
    AntigravityProvider, ClaudeProvider, ClineProvider, CodexProvider, CopilotProvider,
    CopilotVscodeProvider, CrushProvider, CursorProvider, DroidProvider, GeminiProvider,
    GooseProvider, KiloProvider, KiroProvider, OmpProvider, OpenClawProvider, OpenCodeProvider,
    OpenHandsProvider, PiProvider, Provider, RooProvider, VibeProvider, ZedProvider,
};
use crate::store::SessionStore;

/// Build `Vec<Provider>` rooted at a local mirror directory for a remote host.
/// Also usable directly in tests and library callers with pre-mirrored roots.
pub fn build_mirror_providers(
    mirror_dir: &Path,
    os: RemoteOs,
    extra_dirs: &BTreeMap<String, Vec<String>>,
    filter_providers: &[ProviderKind],
) -> Result<Vec<Provider>> {
    let want = |k: ProviderKind| filter_providers.is_empty() || filter_providers.contains(&k);
    let mut out = Vec::new();

    let attach_extras = |provider: Provider, id: &str| -> Provider {
        let dirs: Vec<PathBuf> = extra_dirs
            .get(id)
            .into_iter()
            .flatten()
            .filter_map(|rel| validate_remote_rel_path(rel).ok())
            .map(|rel| mirror_dir.join(rel))
            .filter(|p| p.exists())
            .collect();
        provider.with_session_dirs(dirs)
    };

    if want(ProviderKind::Claude) {
        let root = mirror_dir.join(".claude/projects");
        let p = attach_extras(
            Provider::Claude(ClaudeProvider::at(SessionStore::at(root))),
            "claude",
        );
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::Codex) {
        let root = mirror_dir.join(".codex");
        let p = attach_extras(Provider::Codex(CodexProvider::at(root)), "codex");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::Copilot) {
        let root = mirror_dir.join(".copilot");
        let p = attach_extras(Provider::Copilot(CopilotProvider::at(root)), "copilot");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::CopilotVscode) {
        let roots = REMOTE_PROVIDER_SPECS
            .iter()
            .find(|s| s.kind == ProviderKind::CopilotVscode)
            .map(|s| s.roots_for(os))
            .unwrap_or(&[]);
        let existing: Vec<PathBuf> = roots
            .iter()
            .map(|r| mirror_dir.join(r))
            .filter(|p| p.exists())
            .collect();
        if let Some((first, rest)) = existing.split_first() {
            let mut p = Provider::CopilotVscode(CopilotVscodeProvider::at(first.clone()));
            if !rest.is_empty() {
                p = p.with_session_dirs(rest.to_vec());
            }
            p = attach_extras(p, "copilot-vscode");
            if p.enabled() {
                out.push(p);
            }
        }
    }
    if want(ProviderKind::OpenClaw) {
        let root = mirror_dir.join(".openclaw");
        let p = attach_extras(Provider::OpenClaw(OpenClawProvider::at(root)), "openclaw");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::Pi) {
        let root = mirror_dir.join(".pi/agent");
        let p = attach_extras(Provider::Pi(PiProvider::at(root)), "pi");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::Omp) {
        let primary = mirror_dir.join(".omp/agent/sessions");
        let alt = match os {
            RemoteOs::MacOs => mirror_dir.join("Library/Application Support/omp/sessions"),
            _ => mirror_dir.join(".local/share/omp/sessions"),
        };
        let mut p = Provider::Omp(OmpProvider::sessions_at(primary));
        if alt.exists() {
            p = p.with_session_dirs(vec![alt]);
        }
        p = attach_extras(p, "omp");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::Gemini) {
        let root = mirror_dir.join(".gemini");
        let p = attach_extras(Provider::Gemini(GeminiProvider::at(root)), "gemini");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::OpenCode) {
        let root = mirror_dir.join(".local/share/opencode");
        let p = attach_extras(Provider::OpenCode(OpenCodeProvider::at(root)), "opencode");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::Cline) {
        let roots = REMOTE_PROVIDER_SPECS
            .iter()
            .find(|s| s.kind == ProviderKind::Cline)
            .map(|s| s.roots_for(os))
            .unwrap_or(&[]);
        let existing: Vec<PathBuf> = roots
            .iter()
            .map(|r| mirror_dir.join(r))
            .filter(|p| p.exists())
            .collect();
        if let Some((first, rest)) = existing.split_first() {
            let mut p = Provider::Cline(ClineProvider::at(first.clone()));
            if !rest.is_empty() {
                p = p.with_session_dirs(rest.to_vec());
            }
            p = attach_extras(p, "cline");
            if p.enabled() {
                out.push(p);
            }
        }
    }
    if want(ProviderKind::Roo) {
        let roots = REMOTE_PROVIDER_SPECS
            .iter()
            .find(|s| s.kind == ProviderKind::Roo)
            .map(|s| s.roots_for(os))
            .unwrap_or(&[]);
        let existing: Vec<PathBuf> = roots
            .iter()
            .map(|r| mirror_dir.join(r))
            .filter(|p| p.exists())
            .collect();
        if let Some((first, rest)) = existing.split_first() {
            let mut p = Provider::Roo(RooProvider::at(first.clone()));
            if !rest.is_empty() {
                p = p.with_session_dirs(rest.to_vec());
            }
            p = attach_extras(p, "roo");
            if p.enabled() {
                out.push(p);
            }
        }
    }
    if want(ProviderKind::Antigravity) {
        let cli_root = mirror_dir.join(".gemini/antigravity-cli");
        let app_root = mirror_dir.join(".gemini/antigravity");
        let mut existing = Vec::new();
        if cli_root.exists() {
            existing.push(cli_root);
        }
        if app_root.exists() {
            existing.push(app_root);
        }
        if let Some((first, rest)) = existing.split_first() {
            let mut p = Provider::Antigravity(AntigravityProvider::at(first.clone()));
            if !rest.is_empty() {
                p = p.with_session_dirs(rest.to_vec());
            }
            p = attach_extras(p, "antigravity");
            if p.enabled() {
                out.push(p);
            }
        }
    }
    if want(ProviderKind::Cursor) {
        let root = match os {
            RemoteOs::MacOs => mirror_dir.join("Library/Application Support/Cursor/User"),
            _ => mirror_dir.join(".config/Cursor/User"),
        };
        let p = attach_extras(Provider::Cursor(CursorProvider::at(root)), "cursor");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::Goose) {
        let root = mirror_dir.join(".local/share/goose/sessions");
        let p = attach_extras(Provider::Goose(GooseProvider::at(root)), "goose");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::Zed) {
        let root = match os {
            RemoteOs::MacOs => mirror_dir.join("Library/Application Support/Zed/threads"),
            _ => mirror_dir.join(".local/share/zed/threads"),
        };
        let p = attach_extras(Provider::Zed(ZedProvider::at(root)), "zed");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::Kilo) {
        let roots = REMOTE_PROVIDER_SPECS
            .iter()
            .find(|s| s.kind == ProviderKind::Kilo)
            .map(|s| s.roots_for(os))
            .unwrap_or(&[]);
        let existing: Vec<PathBuf> = roots
            .iter()
            .map(|r| mirror_dir.join(r))
            .filter(|p| p.exists())
            .collect();
        if let Some((first, rest)) = existing.split_first() {
            let mut p = Provider::Kilo(KiloProvider::at(first.clone()));
            if !rest.is_empty() {
                p = p.with_session_dirs(rest.to_vec());
            }
            p = attach_extras(p, "kilo");
            if p.enabled() {
                out.push(p);
            }
        }
    }
    if want(ProviderKind::Droid) {
        let root = mirror_dir.join(".factory/sessions");
        let p = attach_extras(Provider::Droid(DroidProvider::at(root)), "droid");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::Kiro) {
        let roots = REMOTE_PROVIDER_SPECS
            .iter()
            .find(|s| s.kind == ProviderKind::Kiro)
            .map(|s| s.roots_for(os))
            .unwrap_or(&[]);
        let existing: Vec<PathBuf> = roots
            .iter()
            .map(|r| mirror_dir.join(r))
            .filter(|p| p.exists())
            .collect();
        if let Some((first, rest)) = existing.split_first() {
            let mut p = Provider::Kiro(KiroProvider::at(first.clone()));
            if !rest.is_empty() {
                p = p.with_session_dirs(rest.to_vec());
            }
            p = attach_extras(p, "kiro");
            if p.enabled() {
                out.push(p);
            }
        }
    }
    if want(ProviderKind::Vibe) {
        let root = mirror_dir.join(".vibe/logs/session");
        let p = attach_extras(Provider::Vibe(VibeProvider::at(root)), "vibe");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::Crush) {
        let root = mirror_dir.join(".local/share/crush");
        let p = attach_extras(Provider::Crush(CrushProvider::at(root)), "crush");
        if p.enabled() {
            out.push(p);
        }
    }
    if want(ProviderKind::OpenHands) {
        let primary = mirror_dir.join(".openhands/conversations");
        let alt = mirror_dir.join(".openhands/agent-canvas/dev_conversations");
        let mut p = Provider::OpenHands(OpenHandsProvider::at(primary));
        if alt.exists() {
            p = p.with_session_dirs(vec![alt]);
        }
        p = attach_extras(p, "openhands");
        if p.enabled() {
            out.push(p);
        }
    }

    Ok(out)
}
