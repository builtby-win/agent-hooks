//! Codex refuses to run a hook until the user approves it: approval is a
//! `trusted_hash` under `[hooks.state."<hooks.json>:<event>:<group>:<index>"]`
//! in `config.toml`, and editing a hook invalidates its hash. We never write
//! that state (it is the user's consent); we only report which of our hooks
//! Codex will skip so a host can tell the user to approve them.

use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Approval state for a harness that makes the user approve hooks before it
/// runs them. Harnesses without that gate carry no `HookTrust` and count as trusted.
#[derive(Debug, serde::Serialize)]
pub struct HookTrust {
    pub hooks_path: String,
    pub config_path: String,
    /// What the user does to approve the pending hooks.
    pub how_to_approve: &'static str,
    /// Our hooks the harness will not run until approved.
    pub pending: Vec<PendingHook>,
    /// Set when the state could not be read; `pending` is then unknown, not empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl HookTrust {
    pub fn trusted(&self) -> bool {
        self.pending.is_empty() && self.error.is_none()
    }
}

#[derive(Debug, serde::Serialize)]
pub struct PendingHook {
    pub key: String,
    pub event: String,
    pub reason: PendingReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingReason {
    /// Never approved.
    Missing,
    /// Approved earlier, but the hook definition changed since.
    Changed,
    Disabled,
}

fn codex_home() -> PathBuf {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::paths::expand_tilde("~/.codex"))
}

/// `None` when Codex has no hooks file.
pub fn check(is_ours: impl Fn(&str) -> bool) -> Option<HookTrust> {
    let home = codex_home();
    let hooks_path = home.join("hooks.json");
    let config_path = home.join("config.toml");
    let mut trust = HookTrust {
        hooks_path: hooks_path.display().to_string(),
        config_path: config_path.display().to_string(),
        how_to_approve: "Open codex in a terminal, run /hooks and trust the listed hooks",
        pending: Vec::new(),
        error: None,
    };
    let raw = std::fs::read_to_string(&hooks_path).ok()?;
    let hooks: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(h) => h,
        Err(e) => {
            trust.error = Some(format!("hooks.json unreadable: {e}"));
            return Some(trust);
        }
    };
    let state = match std::fs::read_to_string(&config_path) {
        Ok(s) => match s.parse::<toml_edit::Document>() {
            Ok(doc) => Some(doc),
            Err(e) => {
                trust.error = Some(format!("config.toml unreadable: {e}"));
                return Some(trust);
            }
        },
        // No config yet: nothing has been approved.
        Err(_) => None,
    };
    trust.pending = pending_hooks(&hooks, &hooks_path, state.as_ref(), is_ours);
    Some(trust)
}

fn pending_hooks(
    hooks: &serde_json::Value,
    hooks_path: &Path,
    config: Option<&toml_edit::Document>,
    is_ours: impl Fn(&str) -> bool,
) -> Vec<PendingHook> {
    let mut out = Vec::new();
    let Some(events) = hooks.get("hooks").and_then(|h| h.as_object()) else {
        return out;
    };
    for (event, groups) in events {
        let event = snake_case(event);
        let Some(groups) = groups.as_array() else {
            continue;
        };
        for (gi, group) in groups.iter().enumerate() {
            let Some(entries) = group.get("hooks").and_then(|h| h.as_array()) else {
                continue;
            };
            for (hi, hook) in entries.iter().enumerate() {
                let command = hook.get("command").and_then(|c| c.as_str()).unwrap_or("");
                if !is_ours(command) {
                    continue;
                }
                let key = format!("{}:{event}:{gi}:{hi}", hooks_path.display());
                let entry = config
                    .and_then(|c| c.get("hooks"))
                    .and_then(|h| h.get("state"))
                    .and_then(|s| s.get(&key));
                let stored = entry
                    .and_then(|e| e.get("trusted_hash"))
                    .and_then(|v| v.as_str());
                let reason = if entry
                    .and_then(|e| e.get("enabled"))
                    .and_then(|v| v.as_bool())
                    == Some(false)
                {
                    Some(PendingReason::Disabled)
                } else {
                    match stored {
                        None => Some(PendingReason::Missing),
                        Some(h) if h == trust_hash(&event, group, hook) => None,
                        Some(_) => Some(PendingReason::Changed),
                    }
                };
                if let Some(reason) = reason {
                    out.push(PendingHook {
                        key,
                        event: event.clone(),
                        reason,
                    });
                }
            }
        }
    }
    out
}

/// Codex's fingerprint: sha256 over compact, key-sorted JSON of
/// `{event_name, matcher?, hooks: [handler]}` with `async` defaulted to false.
fn trust_hash(event: &str, group: &serde_json::Value, hook: &serde_json::Value) -> String {
    let mut handler = hook.clone();
    if let Some(obj) = handler.as_object_mut() {
        obj.entry("async").or_insert(serde_json::Value::Bool(false));
    }
    let mut identity = serde_json::Map::new();
    identity.insert("event_name".into(), event.into());
    identity.insert("hooks".into(), serde_json::Value::Array(vec![handler]));
    // Codex strips matchers from these events before recording trust.
    if let Some(matcher) = group
        .get("matcher")
        .filter(|_| !matches!(event, "stop" | "user_prompt_submit"))
    {
        identity.insert("matcher".into(), matcher.clone());
    }
    let mut canonical = String::new();
    write_canonical(&serde_json::Value::Object(identity), &mut canonical);
    let digest = Sha256::digest(canonical.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256:{hex}")
}

fn write_canonical(value: &serde_json::Value, out: &mut String) {
    match value {
        serde_json::Value::Object(map) => {
            let sorted: BTreeMap<_, _> = map.iter().collect();
            out.push('{');
            for (i, (k, v)) in sorted.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::Value::String(k.clone()).to_string());
                out.push(':');
                write_canonical(v, out);
            }
            out.push('}');
        }
        serde_json::Value::Array(items) => {
            out.push('[');
            for (i, v) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(v, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

fn snake_case(event: &str) -> String {
    let mut out = String::new();
    for (i, c) in event.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOOKS: &str = r#"{"hooks":{"Interrupt":[{"hooks":[{"command":": orca-agent-hook-form=2; echo \"${X-}\"","statusMessage":"Reporting status to Orca","timeout":3,"type":"command"}]}],
        "Stop":[{"matcher":"*","hooks":[{"command":"agent-hooks hook codex","timeout":600,"type":"command"}]}]}}"#;

    fn config_for(hooks: &serde_json::Value, path: &Path, mutate: bool) -> toml_edit::Document {
        let group = &hooks["hooks"]["Interrupt"][0];
        let mut hash = trust_hash("interrupt", group, &group["hooks"][0]);
        if mutate {
            hash.push('0');
        }
        format!(
            "[hooks.state.\"{}:interrupt:0:0\"]\ntrusted_hash = \"{hash}\"\n",
            path.display()
        )
        .parse()
        .unwrap()
    }

    #[test]
    fn hash_matches_a_value_codex_wrote() {
        // Real entry from a Codex-written config.toml for this exact hook.
        let hooks: serde_json::Value = serde_json::from_str(
            r#"{"hooks":{"Interrupt":[{"hooks":[{"command":": orca-agent-hook-form=2; if [ -n \"${ORCA_PANE_KEY-}\" ] && [ -n \"${ORCA_AGENT_HOOK_ROOT-}\" ] && [ -f \"${ORCA_AGENT_HOOK_ROOT-}/agent-hooks/codex-hook.sh\" ]; then /bin/sh \"${ORCA_AGENT_HOOK_ROOT-}/agent-hooks/codex-hook.sh\" || :; elif [ -z \"${ORCA_AGENT_HOOK_ROOT-}\" ] && [ -n \"${ORCA_PANE_KEY-}\" ] && [ -n \"${ORCA_AGENT_HOOK_PORT-}\" ] && [ -f \"${HOME-}/.orca/agent-hooks/codex-hook.sh\" ]; then /bin/sh \"${HOME-}/.orca/agent-hooks/codex-hook.sh\" || :; else { command -p cat 2>/dev/null || cat; } >/dev/null 2>&1 || :; fi","statusMessage":"Reporting status to Orca","timeout":3,"type":"command"}]}]}}"#,
        )
        .unwrap();
        let group = &hooks["hooks"]["Interrupt"][0];
        assert_eq!(
            trust_hash("interrupt", group, &group["hooks"][0]),
            "sha256:67367d1424906a2466d515df86633a43e3f4c615de479bea4cb72265dd16b56c"
        );
    }

    #[test]
    fn ignores_matchers_only_for_events_that_discard_them() {
        let hook = serde_json::json!({"type": "command", "command": "agent-hooks hook codex"});
        let group = serde_json::json!({"matcher": "*"});
        let bare = serde_json::json!({});
        for event in ["stop", "user_prompt_submit"] {
            assert_eq!(
                trust_hash(event, &group, &hook),
                trust_hash(event, &bare, &hook)
            );
        }
        assert_ne!(
            trust_hash("pre_tool_use", &group, &hook),
            trust_hash("pre_tool_use", &bare, &hook)
        );
    }

    #[test]
    fn classifies_missing_changed_and_trusted_hooks() {
        let hooks: serde_json::Value = serde_json::from_str(HOOKS).unwrap();
        let path = Path::new("/h/hooks.json");
        let ours = |c: &str| c.contains("agent-hooks") || c.contains("orca");

        let trusted = config_for(&hooks, path, false);
        let r = pending_hooks(&hooks, path, Some(&trusted), ours);
        assert_eq!(r.len(), 1);
        assert_eq!(
            (r[0].event.as_str(), r[0].reason),
            ("stop", PendingReason::Missing)
        );

        let stale = config_for(&hooks, path, true);
        let r = pending_hooks(&hooks, path, Some(&stale), ours);
        assert!(r
            .iter()
            .any(|h| h.event == "interrupt" && h.reason == PendingReason::Changed));

        // Foreign hooks are not ours to report.
        let r = pending_hooks(&hooks, path, None, |c| c.contains("agent-hooks"));
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn unreadable_trust_state_is_not_reported_as_trusted() {
        let trust = HookTrust {
            hooks_path: "/h/hooks.json".into(),
            config_path: "/h/config.toml".into(),
            how_to_approve: "Open codex",
            pending: Vec::new(),
            error: Some("config.toml unreadable: parse error".into()),
        };
        assert!(!trust.trusted());
    }
}
