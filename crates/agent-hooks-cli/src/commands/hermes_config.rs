//! Fast Hermes plugin enable/disable and status inspection against
//! `~/.hermes/config.yaml` and `~/.hermes/gateway.sock`.
//!
//! Invoking `hermes plugins enable|disable agent-hooks` boots Python + Hermes's
//! PM dependency resolver (~5-6s) even for a dependency-free standalone plugin.
//! Editing `plugins.enabled` / `plugins.disabled` directly and sending
//! `reload-plugins` over `gateway.sock` accomplishes the same thing in
//! milliseconds, falling back to the CLI command when `config.yaml` has an
//! unexpected shape.

use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;

pub(crate) struct HermesPluginState {
    pub(crate) enabled: bool,
    pub(crate) disabled: bool,
}

pub(crate) fn hermes_plugin_disabled_warning(config_path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(config_path).ok()?;
    let state = parse_hermes_plugin_state(&text)?;
    if state.disabled {
        return Some(
            "hermes-plugin-disabled: ~/.hermes/config.yaml lists 'agent-hooks' under plugins.disabled (run `hermes plugins enable agent-hooks`)"
                .to_string(),
        );
    }
    if !state.enabled {
        return Some(
            "hermes-plugin-not-enabled: ~/.hermes/config.yaml does not include 'agent-hooks' in plugins.enabled (run `hermes plugins enable agent-hooks`)"
                .to_string(),
        );
    }
    None
}

/// Enable `agent-hooks` in `<hermes_home>/config.yaml` and notify a running
/// Hermes gateway if anything changed (or if staged plugin files were updated).
/// Returns `Ok(Some(changed))` when handled directly, or `Ok(None)` when the
/// caller should fall back to `hermes plugins enable agent-hooks`.
pub(crate) fn try_enable_hermes_plugin(
    hermes_home: &Path,
    staged_changed: bool,
) -> anyhow::Result<Option<bool>> {
    let config_path = hermes_home.join("config.yaml");
    let Ok(text) = std::fs::read_to_string(&config_path) else {
        return Ok(None);
    };
    let Some(edited) = edit_hermes_plugin_yaml(&text, true) else {
        return Ok(None);
    };
    let config_changed = edited != text;
    if config_changed {
        super::install::write_atomic(&config_path, &edited)?;
    }
    if config_changed || staged_changed {
        let _ = reload_hermes_gateway(hermes_home);
    }
    Ok(Some(config_changed))
}

/// Remove `agent-hooks` from `plugins.enabled` (and `plugins.disabled`) in
/// `<hermes_home>/config.yaml` and notify a running Hermes gateway if changed.
/// Returns `Ok(Some(changed))` when handled directly, or `Ok(None)` when the
/// caller should fall back to `hermes plugins disable agent-hooks`.
pub(crate) fn try_disable_hermes_plugin(hermes_home: &Path) -> anyhow::Result<Option<bool>> {
    let config_path = hermes_home.join("config.yaml");
    let Ok(text) = std::fs::read_to_string(&config_path) else {
        return Ok(None);
    };
    let Some(edited) = edit_hermes_plugin_yaml(&text, false) else {
        return Ok(None);
    };
    let config_changed = edited != text;
    if config_changed {
        super::install::write_atomic(&config_path, &edited)?;
        let _ = reload_hermes_gateway(hermes_home);
    }
    Ok(Some(config_changed))
}

fn strip_yaml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut prev_escape = false;
    for (i, ch) in line.char_indices() {
        if in_double {
            if prev_escape {
                prev_escape = false;
            } else if ch == '\\' {
                prev_escape = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else if ch == '"' {
            in_double = true;
        } else if ch == '\'' {
            in_single = true;
        } else if ch == '#' {
            return &line[..i];
        }
    }
    line
}

fn unquote(raw: &str) -> &str {
    let s = raw.trim();
    if (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
        || (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn inline_list_items(val: &str) -> Option<Vec<String>> {
    let inner = val.trim().strip_prefix('[')?.strip_suffix(']')?;
    let mut items = Vec::new();
    for part in inner.split(',') {
        let item = unquote(part);
        if !item.is_empty() {
            items.push(item.to_string());
        }
    }
    Some(items)
}

pub(crate) fn parse_hermes_plugin_state(yaml: &str) -> Option<HermesPluginState> {
    let mut plugins_indent: Option<usize> = None;
    let mut sub_indent: Option<usize> = None;
    let mut active_list: Option<&'static str> = None; // "enabled" | "disabled"
    let mut enabled = false;
    let mut disabled = false;

    for raw_line in yaml.lines() {
        let line = strip_yaml_comment(raw_line);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed == "---" {
            continue;
        }
        let indent = line.len() - line.trim_start().len();

        if let Some(p_indent) = plugins_indent {
            if indent <= p_indent && !trimmed.starts_with('-') {
                break;
            }
            if let Some(s_indent) = sub_indent {
                if indent <= s_indent && !trimmed.starts_with('-') {
                    active_list = None;
                }
            }
            if let Some(list_kind) = active_list {
                if let Some(rest) = trimmed.strip_prefix('-') {
                    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                        if unquote(rest) == "agent-hooks" {
                            if list_kind == "enabled" {
                                enabled = true;
                            } else {
                                disabled = true;
                            }
                        }
                        continue;
                    }
                }
            }
            if let Some((key, val)) = trimmed.split_once(':') {
                let key = unquote(key);
                let val = val.trim();
                sub_indent = Some(indent);
                match key {
                    "enabled" => {
                        if val.is_empty() {
                            active_list = Some("enabled");
                        } else {
                            active_list = None;
                            if inline_list_items(val)
                                .is_some_and(|items| items.iter().any(|x| x == "agent-hooks"))
                            {
                                enabled = true;
                            }
                        }
                    }
                    "disabled" => {
                        if val.is_empty() {
                            active_list = Some("disabled");
                        } else {
                            active_list = None;
                            if inline_list_items(val)
                                .is_some_and(|items| items.iter().any(|x| x == "agent-hooks"))
                            {
                                disabled = true;
                            }
                        }
                    }
                    _ => active_list = None,
                }
            }
        } else if indent == 0 {
            if let Some((key, val)) = trimmed.split_once(':') {
                if unquote(key) == "plugins" && val.trim().is_empty() {
                    plugins_indent = Some(0);
                }
            }
        }
    }

    plugins_indent.map(|_| HermesPluginState { enabled, disabled })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ListKey {
    Enabled,
    Disabled,
}

/// Edit `plugins.enabled` and `plugins.disabled` in `yaml` preserving all
/// surrounding lines and comments. Returns `None` if `plugins:` or `enabled:`
/// is absent or uses an unrecognized structure.
fn edit_hermes_plugin_yaml(yaml: &str, enable: bool) -> Option<String> {
    let trailing_newline = yaml.ends_with('\n');
    let line_ending = if yaml.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> = yaml.lines().map(ToString::to_string).collect();

    let mut plugins_indent: Option<usize> = None;
    let mut sub_indent: Option<usize> = None;
    let mut active_list: Option<ListKey> = None;

    let mut enabled_header_idx: Option<usize> = None;
    let mut disabled_header_idx: Option<usize> = None;
    let mut enabled_inline = false;
    let mut enabled_insert_idx: Option<usize> = None;
    let mut enabled_item_indent: Option<usize> = None;
    let mut has_enabled_agent_hooks = false;
    let mut enabled_count = 0usize;
    let mut disabled_count = 0usize;

    let mut remove_indices: Vec<usize> = Vec::new();
    let mut inline_rewrites: Vec<(usize, String)> = Vec::new();

    for (idx, raw_line) in lines.iter().enumerate() {
        let line = strip_yaml_comment(raw_line);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed == "---" {
            continue;
        }
        let indent = line.len() - line.trim_start().len();

        if let Some(p_indent) = plugins_indent {
            if indent <= p_indent && !trimmed.starts_with('-') {
                break;
            }
            if let Some(s_indent) = sub_indent {
                if indent <= s_indent && !trimmed.starts_with('-') {
                    active_list = None;
                }
            }
            if let Some(list_kind) = active_list {
                if let Some(rest) = trimmed.strip_prefix('-') {
                    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                        match list_kind {
                            ListKey::Enabled => {
                                enabled_insert_idx = Some(idx + 1);
                                enabled_item_indent.get_or_insert(indent);
                                enabled_count += 1;
                            }
                            ListKey::Disabled => {
                                disabled_count += 1;
                            }
                        }
                        if unquote(rest) == "agent-hooks" {
                            match list_kind {
                                ListKey::Enabled => {
                                    has_enabled_agent_hooks = true;
                                    if !enable {
                                        remove_indices.push(idx);
                                        enabled_count = enabled_count.saturating_sub(1);
                                    }
                                }
                                ListKey::Disabled => {
                                    // Remove from disabled both when enabling
                                    // and when uninstalling.
                                    remove_indices.push(idx);
                                    disabled_count = disabled_count.saturating_sub(1);
                                }
                            }
                        }
                        continue;
                    }
                }
            }
            if let Some((key, val)) = trimmed.split_once(':') {
                let key = unquote(key);
                let val = val.trim();
                sub_indent = Some(indent);
                match key {
                    "enabled" => {
                        enabled_header_idx = Some(idx);
                        if val.is_empty() {
                            active_list = Some(ListKey::Enabled);
                            enabled_insert_idx = Some(idx + 1);
                        } else {
                            let mut items = inline_list_items(val)?;
                            active_list = None;
                            enabled_inline = true;
                            let already = items.iter().any(|x| x == "agent-hooks");
                            if already {
                                has_enabled_agent_hooks = true;
                            }
                            if enable && !already {
                                items.push("agent-hooks".to_string());
                                inline_rewrites
                                    .push((idx, rewrite_inline_key(raw_line, "enabled", &items)));
                            } else if !enable && already {
                                items.retain(|x| x != "agent-hooks");
                                inline_rewrites
                                    .push((idx, rewrite_inline_key(raw_line, "enabled", &items)));
                            }
                        }
                    }
                    "disabled" => {
                        disabled_header_idx = Some(idx);
                        if val.is_empty() {
                            active_list = Some(ListKey::Disabled);
                        } else {
                            let mut items = inline_list_items(val)?;
                            active_list = None;
                            if items.iter().any(|x| x == "agent-hooks") {
                                items.retain(|x| x != "agent-hooks");
                                inline_rewrites
                                    .push((idx, rewrite_inline_key(raw_line, "disabled", &items)));
                            }
                        }
                    }
                    _ => active_list = None,
                }
            }
        } else if indent == 0 {
            if let Some((key, val)) = trimmed.split_once(':') {
                if unquote(key) == "plugins" && val.trim().is_empty() {
                    plugins_indent = Some(0);
                }
            }
        }
    }

    let header_idx = enabled_header_idx?;

    for (idx, replacement) in inline_rewrites {
        lines[idx] = replacement;
    }

    // Remove lines bottom-to-top so earlier indices stay valid.
    remove_indices.sort_unstable();
    remove_indices.dedup();
    let had_removals = !remove_indices.is_empty();
    for idx in remove_indices.into_iter().rev() {
        lines.remove(idx);
        if let Some(ins) = enabled_insert_idx.as_mut() {
            if idx < *ins {
                *ins -= 1;
            }
        }
        if let Some(d_idx) = disabled_header_idx.as_mut() {
            if idx < *d_idx {
                *d_idx -= 1;
            }
        }
    }
    if had_removals {
        if !enable && !enabled_inline && enabled_count == 0 {
            lines[header_idx] = rewrite_inline_key(&lines[header_idx], "enabled", &[]);
        }
        if let Some(d_idx) = disabled_header_idx {
            if disabled_count == 0 && lines[d_idx].trim().ends_with(':') {
                lines[d_idx] = rewrite_inline_key(&lines[d_idx], "disabled", &[]);
            }
        }
    }

    if enable && !enabled_inline && !has_enabled_agent_hooks {
        let insert_at = enabled_insert_idx.unwrap_or(header_idx + 1);
        let header_indent = lines[header_idx].len() - lines[header_idx].trim_start().len();
        let item_indent = enabled_item_indent.unwrap_or(header_indent + 2);
        let indent_str = " ".repeat(item_indent);
        lines.insert(insert_at, format!("{indent_str}- agent-hooks"));
    }

    let mut out = lines.join(line_ending);
    if trailing_newline {
        out.push_str(line_ending);
    }
    Some(out)
}

fn rewrite_inline_key(raw_line: &str, key: &str, items: &[String]) -> String {
    let indent_len = raw_line.len() - raw_line.trim_start().len();
    let indent = &raw_line[..indent_len];
    let joined = items.join(", ");
    format!("{indent}{key}: [{joined}]")
}

#[cfg(unix)]
fn resolve_hermes_gateway_socket(hermes_home: &Path) -> Option<PathBuf> {
    let pointer = hermes_home.join("gateway.sock.path");
    if let Ok(raw) = std::fs::read_to_string(&pointer) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.exists() {
                return Some(p);
            }
        }
    }
    let direct = hermes_home.join("gateway.sock");
    direct.exists().then_some(direct)
}

/// Ask a running Hermes gateway to reload plugins via its local control
/// socket (`gateway/control_socket.py`). Best-effort; returns `false` if no
/// gateway is running or the socket doesn't answer.
fn reload_hermes_gateway(hermes_home: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let Some(sock_path) = resolve_hermes_gateway_socket(hermes_home) else {
            return false;
        };
        let Ok(mut stream) = UnixStream::connect(&sock_path) else {
            return false;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        let home_str = std::fs::canonicalize(hermes_home)
            .unwrap_or_else(|_| hermes_home.to_path_buf())
            .display()
            .to_string();
        let req = serde_json::json!({
            "verb": "reload-plugins",
            "id": 1,
            "protocol": 1,
            "params": { "home": home_str }
        });
        let line = format!("{req}\n");
        if stream.write_all(line.as_bytes()).is_err() || stream.flush().is_err() {
            return false;
        }
        let mut resp = String::new();
        let mut reader = BufReader::new(stream);
        if reader.read_line(&mut resp).is_err() {
            return false;
        }
        resp.contains("\"reloaded\":true") || resp.contains("\"reloaded\": true")
    }
    #[cfg(not(unix))]
    {
        let _ = hermes_home;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hermes_config_plugin_enable_state_warnings() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.yaml");

        assert!(hermes_plugin_disabled_warning(&cfg).is_none());

        std::fs::write(&cfg, "model: gpt-5\n").unwrap();
        assert!(hermes_plugin_disabled_warning(&cfg).is_none());

        std::fs::write(&cfg, "plugins:\n  enabled:\n    - qqbot\n  disabled: []\n").unwrap();
        assert!(hermes_plugin_disabled_warning(&cfg)
            .unwrap()
            .starts_with("hermes-plugin-not-enabled:"));

        std::fs::write(
            &cfg,
            "plugins:\n  enabled: [agent-hooks]\n  disabled:\n    - agent-hooks\n",
        )
        .unwrap();
        assert!(hermes_plugin_disabled_warning(&cfg)
            .unwrap()
            .starts_with("hermes-plugin-disabled:"));

        std::fs::write(
            &cfg,
            "plugins:\n  enabled:\n    - qqbot\n    - \"agent-hooks\"\n  disabled: []\n",
        )
        .unwrap();
        assert!(hermes_plugin_disabled_warning(&cfg).is_none());

        std::fs::write(&cfg, "plugins:\n  enabled: [agent-hooks]\n").unwrap();
        assert!(hermes_plugin_disabled_warning(&cfg).is_none());
    }

    #[test]
    fn edit_hermes_plugin_yaml_block_and_inline_roundtrips() {
        let yaml = "\
model:
  default: gpt-5
plugins:
  enabled:
    - qqbot
    - weixin
  disabled:
    - agent-hooks
hooks_auto_accept: false
";
        let enabled = edit_hermes_plugin_yaml(yaml, true).unwrap();
        assert_eq!(
            enabled,
            "\
model:
  default: gpt-5
plugins:
  enabled:
    - qqbot
    - weixin
    - agent-hooks
  disabled: []
hooks_auto_accept: false
"
        );
        assert!(hermes_plugin_disabled_warning_from_str(&enabled).is_none());

        // Idempotent when already enabled.
        assert_eq!(edit_hermes_plugin_yaml(&enabled, true).unwrap(), enabled);

        // Disable removes it cleanly.
        let disabled = edit_hermes_plugin_yaml(&enabled, false).unwrap();
        assert_eq!(
            disabled,
            "\
model:
  default: gpt-5
plugins:
  enabled:
    - qqbot
    - weixin
  disabled: []
hooks_auto_accept: false
"
        );
        assert!(!parse_hermes_plugin_state(&disabled).unwrap().enabled);

        // Inline empty list -> [agent-hooks] -> [].
        let inline_empty = "plugins:\n  enabled: []\n  disabled: [agent-hooks]\n";
        let inline_on = edit_hermes_plugin_yaml(inline_empty, true).unwrap();
        assert_eq!(
            inline_on,
            "plugins:\n  enabled: [agent-hooks]\n  disabled: []\n"
        );
        let inline_off = edit_hermes_plugin_yaml(&inline_on, false).unwrap();
        assert_eq!(inline_off, "plugins:\n  enabled: []\n  disabled: []\n");
    }

    fn hermes_plugin_disabled_warning_from_str(s: &str) -> Option<String> {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.yaml");
        std::fs::write(&cfg, s).unwrap();
        hermes_plugin_disabled_warning(&cfg)
    }
}
