use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::process::Stdio;

use anyhow::{Context, Result, bail};

use super::config::{RemoteProbe, RemoteTarget};
use super::specs::{
    REMOTE_PROVIDER_SPECS, RemoteOs, validate_remote_any_path, validate_remote_binary_path,
    validate_remote_extra_dir, validate_remote_home_path,
};
use super::ssh::{
    REMOTE_PROBE_PATH_LINE, build_remote_shell_arg, build_ssh_command, sh_single_quote,
};
use crate::filter::ProviderKind;

pub(super) const PROBE_BEGIN: &str = "___SCRIBER_PROBE_BEGIN___";
pub(super) const PROBE_END: &str = "___SCRIBER_PROBE_END___";
pub(super) const MANIFEST_BEGIN: &str = "___SCRIBER_MANIFEST_BEGIN___";
pub(super) const MANIFEST_END: &str = "___SCRIBER_MANIFEST_END___";

/// Run a single-RTT POSIX `sh` probe over SSH to collect remote OS, hostname,
/// machine ID, `$HOME`, tool availability, and the exact NUL-delimited file
/// manifest for every enabled provider.
pub fn probe_remote(target: &RemoteTarget) -> Result<RemoteProbe> {
    let remote_home_override = match target.remote_home.as_deref() {
        Some(h) => Some(validate_remote_home_path(h)?),
        None => None,
    };
    let script = build_probe_script(
        &target.providers,
        &target.extra_dirs,
        remote_home_override.as_deref(),
    )?;
    let shell_arg = build_remote_shell_arg(target)?;

    let mut cmd = build_ssh_command(target);
    cmd.arg("--")
        .arg(&target.ssh_target)
        .arg(&shell_arg)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawning ssh probe to {}", target.ssh_target))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(script.as_bytes())?;
    }
    let output = child
        .wait_with_output()
        .with_context(|| format!("waiting for ssh probe on {}", target.ssh_target))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "ssh probe to {} failed ({}): {}",
            target.ssh_target,
            output.status,
            stderr.trim()
        );
    }

    parse_probe_output(&output.stdout, &target.providers, &target.extra_dirs)
}

/// Build the static POSIX `sh` probe script fed to `sh -s` over stdin.
pub(super) fn build_probe_script(
    filter_providers: &[ProviderKind],
    extra_dirs: &BTreeMap<String, Vec<String>>,
    remote_home_override: Option<&str>,
) -> Result<String> {
    let mut s = String::from("set +e\n");
    if let Some(rh) = remote_home_override {
        s.push_str(&format!("HOME={}\nexport HOME\n", sh_single_quote(rh)));
    }
    s.push_str(&format!("printf '%s\\n' '{PROBE_BEGIN}'\n"));
    s.push_str("OS_NAME=$(uname -s 2>/dev/null || echo Unknown)\n");
    s.push_str("printf 'OS=%s\\n' \"$OS_NAME\"\n");
    s.push_str("HOST_NAME=$(hostname -s 2>/dev/null || hostname 2>/dev/null || true)\n");
    s.push_str("printf 'HOSTNAME=%s\\n' \"$HOST_NAME\"\n");
    s.push_str("USER_NAME=$(id -un 2>/dev/null || printf '%s' \"$USER\")\n");
    s.push_str("printf 'USER=%s\\n' \"$USER_NAME\"\n");
    s.push_str("printf 'HOME=%s\\n' \"$HOME\"\n");
    s.push_str(
        r#"MID=""
if [ -r /etc/machine-id ]; then
  MID=$(tr -d '[:space:]' < /etc/machine-id 2>/dev/null)
elif [ -r /var/lib/dbus/machine-id ]; then
  MID=$(tr -d '[:space:]' < /var/lib/dbus/machine-id 2>/dev/null)
elif [ "$OS_NAME" = "Darwin" ] && command -v ioreg >/dev/null 2>&1; then
  MID=$(ioreg -rd1 -c IOPlatformExpertDevice 2>/dev/null | awk -F'"' '/IOPlatformUUID/{print $4; exit}')
fi
printf 'MACHINE_ID=%s\n' "$MID"
# Probe rsync BEFORE augmenting PATH so HAS_RSYNC reflects the exact PATH that
# `rsync` / `sudo -n -u <user> -H rsync` actually runs under (falls back cleanly
# to the SSH stream when rsync lives only in a user-local profile).
if command -v rsync >/dev/null 2>&1; then printf 'HAS_RSYNC=1\n'; else printf 'HAS_RSYNC=0\n'; fi
"#,
    );
    s.push_str(REMOTE_PROBE_PATH_LINE);
    s.push_str(
        r#"if command -v sqlite3 >/dev/null 2>&1; then printf 'HAS_SQLITE3=1\n'; else printf 'HAS_SQLITE3=0\n'; fi
SCRIBER_BIN=$(command -v scriber 2>/dev/null || true)
printf 'SCRIBER_BIN=%s\n' "$SCRIBER_BIN"
"#,
    );
    s.push_str(&format!("printf '%s\\n' '{MANIFEST_BEGIN}'\n"));
    s.push_str("cd \"$HOME\" 2>/dev/null || exit 0\n");

    // Helper function emitting `provider\trel_path\0` for files matching a find
    // predicate, plus `ROOT_ERR\tprovider\0` when `find` encounters errors (M12).
    s.push_str(
        r#"emit_find() {
  prov="$1"
  root="$2"
  shift 2
  if [ ! -d "$root" ]; then
    [ -e "$root" ] && printf 'ROOT_ERR\t%s\0' "$prov"
    return 0
  fi
  if [ ! -r "$root" ] || [ ! -x "$root" ]; then
    printf 'ROOT_ERR\t%s\0' "$prov"
    return 0
  fi
  tmp_out=$(mktemp)
  find -H "$root" -type f "$@" -print >"$tmp_out" 2>/dev/null
  rc=$?
  while IFS= read -r f; do
    f="${f#./}"
    printf '%s\t%s\0' "$prov" "$f"
  done <"$tmp_out"
  rm -f "$tmp_out"
  if [ "$rc" -ne 0 ]; then
    printf 'ROOT_ERR\t%s\0' "$prov"
  fi
}
emit_file() {
  prov="$1"
  f="$2"
  [ -f "$f" ] && printf '%s\t%s\0' "$prov" "$f"
}
emit_find_aider() {
  root="$1"
  if [ -f "$root" ]; then
    emit_file aider "$root"
    return 0
  fi
  [ -d "$root" ] || return 0
  emit_file aider "$root/.aider.chat.history.md"
  tmp_out=$(mktemp)
  find -H "$root" -mindepth 1 -maxdepth 6 '(' -name .git -o -name node_modules -o -name target -o -name .venv -o -name venv -o -name dist -o -name build -o -name .next -o -name .cache -o -name vendor ')' -prune -o -type f -name '.aider.chat.history.md' -print >"$tmp_out" 2>/dev/null
  rc=$?
  while IFS= read -r f; do
    f="${f#./}"
    [ -n "$f" ] && [ "$f" != "$root/.aider.chat.history.md" ] && printf 'aider\t%s\0' "$f"
  done <"$tmp_out"
  rm -f "$tmp_out"
  if [ "$rc" -ne 0 ]; then
    printf 'ROOT_ERR\taider\0'
  fi
}
"#,
    );

    let want = |k: ProviderKind| filter_providers.is_empty() || filter_providers.contains(&k);

    if want(ProviderKind::Claude) {
        s.push_str("emit_find claude '.claude/projects' -name '*.jsonl'\n");
    }
    if want(ProviderKind::Codex) {
        s.push_str(
            "emit_find codex '.codex/sessions' '(' -name '*.jsonl' -o -name '*.jsonl.zst' ')'\n",
        );
        s.push_str("emit_find codex '.codex/archived_sessions' '(' -name '*.jsonl' -o -name '*.jsonl.zst' ')'\n");
    }
    if want(ProviderKind::Copilot) {
        s.push_str("emit_find copilot '.copilot/session-state' '(' -name 'events.jsonl' -o -name 'workspace.yaml' ')'\n");
    }
    if want(ProviderKind::CopilotVscode) {
        s.push_str(
            r#"for base in '.config/Code/User' '.config/Code - Insiders/User' 'Library/Application Support/Code/User' 'Library/Application Support/Code - Insiders/User'; do
  emit_find copilot-vscode "$base/workspaceStorage" '(' -name 'workspace.json' -o -path '*/chatSessions/*.json' -o -path '*/chatSessions/*.jsonl' ')'
  emit_find copilot-vscode "$base/globalStorage/emptyWindowChatSessions" '(' -name '*.json' -o -name '*.jsonl' ')'
done
"#,
        );
    }
    if want(ProviderKind::OpenClaw) {
        s.push_str("emit_find openclaw '.openclaw/agents' '(' -name '*.jsonl' -o -name 'sessions.json' ')'\n");
    }
    if want(ProviderKind::Pi) {
        s.push_str("emit_find pi '.pi/agent/sessions' -name '*.jsonl'\n");
    }
    if want(ProviderKind::Omp) {
        s.push_str("emit_find omp '.omp/agent/sessions' -name '*.jsonl'\n");
        s.push_str("emit_find omp '.local/share/omp/sessions' -name '*.jsonl'\n");
        s.push_str("emit_find omp 'Library/Application Support/omp/sessions' -name '*.jsonl'\n");
    }
    if want(ProviderKind::Gemini) {
        s.push_str("emit_find gemini '.gemini/tmp' '(' -path '*/chats/*.json' -o -path '*/chats/*.jsonl' -o -name '.project_root' ')'\n");
    }
    if want(ProviderKind::OpenCode) {
        s.push_str("emit_file opencode '.local/share/opencode/opencode.db'\n");
        s.push_str("emit_file opencode '.local/share/opencode/opencode.db-wal'\n");
        s.push_str("emit_find opencode '.local/share/opencode/storage' -name '*.json'\n");
    }
    if want(ProviderKind::Cline) {
        s.push_str("emit_find cline '.cline/data/sessions' -name '*.json'\n");
        s.push_str(
            r#"for base in '.config/Code/User/globalStorage/saoudrizwan.claude-dev' '.config/Cursor/User/globalStorage/saoudrizwan.claude-dev' 'Library/Application Support/Code/User/globalStorage/saoudrizwan.claude-dev' 'Library/Application Support/Cursor/User/globalStorage/saoudrizwan.claude-dev'; do
  emit_find cline "$base" '(' -name 'ui_messages.json' -o -name 'api_conversation_history.json' -o -name 'taskHistory.json' -o -name 'task_metadata.json' -o -name 'history_item.json' ')'
done
"#,
        );
    }
    if want(ProviderKind::Roo) {
        s.push_str(
            r#"for base in '.config/Code/User/globalStorage/rooveterinaryinc.roo-cline' '.config/Cursor/User/globalStorage/rooveterinaryinc.roo-cline' 'Library/Application Support/Code/User/globalStorage/rooveterinaryinc.roo-cline' 'Library/Application Support/Cursor/User/globalStorage/rooveterinaryinc.roo-cline'; do
  emit_find roo "$base" '(' -name 'ui_messages.json' -o -name 'api_conversation_history.json' -o -name 'taskHistory.json' -o -name 'task_metadata.json' -o -name 'history_item.json' ')'
done
"#,
        );
    }
    if want(ProviderKind::Antigravity) {
        s.push_str(
            r#"for base in '.gemini/antigravity-cli' '.gemini/antigravity'; do
  emit_file antigravity "$base/conversation_summaries.db"
  emit_file antigravity "$base/conversation_summaries.db-wal"
  emit_find antigravity "$base/brain" -path '*/.system_generated/logs/transcript.jsonl'
done
"#,
        );
    }
    if want(ProviderKind::Cursor) {
        s.push_str(
            r#"for base in '.config/Cursor/User' 'Library/Application Support/Cursor/User'; do
  emit_file cursor "$base/globalStorage/state.vscdb"
  emit_file cursor "$base/globalStorage/state.vscdb-wal"
  emit_find cursor "$base/workspaceStorage" '(' -name 'workspace.json' -o -name 'state.vscdb' -o -name 'state.vscdb-wal' ')'
done
emit_find cursor '.cursor/projects' '(' -path '*/agent-transcripts/*.jsonl' -o -path '*/agent-transcripts/*.json' ')'
"#,
        );
    }
    if want(ProviderKind::Goose) {
        s.push_str("emit_find goose '.local/share/goose/sessions' '(' -name '*.db' -o -name '*.db-wal' -o -name '*.jsonl' ')'\n");
    }
    if want(ProviderKind::Zed) {
        s.push_str(
            "emit_find zed '.local/share/zed/threads' '(' -name '*.db' -o -name '*.db-wal' ')'\n",
        );
        s.push_str("emit_find zed 'Library/Application Support/Zed/threads' '(' -name '*.db' -o -name '*.db-wal' ')'\n");
    }
    if want(ProviderKind::Kilo) {
        s.push_str("emit_file kilo '.local/share/kilo/kilo.db'\n");
        s.push_str("emit_file kilo '.local/share/kilo/kilo.db-wal'\n");
        s.push_str(
            r#"for base in '.config/Code/User/globalStorage/kilocode.kilo-code' '.config/Cursor/User/globalStorage/kilocode.kilo-code' 'Library/Application Support/Code/User/globalStorage/kilocode.kilo-code' 'Library/Application Support/Cursor/User/globalStorage/kilocode.kilo-code'; do
  emit_find kilo "$base" '(' -name 'ui_messages.json' -o -name 'api_conversation_history.json' -o -name 'taskHistory.json' -o -name 'task_metadata.json' -o -name 'history_item.json' ')'
done
"#,
        );
    }
    if want(ProviderKind::Droid) {
        s.push_str("emit_find droid '.factory/sessions' '(' -name '*.jsonl' -o -name '*.settings.json' ')'\n");
    }
    if want(ProviderKind::Kiro) {
        s.push_str("emit_find kiro '.kiro/sessions/cli' -name '*.jsonl'\n");
        s.push_str("emit_find kiro '.aws/amazonq' -name '*.jsonl'\n");
        s.push_str("emit_file kiro '.aws/amazonq/data.sqlite3'\n");
        s.push_str("emit_file kiro '.aws/amazonq/data.sqlite3-wal'\n");
        s.push_str("emit_file kiro '.local/share/kiro-cli/data.sqlite3'\n");
        s.push_str("emit_file kiro '.local/share/kiro-cli/data.sqlite3-wal'\n");
        s.push_str("emit_file kiro '.local/share/amazon-q/data.sqlite3'\n");
        s.push_str("emit_file kiro '.local/share/amazon-q/data.sqlite3-wal'\n");
        s.push_str("emit_file kiro 'Library/Application Support/kiro-cli/data.sqlite3'\n");
        s.push_str("emit_file kiro 'Library/Application Support/kiro-cli/data.sqlite3-wal'\n");
        s.push_str("emit_file kiro 'Library/Application Support/amazon-q/data.sqlite3'\n");
        s.push_str("emit_file kiro 'Library/Application Support/amazon-q/data.sqlite3-wal'\n");
    }
    if want(ProviderKind::Vibe) {
        s.push_str("emit_find vibe '.vibe/logs/session' '(' -name 'messages.jsonl' -o -name 'meta.json' ')'\n");
    }
    if want(ProviderKind::Crush) {
        s.push_str("emit_file crush '.local/share/crush/crush.db'\n");
        s.push_str("emit_file crush '.local/share/crush/crush.db-wal'\n");
    }
    if want(ProviderKind::OpenHands) {
        s.push_str("emit_find openhands '.openhands/conversations' '(' -name 'base_state.json' -o -path '*/events/*.json' ')'\n");
        s.push_str("emit_find openhands '.openhands/agent-canvas/dev_conversations' '(' -name 'base_state.json' -o -path '*/events/*.json' ')'\n");
    }
    if want(ProviderKind::Qwen) {
        s.push_str("emit_find qwen '.qwen/projects' '(' -path '*/chats/*.jsonl' -o -path '*/chats/*.json' -o -name '.project_root' ')'\n");
        s.push_str("emit_find qwen '.qwen/tmp' '(' -path '*/chats/session-*.json' -o -path '*/chats/session-*.jsonl' -o -name '.project_root' ')'\n");
    }
    if want(ProviderKind::Continue) {
        s.push_str("emit_find continue '.continue/sessions' -name '*.json'\n");
    }
    if want(ProviderKind::Aider) {
        s.push_str("emit_file aider '.aider.chat.history.md'\n");
    }

    append_extra_dir_probes(&mut s, filter_providers, extra_dirs)?;

    s.push_str(&format!("printf '\\n%s\\n' '{MANIFEST_END}'\n"));
    s.push_str(&format!("printf '%s\\n' '{PROBE_END}'\n"));
    Ok(s)
}

fn append_extra_dir_probes(
    s: &mut String,
    filter_providers: &[ProviderKind],
    extra_dirs: &BTreeMap<String, Vec<String>>,
) -> Result<()> {
    for (prov_id, dirs) in extra_dirs {
        let Some(kind) = ProviderKind::ALL
            .iter()
            .copied()
            .find(|k| k.id() == prov_id)
        else {
            bail!("unknown provider {prov_id:?} in extra_dirs");
        };
        if !filter_providers.is_empty() && !filter_providers.contains(&kind) {
            continue;
        }
        for dir in dirs {
            let clean = validate_remote_extra_dir(dir)?;
            let escaped = sh_single_quote(&clean);
            if kind == ProviderKind::Aider {
                s.push_str(&format!("emit_find_aider {escaped}\n"));
            } else if kind == ProviderKind::Antigravity {
                let db = sh_single_quote(&format!("{clean}/conversation_summaries.db"));
                let wal = sh_single_quote(&format!("{clean}/conversation_summaries.db-wal"));
                let brain = sh_single_quote(&format!("{clean}/brain"));
                s.push_str(&format!("emit_file antigravity {db}\n"));
                s.push_str(&format!("emit_file antigravity {wal}\n"));
                s.push_str(&format!(
                    "emit_find antigravity {brain} -path '*/.system_generated/logs/transcript.jsonl'\n"
                ));
            } else {
                s.push_str(&format!(
                    "emit_find {prov_id} {escaped} '(' -name '*.jsonl' -o -name '*.jsonl.zst' -o -name '*.json' -o -name '*.db' -o -name '*.db-wal' -o -name '*.vscdb' -o -name '*.vscdb-wal' -o -name '*.sqlite3' -o -name '*.sqlite3-wal' ')'\n"
                ));
            }
        }
    }
    Ok(())
}

/// Parse the sentinel-delimited probe stdout into a validated [`RemoteProbe`].
pub fn parse_probe_output(
    stdout: &[u8],
    filter_providers: &[ProviderKind],
    extra_dirs: &BTreeMap<String, Vec<String>>,
) -> Result<RemoteProbe> {
    let begin_marker = format!("{PROBE_BEGIN}\n");
    let end_marker = PROBE_END;
    let manifest_begin = format!("{MANIFEST_BEGIN}\n");
    let manifest_end = format!("\n{MANIFEST_END}");

    let start = find_bytes(stdout, begin_marker.as_bytes()).context(
        "remote probe output missing start sentinel (check SSH connectivity or remote shell)",
    )? + begin_marker.len();
    let end = find_bytes(&stdout[start..], end_marker.as_bytes())
        .map(|off| start + off)
        .context("remote probe output truncated (missing end sentinel)")?;
    let body = &stdout[start..end];

    let m_start_rel = find_bytes(body, manifest_begin.as_bytes())
        .context("remote probe output missing manifest start sentinel")?;
    let header_bytes = &body[..m_start_rel];
    let manifest_payload_start = m_start_rel + manifest_begin.len();
    let m_end_rel = find_bytes(&body[manifest_payload_start..], manifest_end.as_bytes())
        .map(|off| manifest_payload_start + off)
        .context("remote probe output missing manifest end sentinel")?;
    let manifest_bytes = &body[manifest_payload_start..m_end_rel];

    let mut os = RemoteOs::Other;
    let mut hostname = None;
    let mut user = None;
    let mut home = String::new();
    let mut machine_id = None;
    let mut has_rsync = false;
    let mut has_sqlite3 = false;
    let mut remote_scriber_bin = None;

    for line in String::from_utf8_lossy(header_bytes).lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k {
            "OS" => os = RemoteOs::from_uname(v),
            "HOSTNAME" if !v.is_empty() => hostname = Some(v.to_string()),
            "USER" if !v.is_empty() => user = Some(v.to_string()),
            "HOME" => home = v.to_string(),
            "MACHINE_ID" if !v.is_empty() => machine_id = Some(v.to_ascii_lowercase()),
            "HAS_RSYNC" => has_rsync = v == "1",
            "HAS_SQLITE3" => has_sqlite3 = v == "1",
            "SCRIBER_BIN" if !v.is_empty() && validate_remote_binary_path(v).is_ok() => {
                remote_scriber_bin = Some(v.to_string());
            }
            _ => {}
        }
    }

    if home.is_empty() || !home.starts_with('/') {
        bail!("remote probe reported invalid $HOME: {home:?}");
    }

    // Build allowlist of relative root prefixes per provider.
    let mut allowed_roots: HashMap<&str, Vec<String>> = HashMap::new();
    for spec in REMOTE_PROVIDER_SPECS {
        if !filter_providers.is_empty() && !filter_providers.contains(&spec.kind) {
            continue;
        }
        let mut roots: Vec<String> = spec
            .roots_for(os)
            .iter()
            .map(|r| (*r).to_string())
            .collect();
        if let Some(extras) = extra_dirs.get(spec.kind.id()) {
            for e in extras {
                if let Ok(clean) = validate_remote_extra_dir(e) {
                    roots.push(clean);
                }
            }
        }
        allowed_roots.insert(spec.kind.id(), roots);
    }

    let home_prefix = home.trim_end_matches('/');
    let mut seen_canonical: BTreeSet<(String, String)> = BTreeSet::new();
    let mut files_by_provider: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut errored_providers: BTreeSet<String> = BTreeSet::new();
    for entry in manifest_bytes.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let Ok(text) = std::str::from_utf8(entry) else {
            continue;
        };
        let Some((prov, raw_rel)) = text.split_once('\t') else {
            continue;
        };
        if prov == "ROOT_ERR" {
            if allowed_roots.contains_key(raw_rel) {
                errored_providers.insert(raw_rel.to_string());
            }
            continue;
        }
        let Some(roots) = allowed_roots.get(prov) else {
            continue;
        };
        let Ok(rel) = validate_remote_any_path(raw_rel) else {
            continue;
        };
        let under_allowed = roots
            .iter()
            .any(|root| rel == *root || rel.starts_with(&format!("{root}/")));
        if !under_allowed {
            continue;
        }
        let canonical_abs = if rel.starts_with('/') {
            rel.clone()
        } else {
            format!("{home_prefix}/{rel}")
        };
        if !seen_canonical.insert((prov.to_string(), canonical_abs)) {
            continue;
        }
        files_by_provider
            .entry(prov.to_string())
            .or_default()
            .push(rel);
    }
    for files in files_by_provider.values_mut() {
        files.sort();
        files.dedup();
    }

    Ok(RemoteProbe {
        os,
        hostname,
        user,
        home,
        machine_id,
        has_rsync,
        has_sqlite3,
        remote_scriber_bin,
        files_by_provider,
        errored_providers,
    })
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}
