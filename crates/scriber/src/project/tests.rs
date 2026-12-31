use super::*;

use std::fs;

use tempfile::TempDir;

#[test]

fn normalizes_git_remote_urls() {
    assert_eq!(
        normalize_repo_remote("git@github.com:utensils/scriber.git").as_deref(),
        Some("github.com/utensils/scriber")
    );

    assert_eq!(
        normalize_repo_remote("https://github.com/Utensils/Scriber.git").as_deref(),
        Some("github.com/utensils/scriber")
    );

    assert_eq!(
        normalize_repo_remote("ssh://git@github.com:22/utensils/scriber").as_deref(),
        Some("github.com/utensils/scriber")
    );

    assert_eq!(
        normalize_repo_remote("utensils/scriber").as_deref(),
        Some("github.com/utensils/scriber")
    );

    assert_eq!(normalize_repo_remote(""), None);
}

#[test]

fn resolves_real_git_worktree_and_subdirectory_without_git_subprocess() {
    let tmp = TempDir::new().unwrap();

    let main_repo = tmp.path().join("Projects/utensils/mold");

    let main_git = main_repo.join(".git");

    let wt_gitdir = main_git.join("worktrees/feat-fast");

    fs::create_dir_all(&wt_gitdir).unwrap();

    fs::write(
        main_git.join("config"),
        "[remote \"origin\"]\n\turl = git@github.com:utensils/mold.git\n",
    )
    .unwrap();

    fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();

    let wt_dir = tmp.path().join("external/wt/feat-fast");

    let wt_sub = wt_dir.join("crates/core");

    fs::create_dir_all(&wt_sub).unwrap();

    fs::write(
        wt_dir.join(".git"),
        format!("gitdir: {}\n", wt_gitdir.display()),
    )
    .unwrap();

    let main_sub = main_repo.join("crates/cli");

    fs::create_dir_all(&main_sub).unwrap();

    let canonical_main = clean_path_str(&fs::canonicalize(&main_repo).unwrap().to_string_lossy());

    let mut resolver = ProjectResolver::default();

    let from_wt = resolver.resolve(&wt_sub.to_string_lossy(), None);

    assert_eq!(from_wt.project_root, canonical_main);

    assert_eq!(from_wt.worktree_name.as_deref(), Some("feat-fast"));

    assert_eq!(
        from_wt.repo_remote.as_deref(),
        Some("github.com/utensils/mold")
    );

    let from_sub = resolver.resolve(&main_sub.to_string_lossy(), None);

    assert_eq!(from_sub.project_root, canonical_main);

    assert_eq!(from_sub.worktree_name, None);
}

#[test]

fn resolves_deleted_codex_omp_external_and_scratchpad_worktrees() {
    let mut resolver = ProjectResolver::default();

    resolver.register_known_root(
        "/Users/alice/Projects/utensils/mold",
        Some("github.com/utensils/mold"),
    );

    resolver.register_known_root("/Users/alice/Projects/acme/omp-factory", None);

    // Deleted Codex worktree links to mold via known root basename.

    let codex = resolver.resolve("/Users/alice/.codex/worktrees/a8e60e6f/mold", None);

    assert_eq!(codex.project_root, "/Users/alice/Projects/utensils/mold");

    assert_eq!(codex.worktree_name.as_deref(), Some("a8e60e6f"));

    // Deleted external worktree links via `/worktrees/<repo>/wt/<wt>`.

    let ext = resolver.resolve(
        "/Volumes/External/worktrees/omp-factory/wt/factory-issue-42",
        None,
    );

    assert_eq!(ext.project_root, "/Users/alice/Projects/acme/omp-factory");

    assert_eq!(ext.worktree_name.as_deref(), Some("factory-issue-42"));

    // Deleted OMP worktree links via unambiguous suffix match (`factory` -> `omp-factory`).

    let omp = resolver.resolve("/Users/alice/.omp/wt/factory-_main", None);

    assert_eq!(omp.project_root, "/Users/alice/Projects/acme/omp-factory");

    assert_eq!(omp.worktree_name.as_deref(), Some("factory-_main"));

    // Deleted Claude scratchpad decodes embedded project path.

    let scratch = resolver.resolve(
        "/private/tmp/claude-501/-Users-alice-Projects-utensils-mold/uuid-1/scratchpad/main-ro",
        None,
    );

    assert_eq!(scratch.project_root, "/Users/alice/Projects/utensils/mold");

    assert_eq!(scratch.worktree_name.as_deref(), Some("scratchpad"));
}

#[test]

fn user_override_prefix_wins_over_heuristics() {
    let mut overrides = BTreeMap::new();

    overrides.insert(
        "/Users/alice/.omp/wt/custom-*".to_string(),
        "/Users/alice/Projects/acme/custom-app".to_string(),
    );

    let mut resolver = ProjectResolver::new(&overrides);

    let res = resolver.resolve("/Users/alice/.omp/wt/custom-feature", None);

    assert_eq!(res.project_root, "/Users/alice/Projects/acme/custom-app");

    assert_eq!(res.worktree_name.as_deref(), Some("custom-feature"));
}
