use agent_hooks_adapters::manifest::{AdapterManifest, Capability, InstallOp, Verdict};
use agent_hooks_adapters::registry::AdapterRegistry;
use agent_hooks_adapters::{declarative::DeclarativeAdapter, HarnessAdapter};
use agent_hooks_protocol::{AgentLifecycle, EventContext, PromptDecision, RawHookInput};

const BUILTIN: &str = include_str!("../builtin/fx/adapter.json");

fn make_input(event_hint: &str, payload: &str) -> RawHookInput {
    RawHookInput {
        harness_hint: "fx".to_string(),
        event_hint: Some(event_hint.to_string()),
        raw_payload: payload.to_string(),
        context: EventContext::default(),
        request_id: Some("req-fx-1".to_string()),
        passthrough_env: Default::default(),
    }
}

fn manifest_adapter() -> DeclarativeAdapter {
    let manifest = AdapterManifest::parse(BUILTIN).expect("builtin fx manifest parses");
    assert_eq!(manifest.id, "fx");
    DeclarativeAdapter::new(manifest, "v1".to_string()).expect("create fx adapter")
}

#[test]
fn builtin_fx_manifest_parses_with_expected_shape() {
    let manifest = AdapterManifest::parse(BUILTIN).expect("builtin fx manifest parses");
    assert_eq!(manifest.default_version(), "v1");
    let vs = manifest.get_version("v1").expect("v1 exists");
    for ev in [
        "SessionStart",
        "SessionEnd",
        "UserPromptSubmit",
        "PreToolUse",
        "PostToolUse",
        "PostToolUseFailure",
        "PermissionRequest",
        "Notification",
        "SubagentStart",
        "SubagentStop",
        "Stop",
        "StopFailure",
        "Interrupt",
    ] {
        assert!(vs.events.contains_key(ev), "missing event {ev}");
    }
    assert_eq!(vs.events["PreToolUse"].capability, Capability::Gate);
    assert_eq!(
        vs.events["PreToolUse"].verdicts.as_deref(),
        Some(&[Verdict::Allow, Verdict::Deny, Verdict::Ask][..])
    );
    assert!(matches!(
        vs.install.first(),
        Some(InstallOp::JsonHooks { .. })
    ));
    assert!(matches!(
        vs.install.get(1),
        Some(InstallOp::JsonEdit { .. })
    ));
}

#[test]
fn registry_finds_fx_and_importer() {
    let adapter = AdapterRegistry::get("fx").expect("registry resolves fx");
    assert_eq!(adapter.id(), "fx");
    assert!(adapter.transcript_importer().is_some());
}

#[test]
fn fx_parse_event_and_format_responses() {
    let adapter = manifest_adapter();

    let pre = adapter
        .parse_event(&make_input(
            "PreToolUse",
            r#"{"session_id":"ses_fx_1","cwd":"/tmp/work","fx_surface":"interactive","fx_turn_id":1,"hook_event_name":"PreToolUse","tool_name":"shell","tool_input":{"command":"cargo test"}}"#,
        ))
        .expect("parse PreToolUse");
    assert_eq!(pre.session_id, "ses_fx_1");
    assert!(matches!(
        pre.lifecycle,
        AgentLifecycle::PreToolUse { ref tool_name, .. } if tool_name == "shell"
    ));
    let deny = adapter.format_response(&PromptDecision::deny(Some("nope".into())));
    assert_eq!(
        deny,
        serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": "nope"
            }
        })
    );

    let stop = adapter
        .parse_event(&make_input(
            "Stop",
            r#"{"session_id":"ses_fx_1","last_assistant_message":"All done."}"#,
        ))
        .expect("parse Stop");
    match stop.lifecycle {
        AgentLifecycle::Stop { summary, success } => {
            assert_eq!(summary.as_deref(), Some("All done."));
            assert!(success);
        }
        other => panic!("expected Stop, got {other:?}"),
    }
    assert_eq!(
        adapter.format_response(&PromptDecision::deny(Some("Keep going".into()))),
        serde_json::json!({"decision": "block", "reason": "Keep going"})
    );
}

#[test]
fn fx_ask_user_question_lifts_and_answers_via_deny_block_reason() {
    use agent_hooks_protocol::{NormalizedStatus, PromptAnswer, PromptKind};

    let adapter = manifest_adapter();
    let event = adapter
        .parse_event(&make_input(
            "PreToolUse",
            r#"{"session_id":"lOwTV3qZN63O","cwd":"/tmp/work","fx_surface":"interactive","hook_event_name":"PreToolUse","tool_name":"ask_user_question","tool_input":{"questions":[{"question":"What is your favorite color?","options":[{"label":"Blue","description":"Cool"},{"label":"Green","description":"Natural"}]}]}}"#,
        ))
        .expect("parse PreToolUse(ask_user_question)");
    assert_eq!(event.status, NormalizedStatus::WaitingForInput);
    let request = event.prompt_request().expect("question prompt lifts");
    assert_eq!(request.kind, PromptKind::Question);
    assert_eq!(request.questions.len(), 1);
    assert_eq!(
        request.questions[0].question,
        "What is your favorite color?"
    );

    let answered = adapter.format_response(&PromptDecision {
        allow: true,
        answers: vec![PromptAnswer {
            question_id: request.questions[0].id.clone(),
            selected_options: vec!["Green".into()],
            custom_input: None,
        }],
        ..PromptDecision::allow()
    });
    assert_eq!(
        answered["hookSpecificOutput"]["hookEventName"],
        "PreToolUse"
    );
    assert_eq!(answered["hookSpecificOutput"]["permissionDecision"], "deny");
    assert!(answered["hookSpecificOutput"]["permissionDecisionReason"]
        .as_str()
        .is_some_and(|s| s.contains("What is your favorite color?") && s.contains("Green")));

    assert_eq!(
        adapter.format_response(&PromptDecision::defer()),
        serde_json::json!({})
    );
}
