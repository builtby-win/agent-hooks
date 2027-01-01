//! Antigravity CLI (`agy`) transcripts:
//! `~/.gemini/antigravity-cli/brain/<conversation>/.system_generated/logs/`.
//! Linux: `~/.gemini/antigravity-cli/brain/...` (same layout, not implemented).
//!
//! Each conversation has `transcript_full.jsonl` (untruncated tool output,
//! structured tool args), `transcript.jsonl` (the same steps with truncated
//! output and JSON-string-encoded tool args) and `chunks/` (shards of those
//! two, redundant and mostly absent). Neither whole file is a superset of the
//! other (steps are occasionally dropped from one of them), so a conversation
//! is the union of its steps with `transcript_full.jsonl` winning per step.
//! Both files are rewritten in place and steps are not always written in
//! order, so every import reads the conversation whole (offset 0) and
//! processes steps sorted by `step_index`; all ids derive from the step
//! index, which makes re-imports idempotent.
//!
//! Steps carry no tool call ids and tool results carry no link to their
//! call. A `PLANNER_RESPONSE` lists its `tool_calls` and the following
//! `MODEL` result steps answer them in order, so calls get the synthetic id
//! `<conversation>:<step>:<n>` (live `toolCall.id` values are not recorded,
//! these rows will not merge with live tool rows). No workspace is recorded.
//!
//! While a conversation runs, `transcript_full.jsonl` is only appended to, in
//! order, and a planner step is on disk before the hooks of its tool calls
//! fire. Live follow reads that tail. It is the only record of a message the
//! user sends into a running turn: no hook reports one.
//!
//! The IDE (`~/.gemini/antigravity`) keeps no readable transcript.

use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use agent_hooks_protocol::{
    Capture, CaptureEntry, HistoryEntryKind, HistoryToolStatus, LOCAL_ORIGIN,
};
use serde_json::Value;

use crate::error::AdapterError;
use crate::importer::{
    follow_rows, text_delivery_id, tool_delivery_id, FollowParser, ImportProgress,
    TranscriptImporter,
};

/// Same id the live hook events use.
const HARNESS: &str = "antigravity";
const FULL: &str = "transcript_full.jsonl";
const TRUNCATED: &str = "transcript.jsonl";

pub struct AntigravityImporter;

impl TranscriptImporter for AntigravityImporter {
    fn supported_os(&self) -> &'static [&'static str] {
        &["macos", "linux", "windows"]
    }

    fn discover(&self, home: &Path, since: Option<SystemTime>) -> Vec<PathBuf> {
        let Ok(brain) = std::fs::read_dir(home.join(".gemini/antigravity-cli/brain")) else {
            return Vec::new();
        };
        let mut files: Vec<PathBuf> = brain
            .flatten()
            .map(|c| c.path().join(".system_generated/logs"))
            .filter_map(|logs| {
                [FULL, TRUNCATED]
                    .map(|name| logs.join(name))
                    .into_iter()
                    .find(|p| p.is_file())
            })
            .filter(|p| {
                since.is_none_or(|since| {
                    std::fs::metadata(p)
                        .and_then(|m| m.modified())
                        .is_ok_and(|m| m >= since)
                })
            })
            .collect();
        files.sort();
        files
    }

    fn follow_parser(&self) -> Option<FollowParser> {
        Some(|path, session, offset, bytes, sink| {
            for (_, step) in follow_rows(offset, bytes) {
                let field = |k: &str| step.get(k).and_then(Value::as_str);
                let Some(index) = step.get("step_index").and_then(Value::as_u64) else {
                    continue;
                };
                let message = live_message_id(&step)
                    .and_then(|id| map_message(session, path, index, id, &step));
                if let Some(message) = message {
                    sink(message);
                } else if field("source") == Some("MODEL")
                    && field("type") != Some("PLANNER_RESPONSE")
                {
                    // Live tool rows are keyed by a call id the transcript
                    // does not have; report only that a tool ran here.
                    if let Some(timestamp_ms) = timestamp_ms(&step) {
                        sink(capture(
                            session,
                            tool_delivery_id(&format!("{session}:{index}"), "result"),
                            timestamp_ms,
                            CaptureEntry {
                                kind: HistoryEntryKind::Tool,
                                text: None,
                                native_message_id: None,
                                tool_call_id: None,
                                tool_name: None,
                                tool_status: Some(HistoryToolStatus::Completed),
                            },
                        ));
                    }
                }
            }
        })
    }

    fn import_file(
        &self,
        path: &Path,
        _from_offset: u64,
        sink: &mut dyn FnMut(Capture),
    ) -> Result<ImportProgress, AdapterError> {
        let mut progress = ImportProgress::default();
        let Some(session_id) = path
            .ancestors()
            .nth(3)
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
        else {
            progress.skipped += 1;
            return Ok(progress);
        };
        let logs = path.parent().unwrap_or(path);
        let mut steps = BTreeMap::new();
        progress.skipped += load_steps(&logs.join(TRUNCATED), true, &mut steps)?;
        progress.skipped += load_steps(&logs.join(FULL), false, &mut steps)?;

        let mut pending: VecDeque<(String, String)> = VecDeque::new();
        for (index, step) in &steps {
            if !map_step(session_id, path, *index, step, &mut pending, sink) {
                progress.skipped += 1;
            }
        }
        Ok(progress)
    }
}

/// Insert the steps of one transcript file, replacing earlier ones. A missing
/// file is an empty transcript. `decode_args` undoes the JSON-string
/// encoding of tool args in `transcript.jsonl`. Returns unparsable lines.
fn load_steps(
    path: &Path,
    decode_args: bool,
    steps: &mut BTreeMap<u64, Value>,
) -> Result<u64, AdapterError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e.into()),
    };
    let mut skipped = 0;
    for line in BufReader::new(file).split(b'\n') {
        let line = line?;
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Ok(mut step) = serde_json::from_slice::<Value>(&line) else {
            skipped += 1;
            continue;
        };
        let Some(index) = step.get("step_index").and_then(Value::as_u64) else {
            skipped += 1;
            continue;
        };
        if decode_args {
            decode_tool_args(&mut step);
        }
        steps.insert(index, step);
    }
    Ok(skipped)
}

fn decode_tool_args(step: &mut Value) {
    let Some(calls) = step.get_mut("tool_calls").and_then(Value::as_array_mut) else {
        return;
    };
    for args in calls.iter_mut().filter_map(|c| c.get_mut("args")) {
        let Some(args) = args.as_object_mut() else {
            continue;
        };
        for value in args.values_mut() {
            if let Some(decoded) = value
                .as_str()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
            {
                *value = decoded;
            }
        }
    }
}

/// Message id of a step seen while the conversation runs; steps carry none of
/// their own. `/rewind` appends the new branch under the step indexes it
/// dropped, so the index alone would overwrite the earlier message. Imports
/// keep only the surviving branch and need no more than the index.
pub(crate) fn live_message_id(step: &Value) -> Option<String> {
    let index = step.get("step_index")?.as_u64()?;
    let created_at = step.get("created_at")?.as_str()?;
    Some(format!("step-{index}@{created_at}"))
}

fn timestamp_ms(step: &Value) -> Option<u64> {
    let created = step.get("created_at")?.as_str()?;
    let time = chrono::DateTime::parse_from_rfc3339(created).ok()?;
    Some(u64::try_from(time.timestamp_millis()).unwrap_or(0))
}

fn capture(
    session_id: &str,
    delivery_id: String,
    timestamp_ms: u64,
    entry: CaptureEntry,
) -> Capture {
    Capture {
        origin: LOCAL_ORIGIN.to_string(),
        harness: HARNESS.to_string(),
        session_id: session_id.to_string(),
        parent_session_id: None,
        workspace: None,
        title: None,
        status: "idle".to_string(),
        delivery_id,
        timestamp_ms,
        turn_id: None,
        entry: Some(entry),
    }
}

/// The user or assistant text of one step, if it has any.
fn map_message(
    session_id: &str,
    path: &Path,
    index: u64,
    message_id: String,
    step: &Value,
) -> Option<Capture> {
    let field = |k: &str| step.get(k).and_then(Value::as_str);
    // Cleared steps had their payload wiped.
    if field("status") == Some("CLEARED") {
        return None;
    }
    let content = field("content")?;
    let (kind, text) = match (field("source")?, field("type")?) {
        ("USER_EXPLICIT", "USER_INPUT") => (HistoryEntryKind::User, user_request(content)),
        ("MODEL", "PLANNER_RESPONSE") => (HistoryEntryKind::Assistant, content),
        _ => return None,
    };
    if text.trim().is_empty() {
        return None;
    }
    Some(capture(
        session_id,
        text_delivery_id(path, index, 0, kind.as_str()),
        timestamp_ms(step)?,
        CaptureEntry {
            kind,
            text: Some(text.to_string()),
            native_message_id: Some(message_id),
            tool_call_id: None,
            tool_name: None,
            tool_status: None,
        },
    ))
}

/// Emit the captures of one step. `false` when it looked like conversation
/// but could not be mapped; bookkeeping steps report `true`.
fn map_step(
    session_id: &str,
    path: &Path,
    index: u64,
    step: &Value,
    pending: &mut VecDeque<(String, String)>,
    sink: &mut dyn FnMut(Capture),
) -> bool {
    let str_field = |k: &str| step.get(k).and_then(Value::as_str);
    let (Some(kind), Some(source)) = (str_field("type"), str_field("source")) else {
        return false;
    };
    // Cleared steps had their payload wiped.
    if str_field("status") == Some("CLEARED") {
        return true;
    }
    let Some(timestamp_ms) = timestamp_ms(step) else {
        return false;
    };
    let content = str_field("content").unwrap_or_default();
    let tool = |id: &str, name: &str, status, text, phase| {
        capture(
            session_id,
            tool_delivery_id(id, phase),
            timestamp_ms,
            CaptureEntry {
                kind: HistoryEntryKind::Tool,
                text,
                native_message_id: None,
                tool_call_id: Some(id.to_string()),
                tool_name: Some(name.to_string()),
                tool_status: Some(status),
            },
        )
    };

    if let Some(message) = map_message(session_id, path, index, format!("step-{index}"), step) {
        sink(message);
    }
    match (source, kind) {
        ("MODEL", "PLANNER_RESPONSE") => {
            pending.clear();
            let calls = step
                .get("tool_calls")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
            for (n, call) in calls.iter().enumerate() {
                let Some(name) = call.get("name").and_then(Value::as_str) else {
                    return false;
                };
                let id = format!("{session_id}:{index}:{n}");
                let input = call.get("args").filter(|a| !a.is_null());
                sink(tool(
                    &id,
                    name,
                    HistoryToolStatus::Running,
                    input.map(Value::to_string),
                    "running",
                ));
                pending.push_back((id, name.to_string()));
            }
        }
        // A tool result answers the oldest unanswered call of the last
        // planner step. A still-running background task counts as answered.
        ("MODEL", _) => {
            let Some((id, name)) = pending.pop_front() else {
                return false;
            };
            let (status, text) = match str_field("status") {
                Some("ERROR" | "INVALID") => {
                    let raw = str_field("error").unwrap_or(content);
                    if name == "ask_question" {
                        if let Some(answered) = extract_external_question_answer(raw) {
                            (HistoryToolStatus::Completed, answered)
                        } else {
                            (HistoryToolStatus::Failed, raw)
                        }
                    } else {
                        (HistoryToolStatus::Failed, raw)
                    }
                }
                _ => (HistoryToolStatus::Completed, content),
            };
            let output = strip_result_header(text);
            sink(tool(
                &id,
                &name,
                status,
                (!output.is_empty()).then(|| output.to_string()),
                "result",
            ));
        }
        // User input, checkpoints, system messages, errors, directory rules,
        // history.
        _ => {}
    }
    true
}

/// The text between `<USER_REQUEST>` tags; the rest is harness metadata
/// (clock, settings changes). Untagged input is returned whole.
fn user_request(content: &str) -> &str {
    content
        .split_once("<USER_REQUEST>")
        .and_then(|(_, rest)| rest.split_once("</USER_REQUEST>"))
        .map_or(content, |(request, _)| request.trim())
}

/// Result steps open with `Created At:` / `Completed At:` timing lines.
fn strip_result_header(content: &str) -> &str {
    let mut rest = content;
    for prefix in ["Created At:", "Completed At:"] {
        if rest.starts_with(prefix) {
            rest = rest.split_once('\n').map_or("", |(_, tail)| tail);
        }
    }
    rest.trim()
}

/// When `ask_question` is answered externally through `PreToolUse` (`deny_block_reason`),
/// Antigravity writes a `GENERIC` `ERROR` step carrying our `"The user already answered this
/// question outside ..."` reply. Lift the `> question\n\nanswer` body out so imported history
/// records a completed question instead of a tool error.
fn extract_external_question_answer(raw: &str) -> Option<&str> {
    let marker = "The user already answered this question outside ";
    let idx = raw.find(marker)?;
    let after = &raw[idx..];
    let (_, body) = after.split_once("\n\n")?;
    let trimmed = body.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_question_answer_is_lifted_out_of_deny_block_error() {
        let err = "tool call denied by pre-tool hook: The user already answered this question outside Google Antigravity. Use these answers and continue; do not ask again.\n\n> What is your favorite color?\n\nGreen";
        assert_eq!(
            extract_external_question_answer(err),
            Some("> What is your favorite color?\n\nGreen")
        );
        assert_eq!(
            extract_external_question_answer("tool call denied by pre-tool hook: nope"),
            None
        );
    }
}
