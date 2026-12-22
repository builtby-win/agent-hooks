use crate::cli::StatusArgs;
use crate::paths::{expand_env_vars, expand_op_path, expand_tilde};
use agent_hooks_adapters::manifest::{AdapterManifest, AssetSpec, InstallOp, StatusLineSpec};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::time::Duration;

#[derive(Debug, serde::Serialize)]
struct StatusReport {
    daemon: DaemonStatus,
    installed_hooks: Vec<HarnessStatus>,
}

#[derive(Debug, serde::Serialize)]
struct DaemonStatus {
    socket: String,
    running: bool,
    version: Option<String>,
    binary_version: String,
    version_mismatch: bool,
    /// From the daemon's `ping` reply (`history_enabled`). Absent on older
    /// daemons, which reads as `false`: same version but no capture.
    history_enabled: bool,
    latency_ms: Option<u64>,
    error: Option<String>,
}

#[derive(Debug, serde::Serialize)]
struct HarnessStatus {
    id: String,
    display_name: String,
    unverified: bool,
    config_path: String,
    exists: bool,
    installed: bool,
    hook_count: usize,
    /// Every distinct `--socket` the installed hook commands deliver to, in
    /// install order. A reinstall that must keep them passes each back.
    embedded_sockets: Vec<String>,
    warnings: Vec<String>,
    /// False while the harness skips our hooks until the user approves them.
    /// True when everything is approved or the harness has no approval step.
    trusted: bool,
    /// Present only for harnesses with an approval step.
    #[serde(skip_serializing_if = "Option::is_none")]
    trust: Option<super::codex_trust::HookTrust>,
}
pub fn run(args: StatusArgs) -> anyhow::Result<()> {
    let socket_path = args
        .socket
        .unwrap_or_else(|| PathBuf::from(agent_hooks_protocol::default_socket_path()));
    let daemon = check_daemon(&socket_path);
    let installed_hooks = check_installed_hooks(&socket_path);

    if args.json {
        let report = StatusReport {
            daemon,
            installed_hooks,
        };
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    println!("agent-hooks status\n");

    println!("Daemon:");
    println!("  Socket: {}", daemon.socket);
    if daemon.running {
        println!("  Status: ✓ running");
        if let Some(v) = &daemon.version {
            println!("  Version: {} (binary {})", v, daemon.binary_version);
        } else {
            println!("  Version: unknown (binary {})", daemon.binary_version);
        }
        println!(
            "  History: {}",
            if daemon.history_enabled {
                "enabled"
            } else {
                "disabled (restart the daemon with --history to capture forwarded events)"
            }
        );
        if daemon.version_mismatch {
            println!(
                "  Warning: version mismatch — binary {} vs daemon {}",
                daemon.binary_version,
                daemon.version.as_deref().unwrap_or("unknown")
            );
        }
    } else {
        println!("  Status: ✗ not running");
        if let Some(e) = &daemon.error {
            println!("  Error: {}", e);
        }
        println!("  Hint: run `agent-hooks daemon` to start");
    }

    println!("\nInstalled hooks:");
    let mut any_installed = false;
    for h in &installed_hooks {
        let icon = if h.installed { "✓" } else { "-" };
        let detail = if h.exists {
            if h.installed {
                any_installed = true;
                format!("{} hook(s) in {}", h.hook_count, h.config_path)
            } else {
                format!("detected, no hooks — {}", h.config_path)
            }
        } else {
            format!("not detected — {}", h.config_path)
        };
        let name = if h.unverified {
            format!("{} [unverified contract]", h.display_name)
        } else {
            h.display_name.clone()
        };
        println!("  {} {} ({}): {}", icon, name, h.id, detail);
        if let Some(t) = &h.trust {
            if !h.trusted {
                println!(
                    "    ! {} hook(s) await approval: {}",
                    t.pending.len(),
                    t.how_to_approve
                );
            }
            if let Some(e) = &t.error {
                println!("    ! approval state unknown: {e}");
            }
        }
        if !h.warnings.is_empty() {
            println!(
                "    ! {} ({}): {}",
                h.display_name,
                h.id,
                h.warnings.join("; ")
            );
        }
    }

    if !any_installed {
        println!("\n  No hooks installed. Run `agent-hooks install --harness all` to install.");
    }

    println!("\nAdapters: run `agent-hooks list-adapters` for all supported harnesses.");

    Ok(())
}

fn check_daemon(socket_path: &Path) -> DaemonStatus {
    let socket_str = socket_path.display().to_string();
    let binary_version = env!("CARGO_PKG_VERSION").to_string();
    let start = std::time::Instant::now();

    match ping_daemon(socket_path) {
        Ok(ping) => {
            let version_mismatch = ping.version.as_ref().is_some_and(|v| v != &binary_version);
            DaemonStatus {
                socket: socket_str,
                running: true,
                version: ping.version,
                binary_version,
                version_mismatch,
                history_enabled: ping.history_enabled,
                latency_ms: Some(start.elapsed().as_millis() as u64),
                error: None,
            }
        }
        Err(e) => DaemonStatus {
            socket: socket_str,
            running: false,
            version: None,
            binary_version,
            version_mismatch: false,
            history_enabled: false,
            latency_ms: None,
            error: Some(e.to_string()),
        },
    }
}

/// What the daemon's `ping` reply tells us. Older daemons omit
/// `history_enabled`, which reads as `false` so a same-version daemon started
/// without `--history` is never mistaken for a capturing one.
struct PingInfo {
    version: Option<String>,
    history_enabled: bool,
}

fn parse_ping_response(bytes: &[u8]) -> PingInfo {
    if bytes.is_empty() {
        return PingInfo {
            version: None,
            history_enabled: false,
        };
    }
    let resp_str = String::from_utf8_lossy(bytes);
    let val: serde_json::Value =
        serde_json::from_str(resp_str.trim()).unwrap_or(serde_json::Value::Null);
    let result = val.get("result");
    PingInfo {
        version: result
            .and_then(|r| r.get("version"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        history_enabled: result
            .and_then(|r| r.get("history_enabled"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
    }
}

fn ping_request_bytes() -> Vec<u8> {
    let req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "ping",
        "params": {}
    });
    let mut payload = req.to_string();
    payload.push('\n');
    payload.into_bytes()
}

fn ping_daemon(socket_path: &Path) -> anyhow::Result<PingInfo> {
    #[cfg(unix)]
    {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;

        let mut stream = UnixStream::connect(socket_path).map_err(|e| anyhow::anyhow!(e))?;
        stream
            .set_read_timeout(Some(Duration::from_millis(800)))
            .ok();
        stream
            .set_write_timeout(Some(Duration::from_millis(500)))
            .ok();

        stream.write_all(&ping_request_bytes())?;
        stream.flush()?;

        let mut buf = vec![0u8; 4096];
        let n = stream.read(&mut buf)?;
        Ok(parse_ping_response(&buf[..n]))
    }

    #[cfg(windows)]
    {
        use interprocess::local_socket::prelude::*;
        use interprocess::local_socket::{GenericFilePath, ToFsName};
        use std::io::{Read, Write};

        let raw = socket_path.to_string_lossy().into_owned();
        let name = raw
            .as_str()
            .to_fs_name::<GenericFilePath>()
            .map_err(|e| anyhow::anyhow!("invalid pipe name: {e}"))?;
        let mut stream =
            interprocess::local_socket::Stream::connect(name).map_err(|e| anyhow::anyhow!(e))?;
        stream.write_all(&ping_request_bytes())?;
        stream.flush()?;

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 4096];
            let res = stream.read(&mut buf).map(|n| buf[..n].to_vec());
            let _ = tx.send(res);
        });
        match rx.recv_timeout(std::time::Duration::from_millis(800)) {
            Ok(Ok(bytes)) => Ok(parse_ping_response(&bytes)),
            Ok(Err(e)) => Err(anyhow::anyhow!(e)),
            Err(_) => anyhow::bail!("timed out waiting for daemon ping reply"),
        }
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = socket_path;
        anyhow::bail!("unsupported platform")
    }
}

// ---------------------------------------------------------------------------
// Manifest-driven hook inventory
// ---------------------------------------------------------------------------

/// Derive the harness list, config paths, and installed state from the
/// builtin manifests (default versions): config paths come from the
/// `json_hooks`/`toml_hooks` op paths (plus `stage_assets` dirs for
/// plugin-bridge harnesses), and installed state from scanning those
/// locations for our hook commands / staged assets.
fn check_installed_hooks(checked_socket: &Path) -> Vec<HarnessStatus> {
    let mut manifests = AdapterManifest::load_tiered();
    manifests.sort_by(|a, b| a.id.cmp(&b.id));
    let mut out = Vec::new();
    for m in &manifests {
        let Some(vs) = m.versions.get(&m.default_version) else {
            continue;
        };
        // Candidate locations in op order: config files first, then stage dirs.
        let mut file_paths: Vec<PathBuf> = Vec::new();
        let mut stage_dirs: Vec<PathBuf> = Vec::new();
        let mut staged_ops: Vec<(PathBuf, &[AssetSpec], Option<&str>)> = Vec::new();
        for op in &vs.install {
            match op {
                InstallOp::JsonHooks { paths, .. }
                | InstallOp::TomlHooks { paths, .. }
                | InstallOp::TomlListHooks { paths, .. }
                | InstallOp::JsonEdit { paths, .. }
                | InstallOp::StatusLine(StatusLineSpec { paths, .. }) => {
                    for raw in paths {
                        let p = expand_op_path(raw);
                        if !file_paths.contains(&p) {
                            file_paths.push(p);
                        }
                    }
                }
                InstallOp::StageAssets {
                    stage_dir,
                    assets,
                    managed_marker,
                } => {
                    let d = expand_op_path(stage_dir);
                    staged_ops.push((d.clone(), assets, managed_marker.as_deref()));
                    if !stage_dirs.contains(&d) {
                        stage_dirs.push(d);
                    }
                }
                InstallOp::RunCommand { .. } => {}
            }
        }
        let mut exists = false;
        let mut installed = false;
        let mut hook_count = 0usize;
        let mut found_path: Option<PathBuf> = None;
        let mut existing_files: Vec<PathBuf> = Vec::new();
        let mut staged_sockets: Vec<Vec<String>> = Vec::new();

        for p in &file_paths {
            if p.exists() {
                exists = true;
                found_path.get_or_insert_with(|| p.clone());
                existing_files.push(p.clone());
                let (inst, count) = count_hooks_in_file(p, &m.id, &m.aliases);
                if inst {
                    installed = true;
                    hook_count += count;
                }
            }
        }
        for d in &stage_dirs {
            if d.is_dir() {
                exists = true;
                found_path.get_or_insert_with(|| d.clone());
                let count = count_staged_assets(d);
                staged_sockets.extend(staged_asset_sockets(d));
                if count > 0 {
                    installed = true;
                    hook_count += count;
                }
            }
        }

        // Plugin harnesses install into paths we create, so those prove nothing
        // about the agent itself; its own dirs and executable do.
        if let Some(presence) = &m.presence {
            exists = exists
                || presence
                    .paths
                    .iter()
                    .any(|raw| expand_op_path(raw).is_dir())
                || presence
                    .binaries
                    .iter()
                    .any(|name| binary_on_user_path(name));
        }

        let display_path = found_path
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| {
                file_paths
                    .first()
                    .or(stage_dirs.first())
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "(no install paths)".to_string())
            });

        let trust = if m.id == "codex" && installed {
            super::codex_trust::check(|cmd| {
                super::uninstall::command_is_ours(cmd, &m.id, &m.aliases)
            })
        } else {
            None
        };
        out.push(HarnessStatus {
            id: m.id.clone(),
            display_name: m.display_name.clone(),
            unverified: m.unverified,
            config_path: display_path,
            exists,
            installed,
            hook_count,
            embedded_sockets: {
                let mut all = embedded_sockets(&existing_files);
                for sockets in &staged_sockets {
                    for socket in sockets {
                        if !all.contains(socket) {
                            all.push(socket.clone());
                        }
                    }
                }
                all
            },
            warnings: {
                let mut warnings = detect_drift(&existing_files, checked_socket);
                for sockets in &staged_sockets {
                    if let Some(w) = socket_mismatch_warning(sockets, checked_socket) {
                        push_unique(&mut warnings, w);
                    }
                }
                for (dir, assets, marker) in &staged_ops {
                    if count_staged_assets(dir) > 0 {
                        for w in stale_asset_warnings(&m.id, dir, assets, *marker) {
                            push_unique(&mut warnings, w);
                        }
                    }
                }
                if m.id == "hermes" && installed {
                    if let Some(w) = super::hermes_config::hermes_plugin_disabled_warning(
                        &expand_op_path("~/.hermes/config.yaml"),
                    ) {
                        push_unique(&mut warnings, w);
                    }
                }
                warnings
            },
            trusted: trust.as_ref().is_none_or(|t| t.trusted()),
            trust,
        });
    }
    out
}

/// Whether `name` is an executable on PATH or in the dirs user-installed CLIs
/// live in, which a GUI-launched process's PATH usually lacks.
fn binary_on_user_path(name: &str) -> bool {
    crate::paths::user_cli_dirs()
        .iter()
        .any(|dir| binary_in_dir(dir, name).is_some())
}

fn binary_in_dir(dir: &Path, name: &str) -> Option<PathBuf> {
    let cand = dir.join(name);
    if is_executable_file(&cand) {
        return Some(cand);
    }
    #[cfg(windows)]
    {
        for ext in [".exe", ".cmd", ".bat", ".ps1"] {
            let with_ext = dir.join(format!("{name}{ext}"));
            if with_ext.is_file() {
                return Some(with_ext);
            }
        }
    }
    None
}

/// Count staged asset files that look managed (marker or agent-hooks
/// reference). Foreign files in shared plugin dirs don't count.
fn count_staged_assets(dir: &Path) -> usize {
    let mut count = 0usize;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let entries = match std::fs::read_dir(&d) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                let content = std::fs::read_to_string(&path).unwrap_or_default();
                if content.contains("managed by agent-hooks") || content.contains("agent-hooks") {
                    count += 1;
                }
            }
        }
    }
    count
}

/// Count the hook commands in `path` that this harness's `install` wrote,
/// by the same contract `uninstall` removes them with. Another tool's hooks
/// that merely mention `agent-hooks` (a directory, a script name) are not
/// ours: counting them reported the harness installed after an uninstall.
fn count_hooks_in_file(path: &Path, harness_id: &str, aliases: &[String]) -> (bool, usize) {
    let count = collect_hook_commands_from_file(path)
        .iter()
        .filter(|cmd| super::uninstall::command_is_ours(cmd, harness_id, aliases))
        .count();
    (count > 0, count)
}

// ---------------------------------------------------------------------------
// Drift detection: compare embedded hook commands against this binary/socket
// ---------------------------------------------------------------------------

/// Compare each agent-hooks hook command embedded in the harness's existing
/// config files against the running binary and the checked socket. Returns
/// additive warning strings (`binary-mismatch`, `socket-mismatch`,
/// `dangling-command`); empty when the install matches this binary/socket.
fn detect_drift(existing_files: &[PathBuf], checked_socket: &Path) -> Vec<String> {
    let current_exe = std::env::current_exe().ok();
    let commands = embedded_commands(existing_files);
    let mut warnings: Vec<String> = Vec::new();
    for (binary, sockets) in &commands {
        let binary = binary.clone();
        let expanded_bin = expand_tilde(&expand_env_vars(&binary))
            .display()
            .to_string();
        let expanded_bin_path = expand_tilde(&expand_env_vars(&binary));
        // Dangling: the embedded binary path does not resolve to anything.
        if !binary_resolves(&binary) {
            push_unique(
                &mut warnings,
                format!("dangling-command: embedded binary '{expanded_bin}' does not exist"),
            );
        }
        // Binary mismatch: embedded path differs from the running binary,
        // or names a file that is not executable.
        let mismatch = match &current_exe {
            Some(exe) => !same_binary(&expanded_bin, exe),
            None => !is_executable_path(&expanded_bin_path),
        } || !is_executable_path(&expanded_bin_path);
        if mismatch {
            match &current_exe {
                Some(exe) => push_unique(
                    &mut warnings,
                    format!(
                        "binary-mismatch: embedded binary '{expanded_bin}' != current binary '{}'",
                        exe.display()
                    ),
                ),
                None => push_unique(
                    &mut warnings,
                    format!("binary-mismatch: embedded binary '{expanded_bin}' is not executable"),
                ),
            }
        }
        if let Some(w) = socket_mismatch_warning(sockets, checked_socket) {
            push_unique(&mut warnings, w);
        }
    }
    warnings
}

/// Socket mismatch: none of the embedded `--socket` values is the checked
/// one. No embedded socket means nothing to compare, so no warning.
fn socket_mismatch_warning(sockets: &[String], checked_socket: &Path) -> Option<String> {
    let expanded: Vec<PathBuf> = sockets
        .iter()
        .map(|sock| expand_tilde(&expand_env_vars(sock)))
        .collect();
    let first = expanded.first()?;
    let delivers = expanded
        .iter()
        .any(|sock| sock == checked_socket || same_path_canon(sock, checked_socket));
    (!delivers).then(|| {
        format!(
            "socket-mismatch: embedded socket '{}' != checked socket '{}'",
            first.display(),
            checked_socket.display()
        )
    })
}

/// One `stale-asset` warning per staged asset under `dir` that is not what
/// this binary's `install` would write. A binary upgrade does not rewrite
/// plugins it staged earlier, so without this an old plugin keeps running
/// while `status` reports the harness healthy.
fn stale_asset_warnings(
    harness: &str,
    dir: &Path,
    assets: &[AssetSpec],
    managed_marker: Option<&str>,
) -> Vec<String> {
    assets
        .iter()
        .filter(|asset| {
            let Ok(source) = super::install::staged_asset_source(harness, asset, managed_marker)
            else {
                return false;
            };
            let installed = std::fs::read_to_string(dir.join(&asset.path)).unwrap_or_default();
            !renders_asset_source(&source, &installed)
        })
        .map(|asset| {
            format!(
                "stale-asset: '{}' differs from the asset this binary installs",
                dir.join(&asset.path).display()
            )
        })
        .collect()
}

/// Whether `installed` is `source` with only its install placeholders filled
/// in. Placeholders are single-line literals, so every other line must match.
fn renders_asset_source(source: &str, installed: &str) -> bool {
    let mut installed = installed.lines();
    source.lines().all(|expected| {
        installed
            .next()
            .is_some_and(|line| expected.contains("__AGENT_HOOKS_") || expected == line)
    }) && installed.next().is_none()
}

/// Sockets baked into each managed plugin asset under `dir`, one entry per
/// asset that names any. Reads the `INSTALL_SOCKET` constant written by
/// `install`: empty, a bare path (older installs), or a JSON array of paths.
fn staged_asset_sockets(dir: &Path) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                let content = std::fs::read_to_string(&path).unwrap_or_default();
                if !content.contains("managed by agent-hooks") {
                    continue;
                }
                let sockets = parse_install_socket(&content);
                if !sockets.is_empty() {
                    out.push(sockets);
                }
            }
        }
    }
    out
}

/// Extract the sockets from an asset's `INSTALL_SOCKET = "<literal>"` line.
fn parse_install_socket(content: &str) -> Vec<String> {
    let Some(rhs) = content.lines().find_map(|line| {
        let line = line.trim();
        let line = line.strip_prefix("const ").unwrap_or(line);
        line.strip_prefix("INSTALL_SOCKET")?
            .trim_start()
            .strip_prefix('=')
    }) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<String>(rhs.trim().trim_end_matches(';')) else {
        return Vec::new();
    };
    let value = value.trim();
    if value.is_empty() || value.starts_with("__AGENT_HOOKS_") {
        return Vec::new();
    }
    if value.starts_with('[') {
        if let Ok(list) = serde_json::from_str::<Vec<String>>(value) {
            return list.into_iter().filter(|s| !s.is_empty()).collect();
        }
    }
    vec![value.to_string()]
}

/// Each distinct agent-hooks hook command in the harness's config files,
/// as (embedded binary, embedded `--socket` values).
fn embedded_commands(existing_files: &[PathBuf]) -> Vec<(String, Vec<String>)> {
    let mut commands: Vec<String> = Vec::new();
    for path in existing_files {
        for cmd in collect_hook_commands_from_file(path) {
            if !commands.contains(&cmd) {
                commands.push(cmd);
            }
        }
    }
    commands
        .iter()
        .filter_map(|cmd| parse_hook_command(cmd))
        .collect()
}

fn embedded_sockets(existing_files: &[PathBuf]) -> Vec<String> {
    let mut sockets: Vec<String> = Vec::new();
    for (_, command_sockets) in embedded_commands(existing_files) {
        for socket in command_sockets {
            if !sockets.contains(&socket) {
                sockets.push(socket);
            }
        }
    }
    sockets
}

fn push_unique(warnings: &mut Vec<String>, warning: String) {
    if !warnings.contains(&warning) {
        warnings.push(warning);
    }
}

/// Collect every `command` string from a config file. JSON configs are walked
/// structurally; anything else (TOML/plain) is scanned for quoted segments
/// mentioning hooks. Shape validation happens in [`parse_hook_command`].
fn collect_hook_commands_from_file(path: &Path) -> Vec<String> {
    let data = match std::fs::read_to_string(path) {
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };
    let mut out: Vec<String> = Vec::new();
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&data) {
        collect_commands_str(&val, &mut out);
    }
    if out.is_empty() {
        extract_quoted_commands(&data, &mut out);
    }
    out
}

fn collect_commands_str(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(s) = map.get("command").and_then(|c| c.as_str()) {
                if !out.contains(&s.to_string()) {
                    out.push(s.to_string());
                }
            }
            for v in map.values() {
                collect_commands_str(v, out);
            }
        }
        serde_json::Value::Array(arr) => {
            for v in arr {
                collect_commands_str(v, out);
            }
        }
        _ => {}
    }
}

/// Scan raw text for single/double-quoted segments that look like hook
/// commands (covers TOML `command = "..."` lines and plain-text configs).
fn extract_quoted_commands(text: &str, out: &mut Vec<String>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let q = bytes[i];
        if q != b'"' && q != b'\'' {
            i += 1;
            continue;
        }
        let mut seg = String::new();
        let mut j = i + 1;
        let mut closed = false;
        while j < bytes.len() {
            let c = bytes[j];
            if c == b'\\' && q == b'"' && j + 1 < bytes.len() {
                let n = bytes[j + 1];
                match n {
                    b'n' => seg.push('\n'),
                    b't' => seg.push('\t'),
                    b'r' => seg.push('\r'),
                    b'\\' => seg.push('\\'),
                    b'"' => seg.push('"'),
                    _ => {
                        seg.push('\\');
                        seg.push(n as char);
                    }
                }
                j += 2;
                continue;
            }
            if c == q {
                closed = true;
                break;
            }
            seg.push(c as char);
            j += 1;
        }
        if closed && seg.contains("hook") && !out.contains(&seg) {
            out.push(seg);
        }
        i = if closed { j + 1 } else { bytes.len() };
    }
}

/// Split an embedded binary + socket out of a hook command string.
/// Shape: `<binary> hook <harness> --event <Event> [--socket <path>] ...`
/// The binary token is validated by invocation shape (not by name) so a
/// hand-edited bogus binary still yields a `dangling-command` warning.
/// Returns the raw (still quoted/expanded-later) binary token and socket.
fn parse_hook_command(cmd: &str) -> Option<(String, Vec<String>)> {
    let tokens = shell_split(cmd);
    if tokens.is_empty() {
        return None;
    }
    let hook_idx = tokens.iter().position(|t| t == "hook")?;
    if hook_idx == 0 {
        return None;
    }
    if !tokens
        .iter()
        .any(|t| t == "--event" || t.starts_with("--event="))
    {
        return None;
    }
    let binary = tokens[hook_idx - 1].clone();
    let mut sockets: Vec<String> = Vec::new();
    let mut k = 0;
    while k < tokens.len() {
        if tokens[k] == "--socket" && k + 1 < tokens.len() {
            sockets.push(tokens[k + 1].clone());
        } else if let Some(rest) = tokens[k].strip_prefix("--socket=") {
            sockets.push(rest.to_string());
        }
        k += 1;
    }
    Some((binary, sockets))
}

/// Minimal shell-word split honoring single/double quotes. Backslashes only
/// escape adjacent whitespace/quotes (Windows paths and `\\.\pipe\...` stay intact).
fn shell_split(cmd: &str) -> Vec<String> {
    fn escapable(c: char) -> bool {
        c.is_whitespace() || c == '"' || c == '\''
    }
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_tok = false;
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else if c == '\\' && q == '"' {
                    if let Some(n) = chars.next() {
                        if n == '"' || n == '\\' || n == '$' || n == '`' {
                            cur.push(n);
                        } else {
                            cur.push('\\');
                            cur.push(n);
                        }
                    } else {
                        cur.push('\\');
                    }
                } else {
                    cur.push(c);
                }
            }
            None => {
                if c == '"' || c == '\'' {
                    quote = Some(c);
                    in_tok = true;
                } else if c == '\\' {
                    if let Some(n) = chars.next() {
                        if escapable(n) {
                            cur.push(n);
                        } else {
                            cur.push('\\');
                            cur.push(n);
                        }
                        in_tok = true;
                    } else {
                        cur.push('\\');
                        in_tok = true;
                    }
                } else if c.is_whitespace() {
                    if in_tok {
                        tokens.push(std::mem::take(&mut cur));
                        in_tok = false;
                    }
                } else {
                    cur.push(c);
                    in_tok = true;
                }
            }
        }
    }
    if in_tok {
        tokens.push(cur);
    }
    tokens
}

/// True when the embedded binary token resolves to an existing file:
/// an explicit path must exist; a bare name must be found on `PATH`.
fn binary_resolves(raw: &str) -> bool {
    let expanded = expand_tilde(&expand_env_vars(raw));
    if raw.contains('/') || raw.contains('\\') {
        expanded.exists()
    } else {
        find_on_path(raw).is_some()
    }
}

fn is_executable_path(path: &Path) -> bool {
    if !path.is_file() {
        return find_on_path(&path.display().to_string()).is_some();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if let Some(found) = binary_in_dir(&dir, name) {
            return Some(found);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.is_file()
            && std::fs::metadata(path)
                .map(|m| m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Compare an embedded binary string against the running exe: equal after
/// canonicalization (symlink-tolerant), else exact string equality.
fn same_binary(embedded_expanded: &str, exe: &Path) -> bool {
    if embedded_expanded == exe.display().to_string() {
        return true;
    }
    #[cfg(windows)]
    if embedded_expanded.eq_ignore_ascii_case(&exe.display().to_string()) {
        return true;
    }
    let emb = Path::new(embedded_expanded);
    if let (Ok(a), Ok(b)) = (std::fs::canonicalize(emb), std::fs::canonicalize(exe)) {
        return a == b;
    }
    false
}

/// Canonical-compare two paths when both resolve; else false (caller also
/// compares the raw path strings first).
fn same_path_canon(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_named_pipe_socket_survives_shell_split_intact() {
        let (binary, sockets) = parse_hook_command(
            r"C:\Users\snoolord\.agent-hooks\bin\agent-hooks.exe hook claude-code --event Stop --socket \\.\pipe\agent-hooks",
        )
        .unwrap();
        assert_eq!(
            binary,
            r"C:\Users\snoolord\.agent-hooks\bin\agent-hooks.exe"
        );
        assert_eq!(sockets, [r"\\.\pipe\agent-hooks"]);
        assert!(socket_mismatch_warning(&sockets, Path::new(r"\\.\pipe\agent-hooks")).is_none());
    }

    #[test]
    fn a_command_with_two_sockets_reports_both() {
        let (binary, sockets) = parse_hook_command(
            "/b/agent-hooks hook claude-code --event Stop --socket /tmp/a.sock --socket=/tmp/b.sock --origin box",
        )
        .unwrap();
        assert_eq!(binary, "/b/agent-hooks");
        assert_eq!(sockets, ["/tmp/a.sock", "/tmp/b.sock"]);
    }

    #[test]
    fn a_checked_socket_among_the_embedded_ones_is_no_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("settings.json");
        let exe = std::env::current_exe().unwrap();
        let command = format!(
            "{} hook claude-code --event Stop --socket /tmp/a.sock --socket /tmp/b.sock",
            exe.display()
        );
        std::fs::write(
            &config,
            serde_json::json!({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": command}]}]}}).to_string(),
        )
        .unwrap();
        let files = [config];
        assert!(detect_drift(&files, Path::new("/tmp/b.sock")).is_empty());
        assert!(detect_drift(&files, Path::new("/tmp/c.sock"))
            .iter()
            .any(|w| w.starts_with("socket-mismatch")));
        assert_eq!(embedded_sockets(&files), ["/tmp/a.sock", "/tmp/b.sock"]);
    }

    #[test]
    fn another_tools_hook_under_an_agent_hooks_directory_is_not_ours() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("settings.json");
        let write = |commands: &[&str]| {
            let hooks: Vec<_> = commands
                .iter()
                .map(|c| serde_json::json!({"type": "command", "command": c}))
                .collect();
            std::fs::write(
                &config,
                serde_json::json!({"hooks": {"Stop": [{"hooks": hooks}]}}).to_string(),
            )
            .unwrap();
        };
        let foreign = "/bin/sh '/Users/me/.orca/agent-hooks/claude-hook.sh'";

        write(&[foreign]);
        assert_eq!(count_hooks_in_file(&config, "claude-code", &[]), (false, 0));

        write(&[foreign, "/b/agent-hooks hook claude-code --event Stop"]);
        assert_eq!(count_hooks_in_file(&config, "claude-code", &[]), (true, 1));
    }

    #[test]
    fn a_plugin_staged_by_an_older_binary_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        let asset = AssetSpec {
            path: "index.ts".into(),
            embedded: None,
            template: Some(serde_json::json!(
                "const INSTALL_SOCKET = \"__AGENT_HOOKS_SOCKET__\";\nforward();\n"
            )),
        };
        let marker = Some("//! managed by agent-hooks");
        let warnings =
            || stale_asset_warnings("omp", dir.path(), std::slice::from_ref(&asset), marker);

        let current =
            "//! managed by agent-hooks\nconst INSTALL_SOCKET = \"/tmp/a.sock\";\nforward();\n";
        std::fs::write(dir.path().join("index.ts"), current).unwrap();
        assert!(warnings().is_empty());

        std::fs::write(
            dir.path().join("index.ts"),
            current.replace("forward()", "forwardAll()"),
        )
        .unwrap();
        assert!(warnings()[0].starts_with("stale-asset"));
    }

    #[test]
    fn staged_plugin_sockets_parse_both_forms() {
        let ts = |lit: &str| format!("// managed by agent-hooks\nconst INSTALL_SOCKET = {lit};\n");
        assert_eq!(
            parse_install_socket(&ts(r#""/tmp/a.sock""#)),
            ["/tmp/a.sock"]
        );
        assert_eq!(
            parse_install_socket(&ts(r#""[\"/tmp/a.sock\",\"/tmp/b.sock\"]""#)),
            ["/tmp/a.sock", "/tmp/b.sock"]
        );
        assert!(parse_install_socket(&ts(r#""""#)).is_empty());
        assert!(parse_install_socket(&ts(r#""__AGENT_HOOKS_SOCKET__""#)).is_empty());
        assert_eq!(
            parse_install_socket("INSTALL_SOCKET = \"/tmp/p.sock\"\n"),
            ["/tmp/p.sock"]
        );
    }

    #[test]
    fn staged_plugin_socket_drift_follows_config_rules() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("index.ts"),
            "// managed by agent-hooks\nconst INSTALL_SOCKET = \"[\\\"/tmp/a.sock\\\",\\\"/tmp/b.sock\\\"]\";\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("foreign.ts"),
            "const INSTALL_SOCKET = \"/tmp/x.sock\";\n",
        )
        .unwrap();
        let staged = staged_asset_sockets(dir.path());
        assert_eq!(
            staged,
            vec![vec!["/tmp/a.sock".to_string(), "/tmp/b.sock".to_string()]]
        );
        assert!(socket_mismatch_warning(&staged[0], Path::new("/tmp/b.sock")).is_none());
        assert!(
            socket_mismatch_warning(&staged[0], Path::new("/tmp/c.sock"))
                .unwrap()
                .starts_with("socket-mismatch")
        );
        assert!(socket_mismatch_warning(&[], Path::new("/tmp/c.sock")).is_none());
    }
}
