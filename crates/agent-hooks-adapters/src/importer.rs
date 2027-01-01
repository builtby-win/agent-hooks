//! Optional transcript backfill: an adapter that can read its harness's
//! on-disk transcripts exposes a [`TranscriptImporter`] through
//! [`crate::HarnessAdapter::transcript_importer`]. Adapters without one are
//! simply not backfilled.
//!
//! # Contract for importers
//!
//! * Stream: [`TranscriptImporter::import_file`] reads line by line and hands
//!   each observation to the sink as an [`agent_hooks_protocol::Capture`].
//! * One *observation* per delivery id, never one per line (a line may carry
//!   text plus several tool parts). Ids must be deterministic so re-imports
//!   are idempotent, see [`text_delivery_id`] and [`tool_delivery_id`].
//! * `native_message_id` / `tool_call_id` come from the transcript's own ids
//!   so backfilled rows merge with live-captured rows.
//! * Only consume complete lines: the returned offset is where the next
//!   import resumes.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use agent_hooks_protocol::{stable_hash, Capture, HistoryEntryKind};

use crate::error::AdapterError;

/// Result of importing one transcript file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ImportProgress {
    /// Byte offset just past the last fully consumed line.
    pub offset: u64,
    /// Lines that looked like messages but could not be mapped.
    pub skipped: u64,
}

/// Parse a bounded slice of complete JSONL rows. The native session id
/// comes from the hook, so a resumed read never needs an unbounded header.
/// Emit user messages only when the harness's prompt hook reports the same
/// `native_message_id`; otherwise every prompt is stored twice. A tool result
/// without a `tool_call_id` stands for tools the hooks already recorded.
pub type FollowParser = fn(&Path, &str, u64, &[u8], &mut dyn FnMut(Capture));

pub fn follow_parser(adapter_id: &str) -> Option<FollowParser> {
    builtin(adapter_id)?.follow_parser()
}

pub fn supports_follow(adapter_id: &str) -> bool {
    follow_parser(adapter_id).is_some()
}

/// For follow parsers of harnesses whose prompt hook already stores every
/// user message under a key the transcript cannot reproduce.
pub(crate) fn is_user_message(capture: &Capture) -> bool {
    capture
        .entry
        .as_ref()
        .is_some_and(|entry| entry.kind == HistoryEntryKind::User)
}

/// Keep absolute byte positions for the same delivery ids as backfill.
pub(crate) fn follow_rows(
    mut offset: u64,
    bytes: &[u8],
) -> impl Iterator<Item = (u64, serde_json::Value)> + '_ {
    bytes
        .split_inclusive(|b| *b == b'\n')
        .filter_map(move |line| {
            let pos = offset;
            offset += line.len() as u64;
            Some((pos, serde_json::from_slice(line).ok()?))
        })
}

pub trait TranscriptImporter: Send + Sync {
    /// Only supported by importers that can resume from a bounded tail.
    fn follow_parser(&self) -> Option<FollowParser> {
        None
    }

    /// `std::env::consts::OS` values (`macos`, `linux`, `windows`) this
    /// importer knows the transcript locations for. `history backfill`
    /// reports `unsupported os` on any other OS instead of scanning.
    fn supported_os(&self) -> &'static [&'static str];

    /// Transcript files under `home`, optionally only those modified at or
    /// after `since`. Order is deterministic.
    fn discover(&self, home: &Path, since: Option<SystemTime>) -> Vec<PathBuf>;

    /// Stream the observations of `path` starting at byte `from_offset`
    /// (always a line boundary previously returned as `offset`) into `sink`.
    fn import_file(
        &self,
        path: &Path,
        from_offset: u64,
        sink: &mut dyn FnMut(Capture),
    ) -> Result<ImportProgress, AdapterError>;

    /// Whether [`Self::tool_outputs`] can look up finished tool outputs for `history repair`.
    fn supports_tool_outputs(&self) -> bool {
        false
    }

    /// Hand the sink every finished tool call in the transcripts under `home`, including those of
    /// subagents: its id, and its output if it has any. A call can come up more than once. `false`
    /// when this importer cannot; `history repair` then leaves the harness alone.
    fn tool_outputs(&self, _home: &Path, _sink: &mut dyn FnMut(&str, Option<String>)) -> bool {
        false
    }
}

/// Importer for a builtin adapter id, if one ships. Add new importers here.
pub(crate) fn builtin(adapter_id: &str) -> Option<Box<dyn TranscriptImporter>> {
    match adapter_id {
        "claude-code" => Some(Box::new(crate::importers::claude_code::ClaudeCodeImporter)),
        "codex" => Some(Box::new(crate::importers::codex::CodexImporter)),
        "omp" => Some(Box::new(crate::importers::omp::OmpImporter)),
        "pi" => Some(Box::new(crate::importers::pi::PiImporter)),
        "antigravity" => Some(Box::new(crate::importers::antigravity::AntigravityImporter)),
        "gemini-cli" => Some(Box::new(crate::importers::gemini_cli::GeminiCliImporter)),
        "cursor" => Some(Box::new(crate::importers::cursor::CursorImporter)),
        "copilot" => Some(Box::new(crate::importers::copilot::CopilotImporter)),
        "kiro" => Some(Box::new(crate::importers::kiro::KiroImporter)),
        "amp" => Some(Box::new(crate::importers::amp::AmpImporter)),
        "muse" => Some(Box::new(crate::importers::muse::MuseImporter)),
        "fx" => Some(Box::new(crate::importers::fx::FxImporter)),
        _ => None,
    }
}

/// Delivery id of a text observation: `part_idx` distinguishes parts of one
/// line, `line_pos` (byte offset of the line start) is stable under resume.
pub fn text_delivery_id(path: &Path, line_pos: u64, part_idx: usize, kind: &str) -> String {
    let path_hash = stable_hash(path.to_string_lossy().as_bytes());
    format!("backfill:{path_hash:016x}:{line_pos}:{part_idx}:{kind}")
}

/// Delivery id of a tool observation; `phase` is `running` or `result`.
pub fn tool_delivery_id(tool_call_id: &str, phase: &str) -> String {
    format!("backfill:{tool_call_id}:{phase}")
}
