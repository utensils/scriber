use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;

use super::specs::{REMOTE_PROVIDER_SPECS, RemoteOs, remote_path_to_mirror_rel};
use crate::filter::ProviderKind;
use crate::providers::{
    AiderProvider, AntigravityProvider, ClaudeProvider, ClineProvider, CodexProvider,
    ContinueProvider, CopilotProvider, CopilotVscodeProvider, CrushProvider, CursorProvider,
    DroidProvider, GeminiProvider, GooseProvider, KiloProvider, KiroProvider, OmpProvider,
    OpenClawProvider, OpenCodeProvider, OpenHandsProvider, PiProvider, Provider, QwenProvider,
    RooProvider, VibeProvider, ZedProvider,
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
    let mut b = MirrorBuilder {
        mirror_dir,
        os,
        extra_dirs,
        filter_providers,
        out: Vec::new(),
    };

    b.push_single(ProviderKind::Claude, "claude", ".claude/projects", |r| {
        Provider::Claude(ClaudeProvider::at(SessionStore::at(r)))
    });
    b.push_single(ProviderKind::Codex, "codex", ".codex", |r| {
        Provider::Codex(CodexProvider::at(r))
    });
    b.push_single(ProviderKind::Copilot, "copilot", ".copilot", |r| {
        Provider::Copilot(CopilotProvider::at(r))
    });
    b.push_spec(ProviderKind::CopilotVscode, "copilot-vscode", |r| {
        Provider::CopilotVscode(CopilotVscodeProvider::at(r))
    });
    b.push_single(ProviderKind::OpenClaw, "openclaw", ".openclaw", |r| {
        Provider::OpenClaw(OpenClawProvider::at(r))
    });
    b.push_single(ProviderKind::Pi, "pi", ".pi/agent", |r| {
        Provider::Pi(PiProvider::at(r))
    });
    let omp_alt = match os {
        RemoteOs::MacOs => "Library/Application Support/omp/sessions",
        _ => ".local/share/omp/sessions",
    };
    b.push_primary_with_alt(
        ProviderKind::Omp,
        "omp",
        ".omp/agent/sessions",
        omp_alt,
        |r| Provider::Omp(OmpProvider::sessions_at(r)),
    );
    b.push_single(ProviderKind::Gemini, "gemini", ".gemini", |r| {
        Provider::Gemini(GeminiProvider::at(r))
    });
    b.push_single(
        ProviderKind::OpenCode,
        "opencode",
        ".local/share/opencode",
        |r| Provider::OpenCode(OpenCodeProvider::at(r)),
    );
    b.push_spec(ProviderKind::Cline, "cline", |r| {
        Provider::Cline(ClineProvider::at(r))
    });
    b.push_spec(ProviderKind::Roo, "roo", |r| {
        Provider::Roo(RooProvider::at(r))
    });
    b.push_existing(
        ProviderKind::Antigravity,
        "antigravity",
        &[".gemini/antigravity-cli", ".gemini/antigravity"],
        |r| Provider::Antigravity(AntigravityProvider::at(r)),
    );
    let cursor_rel = match os {
        RemoteOs::MacOs => "Library/Application Support/Cursor/User",
        _ => ".config/Cursor/User",
    };
    let cursor_cli_dir = mirror_dir.join(".cursor/projects");
    let cursor_ide_dir = mirror_dir.join(cursor_rel);
    if b.want(ProviderKind::Cursor)
        && (cursor_ide_dir.exists()
            || cursor_cli_dir.exists()
            || b.extra_dirs.contains_key("cursor"))
    {
        let cli_opt = cursor_cli_dir.is_dir().then_some(cursor_cli_dir);
        let p = Provider::Cursor(CursorProvider::at_with_cli(cursor_ide_dir, cli_opt));
        let p = b.attach_extras(p, "cursor");
        b.out.push(p);
    }
    b.push_single(
        ProviderKind::Goose,
        "goose",
        ".local/share/goose/sessions",
        |r| Provider::Goose(GooseProvider::at(r)),
    );
    let zed_rel = match os {
        RemoteOs::MacOs => "Library/Application Support/Zed/threads",
        _ => ".local/share/zed/threads",
    };
    b.push_single(ProviderKind::Zed, "zed", zed_rel, |r| {
        Provider::Zed(ZedProvider::at(r))
    });
    b.push_spec(ProviderKind::Kilo, "kilo", |r| {
        Provider::Kilo(KiloProvider::at(r))
    });
    b.push_single(ProviderKind::Droid, "droid", ".factory/sessions", |r| {
        Provider::Droid(DroidProvider::at(r))
    });
    b.push_spec(ProviderKind::Kiro, "kiro", |r| {
        Provider::Kiro(KiroProvider::at(r))
    });
    b.push_single(ProviderKind::Vibe, "vibe", ".vibe/logs/session", |r| {
        Provider::Vibe(VibeProvider::at(r))
    });
    b.push_single(ProviderKind::Crush, "crush", ".local/share/crush", |r| {
        Provider::Crush(CrushProvider::at(r))
    });
    b.push_primary_with_alt(
        ProviderKind::OpenHands,
        "openhands",
        ".openhands/conversations",
        ".openhands/agent-canvas/dev_conversations",
        |r| Provider::OpenHands(OpenHandsProvider::at(r)),
    );
    b.push_existing(
        ProviderKind::Qwen,
        "qwen",
        &[".qwen/projects", ".qwen/tmp"],
        |r| Provider::Qwen(QwenProvider::at(r)),
    );
    b.push_single(
        ProviderKind::Continue,
        "continue",
        ".continue/sessions",
        |r| Provider::Continue(ContinueProvider::at(r)),
    );
    if b.want(ProviderKind::Aider) {
        let mut aider_roots = Vec::new();
        let default_file = mirror_dir.join(".aider.chat.history.md");
        if default_file.exists() {
            aider_roots.push(default_file);
        }
        if let Some(extras) = extra_dirs.get("aider") {
            for rel in extras {
                if let Ok(clean) = remote_path_to_mirror_rel(rel) {
                    let p = mirror_dir.join(clean);
                    if p.exists() {
                        aider_roots.push(p);
                    }
                }
            }
        }
        if !aider_roots.is_empty() {
            b.out.push(Provider::Aider(AiderProvider::at_mirrored(
                aider_roots,
                mirror_dir.to_path_buf(),
            )));
        }
    }

    Ok(b.out)
}

struct MirrorBuilder<'a> {
    mirror_dir: &'a Path,
    os: RemoteOs,
    extra_dirs: &'a BTreeMap<String, Vec<String>>,
    filter_providers: &'a [ProviderKind],
    out: Vec<Provider>,
}

impl MirrorBuilder<'_> {
    fn want(&self, kind: ProviderKind) -> bool {
        self.filter_providers.is_empty() || self.filter_providers.contains(&kind)
    }

    fn extra_mirror_dirs(&self, id: &str) -> Vec<PathBuf> {
        self.extra_dirs
            .get(id)
            .into_iter()
            .flatten()
            .filter_map(|rel| remote_path_to_mirror_rel(rel).ok())
            .map(|rel| self.mirror_dir.join(rel))
            .filter(|p| p.exists())
            .collect()
    }

    fn attach_extras(&self, provider: Provider, id: &str) -> Provider {
        provider.with_session_dirs(self.extra_mirror_dirs(id))
    }

    fn push_if_enabled(&mut self, provider: Provider, id: &str) {
        let p = self.attach_extras(provider, id);
        if p.enabled() {
            self.out.push(p);
        }
    }

    fn push_single(
        &mut self,
        kind: ProviderKind,
        id: &str,
        rel_root: &str,
        make: impl FnOnce(PathBuf) -> Provider,
    ) {
        if !self.want(kind) {
            return;
        }
        let root = self.mirror_dir.join(rel_root);
        self.push_if_enabled(make(root), id);
    }

    fn push_primary_with_alt(
        &mut self,
        kind: ProviderKind,
        id: &str,
        primary_rel: &str,
        alt_rel: &str,
        make: impl FnOnce(PathBuf) -> Provider,
    ) {
        if !self.want(kind) {
            return;
        }
        let mut p = make(self.mirror_dir.join(primary_rel));
        let alt = self.mirror_dir.join(alt_rel);
        if alt.exists() {
            p = p.with_session_dirs(vec![alt]);
        }
        self.push_if_enabled(p, id);
    }

    fn push_existing(
        &mut self,
        kind: ProviderKind,
        id: &str,
        rel_roots: &[&str],
        make: impl FnOnce(PathBuf) -> Provider,
    ) {
        if !self.want(kind) {
            return;
        }
        let existing: Vec<PathBuf> = rel_roots
            .iter()
            .map(|r| self.mirror_dir.join(r))
            .filter(|p| p.exists())
            .collect();
        if let Some((first, rest)) = existing.split_first() {
            let mut p = make(first.clone());
            if !rest.is_empty() {
                p = p.with_session_dirs(rest.to_vec());
            }
            self.push_if_enabled(p, id);
            return;
        }
        // When none of the default roots exist on the remote, still construct
        // the provider from any existing mirrored `extra_dirs` (e.g. a custom
        // Antigravity or Kilo directory under a service account).
        let extras = self.extra_mirror_dirs(id);
        if let Some((first, rest)) = extras.split_first() {
            let mut p = make(first.clone());
            if !rest.is_empty() {
                p = p.with_session_dirs(rest.to_vec());
            }
            if p.enabled() {
                self.out.push(p);
            }
        }
    }

    fn push_spec(&mut self, kind: ProviderKind, id: &str, make: impl FnOnce(PathBuf) -> Provider) {
        let roots = REMOTE_PROVIDER_SPECS
            .iter()
            .find(|s| s.kind == kind)
            .map(|s| s.roots_for(self.os))
            .unwrap_or(&[]);
        self.push_existing(kind, id, roots, make);
    }
}
