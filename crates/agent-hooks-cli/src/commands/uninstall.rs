use crate::cli::UninstallArgs;
use crate::commands::install::write_atomic;
use crate::paths::expand_op_path;
use agent_hooks_adapters::manifest::{AdapterManifest, InstallOp};
use agent_hooks_adapters::traits::normalize_hint;
use agent_hooks_adapters::AdapterRegistry;
use std::path::{Path, PathBuf};

fn find_manifest(harness: &str) -> Option<AdapterManifest> {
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

pub fn run(args: UninstallArgs) -> anyhow::Result<()> {
    let target = args.harness.to_lowercase();

    let manifests: Vec<AdapterManifest> = if target == "all" {
        let mut all = AdapterManifest::load_tiered();
        all.sort_by(|a, b| a.id.cmp(&b.id));
        all
    } else if let Some(m) = find_manifest(&target) {
        vec![m]
    } else {
        anyhow::bail!(
            "unknown harness '{}'. Known: {}, or 'all'",
            args.harness,
            AdapterRegistry::ids().join(", ")
        );
    };

    let mut removed_any = false;

    for manifest in &manifests {
        // Uninstall has no --adapter-version flag: use the default version.
        let version = manifest.default_version.clone();
        let Some(vs) = manifest.versions.get(&version) else {
            eprintln!(
                "✗ {} — no '{}' version in manifest",
                manifest.display_name, version
            );
            continue;
        };
        let staged_dir = vs.install.iter().find_map(|op| match op {
            InstallOp::StageAssets { stage_dir, .. } => Some(expand_op_path(stage_dir)),
            _ => None,
        });
        // Ops undo in reverse install order.
        let mut removed_for_harness = 0usize;
        for op in vs.install.iter().rev() {
            match op {
                InstallOp::JsonHooks { paths, .. } => {
                    for raw in paths {
                        let path = expand_op_path(raw);
                        if !path.exists() {
                            continue;
                        }
                        match remove_json_hooks(&path, &manifest.id, &manifest.aliases) {
                            Ok(n) if n > 0 => {
                                println!(
                                    "✓ {} — removed {} hook(s) from {}",
                                    manifest.display_name,
                                    n,
                                    path.display()
                                );
                                removed_for_harness += n;
                            }
                            Err(e) => eprintln!(
                                "✗ {} — failed to clean {}: {}",
                                manifest.display_name,
                                path.display(),
                                e
                            ),
                            Ok(_) => {}
                        }
                    }
                }
                InstallOp::TomlHooks { paths, .. } => {
                    for raw in paths {
                        let path = expand_op_path(raw);
                        if !path.exists() {
                            continue;
                        }
                        match remove_toml_hooks(&path, &manifest.id, &manifest.aliases) {
                            Ok(n) if n > 0 => {
                                println!(
                                    "✓ {} — removed {} hook(s) from {}",
                                    manifest.display_name,
                                    n,
                                    path.display()
                                );
                                removed_for_harness += n;
                            }
                            Err(e) => eprintln!(
                                "✗ {} — failed to clean {}: {}",
                                manifest.display_name,
                                path.display(),
                                e
                            ),
                            Ok(_) => {}
                        }
                    }
                }
                InstallOp::TomlListHooks {
                    paths, list_key, ..
                } => {
                    for raw in paths {
                        let path = expand_op_path(raw);
                        if !path.exists() {
                            continue;
                        }
                        match remove_toml_list_hooks(
                            &path,
                            list_key,
                            &manifest.id,
                            &manifest.aliases,
                        ) {
                            Ok(n) if n > 0 => {
                                println!(
                                    "✓ {} — removed {} hook(s) from {}",
                                    manifest.display_name,
                                    n,
                                    path.display()
                                );
                                removed_for_harness += n;
                            }
                            Err(e) => eprintln!(
                                "✗ {} — failed to clean {}: {}",
                                manifest.display_name,
                                path.display(),
                                e
                            ),
                            Ok(_) => {}
                        }
                    }
                }
                InstallOp::StageAssets {
                    assets,
                    managed_marker,
                    ..
                } => {
                    let Some(dir) = staged_dir.as_ref() else {
                        continue;
                    };
                    let mut removed_here = 0usize;
                    for asset in assets {
                        let dest = dir.join(&asset.path);
                        if dest.is_file() && is_managed_file(&dest, managed_marker.as_deref()) {
                            match std::fs::remove_file(&dest) {
                                Ok(()) => {
                                    println!("  removed staged asset {}", dest.display());
                                    removed_for_harness += 1;
                                    removed_here += 1;
                                }
                                Err(e) => {
                                    eprintln!("  failed to remove {}: {}", dest.display(), e)
                                }
                            }
                        }
                    }
                    // Remove directories we created only when left empty AND
                    // every removed file in them was ours (every removal
                    // above is managed-marker/agent-hooks gated): foreign
                    // files in shared plugin dirs are never deleted, and
                    // non-empty/foreign dirs stay.
                    if removed_here > 0
                        && dir.is_dir()
                        && dir
                            .read_dir()
                            .map(|mut d| d.next().is_none())
                            .unwrap_or(false)
                    {
                        let _ = std::fs::remove_dir(dir);
                    }
                }
                InstallOp::RunCommand { undo, .. } => {
                    if let Some(cmd) = undo {
                        if manifest.id == "hermes" && cmd == "hermes plugins disable agent-hooks" {
                            let hermes_home = crate::paths::expand_op_path("~/.hermes");
                            if let Ok(Some(changed)) =
                                super::hermes_config::try_disable_hermes_plugin(&hermes_home)
                            {
                                if changed {
                                    println!(
                                        "✓ {} — disabled agent-hooks in ~/.hermes/config.yaml",
                                        manifest.display_name
                                    );
                                    removed_for_harness += 1;
                                }
                                continue;
                            }
                        }
                        run_undo(cmd, &manifest.display_name);
                    }
                    // Symlinked local-path plugins (omp) defeat `omp plugin
                    // uninstall` (npm-backed): unlink managed links directly.
                    if manifest.id == "pi" && manually_unlink_managed_plugin(staged_dir.as_deref())
                    {
                        removed_for_harness += 1;
                    }
                }
                InstallOp::JsonEdit {
                    paths,
                    pointer,
                    mode: agent_hooks_adapters::manifest::EditMode::Set,
                    value: Some(value),
                    restore_on_uninstall: true,
                    ..
                } => {
                    // Opt-in inverse (e.g. Kiro's chat.defaultAgent): restore
                    // the recorded previous value while the key still holds ours.
                    match crate::commands::install::revert_json_edit(paths, pointer, value) {
                        Ok(n) if n > 0 => {
                            println!("✓ {} — restored {}", manifest.display_name, pointer);
                            removed_for_harness += n;
                        }
                        Ok(_) => {}
                        Err(e) => eprintln!(
                            "✗ {} — failed to restore {}: {}",
                            manifest.display_name, pointer, e
                        ),
                    }
                }
                InstallOp::StatusLine(spec) => {
                    match crate::commands::install::revert_status_line(manifest, spec) {
                        Ok(n) if n > 0 => {
                            println!("✓ {} — removed its status line", manifest.display_name);
                            removed_for_harness += n;
                        }
                        Ok(_) => {}
                        Err(e) => eprintln!(
                            "✗ {} — failed to restore the status line: {}",
                            manifest.display_name, e
                        ),
                    }
                }
                InstallOp::JsonEdit { .. } => {
                    // Non-inverting by design: values we appended or set
                    // belong to the user's config now; uninstall leaves them
                    // so user edits are never destroyed.
                }
            }
        }
        if removed_for_harness == 0 {
            println!("- {} — no agent-hooks entries found", manifest.display_name);
        } else {
            removed_any = true;
        }
    }

    if !removed_any {
        println!("\nNo agent-hooks entries found to remove.");
    } else {
        println!("\nUninstall complete. Restart the agent to apply.");
    }

    Ok(())
}

/// Only remove staged files we manage: marker present, or an `agent-hooks`
/// reference inside. Never delete foreign files.
pub(crate) fn is_managed_file(path: &Path, marker: Option<&str>) -> bool {
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(_) => return false,
    };
    if let Some(m) = marker {
        if content.starts_with(m) || content.contains(m) {
            return true;
        }
    }
    content.contains("agent-hooks")
}

fn run_undo(command: &str, display_name: &str) {
    #[cfg(unix)]
    let status = std::process::Command::new("sh")
        .args(["-c", command])
        .env("PATH", crate::paths::user_cli_path_env())
        .status();
    #[cfg(windows)]
    let status = std::process::Command::new("cmd")
        .args(["/C", command])
        .env("PATH", crate::paths::user_cli_path_env())
        .status();
    #[cfg(not(any(unix, windows)))]
    let status: std::io::Result<std::process::ExitStatus> = Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "unsupported platform",
    ));
    match status {
        Ok(s) if s.success() => println!("✓ {} — ran undo `{}`", display_name, command),
        Ok(s) => eprintln!(
            "  warning: undo `{}` exited with {}; remove leftovers manually",
            command, s
        ),
        Err(e) => eprintln!(
            "  warning: could not run undo `{}`: {}; remove leftovers manually",
            command, e
        ),
    }
}

// ---------------------------------------------------------------------------
// Shared installer-contract helpers
// ---------------------------------------------------------------------------

/// Installer-contract removal predicate. The installer writes
/// `<agent-hooks binary> hook <harness> --event ...` (binary quoted when its
/// path has whitespace), so a command is ours only when its program's
/// basename starts with `agent-hooks` (any directory; covers `.exe` and
/// release names like `agent-hooks-aarch64-apple-darwin`, since the installer
/// writes whatever `--binary-path` it was given), the subcommand is `hook`,
/// and the harness argument is the id or a manifest alias (compared via
/// `normalize_hint`). A path that merely contains `agent-hooks` in a
/// directory never matches.
pub(crate) fn command_is_ours(cmd: &str, harness_id: &str, aliases: &[String]) -> bool {
    let cmd = cmd.trim_start();
    let (program, rest) = match cmd.chars().next() {
        Some(quote @ ('"' | '\'')) => match cmd[1..].split_once(quote) {
            Some(split) => split,
            None => return false,
        },
        _ => cmd.split_once(char::is_whitespace).unwrap_or((cmd, "")),
    };
    let basename = program.rsplit(['/', '\\']).next().unwrap_or(program);
    if !basename.to_ascii_lowercase().starts_with("agent-hooks") {
        return false;
    }
    let mut args = rest.split_whitespace();
    let (Some("hook"), Some(harness)) = (args.next(), args.next()) else {
        return false;
    };
    let harness = normalize_hint(harness.trim_matches(['"', '\'']));
    !harness.is_empty()
        && std::iter::once(harness_id)
            .chain(aliases.iter().map(String::as_str))
            .any(|a| normalize_hint(a) == harness)
}

/// Strip `//` line comments, `/* */` block comments, and trailing commas
/// outside string literals so JSONC configs parse with `serde_json`.
fn strip_jsonc(data: &str) -> String {
    let mut out = String::with_capacity(data.len());
    let mut chars = data.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '/' => match chars.peek() {
                Some('/') => {
                    for nc in chars.by_ref() {
                        if nc == '\n' {
                            out.push('\n');
                            break;
                        }
                    }
                }
                Some('*') => {
                    chars.next();
                    let mut prev_star = false;
                    for nc in chars.by_ref() {
                        if prev_star && nc == '/' {
                            break;
                        }
                        prev_star = nc == '*';
                    }
                }
                _ => out.push(c),
            },
            _ => out.push(c),
        }
    }
    // Drop trailing commas before `}` / `]` outside strings.
    let mut cleaned = String::with_capacity(out.len());
    let mut it = out.chars().peekable();
    let mut in_s = false;
    let mut esc = false;
    while let Some(c) = it.next() {
        if in_s {
            cleaned.push(c);
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_s = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_s = true;
                cleaned.push(c);
            }
            ',' => {
                let mut next_non_ws = None;
                for nc in it.clone() {
                    if !nc.is_whitespace() {
                        next_non_ws = Some(nc);
                        break;
                    }
                }
                match next_non_ws {
                    Some('}' | ']') | None => {}
                    _ => cleaned.push(','),
                }
            }
            _ => cleaned.push(c),
        }
    }
    cleaned
}

// ---------------------------------------------------------------------------
// JSON removal (reverse of install dedupe)
// ---------------------------------------------------------------------------

/// Remove every hook entry matching the installer contract (`agent-hooks`
/// plus the harness id or any manifest alias), descending into
/// matcher-group `hooks` arrays and named bundles. Prunes newly-empty event
/// arrays and parent objects left empty by that removal so a foreign-seeded
/// config returns to its foreign content with no leftover empty `hooks: {}`
/// scaffolding. Returns the number of entries removed.
fn remove_json_hooks(
    path: &PathBuf,
    harness_id: &str,
    aliases: &[String],
) -> anyhow::Result<usize> {
    let data = std::fs::read_to_string(path)?;
    let stripped = strip_jsonc(&data);
    let mut root: serde_json::Value = match serde_json::from_str(&stripped) {
        Ok(v) => v,
        Err(e) => {
            eprintln!(
                "warning: skipping {}: unparseable config ({})",
                path.display(),
                e
            );
            return Ok(0);
        }
    };
    let mut removed = 0usize;
    if let Some(obj) = root.as_object_mut() {
        let mut empty_keys = Vec::new();
        for (key, val) in obj.iter_mut() {
            let before = removed;
            removed += remove_from_node(val, harness_id, aliases);
            // Prune only keys our removal emptied ("hooks", named bundles) —
            // never `fixed_fields` like cursor's `version`, never
            // pre-existing foreign empties, and never the file itself.
            if removed > before && is_empty_container(val) && key != "version" {
                empty_keys.push(key.clone());
            }
        }
        for k in empty_keys {
            obj.remove(&k);
        }
    }
    if removed > 0 {
        let pretty = serde_json::to_string_pretty(&root)?;
        write_atomic(path, &(pretty + "\n"))?;
    }
    Ok(removed)
}

fn is_empty_container(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Array(a) => a.is_empty(),
        serde_json::Value::Object(m) => {
            if m.is_empty() {
                return true;
            }
            // Named bundles shrink to just their `enabled` flag once all
            // event arrays are pruned — treat that as empty too.
            m.iter()
                .all(|(k, val)| k == "enabled" || is_empty_container(val))
        }
        _ => false,
    }
}

/// Remove our entries from any node; returns count removed. Handles:
/// - event arrays (flat handlers or matcher groups with inner `hooks`)
/// - named-bundle objects (`{"enabled": true, <Event>: [...]}`)
/// - generic nested objects (recurse + prune empties, keeping `enabled` flags)
fn remove_from_node(node: &mut serde_json::Value, harness_id: &str, aliases: &[String]) -> usize {
    match node {
        serde_json::Value::Array(arr) => {
            let mut removed = 0usize;
            arr.retain_mut(|entry| {
                if let Some(hooks) = entry.get_mut("hooks").and_then(|h| h.as_array_mut()) {
                    let h_before = hooks.len();
                    hooks.retain(|h| !is_ours(h, harness_id, aliases));
                    removed += h_before - hooks.len();
                    // Drop matcher groups left with no hooks.
                    return !hooks.is_empty();
                }
                if is_ours(entry, harness_id, aliases) {
                    removed += 1;
                    return false;
                }
                // Recurse into nested shapes (named bundles inside arrays).
                removed += remove_from_node(entry, harness_id, aliases);
                true
            });
            removed
        }
        serde_json::Value::Object(map) => {
            let mut removed = 0usize;
            let mut empty_keys = Vec::new();
            for (k, v) in map.iter_mut() {
                if k == "enabled" {
                    continue;
                }
                let before = removed;
                removed += remove_from_node(v, harness_id, aliases);
                // Prune only keys our removal emptied — never pre-existing
                // foreign empties.
                if removed > before && is_empty_container(v) {
                    empty_keys.push(k.clone());
                }
            }
            for k in empty_keys {
                map.remove(&k);
            }
            removed
        }
        _ => 0,
    }
}

fn is_ours(entry: &serde_json::Value, harness_id: &str, aliases: &[String]) -> bool {
    entry
        .get("command")
        .and_then(|c| c.as_str())
        .is_some_and(|s| command_is_ours(s, harness_id, aliases))
}

// ---------------------------------------------------------------------------
// TOML removal
// ---------------------------------------------------------------------------

/// Remove hook entries whose command matches the installer contract (see
/// [`command_is_ours`]), structurally via `toml_edit`: `[hooks.<event>]`
/// tables, `[[hooks.<event>]]` rows (and their `[[...hooks]]` children, with
/// the matcher group dropped once empty), and bare `<event> = "<command>"`
/// strings. Tables left empty are dropped; everything else — keys, comments,
/// formatting — is untouched. Returns the number of commands removed.
/// Invalid TOML is an error, never a silent no-op. The config file itself is
/// never deleted.
pub(crate) fn remove_toml_hooks(
    path: &PathBuf,
    harness_id: &str,
    aliases: &[String],
) -> anyhow::Result<usize> {
    let data = std::fs::read_to_string(path)?;
    let mut doc: toml_edit::Document = data
        .parse()
        .map_err(|e| anyhow::anyhow!("{}: invalid TOML: {e}", path.display()))?;
    let removed = prune_toml_hooks(doc.as_table_mut(), harness_id, aliases);
    if removed > 0 {
        write_atomic(path, &doc.to_string())?;
    }
    Ok(removed)
}

/// In-memory core of [`remove_toml_hooks`].
pub(crate) fn prune_toml_hooks(
    table: &mut toml_edit::Table,
    harness_id: &str,
    aliases: &[String],
) -> usize {
    use toml_edit::Item;
    let is_ours = |c: &str| command_is_ours(c, harness_id, aliases);
    let mut removed = 0usize;
    let keys: Vec<String> = table.iter().map(|(k, _)| k.to_string()).collect();
    for key in keys {
        let Some(item) = table.get_mut(&key) else {
            continue;
        };
        let drop_key = match item {
            Item::Value(v) => {
                let ours = v.as_str().is_some_and(is_ours);
                removed += usize::from(ours);
                ours
            }
            Item::Table(t) => {
                if t.get("command").and_then(Item::as_str).is_some_and(is_ours) {
                    removed += 1;
                    true
                } else {
                    let n = prune_toml_hooks(t, harness_id, aliases);
                    removed += n;
                    n > 0 && t.is_empty()
                }
            }
            Item::ArrayOfTables(rows) => {
                let mut drop_rows = Vec::new();
                let mut n = 0usize;
                for (i, row) in rows.iter_mut().enumerate() {
                    if row
                        .get("command")
                        .and_then(Item::as_str)
                        .is_some_and(is_ours)
                    {
                        n += 1;
                        drop_rows.push(i);
                        continue;
                    }
                    let had_hooks = row.contains_key("hooks");
                    let k = prune_toml_hooks(row, harness_id, aliases);
                    n += k;
                    // A matcher group whose inner hooks were all ours is dropped.
                    if k > 0 && (row.is_empty() || (had_hooks && !row.contains_key("hooks"))) {
                        drop_rows.push(i);
                    }
                }
                for i in drop_rows.into_iter().rev() {
                    rows.remove(i);
                }
                removed += n;
                n > 0 && rows.is_empty()
            }
            Item::None => false,
        };
        if drop_key {
            table.remove(&key);
        }
    }
    removed
}

/// Remove flat `[[<list_key>]]` rows (e.g. Kimi Code / Mistral Vibe
/// `[[hooks]]`) whose `command` matches the installer contract. Rows are
/// dropped structurally (`toml_edit`), so comments or blank lines inside a
/// row, key order, and unrelated rows, tables, and comments are all
/// handled and preserved. Invalid TOML is an error, never a silent no-op.
/// The config file itself is never deleted.
pub(crate) fn remove_toml_list_hooks(
    path: &PathBuf,
    list_key: &str,
    harness_id: &str,
    aliases: &[String],
) -> anyhow::Result<usize> {
    let data = std::fs::read_to_string(path)?;
    let mut doc: toml_edit::Document = data
        .parse()
        .map_err(|e| anyhow::anyhow!("{}: invalid TOML: {e}", path.display()))?;
    let removed = prune_toml_list_hooks(doc.as_table_mut(), list_key, harness_id, aliases);
    if removed > 0 {
        write_atomic(path, &doc.to_string())?;
    }
    Ok(removed)
}

/// In-memory core of [`remove_toml_list_hooks`].
pub(crate) fn prune_toml_list_hooks(
    table: &mut toml_edit::Table,
    list_key: &str,
    harness_id: &str,
    aliases: &[String],
) -> usize {
    let Some(rows) = table
        .get_mut(list_key)
        .and_then(toml_edit::Item::as_array_of_tables_mut)
    else {
        return 0;
    };
    let ours: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| {
            row.get("command")
                .and_then(toml_edit::Item::as_str)
                .is_some_and(|c| command_is_ours(c, harness_id, aliases))
        })
        .map(|(i, _)| i)
        .collect();
    for &i in ours.iter().rev() {
        rows.remove(i);
    }
    if !ours.is_empty() && rows.is_empty() {
        table.remove(list_key);
    }
    ours.len()
}

// ---------------------------------------------------------------------------
// omp plugin unlink fallback (symlinked local-path installs)
// ---------------------------------------------------------------------------

/// Manual removal for symlinked local-path plugins, which
/// `omp plugin uninstall` (npm-backed) cannot remove.
///
/// Removes the `agent-hooks` symlink in `~/.omp/plugins/node_modules` when it
/// points at our staged dir (or is dangling), prunes its entries from
/// `~/.omp/plugins/package.json` + `omp-plugins.lock.json`, and returns true
/// when anything was removed. Never touches real directories.
fn manually_unlink_managed_plugin(staged_dir: Option<&Path>) -> bool {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_default();
    if home.is_empty() {
        return false;
    }
    let plugins = std::path::PathBuf::from(home).join(".omp").join("plugins");
    let link = plugins.join("node_modules").join("agent-hooks");
    let target = match std::fs::read_link(&link) {
        Ok(t) => t,
        Err(_) => return false, // not a symlink — leave alone
    };
    let ours =
        staged_dir.is_some_and(|dir| target.as_path() == dir) || std::fs::metadata(&link).is_err(); // dangling link
    if !ours {
        eprintln!(
            "  `agent-hooks` links elsewhere ({}); unlink it manually with:",
            target.display()
        );
        eprintln!(
            "    rm {:?} && omp plugin install ./crates/agent-hooks-adapters/builtin/omp/assets/oh-my-pi",
            link
        );
        return false;
    }
    let mut removed = false;
    if std::fs::remove_file(&link).is_ok() {
        println!("  removed plugin link {}", link.display());
        removed = true;
    }
    for (file, pointer) in [
        ("package.json", "/dependencies/agent-hooks"),
        ("omp-plugins.lock.json", "/plugins/agent-hooks"),
    ] {
        let path = plugins.join(file);
        if prune_json_key(&path, pointer) {
            println!("  pruned agent-hooks from {}", path.display());
            removed = true;
        }
    }
    removed
}

/// Remove a `/a/b`-style key from a JSON object file. Returns true when the
/// file was rewritten.
fn prune_json_key(path: &std::path::Path, pointer: &str) -> bool {
    let data = match std::fs::read_to_string(path) {
        Ok(d) => d,
        Err(_) => return false,
    };
    let stripped = strip_jsonc(&data);
    let mut root: serde_json::Value = match serde_json::from_str(&stripped) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let mut parts: Vec<&str> = pointer.split('/').filter(|s| !s.is_empty()).collect();
    let last = match parts.pop() {
        Some(l) => l,
        None => return false,
    };
    let mut node = &mut root;
    for part in parts {
        match node.get_mut(part) {
            Some(next) => node = next,
            None => return false,
        }
    }
    if node.get(last).is_none() {
        return false;
    }
    node.as_object_mut().map(|m| m.remove(last));
    match serde_json::to_string_pretty(&root) {
        Ok(pretty) => write_atomic(path, &(pretty + "\n")).is_ok(),
        Err(_) => false,
    }
}
