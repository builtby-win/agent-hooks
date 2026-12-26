use agent_hooks_adapters::manifest::AdapterManifest;
use agent_hooks_adapters::{declarative::DeclarativeAdapter, HarnessAdapter};
use agent_hooks_protocol::{AgentLifecycle, EventContext, RawHookInput};

fn make_input(event_hint: &str, payload: &str) -> RawHookInput {
    RawHookInput {
        harness_hint: "cursor-test".to_string(),
        event_hint: Some(event_hint.to_string()),
        raw_payload: payload.to_string(),
        context: EventContext::default(),
        request_id: None,
        passthrough_env: Default::default(),
    }
}

const CURSOR_LIKE_MANIFEST: &str = r#"
{
  "id": "cursor-test",
  "display_name": "Cursor Test",
  "aliases": ["cursor-test-alias"],
  "default_version": "v1",
  "detect": {
    "harness_hint": ["cursor-test"],
    "payload_keys_any": [["conversation_id"]],
    "event_names": ["preToolUse", "stop"]
  },
  "versions": {
    "v1": {
      "install": [
        {
          "op": "json_hooks",
          "paths": ["~/.cursor/hooks.json", ".cursor/hooks.json"],
          "create": true,
          "root": "hooks.{event}",
          "entry_shape": "flat",
          "fixed_fields": {"version": 1},
          "entry": {"command": "{command} --event {event}", "timeout": 10},
          "dedupe": "command_subset",
          "entry_overrides": {"stop": {"loop_limit": 10}}
        }
      ],
      "events": {
        "preToolUse": {"lifecycle": "PreToolUse", "capability": "gate"},
        "postToolUse": {"lifecycle": "PostToolUse", "capability": "observe"},
        "stop": {"lifecycle": "Stop", "capability": "continue"}
      },
      "extraction": {
        "session_id": ["conversation_id", "session_id"],
        "prompt": ["prompt"],
        "tool_name": ["toolCall.name", "tool_name"],
        "tool_input": ["toolCall.args", "tool_input"],
        "tool_output": ["tool_output"],
        "error": ["error"],
        "success": ["success"],
        "summary": ["reason"]
      },
      "extraction_overrides": {
        "Stop": {"summary": ["reason", "terminationReason"]}
      },
      "response": {
        "mode": "json",
        "gate": {
          "allow": {"permission": "allow"},
          "deny": {"permission": "deny", "user_message": "{reason}", "agent_message": "{reason}"}
        },
        "observe": {},
        "continue": {
          "continue": {"followup_message": "{reason}"},
          "stop": {}
        },
        "empty_on_undecided": false
      },
      "unavailable": ["PermissionRequest", "Notification"],
      "notes": {"post_install": ["Restart Cursor"]}
    }
  }
}
"#;

#[test]
fn parse_cursor_like_manifest_succeeds() {
    let m = AdapterManifest::parse(CURSOR_LIKE_MANIFEST).expect("parse should succeed");
    assert_eq!(m.id, "cursor-test");
    assert_eq!(m.default_version(), "v1");
    assert!(!m.get_version("v1").unwrap().history_follow);
    assert!(m.get_version("v2").is_none());
}

#[test]
fn bad_manifest_unknown_field_fails() {
    let bad = r#"
    {
      "id": "bad",
      "display_name": "Bad",
      "default_version": "v1",
      "unknown_field": "oops",
      "versions": {
        "v1": {
          "install": [],
          "events": {},
          "extraction": {},
          "response": {},
          "unavailable": []
        }
      }
    }
    "#;
    let res = AdapterManifest::parse(bad);
    assert!(
        res.is_err(),
        "unknown field must fail with deny_unknown_fields"
    );
}

#[test]
fn declarative_parse_event_and_format_response_roundtrip() {
    let manifest = AdapterManifest::parse(CURSOR_LIKE_MANIFEST).unwrap();
    let adapter = DeclarativeAdapter::new(manifest, "v1".to_string()).expect("create adapter");

    // 1. preToolUse with conversation_id + dotted toolCall.name
    let payload = r#"{"conversation_id": "conv-123", "toolCall": {"name": "Bash", "args": {"command": "ls"}}}"#;
    let input = make_input("preToolUse", payload);
    let event = adapter.parse_event(&input).expect("parse preToolUse");
    assert_eq!(event.session_id, "conv-123");
    assert_eq!(event.harness, "cursor-test");
    match event.lifecycle {
        AgentLifecycle::PreToolUse {
            tool_name, input, ..
        } => {
            assert_eq!(tool_name, "Bash");
            assert_eq!(input.get("command").and_then(|v| v.as_str()), Some("ls"));
        }
        ref other => panic!("expected PreToolUse, got {:?}", other),
    }

    // gate allow/deny
    let allow_decision = agent_hooks_protocol::PromptDecision::allow();
    let v = adapter.format_response(&allow_decision);
    assert_eq!(v.get("permission").and_then(|x| x.as_str()), Some("allow"));

    let deny_decision =
        agent_hooks_protocol::PromptDecision::deny(Some("need approval".to_string()));
    let v2 = adapter.format_response(&deny_decision);
    assert_eq!(v2.get("permission").and_then(|x| x.as_str()), Some("deny"));
    assert_eq!(
        v2.get("user_message").and_then(|x| x.as_str()),
        Some("need approval")
    );
    assert_eq!(
        v2.get("agent_message").and_then(|x| x.as_str()),
        Some("need approval")
    );

    // 2. stop event with summary
    let stop_payload = r#"{"conversation_id": "conv-123", "reason": "task done"}"#;
    let stop_input = make_input("stop", stop_payload);
    let stop_event = adapter.parse_event(&stop_input).expect("parse stop");
    match stop_event.lifecycle {
        AgentLifecycle::Stop { summary, success } => {
            assert_eq!(summary.as_deref(), Some("task done"));
            assert!(success);
        }
        ref other => panic!("expected Stop, got {:?}", other),
    }

    // continue: deny = keep going => followup_message, allow => stop {}
    let deny_cont = agent_hooks_protocol::PromptDecision::deny(Some("continue please".to_string()));
    let v_cont = adapter.format_response(&deny_cont);
    assert_eq!(
        v_cont.get("followup_message").and_then(|x| x.as_str()),
        Some("continue please")
    );

    let allow_cont = agent_hooks_protocol::PromptDecision::allow();
    let v_stop = adapter.format_response(&allow_cont);
    assert_eq!(v_stop, serde_json::json!({}));
}

#[test]
fn unknown_version_fails() {
    let manifest = AdapterManifest::parse(CURSOR_LIKE_MANIFEST).unwrap();
    let res = DeclarativeAdapter::new(manifest, "v9".to_string());
    assert!(res.is_err());
}

/// Validate every builtin `adapter.json` against `schemas/adapter-manifest.v1.json`
/// so schema additions/removals never silently drift from `manifest.rs`.
#[test]
fn all_builtin_manifests_conform_to_json_schema() {
    let schema_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../schemas/adapter-manifest.v1.json");
    let schema_text = std::fs::read_to_string(&schema_path)
        .unwrap_or_else(|e| panic!("read {}: {e}", schema_path.display()));
    let root_schema: serde_json::Value =
        serde_json::from_str(&schema_text).expect("valid JSON schema");

    let builtin_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("builtin");
    let mut checked = 0;
    for entry in std::fs::read_dir(&builtin_dir).expect("read builtin/") {
        let path = entry.unwrap().path().join("adapter.json");
        if !path.is_file() {
            continue;
        }
        let raw = std::fs::read_to_string(&path).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let mut errors = Vec::new();
        validate_against_schema(&root_schema, &root_schema, &doc, "$", &mut errors);
        assert!(
            errors.is_empty(),
            "{} failed schemas/adapter-manifest.v1.json:\n  {}",
            path.display(),
            errors.join("\n  ")
        );
        checked += 1;
    }
    assert!(
        checked >= 21,
        "expected at least 21 builtin manifests, checked {checked}"
    );
}

fn resolve_ref<'a>(
    root: &'a serde_json::Value,
    schema: &'a serde_json::Value,
) -> &'a serde_json::Value {
    if let Some(r) = schema.get("$ref").and_then(|v| v.as_str()) {
        if let Some(ptr) = r.strip_prefix('#') {
            return root
                .pointer(ptr)
                .unwrap_or_else(|| panic!("unresolved schema $ref: {r}"));
        }
    }
    schema
}

fn validate_against_schema(
    root: &serde_json::Value,
    schema: &serde_json::Value,
    value: &serde_json::Value,
    path: &str,
    errors: &mut Vec<String>,
) {
    let schema = resolve_ref(root, schema);

    if let Some(any_of) = schema.get("anyOf").and_then(|v| v.as_array()) {
        let mut matched = false;
        let mut sub_errors = Vec::new();
        for branch in any_of {
            let mut branch_errs = Vec::new();
            validate_against_schema(root, branch, value, path, &mut branch_errs);
            if branch_errs.is_empty() {
                matched = true;
                break;
            }
            sub_errors.push(branch_errs.join("; "));
        }
        if !matched {
            errors.push(format!(
                "{path}: matched no anyOf branch ({})",
                sub_errors.join(" | ")
            ));
        }
        return;
    }

    if let Some(c) = schema.get("const") {
        if value != c {
            errors.push(format!("{path}: expected const {c}, got {value}"));
            return;
        }
    }

    if let Some(enums) = schema.get("enum").and_then(|v| v.as_array()) {
        if !enums.contains(value) {
            errors.push(format!("{path}: {value} not in enum {enums:?}"));
            return;
        }
    }

    if let Some(ty) = schema.get("type") {
        let ok = match ty {
            serde_json::Value::String(s) => json_matches_type(value, s),
            serde_json::Value::Array(arr) => arr
                .iter()
                .filter_map(|v| v.as_str())
                .any(|s| json_matches_type(value, s)),
            _ => true,
        };
        if !ok {
            errors.push(format!("{path}: expected type {ty}, got {value}"));
            return;
        }
    }

    if let Some(obj) = value.as_object() {
        if let Some(req) = schema.get("required").and_then(|v| v.as_array()) {
            for r in req.iter().filter_map(|v| v.as_str()) {
                if !obj.contains_key(r) {
                    errors.push(format!("{path}: missing required key '{r}'"));
                }
            }
        }
        let props = schema.get("properties").and_then(|v| v.as_object());
        let addl = schema.get("additionalProperties");
        for (k, v) in obj {
            let child_path = format!("{path}.{k}");
            if let Some(prop_schema) = props.and_then(|p| p.get(k)) {
                validate_against_schema(root, prop_schema, v, &child_path, errors);
            } else if let Some(addl_schema) = addl {
                match addl_schema {
                    serde_json::Value::Bool(false) => {
                        errors.push(format!("{child_path}: additional property not allowed"));
                    }
                    serde_json::Value::Bool(true) => {}
                    serde_json::Value::Object(_) => {
                        validate_against_schema(root, addl_schema, v, &child_path, errors);
                    }
                    _ => {}
                }
            }
        }
    } else if let Some(arr) = value.as_array() {
        if let Some(item_schema) = schema.get("items") {
            for (i, item) in arr.iter().enumerate() {
                validate_against_schema(root, item_schema, item, &format!("{path}[{i}]"), errors);
            }
        }
    }
}

fn json_matches_type(v: &serde_json::Value, ty: &str) -> bool {
    match ty {
        "object" => v.is_object(),
        "array" => v.is_array(),
        "string" => v.is_string(),
        "boolean" => v.is_boolean(),
        "integer" => v.is_i64() || v.is_u64(),
        "number" => v.is_number(),
        "null" => v.is_null(),
        _ => true,
    }
}
