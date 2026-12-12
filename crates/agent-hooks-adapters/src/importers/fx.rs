//! fx session logs: `~/.fx/sessions/v2/<session-id>/log.jsonl`.
//!
//! Each line is an NDJSON frame with `kind` and `ts` (epoch ms).
//! Conversation items have `kind == "item"` and `type`:
//! - `"user"` / `"steering"` -> `HistoryEntryKind::User`
//! - `"assistant"` -> `HistoryEntryKind::Assistant` (in-flight `"assistant_running"` is ignored)
//! - `"tool_call"` -> `HistoryEntryKind::Tool` (`Running`) (in-flight `"tool_running"` is ignored)
//! - `"tool_result"` -> `HistoryEntryKind::Tool` (`Completed` / `Failed`)

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use agent_hooks_protocol::{
    Capture, CaptureEntry, HistoryEntryKind, HistoryToolStatus, LOCAL_ORIGIN,
};
use serde_json::Value;

use crate::error::AdapterError;
use crate::importer::{text_delivery_id, tool_delivery_id, ImportProgress, TranscriptImporter};

/// Same id the live hook events use, so rows merge.
const HARNESS: &str = "fx";
const LOG_FILE: &str = "log.jsonl";

pub struct FxImporter;

impl TranscriptImporter for FxImporter {
    fn supported_os(&self) -> &'static [&'static str] {
        &["macos", "linux"]
    }

    fn discover(&self, home: &Path, since: Option<SystemTime>) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(home.join(".fx").join("sessions").join("v2")) else {
            return Vec::new();
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                if !path.is_dir() {
                    return None;
                }
                if entry.file_name().to_string_lossy().starts_with('.') {
                    return None;
                }
                let log = path.join(LOG_FILE);
                log.is_file().then_some(log)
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

    fn import_file(
        &self,
        path: &Path,
        from_offset: u64,
        sink: &mut dyn FnMut(Capture),
    ) -> Result<ImportProgress, AdapterError> {
        let mut state = Session {
            session_id: path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .map(str::to_string),
            ..Session::default()
        };

        if from_offset > 0 {
            if let Ok(head_file) = File::open(path) {
                let mut head_reader = BufReader::new(head_file);
                let mut head_line = String::new();
                while head_reader.read_line(&mut head_line).is_ok_and(|n| n > 0) {
                    if let Ok(row) = serde_json::from_str::<Value>(&head_line) {
                        if row.get("kind").and_then(Value::as_str) == Some("session_created") {
                            state.read_session_created(&row);
                            break;
                        }
                    }
                    head_line.clear();
                }
            }
        }

        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(from_offset))?;
        let mut reader = BufReader::new(file);
        let mut progress = ImportProgress {
            offset: from_offset,
            skipped: 0,
        };
        let mut line = Vec::new();
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line)? == 0 {
                return Ok(progress);
            }
            let complete = line.last() == Some(&b'\n');
            match serde_json::from_slice::<Value>(&line) {
                Ok(row) => {
                    if !state.map_line(&row, path, progress.offset, sink) {
                        progress.skipped += 1;
                    }
                }
                // A torn final write: leave it for the next import.
                Err(_) if !complete => return Ok(progress),
                Err(_) => progress.skipped += 1,
            }
            progress.offset += line.len() as u64;
        }
    }
}

#[derive(Default)]
struct Session {
    session_id: Option<String>,
    parent_session_id: Option<String>,
    workspace: Option<String>,
    tool_names: HashMap<String, String>,
}

impl Session {
    fn read_session_created(&mut self, row: &Value) {
        if let Some(id) = row
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            self.session_id = Some(id.to_string());
        }
        if let Some(ws) = row
            .get("workspace")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            self.workspace = Some(ws.to_string());
        }
        if let Some(parent) = row
            .get("parent_session_id")
            .or_else(|| row.get("parent_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            self.parent_session_id = Some(parent.to_string());
        }
    }

    fn map_line(
        &mut self,
        row: &Value,
        path: &Path,
        line_pos: u64,
        sink: &mut dyn FnMut(Capture),
    ) -> bool {
        let Some(kind) = row.get("kind").and_then(Value::as_str) else {
            return true;
        };
        if kind == "session_created" {
            self.read_session_created(row);
            return true;
        }
        if kind != "item" {
            return true;
        }
        let Some(item_type) = row.get("type").and_then(Value::as_str) else {
            return true;
        };
        if !matches!(
            item_type,
            "user" | "steering" | "assistant" | "tool_call" | "tool_result"
        ) {
            return true;
        }

        let Some(session_id) = self.session_id.clone() else {
            return false;
        };
        let Some(data) = row.get("data") else {
            return false;
        };
        let timestamp_ms = row.get("ts").and_then(Value::as_u64).unwrap_or(0);
        let turn_id = row
            .get("turn")
            .and_then(Value::as_u64)
            .map(|t| t.to_string());
        let seq = row.get("seq").and_then(Value::as_u64);

        let capture = |delivery_id: String, entry: CaptureEntry| Capture {
            origin: LOCAL_ORIGIN.to_string(),
            harness: HARNESS.to_string(),
            session_id: session_id.clone(),
            parent_session_id: self.parent_session_id.clone(),
            workspace: self.workspace.clone(),
            title: None,
            status: "idle".to_string(),
            delivery_id,
            timestamp_ms,
            turn_id: turn_id.clone(),
            entry: Some(entry),
        };
        let tool = |id: &str, name: Option<&str>, status, text| CaptureEntry {
            kind: HistoryEntryKind::Tool,
            text,
            native_message_id: None,
            tool_call_id: Some(id.to_string()),
            tool_name: name.map(str::to_string),
            tool_status: Some(status),
        };

        match item_type {
            "user" | "steering" => {
                let Some(text) = data
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|t| !t.trim().is_empty())
                else {
                    return true;
                };
                let native_id = seq
                    .map(|s| format!("{session_id}:seq:{s}"))
                    .unwrap_or_else(|| format!("{session_id}:pos:{line_pos}"));
                sink(capture(
                    text_delivery_id(path, line_pos, 0, HistoryEntryKind::User.as_str()),
                    CaptureEntry {
                        kind: HistoryEntryKind::User,
                        text: Some(text.to_string()),
                        native_message_id: Some(native_id),
                        tool_call_id: None,
                        tool_name: None,
                        tool_status: None,
                    },
                ));
            }
            "assistant" => {
                let Some(text) = data
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|t| !t.trim().is_empty())
                else {
                    return true;
                };
                let native_id = seq
                    .map(|s| format!("{session_id}:seq:{s}"))
                    .unwrap_or_else(|| format!("{session_id}:pos:{line_pos}"));
                sink(capture(
                    text_delivery_id(path, line_pos, 0, HistoryEntryKind::Assistant.as_str()),
                    CaptureEntry {
                        kind: HistoryEntryKind::Assistant,
                        text: Some(text.to_string()),
                        native_message_id: Some(native_id),
                        tool_call_id: None,
                        tool_name: None,
                        tool_status: None,
                    },
                ));
            }
            "tool_call" => {
                let (Some(id), Some(name)) = (
                    data.get("call_id").and_then(Value::as_str),
                    data.get("tool_name").and_then(Value::as_str),
                ) else {
                    return false;
                };
                self.tool_names.insert(id.to_string(), name.to_string());
                let input = data
                    .get("arguments_json")
                    .and_then(Value::as_str)
                    .filter(|a| !a.trim().is_empty())
                    .map(|a| {
                        serde_json::from_str::<Value>(a)
                            .map_or_else(|_| a.to_string(), |v| v.to_string())
                    });
                sink(capture(
                    tool_delivery_id(id, "running"),
                    tool(id, Some(name), HistoryToolStatus::Running, input),
                ));
            }
            "tool_result" => {
                let Some(id) = data.get("call_id").and_then(Value::as_str) else {
                    return false;
                };
                let name = data
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .or_else(|| self.tool_names.get(id).map(String::as_str));
                let status = match data.get("status").and_then(Value::as_str) {
                    Some("failed" | "cancelled" | "error") => HistoryToolStatus::Failed,
                    _ => HistoryToolStatus::Completed,
                };
                let output = data
                    .get("preview")
                    .and_then(Value::as_str)
                    .filter(|t| !t.trim().is_empty())
                    .map(str::to_string);
                sink(capture(
                    tool_delivery_id(id, "result"),
                    tool(id, name, status, output),
                ));
            }
            _ => {}
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_and_imports_fx_v2_session_log() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join(".fx/sessions/v2/ses_fx_1");
        std::fs::create_dir_all(&session_dir).unwrap();
        let log_path = session_dir.join("log.jsonl");
        let lines = [
            serde_json::json!({"v":1,"seq":1,"ts":1000,"kind":"session_created","id":"ses_fx_1","workspace":"/tmp/repo","role":"root","host":"app"}),
            serde_json::json!({"v":1,"seq":2,"ts":1001,"kind":"item","turn":1,"type":"user","data":{"text":"Fix tests","images":[],"work_id":null}}),
            serde_json::json!({"v":1,"seq":3,"ts":1002,"kind":"item","turn":1,"type":"assistant_running","data":{"text":"partial"}}),
            serde_json::json!({"v":1,"seq":4,"ts":1003,"kind":"item","turn":1,"type":"tool_call","data":{"call_id":"c1","tool_name":"shell","arguments_json":"{\"command\":\"cargo test\"}"}}),
            serde_json::json!({"v":1,"seq":5,"ts":1004,"kind":"item","turn":1,"type":"tool_result","data":{"call_id":"c1","tool_name":"shell","status":"completed","preview":"ok"}}),
            serde_json::json!({"v":1,"seq":6,"ts":1005,"kind":"item","turn":1,"type":"assistant","data":{"text":"All tests pass."}}),
        ];
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&log_path, &body).unwrap();

        let importer = FxImporter;
        let found = importer.discover(dir.path(), None);
        assert_eq!(found, vec![log_path.clone()]);

        let mut captures = Vec::new();
        let progress = importer
            .import_file(&log_path, 0, &mut |c| captures.push(c))
            .unwrap();
        assert_eq!(progress.skipped, 0);
        assert_eq!(progress.offset, body.len() as u64);
        assert_eq!(captures.len(), 4);
        assert_eq!(captures[0].harness, "fx");
        assert_eq!(captures[0].workspace.as_deref(), Some("/tmp/repo"));
        assert_eq!(
            captures[0].entry.as_ref().unwrap().kind,
            HistoryEntryKind::User
        );
        assert_eq!(
            captures[1].entry.as_ref().unwrap().tool_status,
            Some(HistoryToolStatus::Running)
        );
        assert_eq!(
            captures[2].entry.as_ref().unwrap().tool_status,
            Some(HistoryToolStatus::Completed)
        );
        assert_eq!(
            captures[3].entry.as_ref().unwrap().kind,
            HistoryEntryKind::Assistant
        );
        assert_eq!(
            captures[3].entry.as_ref().unwrap().text.as_deref(),
            Some("All tests pass.")
        );
    }
}
