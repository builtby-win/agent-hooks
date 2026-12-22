//! Crush adapter: docs-derived payloads (Charmbracelet Crush hooks reference).
//! No live Crush run has confirmed these shapes; the manifest carries
//! `unverified: true` until one does.

use agent_hooks_adapters::declarative::DeclarativeAdapter;
use agent_hooks_adapters::manifest::{AdapterManifest, EntryShape, InstallOp};
use agent_hooks_adapters::HarnessAdapter;
use agent_hooks_protocol::{
    AgentLifecycle, EventContext, NormalizedStatus, PromptDecision, RawHookInput,
};

const BUILTIN: &str = include_str!("../builtin/crush/adapter.json");

fn make_input(event_hint: &str, payload: &str) -> RawHookInput {
    RawHookInput {
        harness_hint: "crush".to_string(),
        event_hint: Some(event_hint.to_string()),
        raw_payload: payload.to_string(),
        context: EventContext::default(),
        request_id: None,
        passthrough_env: Default::default(),
    }
}

fn load_adapter() -> DeclarativeAdapter {
    let manifest = AdapterManifest::parse(BUILTIN).expect("builtin crush adapter.json parses");
    assert_eq!(manifest.id, "crush");
    assert!(
        manifest.unverified,
        "crush is docs-only until a live run confirms it"
    );
    DeclarativeAdapter::new(manifest, "v1".to_string()).expect("v1 exists")
}

fn common(event: &str) -> String {
    format!(
        r#"{{"event":"{event}","hook_event_name":"{event}","session_id":"313909e","cwd":"/home/user/project""#
    )
}

#[test]
fn crush_manifest_install_uses_supported_hook_config_fields() {
    let manifest = AdapterManifest::parse(BUILTIN).expect("parses");
    let vs = &manifest.versions["v1"];
    assert!(vs.verified_against.is_none());

    let Some((entry, overrides)) = vs.install.iter().find_map(|op| match op {
        InstallOp::JsonHooks {
            paths,
            entry_shape,
            root,
            entry,
            entry_overrides,
            ..
        } => {
            assert_eq!(
                paths,
                &vec![
                    "~/.config/crush/crush.json".to_string(),
                    ".crush.json".to_string(),
                    "crush.json".to_string()
                ]
            );
            assert_eq!(root, "hooks.{event}");
            assert_eq!(entry_shape, &EntryShape::Flat);
            Some((entry, entry_overrides))
        }
        _ => None,
    }) else {
        panic!("crush installs via json_hooks");
    };

    // Crush's HookConfig rejects unknown fields (additionalProperties: false);
    // only name, matcher, command, timeout, and on_error are allowed.
    assert!(
        entry.get("type").is_none(),
        "HookConfig does not accept a type field: {entry}"
    );
    assert_eq!(entry["name"].as_str(), Some("agent-hooks"));
    assert_eq!(
        entry["command"].as_str(),
        Some("agent-hooks hook crush --event {event}")
    );
    assert_eq!(entry["timeout"].as_u64(), Some(30));
    assert_eq!(overrides["PreToolUse"]["timeout"].as_u64(), Some(600));
    assert_eq!(overrides["PreCompact"]["timeout"].as_u64(), Some(600));
}

#[test]
fn crush_manifest_parses_all_documented_events() {
    let adapter = load_adapter();

    let session_start = parse(
        &adapter,
        "SessionStart",
        &format!(r#"{},"source":"startup"}}"#, common("SessionStart")),
    );
    assert!(matches!(
        session_start.lifecycle,
        AgentLifecycle::SessionStart { .. }
    ));
    assert_eq!(session_start.session_id, "313909e");
    assert_eq!(
        session_start.context.cwd.as_deref(),
        Some(std::path::Path::new("/home/user/project"))
    );
    assert_eq!(session_start.status, NormalizedStatus::Idle);

    let turn_start = parse(
        &adapter,
        "TurnStart",
        &format!("{}}}", common("TurnStart")),
    );
    assert!(matches!(
        turn_start.lifecycle,
        AgentLifecycle::TurnStart { .. }
    ));
    assert_eq!(turn_start.status, NormalizedStatus::Running);

    let pre = parse(
        &adapter,
        "PreToolUse",
        &format!(
            r#"{},"tool_name":"bash","tool_input":{{"command":"npm test"}},"tool_use_id":"call_01"}}"#,
            common("PreToolUse")
        ),
    );
    match pre.lifecycle {
        AgentLifecycle::PreToolUse {
            tool_name, input, ..
        } => {
            assert_eq!(tool_name, "bash");
            assert_eq!(
                input.get("command").and_then(|v| v.as_str()),
                Some("npm test")
            );
        }
        ref other => panic!("expected PreToolUse, got {other:?}"),
    }
    assert_eq!(
        pre.history_identity
            .as_ref()
            .and_then(|id| id.native_tool_call_id.as_deref()),
        Some("call_01")
    );

    let post = parse(
        &adapter,
        "PostToolUse",
        &format!(
            r#"{},"tool_name":"bash","tool_input":{{"command":"npm test"}},"tool_use_id":"call_01","tool_response":"PASS"}}"#,
            common("PostToolUse")
        ),
    );
    match post.lifecycle {
        AgentLifecycle::PostToolUse {
            tool_name,
            output_preview,
        } => {
            assert_eq!(tool_name, "bash");
            assert_eq!(output_preview.as_deref(), Some("PASS"));
        }
        ref other => panic!("expected PostToolUse, got {other:?}"),
    }
    assert_eq!(post.flavor_text.as_deref(), Some("PASS"));

    let post_failure = parse(
        &adapter,
        "PostToolUseFailure",
        &format!(
            r#"{},"tool_name":"bash","tool_input":{{"command":"npm test"}},"tool_use_id":"call_02","error":"exit status 1"}}"#,
            common("PostToolUseFailure")
        ),
    );
    match post_failure.lifecycle {
        AgentLifecycle::PostToolUseFailure { tool_name, error } => {
            assert_eq!(tool_name, "bash");
            assert_eq!(error, "exit status 1");
        }
        ref other => panic!("expected PostToolUseFailure, got {other:?}"),
    }
    assert_eq!(post_failure.flavor_text.as_deref(), Some("exit status 1"));

    let permission_request = parse(
        &adapter,
        "PermissionRequest",
        &format!(
            r#"{},"tool_name":"bash","tool_input":{{"command":"rm -rf /"}},"tool_use_id":"call_03"}}"#,
            common("PermissionRequest")
        ),
    );
    match permission_request.lifecycle {
        AgentLifecycle::PermissionRequest { prompt } => {
            assert_eq!(prompt.tool_name.as_deref(), Some("bash"));
        }
        ref other => panic!("expected PermissionRequest, got {other:?}"),
    }

    let permission_result = parse(
        &adapter,
        "PermissionResult",
        &format!(
            r#"{},"tool_name":"bash","tool_input":{{"command":"rm -rf /"}},"tool_use_id":"call_03","decision":"granted"}}"#,
            common("PermissionResult")
        ),
    );
    match permission_result.lifecycle {
        AgentLifecycle::Notification { message, .. } => {
            assert_eq!(message, "granted");
        }
        ref other => panic!("expected Notification, got {other:?}"),
    }
    assert_eq!(permission_result.flavor_text.as_deref(), Some("granted"));

    let turn_end = parse(
        &adapter,
        "TurnEnd",
        &format!(
            r#"{},"last_assistant_message":"Here's what I found..."}}"#,
            common("TurnEnd")
        ),
    );
    match turn_end.lifecycle {
        AgentLifecycle::TurnEnd {
            assistant_message, ..
        } => {
            assert_eq!(
                assistant_message.as_deref(),
                Some("Here's what I found...")
            );
        }
        ref other => panic!("expected TurnEnd, got {other:?}"),
    }
    assert_eq!(
        turn_end.flavor_text.as_deref(),
        Some("Here's what I found...")
    );

    let stop_failure = parse(
        &adapter,
        "StopFailure",
        &format!(
            r#"{},"error":"Rate limit reached"}}"#,
            common("StopFailure")
        ),
    );
    match stop_failure.lifecycle {
        AgentLifecycle::StopFailure { error } => {
            assert_eq!(error, "Rate limit reached");
        }
        ref other => panic!("expected StopFailure, got {other:?}"),
    }
    assert_eq!(stop_failure.flavor_text.as_deref(), Some("Rate limit reached"));

    let interrupt = parse(
        &adapter,
        "Interrupt",
        &format!("{}}}", common("Interrupt")),
    );
    assert!(matches!(interrupt.lifecycle, AgentLifecycle::Interrupt));

    let pre_compact = parse(
        &adapter,
        "PreCompact",
        &format!(r#"{},"trigger":"auto"}}"#, common("PreCompact")),
    );
    match pre_compact.lifecycle {
        AgentLifecycle::PreCompact { trigger } => {
            assert_eq!(trigger.as_deref(), Some("auto"));
        }
        ref other => panic!("expected PreCompact, got {other:?}"),
    }

    let post_compact = parse(
        &adapter,
        "PostCompact",
        &format!(r#"{},"trigger":"manual"}}"#, common("PostCompact")),
    );
    match post_compact.lifecycle {
        AgentLifecycle::PostCompact { trigger } => {
            assert_eq!(trigger.as_deref(), Some("manual"));
        }
        ref other => panic!("expected PostCompact, got {other:?}"),
    }

    let session_end = parse(
        &adapter,
        "SessionEnd",
        &format!(r#"{},"reason":"exit"}}"#, common("SessionEnd")),
    );
    assert!(matches!(
        session_end.lifecycle,
        AgentLifecycle::SessionEnd { .. }
    ));
    assert_eq!(session_end.flavor_text.as_deref(), Some("exit"));
    assert_eq!(session_end.status, NormalizedStatus::Closed);
}

fn parse(adapter: &DeclarativeAdapter, event: &str, payload: &str) -> agent_hooks_protocol::AgentEvent {
    adapter
        .parse_event(&make_input(event, payload))
        .unwrap_or_else(|e| panic!("parse {event}: {e}"))
}

#[test]
fn crush_manifest_pretooluse_gate_dialect() {
    let adapter = load_adapter();
    parse(
        &adapter,
        "PreToolUse",
        &format!(
            r#"{},"tool_name":"bash","tool_input":{{"command":"npm test"}},"tool_use_id":"call_01"}}"#,
            common("PreToolUse")
        ),
    );

    assert_eq!(
        adapter.format_response(&PromptDecision::allow()),
        serde_json::json!({"decision": "allow"})
    );
    assert_eq!(
        adapter.format_response(&PromptDecision::deny(Some("need approval".to_string()))),
        serde_json::json!({"decision": "deny", "reason": "need approval"})
    );
    assert_eq!(
        adapter.format_response(&PromptDecision::deny(None)),
        serde_json::json!({"decision": "deny"})
    );
    // Defer = no opinion: Crush's own permission prompt still runs.
    assert_eq!(
        adapter.format_response(&PromptDecision::defer()),
        serde_json::json!({})
    );
    // Ask is not supported by PreToolUse (verdicts: allow/deny) and degrades
    // to a deny carrying the reason.
    assert_eq!(
        adapter.format_response(&PromptDecision::ask(Some("sure?".to_string()))),
        serde_json::json!({"decision": "deny", "reason": "sure?"})
    );
}

#[test]
fn crush_manifest_precompact_gate_dialect() {
    let adapter = load_adapter();
    parse(
        &adapter,
        "PreCompact",
        &format!(r#"{},"trigger":"auto"}}"#, common("PreCompact")),
    );

    assert_eq!(
        adapter.format_response(&PromptDecision::allow()),
        serde_json::json!({"decision": "allow"})
    );
    assert_eq!(
        adapter.format_response(&PromptDecision::deny(Some("keep context".to_string()))),
        serde_json::json!({"decision": "deny", "reason": "keep context"})
    );
    assert_eq!(
        adapter.format_response(&PromptDecision::defer()),
        serde_json::json!({})
    );
}

#[test]
fn crush_manifest_observe_and_inject_dialect() {
    let adapter = load_adapter();
    parse(
        &adapter,
        "PostToolUse",
        &format!(
            r#"{},"tool_name":"bash","tool_input":{{"command":"npm test"}},"tool_use_id":"call_01","tool_response":"ok"}}"#,
            common("PostToolUse")
        ),
    );

    // Observe events ignore control fields and print the empty envelope.
    assert_eq!(
        adapter.format_response(&PromptDecision::allow()),
        serde_json::json!({})
    );
    assert_eq!(
        adapter.format_response(&PromptDecision::deny(Some("ignored".to_string()))),
        serde_json::json!({})
    );

    // Model context rides the common envelope's `context` field.
    assert_eq!(
        adapter.format_response(
            &PromptDecision::defer().with_additional_context("remember to run gofumpt")
        ),
        serde_json::json!({"context": "remember to run gofumpt"})
    );

    parse(
        &adapter,
        "TurnStart",
        &format!("{}}}", common("TurnStart")),
    );
    assert_eq!(
        adapter.format_response(
            &PromptDecision::defer().with_additional_context("workspace: /home/user/project")
        ),
        serde_json::json!({"context": "workspace: /home/user/project"})
    );
}
