//! `status` reports an agent as present only when its CLI is installed. Config
//! files and directories don't count: `install` and sibling tools create them.

use serde_json::Value;
use std::path::PathBuf;
use std::process::Command;

fn exists(home: &std::path::Path, cwd: &std::path::Path, id: &str) -> bool {
    flag(home, cwd, id, "exists")
}

fn flag(home: &std::path::Path, cwd: &std::path::Path, id: &str, field: &str) -> bool {
    let out = Command::new(PathBuf::from(env!("CARGO_BIN_EXE_agent-hooks")))
        .args(["status", "--json", "--socket"])
        .arg(home.join("none.sock"))
        .env("HOME", home)
        // Isolate from the machine running the tests: no agent binary on PATH
        // (`agy` in /usr/bin) and no XDG dir pointing at the real user's plugins.
        .env("PATH", home.join("empty-bin"))
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .env_remove("XDG_CACHE_HOME")
        .current_dir(cwd)
        .output()
        .expect("run status");
    let report: Value = serde_json::from_slice(&out.stdout).expect("status stdout is JSON");
    report["installed_hooks"]
        .as_array()
        .expect("installed_hooks")
        .iter()
        .find(|h| h["id"] == id)
        .unwrap_or_else(|| panic!("no {id} entry"))[field]
        .as_bool()
        .expect("boolean field")
}

#[test]
fn config_left_behind_does_not_count_as_present() {
    let home = tempfile::tempdir().unwrap();
    // Not the repo: some adapters also list cwd-relative project configs.
    let cwd = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join(".qoder")).unwrap();
    std::fs::write(home.path().join(".qoder/settings.json"), "{}").unwrap();

    assert!(!exists(home.path(), cwd.path(), "qoder"));
}

/// A GUI-launched app's PATH has none of the directories installers use.
#[cfg(unix)]
#[test]
fn a_cli_in_a_user_bin_dir_off_path_counts_as_present() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    for (dir, name) in [
        (".opencode/bin", "opencode"),
        (".nvm/versions/node/v22.0.0/bin", "gemini"),
        // An editor's shell command, declared by `presence.binaries`.
        (".local/bin", "cursor"),
    ] {
        let dir = home.path().join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(name), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(dir.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    assert!(exists(home.path(), cwd.path(), "opencode"));
    assert!(exists(home.path(), cwd.path(), "gemini-cli"));
    assert!(exists(home.path(), cwd.path(), "cursor"));
}

#[test]
fn project_only_adapters_are_not_user_scoped() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();

    assert!(!flag(home.path(), cwd.path(), "openhands", "user_scope"));
    assert!(flag(home.path(), cwd.path(), "codex", "user_scope"));
    assert!(flag(home.path(), cwd.path(), "omp", "user_scope"));
}
