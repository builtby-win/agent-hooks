//! Live transcript cursors are independent of backfill progress. Read and
//! parse before taking the WAL writer lock, then compare the entire cursor
//! (including the file identity) before committing a batch.
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use agent_hooks_protocol::{stable_hash, Capture, HistoryEntryKind};
use rusqlite::{params, Connection, OptionalExtension, Transaction};

use super::{entry_key, upsert_entry, HistoryWriter, HEAD_BYTES};
use crate::{payload, HistoryError, RecordOutcome};

const MAX_READ: u64 = 8 * 1024 * 1024;

const DDL: &str = "
CREATE TABLE IF NOT EXISTS history_follow (
    session_ref INTEGER PRIMARY KEY REFERENCES sessions(first_seq),
    path TEXT NOT NULL,
    size INTEGER NOT NULL,
    byte_offset INTEGER NOT NULL,
    head_hash TEXT NOT NULL
);";

#[derive(PartialEq)]
struct Cursor {
    path: String,
    size: u64,
    offset: u64,
    head_hash: String,
}

fn cursor(conn: &Connection, hook: &Capture) -> rusqlite::Result<Option<Cursor>> {
    conn.query_row(
        "SELECT path, size, byte_offset, head_hash FROM history_follow
         WHERE session_ref = (SELECT first_seq FROM sessions
             WHERE origin = ?1 AND harness = ?2 AND session_id = ?3)",
        params![hook.origin, hook.harness, hook.session_id],
        |r| {
            Ok(Cursor {
                path: r.get(0)?,
                size: r.get(1)?,
                offset: r.get(2)?,
                head_hash: r.get(3)?,
            })
        },
    )
    .optional()
}

pub(super) struct Batch {
    previous: Option<Cursor>,
    next: Cursor,
    messages: Vec<Capture>,
}

impl HistoryWriter {
    /// Persist appended assistant messages before their triggering hook.
    /// The parser receives only complete lines and their absolute start.
    pub fn record_following(
        &mut self,
        hook: &Capture,
        path: &Path,
        parse: impl FnOnce(u64, &[u8], &mut dyn FnMut(Capture)),
    ) -> Result<RecordOutcome, HistoryError> {
        let batch = self.read_batch(hook, path, parse).ok();
        self.record_inner(hook, batch)
    }

    fn read_batch(
        &self,
        hook: &Capture,
        path: &Path,
        parse: impl FnOnce(u64, &[u8], &mut dyn FnMut(Capture)),
    ) -> Result<Batch, HistoryError> {
        let previous = if self.table_exists("history_follow")? {
            cursor(&self.conn, hook)?
        } else {
            None
        };
        let mut messages = Vec::new();
        let next = read_tail(path, previous.as_ref(), |offset, bytes| {
            parse(offset, bytes, &mut |c| {
                if c.session_id == hook.session_id
                    && c.harness == hook.harness
                    && c.entry
                        .as_ref()
                        .is_some_and(|e| e.kind == HistoryEntryKind::Assistant && e.text.is_some())
                {
                    messages.push(c);
                }
            });
        })?;
        Ok(Batch {
            previous,
            next,
            messages,
        })
    }
}

fn fingerprint(bytes: &[u8]) -> String {
    format!("{:016x}", stable_hash(bytes))
}

fn read_tail(
    path: &Path,
    previous: Option<&Cursor>,
    parse: impl FnOnce(u64, &[u8]),
) -> io::Result<Cursor> {
    let name = path.to_string_lossy().into_owned();
    // Check before opening: a FIFO supplied as a transcript could block a hook.
    match fs::metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(Cursor {
                path: name,
                size: 0,
                offset: 0,
                head_hash: fingerprint(&[]),
            });
        }
        Err(e) => return Err(e),
        Ok(md) if !md.is_file() => return Err(io::ErrorKind::InvalidInput.into()),
        Ok(_) => {}
    }
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    let mut head = vec![0; size.min(HEAD_BYTES) as usize];
    file.read_exact(&mut head)?;
    let mut next = Cursor {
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
        return Ok(next);
    };
    if old.offset == size {
        return Ok(next);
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
    Ok(next)
}

impl Batch {
    pub(super) fn apply(
        &self,
        tx: &mut Transaction<'_>,
        session: i64,
        hook: &Capture,
    ) -> Result<(), HistoryError> {
        if self.previous.as_ref() == Some(&self.next) {
            return Ok(());
        }
        // An optional follow failure must still let the hook itself land.
        let sp = tx.savepoint()?;
        if self.previous.is_none() {
            sp.execute_batch(DDL)?;
        }
        if cursor(&sp, hook)? != self.previous {
            return Ok(());
        }
        let mut pending = if self.messages.is_empty() {
            None
        } else {
            latest_assistant(&sp, session, true)?
        };
        for message in &self.messages {
            let Some(entry) = &message.entry else {
                continue;
            };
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
                pending = None;
            } else {
                upsert_entry(&sp, session, message, entry)?;
            }
        }
        let n = &self.next;
        sp.execute(
            "INSERT OR REPLACE INTO history_follow(session_ref, path, size, byte_offset, head_hash)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![session, n.path, n.size, n.offset, n.head_hash],
        )?;
        sp.commit()?;
        Ok(())
    }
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
    ).optional().map(Option::flatten)
}
