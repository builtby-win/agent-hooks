//! Auggie adapter: documentation-derived payloads
//! (https://docs.augmentcode.com/cli/hooks).
//!
//! No live Auggie run has confirmed these shapes; the manifest carries
//! `unverified: true` until one does. Auggie differs from Claude-shaped
//! harnesses in ways that matter here:
//! - `conversation_id` is the session id; `workspace_roots` is a fallback cwd.
//! - `PreToolUse` supports only `permissionDecision: "deny"`; an empty JSON
//!   object allows the tool call, and `ask` fails safe to deny.
//! - Only `PostToolUse` accepts `hookSpecificOutput.additionalContext`;
//!   `SessionStart` and `PromptSubmit` run in the background and ignore output.
//! - Hook `timeout` is in milliseconds, not seconds.

use agent_hooks_adapters::declarative::DeclarativeAdapter;
use agent_hooks_adapters::manifest::{AdapterManifest, SessionRefKind};
use agent_hooks_adapters::HarnessAdapter;
use agent_hooks_protocol::{
    AgentLifecycle, EventContext, NormalizedStatus, PromptDecision, RawHookInput,
};

const BUILTIN: &str = include_str!("../builtin/auggie/adapter.json");

fn make_input(event_hint: &str, payload: &str) -> RawHookInput {
    RawHookInput {
        harness_hint: "auggie".to_string(),
        event_hint: Some(event_hint.to_string()),
        raw_payload: payload.to_string(),
        context: EventContext::default(),
        request_id: None,
        passthrough_env: Default::default(),
    }
}

fn load_adapter() -> DeclarativeAdapter {
    let manifest = AdapterManifest::parse(BUILTIN).expect("builtin auggie adapter parses");
    assert_eq!(manifest.id, "auggie");
    DeclarativeAdapter::new(manifest, "v1".to_string()).expect("v1 exists")
}

#[test]
fn auggie_manifest_is_unverified_docs_only_with_agent_cli() {
    let manifest = AdapterManifest::parse(BUILTIN).expect("builtin auggie adapter parses");
    assert_eq!(manifest.id, "auggie");
    assert_eq!(manifest.display_name, "Auggie");
    assert_eq!(
        manifest.aliases,
        vec!["augment", "augment-cli", "augment-code", "augment_code"]
    );
    assert!(
        manifest.unverified,
        "auggie is docs-only until verified live"
    );
    let v1 = &manifest.versions["v1"];
    assert!(
        v1.verified_against.is_none(),
        "docs-only adapter must not claim a verified version"
    );

    let presence = manifest.presence.as_ref().expect("presence");
    assert_eq!(presence.paths, vec!["~/.augment"]);
    assert_eq!(presence.binaries, vec!["auggie"]);

    let cli = v1.agent_cli.as_ref().expect("agent_cli");
    assert_eq!(cli.executables, vec!["auggie"]);
    assert_eq!(
        cli.documentation,
        vec!["https://docs.augmentcode.com/cli/hooks"]
    );
    assert_eq!(
        cli.recipe_source,
        "auggie --help (Auggie 0.19.0); https://docs.augmentcode.com/cli/hooks"
    );
    let resume = cli.resume.as_ref().expect("resume recipe");
    assert_eq!(resume.argv, vec!["auggie", "--resume", "{session_ref}"]);
    assert_eq!(resume.session_ref, SessionRefKind::Id);
    assert_eq!(
        cli.start.as_ref().expect("start recipe").argv,
        vec!["auggie", "{prompt}"]
    );
    assert_eq!(
        cli.exec.as_ref().expect("exec recipe").argv,
        vec!["auggie", "--print", "{prompt}"]
    );
    assert_eq!(cli.model_args, vec!["--model", "{model}"]);
    assert!(
        cli.yolo_args.is_empty(),
        "Auggie has no single global yolo flag; only per-tool --permission"
    );

    // Hook timeouts are milliseconds: 10s default observe, 600s gate budget.
    let entry = &v1.install[0];
    let json = serde_json::to_value(entry).expect("install op serializes");
    assert_eq!(json["entry"]["timeout"], serde_json::json!(10000));
    assert_eq!(
        json["entry_overrides"]["PreToolUse"]["timeout"],
        serde_json::json!(600000)
    );
}

#[test]
fn auggie_parses_session_and_prompt_events() {
    let adapter = load_adapter();

    let session_start = adapter
        .parse_event(&make_input(
            "SessionStart",
            r#"{
              "hook_event_name": "SessionStart",
              "hook_type": "SessionStart",
              "conversation_id": "conv-xyz789",
              "workspace_roots": ["/Users/username/project"]
            }"#,
        ))
        .expect("parse SessionStart");
    assert_eq!(session_start.session_id, "conv-xyz789");
    assert!(matches!(
        session_start.lifecycle,
        AgentLifecycle::SessionStart { .. }
    ));
    assert_eq!(session_start.status, NormalizedStatus::Idle);
    assert_eq!(
        session_start.context.cwd.as_deref(),
        Some(std::path::Path::new("/Users/username/project")),
        "workspace_roots supplies cwd when cwd is absent"
    );

    let prompt_submit = adapter
        .parse_event(&make_input(
            "PromptSubmit",
            r#"{
              "hook_event_name": "PromptSubmit",
              "hook_type": "PromptSubmit",
              "conversation_id": "conv-xyz789",
              "cwd": "/Users/username/project",
              "workspace_roots": ["/Users/username/project"],
              "user_prompt": "Add error handling to the login function"
            }"#,
        ))
        .expect("parse PromptSubmit");
    match prompt_submit.lifecycle {
        AgentLifecycle::UserPromptSubmit { user_prompt } => {
            assert_eq!(
                user_prompt.as_deref(),
                Some("Add error handling to the login function")
            );
        }
        ref other => panic!("expected UserPromptSubmit, got {other:?}"),
    }
    assert_eq!(prompt_submit.status, NormalizedStatus::Running);
    assert_eq!(
        prompt_submit.context.cwd.as_deref(),
        Some(std::path::Path::new("/Users/username/project"))
    );

    let session_end = adapter
        .parse_event(&make_input(
            "SessionEnd",
            r#"{
              "hook_event_name": "SessionEnd",
              "hook_type": "SessionEnd",
              "conversation_id": "conv-xyz789",
              "workspace_roots": ["/Users/username/project"]
            }"#,
        ))
        .expect("parse SessionEnd");
    assert!(matches!(
        session_end.lifecycle,
        AgentLifecycle::SessionEnd { .. }
    ));
    assert_eq!(session_end.status, NormalizedStatus::Closed);
}

#[test]
fn auggie_parses_tool_events() {
    let adapter = load_adapter();

    let pre = adapter
        .parse_event(&make_input(
            "PreToolUse",
            r#"{
              "hook_event_name": "PreToolUse",
              "hook_type": "PreToolUse",
              "conversation_id": "conv-xyz789",
              "cwd": "/Users/username/project",
              "workspace_roots": ["/Users/username/project"],
              "tool_name": "bash",
              "tool_input": {"command": "git status"},
              "is_mcp_tool": false
            }"#,
        ))
        .expect("parse PreToolUse");
    assert_eq!(pre.session_id, "conv-xyz789");
    match pre.lifecycle {
        AgentLifecycle::PreToolUse {
            tool_name, input, ..
        } => {
            assert_eq!(tool_name, "bash");
            assert_eq!(
                input.get("command").and_then(|v| v.as_str()),
                Some("git status")
            );
        }
        ref other => panic!("expected PreToolUse, got {other:?}"),
    }
    assert_eq!(pre.status, NormalizedStatus::Running);

    let post_ok = adapter
        .parse_event(&make_input(
            "PostToolUse",
            r#"{
              "hook_event_name": "PostToolUse",
              "hook_type": "PostToolUse",
              "conversation_id": "conv-xyz789",
              "cwd": "/Users/username/project",
              "workspace_roots": ["/Users/username/project"],
              "tool_name": "bash",
              "tool_input": {"command": "cargo test"},
              "tool_output": "test result: ok. 12 passed",
              "tool_result": [{"type": "text", "text": "test result: ok. 12 passed"}],
              "tool_is_error": false,
              "is_mcp_tool": false
            }"#,
        ))
        .expect("parse PostToolUse success");
    match post_ok.lifecycle {
        AgentLifecycle::PostToolUse {
            tool_name,
            output_preview,
        } => {
            assert_eq!(tool_name, "bash");
            assert_eq!(
                output_preview.as_deref(),
                Some("test result: ok. 12 passed")
            );
        }
        ref other => panic!("expected PostToolUse, got {other:?}"),
    }
    assert_eq!(post_ok.status, NormalizedStatus::Running);

    let post_err = adapter
        .parse_event(&make_input(
            "PostToolUse",
            r#"{
              "hook_event_name": "PostToolUse",
              "conversation_id": "conv-xyz789",
              "workspace_roots": ["/Users/username/project"],
              "tool_name": "bash",
              "tool_input": {"command": "cargo test"},
              "tool_error": "error: could not compile",
              "tool_is_error": true,
              "is_mcp_tool": false
            }"#,
        ))
        .expect("parse PostToolUse error");
    match post_err.lifecycle {
        AgentLifecycle::PostToolUse {
            tool_name,
            output_preview,
        } => {
            assert_eq!(tool_name, "bash");
            assert_eq!(output_preview, None);
        }
        ref other => panic!("expected PostToolUse, got {other:?}"),
    }
    assert_eq!(
        post_err.flavor_text.as_deref(),
        Some("error: could not compile"),
        "PostToolUse flavor falls back to tool_error when tool_output is absent"
    );
}

#[test]
fn auggie_parses_stop_and_notification_events() {
    let adapter = load_adapter();

    let stop = adapter
        .parse_event(&make_input(
            "Stop",
            r#"{
              "hook_event_name": "Stop",
              "hook_type": "Stop",
              "conversation_id": "conv-xyz789",
              "workspace_roots": ["/Users/username/project"],
              "agent_stop_cause": "end_turn"
            }"#,
        ))
        .expect("parse Stop");
    match stop.lifecycle {
        AgentLifecycle::Stop { summary, success } => {
            assert_eq!(summary.as_deref(), Some("end_turn"));
            assert!(success);
        }
        ref other => panic!("expected Stop, got {other:?}"),
    }
    assert_eq!(stop.status, NormalizedStatus::Idle);

    let stop_with_conversation = adapter
        .parse_event(&make_input(
            "Stop",
            r#"{
              "hook_event_name": "Stop",
              "hook_type": "Stop",
              "conversation_id": "conv-xyz789",
              "workspace_roots": ["/Users/username/project"],
              "agent_stop_cause": "end_turn",
              "conversation": {
                "timestamp": "2025-01-15T10:30:00-08:00",
                "userPrompt": "Add error handling to the login function",
                "agentTextResponse": "I'll add comprehensive error handling..."
              }
            }"#,
        ))
        .expect("parse Stop with conversation");
    match stop_with_conversation.lifecycle {
        AgentLifecycle::Stop { summary, success } => {
            assert_eq!(
                summary.as_deref(),
                Some("I'll add comprehensive error handling...")
            );
            assert!(success);
        }
        ref other => panic!("expected Stop, got {other:?}"),
    }

    let notification = adapter
        .parse_event(&make_input(
            "Notification",
            r#"{
              "hook_event_name": "Notification",
              "hook_type": "Notification",
              "conversation_id": "conv-xyz789",
              "workspace_roots": ["/Users/username/project"],
              "notification_type": "warning",
              "notification_message": "Context window is almost full"
            }"#,
        ))
        .expect("parse Notification");
    match notification.lifecycle {
        AgentLifecycle::Notification {
            message,
            notification_type,
            title,
        } => {
            assert_eq!(message, "Context window is almost full");
            assert_eq!(notification_type.as_deref(), Some("warning"));
            assert_eq!(title, None);
        }
        ref other => panic!("expected Notification, got {other:?}"),
    }
    assert_eq!(notification.status, NormalizedStatus::Running);
}

#[test]
fn auggie_pretooluse_gate_dialect() {
    let adapter = load_adapter();
    adapter
        .parse_event(&make_input(
            "PreToolUse",
            r#"{
              "hook_event_name": "PreToolUse",
              "conversation_id": "conv-xyz789",
              "workspace_roots": ["/Users/username/project"],
              "tool_name": "bash",
              "tool_input": {"command": "rm -rf /tmp/build"}
            }"#,
        ))
        .expect("parse PreToolUse");

    // Auggie only implements permissionDecision: "deny"; empty JSON allows.
    let allow = adapter.format_response(&PromptDecision::allow());
    assert_eq!(allow, serde_json::json!({}));

    let deny = adapter.format_response(&PromptDecision::deny(Some("no rm -rf".to_string())));
    assert_eq!(
        deny,
        serde_json::json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": "no rm -rf",
        }})
    );

    // Ask is not implemented by the host: it fails safe to deny.
    let ask = adapter.format_response(&PromptDecision::ask(Some("proceed?".to_string())));
    assert_eq!(
        ask,
        serde_json::json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": "proceed?",
        }})
    );
}

#[test]
fn auggie_posttooluse_observe_and_context_injection() {
    let adapter = load_adapter();
    adapter
        .parse_event(&make_input(
            "PostToolUse",
            r#"{
              "hook_event_name": "PostToolUse",
              "conversation_id": "conv-xyz789",
              "workspace_roots": ["/Users/username/project"],
              "tool_name": "bash",
              "tool_input": {"command": "cargo test"},
              "tool_output": "test result: ok. 12 passed"
            }"#,
        ))
        .expect("parse PostToolUse");

    assert_eq!(
        adapter.format_response(&PromptDecision::allow()),
        serde_json::json!({})
    );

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
fn auggie_flavor_text_extraction() {
    let adapter = load_adapter();

    let prompt = adapter
        .parse_event(&make_input(
            "PromptSubmit",
            r#"{
              "hook_event_name": "PromptSubmit",
              "conversation_id": "conv-xyz789",
              "workspace_roots": ["/Users/username/project"],
              "user_prompt": "Refactor the auth middleware"
            }"#,
        ))
        .expect("parse PromptSubmit");
    assert_eq!(
        prompt.flavor_text.as_deref(),
        Some("Refactor the auth middleware")
    );

    let post_output = adapter
        .parse_event(&make_input(
            "PostToolUse",
            r#"{
              "hook_event_name": "PostToolUse",
              "conversation_id": "conv-xyz789",
              "workspace_roots": ["/Users/username/project"],
              "tool_name": "bash",
              "tool_input": {"command": "printf ok"},
              "tool_output": "ok",
              "tool_error": ""
            }"#,
        ))
        .expect("parse PostToolUse output");
    assert_eq!(post_output.flavor_text.as_deref(), Some("ok"));

    let post_error = adapter
        .parse_event(&make_input(
            "PostToolUse",
            r#"{
              "hook_event_name": "PostToolUse",
              "conversation_id": "conv-xyz789",
              "workspace_roots": ["/Users/username/project"],
              "tool_name": "bash",
              "tool_input": {"command": "false"},
              "tool_error": "exit code 1"
            }"#,
        ))
        .expect("parse PostToolUse error");
    assert_eq!(post_error.flavor_text.as_deref(), Some("exit code 1"));

    let stop_response = adapter
        .parse_event(&make_input(
            "Stop",
            r#"{
              "hook_event_name": "Stop",
              "conversation_id": "conv-xyz789",
              "workspace_roots": ["/Users/username/project"],
              "agent_stop_cause": "end_turn",
              "conversation": {
                "userPrompt": "Add error handling",
                "agentTextResponse": "Added try/catch around the login request."
              }
            }"#,
        ))
        .expect("parse Stop with response");
    assert_eq!(
        stop_response.flavor_text.as_deref(),
        Some("Added try/catch around the login request.")
    );

    let stop_cause = adapter
        .parse_event(&make_input(
            "Stop",
            r#"{
              "hook_event_name": "Stop",
              "conversation_id": "conv-xyz789",
              "workspace_roots": ["/Users/username/project"],
              "agent_stop_cause": "interrupted"
            }"#,
        ))
        .expect("parse Stop with cause");
    assert_eq!(stop_cause.flavor_text.as_deref(), Some("interrupted"));

    let notification = adapter
        .parse_event(&make_input(
            "Notification",
            r#"{
              "hook_event_name": "Notification",
              "conversation_id": "conv-xyz789",
              "workspace_roots": ["/Users/username/project"],
              "notification_type": "info",
              "notification_message": "Build finished"
            }"#,
        ))
        .expect("parse Notification");
    assert_eq!(notification.flavor_text.as_deref(), Some("Build finished"));
}
