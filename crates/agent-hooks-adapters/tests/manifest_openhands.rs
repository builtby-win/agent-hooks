//! OpenHands adapter: docs-derived payloads (OpenHands hooks documentation).
//! No live OpenHands run has confirmed these shapes; the manifest carries
//! `unverified: true` until one does.

use agent_hooks_adapters::declarative::DeclarativeAdapter;
use agent_hooks_adapters::manifest::{AdapterManifest, EntryShape, InstallOp};
use agent_hooks_adapters::HarnessAdapter;
use agent_hooks_protocol::{
    AgentLifecycle, EventContext, NormalizedStatus, PromptDecision, RawHookInput,
};

const BUILTIN: &str = include_str!("../builtin/openhands/adapter.json");

fn make_input(event_hint: &str, payload: &str) -> RawHookInput {
    RawHookInput {
        harness_hint: "openhands".to_string(),
        event_hint: Some(event_hint.to_string()),
        raw_payload: payload.to_string(),
        context: EventContext::default(),
        request_id: None,
        passthrough_env: Default::default(),
    }
}

fn load_adapter() -> DeclarativeAdapter {
    let manifest = AdapterManifest::parse(BUILTIN).expect("builtin openhands adapter.json parses");
    assert_eq!(manifest.id, "openhands");
    assert!(
        manifest.unverified,
        "openhands is docs-only until a live run confirms it"
    );
    DeclarativeAdapter::new(manifest, "v1".to_string()).expect("v1 exists")
}

#[test]
fn openhands_manifest_parses_unverified() {
    let manifest = AdapterManifest::parse(BUILTIN).expect("openhands manifest parses");
    assert_eq!(manifest.id, "openhands");
    assert_eq!(manifest.display_name, "OpenHands");
    assert_eq!(
        manifest.aliases,
        vec!["openhands-cli", "openhands_cli", "open-hands"]
    );
    assert!(manifest.unverified);
    let version = manifest
        .get_version("v1")
        .expect("default version v1 exists");
    assert!(version.verified_against.is_none());
}

#[test]
fn openhands_manifest_parses_documented_events() {
    let adapter = load_adapter();

    let start = adapter
        .parse_event(&make_input(
            "SessionStart",
            r#"{"event_type": "SessionStart", "session_id": "oh-1", "working_dir": "/workspace"}"#,
        ))
        .expect("parse SessionStart");
    assert_eq!(start.session_id, "oh-1");
    assert!(matches!(
        start.lifecycle,
        AgentLifecycle::SessionStart { .. }
    ));
    assert_eq!(start.status, NormalizedStatus::Idle);

    let prompt = adapter
        .parse_event(&make_input(
            "UserPromptSubmit",
            r#"{"event_type": "UserPromptSubmit", "session_id": "oh-1", "working_dir": "/workspace", "message": "fix the build"}"#,
        ))
        .expect("parse UserPromptSubmit");
    match prompt.lifecycle {
        AgentLifecycle::UserPromptSubmit { user_prompt } => {
            assert_eq!(user_prompt.as_deref(), Some("fix the build"));
        }
        ref other => panic!("expected UserPromptSubmit, got {other:?}"),
    }
    assert_eq!(prompt.flavor_text.as_deref(), Some("fix the build"));

    let pre = adapter
        .parse_event(&make_input(
            "PreToolUse",
            r#"{"event_type": "PreToolUse", "session_id": "oh-1", "working_dir": "/workspace", "tool_name": "terminal", "tool_input": {"command": "rm -rf /tmp/data"}}"#,
        ))
        .expect("parse PreToolUse");
    assert_eq!(
        pre.context.cwd.as_deref(),
        Some(std::path::Path::new("/workspace"))
    );
    assert_eq!(pre.status, NormalizedStatus::Running);
    match pre.lifecycle {
        AgentLifecycle::PreToolUse {
            tool_name, input, ..
        } => {
            assert_eq!(tool_name, "terminal");
            assert_eq!(
                input.get("command").and_then(|v| v.as_str()),
                Some("rm -rf /tmp/data")
            );
        }
        ref other => panic!("expected PreToolUse, got {other:?}"),
    }

    let post = adapter
        .parse_event(&make_input(
            "PostToolUse",
            r#"{"event_type": "PostToolUse", "session_id": "oh-1", "working_dir": "/workspace", "tool_name": "terminal", "tool_response": "ok"}"#,
        ))
        .expect("parse PostToolUse");
    match post.lifecycle {
        AgentLifecycle::PostToolUse {
            tool_name,
            output_preview,
        } => {
            assert_eq!(tool_name, "terminal");
            assert_eq!(output_preview.as_deref(), Some("ok"));
        }
        ref other => panic!("expected PostToolUse, got {other:?}"),
    }
    assert_eq!(post.flavor_text.as_deref(), Some("ok"));
    assert_eq!(post.status, NormalizedStatus::Running);

    let stop = adapter
        .parse_event(&make_input(
            "Stop",
            r#"{"event_type": "Stop", "session_id": "oh-1", "working_dir": "/workspace", "reason": "lint failed"}"#,
        ))
        .expect("parse Stop");
    match stop.lifecycle {
        AgentLifecycle::Stop { summary, success } => {
            assert_eq!(summary.as_deref(), Some("lint failed"));
            assert!(success);
        }
        ref other => panic!("expected Stop, got {other:?}"),
    }
    assert_eq!(stop.flavor_text.as_deref(), Some("lint failed"));
    assert_eq!(stop.status, NormalizedStatus::Idle);

    let end = adapter
        .parse_event(&make_input(
            "SessionEnd",
            r#"{"event_type": "SessionEnd", "session_id": "oh-1", "working_dir": "/workspace"}"#,
        ))
        .expect("parse SessionEnd");
    assert!(matches!(end.lifecycle, AgentLifecycle::SessionEnd { .. }));
    assert_eq!(end.status, NormalizedStatus::Closed);

    // Snake_case event keys are accepted as normalize-only aliases so a
    // payload/hint using OpenHands' snake_case spelling parses cleanly.
    let snake = adapter
        .parse_event(&make_input(
            "pre_tool_use",
            r#"{"event_type": "pre_tool_use", "session_id": "oh-2", "working_dir": "/workspace", "tool_name": "terminal", "tool_input": {"command": "ls"}}"#,
        ))
        .expect("parse snake_case pre_tool_use alias");
    assert_eq!(
        snake.context.cwd.as_deref(),
        Some(std::path::Path::new("/workspace"))
    );
    match snake.lifecycle {
        AgentLifecycle::PreToolUse { tool_name, .. } => assert_eq!(tool_name, "terminal"),
        ref other => panic!("expected PreToolUse from alias, got {other:?}"),
    }
}

#[test]
fn openhands_manifest_installs_only_pascal_case_events() {
    let manifest = AdapterManifest::parse(BUILTIN).expect("parses");
    let vs = manifest.get_version("v1").expect("v1 exists");

    let installed: Vec<&String> = vs
        .events
        .iter()
        .filter(|(_, spec)| spec.install)
        .map(|(name, _)| name)
        .collect();
    assert_eq!(
        installed,
        vec![
            "PostToolUse",
            "PreToolUse",
            "SessionEnd",
            "SessionStart",
            "Stop",
            "UserPromptSubmit"
        ]
    );

    for alias in [
        "session_start",
        "session_end",
        "user_prompt_submit",
        "pre_tool_use",
        "post_tool_use",
        "stop",
    ] {
        let spec = vs
            .events
            .get(alias)
            .unwrap_or_else(|| panic!("snake_case alias {alias} present"));
        assert!(!spec.install, "{alias} must be normalize-only");
    }

    let op = vs.install.iter().find_map(|op| match op {
        InstallOp::JsonHooks {
            paths,
            create,
            root,
            entry_shape,
            dedupe,
            entry_overrides,
            ..
        } => Some((
            paths.clone(),
            *create,
            root.clone(),
            *entry_shape,
            dedupe.clone(),
            entry_overrides.clone(),
        )),
        _ => None,
    });
    let Some((paths, create, root, shape, dedupe, overrides)) = op else {
        panic!("openhands installs via json_hooks");
    };
    assert_eq!(paths, vec![".openhands/hooks.json"]);
    assert!(create);
    assert_eq!(root, "hooks.{event}");
    assert_eq!(shape, EntryShape::MatcherGroup);
    assert_eq!(dedupe.as_deref(), Some("command_subset"));
    for event in ["PreToolUse", "UserPromptSubmit", "Stop"] {
        assert_eq!(overrides[event]["timeout"].as_u64(), Some(600));
    }
}

#[test]
fn openhands_manifest_gate_and_continue_dialects() {
    let adapter = load_adapter();

    for event_name in ["PreToolUse", "UserPromptSubmit"] {
        let payload = if event_name == "PreToolUse" {
            r#"{"event_type": "PreToolUse", "session_id": "oh-1", "working_dir": "/workspace", "tool_name": "terminal", "tool_input": {"command": "rm -rf /"}}"#
        } else {
            r#"{"event_type": "UserPromptSubmit", "session_id": "oh-1", "working_dir": "/workspace", "message": "run it"}"#
        };
        adapter
            .parse_event(&make_input(event_name, payload))
            .expect("parse gate event");

        let allow = adapter.format_response(&PromptDecision::allow());
        assert_eq!(allow, serde_json::json!({"decision": "allow"}));

        let deny = adapter.format_response(&PromptDecision::deny(Some("risky".to_string())));
        assert_eq!(
            deny,
            serde_json::json!({"decision": "deny", "reason": "risky"})
        );

        // OpenHands has no ask verdict: an ask decision degrades to deny.
        let ask = adapter.format_response(&PromptDecision::ask(Some("proceed?".to_string())));
        assert_eq!(
            ask,
            serde_json::json!({"decision": "deny", "reason": "proceed?"})
        );
    }

    adapter
        .parse_event(&make_input(
            "Stop",
            r#"{"event_type": "Stop", "session_id": "oh-1", "working_dir": "/workspace", "reason": "lint failed"}"#,
        ))
        .expect("parse Stop");
    let keep_going =
        adapter.format_response(&PromptDecision::deny(Some("fix lint first".to_string())));
    assert_eq!(
        keep_going,
        serde_json::json!({"decision": "deny", "reason": "fix lint first"})
    );
    let done = adapter.format_response(&PromptDecision::allow());
    assert_eq!(done, serde_json::json!({}));

    adapter
        .parse_event(&make_input(
            "PostToolUse",
            r#"{"event_type": "PostToolUse", "session_id": "oh-1", "working_dir": "/workspace", "tool_name": "terminal", "tool_response": "ok"}"#,
        ))
        .expect("parse PostToolUse");
    assert_eq!(
        adapter.format_response(&PromptDecision::allow()),
        serde_json::json!({})
    );
}

#[test]
fn openhands_manifest_context_injection() {
    let adapter = load_adapter();

    adapter
        .parse_event(&make_input(
            "SessionStart",
            r#"{"event_type": "SessionStart", "session_id": "oh-1", "working_dir": "/workspace"}"#,
        ))
        .expect("parse SessionStart");
    let start = adapter
        .format_response(&PromptDecision::allow().with_additional_context("Working tree is clean"));
    assert_eq!(
        start,
        serde_json::json!({"additionalContext": "Working tree is clean"})
    );

    adapter
        .parse_event(&make_input(
            "UserPromptSubmit",
            r#"{"event_type": "UserPromptSubmit", "session_id": "oh-1", "working_dir": "/workspace", "message": "fix the build"}"#,
        ))
        .expect("parse UserPromptSubmit");
    let prompt = adapter.format_response(
        &PromptDecision::allow().with_additional_context("Relevant files: src/lib.rs"),
    );
    assert_eq!(
        prompt,
        serde_json::json!({"additionalContext": "Relevant files: src/lib.rs"})
    );
}
