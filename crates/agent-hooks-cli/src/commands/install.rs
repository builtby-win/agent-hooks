use crate::cli::InstallArgs;
use crate::paths::{expand_op_path, has_user_cli};
use agent_hooks_adapters::manifest::{
    AdapterManifest, EditMode, EntryShape, InstallOp, StatusLineSpec,
};
use agent_hooks_adapters::traits::normalize_hint;
use agent_hooks_adapters::AdapterRegistry;
use agent_hooks_protocol::rpc::{DEFAULT_UNIX_SOCKET_PATH, DEFAULT_WINDOWS_PIPE_PATH};
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// Manifest resolution
// ---------------------------------------------------------------------------

/// Find the builtin manifest for an id or alias.
///
/// Mirrors `AdapterRegistry::get_versioned` matching: exact id/alias first,
/// then lenient substring (guarded against short-hint false positives).
pub(crate) fn find_manifest(harness: &str) -> Option<AdapterManifest> {
    let norm = normalize_hint(harness);
    if norm.is_empty() {
        return None;
    }
    let manifests = AdapterManifest::load_tiered();
    for m in &manifests {
        if normalize_hint(&m.id) == norm || m.aliases.iter().any(|a| normalize_hint(a) == norm) {
            return Some(m.clone());
        }
    }
    // Lenient substring fallback — skip tiny hints ("pi" must not match
    // "anthropic"/"copilot" by substring).
    if norm.len() < 3 {
        return None;
    }
    for m in &manifests {
        if normalize_hint(&m.id).contains(&norm) || norm.contains(&normalize_hint(&m.id)) {
            return Some(m.clone());
        }
        if m.aliases
            .iter()
            .any(|a| normalize_hint(a).contains(&norm) || norm.contains(&normalize_hint(a)))
        {
            return Some(m.clone());
        }
    }
    None
}

fn all_manifests_sorted() -> Vec<AdapterManifest> {
    let mut manifests = AdapterManifest::load_tiered();
    manifests.sort_by(|a, b| a.id.cmp(&b.id));
    manifests
}

/// Resolve (manifest, version) for an install target, validating through the
/// registry per the runtime contract. Errors name the available ids/versions.
fn resolve_target(
    harness: &str,
    adapter_version: Option<&str>,
) -> anyhow::Result<(AdapterManifest, String)> {
    let manifest = find_manifest(harness).ok_or_else(|| {
        anyhow::anyhow!(
            "unknown harness '{}'. Known: {}, or 'all'",
            harness,
            AdapterRegistry::ids().join(", ")
        )
    })?;
    let version = adapter_version
        .unwrap_or(&manifest.default_version)
        .to_string();
    if !manifest.versions.contains_key(&version) {
        let mut available: Vec<&str> = manifest.versions.keys().map(String::as_str).collect();
        available.sort();
        anyhow::bail!(
            "unknown adapter version '{}' for harness '{}'. Available: {}",
            version,
            manifest.id,
            available.join(", ")
        );
    }
    // Registry is the runtime source of truth — the manifest must resolve there too.
    if AdapterRegistry::get_versioned(&manifest.id, Some(&version)).is_none() {
        anyhow::bail!(
            "harness '{}' version '{}' did not resolve via the adapter registry",
            manifest.id,
            version
        );
    }
    Ok((manifest, version))
}

fn resolve_binary_path(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    // Prefer current exe, fallback to "agent-hooks" on PATH.
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("agent-hooks"))
}

/// Shell command that invokes the hook shim. The binary path is double-quoted
/// when it contains whitespace (`C:/Program Files/...`, `~/My Tools/...`) —
/// valid for both POSIX shells and `cmd.exe`. Unchanged otherwise so
/// reinstalls stay idempotent against previously written entries.
///
/// Hosts differ in the shell that runs the command: Claude Code on Windows
/// uses Git Bash, which eats every backslash outside quotes
/// (`C:\Users\me\agent-hooks.exe` -> `C:Usersmeagent-hooks.exe`). So drive
/// paths are written with forward slashes, which `bash`, `cmd.exe`, and
/// PowerShell all accept, and the default Windows pipe (`\\.\pipe\...`, which
/// has no spelling all three agree on) is left out: the shim falls back to
/// it when no `--socket` is given.
fn hook_command(
    binary: &Path,
    harness: &str,
    event: &str,
    sockets: &[PathBuf],
    context_cmd: Option<&Path>,
    origin: Option<&str>,
    adapter_version: Option<&str>,
) -> String {
    let mut command = format!("{} hook {} --event {}", shell_path(binary), harness, event);
    let default_pipe = [PathBuf::from(DEFAULT_WINDOWS_PIPE_PATH)];
    let sockets = if sockets == default_pipe {
        &[]
    } else {
        sockets
    };
    for path in sockets {
        command = format!("{} --socket {}", command, shell_path(path));
    }
    if let Some(path) = context_cmd {
        command = format!("{} --context-cmd {}", command, shell_path(path));
    }
    if let Some(origin) = origin.map(str::trim).filter(|o| !o.is_empty()) {
        command = format!("{} --origin {}", command, shell_word(origin));
    }
    if let Some(v) = adapter_version {
        command = format!("{} --adapter-version {}", command, v);
    }
    command
}

/// The sockets a reinstall embeds: those of each installed hook in `existing`
/// (its `--socket` values, none meaning the default), then the requested ones.
///
/// Hosts sharing one harness config (a release and a dev build, say) each
/// install with only their own socket. Replacing the list would cut the other
/// host off, and would change the hook definition on every switch, which makes
/// Codex ask the user to approve it again.
fn merge_sockets(existing: &[Vec<PathBuf>], requested: &[PathBuf]) -> Vec<PathBuf> {
    if existing.is_empty() {
        return requested.to_vec();
    }
    // Not `default_socket_path()`: that reads the installer's environment,
    // which the agent running the hook does not share.
    let default = [PathBuf::from(if cfg!(windows) {
        DEFAULT_WINDOWS_PIPE_PATH
    } else {
        DEFAULT_UNIX_SOCKET_PATH
    })];
    let mut merged: Vec<PathBuf> = Vec::new();
    for sockets in existing.iter().map(Vec::as_slice).chain([requested]) {
        let sockets = if sockets.is_empty() {
            &default
        } else {
            sockets
        };
        for socket in sockets {
            if !merged.contains(socket) {
                merged.push(socket.clone());
            }
        }
    }
    // A hook without `--socket` already delivers to the default; leave it be.
    if merged == default && existing.iter().any(Vec::is_empty) {
        merged.clear();
    }
    merged
}

/// A label as one shell word: bare when it is only `[A-Za-z0-9@._:+/-]`
/// (ssh targets, host names), otherwise double-quoted with `"`/`\\` escaped.
fn shell_word(value: &str) -> String {
    if value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "@._:+/-".contains(c))
    {
        value.to_string()
    } else {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

/// A path as one shell word: double-quoted only when it contains whitespace,
/// so whitespace-free paths render exactly as they always have.
fn shell_path(path: &Path) -> String {
    let mut s = path.display().to_string();
    if is_windows_drive_path(&s) {
        s = s.replace('\\', "/");
    }
    if s.chars().any(char::is_whitespace) {
        format!("\"{}\"", s)
    } else {
        s
    }
}

/// `C:\...` or `C:/...`.
fn is_windows_drive_path(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

/// Escape a hook command for a TOML basic string. Backslashes in Windows
/// paths (`C:\tools\...`) would otherwise parse as escapes (`\t` = tab).
fn toml_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}
/// Strip JSONC affordances (`//` line comments, `/* */` block comments, and
/// trailing commas) outside string literals so commented configs parse with
/// plain `serde_json`. String contents (including escapes) pass through
/// untouched; only ASCII framing bytes are ever removed, so UTF-8 stays valid.
fn strip_jsonc(input: &str) -> String {
    let b = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    let mut in_str = false;
    let mut esc = false;
    while i < b.len() {
        let c = b[i];
        if in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if c == b'"' {
            in_str = true;
            out.push(c);
            i += 1;
            continue;
        }
        if c == b'/' && i + 1 < b.len() && (b[i + 1] == b'/' || b[i + 1] == b'*') {
            if b[i + 1] == b'/' {
                i += 2;
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(b.len());
            continue;
        }
        if c == b',' {
            let mut j = i + 1;
            while j < b.len() && matches!(b[j], b' ' | b'\t' | b'\n' | b'\r') {
                j += 1;
            }
            if j < b.len() && (b[j] == b'}' || b[j] == b']') {
                i += 1;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

/// Load a JSON(C) config file. Returns `None` (after a stderr warning naming
/// the path and reason) when the content is still unparseable — callers MUST
/// skip the file, never overwrite user content with `{}`.
fn load_json_doc(path: &Path) -> Option<serde_json::Value> {
    let data = match read_config(path) {
        Ok(d) => d,
        Err(e) => {
            eprintln!(
                "  warning: {}: skipping unreadable config ({})",
                path.display(),
                e
            );
            return None;
        }
    };
    match serde_json::from_str(&strip_jsonc(&data)) {
        Ok(v) => Some(v),
        Err(e) => {
            eprintln!(
                "  warning: {}: skipping unparseable config ({})",
                path.display(),
                e
            );
            None
        }
    }
}

/// Read a config file. Only a missing file reads as empty; any other error
/// (EACCES, EISDIR, non-UTF-8) is returned so an unreadable config is never
/// treated as empty and overwritten.
fn read_config(path: &Path) -> std::io::Result<String> {
    match std::fs::read_to_string(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        result => result,
    }
}

/// Atomically write `contents` to `path`: temp file in the same directory +
/// rename, so a crash mid-write never leaves a truncated config behind. A
/// symlinked config is edited through the link (the link stays a link) and
/// the existing file's permissions carry over to the new file.
pub(crate) fn write_atomic(path: &Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut name = std::ffi::OsString::from(".");
    name.push(path.file_name().unwrap_or_default());
    name.push(format!(
        ".tmp-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let tmp = path.with_file_name(name);
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        if let Ok(meta) = std::fs::metadata(&path) {
            file.set_permissions(meta.permissions())?;
        }
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, &path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Per-harness result of an install pass, surfaced by `self-install --json`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct HarnessResult {
    pub id: String,
    /// `installed` (hooks written), `current` (already up to date),
    /// `skipped` (no config file found) or `failed`.
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub fn run(args: InstallArgs) -> anyhow::Result<()> {
    run_collect(args, false).map(|_| ())
}

/// `user_only` restricts every op to user-scoped paths (`~`, `$XDG_*`, absolute) and
/// ignores cwd-relative project configs such as `.github/hooks/hooks.json`. Embedders
/// that run `self-install` from an arbitrary cwd rely on this so a user's repo is never
/// rewritten; the explicit `install` command keeps project scope.
pub fn run_collect(args: InstallArgs, user_only: bool) -> anyhow::Result<Vec<HarnessResult>> {
    let binary = resolve_binary_path(args.binary_path.as_deref());
    let target = args.harness.to_lowercase();

    let (targets, is_all): (Vec<(AdapterManifest, String)>, bool) = if target == "all" {
        // For "all", only install into detected harnesses: the harness CLI
        // must be on PATH. A stray config file alone is not detection —
        // `create: true` ops (and sibling tools) can materialize a settings
        // file for a harness the user never installed.
        let detected: Vec<(AdapterManifest, String)> = all_manifests_sorted()
            .into_iter()
            .filter(is_detected)
            .map(|m| {
                let v = m.default_version.clone();
                (m, v)
            })
            .collect();
        if detected.is_empty() {
            println!("No detected harnesses found. Use --harness <name> to install for a specific harness.");
            println!("Known harnesses: {}", AdapterRegistry::ids().join(", "));
            println!("Binary path: {}", binary.display());
            return Ok(Vec::new());
        }
        (detected, true)
    } else {
        let resolved = resolve_target(&target, args.adapter_version.as_deref())?;
        (vec![resolved], false)
    };

    let mut installed = 0usize;
    let mut current = 0usize;
    let mut skipped = 0usize;
    let mut results: Vec<HarnessResult> = Vec::new();

    for (manifest, version) in &targets {
        match install_for_manifest(
            manifest,
            version,
            &binary,
            args.adapter_version.as_deref(),
            !is_all,
            user_only,
            StageVars {
                bin: args.binary_path.as_deref(),
                sockets: &args.socket,
                replace_sockets: args.replace_sockets,
                context_cmd: args.context_cmd.as_deref(),
                origin: args.origin.as_deref(),
            },
        ) {
            Ok(outcome) => {
                if outcome.hooks > 0 {
                    println!(
                        "✓ {} — installed {} hook(s)",
                        manifest.display_name, outcome.hooks
                    );
                    installed += 1;
                    results.push(HarnessResult {
                        id: manifest.id.clone(),
                        status: "installed",
                        error: None,
                    });
                } else if outcome.up_to_date {
                    println!(
                        "✓ {} — already installed (up to date)",
                        manifest.display_name
                    );
                    current += 1;
                    results.push(HarnessResult {
                        id: manifest.id.clone(),
                        status: "current",
                        error: None,
                    });
                } else {
                    println!(
                        "- {} — no config file found (skipped)",
                        manifest.display_name
                    );
                    skipped += 1;
                    results.push(HarnessResult {
                        id: manifest.id.clone(),
                        status: "skipped",
                        error: None,
                    });
                }
            }
            Err(e) => {
                eprintln!("✗ {} — failed: {}", manifest.display_name, e);
                results.push(HarnessResult {
                    id: manifest.id.clone(),
                    status: "failed",
                    error: Some(e.to_string()),
                });
            }
        }
    }

    if installed == 0 && current == 0 && skipped > 0 {
        println!(
            "\nNo harness config files found. Create one or specify --harness <name>.\nBinary path used: {}",
            binary.display()
        );
        println!(
            "Hook command template: {} hook <harness> --event <Event>",
            binary.display()
        );
    } else if installed > 0 {
        println!(
            "\nInstalled hooks for {} harness(es). Restart the agent to activate.",
            installed
        );
        println!("Binary: {}", binary.display());
    } else {
        println!(
            "\nAll {} harness(es) already installed and up to date.",
            current
        );
        println!("Binary: {}", binary.display());
    }

    Ok(results)
}

/// A harness counts as detected only when one of its executables is installed:
/// `agent_cli.executables` (else id + aliases), plus `presence.binaries` for
/// editor shims such as `cursor`. `install --harness all` and `status` share this.
///
/// Config files and directories are deliberately NOT detection: `create: true`
/// install ops and sibling tools materialize them for harnesses the user never
/// installed (e.g. a stray `~/.qwen/settings.json`), so treating them as proof
/// would be self-seeding.
pub(crate) fn is_detected(manifest: &AdapterManifest) -> bool {
    let Some(vs) = manifest.versions.get(&manifest.default_version) else {
        return false;
    };
    let editor_shims = manifest
        .presence
        .iter()
        .flat_map(|presence| &presence.binaries)
        .any(|name| has_user_cli(name));
    if editor_shims {
        return true;
    }
    match vs.agent_cli.as_ref() {
        Some(cli) if !cli.executables.is_empty() => {
            cli.executables.iter().any(|name| has_user_cli(name))
        }
        _ => std::iter::once(&manifest.id)
            .chain(&manifest.aliases)
            .any(|name| has_user_cli(name)),
    }
}

// ---------------------------------------------------------------------------
// Op execution
// ---------------------------------------------------------------------------

struct Ctx<'a> {
    binary: &'a Path,
    sockets: &'a [PathBuf],
    replace_sockets: bool,
    context_cmd: Option<&'a Path>,
    origin: Option<&'a str>,
    adapter_version: Option<&'a str>,
    stage_dir: Option<PathBuf>,
}

impl Ctx<'_> {
    /// Sockets to embed in a config that already holds `commands` (ours and
    /// foreign ones alike).
    fn sockets_beside(&self, commands: &[String], manifest: &AdapterManifest) -> Vec<PathBuf> {
        if self.replace_sockets {
            return self.sockets.to_vec();
        }
        let existing: Vec<Vec<PathBuf>> = commands
            .iter()
            .filter(|c| {
                crate::commands::uninstall::command_is_ours(c, &manifest.id, &manifest.aliases)
            })
            .filter_map(|c| super::status::parse_hook_command(c))
            .map(|(_, sockets)| sockets.into_iter().map(PathBuf::from).collect())
            .collect();
        merge_sockets(&existing, self.sockets)
    }
}

/// Install-time settings baked into staged plugin assets. Each is `None`
/// unless given on the command line, so an asset falls back to its own
/// resolution (`INSTALL_BIN || resolveBinary()`) instead of pinning
/// whatever binary happened to run the install.
#[derive(Clone, Copy, Default)]
struct StageVars<'a> {
    bin: Option<&'a Path>,
    /// Every `--socket`; the asset receives all of them (see `socket_setting`).
    sockets: &'a [PathBuf],
    replace_sockets: bool,
    context_cmd: Option<&'a Path>,
    origin: Option<&'a str>,
}

/// Outcome of installing one harness: hooks written plus whether the harness
/// is present and up to date (nothing needed rewriting). The distinction
/// matters for plugin-bridge harnesses (e.g. Pi): a no-op re-run stages 0
/// files yet the harness is installed — reporting that as "skipped, no config
/// file" is wrong and sends users hunting for a config file that doesn't exist.
struct InstallOutcome {
    hooks: usize,
    up_to_date: bool,
}

fn install_for_manifest(
    manifest: &AdapterManifest,
    version: &str,
    binary: &Path,
    adapter_version: Option<&str>,
    explicit: bool,
    user_only: bool,
    vars: StageVars,
) -> anyhow::Result<InstallOutcome> {
    let vs = manifest
        .versions
        .get(version)
        .ok_or_else(|| anyhow::anyhow!("version '{}' not found", version))?;
    let mut ctx = Ctx {
        binary,
        sockets: vars.sockets,
        replace_sockets: vars.replace_sockets,
        context_cmd: vars.context_cmd,
        origin: vars.origin,
        adapter_version,
        stage_dir: None,
    };
    let mut total = 0usize;
    let mut touched_config = false;
    let mut up_to_date = false;

    for op in &vs.install {
        match op {
            InstallOp::JsonHooks {
                paths,
                create,
                root,
                entry_shape,
                name,
                fixed_fields,
                entry,
                dedupe,
                entry_overrides,
            } => {
                let paths = &scope_paths(paths, user_only);
                let (n, touched) = op_json_hooks(
                    manifest,
                    version,
                    paths,
                    *create,
                    root,
                    *entry_shape,
                    name.as_deref(),
                    fixed_fields.as_ref(),
                    entry,
                    dedupe.as_deref(),
                    entry_overrides,
                    &ctx,
                    explicit,
                )?;
                total += n;
                touched_config = touched_config || touched;
            }
            InstallOp::TomlHooks {
                paths,
                create,
                root,
                entry_shape,
                entry,
            } => {
                let paths = &scope_paths(paths, user_only);
                let (n, touched) = op_toml_hooks(
                    manifest,
                    version,
                    paths,
                    *create,
                    root,
                    *entry_shape,
                    entry,
                    &ctx,
                    explicit,
                )?;
                total += n;
                touched_config = touched_config || touched;
            }
            InstallOp::TomlListHooks {
                paths,
                create,
                list_key,
                entry,
                entry_overrides,
            } => {
                let paths = &scope_paths(paths, user_only);
                let (n, touched) = op_toml_list_hooks(
                    manifest,
                    version,
                    paths,
                    *create,
                    list_key,
                    entry,
                    entry_overrides,
                    &ctx,
                    explicit,
                )?;
                total += n;
                touched_config = touched_config || touched;
            }
            InstallOp::StageAssets {
                stage_dir,
                assets,
                managed_marker,
            } => {
                let (dir, n) = op_stage_assets(
                    &manifest.id,
                    stage_dir,
                    assets,
                    managed_marker.as_deref(),
                    vars,
                )?;
                up_to_date = up_to_date || dir.is_dir();
                ctx.stage_dir = Some(dir);
                total += n;
                touched_config = touched_config || n > 0;
            }
            InstallOp::RunCommand {
                command, optional, ..
            } => {
                if manifest.id == "hermes" && command == "hermes plugins enable agent-hooks" {
                    let hermes_home = expand_op_path("~/.hermes");
                    if let Ok(Some(changed)) =
                        super::hermes_config::try_enable_hermes_plugin(&hermes_home, total > 0)
                    {
                        up_to_date = true;
                        touched_config = touched_config || changed;
                        continue;
                    }
                }
                let ran = op_run_command(
                    command,
                    *optional,
                    ctx.stage_dir.as_deref(),
                    vs.notes.as_ref(),
                )?;
                up_to_date = up_to_date || ran;
            }
            InstallOp::JsonEdit {
                paths,
                pointer,
                mode,
                value,
                restore_on_uninstall,
                only_if_sole_json,
            } => {
                let paths = &scope_paths(paths, user_only);
                if let Some(sole) = only_if_sole_json.as_deref() {
                    if dir_has_other_json(&expand_op_path(sole)) {
                        println!(
                            "  note: other agent configs exist next to {sole}; leaving {pointer} unchanged"
                        );
                        continue;
                    }
                }
                let restore = *restore_on_uninstall && *mode == EditMode::Set;
                total += op_json_edit(paths, pointer, *mode, value.as_ref(), restore)?;
            }
            InstallOp::StatusLine(spec) => {
                let (n, touched) = op_status_line(
                    manifest,
                    spec,
                    &scope_paths(&spec.paths, user_only),
                    &ctx,
                    explicit,
                )?;
                total += n;
                touched_config = touched_config || touched;
            }
        }
    }

    if let Some(notes) = vs.notes.as_ref() {
        if total > 0 || touched_config {
            for line in &notes.post_install {
                println!("  note: {}", line);
            }
        }
    }

    up_to_date = up_to_date || touched_config || total > 0;
    // Non-explicit ("all") installs that touched nothing report hooks 0 so the
    // caller prints "skipped" — unless the harness is already installed and up
    // to date (plugin-bridge harnesses like Pi have no config file to touch on
    // a no-op re-run).
    if !explicit && !up_to_date {
        return Ok(InstallOutcome {
            hooks: 0,
            up_to_date: false,
        });
    }
    Ok(InstallOutcome {
        hooks: total,
        up_to_date,
    })
}

/// Drop cwd-relative (project-scope) paths when `user_only`.
fn scope_paths(paths: &[String], user_only: bool) -> Vec<String> {
    if !user_only {
        return paths.to_vec();
    }
    paths
        .iter()
        .filter(|p| expand_op_path(p).is_absolute())
        .cloned()
        .collect()
}

/// First existing path, else the first listed path when `create` (or the
/// install is explicit and this is the primary path).
fn pick_target_path(paths: &[String], create: bool, explicit: bool) -> Option<PathBuf> {
    for p in paths {
        let expanded = expand_op_path(p);
        if expanded.exists() {
            return Some(expanded);
        }
    }
    if create || explicit {
        paths.first().map(|p| expand_op_path(p))
    } else {
        None
    }
}

// --- json_hooks ---

/// Render the handler object for one host event: merge per-event overrides,
/// then interpolate `{event}` / `{command}` in every string. The `command`
/// field is always the canonical [`hook_command`] output (binary-aware +
/// socket/version stamped) unless the template embeds `{command}` inside a
/// larger custom command, in which case the template shape is kept.
fn render_entry(
    entry: &serde_json::Value,
    overrides: Option<&serde_json::Value>,
    host_event: &str,
    command: &str,
) -> serde_json::Value {
    let mut handler = entry.clone();
    if let (Some(h), Some(o)) = (
        handler.as_object_mut(),
        overrides.and_then(|v| v.as_object()),
    ) {
        for (k, v) in o {
            h.insert(k.clone(), v.clone());
        }
    }
    // Canonical command, unless the template builds a custom one around {command}.
    if let Some(obj) = handler.as_object_mut() {
        let custom = obj
            .get("command")
            .and_then(|c| c.as_str())
            .is_some_and(|s| s.contains("{command}"));
        if !custom {
            obj.insert(
                "command".to_string(),
                serde_json::Value::String(command.to_string()),
            );
        }
    }
    substitute_strings(&mut handler, host_event, command);
    handler
}

fn substitute_strings(value: &mut serde_json::Value, event: &str, command: &str) {
    match value {
        serde_json::Value::String(s) => {
            if s.contains("{event}") || s.contains("{command}") {
                *s = s.replace("{command}", command).replace("{event}", event);
            }
        }
        serde_json::Value::Array(arr) => {
            for v in arr {
                substitute_strings(v, event, command);
            }
        }
        serde_json::Value::Object(map) => {
            for v in map.values_mut() {
                substitute_strings(v, event, command);
            }
        }
        _ => {}
    }
}

/// Recursively collect every `command` string under `value` (descends into
/// matcher-group `hooks` arrays and named bundles).
fn collect_commands(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(cmd) = map.get("command").and_then(|c| c.as_str()) {
                out.push(cmd.to_string());
            }
            for v in map.values() {
                collect_commands(v, out);
            }
        }
        serde_json::Value::Array(arr) => {
            for v in arr {
                collect_commands(v, out);
            }
        }
        _ => {}
    }
}

/// Remove our stale entries (same harness id or manifest alias, e.g. entries
/// installed under an old id or a previous binary path) from an event array
/// in place, descending into matcher-group `hooks` arrays and dropping groups
/// left empty. Foreign entries and groups are never touched. Returns true
/// when anything was removed.
fn remove_stale_ours(
    entries: &mut Vec<serde_json::Value>,
    harness_id: &str,
    aliases: &[String],
) -> bool {
    let is_ours = |s: &str| crate::commands::uninstall::command_is_ours(s, harness_id, aliases);
    let mut removed = false;
    entries.retain_mut(|entry| {
        if let Some(hooks) = entry.get_mut("hooks").and_then(|h| h.as_array_mut()) {
            hooks.retain(|h| {
                let keep = !h
                    .get("command")
                    .and_then(|c| c.as_str())
                    .is_some_and(is_ours);
                if !keep {
                    removed = true;
                }
                keep
            });
            // Drop matcher groups left empty by stale removal; keep foreign groups.
            if hooks.is_empty() {
                removed = true;
                return false;
            }
            return true;
        }
        let ours = entry
            .get("command")
            .and_then(|c| c.as_str())
            .is_some_and(is_ours);
        if ours {
            removed = true;
            return false;
        }
        // Named-bundle leftovers or nested shapes: recurse generically.
        if entry.is_object() || entry.is_array() {
            let mut cmds = Vec::new();
            collect_commands(entry, &mut cmds);
            if cmds.iter().any(|c| is_ours(c)) {
                removed = true;
                return false;
            }
        }
        true
    });
    removed
}

/// Write our `wrapped` entry where the previous install left it, else at the
/// end, and drop every other stale entry of ours. Codex keys the user's
/// approval of a hook by its position, so moving ours would also invalidate
/// the approval of the foreign hooks behind it.
fn upsert_ours(
    entries: &mut Vec<serde_json::Value>,
    wrapped: serde_json::Value,
    harness_id: &str,
    aliases: &[String],
) {
    let is_ours = |value: &serde_json::Value| {
        let mut cmds = Vec::new();
        collect_commands(value, &mut cmds);
        cmds.iter()
            .any(|c| crate::commands::uninstall::command_is_ours(c, harness_id, aliases))
    };
    let Some(at) = entries.iter().position(is_ours) else {
        entries.push(wrapped);
        return;
    };
    // `at` and `inner` are the first of ours, so removing the others (the
    // null placeholder is not one) leaves both indexes valid.
    let shared_group = entries[at]
        .get("hooks")
        .and_then(|h| h.as_array())
        .filter(|hooks| !hooks.iter().all(is_ours));
    match shared_group {
        None => {
            entries[at] = serde_json::Value::Null;
            remove_stale_ours(entries, harness_id, aliases);
            entries[at] = wrapped;
        }
        // A group the user shares with other hooks: swap only our handler, if
        // the group matches the same tools as ours would.
        Some(hooks)
            if wrapped.get("hooks").is_some()
                && wrapped.get("matcher") == entries[at].get("matcher") =>
        {
            let inner = hooks.iter().position(is_ours).expect("group holds ours");
            entries[at]["hooks"][inner] = serde_json::Value::Null;
            remove_stale_ours(entries, harness_id, aliases);
            entries[at]["hooks"][inner] = wrapped["hooks"][0].clone();
        }
        Some(_) => {
            remove_stale_ours(entries, harness_id, aliases);
            entries.push(wrapped);
        }
    }
}

/// Effective entry shape for one host event: an event spec may override the
/// install op's shape (Antigravity lifecycle events install flat inside the
/// named bundle; its tool events keep matcher groups).
fn event_entry_shape(
    manifest: &AdapterManifest,
    version: &str,
    op_shape: EntryShape,
    host_event: &str,
) -> EntryShape {
    manifest
        .versions
        .get(version)
        .and_then(|v| v.events.get(host_event))
        .and_then(|e| e.entry_shape)
        .unwrap_or(op_shape)
}

/// True when `entries` already holds `command` in the shape `shape`
/// prescribes. Command-only matching is not enough: a same-command entry in
/// the wrong shape would otherwise pin the malformed config forever, since
/// dedupe short-circuits before stale removal can rewrite it.
fn handler_matches(got: &serde_json::Value, expected: &serde_json::Value) -> bool {
    match expected.as_object() {
        Some(want) => want.iter().all(|(k, v)| got.get(k) == Some(v)),
        None => got == expected,
    }
}

fn has_entry_in_shape(
    entries: &[serde_json::Value],
    handler: &serde_json::Value,
    command: &str,
    shape: EntryShape,
) -> bool {
    entries.iter().any(|entry| match shape {
        EntryShape::Flat => entry.get("hooks").is_none() && handler_matches(entry, handler),
        EntryShape::MatcherGroup | EntryShape::Group | EntryShape::Named => entry
            .get("hooks")
            .and_then(|h| h.as_array())
            .is_some_and(|hooks| hooks.iter().any(|h| handler_matches(h, handler))),
        EntryShape::Command => entry.as_str() == Some(command),
    })
}

fn navigate_parent<'a>(
    root: &'a mut serde_json::Value,
    segments: &[String],
) -> anyhow::Result<&'a mut serde_json::Map<String, serde_json::Value>> {
    let mut node = root;
    for seg in segments {
        if !node.is_object() {
            anyhow::bail!("config node '{}' is not an object", seg);
        }
        node = node
            .as_object_mut()
            .expect("checked")
            .entry(seg.clone())
            .or_insert_with(|| serde_json::Value::Object(Default::default()));
    }
    node.as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("config node is not an object"))
}

/// See the call site in [`op_json_hooks`]. Never creates nodes.
fn prune_normalize_only_json(
    doc: &mut serde_json::Value,
    manifest: &AdapterManifest,
    version: &str,
    root: &str,
    name: Option<&str>,
) -> bool {
    let Some(vs) = manifest.versions.get(version) else {
        return false;
    };
    let group = name.unwrap_or("agent-hooks");
    let mut pruned = false;
    for (host_event, _) in vs.events.iter().filter(|(_, spec)| !spec.install) {
        let segs: Vec<String> = root
            .split('.')
            .map(|s| s.replace("{event}", host_event).replace("{name}", group))
            .collect();
        let Some((key, parents)) = segs.split_last() else {
            continue;
        };
        let pointer: String = parents
            .iter()
            .map(|seg| format!("/{}", seg.replace('~', "~0").replace('/', "~1")))
            .collect();
        let Some(parent) = doc.pointer_mut(&pointer).and_then(|v| v.as_object_mut()) else {
            continue;
        };
        let Some(arr) = parent.get_mut(key.as_str()).and_then(|v| v.as_array_mut()) else {
            continue;
        };
        if remove_stale_ours(arr, &manifest.id, &manifest.aliases) {
            pruned = true;
            if arr.is_empty() {
                parent.remove(key.as_str());
            }
        }
    }
    pruned
}

#[allow(clippy::too_many_arguments)]
fn op_json_hooks(
    manifest: &AdapterManifest,
    version: &str,
    paths: &[String],
    create: bool,
    root: &str,
    entry_shape: EntryShape,
    name: Option<&str>,
    fixed_fields: Option<&serde_json::Map<String, serde_json::Value>>,
    entry: &serde_json::Value,
    _dedupe: Option<&str>,
    entry_overrides: &std::collections::BTreeMap<String, serde_json::Value>,
    ctx: &Ctx,
    explicit: bool,
) -> anyhow::Result<(usize, bool)> {
    let Some(target) = pick_target_path(paths, create, explicit) else {
        return Ok((0, false));
    };
    let existed = target.exists();

    let mut doc: serde_json::Value = if target.exists() {
        match load_json_doc(&target) {
            Some(d) => d,
            // Unparseable configs are skipped with a warning, never clobbered.
            None => return Ok((0, existed)),
        }
    } else {
        serde_json::Value::Object(Default::default())
    };
    if !doc.is_object() {
        eprintln!(
            "  warning: {}: root is not an object, skipping",
            target.display()
        );
        return Ok((0, existed));
    }

    let mut fixed_changed = false;
    if let Some(fields) = fixed_fields {
        let obj = doc.as_object_mut().expect("checked");
        for (k, v) in fields {
            if !obj.contains_key(k) {
                obj.insert(k.clone(), v.clone());
                fixed_changed = true;
            }
        }
    }

    // Host events come from the installing version's events map (canonical spelling).
    let host_events = version_events(manifest, version);

    let mut installed_commands = Vec::new();
    collect_commands(&doc, &mut installed_commands);
    let sockets = ctx.sockets_beside(&installed_commands, manifest);

    let mut added = 0usize;
    for host_event in &host_events {
        let command = hook_command(
            ctx.binary,
            &manifest.id,
            host_event,
            &sockets,
            ctx.context_cmd,
            ctx.origin,
            ctx.adapter_version,
        );
        let handler = render_entry(entry, entry_overrides.get(host_event), host_event, &command);
        let event_shape = event_entry_shape(manifest, version, entry_shape, host_event);
        let wrapped = match event_shape {
            EntryShape::Flat => handler.clone(),
            EntryShape::Group => serde_json::json!({
                "hooks": [handler.clone()]
            }),
            EntryShape::MatcherGroup | EntryShape::Named => serde_json::json!({
                "matcher": "*",
                "hooks": [handler.clone()]
            }),
            EntryShape::Command => {
                anyhow::bail!("entry_shape \"command\" is only supported by toml_hooks")
            }
        };

        // root like "hooks.{event}" or "{name}.{event}".
        let group = name.unwrap_or("agent-hooks");
        let segs: Vec<String> = root
            .split('.')
            .map(|s| s.replace("{event}", host_event).replace("{name}", group))
            .collect();
        let (parent_segs, event_key) = match segs.split_last() {
            Some((last, parent)) => (parent, last.clone()),
            None => anyhow::bail!("install root '{}' is empty", root),
        };
        // Per-event fault isolation: one malformed node (non-array where an
        // array is expected, unnavigable root) warns naming the host event
        // and continues with the remaining events.
        let step = (|| -> anyhow::Result<bool> {
            let parent = navigate_parent(&mut doc, parent_segs)?;
            if entry_shape == EntryShape::Named {
                parent
                    .entry("enabled".to_string())
                    .or_insert(serde_json::Value::Bool(true));
            }
            let arr = parent
                .entry(event_key)
                .or_insert_with(|| serde_json::Value::Array(Vec::new()));
            let vec = arr.as_array_mut().ok_or_else(|| {
                anyhow::anyhow!("hook entry for '{}' is not an array", host_event)
            })?;

            // dedupe "command_subset": skip when the exact command already
            // exists in the shape this event prescribes. The same command in
            // a wrong shape (e.g. matcher-wrapped lifecycle hooks the host's
            // parser rejects wholesale) must not short-circuit —
            // upsert_ours rewrites it.
            if has_entry_in_shape(vec, &handler, &command, event_shape) {
                return Ok(false);
            }
            upsert_ours(vec, wrapped, &manifest.id, &manifest.aliases);
            Ok(true)
        })();
        match step {
            Ok(true) => added += 1,
            Ok(false) => {}
            Err(e) => eprintln!("  warning: event '{}': skipping ({})", host_event, e),
        }
    }
    // Normalize-only events (`"install": false`) may still carry our entries
    // from an older install that registered every mapped key; prune them so
    // the host only sees the keys it fires. Foreign entries are kept, and a
    // key left empty is removed.
    let pruned = prune_normalize_only_json(&mut doc, manifest, version, root, name);
    if added == 0 && !fixed_changed && !pruned {
        return Ok((0, existed));
    }
    let pretty = serde_json::to_string_pretty(&doc)?;
    write_atomic(&target, &(pretty + "\n"))?;
    Ok((added, true))
}

// --- toml_hooks ---

/// Every string value in a TOML config, wherever a hook command may sit
/// (`command = "..."` rows and bare `<event> = "..."` keys).
fn collect_toml_strings(table: &toml_edit::Table, out: &mut Vec<String>) {
    for (_, item) in table.iter() {
        match item {
            toml_edit::Item::Value(v) => out.extend(v.as_str().map(str::to_string)),
            toml_edit::Item::Table(t) => collect_toml_strings(t, out),
            toml_edit::Item::ArrayOfTables(rows) => {
                for row in rows.iter() {
                    collect_toml_strings(row, out);
                }
            }
            toml_edit::Item::None => {}
        }
    }
}

/// Parse a TOML config we are about to edit. Invalid TOML is an error:
/// nothing is written.
fn parse_toml_config(
    target: &Path,
    existing: &str,
    manifest: &AdapterManifest,
) -> anyhow::Result<toml_edit::Document> {
    existing.parse().map_err(|e| {
        anyhow::anyhow!(
            "{}: invalid TOML, not modifying it for '{}' ({e})",
            target.display(),
            manifest.id
        )
    })
}

/// Reconcile our TOML hook rows with the commands this install would write.
/// `None`: the file already holds exactly `commands` (idempotent no-op).
/// `Some(doc)`: `doc` with every row of ours removed (stale binary, socket,
/// or context from an earlier install, including quoted paths with spaces),
/// ready for a fresh block to be appended.
fn reconcile_toml_commands(
    mut doc: toml_edit::Document,
    existing: &str,
    commands: &[String],
    remove_ours: impl FnOnce(&mut toml_edit::Table) -> usize,
) -> Option<toml_edit::Document> {
    let ours = remove_ours(doc.as_table_mut());
    // Quote-delimited so a command that is a prefix of a stale one
    // (e.g. one that gained `--socket`) does not read as current.
    if ours == commands.len()
        && commands
            .iter()
            .all(|c| existing.contains(&format!("\"{}\"", toml_escape(c))))
    {
        return None;
    }
    Some(doc)
}

/// Refuse to append `[<dotted>]` / `[[<dotted>]]` when the document already
/// defines that path in a way the append would make invalid TOML (a plain
/// table or value of the same name). Existing arrays of tables may be
/// appended to when `array_of_tables` is set.
fn ensure_toml_path_appendable(
    doc: &toml_edit::Document,
    target: &Path,
    dotted: &str,
    array_of_tables: bool,
) -> anyhow::Result<()> {
    let mut table = doc.as_table();
    let mut segs = dotted.split('.').peekable();
    while let Some(seg) = segs.next() {
        let Some(item) = table.get(seg) else {
            return Ok(());
        };
        if segs.peek().is_none() {
            anyhow::ensure!(
                array_of_tables && item.is_array_of_tables(),
                "{}: '{dotted}' already exists; refusing to append a duplicate table (merge the hook by hand)",
                target.display()
            );
            return Ok(());
        }
        let Some(next) = item.as_table() else {
            anyhow::bail!(
                "{}: '{seg}' (in '{dotted}') is not a table; refusing to write invalid TOML",
                target.display()
            );
        };
        table = next;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn op_toml_hooks(
    manifest: &AdapterManifest,
    version: &str,
    paths: &[String],
    create: bool,
    root: &str,
    entry_shape: EntryShape,
    entry: &serde_json::Value,
    ctx: &Ctx,
    explicit: bool,
) -> anyhow::Result<(usize, bool)> {
    let Some(target) = pick_target_path(paths, create, explicit) else {
        return Ok((0, false));
    };
    if entry_shape == EntryShape::Command {
        return toml_command_hooks(manifest, version, &target, root, ctx);
    }

    let existing =
        read_config(&target).map_err(|e| anyhow::anyhow!("{}: {e}", target.display()))?;
    let doc = parse_toml_config(&target, &existing, manifest)?;
    let mut installed_commands = Vec::new();
    collect_toml_strings(doc.as_table(), &mut installed_commands);
    let sockets = ctx.sockets_beside(&installed_commands, manifest);
    let host_events = version_events(manifest, version);
    let commands: Vec<String> = host_events
        .iter()
        .map(|host_event| {
            hook_command(
                ctx.binary,
                &manifest.id,
                host_event,
                &sockets,
                ctx.context_cmd,
                ctx.origin,
                ctx.adapter_version,
            )
        })
        .collect();
    let Some(doc) = reconcile_toml_commands(doc, &existing, &commands, |t| {
        crate::commands::uninstall::prune_toml_hooks(t, &manifest.id, &manifest.aliases)
    }) else {
        return Ok((0, true));
    };
    for host_event in &host_events {
        let event_shape = event_entry_shape(manifest, version, entry_shape, host_event);
        ensure_toml_path_appendable(
            &doc,
            &target,
            &root.replace("{event}", host_event),
            matches!(
                event_shape,
                EntryShape::MatcherGroup | EntryShape::Group | EntryShape::Named
            ),
        )?;
    }
    let mut out = doc.to_string();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!(
        "\n# Added by agent-hooks for harness '{}'\n",
        manifest.id
    ));
    for (host_event, command) in host_events.iter().zip(&commands) {
        let handler = render_entry_toml(entry, host_event, command);
        let dotted = root.replace("{event}", host_event);
        let event_shape = event_entry_shape(manifest, version, entry_shape, host_event);
        match event_shape {
            EntryShape::Flat => {
                out.push_str(&format!("[{}]\n", dotted));
                out.push_str(&handler);
                out.push('\n');
            }
            // Only reachable through a per-event override; the bare-string
            // form still beats a table jcode-style harnesses can't parse.
            EntryShape::Command => {
                out.push_str(&format!("{} = \"{}\"\n", dotted, toml_escape(command)));
            }
            EntryShape::Group => {
                out.push_str(&format!("[[{}]]\n", dotted));
                out.push_str(&format!("[[{}.hooks]]\n", dotted));
                out.push_str(&handler);
                out.push('\n');
            }
            EntryShape::MatcherGroup | EntryShape::Named => {
                out.push_str(&format!("[[{}]]\nmatcher = \"*\"\n", dotted));
                out.push_str(&format!("[[{}.hooks]]\n", dotted));
                out.push_str(&handler);
                out.push('\n');
            }
        }
    }

    write_atomic(&target, &out)?;
    Ok((host_events.len(), true))
}

/// `op: "toml_list_hooks"`: append one `[[<list_key>]]` table per installed
/// host event to a shared TOML config whose hook format has no per-event
/// key (Kimi Code `config.toml`, Mistral Vibe `hooks.toml`). Text-append
/// under a marker comment like `toml_hooks`, so unrelated tables, rows,
/// and comments survive untouched. Idempotent via the same
/// installer-command check (own id or any alias): a re-run that finds our
/// command already present writes nothing.
#[allow(clippy::too_many_arguments)]
fn op_toml_list_hooks(
    manifest: &AdapterManifest,
    version: &str,
    paths: &[String],
    create: bool,
    list_key: &str,
    entry: &serde_json::Value,
    entry_overrides: &std::collections::BTreeMap<String, serde_json::Value>,
    ctx: &Ctx,
    explicit: bool,
) -> anyhow::Result<(usize, bool)> {
    let Some(target) = pick_target_path(paths, create, explicit) else {
        return Ok((0, false));
    };

    let existing =
        read_config(&target).map_err(|e| anyhow::anyhow!("{}: {e}", target.display()))?;
    let doc = parse_toml_config(&target, &existing, manifest)?;
    let mut installed_commands = Vec::new();
    collect_toml_strings(doc.as_table(), &mut installed_commands);
    let sockets = ctx.sockets_beside(&installed_commands, manifest);
    let host_events = version_events(manifest, version);
    let commands: Vec<String> = host_events
        .iter()
        .map(|host_event| {
            hook_command(
                ctx.binary,
                &manifest.id,
                host_event,
                &sockets,
                ctx.context_cmd,
                ctx.origin,
                ctx.adapter_version,
            )
        })
        .collect();
    let Some(doc) = reconcile_toml_commands(doc, &existing, &commands, |t| {
        crate::commands::uninstall::prune_toml_list_hooks(
            t,
            list_key,
            &manifest.id,
            &manifest.aliases,
        )
    }) else {
        return Ok((0, true));
    };
    ensure_toml_path_appendable(&doc, &target, list_key, true)?;
    let mut out = doc.to_string();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!(
        "\n# Added by agent-hooks for harness '{}'\n",
        manifest.id
    ));
    for (host_event, command) in host_events.iter().zip(&commands) {
        let handler = render_entry(entry, entry_overrides.get(host_event), host_event, command);
        let Some(obj) = handler.as_object() else {
            continue;
        };
        out.push_str(&format!("[[{}]]\n", list_key));
        push_toml_keys(&mut out, obj);
        out.push('\n');
    }

    write_atomic(&target, &out)?;
    Ok((host_events.len(), true))
}

/// `entry_shape: "command"`: set `<root>` (e.g. `hooks.<event>`) to the bare
/// command string, structurally, so an existing `[hooks]` table is reused
/// and user comments survive. Mirrors legacy B2V agent_config/agents/jcode.rs
/// `write_jcode_hooks`: one command per event, so a foreign command already
/// on an event is left alone (warned), ours is rewritten in place.
fn toml_command_hooks(
    manifest: &AdapterManifest,
    version: &str,
    target: &Path,
    root: &str,
    ctx: &Ctx,
) -> anyhow::Result<(usize, bool)> {
    let existed = target.exists();
    let raw = if existed {
        std::fs::read_to_string(target)?
    } else {
        String::new()
    };
    let mut doc: toml_edit::Document = match raw.parse() {
        Ok(d) => d,
        Err(e) => {
            eprintln!(
                "  warning: {}: invalid TOML ({e}), skipping",
                target.display()
            );
            return Ok((0, existed));
        }
    };
    let mut installed_commands = Vec::new();
    collect_toml_strings(doc.as_table(), &mut installed_commands);
    let sockets = ctx.sockets_beside(&installed_commands, manifest);
    let mut changed = 0usize;
    let mut present = 0usize;
    for host_event in version_events(manifest, version) {
        let command = hook_command(
            ctx.binary,
            &manifest.id,
            &host_event,
            &sockets,
            ctx.context_cmd,
            ctx.origin,
            ctx.adapter_version,
        );
        let dotted = root.replace("{event}", &host_event);
        let Some((parents, key)) =
            dotted
                .split('.')
                .collect::<Vec<_>>()
                .split_last()
                .map(|(k, p)| {
                    (
                        p.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                        k.to_string(),
                    )
                })
        else {
            anyhow::bail!("install root '{}' is empty", root);
        };
        let Some(table) = toml_table_at(doc.as_table_mut(), &parents) else {
            eprintln!(
                "  warning: {}: '{}' is not a table, skipping {host_event}",
                target.display(),
                parents.join(".")
            );
            continue;
        };
        match table.get(&key).and_then(|i| i.as_str()) {
            Some(cur) if cur == command => {
                present += 1;
                continue;
            }
            Some(cur)
                if !crate::commands::uninstall::command_is_ours(
                    cur,
                    &manifest.id,
                    &manifest.aliases,
                ) =>
            {
                eprintln!(
                    "  warning: {}: {dotted} already runs another command (one per event); left unchanged",
                    target.display()
                );
                continue;
            }
            None if table.contains_key(&key) => {
                eprintln!(
                    "  warning: {}: {dotted} is not a command string; left unchanged",
                    target.display()
                );
                continue;
            }
            _ => {}
        }
        table.insert(&key, toml_edit::value(command));
        changed += 1;
    }
    // Normalize-only events may carry our commands from an older install
    // that registered every mapped event; drop those so the host only sees
    // the keys it supports.
    let normalize_only = manifest
        .versions
        .get(version)
        .map(|v| {
            v.events
                .iter()
                .filter(|(_, spec)| !spec.install)
                .map(|(k, _)| k.clone())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    for host_event in normalize_only {
        let dotted = root.replace("{event}", &host_event);
        let parts: Vec<String> = dotted.split('.').map(str::to_string).collect();
        let Some((key, parents)) = parts.split_last() else {
            continue;
        };
        let Some(table) = toml_table_get_mut(doc.as_table_mut(), parents) else {
            continue;
        };
        if table.get(key).and_then(|i| i.as_str()).is_some_and(|cur| {
            crate::commands::uninstall::command_is_ours(cur, &manifest.id, &manifest.aliases)
        }) {
            table.remove(key);
            changed += 1;
        }
    }
    if changed > 0 {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        write_atomic(target, &doc.to_string())?;
    }
    Ok((changed, changed > 0 || present > 0 || existed))
}

/// Walk existing dotted `parents` tables without creating any.
fn toml_table_get_mut<'a>(
    table: &'a mut toml_edit::Table,
    parents: &[String],
) -> Option<&'a mut toml_edit::Table> {
    let Some((first, rest)) = parents.split_first() else {
        return Some(table);
    };
    toml_table_get_mut(table.get_mut(first)?.as_table_mut()?, rest)
}

/// Walk (creating as needed) the dotted `parents` tables; `None` when a
/// segment exists but is not a table.
fn toml_table_at<'a>(
    table: &'a mut toml_edit::Table,
    parents: &[String],
) -> Option<&'a mut toml_edit::Table> {
    let Some((first, rest)) = parents.split_first() else {
        return Some(table);
    };
    let next = table
        .entry(first)
        .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_mut()?;
    toml_table_at(next, rest)
}

/// Render an entry template as TOML key lines (`command` escaped).
fn render_entry_toml(entry: &serde_json::Value, event: &str, command: &str) -> String {
    let mut handler = entry.clone();
    if let Some(obj) = handler.as_object_mut() {
        obj.insert(
            "command".to_string(),
            serde_json::Value::String(command.to_string()),
        );
    }
    substitute_strings(&mut handler, event, command);
    let mut out = String::new();
    if let Some(obj) = handler.as_object() {
        push_toml_keys(&mut out, obj);
    }
    out
}

/// Serialize one flat JSON object as TOML `key = value` lines (sorted keys).
/// Strings are quoted, numbers/bools are bare, and anything nested falls
/// back to its JSON encoding in a quoted string.
fn push_toml_keys(out: &mut String, obj: &serde_json::Map<String, serde_json::Value>) {
    let mut keys: Vec<&String> = obj.keys().collect();
    keys.sort();
    for k in keys {
        let v = &obj[k];
        match v {
            serde_json::Value::String(s) => {
                out.push_str(&format!("{} = \"{}\"\n", k, toml_escape(s)));
            }
            serde_json::Value::Number(_) | serde_json::Value::Bool(_) => {
                out.push_str(&format!("{} = {}\n", k, v));
            }
            _ => {
                out.push_str(&format!(
                    "{} = \"{}\"\n",
                    k,
                    toml_escape(&serde_json::to_string(v).unwrap_or_default())
                ));
            }
        }
    }
}

// --- stage_assets ---

fn op_stage_assets(
    harness: &str,
    stage_dir_raw: &str,
    assets: &[agent_hooks_adapters::manifest::AssetSpec],
    managed_marker: Option<&str>,
    vars: StageVars,
) -> anyhow::Result<(PathBuf, usize)> {
    let dir = expand_op_path(stage_dir_raw);
    std::fs::create_dir_all(&dir)?;
    let mut written = 0usize;
    for asset in assets {
        let mut content = staged_asset_source(harness, asset, managed_marker)?;
        let dest = dir.join(&asset.path);
        let existing = std::fs::read_to_string(&dest).ok();
        // Always rendered from the embedded template, so a reinstall with
        // different settings rewrites the file cleanly.
        if is_code_asset(&asset.path) {
            let installed: Vec<Vec<PathBuf>> = existing
                .iter()
                .filter(|c| !vars.replace_sockets && c.contains("managed by agent-hooks"))
                .map(|c| super::status::parse_install_socket(c))
                .map(|sockets| sockets.into_iter().map(PathBuf::from).collect())
                .collect();
            let sockets = merge_sockets(&installed, vars.sockets);
            let vars = StageVars {
                sockets: &sockets,
                ..vars
            };
            content = substitute_install_placeholders(&content, vars);
        }
        if let Some(parent) = dest.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        if existing.as_deref() != Some(content.as_str()) {
            write_atomic(&dest, &content)?;
            written += 1;
        }
    }
    Ok((dir, written))
}

/// Restage plugins an older version of this binary staged, keeping the
/// settings baked into them. Returns how many files changed. Replacing the
/// binary does not touch the plugins it staged, so they would otherwise keep
/// running the old code.
///
/// A harness is left alone unless its plugin is installed and runs this very
/// binary: a dev build or a second install must not rewrite another's plugin.
/// Never pass a project-tier manifest: nobody asked for this write, and a
/// cloned repo must not choose what it puts where.
pub(crate) fn refresh_staged_plugin(manifest: &AdapterManifest) -> anyhow::Result<usize> {
    let Some(vs) = manifest.versions.get(&manifest.default_version) else {
        return Ok(0);
    };
    let mut ops = Vec::new();
    let mut installed: Vec<String> = Vec::new();
    for op in &vs.install {
        let InstallOp::StageAssets {
            stage_dir,
            assets,
            managed_marker,
        } = op
        else {
            continue;
        };
        ops.push((stage_dir, assets, managed_marker.as_deref()));
        let Some(marker) = managed_marker.as_deref() else {
            continue;
        };
        let dir = expand_op_path(stage_dir);
        installed.extend(
            assets
                .iter()
                .filter_map(|asset| std::fs::read_to_string(dir.join(&asset.path)).ok())
                .filter(|content| content.lines().next() == Some(marker)),
        );
    }
    if installed.is_empty() {
        return Ok(0);
    }
    let setting = |name: &str| {
        installed
            .iter()
            .find_map(|content| super::status::install_setting(content, name))
    };
    let bin = setting("INSTALL_BIN");
    if !plugin_runs_this_binary(bin.as_deref()) {
        return Ok(0);
    }
    let sockets: Vec<PathBuf> = installed
        .iter()
        .map(|content| super::status::parse_install_socket(content))
        .find(|sockets| !sockets.is_empty())
        .unwrap_or_default()
        .into_iter()
        .map(PathBuf::from)
        .collect();
    let context_cmd = setting("INSTALL_CONTEXT_CMD");
    let origin = setting("INSTALL_ORIGIN");
    let vars = StageVars {
        bin: bin.as_deref().map(Path::new),
        sockets: &sockets,
        replace_sockets: true,
        context_cmd: context_cmd.as_deref().map(Path::new),
        origin: origin.as_deref(),
    };
    let mut written = 0;
    for (stage_dir, assets, marker) in ops {
        written += op_stage_assets(&manifest.id, stage_dir, assets, marker, vars)?.1;
    }
    Ok(written)
}

/// Whether a staged plugin spawns the running executable: the binary baked
/// into it, else the one its own `resolveBinary()` finds.
fn plugin_runs_this_binary(baked: Option<&str>) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let resolved = match baked {
        Some(bin) => Some(PathBuf::from(bin)),
        None => std::env::var_os("PATH")
            .iter()
            .flat_map(std::env::split_paths)
            .chain([
                crate::paths::expand_tilde("~/.local/bin"),
                crate::paths::expand_tilde("~/.cargo/bin"),
                PathBuf::from("/usr/local/bin"),
            ])
            .find_map(|dir| crate::paths::binary_in_dir(&dir, "agent-hooks")),
    };
    resolved.is_some_and(|bin| super::status::same_binary(&bin.display().to_string(), &exe))
}

/// What `install` stages for `asset` before its install placeholders are
/// filled in. `status` compares installed plugins against this to spot assets
/// left behind by an older binary.
pub(crate) fn staged_asset_source(
    harness: &str,
    asset: &agent_hooks_adapters::manifest::AssetSpec,
    managed_marker: Option<&str>,
) -> anyhow::Result<String> {
    let content = if let Some(key) = asset.embedded.as_deref() {
        agent_hooks_adapters::embedded_asset(harness, key)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "unknown embedded asset '{harness}/{key}' — expected a file under \
                     crates/agent-hooks-adapters/builtin/{harness}/assets/{key}"
                )
            })?
            .to_string()
    } else if let Some(t) = asset.template.as_ref() {
        match t {
            serde_json::Value::String(s) => s.clone(),
            _ => serde_json::to_string_pretty(t)?,
        }
    } else {
        anyhow::bail!("asset '{}' has neither embedded nor template", asset.path);
    };
    // Managed marker is a source comment (`//! ...`, `// ...`). Only valid
    // in code assets — prepending it to JSON (package.json) corrupts the
    // file and breaks consumers that parse it (`omp plugin install` ->
    // `SyntaxError: Failed to parse JSON`). Skip JSON assets.
    let is_json = std::path::Path::new(&asset.path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("json"));
    Ok(match managed_marker {
        Some(marker) if !is_json && !content.starts_with(marker) => format!("{marker}\n{content}"),
        _ => content,
    })
}

/// Script assets that carry install placeholders. JSON/markdown assets are
/// never rewritten: a token there is data, not a setting.
fn is_code_asset(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| {
            ["ts", "js", "mjs", "cjs", "mts", "cts", "py"]
                .iter()
                .any(|x| e.eq_ignore_ascii_case(x))
        })
}

/// Replace each quoted placeholder token (`"__AGENT_HOOKS_BIN__"`, same for
/// `_SOCKET__` / `_CONTEXT_CMD__`, single or double quotes) with a JSON
/// string literal — valid in JS/TS and Python alike, and escape-safe for
/// quotes/backslashes in paths. Unset settings become `""` so the asset's
/// own fallback applies.
/// JSON string literal for the socket setting: empty for none, the bare path
/// for one (the form older installs wrote), otherwise a JSON array of paths
/// carried inside the string. Assets and `status` accept both.
fn socket_setting(sockets: &[PathBuf]) -> String {
    let paths: Vec<String> = sockets.iter().map(|p| p.display().to_string()).collect();
    let value = match paths.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        many => serde_json::to_string(many).expect("paths serialize"),
    };
    serde_json::to_string(&value).expect("string serializes")
}

fn substitute_install_placeholders(content: &str, vars: StageVars) -> String {
    let literal = |p: Option<&Path>| {
        serde_json::to_string(&p.map(|p| p.display().to_string()).unwrap_or_default())
            .expect("string serializes")
    };
    let mut out = content.to_string();
    for (token, value) in [
        ("__AGENT_HOOKS_BIN__", literal(vars.bin)),
        ("__AGENT_HOOKS_SOCKET__", socket_setting(vars.sockets)),
        ("__AGENT_HOOKS_CONTEXT_CMD__", literal(vars.context_cmd)),
        (
            "__AGENT_HOOKS_ORIGIN__",
            serde_json::to_string(vars.origin.unwrap_or_default()).expect("string serializes"),
        ),
    ] {
        for q in ['"', '\x27'] {
            out = out.replace(&format!("{q}{token}{q}"), &value);
        }
    }
    out
}

// --- run_command ---

/// Run a manifest `run_command` op. Returns `true` when the command actually
/// executed successfully, `false` when an optional command was skipped
/// (binary missing / failed but tolerated). Required failures still bail.
fn op_run_command(
    command_raw: &str,
    optional: bool,
    stage_dir: Option<&Path>,
    notes: Option<&agent_hooks_adapters::manifest::Notes>,
) -> anyhow::Result<bool> {
    let stage = stage_dir
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let rendered = command_raw.replace("{stage_dir}", &stage);
    let program = rendered.split_whitespace().next().unwrap_or_default();

    if !program.is_empty() && !executable_available(program) {
        if optional {
            print_notes(notes);
            println!("  (skipped '{}': '{}' not on PATH)", rendered, program);
            return Ok(false);
        }
        anyhow::bail!("could not run '{}': '{}' not on PATH", rendered, program);
    }

    match run_shell_timeout(&rendered) {
        Ok(Some(s)) if s.success() => Ok(true),
        Ok(Some(s)) => {
            print_notes(notes);
            if optional {
                println!("  (command exited with {}: {})", s, rendered);
                Ok(false)
            } else {
                anyhow::bail!("command exited with {}: {}", s, rendered)
            }
        }
        // Timeout counts as command failure: optional prints notes and skips,
        // required bails.
        Ok(None) => {
            print_notes(notes);
            if optional {
                println!("  (command timed out after 120s: {})", rendered);
                Ok(false)
            } else {
                anyhow::bail!("command timed out after 120s: {}", rendered)
            }
        }
        Err(e) => {
            print_notes(notes);
            if optional {
                println!("  (could not run '{}': {})", rendered, e);
                Ok(false)
            } else {
                anyhow::bail!("could not run '{}': {}", rendered, e)
            }
        }
    }
}

/// Run `rendered` through the platform shell, killing the child if it exceeds
/// 120s. Returns `Ok(None)` on timeout (treated as failure by the caller).
fn run_shell_timeout(rendered: &str) -> std::io::Result<Option<std::process::ExitStatus>> {
    use std::time::{Duration, Instant};
    const TIMEOUT: Duration = Duration::from_secs(120);

    #[cfg(unix)]
    let mut child = std::process::Command::new("sh")
        .args(["-c", rendered])
        .env("PATH", crate::paths::user_cli_path_env())
        .spawn()?;
    #[cfg(windows)]
    let mut child = std::process::Command::new("cmd")
        .args(["/C", rendered])
        .env("PATH", crate::paths::user_cli_path_env())
        .spawn()?;
    #[cfg(not(any(unix, windows)))]
    return Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "unsupported platform",
    ));

    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if Instant::now() >= deadline {
            // Child kill (a unix process-group kill would also work but costs
            // a pre_exec hook); reap the child to avoid zombies.
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn executable_available(program: &str) -> bool {
    if program.contains('/') || program.contains('\\') {
        return Path::new(program).exists();
    }
    crate::paths::user_cli_dirs().iter().any(|dir| {
        dir.join(program).is_file()
            || (cfg!(windows) && dir.join(format!("{program}.exe")).is_file())
    })
}

fn print_notes(notes: Option<&agent_hooks_adapters::manifest::Notes>) {
    if let Some(n) = notes {
        for line in &n.post_install {
            println!("  note: {}", line);
        }
    }
}

// --- json_edit ---

fn op_json_edit(
    paths: &[String],
    pointer: &str,
    mode: EditMode,
    value: Option<&serde_json::Value>,
    record_previous: bool,
) -> anyhow::Result<usize> {
    let mut changed = 0usize;
    for raw in paths {
        let path = expand_op_path(raw);
        if !path.exists() {
            if mode != EditMode::Set {
                continue;
            }
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            write_atomic(&path, "{}\n")?;
        }
        let data = match read_config(&path) {
            Ok(d) => d,
            Err(e) => {
                eprintln!(
                    "  warning: {}: unreadable, skipping ({})",
                    path.display(),
                    e
                );
                continue;
            }
        };
        let mut doc: serde_json::Value = match serde_json::from_str(&strip_jsonc(&data)) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("  warning: {}: not JSON, skipping ({})", path.display(), e);
                continue;
            }
        };
        let before = changed;
        let parts = parse_pointer(pointer)?;
        match mode {
            EditMode::AppendUnique => {
                let Some(v) = value else { continue };
                let node = navigate_create(&mut doc, &parts)?;
                let arr = node.as_array_mut().ok_or_else(|| {
                    anyhow::anyhow!("{}: '{}' is not an array", path.display(), pointer)
                })?;
                if !arr.contains(v) {
                    arr.push(v.clone());
                    changed += 1;
                }
            }
            EditMode::Set => {
                let Some(v) = value else { continue };
                if record_previous {
                    record_json_edit_state(&path, pointer, doc.pointer(pointer), v)?;
                }
                if set_pointer(&mut doc, &parts, v.clone()) {
                    // Legacy B2V kiro.rs `set_kiro_default_agent` keeps a
                    // backup copy of the settings file it rewrites.
                    if record_previous {
                        let _ = std::fs::copy(&path, json_edit_backup_path(&path));
                    }
                    changed += 1;
                }
            }
            EditMode::Remove => {
                if remove_pointer(&mut doc, &parts) {
                    changed += 1;
                }
            }
        }
        if changed > before {
            write_atomic(&path, &(serde_json::to_string_pretty(&doc)? + "\n"))?;
        }
    }
    Ok(changed)
}

/// Sidecar recording what a `restore_on_uninstall` edit replaced, keyed by
/// pointer: `{"<pointer>": {"set": <ours>, "previous": <old>}}`, with
/// `previous` omitted when the key did not exist.
fn json_edit_state_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".agent-hooks-state.json");
    path.with_file_name(name)
}

fn json_edit_backup_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".agent-hooks.bak");
    path.with_file_name(name)
}

/// Missing sidecar reads as empty; an unreadable or corrupt one is an error
/// so the recorded originals are never silently overwritten.
fn read_json_edit_state(path: &Path) -> anyhow::Result<serde_json::Map<String, serde_json::Value>> {
    let state_path = json_edit_state_path(path);
    let data =
        read_config(&state_path).map_err(|e| anyhow::anyhow!("{}: {e}", state_path.display()))?;
    if data.trim().is_empty() {
        return Ok(Default::default());
    }
    match serde_json::from_str(&data) {
        Ok(serde_json::Value::Object(map)) => Ok(map),
        _ => anyhow::bail!(
            "{}: not a JSON object; fix or delete it",
            state_path.display()
        ),
    }
}

/// First install wins: a reinstall must not overwrite the user's original
/// value with our own.
fn record_json_edit_state(
    path: &Path,
    pointer: &str,
    previous: Option<&serde_json::Value>,
    ours: &serde_json::Value,
) -> anyhow::Result<()> {
    let mut state = read_json_edit_state(path)?;
    if state.contains_key(pointer) {
        return Ok(());
    }
    let mut entry = serde_json::Map::new();
    entry.insert("set".into(), ours.clone());
    if let Some(prev) = previous {
        entry.insert("previous".into(), prev.clone());
    }
    state.insert(pointer.to_string(), serde_json::Value::Object(entry));
    write_atomic(
        &json_edit_state_path(path),
        &(serde_json::to_string_pretty(&state)? + "\n"),
    )?;
    Ok(())
}

/// Undo a `restore_on_uninstall` json_edit. Only acts while the key still
/// holds our value (a user who changed it since keeps their choice): puts
/// back the recorded previous value, else removes the key. Returns the
/// number of files changed.
pub(crate) fn revert_json_edit(
    paths: &[String],
    pointer: &str,
    ours: &serde_json::Value,
) -> anyhow::Result<usize> {
    let mut changed = 0usize;
    for raw in paths {
        let path = expand_op_path(raw);
        let Ok(data) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(mut doc) = serde_json::from_str::<serde_json::Value>(&strip_jsonc(&data)) else {
            eprintln!("  warning: {}: not JSON, leaving {pointer}", path.display());
            continue;
        };
        let mut state = read_json_edit_state(&path)?;
        let recorded = state.remove(pointer);
        let ours = recorded
            .as_ref()
            .and_then(|r| r.get("set"))
            .unwrap_or(ours)
            .clone();
        if doc.pointer(pointer) == Some(&ours) {
            let parts = parse_pointer(pointer)?;
            let edited = match recorded.as_ref().and_then(|r| r.get("previous")) {
                Some(prev) => set_pointer(&mut doc, &parts, prev.clone()),
                None => remove_pointer(&mut doc, &parts),
            };
            if edited {
                write_atomic(&path, &(serde_json::to_string_pretty(&doc)? + "\n"))?;
                changed += 1;
            }
        }
        if recorded.is_some() {
            let state_path = json_edit_state_path(&path);
            if state.is_empty() {
                let _ = std::fs::remove_file(state_path);
            } else {
                write_atomic(&state_path, &(serde_json::to_string_pretty(&state)? + "\n"))?;
            }
        }
    }
    Ok(changed)
}

/// True when `file`'s directory holds a `*.json` other than `file` itself.
fn dir_has_other_json(file: &Path) -> bool {
    let Some(dir) = file.parent() else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|e| {
        let p = e.path();
        p != file
            && p.extension()
                .and_then(|x| x.to_str())
                .is_some_and(|x| x.eq_ignore_ascii_case("json"))
    })
}

/// Put our command in the harness's status line, around the user's own.
/// Returns (entries written, whether ours is in place).
fn op_status_line(
    manifest: &AdapterManifest,
    spec: &StatusLineSpec,
    paths: &[String],
    ctx: &Ctx,
    explicit: bool,
) -> anyhow::Result<(usize, bool)> {
    let Some(path) = pick_target_path(paths, true, explicit) else {
        return Ok((0, false));
    };
    // A settings file is no reason to create the home of an absent harness.
    if !explicit && !path.parent().is_some_and(Path::is_dir) {
        return Ok((0, false));
    }
    let data = read_config(&path)?;
    let mut doc: serde_json::Value = if data.trim().is_empty() {
        serde_json::json!({})
    } else {
        serde_json::from_str(&strip_jsonc(&data))
            .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?
    };
    let mut installed_commands = Vec::new();
    collect_commands(&doc, &mut installed_commands);
    let command = hook_command(
        ctx.binary,
        &manifest.id,
        &spec.event,
        &ctx.sockets_beside(&installed_commands, manifest),
        ctx.context_cmd,
        ctx.origin,
        ctx.adapter_version,
    );
    let current = doc.pointer(&spec.pointer);
    let setting = super::status_line::installed(current, &spec.entry, &command, |existing| {
        super::uninstall::command_is_ours(existing, &manifest.id, &manifest.aliases)
    });
    if current == Some(&setting) {
        return Ok((0, true));
    }
    if !set_pointer(&mut doc, &parse_pointer(&spec.pointer)?, setting) {
        anyhow::bail!("{}: cannot set {}", path.display(), spec.pointer);
    }
    write_atomic(&path, &(serde_json::to_string_pretty(&doc)? + "\n"))?;
    Ok((1, true))
}

/// Give the status line back to whoever had it. Returns the number of files
/// changed.
pub(crate) fn revert_status_line(
    manifest: &AdapterManifest,
    spec: &StatusLineSpec,
) -> anyhow::Result<usize> {
    let mut changed = 0;
    for raw in &spec.paths {
        let path = expand_op_path(raw);
        let Ok(data) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(mut doc) = serde_json::from_str::<serde_json::Value>(&strip_jsonc(&data)) else {
            eprintln!(
                "  warning: {}: not JSON, leaving {}",
                path.display(),
                spec.pointer
            );
            continue;
        };
        let Some(current) = doc.pointer(&spec.pointer) else {
            continue;
        };
        let left = super::status_line::uninstalled(current, &spec.entry, |existing| {
            super::uninstall::command_is_ours(existing, &manifest.id, &manifest.aliases)
        });
        let Some(left) = left else {
            continue;
        };
        let parts = parse_pointer(&spec.pointer)?;
        let edited = match left {
            Some(setting) => set_pointer(&mut doc, &parts, setting),
            None => remove_pointer(&mut doc, &parts),
        };
        if edited {
            write_atomic(&path, &(serde_json::to_string_pretty(&doc)? + "\n"))?;
            changed += 1;
        }
    }
    Ok(changed)
}

fn parse_pointer(pointer: &str) -> anyhow::Result<Vec<String>> {
    if pointer.is_empty() || pointer == "/" {
        return Ok(Vec::new());
    }
    if !pointer.starts_with('/') {
        anyhow::bail!("json_edit pointer must start with '/': {}", pointer);
    }
    Ok(pointer[1..]
        .split('/')
        .map(|s| s.replace("~1", "/").replace("~0", "~"))
        .collect())
}

fn navigate_create<'a>(
    doc: &'a mut serde_json::Value,
    parts: &[String],
) -> anyhow::Result<&'a mut serde_json::Value> {
    let mut node = doc;
    for part in parts {
        if node.get(part).is_none() {
            node.as_object_mut()
                .ok_or_else(|| anyhow::anyhow!("cannot descend into non-object"))?
                .insert(part.clone(), serde_json::Value::Object(Default::default()));
        }
        node = node
            .get_mut(part)
            .ok_or_else(|| anyhow::anyhow!("cannot resolve pointer segment"))?;
    }
    Ok(node)
}

/// Set the value at `parts`; returns true when the document changed.
fn set_pointer(doc: &mut serde_json::Value, parts: &[String], value: serde_json::Value) -> bool {
    if parts.is_empty() {
        let changed = *doc != value;
        *doc = value;
        return changed;
    }
    let parent = match navigate_create(doc, &parts[..parts.len() - 1]) {
        Ok(n) => n,
        Err(_) => return false,
    };
    let last = &parts[parts.len() - 1];
    if let Some(obj) = parent.as_object_mut() {
        let changed = obj.get(last) != Some(&value);
        obj.insert(last.clone(), value);
        changed
    } else if let Some(arr) = parent.as_array_mut() {
        match last.parse::<usize>() {
            Ok(i) if i < arr.len() => {
                let changed = arr[i] != value;
                arr[i] = value;
                changed
            }
            Ok(i) if i == arr.len() => {
                arr.push(value);
                true
            }
            _ => false,
        }
    } else {
        false
    }
}

fn remove_pointer(doc: &mut serde_json::Value, parts: &[String]) -> bool {
    if parts.is_empty() {
        return false;
    }
    let mut node = doc;
    for part in &parts[..parts.len() - 1] {
        match node.get_mut(part) {
            Some(next) => node = next,
            None => return false,
        }
    }
    let last = &parts[parts.len() - 1];
    if let Some(obj) = node.as_object_mut() {
        obj.remove(last).is_some()
    } else if let Some(arr) = node.as_array_mut() {
        last.parse::<usize>()
            .ok()
            .filter(|i| *i < arr.len())
            .map(|i| {
                arr.remove(i);
            })
            .is_some()
    } else {
        false
    }
}

// ---------------------------------------------------------------------------
// Manifest helpers (version-scoped events)
// ---------------------------------------------------------------------------

/// Host events `install` registers hooks for: every mapped event except
/// normalize-only ones (`"install": false`).
fn version_events(manifest: &AdapterManifest, version: &str) -> Vec<String> {
    manifest
        .versions
        .get(version)
        .map(|v| {
            v.events
                .iter()
                .filter(|(_, spec)| spec.install)
                .map(|(k, _)| k.clone())
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    #[test]
    fn user_only_scope_drops_cwd_relative_project_paths() {
        let paths = vec![
            "~/.copilot/settings.json".to_string(),
            ".github/hooks/hooks.json".to_string(),
            "/etc/agent/hooks.json".to_string(),
        ];
        assert_eq!(super::scope_paths(&paths, false), paths);
        let scoped = super::scope_paths(&paths, true);
        assert_eq!(scoped.len(), 2);
        assert!(!scoped.iter().any(|p| p.starts_with(".github")));
    }

    use super::*;

    #[test]
    fn hook_command_unquoted_without_spaces() {
        let cmd = hook_command(
            Path::new("/usr/local/bin/agent-hooks"),
            "claude-code",
            "Stop",
            &[],
            None,
            None,
            None,
        );
        assert_eq!(
            cmd,
            "/usr/local/bin/agent-hooks hook claude-code --event Stop"
        );
    }

    #[test]
    fn hook_command_quotes_paths_with_spaces() {
        let cmd = hook_command(
            Path::new(r"C:\Program Files\agent-hooks\agent-hooks.exe"),
            "claude-code",
            "Stop",
            &[],
            None,
            None,
            None,
        );
        assert_eq!(
            cmd,
            r#""C:/Program Files/agent-hooks/agent-hooks.exe" hook claude-code --event Stop"#
        );
    }

    /// Git Bash (Claude Code's hook shell) drops backslashes outside quotes;
    /// the written command must survive an unquoted POSIX word split.
    #[test]
    fn hook_command_windows_paths_survive_posix_shell() {
        let cmd = hook_command(
            Path::new(r"C:\Users\snoolord\.agent-hooks\bin\agent-hooks.exe"),
            "claude-code",
            "SessionEnd",
            &[PathBuf::from(r"\\.\pipe\agent-hooks")],
            None,
            None,
            None,
        );
        assert_eq!(
            cmd,
            "C:/Users/snoolord/.agent-hooks/bin/agent-hooks.exe hook claude-code --event SessionEnd"
        );
        assert!(!cmd.contains('\\'));
    }

    #[test]
    fn hook_command_keeps_non_default_pipe_socket() {
        let cmd = hook_command(
            Path::new("agent-hooks"),
            "claude-code",
            "Stop",
            &[PathBuf::from(r"\\.\pipe\agent-hooks-dev-x")],
            None,
            None,
            None,
        );
        assert!(
            cmd.ends_with(r"--socket \\.\pipe\agent-hooks-dev-x"),
            "{cmd}"
        );
    }

    #[test]
    fn hook_command_with_adapter_version() {
        let cmd = hook_command(
            Path::new("/usr/local/bin/agent-hooks"),
            "cursor",
            "Stop",
            &[],
            None,
            None,
            Some("v1"),
        );
        assert_eq!(
            cmd,
            "/usr/local/bin/agent-hooks hook cursor --event Stop --adapter-version v1"
        );
        // With socket and version
        let cmd2 = hook_command(
            Path::new("/usr/local/bin/agent-hooks"),
            "claude-code",
            "PreToolUse",
            &[PathBuf::from("/tmp/agent-hooks.sock")],
            None,
            None,
            Some("v2"),
        );
        assert_eq!(
            cmd2,
            "/usr/local/bin/agent-hooks hook claude-code --event PreToolUse --socket /tmp/agent-hooks.sock --adapter-version v2"
        );
    }

    #[test]
    fn hook_command_stamps_origin_after_context_cmd() {
        let cmd = hook_command(
            Path::new("/b/agent-hooks"),
            "claude-code",
            "Stop",
            &[PathBuf::from("/tmp/agent-hooks.sock")],
            None,
            Some("maintainer@example.invalid"),
            None,
        );
        assert_eq!(
            cmd,
            "/b/agent-hooks hook claude-code --event Stop --socket /tmp/agent-hooks.sock --origin maintainer@example.invalid"
        );
        // Unset or blank origin adds nothing (idempotent with older installs).
        let bare = hook_command(
            Path::new("/b/agent-hooks"),
            "x",
            "Stop",
            &[],
            None,
            Some("  "),
            None,
        );
        assert_eq!(bare, "/b/agent-hooks hook x --event Stop");
        // Anything outside the safe set is quoted as one word.
        assert_eq!(shell_word("a b\"c"), "\"a b\\\"c\"");
        // Plugin assets get the label as a JSON string literal.
        let staged = substitute_install_placeholders(
            "const INSTALL_ORIGIN = \"__AGENT_HOOKS_ORIGIN__\";",
            StageVars {
                origin: Some("dev@127.0.0.1"),
                ..Default::default()
            },
        );
        assert_eq!(staged, "const INSTALL_ORIGIN = \"dev@127.0.0.1\";");
    }

    #[test]
    fn hook_command_embeds_every_socket_in_order() {
        let cmd = hook_command(
            Path::new("/b/agent-hooks"),
            "claude-code",
            "Stop",
            &[
                PathBuf::from("/tmp/agent-hooks.sock"),
                PathBuf::from("/tmp/agent-hooks-mac.sock"),
            ],
            None,
            Some("linux-box"),
            None,
        );
        assert_eq!(
            cmd,
            "/b/agent-hooks hook claude-code --event Stop --socket /tmp/agent-hooks.sock --socket /tmp/agent-hooks-mac.sock --origin linux-box"
        );
    }

    #[test]
    fn hook_command_stamps_context_cmd_like_socket() {
        let cmd = hook_command(
            Path::new("/usr/local/bin/agent-hooks"),
            "claude-code",
            "Stop",
            &[PathBuf::from("/tmp/agent-hooks.sock")],
            Some(Path::new("/Applications/B2V.app/Contents/MacOS/b2v")),
            None,
            Some("v1"),
        );
        assert_eq!(
            cmd,
            "/usr/local/bin/agent-hooks hook claude-code --event Stop \
             --socket /tmp/agent-hooks.sock \
             --context-cmd /Applications/B2V.app/Contents/MacOS/b2v --adapter-version v1"
        );
        // Without socket the flag still lands before the version pin.
        let cmd = hook_command(
            Path::new("/bin/agent-hooks"),
            "codex",
            "Stop",
            &[],
            Some(Path::new("/opt/b2v")),
            None,
            None,
        );
        assert_eq!(
            cmd,
            "/bin/agent-hooks hook codex --event Stop --context-cmd /opt/b2v"
        );
    }

    #[test]
    fn hook_command_quotes_context_cmd_with_whitespace() {
        let cmd = hook_command(
            Path::new("/Users/me/My Tools/agent-hooks"),
            "claude-code",
            "Stop",
            &[PathBuf::from("/tmp/my sock.sock")],
            Some(Path::new(
                "/Applications/Back 2 Vibing.app/Contents/MacOS/b2v",
            )),
            None,
            None,
        );
        assert_eq!(
            cmd,
            r#""/Users/me/My Tools/agent-hooks" hook claude-code --event Stop --socket "/tmp/my sock.sock" --context-cmd "/Applications/Back 2 Vibing.app/Contents/MacOS/b2v""#
        );
        // The shim's own argv parser sees one token per path.
        let tokens: Vec<String> = cmd
            .split('"')
            .enumerate()
            .flat_map(|(i, part)| {
                if i % 2 == 1 {
                    vec![part.to_string()]
                } else {
                    part.split_whitespace().map(String::from).collect()
                }
            })
            .collect();
        let at = tokens.iter().position(|t| t == "--context-cmd").unwrap();
        assert_eq!(
            tokens[at + 1],
            "/Applications/Back 2 Vibing.app/Contents/MacOS/b2v"
        );
    }

    #[test]
    fn install_args_accept_bin_alias_and_context_cmd() {
        use clap::Parser;
        let cli = crate::cli::Cli::try_parse_from([
            "agent-hooks",
            "install",
            "--harness",
            "pi",
            "--bin",
            "/opt/agent-hooks",
            "--context-cmd",
            "/opt/b2v",
        ])
        .expect("parses");
        let crate::cli::Commands::Install(args) = cli.command else {
            panic!("install subcommand");
        };
        assert_eq!(
            args.binary_path.as_deref(),
            Some(Path::new("/opt/agent-hooks"))
        );
        assert_eq!(args.context_cmd.as_deref(), Some(Path::new("/opt/b2v")));
    }

    const PLACEHOLDER_ASSET: &str = r#"const INSTALL_BIN = "__AGENT_HOOKS_BIN__";
const INSTALL_SOCKET = "__AGENT_HOOKS_SOCKET__";
const INSTALL_CONTEXT_CMD = "__AGENT_HOOKS_CONTEXT_CMD__";
const SINGLE = '__AGENT_HOOKS_BIN__';
// bare mention __AGENT_HOOKS_BIN__ stays
"#;

    #[test]
    fn substitution_writes_json_string_literals() {
        let out = substitute_install_placeholders(
            PLACEHOLDER_ASSET,
            StageVars {
                bin: Some(Path::new("/opt/agent-hooks")),
                sockets: &[PathBuf::from("/tmp/a.sock")],
                replace_sockets: false,
                context_cmd: Some(Path::new("/opt/b2v")),
                origin: None,
            },
        );
        assert!(
            out.contains(r#"const INSTALL_BIN = "/opt/agent-hooks";"#),
            "{out}"
        );
        assert!(out.contains(r#"const INSTALL_SOCKET = "/tmp/a.sock";"#));
        assert!(out.contains(r#"const INSTALL_CONTEXT_CMD = "/opt/b2v";"#));
        assert!(out.contains(r#"const SINGLE = "/opt/agent-hooks";"#));
        // Only quoted tokens are settings; prose mentions are left alone.
        assert!(out.contains("bare mention __AGENT_HOOKS_BIN__ stays"));
    }

    #[test]
    fn substitution_stages_every_socket_as_json_array() {
        let socks = [PathBuf::from("/tmp/a.sock"), PathBuf::from("/tmp/b.sock")];
        let out = substitute_install_placeholders(
            PLACEHOLDER_ASSET,
            StageVars {
                sockets: &socks,
                replace_sockets: false,
                ..Default::default()
            },
        );
        let line = out
            .lines()
            .find(|l| l.starts_with("const INSTALL_SOCKET"))
            .unwrap();
        let lit = line
            .trim_start_matches("const INSTALL_SOCKET = ")
            .trim_end_matches(';');
        let inner: String = serde_json::from_str(lit).unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<String>>(&inner).unwrap(),
            ["/tmp/a.sock", "/tmp/b.sock"]
        );
    }

    #[test]
    fn substitution_escapes_quotes_and_backslashes() {
        let out = substitute_install_placeholders(
            PLACEHOLDER_ASSET,
            StageVars {
                bin: Some(Path::new(r"C:\Program Files\agent-hooks.exe")),
                sockets: &[PathBuf::from(r#"/tmp/we"ird.sock"#)],
                replace_sockets: false,
                context_cmd: None,
                origin: None,
            },
        );
        assert!(
            out.contains(r#"const INSTALL_BIN = "C:\\Program Files\\agent-hooks.exe";"#),
            "{out}"
        );
        assert!(
            out.contains(r#"const INSTALL_SOCKET = "/tmp/we\"ird.sock";"#),
            "{out}"
        );
        // Each substituted literal round-trips to the original value.
        let line = out.lines().next().unwrap();
        let lit = line
            .trim_start_matches("const INSTALL_BIN = ")
            .trim_end_matches(';');
        assert_eq!(
            serde_json::from_str::<String>(lit).unwrap(),
            r"C:\Program Files\agent-hooks.exe"
        );
    }

    #[test]
    fn substitution_unset_values_become_empty_strings() {
        let out = substitute_install_placeholders(PLACEHOLDER_ASSET, StageVars::default());
        assert!(out.contains(r#"const INSTALL_BIN = "";"#));
        assert!(out.contains(r#"const INSTALL_SOCKET = "";"#));
        assert!(out.contains(r#"const INSTALL_CONTEXT_CMD = "";"#));
        assert!(!out.contains("\"__AGENT_HOOKS_"));
    }

    fn stage_template(dir: &Path, path: &str, vars: StageVars) -> (PathBuf, usize) {
        let assets = vec![agent_hooks_adapters::manifest::AssetSpec {
            path: path.to_string(),
            embedded: None,
            template: Some(serde_json::Value::String(PLACEHOLDER_ASSET.to_string())),
        }];
        op_stage_assets(
            "test",
            &dir.to_string_lossy(),
            &assets,
            Some("//! managed by agent-hooks"),
            vars,
        )
        .expect("stage")
    }

    #[test]
    fn staging_substitutes_code_assets_idempotently_and_stays_managed() {
        let tmp = tempfile::tempdir().unwrap();
        let first = StageVars {
            bin: Some(Path::new("/opt/one/agent-hooks")),
            sockets: &[],
            replace_sockets: false,
            context_cmd: Some(Path::new("/opt/one/b2v")),
            origin: None,
        };
        let (dir, n) = stage_template(tmp.path(), "agent-hooks.ts", first);
        assert_eq!(n, 1);
        let file = dir.join("agent-hooks.ts");
        let staged = std::fs::read_to_string(&file).unwrap();
        assert!(staged.starts_with("//! managed by agent-hooks\n"));
        assert!(staged.contains(r#"const INSTALL_CONTEXT_CMD = "/opt/one/b2v";"#));
        assert!(staged.contains(r#"const INSTALL_SOCKET = "";"#));
        // uninstall/status still recognize the substituted file as ours.
        assert!(crate::commands::uninstall::is_managed_file(
            &file,
            Some("//! managed by agent-hooks")
        ));

        // Same settings: nothing rewritten.
        let (_, n) = stage_template(tmp.path(), "agent-hooks.ts", first);
        assert_eq!(n, 0, "re-staging identical settings is a no-op");

        // New settings: rendered fresh from the template, no stale values.
        let second = StageVars {
            bin: None,
            sockets: &[PathBuf::from("/tmp/two.sock")],
            replace_sockets: true,
            context_cmd: Some(Path::new("/opt/two/b2v")),
            origin: None,
        };
        let (_, n) = stage_template(tmp.path(), "agent-hooks.ts", second);
        assert_eq!(n, 1);
        let restaged = std::fs::read_to_string(&file).unwrap();
        assert!(restaged.contains(r#"const INSTALL_BIN = "";"#));
        assert!(restaged.contains(r#"const INSTALL_SOCKET = "/tmp/two.sock";"#));
        assert!(restaged.contains(r#"const INSTALL_CONTEXT_CMD = "/opt/two/b2v";"#));
        assert!(!restaged.contains("/opt/one"));
        assert_eq!(restaged.matches("managed by agent-hooks").count(), 1);
    }

    #[test]
    fn staging_leaves_non_code_assets_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let vars = StageVars {
            bin: Some(Path::new("/opt/agent-hooks")),
            ..Default::default()
        };
        for name in ["README.md", "notes.txt"] {
            let (dir, _) = stage_template(tmp.path(), name, vars);
            let staged = std::fs::read_to_string(dir.join(name)).unwrap();
            assert!(staged.contains("\"__AGENT_HOOKS_BIN__\""), "{name}");
        }
        for name in ["a.js", "a.py", "a.mjs"] {
            let (dir, _) = stage_template(tmp.path(), name, vars);
            let staged = std::fs::read_to_string(dir.join(name)).unwrap();
            assert!(!staged.contains("\"__AGENT_HOOKS_"), "{name}");
        }
    }

    /// Every embedded plugin asset stages with no placeholder left behind.
    #[test]
    fn embedded_plugin_assets_leave_no_placeholders() {
        let vars = StageVars {
            bin: Some(Path::new("/opt/agent-hooks")),
            sockets: &[PathBuf::from("/tmp/a.sock")],
            replace_sockets: false,
            context_cmd: Some(Path::new("/opt/b2v")),
            origin: None,
        };
        for m in AdapterManifest::load_embedded() {
            for vs in m.versions.values() {
                for op in &vs.install {
                    let InstallOp::StageAssets { assets, .. } = op else {
                        continue;
                    };
                    for asset in assets {
                        let Some(key) = asset.embedded.as_deref() else {
                            continue;
                        };
                        let Some(src) = agent_hooks_adapters::embedded_asset(&m.id, key) else {
                            continue;
                        };
                        if !is_code_asset(&asset.path) {
                            continue;
                        }
                        let out = substitute_install_placeholders(src, vars);
                        // Full quoted tokens only: assets may keep a bare
                        // `"__AGENT_HOOKS_"` prefix check as an unstaged guard.
                        let leftover = [
                            "__AGENT_HOOKS_BIN__",
                            "__AGENT_HOOKS_SOCKET__",
                            "__AGENT_HOOKS_CONTEXT_CMD__",
                        ]
                        .iter()
                        .any(|t| {
                            out.contains(&format!("\"{t}\"")) || out.contains(&format!("'{t}'"))
                        });
                        assert!(
                            !leftover,
                            "{}/{key} keeps an unsubstituted placeholder",
                            m.id
                        );
                    }
                }
            }
        }
    }

    fn builtin(id: &str) -> (AdapterManifest, String) {
        let m = AdapterManifest::load_embedded()
            .into_iter()
            .find(|m| m.id == id)
            .unwrap_or_else(|| panic!("{id} builtin manifest"));
        let v = m.default_version().to_string();
        (m, v)
    }

    fn test_ctx<'a>(context_cmd: Option<&'a Path>) -> Ctx<'a> {
        Ctx {
            binary: Path::new("/usr/local/bin/agent-hooks"),
            sockets: &[],
            replace_sockets: false,
            context_cmd,
            origin: None,
            adapter_version: None,
            stage_dir: None,
        }
    }

    fn install_toml(manifest: &AdapterManifest, version: &str, target: &Path, ctx: &Ctx) -> usize {
        let Some(InstallOp::TomlHooks {
            create,
            root,
            entry_shape,
            entry,
            ..
        }) = manifest.versions[version].install.first().cloned()
        else {
            panic!("{} installs via toml_hooks", manifest.id);
        };
        let paths = vec![target.to_string_lossy().into_owned()];
        op_toml_hooks(
            manifest,
            version,
            &paths,
            create,
            &root,
            entry_shape,
            &entry,
            ctx,
            true,
        )
        .expect("install")
        .0
    }

    /// jcode reads `hooks.<event> = "<shell command>"` — one string per
    /// event, never `[[hooks.<event>]]` tables. Legacy oracle: B2V
    /// src-tauri/src/agent_config/agents/jcode.rs `write_jcode_hooks`.
    #[test]
    fn jcode_installs_one_command_string_per_event() {
        let (manifest, version) = builtin("jcode");
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("config.toml");
        // User config with an existing [hooks] table and a foreign command.
        std::fs::write(
            &target,
            "# my jcode config\nmodel = \"x\"\n\n[hooks]\nsession_end = \"notify-send bye\"\n",
        )
        .unwrap();

        let added = install_toml(&manifest, &version, &target, &test_ctx(None));
        let raw = std::fs::read_to_string(&target).unwrap();
        let doc: toml_edit::Document = raw.parse().expect("valid TOML");
        let hooks = doc["hooks"].as_table().expect("[hooks] table");
        for ev in ["session_start", "turn_start", "post_tool", "turn_end"] {
            assert_eq!(
                hooks[ev].as_str(),
                Some(format!("/usr/local/bin/agent-hooks hook jcode --event {ev}").as_str()),
                "{ev} must be a bare command string:\n{raw}"
            );
        }
        // One command per event: the user's own session_end is untouched.
        assert_eq!(hooks["session_end"].as_str(), Some("notify-send bye"));
        assert!(!raw.contains("[[hooks."), "no array-of-tables:\n{raw}");
        assert!(raw.contains("# my jcode config") && raw.contains("model = \"x\""));
        assert_eq!(added, version_events(&manifest, &version).len() - 1);

        // Reinstall is a no-op; changing --context-cmd rewrites ours in place.
        assert_eq!(
            install_toml(&manifest, &version, &target, &test_ctx(None)),
            0
        );
        let ctx_cmd = Path::new("/Applications/Back 2 Vibing.app/b2v");
        assert_eq!(
            install_toml(&manifest, &version, &target, &test_ctx(Some(ctx_cmd))),
            added
        );
        let doc: toml_edit::Document = std::fs::read_to_string(&target).unwrap().parse().unwrap();
        assert_eq!(
            doc["hooks"]["turn_end"].as_str(),
            Some(
                r#"/usr/local/bin/agent-hooks hook jcode --event turn_end --context-cmd "/Applications/Back 2 Vibing.app/b2v""#
            )
        );

        // Uninstall drops only our lines and leaves valid TOML behind.
        let removed =
            crate::commands::uninstall::remove_toml_hooks(&target, &manifest.id, &manifest.aliases)
                .unwrap();
        assert_eq!(removed, added);
        let raw = std::fs::read_to_string(&target).unwrap();
        let doc: toml_edit::Document = raw.parse().expect("valid TOML after uninstall");
        assert_eq!(
            doc["hooks"]["session_end"].as_str(),
            Some("notify-send bye")
        );
        assert!(!raw.contains("agent-hooks hook"), "{raw}");
    }

    #[test]
    fn jcode_install_creates_config_from_scratch() {
        let (manifest, version) = builtin("jcode");
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("nested/config.toml");
        let added = install_toml(&manifest, &version, &target, &test_ctx(None));
        assert_eq!(added, version_events(&manifest, &version).len());
        let doc: toml_edit::Document = std::fs::read_to_string(&target).unwrap().parse().unwrap();
        assert!(doc["hooks"]["session_start"].is_str());
    }

    fn install_list_toml(
        manifest: &AdapterManifest,
        version: &str,
        target: &Path,
        ctx: &Ctx,
    ) -> usize {
        let Some(InstallOp::TomlListHooks {
            create,
            list_key,
            entry,
            entry_overrides,
            ..
        }) = manifest.versions[version].install.first().cloned()
        else {
            panic!("{} installs via toml_list_hooks", manifest.id);
        };
        let paths = vec![target.to_string_lossy().into_owned()];
        op_toml_list_hooks(
            manifest,
            version,
            &paths,
            create,
            &list_key,
            &entry,
            &entry_overrides,
            ctx,
            true,
        )
        .expect("install")
        .0
    }

    /// Flat `[[hooks]]` rows append under a marker, reinstalls are no-ops,
    /// and uninstall drops only our rows — foreign rows, tables, and
    /// comments survive with valid TOML.
    #[test]
    fn toml_list_hooks_round_trip_preserves_foreign_content() {
        let (manifest, version) = builtin("kimi-code");
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("config.toml");
        std::fs::write(
            &target,
            "# my kimi config\nmodel = \"k2\"\n\n[[hooks]]\nevent = \"Notification\"\ncommand = \"notify-send done\"\n",
        )
        .unwrap();

        let added = install_list_toml(&manifest, &version, &target, &test_ctx(None));
        assert_eq!(added, version_events(&manifest, &version).len());
        let raw = std::fs::read_to_string(&target).unwrap();
        let doc: toml_edit::Document = raw.parse().expect("valid TOML");
        let rows = doc["hooks"].as_array_of_tables().expect("[[hooks]] rows");
        // Foreign row + one row per installed event.
        assert_eq!(rows.len(), added + 1);
        assert!(raw.contains("# my kimi config") && raw.contains("model = \"k2\""));
        assert!(raw.contains("notify-send done"));
        for row in rows.iter().skip(1) {
            assert_eq!(
                row["command"].as_str(),
                Some(
                    format!(
                        "/usr/local/bin/agent-hooks hook kimi-code --event {}",
                        row["event"].as_str().unwrap()
                    )
                    .as_str()
                ),
                "row must carry the canonical command"
            );
        }

        // Reinstall is a no-op.
        assert_eq!(
            install_list_toml(&manifest, &version, &target, &test_ctx(None)),
            0
        );

        // Uninstall drops only our rows and leaves valid TOML behind.
        let removed = crate::commands::uninstall::remove_toml_list_hooks(
            &target.to_path_buf(),
            "hooks",
            &manifest.id,
            &manifest.aliases,
        )
        .unwrap();
        assert_eq!(removed, added);
        let raw = std::fs::read_to_string(&target).unwrap();
        let doc: toml_edit::Document = raw.parse().expect("valid TOML after uninstall");
        let rows = doc["hooks"].as_array_of_tables().expect("[[hooks]] rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows.iter().next().unwrap()["command"].as_str(),
            Some("notify-send done")
        );
        assert!(!raw.contains("agent-hooks hook"), "{raw}");
    }

    /// Reinstall under a spaced (quoted) binary path is a no-op, and a changed
    /// binary replaces our stale rows instead of appending beside them.
    #[test]
    fn toml_list_hooks_reinstall_replaces_stale_binary_rows() {
        let (manifest, version) = builtin("mistral-vibe");
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("hooks.toml");
        std::fs::write(
            &target,
            "[[hooks]]\nname = \"mine\"\ntype = \"pre_tool\"\ncommand = \"echo hi\"\n",
        )
        .unwrap();
        let spaced = Ctx {
            binary: Path::new("/Users/me/Library/Application Support/b2v/resources/agent-hooks"),
            ..test_ctx(None)
        };
        let added = install_list_toml(&manifest, &version, &target, &spaced);
        assert!(added > 0);
        assert_eq!(install_list_toml(&manifest, &version, &target, &spaced), 0);

        let current = test_ctx(None);
        assert_eq!(
            install_list_toml(&manifest, &version, &target, &current),
            added
        );
        let raw = std::fs::read_to_string(&target).unwrap();
        assert!(!raw.contains("Application Support"), "{raw}");
        assert!(raw.contains("echo hi"), "foreign row survives:\n{raw}");
        let doc: toml_edit::Document = raw.parse().expect("valid TOML");
        assert_eq!(doc["hooks"].as_array_of_tables().unwrap().len(), added + 1);
        assert_eq!(install_list_toml(&manifest, &version, &target, &current), 0);
    }

    /// Hand-edited stale rows with comments/blank lines inside the row are
    /// still replaced, not left beside the new block.
    #[test]
    fn toml_list_hooks_reinstall_removes_rows_with_inner_comments() {
        let (manifest, version) = builtin("mistral-vibe");
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("hooks.toml");
        std::fs::write(
            &target,
            "[[hooks]]\n# note\nname = \"agent-hooks-Stop\"\n\ntype = \"post_agent\"\n# why\ncommand = \"/gone/agent-hooks hook mistral-vibe --event Stop\"\n\n[[hooks]]\nname = \"mine\"\ntype = \"pre_tool\"\ncommand = \"echo hi\"\n",
        )
        .unwrap();
        let added = install_list_toml(&manifest, &version, &target, &test_ctx(None));
        let raw = std::fs::read_to_string(&target).unwrap();
        assert!(!raw.contains("/gone/"), "{raw}");
        assert!(raw.contains("echo hi"), "{raw}");
        let doc: toml_edit::Document = raw.parse().expect("valid TOML");
        assert_eq!(doc["hooks"].as_array_of_tables().unwrap().len(), added + 1);
    }

    /// Mistral rows carry unique names and per-event hook types.
    #[test]
    fn toml_list_hooks_mistral_rows_carry_types() {
        let (manifest, version) = builtin("mistral-vibe");
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("hooks.toml");
        let added = install_list_toml(&manifest, &version, &target, &test_ctx(None));
        assert_eq!(added, 3, "pre_tool + post_tool + post_agent rows");
        let raw = std::fs::read_to_string(&target).unwrap();
        let doc: toml_edit::Document = raw.parse().expect("valid TOML");
        let rows = doc["hooks"].as_array_of_tables().expect("[[hooks]] rows");
        let types: Vec<&str> = rows.iter().map(|r| r["type"].as_str().unwrap()).collect();
        assert!(types.contains(&"pre_tool"));
        assert!(types.contains(&"post_tool"));
        assert!(types.contains(&"post_agent"));
        for row in rows.iter() {
            assert!(
                row["name"]
                    .as_str()
                    .is_some_and(|n| n.starts_with("agent-hooks-")),
                "named rows dedupe across project/user files"
            );
        }
    }

    /// `~/.kiro/agents/agent-hooks.json` must be a loadable Kiro agent:
    /// name + description + `tools: ["*"]` + flat `{command}` hooks. Legacy
    /// oracle: B2V src-tauri/src/agent_config/agents/kiro.rs (new-file branch
    /// of the writer: name/description/DEFAULT_TOOLS).
    #[test]
    fn kiro_agent_config_is_a_valid_agent() {
        let (manifest, version) = builtin("kiro");
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("agent-hooks.json");
        let Some(InstallOp::JsonHooks {
            create,
            root,
            entry_shape,
            name,
            fixed_fields,
            entry,
            dedupe,
            entry_overrides,
            ..
        }) = manifest.versions[&version].install.first().cloned()
        else {
            panic!("kiro installs via json_hooks");
        };
        let paths = vec![target.to_string_lossy().into_owned()];
        let run = |target_ctx: &Ctx| {
            op_json_hooks(
                &manifest,
                &version,
                &paths,
                create,
                &root,
                entry_shape,
                name.as_deref(),
                fixed_fields.as_ref(),
                &entry,
                dedupe.as_deref(),
                &entry_overrides,
                target_ctx,
                true,
            )
            .expect("install")
        };
        run(&test_ctx(None));
        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!(doc["name"], "agent-hooks");
        assert_eq!(doc["tools"], serde_json::json!(["*"]));
        assert!(doc["description"].is_string());
        // Legacy kiro.rs installs agentSpawn/preToolUse/postToolUse/stop;
        // userPromptSubmit is parse-only (`"install": false`).
        assert!(doc["hooks"].get("userPromptSubmit").is_none());
        for ev in ["agentSpawn", "preToolUse", "postToolUse", "stop"] {
            let arr = doc["hooks"][ev]
                .as_array()
                .unwrap_or_else(|| panic!("{ev}"));
            assert_eq!(arr.len(), 1, "{ev}");
            assert_eq!(
                arr[0]["command"],
                format!("/usr/local/bin/agent-hooks hook kiro --event {ev}")
            );
            assert!(arr[0].get("hooks").is_none(), "{ev} is flat");
            // Legacy writes command-only entries; no `timeout` key.
            assert_eq!(
                arr[0].as_object().unwrap().keys().collect::<Vec<_>>(),
                vec!["command"],
                "{ev}"
            );
        }

        // A user-customized agent keeps its own name/tools on reinstall.
        let mut custom = doc.clone();
        custom["name"] = "mine".into();
        custom["tools"] = serde_json::json!(["read", "write"]);
        std::fs::write(&target, custom.to_string()).unwrap();
        run(&test_ctx(None));
        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!(doc["name"], "mine");
        assert_eq!(doc["tools"], serde_json::json!(["read", "write"]));
        assert_eq!(
            doc["hooks"]["stop"].as_array().unwrap().len(),
            1,
            "no dupes"
        );
    }

    /// jcode gets exactly the 5 legacy keys (B2V agent_config/agents/jcode.rs
    /// JCODE_EVENTS); camelCase aliases are normalize-only.
    #[test]
    fn jcode_installs_only_legacy_events_and_drops_stale_aliases() {
        let (manifest, version) = builtin("jcode");
        let mut events = version_events(&manifest, &version);
        events.sort();
        assert_eq!(
            events,
            [
                "post_tool",
                "session_end",
                "session_start",
                "turn_end",
                "turn_start"
            ]
        );
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("config.toml");
        // Older install wrote an alias key; a user owns another alias key.
        std::fs::write(
            &target,
            "[hooks]\nstop = \"/usr/local/bin/agent-hooks hook jcode --event stop\"\npreToolUse = \"my-own-check\"\n",
        )
        .unwrap();
        install_toml(&manifest, &version, &target, &test_ctx(None));
        let doc: toml_edit::Document = std::fs::read_to_string(&target).unwrap().parse().unwrap();
        let hooks = doc["hooks"].as_table().unwrap();
        let mut keys: Vec<&str> = hooks.iter().map(|(k, _)| k).collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "post_tool",
                "preToolUse",
                "session_end",
                "session_start",
                "turn_end",
                "turn_start"
            ]
        );
        assert_eq!(hooks["preToolUse"].as_str(), Some("my-own-check"));
    }

    #[test]
    fn install_false_is_normalize_only() {
        let (manifest, version) = builtin("jcode");
        let spec = &manifest.versions[&version].events["stop"];
        assert!(!spec.install);
        // Still parsed: the alias keeps normalizing to a lifecycle.
        let adapter = agent_hooks_adapters::AdapterRegistry::get_versioned("jcode", None).unwrap();
        let input = agent_hooks_protocol::RawHookInput {
            harness_hint: "jcode".into(),
            event_hint: Some("stop".into()),
            raw_payload: r#"{"session_id":"jc-1"}"#.into(),
            context: Default::default(),
            request_id: None,
            passthrough_env: Default::default(),
        };
        assert!(adapter.parse_event(&input).is_ok());
    }

    /// Kiro manifest with its paths redirected under `home`.
    fn kiro_in(home: &Path) -> (AdapterManifest, String) {
        let (mut manifest, version) = builtin("kiro");
        let fix = |p: &mut String| {
            *p = p.replace('~', &home.to_string_lossy());
        };
        for op in &mut manifest.versions.get_mut(&version).unwrap().install {
            match op {
                InstallOp::JsonHooks { paths, .. } => paths.iter_mut().for_each(fix),
                InstallOp::JsonEdit {
                    paths,
                    only_if_sole_json,
                    ..
                } => {
                    paths.iter_mut().for_each(fix);
                    only_if_sole_json.iter_mut().for_each(fix);
                }
                _ => {}
            }
        }
        (manifest, version)
    }

    fn kiro_install(home: &Path) {
        let (manifest, version) = kiro_in(home);
        install_for_manifest(
            &manifest,
            &version,
            Path::new("/usr/local/bin/agent-hooks"),
            None,
            true,
            false,
            StageVars::default(),
        )
        .expect("install");
    }

    fn kiro_uninstall(home: &Path) {
        let (manifest, version) = kiro_in(home);
        for op in &manifest.versions[&version].install {
            if let InstallOp::JsonEdit {
                paths,
                pointer,
                value: Some(value),
                restore_on_uninstall: true,
                ..
            } = op
            {
                revert_json_edit(paths, pointer, value).unwrap();
            }
        }
    }

    fn kiro_settings(home: &Path) -> serde_json::Value {
        let p = home.join(".kiro/settings/cli.json");
        serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
    }

    /// Legacy B2V kiro.rs `set_kiro_default_agent`: claim chat.defaultAgent
    /// (with a backup) when ours is the only custom agent. Uninstall undoes it.
    #[test]
    fn kiro_default_agent_round_trip_without_prior_value() {
        let home = tempfile::tempdir().unwrap();
        kiro_install(home.path());
        let settings = kiro_settings(home.path());
        assert_eq!(settings["chat.defaultAgent"], "agent-hooks");
        assert!(settings.get("chat").is_none(), "dotted key is literal");

        kiro_uninstall(home.path());
        let settings = kiro_settings(home.path());
        assert!(settings.get("chat.defaultAgent").is_none(), "{settings}");
        assert!(!home
            .path()
            .join(".kiro/settings/cli.json.agent-hooks-state.json")
            .exists());
    }

    #[test]
    fn kiro_default_agent_restores_previous_value() {
        let home = tempfile::tempdir().unwrap();
        let settings_path = home.path().join(".kiro/settings/cli.json");
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        std::fs::write(
            &settings_path,
            r#"{"chat.defaultAgent": "kiro_default", "chat.model": "m"}"#,
        )
        .unwrap();
        kiro_install(home.path());
        assert_eq!(
            kiro_settings(home.path())["chat.defaultAgent"],
            "agent-hooks"
        );
        let backup = home.path().join(".kiro/settings/cli.json.agent-hooks.bak");
        assert!(std::fs::read_to_string(backup)
            .unwrap()
            .contains("kiro_default"));
        // Reinstall must not record our own value as "previous".
        kiro_install(home.path());

        kiro_uninstall(home.path());
        let settings = kiro_settings(home.path());
        assert_eq!(settings["chat.defaultAgent"], "kiro_default");
        assert_eq!(settings["chat.model"], "m");
    }

    #[test]
    fn kiro_uninstall_keeps_a_default_the_user_changed_since() {
        let home = tempfile::tempdir().unwrap();
        kiro_install(home.path());
        let settings_path = home.path().join(".kiro/settings/cli.json");
        std::fs::write(&settings_path, r#"{"chat.defaultAgent": "their-agent"}"#).unwrap();
        kiro_uninstall(home.path());
        assert_eq!(
            kiro_settings(home.path())["chat.defaultAgent"],
            "their-agent"
        );
    }

    /// Legacy only claims the default when no other custom agent exists
    /// (it hooks those agents instead); a user's own agent keeps its seat.
    #[test]
    fn kiro_default_agent_untouched_when_user_has_own_agent() {
        let home = tempfile::tempdir().unwrap();
        let agents = home.path().join(".kiro/agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(agents.join("mine.json"), r#"{"name":"mine"}"#).unwrap();
        let settings_path = home.path().join(".kiro/settings/cli.json");
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        std::fs::write(&settings_path, r#"{"chat.defaultAgent": "mine"}"#).unwrap();
        kiro_install(home.path());
        assert_eq!(kiro_settings(home.path())["chat.defaultAgent"], "mine");
        assert!(
            agents.join("agent-hooks.json").exists(),
            "hooks still installed"
        );
        kiro_uninstall(home.path());
        assert_eq!(kiro_settings(home.path())["chat.defaultAgent"], "mine");
    }

    /// Command-only Kiro entries give the shim no timeout; the manifest's
    /// host default (Kiro: 30s) budgets it instead.
    #[test]
    fn kiro_budget_comes_from_host_default() {
        let adapter = agent_hooks_adapters::AdapterRegistry::get_versioned("kiro", None).unwrap();
        let input = agent_hooks_protocol::RawHookInput {
            harness_hint: "kiro".into(),
            event_hint: Some("preToolUse".into()),
            raw_payload: r#"{"session_id":"k-1","hook_event_name":"preToolUse","tool_name":"fs_read","tool_input":{}}"#.into(),
            context: Default::default(),
            request_id: None,
            passthrough_env: Default::default(),
        };
        let event = adapter.parse_event(&input).expect("parse kiro preToolUse");
        assert_eq!(
            adapter.entry_timeout_for(&event),
            Some(std::time::Duration::from_secs(30))
        );
    }

    #[test]
    fn toml_escape_keeps_windows_paths_valid() {
        let escaped = toml_escape(r"C:\tools\agent-hooks.exe hook codex --event Stop");
        assert_eq!(
            escaped,
            r"C:\\tools\\agent-hooks.exe hook codex --event Stop"
        );
        // Round-trips through a TOML parser to the original command.
        let doc: toml_edit::Document = format!("command = \"{}\"\n", escaped).parse().unwrap();
        assert_eq!(
            doc["command"].as_str().unwrap(),
            r"C:\tools\agent-hooks.exe hook codex --event Stop"
        );
    }

    /// Antigravity's named bundle: lifecycle events (SessionStart, PreInvocation,
    /// PostInvocation, Stop) must be flat command objects — its parser drops
    /// the whole file when they are matcher-wrapped — while tool events keep
    /// matcher groups.
    #[test]
    fn antigravity_named_bundle_installs_flat_lifecycle_entries() {
        let mut manifest = AdapterManifest::load_embedded()
            .into_iter()
            .find(|m| m.id == "antigravity")
            .expect("antigravity builtin manifest");
        let version = manifest.default_version().to_string();
        let temp = tempfile::tempdir().expect("tempdir");
        let target = temp.path().join("hooks.json");

        let Some(InstallOp::JsonHooks {
            create,
            root,
            entry_shape,
            name,
            fixed_fields,
            entry: entry_tpl,
            dedupe,
            entry_overrides,
            ..
        }) = manifest
            .versions
            .get_mut(&version)
            .expect("version")
            .install
            .first()
            .cloned()
        else {
            panic!("antigravity installs via json_hooks");
        };
        let paths = vec![target.to_string_lossy().into_owned()];
        let ctx = Ctx {
            binary: Path::new("/usr/local/bin/agent-hooks"),
            sockets: &[],
            replace_sockets: false,
            context_cmd: None,
            origin: None,
            adapter_version: None,
            stage_dir: None,
        };

        let (added, touched) = op_json_hooks(
            &manifest,
            &version,
            &paths,
            create,
            &root,
            entry_shape,
            name.as_deref(),
            fixed_fields.as_ref(),
            &entry_tpl,
            dedupe.as_deref(),
            &entry_overrides,
            &ctx,
            true,
        )
        .expect("install");
        assert_eq!(added, 6);
        assert!(touched);

        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&target).expect("read")).expect("json");
        let bundle = &doc["agent-hooks"];
        assert_eq!(bundle["enabled"], serde_json::json!(true));

        for ev in ["SessionStart", "PreInvocation", "PostInvocation", "Stop"] {
            let arr = bundle[ev]
                .as_array()
                .unwrap_or_else(|| panic!("{ev} array"));
            assert_eq!(arr.len(), 1, "{ev}");
            assert!(
                arr[0].get("hooks").is_none(),
                "{ev} must not be matcher-wrapped"
            );
            assert_eq!(arr[0]["type"], "command");
            assert!(
                arr[0]["command"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("hook antigravity --event {ev}")),
                "{ev} command"
            );
        }
        for ev in ["PreToolUse", "PostToolUse"] {
            let arr = bundle[ev]
                .as_array()
                .unwrap_or_else(|| panic!("{ev} array"));
            assert_eq!(arr.len(), 1, "{ev}");
            assert_eq!(arr[0]["matcher"], "*");
            assert!(
                arr[0]["hooks"][0]["command"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("hook antigravity --event {ev}")),
                "{ev} command"
            );
        }

        // Idempotent: second run finds every entry in shape and writes nothing.
        let (added2, _) = op_json_hooks(
            &manifest,
            &version,
            &paths,
            create,
            &root,
            entry_shape,
            name.as_deref(),
            fixed_fields.as_ref(),
            &entry_tpl,
            dedupe.as_deref(),
            &entry_overrides,
            &ctx,
            true,
        )
        .expect("reinstall");
        assert_eq!(added2, 0);
    }

    /// Command Code's `matcher` is a regex tested against the tool display
    /// name, and any matcher on a tool-less event (Stop, SessionStart)
    /// suppresses the hook. Its install must therefore write groups with no
    /// `matcher` key at all — for every event, including the tool ones.
    #[test]
    fn command_code_installs_groups_without_matcher() {
        let mut manifest = AdapterManifest::load_embedded()
            .into_iter()
            .find(|m| m.id == "command-code")
            .expect("command-code builtin manifest");
        let version = manifest.default_version().to_string();
        let temp = tempfile::tempdir().expect("tempdir");
        let target = temp.path().join("settings.json");

        let Some(InstallOp::JsonHooks {
            create,
            root,
            entry_shape,
            name,
            fixed_fields,
            entry: entry_tpl,
            dedupe,
            entry_overrides,
            ..
        }) = manifest
            .versions
            .get_mut(&version)
            .expect("version")
            .install
            .pop()
        else {
            panic!("command-code installs via json_hooks");
        };
        assert_eq!(entry_shape, EntryShape::Group);
        let paths = vec![target.to_string_lossy().into_owned()];
        let ctx = Ctx {
            binary: Path::new("/usr/local/bin/agent-hooks"),
            sockets: &[],
            replace_sockets: false,
            context_cmd: None,
            origin: None,
            adapter_version: None,
            stage_dir: None,
        };

        let install = || {
            op_json_hooks(
                &manifest,
                &version,
                &paths,
                create,
                &root,
                entry_shape,
                name.as_deref(),
                fixed_fields.as_ref(),
                &entry_tpl,
                dedupe.as_deref(),
                &entry_overrides,
                &ctx,
                true,
            )
            .expect("install")
        };
        let (added, touched) = install();
        assert_eq!(added, 4);
        assert!(touched);

        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&target).expect("read")).expect("json");
        for ev in ["SessionStart", "PreToolUse", "PostToolUse", "Stop"] {
            let arr = doc["hooks"][ev]
                .as_array()
                .unwrap_or_else(|| panic!("{ev} array"));
            assert_eq!(arr.len(), 1, "{ev}");
            assert!(
                arr[0].get("matcher").is_none(),
                "{ev} must not carry a matcher key"
            );
            assert!(
                arr[0]["hooks"][0]["command"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("hook command-code --event {ev}")),
                "{ev} command"
            );
        }
        // Gate events get the daemon hold budget; everything else stays at
        // the installer default.
        assert_eq!(doc["hooks"]["PreToolUse"][0]["hooks"][0]["timeout"], 600);
        assert_eq!(doc["hooks"]["Stop"][0]["hooks"][0]["timeout"], 30);

        // Idempotent: a second run finds every entry in shape and writes nothing.
        assert_eq!(install().0, 0);
    }

    /// Heals configs written by the pre-fix installer: same command wrapped
    /// in matcher groups for lifecycle events. Reinstall must rewrite those
    /// flat, keep tool-event groups, and never touch foreign entries.
    #[test]
    fn antigravity_install_rewrites_wrong_shape_lifecycle_entries() {
        let mut manifest = AdapterManifest::load_embedded()
            .into_iter()
            .find(|m| m.id == "antigravity")
            .expect("antigravity builtin manifest");
        let version = manifest.default_version().to_string();
        let temp = tempfile::tempdir().expect("tempdir");
        let target = temp.path().join("hooks.json");

        let ours = |ev: &str| {
            hook_command(
                Path::new("/usr/local/bin/agent-hooks"),
                "antigravity",
                ev,
                &[],
                None,
                None,
                None,
            )
        };
        let cmd_entry =
            |ev: &str| serde_json::json!({"type": "command", "command": ours(ev), "timeout": 30});
        let stale = serde_json::json!({
            "agent-hooks": {
                "SessionStart": [{"matcher": "*", "hooks": [cmd_entry("SessionStart")]}],
                "enabled": true,
                "PreInvocation": [{"matcher": "*", "hooks": [cmd_entry("PreInvocation")]}],
                "PostInvocation": [{"matcher": "*", "hooks": [cmd_entry("PostInvocation")]}],
                "Stop": [{"matcher": "*", "hooks": [cmd_entry("Stop")]}],
                "PreToolUse": [
                    {"matcher": "sql", "hooks": [{"type": "command", "command": "foreign-tool"}]},
                    {"matcher": "*", "hooks": [cmd_entry("PreToolUse")]}
                ]
            }
        });
        std::fs::write(&target, serde_json::to_string_pretty(&stale).unwrap()).unwrap();

        let Some(InstallOp::JsonHooks {
            create,
            root,
            entry_shape,
            name,
            fixed_fields,
            entry: entry_tpl,
            dedupe,
            entry_overrides,
            ..
        }) = manifest
            .versions
            .get_mut(&version)
            .expect("version")
            .install
            .first()
            .cloned()
        else {
            panic!("antigravity installs via json_hooks");
        };
        let paths = vec![target.to_string_lossy().into_owned()];
        let ctx = Ctx {
            binary: Path::new("/usr/local/bin/agent-hooks"),
            sockets: &[],
            replace_sockets: false,
            context_cmd: None,
            origin: None,
            adapter_version: None,
            stage_dir: None,
        };
        let run = |manifest: &AdapterManifest| {
            op_json_hooks(
                manifest,
                &version,
                &paths,
                create,
                &root,
                entry_shape,
                name.as_deref(),
                fixed_fields.as_ref(),
                &entry_tpl,
                dedupe.as_deref(),
                &entry_overrides,
                &ctx,
                true,
            )
        };

        // PreToolUse upgrades its timeout from 30 -> 600, and the four
        // lifecycle events plus PostToolUse get written.
        let (added, _) = run(&manifest).expect("heal");
        assert_eq!(added, 6);

        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&target).expect("read")).expect("json");
        let bundle = &doc["agent-hooks"];
        for ev in ["SessionStart", "PreInvocation", "PostInvocation", "Stop"] {
            let arr = bundle[ev]
                .as_array()
                .unwrap_or_else(|| panic!("{ev} array"));
            assert_eq!(arr.len(), 1, "{ev} healed to a single entry");
            assert!(arr[0].get("hooks").is_none(), "{ev} flat after heal");
            assert_eq!(arr[0]["command"], serde_json::json!(ours(ev)));
        }
        let ptu = bundle["PreToolUse"].as_array().expect("PreToolUse array");
        assert_eq!(ptu.len(), 2, "foreign matcher group preserved");
        assert_eq!(ptu[0]["matcher"], "sql");
        assert_eq!(ptu[0]["hooks"][0]["command"], "foreign-tool");
        assert_eq!(ptu[1]["matcher"], "*");
        assert_eq!(
            ptu[1]["hooks"][0]["command"],
            serde_json::json!(ours("PreToolUse"))
        );
        assert_eq!(ptu[1]["hooks"][0]["timeout"], serde_json::json!(600));
        assert_eq!(
            bundle["PostToolUse"]
                .as_array()
                .expect("PostToolUse array")
                .len(),
            1
        );

        // Stable: another run changes nothing.
        let before = std::fs::read_to_string(&target).unwrap();
        let (added2, _) = run(&manifest).expect("stable");
        assert_eq!(added2, 0);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), before);
    }

    /// Gemini CLI only fires the events legacy B2V gemini.rs installs; the
    /// other mapped names are parse-only (`"install": false`). A reinstall
    /// prunes our stale entries for them and keeps foreign ones.
    #[test]
    fn gemini_installs_only_legacy_events_and_prunes_stale_aliases() {
        let (manifest, version) = builtin("gemini-cli");
        let mut installed = version_events(&manifest, &version);
        installed.sort();
        assert_eq!(
            installed,
            [
                "AfterAgent",
                "AfterModel",
                "AfterTool",
                "BeforeAgent",
                "BeforeModel",
                "BeforeTool",
                "Notification",
                "SessionEnd",
                "SessionStart",
            ]
        );

        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("settings.json");
        let ours = |ev: &str| format!("/old/bin/agent-hooks hook gemini-cli --event {ev}");
        let group = |cmd: String| serde_json::json!({"matcher": "*", "hooks": [{"type": "command", "command": cmd}]});
        let seed = serde_json::json!({
            "theme": "dark",
            "hooks": {
                "PreInvocation": [group(ours("PreInvocation"))],
                "UserPromptSubmit": [group(ours("UserPromptSubmit"))],
                "PostToolUse": [group(ours("PostToolUse"))],
                "Stop": [group(ours("Stop"))],
                // A foreign hook under a parse-only key survives.
                "PreToolUse": [group(ours("PreToolUse")), group("my-audit.sh".to_string())],
            }
        });
        std::fs::write(&target, serde_json::to_string_pretty(&seed).unwrap()).unwrap();

        let Some(InstallOp::JsonHooks {
            create,
            root,
            entry_shape,
            name,
            fixed_fields,
            entry,
            dedupe,
            entry_overrides,
            ..
        }) = manifest.versions[&version].install.first().cloned()
        else {
            panic!("gemini installs via json_hooks");
        };
        let paths = vec![target.to_string_lossy().into_owned()];
        let run = || {
            op_json_hooks(
                &manifest,
                &version,
                &paths,
                create,
                &root,
                entry_shape,
                name.as_deref(),
                fixed_fields.as_ref(),
                &entry,
                dedupe.as_deref(),
                &entry_overrides,
                &test_ctx(None),
                true,
            )
            .expect("install")
        };
        let (added, _) = run();
        assert_eq!(added, installed.len());

        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
        let hooks = doc["hooks"].as_object().unwrap();
        for gone in ["PreInvocation", "UserPromptSubmit", "PostToolUse", "Stop"] {
            assert!(!hooks.contains_key(gone), "{gone} must be pruned: {doc}");
        }
        assert_eq!(
            doc["hooks"]["PreToolUse"],
            serde_json::json!([group("my-audit.sh".to_string())])
        );
        let mut keys: Vec<&str> = hooks.keys().map(String::as_str).collect();
        keys.sort();
        let mut expected: Vec<&str> = installed.iter().map(String::as_str).collect();
        expected.push("PreToolUse");
        expected.sort();
        assert_eq!(keys, expected);
        assert_eq!(doc["theme"], "dark");

        // Reinstall is a no-op.
        assert_eq!(run().0, 0);
    }

    /// Installed key sets match what legacy B2V installs per harness
    /// (agent_config/agents/<harness>.rs).
    #[test]
    fn command_harnesses_install_the_legacy_event_sets() {
        for (id, expected) in [
            (
                "codex",
                &[
                    "PermissionRequest",
                    "PostToolUse",
                    "PreToolUse",
                    "SessionStart",
                    "Stop",
                    "SubagentStart",
                    "SubagentStop",
                    "UserPromptSubmit",
                ][..],
            ),
            (
                "cursor",
                &[
                    "beforeMCPExecution",
                    "beforeShellExecution",
                    "beforeSubmitPrompt",
                    "postToolUse",
                    "preToolUse",
                    "sessionEnd",
                    "sessionStart",
                    "stop",
                ][..],
            ),
            (
                "copilot",
                &[
                    "agentStop",
                    "permissionRequest",
                    "preToolUse",
                    "sessionEnd",
                    "sessionStart",
                    "userPromptSubmitted",
                ][..],
            ),
            (
                "kiro",
                &["agentSpawn", "postToolUse", "preToolUse", "stop"][..],
            ),
        ] {
            let (manifest, version) = builtin(id);
            let mut got = version_events(&manifest, &version);
            got.sort();
            assert_eq!(got, expected, "{id}");
        }
    }
}
