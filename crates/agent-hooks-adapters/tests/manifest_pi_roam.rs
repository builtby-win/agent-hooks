use agent_hooks_adapters::manifest::{AdapterManifest, Capability, InstallOp};
use agent_hooks_adapters::registry::AdapterRegistry;
use agent_hooks_adapters::{declarative::DeclarativeAdapter, embedded_asset, HarnessAdapter};
use agent_hooks_protocol::{AgentLifecycle, EventContext, PromptDecision, RawHookInput};

const BUILTIN: &str = include_str!("../builtin/pi-roam/adapter.json");

fn make_input(event_hint: &str, payload: &str) -> RawHookInput {
    RawHookInput {
        harness_hint: "pi-roam".to_string(),
        event_hint: Some(event_hint.to_string()),
        raw_payload: payload.to_string(),
        context: EventContext::default(),
        request_id: Some("req-pi-roam-1".to_string()),
        passthrough_env: Default::default(),
    }
}

fn manifest_adapter() -> DeclarativeAdapter {
    let manifest = AdapterManifest::parse(BUILTIN).expect("builtin pi-roam manifest parses");
    assert_eq!(manifest.id, "pi-roam");
    DeclarativeAdapter::new(manifest, "v1".to_string()).expect("create pi-roam adapter")
}

#[test]
fn builtin_pi_roam_manifest_parses_with_expected_shape() {
    let manifest = AdapterManifest::parse(BUILTIN).expect("builtin pi-roam manifest parses");
    assert_eq!(manifest.default_version(), "v1");
    assert_eq!(manifest.aliases, vec!["pi_roam", "piroam"]);
    // Live-verified against Pi Roam 1.12.0 (`agent-hooks install --harness pi-roam`).
    assert!(!manifest.unverified);
    assert!(manifest
        .presence
        .as_ref()
        .is_some_and(|p| p.binaries == vec!["pi-roam"]));
    let detect = manifest.detect.as_ref().expect("detect spec");
    assert_eq!(detect.harness_hint, vec!["pi-roam", "pi_roam", "piroam"]);

    let vs = manifest.get_version("v1").expect("v1 exists");
    for ev in [
        "SessionStart",
        "SessionEnd",
        "UserPromptSubmit",
        "TurnEnd",
        "PreToolUse",
        "PostToolUse",
        "Stop",
    ] {
        assert!(vs.events.contains_key(ev), "missing event {ev}");
    }
    assert_eq!(vs.events["SessionStart"].capability, Capability::Observe);
    assert_eq!(vs.events["SessionEnd"].capability, Capability::Observe);
    assert_eq!(
        vs.events["UserPromptSubmit"].capability,
        Capability::Observe
    );
    assert_eq!(vs.events["TurnEnd"].capability, Capability::Observe);
    assert_eq!(vs.events["PreToolUse"].capability, Capability::Gate);
    assert_eq!(vs.events["PostToolUse"].capability, Capability::Observe);
    assert_eq!(vs.events["Stop"].capability, Capability::Observe);
}

#[test]
fn pi_roam_stages_all_five_plugin_files_with_marker_and_readme_heading_safe() {
    let manifest = AdapterManifest::parse(BUILTIN).expect("parse");
    let vs = manifest.get_version("v1").expect("v1");

    let mut staged_paths = Vec::new();
    let mut saw_marker = false;
    let mut readme_op_without_marker = false;
    for op in &vs.install {
        let InstallOp::StageAssets {
            stage_dir,
            assets,
            managed_marker,
        } = op
        else {
            panic!("unexpected install op: {op:?}");
        };
        assert_eq!(
            stage_dir, "~/.config/pi/plugins/agent-hooks",
            "plugin must stage into Pi Roam's family plugin root"
        );
        match managed_marker.as_deref() {
            Some(marker) => {
                saw_marker = true;
                assert_eq!(marker, "//! managed by agent-hooks");
            }
            None => readme_op_without_marker = true,
        }
        for asset in assets {
            let embedded = asset.embedded.as_deref().expect("embedded asset key");
            let content = embedded_asset("pi-roam", embedded)
                .unwrap_or_else(|| panic!("embedded asset {embedded} resolves"));
            assert!(!content.trim().is_empty(), "{embedded} must not be empty");
            staged_paths.push(asset.path.clone());
        }
    }
    // The managed marker is prepended to every non-JSON asset, but Pi Roam's
    // plugin check requires README.md to start with `# <title>`; README is
    // therefore staged without the marker (it still names agent-hooks, so
    // uninstall treats it as managed).
    assert!(saw_marker, "code assets carry the managed marker");
    assert!(
        readme_op_without_marker,
        "README is staged separately to keep its heading first"
    );
    staged_paths.sort();
    assert_eq!(
        staged_paths,
        vec![
            "README.md",
            "package.json",
            "plugin.json",
            "plugin.ts",
            "worker.ts"
        ]
    );

    let readme = embedded_asset("pi-roam", "pi-roam/README.md").expect("README embedded");
    assert!(
        readme.starts_with("# agent-hooks"),
        "README must start with its title"
    );
    let plugin_json: serde_json::Value =
        serde_json::from_str(embedded_asset("pi-roam", "pi-roam/plugin.json").unwrap())
            .expect("plugin.json parses");
    assert_eq!(plugin_json["name"], "builtbywin.agent-hooks");
    assert_eq!(plugin_json["title"], "agent-hooks");
}

#[test]
fn pi_roam_parse_event_lifecycles() {
    let adapter = manifest_adapter();

    let input = make_input("SessionStart", r#"{"session_id": "ses_roam_1"}"#);
    let event = adapter.parse_event(&input).expect("parse SessionStart");
    assert_eq!(event.session_id, "ses_roam_1");
    assert!(matches!(
        event.lifecycle,
        AgentLifecycle::SessionStart { .. }
    ));

    let input = make_input(
        "UserPromptSubmit",
        r#"{"session_id": "ses_roam_1", "prompt": "hello roam"}"#,
    );
    let event = adapter.parse_event(&input).expect("parse UserPromptSubmit");
    match event.lifecycle {
        AgentLifecycle::UserPromptSubmit { user_prompt } => {
            assert_eq!(user_prompt.as_deref(), Some("hello roam"));
        }
        ref other => panic!("expected UserPromptSubmit, got {other:?}"),
    }
    assert_eq!(event.flavor_text.as_deref(), Some("hello roam"));

    let input = make_input(
        "PreToolUse",
        r#"{"session_id": "ses_roam_1", "tool_name": "bash", "tool_input": {"command": "ls"}, "tool_call_id": "call-1"}"#,
    );
    let event = adapter.parse_event(&input).expect("parse PreToolUse");
    match event.lifecycle {
        AgentLifecycle::PreToolUse {
            tool_name, input, ..
        } => {
            assert_eq!(tool_name, "bash");
            assert_eq!(input.get("command").and_then(|v| v.as_str()), Some("ls"));
        }
        ref other => panic!("expected PreToolUse, got {other:?}"),
    }

    let input = make_input(
        "PostToolUse",
        r#"{"session_id": "ses_roam_1", "tool_name": "bash", "tool_input": {"command": "ls"}, "tool_output": "ok", "success": true, "tool_call_id": "call-1"}"#,
    );
    let event = adapter.parse_event(&input).expect("parse PostToolUse");
    match event.lifecycle {
        AgentLifecycle::PostToolUse {
            tool_name,
            output_preview,
        } => {
            assert_eq!(tool_name, "bash");
            assert_eq!(output_preview.as_deref(), Some("ok"));
        }
        ref other => panic!("expected PostToolUse, got {other:?}"),
    }

    let input = make_input(
        "TurnEnd",
        r#"{"session_id": "ses_roam_1", "stop_reason": "stop", "last_assistant_message": "Working on it."}"#,
    );
    let event = adapter.parse_event(&input).expect("parse TurnEnd");
    match event.lifecycle {
        AgentLifecycle::TurnEnd {
            assistant_message, ..
        } => {
            assert_eq!(assistant_message.as_deref(), Some("Working on it."));
        }
        ref other => panic!("expected TurnEnd, got {other:?}"),
    }

    let input = make_input(
        "Stop",
        r#"{"session_id": "ses_roam_1", "kind": "answered", "success": true, "last_assistant_message": "All done."}"#,
    );
    let event = adapter.parse_event(&input).expect("parse Stop");
    match event.lifecycle {
        AgentLifecycle::Stop { summary, success } => {
            assert_eq!(summary.as_deref(), Some("All done."));
            assert!(success);
        }
        ref other => panic!("expected Stop, got {other:?}"),
    }

    let input = make_input(
        "Stop",
        r#"{"session_id": "ses_roam_1", "kind": "unanswered", "success": false, "reason": "aborted", "summary": "aborted"}"#,
    );
    let event = adapter.parse_event(&input).expect("parse unanswered Stop");
    match event.lifecycle {
        AgentLifecycle::Stop { summary, success } => {
            assert_eq!(summary.as_deref(), Some("aborted"));
            assert!(!success);
        }
        ref other => panic!("expected Stop, got {other:?}"),
    }

    let input = make_input("SessionEnd", r#"{"session_id": "ses_roam_1"}"#);
    let event = adapter.parse_event(&input).expect("parse SessionEnd");
    assert!(matches!(event.lifecycle, AgentLifecycle::SessionEnd { .. }));
}

#[test]
fn pi_roam_format_response_dialect() {
    let adapter = manifest_adapter();

    let input = make_input(
        "PreToolUse",
        r#"{"session_id": "ses_roam_1", "tool_name": "bash", "tool_input": {}}"#,
    );
    adapter.parse_event(&input).expect("parse PreToolUse");
    let v = adapter.format_response(&PromptDecision::deny(Some("need approval".to_string())));
    assert_eq!(
        v,
        serde_json::json!({"decision": "deny", "reason": "need approval"})
    );
    let v = adapter.format_response(&PromptDecision::allow());
    assert_eq!(v, serde_json::json!({"decision": "allow"}));

    // observe events always answer with an empty object
    let input = make_input(
        "PostToolUse",
        r#"{"session_id": "ses_roam_1", "tool_name": "bash", "tool_output": "ok"}"#,
    );
    adapter.parse_event(&input).expect("parse PostToolUse");
    let v = adapter.format_response(&PromptDecision::allow());
    assert_eq!(v, serde_json::json!({}));
}

#[test]
fn pi_roam_registry_resolves_id_and_aliases() {
    for name in ["pi-roam", "pi_roam", "piroam"] {
        let adapter = AdapterRegistry::get_versioned(name, None)
            .unwrap_or_else(|| panic!("{name} resolves from registry"));
        let input = make_input("SessionStart", r#"{"session_id": "ses_roam_1"}"#);
        let event = adapter.parse_event(&input).expect("parse SessionStart");
        assert_eq!(event.session_id, "ses_roam_1");
    }
}

#[test]
fn pi_roam_detects_from_harness_hint() {
    for hint in ["pi-roam", "pi_roam", "piroam"] {
        let mut input = make_input(
            "PreToolUse",
            r#"{"session_id": "ses_roam_1", "tool_name": "bash"}"#,
        );
        input.harness_hint = hint.to_string();
        let adapter = AdapterRegistry::detect_from_input(&input)
            .unwrap_or_else(|| panic!("{hint} detects pi-roam"));
        let event = adapter.parse_event(&input).expect("parse");
        assert!(matches!(event.lifecycle, AgentLifecycle::PreToolUse { .. }));
    }
}
