//! A harness's status line command (manifest `status_line` install op), for one that only says
//! there that it is waiting on an approval. It runs on every state change and its stdout is drawn
//! on screen, so only changes of approval state and turns abandoned without a `Stop` go on to the
//! daemon. Nothing is printed, except by the status line the user had before, which is run with
//! the same payload (`--then`).

use agent_hooks_adapters::manifest::StatusLineSpec;
use serde_json::{Map, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Event names the manifest maps for the three changes.
const PENDING: &str = "ApprovalPending";
/// Answered, and the turn goes on.
const RESOLVED: &str = "ApprovalResolved";
/// The turn ended without a `Stop` hook: a rejected dialog, or Esc.
const INTERRUPTED: &str = "TurnInterrupted";

const WAITING: &str = "waiting";
/// A turn is under way and nothing is waited on.
const WORKING: &str = "working";
const THEN: &str = " --then ";

/// One change of approval state, restated as a hook.
pub(crate) struct Change {
    pub event: &'static str,
    pub payload: String,
    /// Distinct per dialog: it becomes the prompt's id.
    pub request_id: String,
}

/// Where each session's approval state is remembered between invocations.
fn marker_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join("agent-hooks-approvals")
}

fn marker(dir: &Path, harness: &str, session: &str) -> PathBuf {
    let name: String = format!("{harness}-{session}")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    dir.join(name)
}

/// What this invocation changes, if anything.
pub(crate) fn change(spec: &StatusLineSpec, harness: &str, raw: &str) -> Option<Change> {
    change_in(&marker_dir(), spec, harness, raw)
}

fn change_in(dir: &Path, spec: &StatusLineSpec, harness: &str, raw: &str) -> Option<Change> {
    let mut payload: Value = serde_json::from_str(raw).ok()?;
    let session = payload.get(&spec.session_field)?.as_str()?.to_owned();
    if session.is_empty() {
        return None;
    }
    let marker = marker(dir, harness, &session);
    let state = payload.get(&spec.state_field).and_then(Value::as_str);
    let pending = payload.get(&spec.pending_field) == Some(&Value::Bool(true))
        || state.is_some_and(|state| spec.waiting_states.iter().any(|waiting| waiting == state));
    let idle = state == Some(&spec.idle_state);
    let before = std::fs::read_to_string(&marker).ok();
    let was_waiting = before.as_deref() == Some(WAITING);
    let remember =
        |state: &str| std::fs::create_dir_all(dir).and_then(|()| std::fs::write(&marker, state));
    let event = if pending {
        if was_waiting {
            return None;
        }
        remember(WAITING).ok()?;
        PENDING
    } else if !idle {
        if !was_waiting {
            // Remembered so that going idle without a `Stop` shows.
            if before.is_none() {
                remember(WORKING).ok()?;
            }
            return None;
        }
        remember(WORKING).ok()?;
        RESOLVED
    } else {
        before?;
        std::fs::remove_file(&marker).ok()?;
        payload["notification_type"] = "idle".into();
        INTERRUPTED
    };
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    Some(Change {
        event,
        payload: payload.to_string(),
        request_id: format!("approval:{harness}:{session}:{at}"),
    })
}

/// The turn ended with its `Stop` hook: going idle says nothing more.
pub(crate) fn forget(harness: &str, session: &str) {
    let _ = std::fs::remove_file(marker(&marker_dir(), harness, session));
}

/// Draw the user's own status line.
pub(crate) fn relay(command: &str, payload: &str) {
    #[cfg(windows)]
    let (shell, flag) = ("cmd", "/C");
    #[cfg(not(windows))]
    let (shell, flag) = ("sh", "-c");
    let child = Command::new(shell)
        .args([flag, command])
        .stdin(Stdio::piped())
        .spawn();
    if let Ok(mut child) = child {
        if let Some(mut stdin) = child.stdin.take() {
            // A command that never reads its input closes the pipe early.
            let _ = stdin.write_all(payload.as_bytes());
        }
        let _ = child.wait();
    }
}

#[cfg(not(windows))]
fn quote(command: &str) -> String {
    format!("'{}'", command.replace('\'', r"'\''"))
}

#[cfg(not(windows))]
fn unquote(word: &str) -> Option<String> {
    let inner = word.strip_prefix('\'')?.strip_suffix('\'')?;
    Some(inner.replace(r"'\''", "'"))
}

#[cfg(windows)]
fn quote(command: &str) -> String {
    format!("\"{}\"", command.replace('"', "\\\""))
}

#[cfg(windows)]
fn unquote(word: &str) -> Option<String> {
    let inner = word.strip_prefix('"')?.strip_suffix('"')?;
    Some(inner.replace("\\\"", "\""))
}

/// The setting to write over `current` so that `command` runs and whatever the user had still
/// draws. Their other keys win over the manifest's `entry`.
pub(crate) fn installed(
    current: Option<&Value>,
    entry: &Map<String, Value>,
    command: &str,
    ours: impl Fn(&str) -> bool,
) -> Value {
    let mut setting = current
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let theirs = match setting.get("command").and_then(Value::as_str) {
        Some(existing) if ours(existing) => existing
            .split_once(THEN)
            .and_then(|(_, word)| unquote(word)),
        Some(existing) if !existing.trim().is_empty() => Some(existing.to_owned()),
        _ => None,
    };
    // Keys of an existing command are the user's choice of how it shows.
    if !setting.contains_key("command") {
        for (key, value) in entry {
            setting.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
    let command = match theirs {
        Some(theirs) => format!("{command}{THEN}{}", quote(&theirs)),
        None => command.to_owned(),
    };
    setting.insert("command".into(), command.into());
    Value::Object(setting)
}

/// What uninstalling leaves: `None` when the setting is not ours, `Some(None)` to remove it.
pub(crate) fn uninstalled(
    current: &Value,
    entry: &Map<String, Value>,
    ours: impl Fn(&str) -> bool,
) -> Option<Option<Value>> {
    let mut setting = current.as_object()?.clone();
    let command = setting.get("command")?.as_str()?;
    if !ours(command) {
        return None;
    }
    match command.split_once(THEN).and_then(|(_, word)| unquote(word)) {
        Some(theirs) => {
            setting.insert("command".into(), theirs.into());
        }
        None => {
            setting.remove("command");
            if setting
                .iter()
                .all(|(key, value)| entry.get(key) == Some(value))
            {
                return Some(None);
            }
        }
    }
    Some(Some(Value::Object(setting)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spec() -> StatusLineSpec {
        agent_hooks_adapters::adapter_for_hint("antigravity")
            .unwrap()
            .status_line()
            .unwrap()
            .clone()
    }

    fn payload(state: &str, pending: bool) -> String {
        let mut payload = json!({"conversation_id": "c1", "agent_state": state});
        if pending {
            payload["tool_confirmation_pending"] = true.into();
        }
        payload.to_string()
    }

    fn events(steps: &[(&str, bool)]) -> Vec<Option<&'static str>> {
        let dir = tempfile::tempdir().unwrap();
        steps
            .iter()
            .map(|&(state, pending)| {
                change_in(dir.path(), &spec(), "antigravity", &payload(state, pending))
                    .map(|change| change.event)
            })
            .collect()
    }

    #[test]
    fn only_changes_of_approval_state_are_forwarded() {
        assert_eq!(
            events(&[
                ("working", false),
                ("tool_use", true),
                ("tool_use", true),
                ("working", false),
                ("working", false),
                ("tool_use", true),
            ]),
            [
                None,
                Some(PENDING),
                None,
                Some(RESOLVED),
                None,
                Some(PENDING)
            ]
        );
    }

    /// agy fires neither `PostToolUse` nor `Stop` for a rejected dialog or Esc.
    #[test]
    fn a_turn_abandoned_without_stop_ends_idle() {
        assert_eq!(
            events(&[
                ("tool_use", true),
                ("working", false),
                ("idle", false),
                ("idle", false)
            ]),
            [Some(PENDING), Some(RESOLVED), Some(INTERRUPTED), None]
        );
        assert_eq!(
            events(&[("idle", false), ("working", false), ("idle", false)]),
            [None, None, Some(INTERRUPTED)]
        );
    }

    /// agy ends the turn with `Stop`, then sits in `reviewing` until the plan is answered.
    #[test]
    fn a_plan_review_waits_without_a_pending_dialog() {
        assert_eq!(
            events(&[
                ("reviewing", false),
                ("reviewing", false),
                ("working", false)
            ]),
            [Some(PENDING), None, Some(RESOLVED)]
        );
    }

    #[test]
    fn the_users_status_line_survives_install_reinstall_and_uninstall() {
        let entry = json!({"type": "command", "stack_with_default": true});
        let entry = entry.as_object().unwrap();
        let ours = |command: &str| command.starts_with("agent-hooks ");
        let theirs = json!({"type": "command", "command": "~/bar.sh --name 'a b'"});

        let first = installed(Some(&theirs), entry, "agent-hooks hook x", ours);
        let again = installed(Some(&first), entry, "agent-hooks hook x", ours);
        assert_eq!(first, again);
        assert!(first["command"]
            .as_str()
            .unwrap()
            .starts_with("agent-hooks hook x --then "));
        assert_eq!(uninstalled(&again, entry, ours), Some(Some(theirs.clone())));

        let fresh = installed(None, entry, "agent-hooks hook x", ours);
        assert_eq!(fresh["stack_with_default"], true);
        assert_eq!(uninstalled(&fresh, entry, ours), Some(None));
        assert_eq!(uninstalled(&theirs, entry, ours), None);
    }
}
