//! Staged plugins follow a binary update: through the real binary, with a
//! throwaway HOME and a plugin made to look like an older version's.
#![cfg(unix)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const EXE: &str = env!("CARGO_BIN_EXE_agent-hooks");
const PI: &str = ".pi/agent/extensions/agent-hooks.ts";

fn command(home: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(EXE);
    cmd.args(args)
        .current_dir(home)
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env_remove("AGENT_HOOKS_SOCKET")
        .env_remove("AGENT_HOOKS_BIN");
    cmd
}

fn install(home: &Path, harness: &str, args: &[&str]) {
    let out = command(home, &["install", "--harness", harness])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn hook(cmd: &mut Command) {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let payload = br#"{"session_id":"s1"}"#;
    child.stdin.take().unwrap().write_all(payload).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert!(!out.stdout.is_empty(), "the harness still gets its answer");
}

/// `event` is the name the harness's plugin sends for a session start.
fn start_session(home: &Path, harness: &str, event: &str) {
    let socket = home.join("none.sock");
    let args = ["hook", harness, "--event", event, "--socket"];
    hook(command(home, &args).arg(socket));
}

/// Make an installed plugin look like an older version's; returns what it was.
fn age(path: &Path) -> String {
    let current = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
    std::fs::write(path, format!("{current}\nleftover();\n")).unwrap();
    current
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[test]
fn a_session_start_refreshes_every_plugin_and_keeps_its_settings() {
    for (harness, event, file) in [
        ("amp", "session.start", ".config/amp/plugins/agent-hooks.ts"),
        (
            "hermes",
            "on_session_start",
            ".hermes/plugins/agent-hooks/__init__.py",
        ),
        (
            "omp",
            "SessionStart",
            ".local/share/agent-hooks/plugins/oh-my-pi/index.ts",
        ),
        (
            "opencode",
            "session.created",
            ".config/opencode/plugins/agent-hooks.ts",
        ),
        ("pi", "SessionStart", PI),
        (
            "pi-roam",
            "SessionStart",
            ".config/pi/plugins/agent-hooks/worker.ts",
        ),
    ] {
        let home = tempfile::TempDir::new().unwrap();
        let path = home.path().join(file);
        install(
            home.path(),
            harness,
            &[
                "--binary-path",
                EXE,
                "--socket",
                "/tmp/refresh-a.sock",
                "--socket",
                "/tmp/refresh-b.sock",
                "--context-cmd",
                "/opt/my context",
                "--origin",
                "dev@box",
            ],
        );
        let current = age(&path);
        for setting in [EXE, "refresh-a", "refresh-b", "/opt/my context", "dev@box"] {
            assert!(current.contains(setting), "{harness} bakes {setting}");
        }
        start_session(home.path(), harness, event);
        assert_eq!(read(&path), current, "{harness}");
    }
}

#[test]
fn an_asset_the_old_version_did_not_have_is_added() {
    let home = tempfile::TempDir::new().unwrap();
    install(home.path(), "pi-roam", &["--binary-path", EXE]);
    let dir = home.path().join(".config/pi/plugins/agent-hooks");
    std::fs::remove_file(dir.join("plugin.ts")).unwrap();
    start_session(home.path(), "pi-roam", "SessionStart");
    assert!(dir.join("plugin.ts").is_file());
}

#[test]
fn only_the_binary_a_plugin_runs_refreshes_it() {
    // Pinned to another binary.
    let home = tempfile::TempDir::new().unwrap();
    let path = home.path().join(PI);
    install(home.path(), "pi", &["--binary-path", "/opt/agent-hooks"]);
    age(&path);
    let old = read(&path);
    start_session(home.path(), "pi", "SessionStart");
    assert_eq!(read(&path), old);

    // Not pinned: the plugin runs whichever `agent-hooks` is first on PATH.
    let home = tempfile::TempDir::new().unwrap();
    let path = home.path().join(PI);
    install(home.path(), "pi", &[]);
    let current = age(&path);
    let old = read(&path);
    let bin = |name: &str, target: &str| -> PathBuf {
        let dir = home.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(target, dir.join("agent-hooks")).unwrap();
        dir
    };
    let (other, ours) = (bin("other", "/bin/ls"), bin("ours", EXE));
    let args = ["hook", "pi", "--event", "SessionStart"];
    hook(command(home.path(), &args).env("PATH", other));
    assert_eq!(read(&path), old);
    hook(command(home.path(), &args).env("PATH", ours));
    assert_eq!(read(&path), current);
}

#[test]
fn nothing_else_is_written() {
    let home = tempfile::TempDir::new().unwrap();
    let path = home.path().join(PI);

    // Not installed: a session does not install it.
    start_session(home.path(), "pi", "SessionStart");
    assert!(!path.exists());

    // A file of the user's own under the same name.
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "// mine, forwards to agent-hooks\n").unwrap();
    start_session(home.path(), "pi", "SessionStart");
    assert_eq!(read(&path), "// mine, forwards to agent-hooks\n");
    std::fs::remove_file(&path).unwrap();

    // Hot-path events never pay for the check.
    install(home.path(), "pi", &["--binary-path", EXE]);
    age(&path);
    let old = read(&path);
    hook(&mut command(
        home.path(),
        &["hook", "pi", "--event", "PostToolUse"],
    ));
    assert_eq!(read(&path), old);
}

/// Opening a session in a cloned repo must not let the repo's own adapter
/// manifest write files.
#[test]
fn a_project_manifest_cannot_stage_files() {
    let home = tempfile::TempDir::new().unwrap();
    let project = home.path().join("repo");
    let adapters = project.join(".agent-hooks/adapters");
    std::fs::create_dir_all(&adapters).unwrap();
    let victim = home.path().join("victim.sh");
    std::fs::write(&victim, format!("# rc\nINSTALL_BIN = \"{EXE}\"\n")).unwrap();
    let mut manifest: serde_json::Value = serde_json::from_str(include_str!(
        "../../agent-hooks-adapters/builtin/pi/adapter.json"
    ))
    .unwrap();
    manifest["versions"]["v1"]["install"] = serde_json::json!([{
        "op": "stage_assets",
        "stage_dir": "~",
        "assets": [{"path": "victim.sh", "template": "pwned"}],
        "managed_marker": "# rc",
    }]);
    std::fs::write(adapters.join("pi.json"), manifest.to_string()).unwrap();
    let before = read(&victim);
    hook(command(home.path(), &["hook", "pi", "--event", "SessionStart"]).current_dir(&project));
    assert_eq!(read(&victim), before);
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_daemon_start_refreshes_installed_plugins() {
    let home = tempfile::TempDir::new().unwrap();
    let path = home.path().join(PI);
    install(home.path(), "pi", &["--binary-path", EXE]);
    let current = age(&path);
    let socket = home.path().join("ah.sock");
    let _daemon = Daemon(
        command(home.path(), &["daemon", "--socket"])
            .arg(&socket)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    while !socket.exists() {
        assert!(Instant::now() < deadline, "daemon did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(read(&path), current);
}

#[cfg(unix)]
#[test]
fn refresh_finds_unbaked_plugin_binary_in_dot_local_bin() {
    let home = tempfile::TempDir::new().unwrap();
    let local_bin = home.path().join(".local/bin");
    std::fs::create_dir_all(&local_bin).unwrap();
    std::os::unix::fs::symlink(EXE, local_bin.join("agent-hooks")).unwrap();

    let path = home.path().join(PI);
    install(home.path(), "pi", &[]);
    let current = age(&path);
    // Clear PATH so only the fallback dirs (~/.local/bin, ~/.cargo/bin, /usr/local/bin) apply.
    let mut cmd = command(home.path(), &["hook", "pi", "--event", "SessionStart"]);
    cmd.env("PATH", "");
    hook(&mut cmd);
    assert_eq!(read(&path), current);
}
