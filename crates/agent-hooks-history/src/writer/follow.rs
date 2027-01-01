//! Live transcript cursors are independent of backfill progress. Read and
//! parse before taking the WAL writer lock, then compare the entire cursor
//! (including the file identity) before committing a batch.
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, Instant};

use agent_hooks_protocol::{
    stable_hash, Capture, HistoryEntryKind, HistorySessionKey, HistoryToolStatus,
};
use rusqlite::{
    named_params, params, Connection, OptionalExtension, Transaction, TransactionBehavior,
};

use super::{entry_key, now_ms, table_exists, upsert_entry, HistoryWriter, SeqAlloc, HEAD_BYTES};
use crate::store::{user_version, version_mismatch};
use crate::{payload, HistoryError, RecordOutcome, SCHEMA_VERSION};

const MAX_READ: u64 = 8 * 1024 * 1024;
/// Free sequence numbers left right before a newly inserted tool row of a
/// `history_follow` adapter so late assistant text that introduced it fits
/// right before it in `seq` order.
pub(super) const TOOL_ROOM: i64 = 4;
const MAX_FOLLOW_WAIT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(25);
const MAX_SEEN_TOOLS: usize = 128;
const MAX_NO_WAIT_RACE_RETRIES: usize = 16;

const DDL: &str = "
CREATE TABLE IF NOT EXISTS history_follow (
    session_ref INTEGER PRIMARY KEY REFERENCES sessions(first_seq),
    path TEXT NOT NULL,
    size INTEGER NOT NULL,
    byte_offset INTEGER NOT NULL,
    head_hash TEXT NOT NULL,
    placed INTEGER NOT NULL,
    seen_tools TEXT NOT NULL DEFAULT ''
);";

/// Query selecting one session for [`HistoryWriter::follow_session`].
#[derive(Debug, Clone)]
pub struct FollowQuery {
    pub session: String,
    pub harness: Option<String>,
    pub origin: Option<String>,
    /// Maximum time to wait for a message to appear (capped at 10 seconds).
    pub wait: Duration,
}

#[derive(Clone, PartialEq, Eq)]
struct FileCursor {
    path: String,
    size: u64,
    offset: u64,
    head_hash: String,
}

struct FollowState {
    file: FileCursor,
    placed: i64,
    seen_tools: Vec<String>,
}

fn decode_seen_tools(raw: &str) -> Vec<String> {
    if raw.is_empty() {
        Vec::new()
    } else {
        serde_json::from_str(raw).unwrap_or_default()
    }
}

fn encode_seen_tools(tools: &[String]) -> String {
    if tools.is_empty() {
        String::new()
    } else {
        serde_json::to_string(tools).unwrap_or_default()
    }
}

fn cursor_by_hook(conn: &Connection, hook: &Capture) -> rusqlite::Result<Option<FileCursor>> {
    conn.query_row(
        "SELECT path, size, byte_offset, head_hash FROM history_follow
         WHERE session_ref = (SELECT first_seq FROM sessions
             WHERE origin = ?1 AND harness = ?2 AND session_id = ?3)",
        params![hook.origin, hook.harness, hook.session_id],
        |r| {
            Ok(FileCursor {
                path: r.get(0)?,
                size: r.get(1)?,
                offset: r.get(2)?,
                head_hash: r.get(3)?,
            })
        },
    )
    .optional()
}

fn cursor_by_ref(conn: &Connection, session: i64) -> rusqlite::Result<Option<FollowState>> {
    conn.query_row(
        "SELECT path, size, byte_offset, head_hash, placed, seen_tools
         FROM history_follow WHERE session_ref = ?1",
        [session],
        |r| {
            let seen: String = r.get(5)?;
            Ok(FollowState {
                file: FileCursor {
                    path: r.get(0)?,
                    size: r.get(1)?,
                    offset: r.get(2)?,
                    head_hash: r.get(3)?,
                },
                placed: r.get(4)?,
                seen_tools: decode_seen_tools(&seen),
            })
        },
    )
    .optional()
}

fn session_max_seq(conn: &Connection, session: i64) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COALESCE(MAX(seq), ?1) FROM entries WHERE session_ref = ?1",
        [session],
        |r| r.get(0),
    )
}

fn lowest_tool_above(
    conn: &Connection,
    session: i64,
    placed: i64,
) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT seq FROM entries
         WHERE session_ref = ?1 AND kind = 'tool' AND seq > ?2
         ORDER BY seq ASC LIMIT 1",
        params![session, placed],
        |r| r.get(0),
    )
    .optional()
}

/// First unused seq strictly below `tool_seq` and strictly above `placed` and
/// every existing entry or session of any session.
fn free_seq_before(conn: &Connection, tool_seq: i64, placed: i64) -> rusqlite::Result<Option<i64>> {
    let prev: i64 = conn.query_row(
        "SELECT MAX(
            COALESCE((SELECT MAX(seq) FROM entries WHERE seq < ?1), 0),
            COALESCE((SELECT MAX(first_seq) FROM sessions WHERE first_seq < ?1), 0),
            ?2
        )",
        params![tool_seq, placed],
        |r| r.get(0),
    )?;
    let candidate = prev + 1;
    Ok((candidate < tool_seq).then_some(candidate))
}

enum Item {
    Message(Box<Capture>),
    ToolUse(String),
    /// A finished tool the transcript gives no call id for.
    UnidentifiedTool,
}

pub(super) struct Batch {
    previous: Option<FileCursor>,
    next: FileCursor,
    reset: bool,
    items: Vec<Item>,
}

enum ApplyOutcome {
    NoChange,
    Applied { added: u64 },
    Race(Option<FileCursor>),
}

impl HistoryWriter {
    /// Persist appended messages before their triggering hook.
    /// The parser receives only complete lines and their absolute start.
    pub fn record_following(
        &mut self,
        hook: &Capture,
        path: &Path,
        parse: impl FnOnce(u64, &[u8], &mut dyn FnMut(Capture)),
    ) -> Result<RecordOutcome, HistoryError> {
        let batch = self.read_batch(hook, path, parse).ok();
        self.record_inner(hook, batch, true)
    }

    /// Continue a followed session's stored transcript cursor, storing newly
    /// completed messages exactly as a hook would. Returns the
    /// number of messages stored or adopted (`0` if the session has no cursor,
    /// its harness has no live parser, or nothing new arrived before
    /// `query.wait` elapsed). Holds no database lock or open transaction while
    /// waiting.
    pub fn follow_session<F>(
        &mut self,
        query: &FollowQuery,
        mut parser_for: impl FnMut(&str) -> Option<F>,
    ) -> Result<u64, HistoryError>
    where
        F: Fn(&Path, &str, u64, &[u8], &mut dyn FnMut(Capture)),
    {
        if query.session.is_empty() {
            return Err(HistoryError::InvalidArgument(
                "session must not be empty".into(),
            ));
        }
        let Some((key, session_ref)) = resolve_session(&self.conn, query)? else {
            return Ok(0);
        };
        let Some(parse) = parser_for(&key.harness) else {
            return Ok(0);
        };
        if !self.table_exists("history_follow")? {
            return Ok(0);
        }
        let Some(state) = cursor_by_ref(&self.conn, session_ref)? else {
            return Ok(0);
        };

        let mut cur = state.file;
        let wait = query.wait.min(MAX_FOLLOW_WAIT);
        let deadline = Instant::now() + wait;
        let mut race_retries = 0usize;

        loop {
            let path = Path::new(&cur.path).to_path_buf();
            let batch = read_batch_for(
                &key.session_id,
                &key.harness,
                Some(cur.clone()),
                &path,
                |offset, bytes, sink| parse(&path, &key.session_id, offset, bytes, sink),
            )?;

            if batch.previous.as_ref() != Some(&batch.next) {
                let mut tx = self
                    .conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)?;
                let found = user_version(&tx)?;
                if found != SCHEMA_VERSION {
                    return Err(version_mismatch(found));
                }
                match batch.apply_inner(&mut tx, session_ref, None)? {
                    ApplyOutcome::Applied { added } => {
                        if added > 0 {
                            tx.execute(
                                "UPDATE index_meta SET last_persisted_ms = ?1 WHERE id = 1",
                                [now_ms()],
                            )?;
                        }
                        tx.commit()?;
                        cur = batch.next;
                        if added > 0 {
                            return Ok(added);
                        }
                    }
                    ApplyOutcome::NoChange => {
                        tx.commit()?;
                    }
                    ApplyOutcome::Race(Some(new_cur)) => {
                        drop(tx);
                        cur = new_cur;
                        if Instant::now() < deadline
                            || (wait.is_zero() && race_retries < MAX_NO_WAIT_RACE_RETRIES)
                        {
                            race_retries += 1;
                            continue;
                        }
                        return Ok(0);
                    }
                    ApplyOutcome::Race(None) => return Ok(0),
                }
            }

            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Ok(0);
                }
                std::thread::sleep(POLL_INTERVAL.min(remaining));
                if file_size(Path::new(&cur.path))? > cur.size {
                    break;
                }
            }
        }
    }

    fn read_batch(
        &self,
        hook: &Capture,
        path: &Path,
        parse: impl FnOnce(u64, &[u8], &mut dyn FnMut(Capture)),
    ) -> Result<Batch, HistoryError> {
        let previous = if self.table_exists("history_follow")? {
            cursor_by_hook(&self.conn, hook)?
        } else {
            None
        };
        read_batch_for(&hook.session_id, &hook.harness, previous, path, parse)
    }
}

fn resolve_session(
    conn: &Connection,
    q: &FollowQuery,
) -> Result<Option<(HistorySessionKey, i64)>, HistoryError> {
    let mut stmt = conn.prepare(
        "SELECT origin, harness, session_id, first_seq FROM sessions
         WHERE session_id = :session
           AND (:harness IS NULL OR harness = :harness)
           AND (:origin IS NULL OR origin = :origin)
         ORDER BY first_seq ASC",
    )?;
    let mut found = stmt
        .query_map(
            named_params! {
                ":session": q.session,
                ":harness": q.harness,
                ":origin": q.origin,
            },
            |row| {
                Ok((
                    HistorySessionKey {
                        origin: row.get(0)?,
                        harness: row.get(1)?,
                        session_id: row.get(2)?,
                    },
                    row.get::<_, i64>(3)?,
                ))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    match found.len() {
        0 => Ok(None),
        1 => Ok(Some(found.remove(0))),
        _ => Err(HistoryError::AmbiguousSession(
            found.into_iter().map(|(key, _)| key).collect(),
        )),
    }
}

fn read_batch_for(
    session_id: &str,
    harness: &str,
    previous: Option<FileCursor>,
    path: &Path,
    parse: impl FnOnce(u64, &[u8], &mut dyn FnMut(Capture)),
) -> Result<Batch, HistoryError> {
    let mut items = Vec::new();
    let (next, reset) = read_tail(path, previous.as_ref(), |offset, bytes| {
        parse(offset, bytes, &mut |c| {
            if c.session_id != session_id || c.harness != harness {
                return;
            }
            let Some(entry) = &c.entry else { return };
            if entry.kind != HistoryEntryKind::Tool {
                if entry.text.is_some() {
                    items.push(Item::Message(Box::new(c)));
                }
                return;
            }
            let running = entry.tool_status == Some(HistoryToolStatus::Running);
            match &entry.tool_call_id {
                Some(id) if running => items.push(Item::ToolUse(id.clone())),
                None if !running => items.push(Item::UnidentifiedTool),
                _ => {}
            }
        });
    })?;
    Ok(Batch {
        previous,
        next,
        reset,
        items,
    })
}

fn file_size(path: &Path) -> io::Result<u64> {
    match fs::metadata(path) {
        Ok(md) if md.is_file() => Ok(md.len()),
        Ok(_) => Err(io::ErrorKind::InvalidInput.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e),
    }
}

fn fingerprint(bytes: &[u8]) -> String {
    format!("{:016x}", stable_hash(bytes))
}

fn read_tail(
    path: &Path,
    previous: Option<&FileCursor>,
    parse: impl FnOnce(u64, &[u8]),
) -> io::Result<(FileCursor, bool)> {
    let name = path.to_string_lossy().into_owned();
    // Check before opening: a FIFO supplied as a transcript could block a hook.
    match fs::metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let next = FileCursor {
                path: name,
                size: 0,
                offset: 0,
                head_hash: fingerprint(&[]),
            };
            let reset = previous != Some(&next);
            return Ok((next, reset));
        }
        Err(e) => return Err(e),
        Ok(md) if !md.is_file() => return Err(io::ErrorKind::InvalidInput.into()),
        Ok(_) => {}
    }
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    let mut head = vec![0; size.min(HEAD_BYTES) as usize];
    file.read_exact(&mut head)?;
    let mut next = FileCursor {
        path: name,
        size,
        offset: size,
        head_hash: fingerprint(&head),
    };
    // Compare only the old prefix: appending to a short file grows its head.
    let Some(old) = previous.filter(|old| {
        old.path == next.path
            && old.offset <= old.size
            && size >= old.size
            && old.head_hash == fingerprint(&head[..old.size.min(HEAD_BYTES) as usize])
    }) else {
        return Ok((next, true));
    };
    if old.offset == size {
        return Ok((next, false));
    }

    // Count the fingerprint against the budget. The first byte of a
    // skipped-to window might be inside a UTF-8 character or a JSON value.
    let start = if size <= MAX_READ {
        old.offset
    } else {
        old.offset.max(size - (MAX_READ - HEAD_BYTES))
    };
    let mut bytes = vec![0; (size - start) as usize];
    if start < head.len() as u64 {
        let prefix = &head[start as usize..];
        bytes[..prefix.len()].copy_from_slice(prefix);
        file.read_exact(&mut bytes[prefix.len()..])?;
    } else {
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut bytes)?;
    }
    next.offset = old.offset;
    if let Some(last) = bytes.iter().rposition(|b| *b == b'\n') {
        let first = if start > old.offset {
            bytes.iter().position(|b| *b == b'\n').unwrap() + 1
        } else {
            0
        };
        next.offset = start + last as u64 + 1;
        parse(start + first as u64, &bytes[first..last + 1]);
    }
    Ok((next, false))
}

impl Batch {
    pub(super) fn apply(
        &self,
        tx: &mut Transaction<'_>,
        session: i64,
        hook: Option<&Capture>,
    ) -> Result<(), HistoryError> {
        self.apply_inner(tx, session, hook).map(drop)
    }

    fn apply_inner(
        &self,
        tx: &mut Transaction<'_>,
        session: i64,
        hook: Option<&Capture>,
    ) -> Result<ApplyOutcome, HistoryError> {
        if self.previous.as_ref() == Some(&self.next) {
            return Ok(ApplyOutcome::NoChange);
        }
        // An optional follow failure must still let the hook itself land.
        let sp = tx.savepoint()?;
        if self.previous.is_none() {
            sp.execute_batch(DDL)?;
        }
        let current = cursor_by_ref(&sp, session)?;
        if current.as_ref().map(|s| &s.file) != self.previous.as_ref() {
            return Ok(ApplyOutcome::Race(current.map(|s| s.file)));
        }

        let (mut placed, mut seen_tools) = if self.reset {
            (session_max_seq(&sp, session)?, Vec::new())
        } else if let Some(state) = current {
            (state.placed, state.seen_tools)
        } else {
            (session_max_seq(&sp, session)?, Vec::new())
        };

        let has_message = self
            .items
            .iter()
            .any(|item| matches!(item, Item::Message(_)));
        let mut pending = if has_message {
            latest_assistant(&sp, session, true)?
        } else {
            None
        };
        let stop_text = hook
            .and_then(|h| h.entry.as_ref())
            .filter(|e| e.kind == HistoryEntryKind::Assistant && e.native_message_id.is_none())
            .and_then(|e| e.text.as_deref());

        let mut added = 0u64;
        for (idx, item) in self.items.iter().enumerate() {
            match item {
                Item::ToolUse(call_id) => {
                    let key = format!("tool:{call_id}");
                    let tool_seq: Option<i64> = sp
                        .query_row(
                            "SELECT seq FROM entries WHERE session_ref = ?1 AND entry_key = ?2",
                            params![session, key],
                            |r| r.get(0),
                        )
                        .optional()?;
                    if let Some(seq) = tool_seq {
                        placed = placed.max(seq);
                        seen_tools.retain(|id| id != call_id);
                    } else if !seen_tools.iter().any(|id| id == call_id) {
                        seen_tools.push(call_id.clone());
                        if seen_tools.len() > MAX_SEEN_TOOLS {
                            seen_tools.remove(0);
                        }
                    }
                }
                // Its hooks ran before this line was written, so later
                // messages belong after every tool recorded so far.
                Item::UnidentifiedTool => {
                    placed = sp.query_row(
                        "SELECT MAX(?2, COALESCE(MAX(seq), 0)) FROM entries
                         WHERE session_ref = ?1 AND kind = 'tool'",
                        params![session, placed],
                        |r| r.get(0),
                    )?;
                }
                Item::Message(message) => {
                    let Some(entry) = &message.entry else {
                        continue;
                    };
                    if entry.kind == HistoryEntryKind::User {
                        // A reply never adopts a Stop from before this prompt.
                        pending = None;
                    }
                    if let Some((seq, _)) = pending.as_ref().filter(|(_, text)| {
                        entry
                            .text
                            .as_deref()
                            .is_some_and(|t| t.trim() == text.trim())
                    }) {
                        // Keep the Stop's position. Re-key even an id-less rollout
                        // item so a second identical message cannot adopt it again.
                        sp.execute(
                            "UPDATE entries SET entry_key = ?2, native_message_id = ?3 WHERE seq = ?1",
                            params![seq, entry_key(message, entry), entry.native_message_id],
                        )?;
                        let seq = *seq;
                        pending = None;
                        placed = placed.max(seq);
                        added += 1;
                    } else {
                        // A turn-ending Stop summary always belongs after tools
                        // that ran during the turn, even if a tool's call line
                        // was not present in the transcript.
                        let is_stop_final = idx + 1 == self.items.len()
                            && stop_text.is_some_and(|st| {
                                entry.text.as_deref().is_some_and(|t| t.trim() == st.trim())
                            });
                        let alloc = if is_stop_final {
                            SeqAlloc::Append
                        } else if let Some(tool_seq) = lowest_tool_above(&sp, session, placed)? {
                            match free_seq_before(&sp, tool_seq, placed)? {
                                Some(seq) => SeqAlloc::At(seq),
                                None => SeqAlloc::Append,
                            }
                        } else {
                            SeqAlloc::Append
                        };
                        let (seq, inserted) = upsert_entry(&sp, session, message, entry, alloc)?;
                        placed = placed.max(seq);
                        if inserted {
                            added += 1;
                        }
                    }
                }
            }
        }
        let n = &self.next;
        sp.execute(
            "INSERT OR REPLACE INTO history_follow
                 (session_ref, path, size, byte_offset, head_hash, placed, seen_tools)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                session,
                n.path,
                n.size,
                n.offset,
                n.head_hash,
                placed,
                encode_seen_tools(&seen_tools),
            ],
        )?;
        sp.commit()?;
        Ok(ApplyOutcome::Applied { added })
    }
}

/// If the transcript already passed this tool's `tool_use` line before the
/// hook inserted its row, catch `placed` up to the inserted row now.
pub(super) fn mark_tool_inserted(
    tx: &mut Transaction<'_>,
    session: i64,
    call_id: &str,
    seq: i64,
) -> Result<(), HistoryError> {
    if !table_exists(tx, "history_follow")? {
        return Ok(());
    }
    let sp = tx.savepoint()?;
    let Some(mut state) = cursor_by_ref(&sp, session)? else {
        return Ok(());
    };
    let before = state.seen_tools.len();
    state.seen_tools.retain(|id| id != call_id);
    if state.seen_tools.len() == before {
        return Ok(());
    }
    let placed = state.placed.max(seq);
    sp.execute(
        "UPDATE history_follow SET placed = ?2, seen_tools = ?3 WHERE session_ref = ?1",
        params![session, placed, encode_seen_tools(&state.seen_tools)],
    )?;
    sp.commit()?;
    Ok(())
}

/// A user row ends the search. Only a hook-originated, unidentified message
/// can be adopted by the transcript, never another transcript occurrence.
pub(super) fn latest_assistant(
    conn: &Connection,
    session: i64,
    only_stop: bool,
) -> rusqlite::Result<Option<(i64, String)>> {
    conn.query_row(
        "SELECT seq, kind, native_message_id IS NULL AND entry_key NOT LIKE 'delivery:backfill:%', text
         FROM entries WHERE session_ref = ?1 AND kind IN ('assistant', 'user')
         ORDER BY seq DESC LIMIT 1",
        [session],
        |r| {
            if r.get::<_, String>(1)? != "assistant" || (only_stop && !r.get::<_, bool>(2)?) {
                return Ok(None);
            }
            let seq = r.get(0)?;
            Ok(payload::decode(r.get_ref(3)?)?.map(|text| (seq, text)))
        },
    )
    .optional()
    .map(Option::flatten)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{init_store, HistoryReader, MessagesQuery};
    use agent_hooks_protocol::{CaptureEntry, LOCAL_ORIGIN};
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn make_capture(session: &str, delivery: &str, entry: Option<CaptureEntry>) -> Capture {
        Capture {
            origin: LOCAL_ORIGIN.into(),
            harness: "claude-code".into(),
            session_id: session.into(),
            parent_session_id: None,
            workspace: None,
            title: None,
            status: "running".into(),
            delivery_id: delivery.into(),
            timestamp_ms: 1_700_000_000_000,
            turn_id: None,
            entry,
        }
    }

    fn user_entry(text: &str) -> CaptureEntry {
        CaptureEntry {
            kind: HistoryEntryKind::User,
            text: Some(text.into()),
            native_message_id: None,
            tool_call_id: None,
            tool_name: None,
            tool_status: None,
        }
    }

    fn tool_entry(id: &str) -> CaptureEntry {
        CaptureEntry {
            kind: HistoryEntryKind::Tool,
            text: Some("{}".into()),
            native_message_id: None,
            tool_call_id: Some(id.into()),
            tool_name: Some("Read".into()),
            tool_status: Some(HistoryToolStatus::Running),
        }
    }

    /// Minimal line parser for unit tests: `A:<id>:<text>` emits an assistant
    /// message, `T:<call_id>` emits a running tool_use, anything else is noise.
    fn test_parse(
        _path: &Path,
        session: &str,
        offset: u64,
        bytes: &[u8],
        sink: &mut dyn FnMut(Capture),
    ) {
        let mut pos = offset;
        for raw in bytes.split_inclusive(|b| *b == b'\n') {
            let line = std::str::from_utf8(raw).unwrap().trim_end_matches('\n');
            if let Some(rest) = line.strip_prefix("A:") {
                let (id, text) = rest.split_once(':').unwrap();
                sink(make_capture(
                    session,
                    &format!("backfill:{pos}"),
                    Some(CaptureEntry {
                        kind: HistoryEntryKind::Assistant,
                        text: Some(text.into()),
                        native_message_id: Some(id.into()),
                        tool_call_id: None,
                        tool_name: None,
                        tool_status: None,
                    }),
                ));
            } else if let Some(call_id) = line.strip_prefix("T:") {
                sink(make_capture(
                    session,
                    &format!("backfill:{call_id}:running"),
                    Some(tool_entry(call_id)),
                ));
            }
            pos += raw.len() as u64;
        }
    }

    fn append(path: &Path, text: &str) {
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    #[test]
    fn tool_without_room_falls_back_to_appending_and_never_collides() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = dir.path().join("history");
        init_store(&store).unwrap();
        let mut writer = HistoryWriter::open(&store).unwrap();
        let transcript = dir.path().join("s1.jsonl");

        // s1 starts with a cursor: session seq=1, user seq=2, placed=1.
        writer
            .record_following(
                &make_capture("s1", "d1", Some(user_entry("go"))),
                &transcript,
                |off, bytes, sink| test_parse(&transcript, "s1", off, bytes, sink),
            )
            .unwrap();
        // Another session occupies seq=3 with its own sessions.first_seq.
        writer.record(&make_capture("s2", "d1", None)).unwrap();
        // s1 gets a tool row WITHOUT history_follow room (e.g. older binary): seq=4.
        writer
            .record(&make_capture("s1", "d2", Some(tool_entry("toolu_old"))))
            .unwrap();

        // Late assistant message must NOT steal seq=3 (owned by s2) and must
        // append at seq=5 instead.
        append(&transcript, "A:a1:late intro\n");
        let added = writer
            .follow_session(
                &FollowQuery {
                    session: "s1".into(),
                    harness: None,
                    origin: None,
                    wait: Duration::ZERO,
                },
                |_| Some(test_parse),
            )
            .unwrap();
        assert_eq!(added, 1);

        let reader = HistoryReader::open(&store).unwrap();
        let items = reader
            .messages(&MessagesQuery {
                session: "s1".into(),
                ..Default::default()
            })
            .unwrap()
            .items;
        let summary: Vec<(i64, HistoryEntryKind)> = items.iter().map(|e| (e.seq, e.kind)).collect();
        assert_eq!(
            summary,
            vec![
                (2, HistoryEntryKind::User),
                (4, HistoryEntryKind::Tool),
                (5, HistoryEntryKind::Assistant),
            ]
        );

        // Also check when tool_seq - 1 is occupied by an entry of the same session.
        let t3 = dir.path().join("s3.jsonl");
        writer
            .record_following(
                &make_capture("s3", "d1", Some(user_entry("hi"))),
                &t3,
                |off, bytes, sink| test_parse(&t3, "s3", off, bytes, sink),
            )
            .unwrap();
        // s3 session=6, user=7; tool without room lands at 8.
        writer
            .record(&make_capture("s3", "d2", Some(tool_entry("toolu_3"))))
            .unwrap();
        append(&t3, "A:a3:late 3\n");
        let added = writer
            .follow_session(
                &FollowQuery {
                    session: "s3".into(),
                    harness: None,
                    origin: None,
                    wait: Duration::ZERO,
                },
                |_| Some(test_parse),
            )
            .unwrap();
        assert_eq!(added, 1);
        let items = reader
            .messages(&MessagesQuery {
                session: "s3".into(),
                ..Default::default()
            })
            .unwrap()
            .items;
        assert_eq!(
            items.iter().map(|e| (e.seq, e.kind)).collect::<Vec<_>>(),
            vec![
                (7, HistoryEntryKind::User),
                (8, HistoryEntryKind::Tool),
                (9, HistoryEntryKind::Assistant),
            ]
        );
    }

    #[test]
    fn room_overflow_fills_reserved_slots_then_appends() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = dir.path().join("history");
        init_store(&store).unwrap();
        let mut writer = HistoryWriter::open(&store).unwrap();
        let transcript = dir.path().join("s1.jsonl");

        writer
            .record_following(
                &make_capture("s1", "d1", Some(user_entry("go"))),
                &transcript,
                |off, bytes, sink| test_parse(&transcript, "s1", off, bytes, sink),
            )
            .unwrap();
        // New tool with room: skips 3, 4, 5, 6 and lands at 7.
        writer
            .record_following(
                &make_capture("s1", "d2", Some(tool_entry("toolu_1"))),
                &transcript,
                |off, bytes, sink| test_parse(&transcript, "s1", off, bytes, sink),
            )
            .unwrap();

        for i in 1..=5 {
            append(&transcript, &format!("A:m{i}:msg {i}\n"));
        }
        let added = writer
            .follow_session(
                &FollowQuery {
                    session: "s1".into(),
                    harness: None,
                    origin: None,
                    wait: Duration::ZERO,
                },
                |_| Some(test_parse),
            )
            .unwrap();
        assert_eq!(added, 5);

        let reader = HistoryReader::open(&store).unwrap();
        let items = reader
            .messages(&MessagesQuery {
                session: "s1".into(),
                ..Default::default()
            })
            .unwrap()
            .items;
        assert_eq!(
            items.iter().map(|e| (e.seq, e.kind)).collect::<Vec<_>>(),
            vec![
                (2, HistoryEntryKind::User),
                (3, HistoryEntryKind::Assistant),
                (4, HistoryEntryKind::Assistant),
                (5, HistoryEntryKind::Assistant),
                (6, HistoryEntryKind::Assistant),
                (7, HistoryEntryKind::Tool),
                (8, HistoryEntryKind::Assistant),
            ]
        );
    }

    #[test]
    fn follow_retries_from_new_cursor_when_losing_race_to_partial_advance() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = dir.path().join("history");
        init_store(&store).unwrap();
        let mut writer = HistoryWriter::open(&store).unwrap();
        let transcript = dir.path().join("s1.jsonl");

        writer
            .record_following(
                &make_capture("s1", "d1", Some(user_entry("go"))),
                &transcript,
                |off, bytes, sink| test_parse(&transcript, "s1", off, bytes, sink),
            )
            .unwrap();
        writer
            .record_following(
                &make_capture("s1", "d2", Some(tool_entry("toolu_1"))),
                &transcript,
                |off, bytes, sink| test_parse(&transcript, "s1", off, bytes, sink),
            )
            .unwrap();

        let noise = "NOISE:ignored\n";
        append(&transcript, noise);
        let noise_len = noise.len() as u64;
        let noise_hash = fingerprint(noise.as_bytes());
        append(&transcript, "A:a1:after race\n");

        // On the first parse pass, another writer advances the DB cursor past
        // only the noise line. The losing follow must retry from that new
        // cursor and still store `a1` instead of dropping it.
        let calls = AtomicUsize::new(0);
        let store_for_race = store.clone();
        let added = writer
            .follow_session(
                &FollowQuery {
                    session: "s1".into(),
                    harness: None,
                    origin: None,
                    wait: Duration::ZERO,
                },
                |_| {
                    Some(|path: &Path, session: &str, offset: u64, bytes: &[u8], sink: &mut dyn FnMut(Capture)| {
                        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                            let other = HistoryWriter::open(&store_for_race).unwrap();
                            other
                                .conn
                                .execute(
                                    "UPDATE history_follow SET size = ?1, byte_offset = ?1, head_hash = ?2",
                                    params![noise_len, noise_hash],
                                )
                                .unwrap();
                        }
                        test_parse(path, session, offset, bytes, sink);
                    })
                },
            )
            .unwrap();
        assert_eq!(added, 1);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        let reader = HistoryReader::open(&store).unwrap();
        let items = reader
            .messages(&MessagesQuery {
                session: "s1".into(),
                ..Default::default()
            })
            .unwrap()
            .items;
        assert_eq!(
            items.iter().map(|e| (e.seq, e.kind)).collect::<Vec<_>>(),
            vec![
                (2, HistoryEntryKind::User),
                (3, HistoryEntryKind::Assistant),
                (7, HistoryEntryKind::Tool),
            ]
        );
        assert_eq!(items[1].text.as_deref(), Some("after race"));
    }
}
