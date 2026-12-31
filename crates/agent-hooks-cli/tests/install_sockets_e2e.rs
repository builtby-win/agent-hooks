//! Reinstalling with another `--socket`, through the real binary. Hosts that
//! share a harness config each install with their own socket; Codex asks the
//! user to approve a hook again when its definition or position changes.
#![cfg(unix)]

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

const PROD: &str = "/tmp/agent-hooks.sock";
const DEV: &str = "/tmp/agent-hooks-dev.sock";

fn install(home: &Path, harness: &str, args: &[&str]) {
    let out = Command::new(env!("CARGO_BIN_EXE_agent-hooks"))
        .args(["install", "--harness", harness])
        .args(["--binary-path", "/opt/agent-hooks"])
        .args(args)
        .current_dir(home)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env_remove("AGENT_HOOKS_SOCKET")
        .output()
        .expect("run agent-hooks");
    assert!(
        out.status.success(),
        "{args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn home_with(file: &str, content: &str) -> (tempfile::TempDir, PathBuf) {
    let home = tempfile::TempDir::new().unwrap();
    let path = home.path().join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, content).unwrap();
    (home, path)
}

fn stop_groups(path: &Path) -> Vec<Value> {
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    doc["hooks"]["Stop"].as_array().unwrap().clone()
}

fn stop_command(sockets: &str) -> String {
    format!("/opt/agent-hooks hook codex --event Stop{sockets}")
}

#[test]
fn switching_between_hosts_leaves_codex_hooks_untouched() {
    let (home, path) = home_with(".codex/hooks.json", "{}");
    install(home.path(), "codex", &["--socket", PROD]);
    install(home.path(), "codex", &["--socket", DEV]);
    let settled = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        stop_groups(&path)[0]["hooks"][0]["command"],
        stop_command(&format!(" --socket {PROD} --socket {DEV}"))
    );

    for args in [&["--socket", PROD][..], &["--socket", DEV], &[]] {
        install(home.path(), "codex", args);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), settled, "{args:?}");
    }

    install(
        home.path(),
        "codex",
        &["--replace-sockets", "--socket", DEV],
    );
    assert_eq!(
        stop_groups(&path)[0]["hooks"][0]["command"],
        stop_command(&format!(" --socket {DEV}"))
    );
}

/// A hook without `--socket` delivers to the default socket, so asking for
/// that one changes nothing and adding another must not lose it.
#[test]
fn a_hook_without_a_socket_counts_as_the_default_one() {
    let (home, path) = home_with(".codex/hooks.json", "{}");
    install(home.path(), "codex", &[]);
    let unpinned = std::fs::read_to_string(&path).unwrap();
    assert!(!unpinned.contains("--socket"));

    install(home.path(), "codex", &["--socket", PROD]);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), unpinned);

    install(home.path(), "codex", &["--socket", DEV]);
    assert_eq!(
        stop_groups(&path)[0]["hooks"][0]["command"],
        stop_command(&format!(" --socket {PROD} --socket {DEV}"))
    );
}

#[test]
fn a_changed_hook_keeps_its_position_among_foreign_ones() {
    let ours = json!({"type": "command", "command": "/old/agent-hooks hook codex --event Stop"});
    let foreign = |name: &str| json!({"type": "command", "command": name});
    let config = |stop: Value| json!({"hooks": {"Stop": stop}}).to_string();

    // Own group between foreign groups; the duplicate goes.
    let (home, path) = home_with(
        ".codex/hooks.json",
        &config(json!([
            {"hooks": [foreign("before")]},
            {"matcher": "*", "hooks": [ours]},
            {"hooks": [foreign("after")]},
            {"matcher": "*", "hooks": [ours]},
        ])),
    );
    install(home.path(), "codex", &[]);
    let groups = stop_groups(&path);
    assert_eq!(groups.len(), 3);
    assert_eq!(groups[0], json!({"hooks": [foreign("before")]}));
    assert_eq!(groups[1]["hooks"][0]["command"], stop_command(""));
    assert_eq!(groups[2], json!({"hooks": [foreign("after")]}));

    // Sharing a group that matches everything: only our handler is swapped.
    let (home, path) = home_with(
        ".codex/hooks.json",
        &config(json!([
            {"matcher": "*", "hooks": [foreign("before"), ours, foreign("after")]},
        ])),
    );
    install(home.path(), "codex", &[]);
    let groups = stop_groups(&path);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["hooks"][0], foreign("before"));
    assert_eq!(groups[0]["hooks"][1]["command"], stop_command(""));
    assert_eq!(groups[0]["hooks"][2], foreign("after"));

    // Sharing a narrower group would miss events: ours moves to its own.
    let (home, path) = home_with(
        ".codex/hooks.json",
        &config(json!([{"matcher": "Bash", "hooks": [foreign("before"), ours]}])),
    );
    install(home.path(), "codex", &[]);
    let groups = stop_groups(&path);
    assert_eq!(
        groups[0],
        json!({"matcher": "Bash", "hooks": [foreign("before")]})
    );
    assert_eq!(groups[1]["matcher"], "*");
    assert_eq!(groups[1]["hooks"][0]["command"], stop_command(""));
}

/// TOML rows, bare TOML strings and staged plugins keep sockets as well.
#[test]
fn every_install_mechanism_keeps_earlier_sockets() {
    for (harness, file) in [
        ("kimi-code", ".kimi-code/config.toml"),
        ("jcode", ".jcode/config.toml"),
        ("amp", ".config/amp/plugins/agent-hooks.ts"),
    ] {
        let home = tempfile::TempDir::new().unwrap();
        let path = home.path().join(file);
        install(home.path(), harness, &["--socket", PROD]);
        install(home.path(), harness, &["--socket", DEV]);
        let settled = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{file}: {e}"));
        assert!(settled.contains(PROD) && settled.contains(DEV), "{harness}");

        install(home.path(), harness, &["--socket", PROD]);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            settled,
            "{harness}"
        );

        install(
            home.path(),
            harness,
            &["--replace-sockets", "--socket", DEV],
        );
        let replaced = std::fs::read_to_string(&path).unwrap();
        assert!(
            !replaced.contains(&format!("{PROD} ")) && !replaced.contains(&format!("{PROD}\\\"")),
            "{harness}"
        );
    }
}
