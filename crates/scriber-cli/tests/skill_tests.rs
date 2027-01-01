//! Unit tests for the skill templates: per-flavor frontmatter, the idempotency
//! markers, agent guardrails, and the plugin manifest.

use scriber_cli::skill::templates::{self, Flavor};

const CL: &str = "- `scriber sessions` — Browse and filter coding sessions";

#[test]
fn claude_code_frontmatter_has_allowed_tools_and_hint() {
    let md = templates::skill_md(Flavor::ClaudeCode, CL);
    assert!(md.starts_with("---\nname: scriber\n"));
    assert!(md.contains("allowed-tools: Bash(scriber:*)"));
    assert!(md.contains("argument-hint:"));
    assert!(md.contains("license: MIT"));
    assert!(md.contains(CL), "body carries the command list");
    assert!(md.contains("Agent Guardrails"));
    assert!(md.contains("24 coding-agent harnesses"));
}

#[test]
fn agent_skills_frontmatter_is_minimal() {
    let md = templates::skill_md(Flavor::AgentSkills, CL);
    assert!(md.contains("name: scriber"));
    assert!(md.contains("description:"));
    assert!(!md.contains("allowed-tools"));
    assert!(!md.contains("argument-hint"));
}

#[test]
fn pi_frontmatter_has_allowed_tools_without_hint() {
    let md = templates::skill_md(Flavor::Pi, CL);
    assert!(md.contains("allowed-tools: Bash(scriber:*)"));
    assert!(!md.contains("argument-hint"));
}

#[test]
fn openclaw_frontmatter_is_agent_skills_compatible() {
    let md = templates::skill_md(Flavor::OpenClaw, CL);
    assert!(md.contains("name: scriber"));
    assert!(md.contains("OpenClaw"));
    assert!(md.contains("Antigravity"));
    assert!(md.contains("Cursor"));
    assert!(md.contains("Never run `scriber watch`"));
    assert!(!md.contains("allowed-tools"));
    assert!(!md.contains("argument-hint"));
}

#[test]
fn agents_block_is_wrapped_in_idempotency_markers() {
    let block = templates::agents_block(CL);
    assert!(block.starts_with(templates::AGENTS_START));
    assert!(block.trim_end().ends_with(templates::AGENTS_END));
    assert!(block.contains(CL));
}

#[test]
fn plugin_json_is_valid_and_versioned() {
    let manifest: serde_json::Value =
        serde_json::from_str(&templates::plugin_json()).expect("valid JSON manifest");
    assert_eq!(manifest["name"], "scriber");
    assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
    assert!(
        manifest["description"]
            .as_str()
            .unwrap()
            .contains("scriber")
    );
    assert!(manifest["_scriber_managed"].is_string());
}

#[test]
fn managed_skill_checksum_detects_edits_and_allows_unmodified_upgrades() {
    use std::path::Path;

    let skill_path = Path::new("SKILL.md");
    for flavor in [
        Flavor::ClaudeCode,
        Flavor::AgentSkills,
        Flavor::Pi,
        Flavor::OpenClaw,
    ] {
        let rendered = templates::skill_md(flavor, CL);
        assert!(
            scriber_cli::skill::is_unmodified_managed_file(skill_path, rendered.as_bytes()),
            "freshly rendered {flavor:?} skill must verify as unmodified managed"
        );
        // Any 1-line user edit before the marker must fail verification.
        let edited = rendered.replace("## Pricing Notes", "## Custom Local Notes");
        assert!(
            !scriber_cli::skill::is_unmodified_managed_file(skill_path, edited.as_bytes()),
            "edited {flavor:?} skill must be protected"
        );
        // Appending text after the marker must also fail verification.
        let appended = format!("{rendered}\nMy extra instructions\n");
        assert!(
            !scriber_cli::skill::is_unmodified_managed_file(skill_path, appended.as_bytes()),
            "appended {flavor:?} skill must be protected"
        );
    }

    // Edited or marker-stripped legacy skill MUST be protected (only exact
    // released pre-marker hashes auto-upgrade without --force).
    let edited_legacy = "---\nname: scriber\ndescription: old\n---\n\n# scriber — Multi-Provider\nRun `scriber <command> --help` for full flags.\n## Agent Guardrails\nTeam custom rule.\n";
    assert!(
        !scriber_cli::skill::is_unmodified_managed_file(skill_path, edited_legacy.as_bytes()),
        "edited legacy skill must be protected"
    );
    let stripped = rendered_without_marker(&templates::skill_md(Flavor::ClaudeCode, CL));
    assert!(
        !scriber_cli::skill::is_unmodified_managed_file(skill_path, stripped.as_bytes()),
        "marker-stripped skill must be protected"
    );
    let custom = "---\nname: scriber\ndescription: mine\n---\n\n# Custom workflow\n";
    assert!(!scriber_cli::skill::is_unmodified_managed_file(
        skill_path,
        custom.as_bytes()
    ));

    // Plugin manifest checksum detects edits, upgrades exact released v0.23.0
    // manifests, and rejects modified/unknown pre-marker manifests.
    let plugin_path = Path::new("plugin.json");
    let manifest = templates::plugin_json();
    assert!(scriber_cli::skill::is_unmodified_managed_file(
        plugin_path,
        manifest.as_bytes()
    ));
    let edited_manifest = manifest.replace("James Brink", "Custom Maintainer");
    assert!(!scriber_cli::skill::is_unmodified_managed_file(
        plugin_path,
        edited_manifest.as_bytes()
    ));
    let mut legacy_v023: serde_json::Value = serde_json::from_str(&manifest).unwrap();
    legacy_v023
        .as_object_mut()
        .unwrap()
        .remove("_scriber_managed");
    legacy_v023["version"] = serde_json::Value::String("0.23.0".to_string());
    let legacy_v023_str = serde_json::to_string_pretty(&legacy_v023).unwrap();
    assert!(
        scriber_cli::skill::is_unmodified_managed_file(plugin_path, legacy_v023_str.as_bytes()),
        "exact released v0.23.0 plugin.json must auto-upgrade without --force"
    );
    let custom_manifest =
        r#"{"name":"scriber","repository":"https://github.com/utensils/scriber"}"#;
    assert!(!scriber_cli::skill::is_unmodified_managed_file(
        plugin_path,
        custom_manifest.as_bytes()
    ));
}

fn rendered_without_marker(text: &str) -> String {
    text.lines()
        .filter(|l| !l.starts_with(templates::MANAGED_MARKER_PREFIX))
        .collect::<Vec<_>>()
        .join("\n")
}
