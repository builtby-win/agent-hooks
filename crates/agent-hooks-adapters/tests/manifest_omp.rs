use agent_hooks_adapters::manifest::AdapterManifest;
use agent_hooks_adapters::registry::AdapterRegistry;
use agent_hooks_adapters::{declarative::DeclarativeAdapter, HarnessAdapter};
use agent_hooks_protocol::{AgentLifecycle, EventContext, RawHookInput};

const BUILTIN: &str = include_str!("../builtin/omp/adapter.json");

fn make_input(event_hint: &str, payload: &str) -> RawHookInput {
    RawHookInput {
        harness_hint: "omp".to_string(),
        event_hint: Some(event_hint.to_string()),
        raw_payload: payload.to_string(),
        context: EventContext::default(),
        request_id: Some("req-omp-1".to_string()),
        passthrough_env: Default::default(),
    }
}

fn manifest_adapter() -> DeclarativeAdapter {
    let manifest = AdapterManifest::parse(BUILTIN).expect("builtin omp manifest parses");
    assert_eq!(manifest.id, "omp");
    DeclarativeAdapter::new(manifest, "v1".to_string()).expect("create omp adapter")
}

#[test]
fn builtin_omp_manifest_parses_with_expected_shape() {
    let manifest = AdapterManifest::parse(BUILTIN).expect("builtin omp manifest parses");
    assert_eq!(manifest.default_version(), "v1");
    assert_eq!(manifest.aliases, vec!["oh-my-pi", "oh_my_pi"]);
    let vs = manifest.get_version("v1").expect("v1 exists");
    // omp v18.1.x stop signals both map to Stop
    for ev in ["agent_end", "session_stop", "agentsettled"] {
        assert!(vs.events.contains_key(ev), "missing event {ev}");
    }
    // plugin-based install: stage bridge assets, then register via omp CLI
    assert_eq!(vs.install.len(), 2);
}

#[test]
fn omp_stop_signals_derive_stop() {
    let adapter = manifest_adapter();
    for ev in ["agent_end", "session_stop"] {
        let input = make_input(ev, r#"{"session_id": "ses_omp_1"}"#);
        let event = adapter.parse_event(&input).expect("parse stop signal");
        assert_eq!(event.harness, "omp");
        assert!(
            matches!(event.lifecycle, AgentLifecycle::Stop { .. }),
            "expected Stop for {ev}"
        );
    }
}

#[test]
fn omp_stop_carries_last_assistant_message_as_summary() {
    let adapter = manifest_adapter();
    for ev in ["agent_end", "session_stop"] {
        let input = make_input(
            ev,
            r#"{"session_id": "ses_omp_1", "last_assistant_message": "All done."}"#,
        );
        let event = adapter.parse_event(&input).expect("parse stop signal");
        match event.lifecycle {
            AgentLifecycle::Stop { summary, .. } => {
                assert_eq!(summary.as_deref(), Some("All done."), "summary for {ev}")
            }
            other => panic!("expected Stop for {ev}, got {other:?}"),
        }
    }
}

#[test]
fn omp_registry_resolves_aliases() {
    for hint in ["omp", "oh-my-pi", "oh_my_pi"] {
        let adapter =
            AdapterRegistry::get_versioned(hint, None).expect("omp resolves from registry");
        assert_eq!(adapter.id(), "omp");
    }
    // `pi` stays its own harness — no alias bleed between the split adapters.
    let pi = AdapterRegistry::get_versioned("pi", None).expect("pi resolves from registry");
    assert_eq!(pi.id(), "pi");
}

#[test]
fn omp_form_after_a_reply_is_a_question_and_its_answers_reach_the_plugin() {
    use agent_hooks_protocol::{PromptAnswer, PromptDecision, PromptKind};

    let adapter = manifest_adapter();
    let input = make_input(
        "PermissionRequest",
        r#"{"session_id": "ses_omp_1", "tool_name": "yield_to_ask", "description": "Layout",
            "questions": [{"id": "q1", "question": "Layout", "multi": false, "custom": true, "recommended": 0,
                           "options": [{"label": "Nest"}, {"label": "Grid"}]}]}"#,
    );
    let event = adapter.parse_event(&input).expect("parse form");
    let AgentLifecycle::PermissionRequest { prompt } = &event.lifecycle else {
        panic!("expected PermissionRequest, got {:?}", event.lifecycle);
    };
    assert_eq!(prompt.kind, PromptKind::Question);
    assert_eq!(prompt.tool_name.as_deref(), Some("yield_to_ask"));
    assert_eq!(prompt.questions[0].id, "q1");
    assert!(prompt.questions[0].custom);

    let decision = PromptDecision {
        answers: vec![PromptAnswer {
            question_id: "q1".into(),
            selected_options: vec!["Grid".into()],
            custom_input: None,
        }],
        ..PromptDecision::allow()
    };
    let reply = adapter.format_response(&decision);
    assert_eq!(reply["decision"], "allow");
    assert_eq!(reply["answers"][0]["selected_options"][0], "Grid");
}

#[test]
fn omp_permission_request_surfaces_tool_input_and_resolution_clears_waiting() {
    let adapter = manifest_adapter();
    let input = make_input(
        "tool_approval_requested",
        r#"{"session_id": "ses_omp_1", "toolName": "edit", "toolCallId": "call-1",
            "tool_input": {"file_path": "/repo/src/lib.rs"}}"#,
    );
    let event = adapter.parse_event(&input).expect("parse approval request");
    match event.lifecycle {
        AgentLifecycle::PermissionRequest { prompt } => {
            assert_eq!(prompt.prompt_id, "req-omp-1");
            assert_eq!(prompt.tool_name.as_deref(), Some("edit"));
            assert_eq!(prompt.file_path.as_deref(), Some("/repo/src/lib.rs"));
        }
        other => panic!("expected PermissionRequest, got {other:?}"),
    }

    let input = make_input(
        "ToolApprovalResolved",
        r#"{"session_id": "ses_omp_1", "toolName": "edit", "toolCallId": "call-1", "approved": true}"#,
    );
    let event = adapter
        .parse_event(&input)
        .expect("parse approval resolved");
    assert!(
        matches!(event.lifecycle, AgentLifecycle::ToolUseStart),
        "resolution must leave WaitingForInput"
    );
}
