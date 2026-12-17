//! Command Code adapter, verified against Command Code 1.96.1.
//!
//! Live-captured on 1.96.1 with `cmd -p --yolo` in a scratch project whose
//! `.commandcode/settings.json` captured stdin and denied one `rm -rf`:
//! `PreToolUse` (shell + write), `PostToolUse` (shell + write), and `Stop`
//! payloads and their dialects are real. `cmd -p` did not emit
//! `SessionStart`; that event remains mapped from the published contract
//! (https://commandcode.ai/docs/hooks).
//!
//! Command Code differs from the Claude-shaped harnesses in two ways that
//! matter here:
//! - `tool_name` is the canonical tool id (`shell_command`, `read_file`,
//!   `write_file`, `edit_file`); `tool_display_name` (SHELL, READ, WRITE,
//!   EDIT) is the value the host matches `matcher` against.
//! - `matcher` is an unanchored regex, and a matcher on an event with no
//!   tool (Stop, SessionStart) makes the hook never fire. That is why the
//!   manifest installs groups with no `matcher` key at all.

use agent_hooks_adapters::declarative::DeclarativeAdapter;
use agent_hooks_adapters::manifest::AdapterManifest;
use agent_hooks_adapters::registry::AdapterRegistry;
use agent_hooks_adapters::HarnessAdapter;
use agent_hooks_protocol::{
    AgentLifecycle, EventContext, NormalizedStatus, PromptDecision, RawHookInput,
};

const BUILTIN: &str = include_str!("../builtin/command-code/adapter.json");

fn make_input(event_hint: &str, payload: &str) -> RawHookInput {
    RawHookInput {
        harness_hint: "command-code".to_string(),
        event_hint: Some(event_hint.to_string()),
        raw_payload: payload.to_string(),
        context: EventContext::default(),
        request_id: None,
        passthrough_env: Default::default(),
    }
}

fn load_adapter() -> DeclarativeAdapter {
    let manifest = AdapterManifest::parse(BUILTIN).expect("builtin command-code adapter parses");
    assert_eq!(manifest.id, "command-code");
    assert!(!manifest.unverified, "command-code is verified live");
    assert_eq!(
        manifest.versions["v1"].verified_against.as_deref(),
        Some("1.96.1")
    );
    DeclarativeAdapter::new(manifest, "v1".to_string()).expect("v1 exists")
}

// Live-captured (1.96.1), paths and ids anonymized. Shell tool_input carries
// `command` + `description`; write carries `file_path` + `content`;
// PostToolUse adds `tool_response` as a string; Stop carries only the common
// fields plus `stop_hook_active`.
const SHELL_PRE_LIVE: &str = r#"{
  "session_id": "cc-live-1",
  "transcript_path": "/tmp/cc/cc-live-1.jsonl",
  "cwd": "/tmp/cc-workspace",
  "hook_event_name": "PreToolUse",
  "permission_mode": "default",
  "tool_use_id": "call_shell_1",
  "tool_name": "shell_command",
  "tool_display_name": "SHELL",
  "tool_input": {"command": "printf ok", "description": "Print ok to stdout"}
}"#;
const SHELL_POST_LIVE: &str = r#"{
  "session_id": "cc-live-1",
  "transcript_path": "/tmp/cc/cc-live-1.jsonl",
  "cwd": "/tmp/cc-workspace",
  "hook_event_name": "PostToolUse",
  "permission_mode": "default",
  "tool_use_id": "call_shell_1",
  "tool_name": "shell_command",
  "tool_display_name": "SHELL",
  "tool_input": {"command": "printf ok", "description": "Print ok to stdout"},
  "tool_response": "ok"
}"#;
const WRITE_PRE_LIVE: &str = r#"{
  "session_id": "cc-live-1",
  "transcript_path": "/tmp/cc/cc-live-1.jsonl",
  "cwd": "/tmp/cc-workspace",
  "hook_event_name": "PreToolUse",
  "permission_mode": "default",
  "tool_use_id": "call_write_1",
  "tool_name": "write_file",
  "tool_display_name": "WRITE",
  "tool_input": {"file_path": "/tmp/cc-workspace/hello.txt", "content": "hi\n"}
}"#;
const WRITE_POST_LIVE: &str = r#"{
  "session_id": "cc-live-1",
  "transcript_path": "/tmp/cc/cc-live-1.jsonl",
  "cwd": "/tmp/cc-workspace",
  "hook_event_name": "PostToolUse",
  "permission_mode": "default",
  "tool_use_id": "call_write_1",
  "tool_name": "write_file",
  "tool_display_name": "WRITE",
  "tool_input": {"file_path": "/tmp/cc-workspace/hello.txt", "content": "hi\n"},
  "tool_response": "File created successfully at: /tmp/cc-workspace/hello.txt"
}"#;
const STOP_LIVE: &str = r#"{
  "session_id": "cc-live-1",
  "transcript_path": "/tmp/cc/cc-live-1.jsonl",
  "cwd": "/tmp/cc-workspace",
  "hook_event_name": "Stop",
  "permission_mode": "default",
  "stop_hook_active": false
}"#;

#[test]
fn command_code_pretooluse_gate_dialect() {
    let adapter = load_adapter();

    let event = adapter
        .parse_event(&make_input("PreToolUse", SHELL_PRE_LIVE))
        .expect("parse PreToolUse");
    assert_eq!(event.session_id, "cc-live-1");
    match event.lifecycle {
        AgentLifecycle::PreToolUse {
            tool_name, input, ..
        } => {
            // Canonical tool id, preserved verbatim (not the display name).
            assert_eq!(tool_name, "shell_command");
            assert_eq!(
                input.get("command").and_then(|v| v.as_str()),
                Some("printf ok")
            );
        }
        ref other => panic!("expected PreToolUse, got {other:?}"),
    }
    assert_eq!(event.status, NormalizedStatus::Running);
    assert_eq!(
        event.context.cwd.as_deref(),
        Some(std::path::Path::new("/tmp/cc-workspace"))
    );
    assert_eq!(
        event.flavor_text.as_deref(),
        Some("printf ok"),
        "PreToolUse flavor text reads tool_input.command"
    );
    assert_eq!(
        event
            .history_identity
            .expect("identity")
            .native_tool_call_id
            .as_deref(),
        Some("call_shell_1")
    );

    let deny = adapter.format_response(&PromptDecision::deny(Some("no rm -rf".to_string())));
    assert_eq!(
        deny,
        serde_json::json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": "no rm -rf",
        }})
    );

    let allow = adapter.format_response(&PromptDecision::allow());
    assert_eq!(
        allow,
        serde_json::json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "allow",
        }})
    );

    // The host has no ask verdict: an ask decision fails safe to deny.
    let ask = adapter.format_response(&PromptDecision::ask(Some("proceed?".to_string())));
    assert_eq!(
        ask["hookSpecificOutput"]["permissionDecision"],
        serde_json::json!("deny")
    );

    // PreToolUse also carries additionalContext; an omitted permissionDecision
    // permits the call, so context alone is a valid gate response.
    let with_context =
        adapter.format_response(&PromptDecision::allow().with_additional_context("policy note"));
    assert_eq!(
        with_context,
        serde_json::json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "additionalContext": "policy note",
        }})
    );
}

#[test]
fn command_code_posttooluse_observe_and_context_injection() {
    let adapter = load_adapter();

    let pre = adapter
        .parse_event(&make_input("PreToolUse", WRITE_PRE_LIVE))
        .expect("parse PreToolUse");
    let event = adapter
        .parse_event(&make_input("PostToolUse", WRITE_POST_LIVE))
        .expect("parse PostToolUse");
    match event.lifecycle {
        AgentLifecycle::PostToolUse {
            tool_name,
            output_preview,
        } => {
            assert_eq!(tool_name, "write_file");
            assert_eq!(
                output_preview.as_deref(),
                Some("File created successfully at: /tmp/cc-workspace/hello.txt")
            );
        }
        ref other => panic!("expected PostToolUse, got {other:?}"),
    }
    assert_eq!(event.status, NormalizedStatus::Running);
    assert_eq!(
        event.flavor_text.as_deref(),
        Some("File created successfully at: /tmp/cc-workspace/hello.txt")
    );
    // Pre and Post of one native call share `tool_use_id`, so the history
    // store merges them into a single tool entry.
    assert_eq!(
        event
            .history_identity
            .as_ref()
            .and_then(|id| id.native_tool_call_id.clone()),
        pre.history_identity
            .and_then(|id| id.native_tool_call_id)
    );

    // A shell call's string `tool_response` is the output preview too.
    let shell = adapter
        .parse_event(&make_input("PostToolUse", SHELL_POST_LIVE))
        .expect("parse shell PostToolUse");
    match shell.lifecycle {
        AgentLifecycle::PostToolUse {
            tool_name,
            output_preview,
        } => {
            assert_eq!(tool_name, "shell_command");
            assert_eq!(output_preview.as_deref(), Some("ok"));
        }
        ref other => panic!("expected PostToolUse, got {other:?}"),
    }

    // Observation events are advisory: no verdict, empty stdout.
    assert_eq!(
        adapter.format_response(&PromptDecision::allow()),
        serde_json::json!({})
    );

    // Command Code accepts additionalContext on PostToolUse, so a hook can
    // inject guidance for the next turn.
    let with_context =
        adapter.format_response(&PromptDecision::allow().with_additional_context("redact secrets"));
    assert_eq!(
        with_context,
        serde_json::json!({"hookSpecificOutput": {
            "hookEventName": "PostToolUse",
            "additionalContext": "redact secrets",
        }})
    );
}

#[test]
fn command_code_stop_continue_dialect() {
    let adapter = load_adapter();

    let event = adapter
        .parse_event(&make_input("Stop", STOP_LIVE))
        .expect("parse Stop");
    match event.lifecycle {
        AgentLifecycle::Stop { summary, success } => {
            // The native Stop payload carries no assistant text.
            assert_eq!(summary, None);
            assert!(success);
        }
        ref other => panic!("expected Stop, got {other:?}"),
    }
    assert_eq!(event.status, NormalizedStatus::Idle);

    let keep_going =
        adapter.format_response(&PromptDecision::deny(Some("keep going".to_string())));
    assert_eq!(
        keep_going,
        serde_json::json!({"decision": "block", "reason": "keep going"})
    );

    let done = adapter.format_response(&PromptDecision::allow());
    assert_eq!(done, serde_json::json!({}));
}

#[test]
fn command_code_sessionstart_context_injection() {
    let adapter = load_adapter();

    // Not emitted by `cmd -p`; documented payload shape (source: startup).
    let payload = r#"{
      "session_id": "cc-live-1",
      "transcript_path": "/tmp/cc/cc-live-1.jsonl",
      "cwd": "/tmp/cc-workspace",
      "hook_event_name": "SessionStart",
      "permission_mode": "default",
      "source": "startup"
    }"#;
    let event = adapter
        .parse_event(&make_input("SessionStart", payload))
        .expect("parse SessionStart");
    assert!(matches!(
        event.lifecycle,
        AgentLifecycle::SessionStart { .. }
    ));
    assert_eq!(event.status, NormalizedStatus::Idle);
    assert_eq!(event.flavor_text.as_deref(), Some("startup"));

    let with_context = adapter
        .format_response(&PromptDecision::allow().with_additional_context("Working tree is clean"));
    assert_eq!(
        with_context,
        serde_json::json!({"hookSpecificOutput": {
            "hookEventName": "SessionStart",
            "additionalContext": "Working tree is clean",
        }})
    );

    // SessionStart is non-blocking: there is no deny dialect, and a plain
    // allow emits nothing.
    assert_eq!(
        adapter.format_response(&PromptDecision::allow()),
        serde_json::json!({})
    );
}

#[test]
fn command_code_detection_and_registry_aliases() {
    // tool_display_name is unique to Command Code among the builtins, so a
    // hintless positional payload sniffs correctly (manual shim testing).
    let sniff = |payload: &str| {
        AdapterRegistry::detect_from_input(&RawHookInput {
            harness_hint: String::new(),
            event_hint: None,
            raw_payload: payload.to_string(),
            context: EventContext::default(),
            request_id: None,
            passthrough_env: Default::default(),
        })
        .map(|a| a.id().to_string())
    };
    assert_eq!(
        sniff(
            r#"{"session_id":"s","hook_event_name":"PreToolUse","tool_name":"shell_command","tool_display_name":"SHELL","tool_use_id":"t1","permission_mode":"default","tool_input":{}}"#
        )
        .as_deref(),
        Some("command-code")
    );

    for id in ["command-code", "commandcode", "command_code", "cmd"] {
        let reg = AdapterRegistry::get_versioned(id, None).expect("command-code registered");
        assert_eq!(reg.id(), "command-code");
        let event = reg
            .parse_event(&make_input("PreToolUse", SHELL_PRE_LIVE))
            .expect("registry parse PreToolUse");
        assert!(matches!(
            event.lifecycle,
            AgentLifecycle::PreToolUse { .. }
        ));
    }
}
