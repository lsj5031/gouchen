//! What `gc bot` must delete from its chat, and the sweep that deletes it.
//!
//! A Telegram chat with a bot is not end-to-end encrypted, and the bot keeps a
//! copy of every message in its own database. The table here holds message ids
//! only: chat, message, direction, the times, the state and the path of a file
//! the bot itself uploaded. No query text and no document text is stored.
//!
//! The Bot API allows a bot to delete its own messages and, in a private chat,
//! the user's messages, while they are younger than 48 hours. It deletes up to
//! 100 ids in one `deleteMessages` call. A message older than 48 hours cannot be
//! deleted by any right, so a row that reaches the window is marked `expired`
//! once and never retried: a retry cannot succeed.

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection};
use std::path::{Component, PathBuf};

use super::Api;

/// The Bot API's own limit: nothing older than this can be deleted.
pub(super) const DELETE_WINDOW_SECS: i64 = 48 * 60 * 60;
/// `deleteMessages` takes at most 100 ids.
pub(super) const MAX_BATCH: usize = 100;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS bot_messages (
    chat_id    INTEGER NOT NULL,
    message_id INTEGER NOT NULL,
    direction  TEXT NOT NULL CHECK (direction IN ('incoming', 'outgoing')),
    created_at INTEGER NOT NULL,
    delete_at  INTEGER NOT NULL,
    deleted_at INTEGER,
    state      TEXT NOT NULL CHECK (state IN ('pending', 'deleted', 'expired')),
    reason     TEXT,
    file_path  TEXT,
    PRIMARY KEY (chat_id, message_id)
);
CREATE INDEX IF NOT EXISTS bot_messages_due ON bot_messages (state, delete_at);
";

pub(super) fn ensure(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA)?;
    Ok(())
}

/// Which side of the chat a message came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Direction {
    Incoming,
    Outgoing,
}

impl Direction {
    fn as_str(self) -> &'static str {
        match self {
            Direction::Incoming => "incoming",
            Direction::Outgoing => "outgoing",
        }
    }
}

/// One message the Bot API confirmed it sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Sent {
    pub chat_id: i64,
    pub message_id: i64,
    /// The file a local Bot API server holds for this message's upload.
    pub file_path: Option<String>,
}

/// Record one turn: the user's message, and every message the bot sent for it.
/// Returns the number of rows written.
pub(super) fn record_turn(
    conn: &Connection,
    incoming: Option<(i64, i64)>,
    sent: &[Sent],
    delay_secs: u64,
    now: i64,
) -> Result<usize> {
    let delete_at = now + delay_secs as i64;
    let mut written = 0;
    if let Some((chat_id, message_id)) = incoming {
        written += insert(
            conn,
            chat_id,
            message_id,
            Direction::Incoming,
            now,
            delete_at,
            None,
        )?;
    }
    for message in sent {
        written += insert(
            conn,
            message.chat_id,
            message.message_id,
            Direction::Outgoing,
            now,
            delete_at,
            message.file_path.as_deref(),
        )?;
    }
    Ok(written)
}

fn insert(
    conn: &Connection,
    chat_id: i64,
    message_id: i64,
    direction: Direction,
    created_at: i64,
    delete_at: i64,
    file_path: Option<&str>,
) -> Result<usize> {
    if message_id <= 0 {
        // A message the API gave no id for is not a message this chat can show.
        return Ok(0);
    }
    Ok(conn.execute(
        "INSERT INTO bot_messages
             (chat_id, message_id, direction, created_at, delete_at, state, file_path)
         VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6)
         ON CONFLICT(chat_id, message_id) DO NOTHING",
        params![
            chat_id,
            message_id,
            direction.as_str(),
            created_at,
            delete_at,
            file_path
        ],
    )?)
}

/// What one sweep did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Report {
    /// Rows the Bot API took, and their files.
    pub deleted: usize,
    /// Rows that cannot be deleted any more, by age or by a refusal.
    pub expired: usize,
    /// Rows left `pending` for a failure that may pass: network, rate limit.
    pub waiting: usize,
    /// Rows that were still pending after the 48-hour window: a bug.
    pub late: usize,
}

impl Report {
    pub fn quiet(&self) -> bool {
        self.deleted + self.expired + self.waiting + self.late == 0
    }

    pub fn line(&self) -> String {
        format!(
            "cleanup: deleted {}, expired {}, retrying {}",
            self.deleted, self.expired, self.waiting
        )
    }
}

/// One row a sweep may act on.
#[derive(Debug, Clone)]
struct Row {
    chat_id: i64,
    message_id: i64,
    file_path: Option<String>,
}

/// Delete every row whose wait is over, and mark the rows that can never be
/// deleted. `now` is seconds since the epoch, so a test can choose it.
pub(super) fn sweep(conn: &Connection, api: &Api, now: i64) -> Result<Report> {
    sweep_scope(conn, api, now, None, None, true)
}

/// One `🧹 清理消息` press: every waiting row of this chat becomes due now, and
/// goes in the same batches the timer uses. `skip` leaves one message behind,
/// so the popup is answered while the message that carries the button is still
/// there. A row past the 48-hour window is `expired` here too, but it is not a
/// bug: a press can come long after the timer should have run.
pub(super) fn clean_now(
    conn: &Connection,
    api: &Api,
    chat_id: i64,
    now: i64,
    skip: Option<i64>,
) -> Result<Report> {
    conn.execute(
        "UPDATE bot_messages SET delete_at = ?2
         WHERE chat_id = ?1 AND state = 'pending' AND delete_at > ?2
           AND (?3 IS NULL OR message_id <> ?3)",
        params![chat_id, now, skip],
    )?;
    sweep_scope(conn, api, now, Some(chat_id), skip, false)
}

/// The sweep itself: every chat, or one chat when `chat` is set; one message id
/// left for a later pass when `skip` is set; and the `bug:` line only for the
/// timer, where a row that reaches the window means the sweep ran too late.
fn sweep_scope(
    conn: &Connection,
    api: &Api,
    now: i64,
    chat: Option<i64>,
    skip: Option<i64>,
    bug_on_late: bool,
) -> Result<Report> {
    let mut report = Report::default();

    // A row still pending after the window can never be deleted, so it is
    // marked `expired` once with the reason and never retried.
    let mut stmt = conn.prepare(
        "SELECT chat_id, message_id FROM bot_messages
         WHERE state = 'pending' AND created_at + ?1 <= ?2
           AND (?3 IS NULL OR chat_id = ?3)
           AND (?4 IS NULL OR message_id <> ?4)",
    )?;
    let late: Vec<(i64, i64)> = stmt
        .query_map(params![DELETE_WINDOW_SECS, now, chat, skip], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(stmt);
    for (chat_id, message_id) in &late {
        if bug_on_late {
            say!(
                error,
                "bug: message {message_id} in chat {chat_id} is older than 48 hours, so it \
                 can never be deleted. The sweep ran too late."
            );
        }
        finish(
            conn,
            *chat_id,
            *message_id,
            "expired",
            Some("older than the 48-hour delete window"),
            None,
        )?;
        report.late += 1;
        report.expired += 1;
    }

    let mut stmt = conn.prepare(
        "SELECT chat_id, message_id, file_path FROM bot_messages
         WHERE state = 'pending' AND delete_at <= ?1
           AND (?2 IS NULL OR chat_id = ?2)
           AND (?3 IS NULL OR message_id <> ?3)
         ORDER BY chat_id, message_id",
    )?;
    let rows: Vec<Row> = stmt
        .query_map(params![now, chat, skip], |row| {
            Ok(Row {
                chat_id: row.get(0)?,
                message_id: row.get(1)?,
                file_path: row.get(2)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(stmt);

    let mut start = 0;
    while start < rows.len() {
        let chat_id = rows[start].chat_id;
        let mut end = start;
        while end < rows.len() && rows[end].chat_id == chat_id {
            end += 1;
        }
        for chunk in rows[start..end].chunks(MAX_BATCH) {
            delete_chunk(conn, api, chat_id, chunk, now, &mut report)?;
        }
        start = end;
    }
    Ok(report)
}

/// One `deleteMessages` call, and the per-message fallback when it refuses.
fn delete_chunk(
    conn: &Connection,
    api: &Api,
    chat_id: i64,
    chunk: &[Row],
    now: i64,
    report: &mut Report,
) -> Result<()> {
    let ids: Vec<i64> = chunk.iter().map(|row| row.message_id).collect();
    match api.delete_messages(chat_id, &ids) {
        Ok(()) => {
            for row in chunk {
                deleted(conn, row, now, report)?;
            }
        }
        Err(error) if permanent(&error) => {
            // The batch names one message the API will not take, and answers
            // nothing about the rest. One call each keeps every row's own
            // reason, and a permanent refusal is never retried.
            for row in chunk {
                match api.delete_message(chat_id, row.message_id) {
                    Ok(()) => {
                        deleted(conn, row, now, report)?;
                    }
                    Err(one) if permanent(&one) => {
                        let why = reason_of(&one);
                        say!(
                            warn,
                            "cleanup: message {} in chat {chat_id} expired: {why}",
                            row.message_id
                        );
                        finish(
                            conn,
                            row.chat_id,
                            row.message_id,
                            "expired",
                            Some(&why),
                            None,
                        )?;
                        report.expired += 1;
                        drop_file(row);
                    }
                    Err(one) => {
                        say!(
                            warn,
                            "cleanup: message {} in chat {chat_id} waits: {one:#}",
                            row.message_id
                        );
                        report.waiting += 1;
                    }
                }
            }
        }
        Err(error) => {
            // A network failure, a 500 or a rate limit: the next sweep tries
            // the same rows again.
            say!(
                warn,
                "cleanup: {} message(s) in chat {chat_id} wait for the next sweep: {error:#}",
                chunk.len()
            );
            report.waiting += chunk.len();
        }
    }
    Ok(())
}

fn deleted(conn: &Connection, row: &Row, now: i64, report: &mut Report) -> Result<usize> {
    let changed = finish(
        conn,
        row.chat_id,
        row.message_id,
        "deleted",
        None,
        Some(now),
    )?;
    report.deleted += changed;
    drop_file(row);
    Ok(changed)
}

/// The message is gone on Telegram's side (or can never be), so the copy the
/// bot's own Bot API server holds goes too.
fn drop_file(row: &Row) {
    let Some(path) = &row.file_path else {
        return;
    };
    if let Err(error) = remove_file(path) {
        say!(
            warn,
            "cleanup: message {} in chat {} kept its file: {error:#}",
            row.message_id,
            row.chat_id
        );
    }
}

/// Remove the one file the Bot API server named for this message's upload. The
/// path must be absolute and must not climb: never a folder, never a pattern.
fn remove_file(path: &str) -> Result<()> {
    let path = PathBuf::from(path);
    if !path.is_absolute() {
        bail!("{} is not an absolute path", path.display());
    }
    if path
        .components()
        .any(|part| matches!(part, Component::ParentDir))
    {
        bail!("{} climbs out of its folder", path.display());
    }
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("cannot remove {}", path.display())),
    }
}

fn finish(
    conn: &Connection,
    chat_id: i64,
    message_id: i64,
    state: &str,
    reason: Option<&str>,
    deleted_at: Option<i64>,
) -> Result<usize> {
    Ok(conn.execute(
        "UPDATE bot_messages SET state = ?3, reason = ?4, deleted_at = ?5
         WHERE chat_id = ?1 AND message_id = ?2 AND state = 'pending'",
        params![chat_id, message_id, state, reason, deleted_at],
    )?)
}

/// A refusal that no retry can change: too old, already gone, not deletable.
fn permanent(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}").to_ascii_lowercase();
    [
        "message to delete not found",
        "message can't be deleted",
        "message_id_invalid",
        "message is too old",
        "not enough rights",
        "not deletable",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

/// The API's own words, for the row and the log line.
fn reason_of(error: &anyhow::Error) -> String {
    let text = format!("{error:#}");
    let text = text
        .rsplit_once(": ")
        .map(|(_, tail)| tail)
        .unwrap_or(&text);
    text.trim().chars().take(300).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        ensure(&conn).unwrap();
        conn
    }

    #[test]
    fn a_row_keeps_no_text_only_ids() {
        let conn = open();
        record_turn(&conn, Some((7, 1)), &[], 600, 1_000).unwrap();
        let columns: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info('bot_messages')")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for name in &columns {
            assert!(
                [
                    "chat_id",
                    "message_id",
                    "direction",
                    "created_at",
                    "delete_at",
                    "deleted_at",
                    "state",
                    "reason",
                    "file_path"
                ]
                .contains(&name.as_str()),
                "{name} is not a column this table may have"
            );
        }
    }

    #[test]
    fn a_refusal_that_no_retry_can_change_is_permanent() {
        for text in [
            "deleteMessage failed with 400: message to delete not found",
            "deleteMessages failed with 400: message can't be deleted",
            "MESSAGE_ID_INVALID",
            "not enough rights to delete this message",
        ] {
            assert!(permanent(&anyhow::anyhow!(text.to_string())), "{text}");
        }
        for text in [
            "cannot connect: dns error",
            "deleteMessages failed with 500: Internal Server Error",
            "deleteMessages failed with 429: Too Many Requests",
        ] {
            assert!(!permanent(&anyhow::anyhow!(text.to_string())), "{text}");
        }
    }

    #[test]
    fn a_file_outside_an_absolute_path_is_never_removed() {
        assert!(remove_file("relative/file.txt").is_err());
        assert!(remove_file("/tmp/../etc/passwd").is_err());
    }
}
