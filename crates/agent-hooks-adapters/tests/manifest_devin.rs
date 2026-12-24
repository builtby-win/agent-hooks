//! Devin CLI adapter (docs-only until live-verified).
//!
//! Payload shapes and response dialects come from the published Devin CLI
//! hooks contract:
//! - https://docs.devin.ai/cli/extensibility/hooks/overview
//! - https://docs.devin.ai/cli/extensibility/hooks/lifecycle-hooks
//!
//! Devin uses a flat `decision: "approve" | "block"` dialect and
//! `hookSpecificOutput.additionalContext` for context injection. Tool calls
//! carry `tool_name`, `tool_input`, and a `tool_response` object with
//! `success`, `output`, and `error`. Every payload carries `session_id` plus
//! a per-turn `prompt_id`.

use agent_hooks_adapters::declarative::DeclarativeAdapter;
use agent_hooks_adapters::manifest::AdapterManifest;
use agent_hooks_adapters::HarnessAdapter;
use agent_hooks_protocol::{
    AgentLifecycle, EventContext, PromptDecision, PromptKind, RawHookInput,
};

const BUILTIN: &str = include_str!("../builtin/devin/adapter.json");

fn make_input(event_hint: &str, payload: &str) -> RawHookInput {
    RawHookInput {
        harness_hint: "devin".to_string(),
        event_hint: Some(event_hint.to_string()),
        raw_payload: payload.to_string(),
        context: EventContext::default(),
        request_id: None,
        passthrough_env: Default::default(),
    }
}

fn load_adapter() -> DeclarativeAdapter {
    let manifest = AdapterManifest::parse(BUILTIN).expect("builtin devin adapter parses");
    assert_eq!(manifest.id, "devin");
    assert!(
        manifest.unverified,
        "devin is docs-only until live-verified"
    );
    assert!(
        manifest.versions["v1"].verified_against.is_none(),
        "docs-only adapter must not claim verified_against"
    );
    DeclarativeAdapter::new(manifest, "v1".to_string()).expect("v1 exists")
}

#[test]
fn devin_manifest_recipes_are_documented_commands() {
    let manifest = AdapterManifest::parse(BUILTIN).expect("parse manifest");
    assert_eq!(manifest.display_name, "Devin CLI");
    let vs = &manifest.versions["v1"];
    let cli = vs.agent_cli.as_ref().expect("agent_cli present");

    assert_eq!(cli.executables, vec!["devin"]);
    assert_eq!(
        cli.recipe_source,
        "https://docs.devin.ai/cli/essential-commands"
    );
    assert_eq!(
        cli.documentation,
        vec![
            "https://docs.devin.ai/cli/extensibility/hooks/overview",
            "https://docs.devin.ai/cli/essential-commands",
        ]
    );
    let start = cli.start.as_ref().expect("start recipe");
    assert_eq!(
        start.argv.iter().map(String::as_str).collect::<Vec<_>>(),
        vec!["devin", "--", "{prompt}"]
    );
    let exec = cli.exec.as_ref().expect("exec recipe");
    assert_eq!(
        exec.argv.iter().map(String::as_str).collect::<Vec<_>>(),
        vec!["devin", "-p", "{prompt}"]
    );
    // Unverified recipes must not pretend to know flags not in the docs.
    assert!(cli.resume.is_none());
    assert!(cli.models.is_none());
    assert!(cli.model_args.is_empty());
    assert!(cli.yolo_args.is_empty());
}

#[test]
fn devin_parses_all_documented_lifecycle_events() {
    let adapter = load_adapter();

    // SessionStart: no prompt_id before the first user prompt.
    let start = adapter
        .parse_event(&make_input(
            "SessionStart",
            r#"{"hook_event_name":"SessionStart","session_id":"dev-1","source":"startup"}"#,
        ))
        .expect("parse SessionStart");
    assert_eq!(start.session_id, "dev-1");
    assert!(matches!(
        start.lifecycle,
        AgentLifecycle::SessionStart { .. }
    ));

    // SessionTitle carries the generated title and the prompt it came from.
    let title = adapter
        .parse_event(&make_input(
            "SessionTitle",
            r#"{"hook_event_name":"SessionTitle","session_id":"dev-1","title":"Fix empty summary","prompt":"fix ticket 59281: the summary is empty"}"#,
        ))
        .expect("parse SessionTitle");
    assert_eq!(title.session_title.as_deref(), Some("Fix empty summary"));
    assert_eq!(title.flavor_text.as_deref(), Some("Fix empty summary"));
    match title.lifecycle {
        AgentLifecycle::Notification { message, title, .. } => {
            assert_eq!(message, "Fix empty summary");
            assert_eq!(title.as_deref(), Some("Fix empty summary"));
        }
        ref other => panic!("expected Notification, got {other:?}"),
    }

    // UserPromptSubmit extracts the prompt and its flavor text.
    let prompt = adapter
        .parse_event(&make_input(
            "UserPromptSubmit",
            r#"{"hook_event_name":"UserPromptSubmit","session_id":"dev-1","prompt_id":"p-1","prompt":"run the tests"}"#,
        ))
        .expect("parse UserPromptSubmit");
    match prompt.lifecycle {
        AgentLifecycle::UserPromptSubmit { user_prompt } => {
            assert_eq!(user_prompt.as_deref(), Some("run the tests"));
        }
        ref other => panic!("expected UserPromptSubmit, got {other:?}"),
    }
    assert_eq!(prompt.flavor_text.as_deref(), Some("run the tests"));

    // PreToolUse carries tool_name + tool_input.
    let pre = adapter
        .parse_event(&make_input(
            "PreToolUse",
            r#"{"hook_event_name":"PreToolUse","session_id":"dev-1","prompt_id":"p-1","tool_name":"exec","tool_input":{"command":"rm -rf /"}}"#,
        ))
        .expect("parse PreToolUse");
    match pre.lifecycle {
        AgentLifecycle::PreToolUse {
            tool_name, input, ..
        } => {
            assert_eq!(tool_name, "exec");
            assert_eq!(
                input.get("command").and_then(|v| v.as_str()),
                Some("rm -rf /")
            );
        }
        ref other => panic!("expected PreToolUse, got {other:?}"),
    }

    // PostToolUse reads nested tool_response.output.
    let post = adapter
        .parse_event(&make_input(
            "PostToolUse",
            r#"{"hook_event_name":"PostToolUse","session_id":"dev-1","prompt_id":"p-1","tool_name":"exec","tool_input":{"command":"printf ok"},"tool_response":{"success":true,"output":"ok","error":null}}"#,
        ))
        .expect("parse PostToolUse");
    match post.lifecycle {
        AgentLifecycle::PostToolUse {
            tool_name,
            output_preview,
        } => {
            assert_eq!(tool_name, "exec");
            assert_eq!(output_preview.as_deref(), Some("ok"));
        }
        ref other => panic!("expected PostToolUse, got {other:?}"),
    }
    assert_eq!(post.flavor_text.as_deref(), Some("ok"));

    // PostToolUse falls back to tool_response.error for flavor text when
    // output is empty.
    let post_err = adapter
        .parse_event(&make_input(
            "PostToolUse",
            r#"{"hook_event_name":"PostToolUse","session_id":"dev-1","prompt_id":"p-1","tool_name":"exec","tool_input":{"command":"false"},"tool_response":{"success":false,"output":"","error":"boom"}}"#,
        ))
        .expect("parse failing PostToolUse");
    assert_eq!(post_err.flavor_text.as_deref(), Some("boom"));

    // PermissionRequest surfaces the tool asking for approval.
    let perm = adapter
        .parse_event(&make_input(
            "PermissionRequest",
            r#"{"hook_event_name":"PermissionRequest","session_id":"dev-1","prompt_id":"p-1","tool_name":"exec","tool_input":{"command":"git status"}}"#,
        ))
        .expect("parse PermissionRequest");
    match perm.lifecycle {
        AgentLifecycle::PermissionRequest { prompt } => {
            assert_eq!(prompt.kind, PromptKind::Permission);
            assert_eq!(prompt.tool_name.as_deref(), Some("exec"));
        }
        ref other => panic!("expected PermissionRequest, got {other:?}"),
    }

    // Stop carries stop_hook_active and no assistant summary.
    let stop = adapter
        .parse_event(&make_input(
            "Stop",
            r#"{"hook_event_name":"Stop","session_id":"dev-1","prompt_id":"p-1","stop_hook_active":false}"#,
        ))
        .expect("parse Stop");
    match stop.lifecycle {
        AgentLifecycle::Stop { summary, success } => {
            assert_eq!(summary, None);
            assert!(success);
        }
        ref other => panic!("expected Stop, got {other:?}"),
    }

    // PreCompact carries context usage counters.
    let pre_compact = adapter
        .parse_event(&make_input(
            "PreCompact",
            r#"{"hook_event_name":"PreCompact","session_id":"dev-1","prompt_id":"p-1","context_usage_percent":82.5,"context_tokens":165000,"context_window_size":200000}"#,
        ))
        .expect("parse PreCompact");
    match pre_compact.lifecycle {
        AgentLifecycle::PreCompact { trigger } => assert_eq!(trigger, None),
        ref other => panic!("expected PreCompact, got {other:?}"),
    }

    // PostCompaction maps to PostCompact and carries the compaction summary.
    let post_compact = adapter
        .parse_event(&make_input(
            "PostCompaction",
            r#"{"hook_event_name":"PostCompaction","session_id":"dev-1","prompt_id":"p-1","summary":"Compacted summary"}"#,
        ))
        .expect("parse PostCompaction");
    match post_compact.lifecycle {
        AgentLifecycle::PostCompact { trigger } => {
            assert_eq!(trigger.as_deref(), Some("Compacted summary"));
        }
        ref other => panic!("expected PostCompact, got {other:?}"),
    }
    assert_eq!(
        post_compact.flavor_text.as_deref(),
        Some("Compacted summary")
    );

    // SessionEnd carries the end reason.
    let end = adapter
        .parse_event(&make_input(
            "SessionEnd",
            r#"{"hook_event_name":"SessionEnd","session_id":"dev-1","reason":"user_exit"}"#,
        ))
        .expect("parse SessionEnd");
    assert!(matches!(
        end.lifecycle,
        AgentLifecycle::SessionEnd { exit_code: None }
    ));
    assert_eq!(end.flavor_text.as_deref(), Some("user_exit"));
}

#[test]
fn devin_gate_responses_allow_deny_defer_and_ask_fallback() {
    let adapter = load_adapter();

    let pre_payload = r#"{"hook_event_name":"PreToolUse","session_id":"dev-1","prompt_id":"p-1","tool_name":"exec","tool_input":{"command":"rm -rf /"}}"#;

    for event_name in ["PreToolUse", "PermissionRequest"] {
        let _ = adapter
            .parse_event(&make_input(event_name, pre_payload))
            .expect("parse gate event");

        assert_eq!(
            adapter.format_response(&PromptDecision::allow()),
            serde_json::json!({"decision": "approve"}),
            "{event_name} allow"
        );
        assert_eq!(
            adapter.format_response(&PromptDecision::deny(Some("blocked by policy".to_string()))),
            serde_json::json!({"decision": "block", "reason": "blocked by policy"}),
            "{event_name} deny"
        );
        assert_eq!(
            adapter.format_response(&PromptDecision::defer()),
            serde_json::json!({}),
            "{event_name} defer emits no output"
        );
        // Devin has no ask verdict; ask degrades to block.
        assert_eq!(
            adapter.format_response(&PromptDecision::ask(Some("proceed?".to_string()))),
            serde_json::json!({"decision": "block", "reason": "proceed?"}),
            "{event_name} ask degrades to deny"
        );
    }

    let _ = adapter
        .parse_event(&make_input(
            "UserPromptSubmit",
            r#"{"hook_event_name":"UserPromptSubmit","session_id":"dev-1","prompt_id":"p-1","prompt":"hi"}"#,
        ))
        .expect("parse UserPromptSubmit");
    assert_eq!(
        adapter.format_response(&PromptDecision::allow()),
        serde_json::json!({"decision": "approve"})
    );
    assert_eq!(
        adapter.format_response(&PromptDecision::deny(Some("not allowed".to_string()))),
        serde_json::json!({"decision": "block", "reason": "not allowed"})
    );
    assert_eq!(
        adapter.format_response(&PromptDecision::defer()),
        serde_json::json!({})
    );
}

#[test]
fn devin_stop_continue_dialect() {
    let adapter = load_adapter();

    let _ = adapter
        .parse_event(&make_input(
            "Stop",
            r#"{"hook_event_name":"Stop","session_id":"dev-1","prompt_id":"p-1","stop_hook_active":false}"#,
        ))
        .expect("parse Stop");

    assert_eq!(
        adapter.format_response(&PromptDecision::deny(Some(
            "Please run the test suite before stopping.".to_string()
        ))),
        serde_json::json!({"decision": "block", "reason": "Please run the test suite before stopping."})
    );
    assert_eq!(
        adapter.format_response(&PromptDecision::allow()),
        serde_json::json!({})
    );
}

#[test]
fn devin_injects_context_on_supported_events() {
    let adapter = load_adapter();

    let events = [
        (
            "SessionStart",
            r#"{"hook_event_name":"SessionStart","session_id":"dev-1","source":"startup"}"#,
        ),
        (
            "UserPromptSubmit",
            r#"{"hook_event_name":"UserPromptSubmit","session_id":"dev-1","prompt_id":"p-1","prompt":"hi"}"#,
        ),
        (
            "PostToolUse",
            r#"{"hook_event_name":"PostToolUse","session_id":"dev-1","prompt_id":"p-1","tool_name":"exec","tool_input":{"command":"ls"},"tool_response":{"success":true,"output":"ok","error":null}}"#,
        ),
    ];

    for (event_name, payload) in events {
        let _ = adapter
            .parse_event(&make_input(event_name, payload))
            .expect("parse inject target");
        let response = adapter
            .format_response(&PromptDecision::allow().with_additional_context("policy note"));
        assert_eq!(
            response,
            serde_json::json!({"hookSpecificOutput": {
                "hookEventName": event_name,
                "additionalContext": "policy note",
            }}),
            "{event_name} injects additionalContext"
        );
    }
}
