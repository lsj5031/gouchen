//! The OCR text layer of the archive. One row per image resource in
//! `images.db`, with a trigram FTS5 table beside it so the text search can
//! reach it without touching the documents index.

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashSet;
use std::path::Path;

use super::{OcrLine, OcrText};

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS image_text (
    resource_id  TEXT PRIMARY KEY,
    doc_key      TEXT NOT NULL,
    title        TEXT NOT NULL,
    ordinal      INTEGER NOT NULL,
    page         INTEGER NOT NULL,
    text         TEXT NOT NULL,
    lines        TEXT NOT NULL,
    backend      TEXT NOT NULL,
    ms           REAL NOT NULL,
    ocr_at       TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS image_text_doc ON image_text(doc_key);
CREATE VIRTUAL TABLE IF NOT EXISTS image_text_fts USING fts5(
    resource_id UNINDEXED,
    doc_key UNINDEXED,
    title,
    text,
    tokenize='trigram'
);
";

/// One image's text, with the note it came from.
#[derive(Debug, Clone)]
pub struct Record {
    pub resource_id: String,
    pub doc_key: String,
    pub title: String,
    /// Which image of the note this is, 0-based.
    pub ordinal: i64,
    /// Page inside a multi-page file, 1-based.
    pub page: i64,
    pub text: String,
    pub lines: Vec<OcrLine>,
    pub backend: String,
    pub ms: f64,
}

impl Record {
    pub fn new(
        resource_id: &str,
        doc_key: &str,
        title: &str,
        ordinal: i64,
        backend: &str,
        ocr: &OcrText,
        ms: f64,
    ) -> Self {
        Self {
            resource_id: resource_id.to_string(),
            doc_key: doc_key.to_string(),
            title: title.to_string(),
            ordinal,
            page: 1,
            text: ocr.text(),
            lines: ocr.lines.clone(),
            backend: backend.to_string(),
            ms,
        }
    }
}

/// `~/.local/share/corpus/images.db`, beside the text index.
pub fn default_path() -> Result<std::path::PathBuf> {
    let home = std::env::var_os("HOME")
        .context("HOME is not set, so the default images.db path is unknown")?;
    Ok(std::path::PathBuf::from(home).join(".local/share/corpus/images.db"))
}

/// What the removed image vector path left in `images.db`. Dropping the vec0
/// table takes its shadow tables with it; the rest are listed in case an older
/// file left one behind. `images` held the sampled image rows and `meta` the
/// vision model and token settings, both only for that path.
const LEGACY_VECTOR_TABLES: &[&str] = &[
    "image_vec",
    "image_vec_info",
    "image_vec_chunks",
    "image_vec_rowids",
    "image_vec_vector_chunks00",
    "images",
    "meta",
];

pub fn open(path: &Path) -> Result<Connection> {
    // Before the connection opens: sqlite-vec registers as an auto extension,
    // and a vec0 table in the schema cannot be dropped without it.
    crate::vec::load();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let conn = Connection::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    migrate(&conn)?;
    conn.execute_batch(SCHEMA)?;
    Ok(conn)
}

/// Open an existing store without changing it. The query path uses this: no
/// WAL switch, no migration, no VACUUM, so a query cannot write the file.
pub fn open_read_only(path: &Path) -> Result<Connection> {
    Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("cannot open {} for reading", path.display()))
}

/// Delete the OCR rows of the notes that left the index. The trigram rows go
/// with them, so a picture of a deleted note cannot answer a query.
pub fn delete_documents(conn: &Connection, doc_keys: &[String]) -> Result<usize> {
    let mut removed = 0;
    for key in doc_keys {
        removed += conn.execute("DELETE FROM image_text WHERE doc_key = ?1", params![key])?;
        conn.execute(
            "DELETE FROM image_text_fts WHERE doc_key = ?1",
            params![key],
        )?;
    }
    Ok(removed)
}

/// Drops the image vector tables in place. Safe to run on every open: it only
/// removes tables that exist. The OCR rows are not touched.
pub fn migrate(conn: &Connection) -> Result<usize> {
    // vec0 must be registered before one of its tables can be dropped.
    crate::vec::load();
    let mut dropped = 0;
    for name in LEGACY_VECTOR_TABLES {
        if table_exists(conn, name)? {
            conn.execute_batch(&format!("DROP TABLE IF EXISTS \"{name}\""))?;
            dropped += 1;
        }
    }
    if dropped > 0 {
        // Give the space back, so the file shrinks at the upgrade.
        conn.execute_batch("VACUUM")?;
    }
    Ok(dropped)
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
    let found: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE name = ?1",
            params![name],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

pub fn done(conn: &Connection) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare("SELECT resource_id FROM image_text")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<Result<HashSet<_>, _>>()?)
}

pub fn count(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("SELECT count(*) FROM image_text", [], |row| row.get(0))?)
}

pub fn insert(conn: &Connection, record: &Record) -> Result<()> {
    let lines = serde_json::to_string(&record.lines.iter().map(LineJson::from).collect::<Vec<_>>())
        .context("cannot encode the line boxes")?;
    conn.execute(
        "INSERT INTO image_text
            (resource_id, doc_key, title, ordinal, page, text, lines, backend, ms, ocr_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, datetime('now'))
         ON CONFLICT(resource_id) DO UPDATE SET
            doc_key = excluded.doc_key, title = excluded.title, ordinal = excluded.ordinal,
            page = excluded.page, text = excluded.text, lines = excluded.lines,
            backend = excluded.backend, ms = excluded.ms, ocr_at = excluded.ocr_at",
        params![
            record.resource_id,
            record.doc_key,
            record.title,
            record.ordinal,
            record.page,
            record.text,
            lines,
            record.backend,
            record.ms,
        ],
    )?;
    conn.execute(
        "DELETE FROM image_text_fts WHERE resource_id = ?1",
        params![record.resource_id],
    )?;
    conn.execute(
        "INSERT INTO image_text_fts (resource_id, doc_key, title, text) VALUES (?1, ?2, ?3, ?4)",
        params![
            record.resource_id,
            record.doc_key,
            record.title,
            record.text
        ],
    )?;
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
struct LineJson {
    text: String,
    confidence: f32,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl From<&OcrLine> for LineJson {
    fn from(line: &OcrLine) -> Self {
        Self {
            text: line.text.clone(),
            confidence: line.confidence,
            x: line.x,
            y: line.y,
            w: line.w,
            h: line.h,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Hit {
    pub resource_id: String,
    pub doc_key: String,
    pub title: String,
    /// bm25 over the OCR text; lower is better, as in FTS5.
    pub score: f64,
    pub text: String,
}

/// The best OCR rows for a query, best first.
pub fn search(conn: &Connection, query: &str, k: usize) -> Result<Vec<Hit>> {
    let expr = crate::phase0::search::fts_query(query);
    if expr.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT resource_id, doc_key, title, text, rank FROM image_text_fts
         WHERE image_text_fts MATCH ?1 ORDER BY rank LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![expr, k as i64], |row| {
        Ok(Hit {
            resource_id: row.get(0)?,
            doc_key: row.get(1)?,
            title: row.get(2)?,
            text: row.get(3)?,
            score: row.get(4)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Which image of the note a hit is, for the "image 2 of 3" label.
pub fn ordinal(conn: &Connection, resource_id: &str) -> Result<Option<(i64, i64, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT ordinal, page, (SELECT count(*) FROM image_text AS s WHERE s.doc_key = t.doc_key)
         FROM image_text AS t WHERE t.resource_id = ?1",
    )?;
    let mut rows = stmt.query(params![resource_id])?;
    match rows.next()? {
        Some(row) => Ok(Some((row.get(0)?, row.get(1)?, row.get(2)?))),
        None => Ok(None),
    }
}

/// The line of `text` that best matches the query, for the result line.
pub fn matching_line(text: &str, query: &str) -> String {
    let expr = crate::phase0::search::fts_query(query);
    let terms: Vec<String> = expr
        .split(" OR ")
        .map(|term| term.trim_matches('"').to_string())
        .collect();
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    for line in &lines {
        if terms
            .iter()
            .any(|term| !term.is_empty() && line.contains(term))
        {
            return (*line).to_string();
        }
    }
    lines
        .first()
        .map(|line| line.to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn
    }

    fn record(text: &str) -> Record {
        Record {
            resource_id: "abc".into(),
            doc_key: "joplin:note".into(),
            title: "岳父岳母简历".into(),
            ordinal: 0,
            page: 1,
            text: text.into(),
            lines: Vec::new(),
            backend: "test".into(),
            ms: 1.0,
        }
    }

    #[test]
    fn text_from_an_image_is_searchable() {
        let conn = memory();
        insert(&conn, &record("1988.7.～1994.11.安远木材厂工作")).unwrap();
        let hits = search(&conn, "安远木材厂", 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "岳父岳母简历");
    }

    #[test]
    fn a_second_run_replaces_the_row() {
        let conn = memory();
        insert(&conn, &record("first text")).unwrap();
        insert(&conn, &record("second text")).unwrap();
        assert_eq!(count(&conn).unwrap(), 1);
        assert_eq!(search(&conn, "first", 5).unwrap().len(), 0);
        assert_eq!(search(&conn, "second", 5).unwrap().len(), 1);
    }

    #[test]
    fn the_result_line_holds_the_query() {
        let text = "学习简历\n1988.7.～1994.11.安远木材厂工作\n1994.12～2011.6.安远皮防所工作";
        assert_eq!(
            matching_line(text, "木材厂"),
            "1988.7.～1994.11.安远木材厂工作"
        );
    }

    #[test]
    fn the_vector_tables_go_and_the_text_stays() {
        crate::vec::load();
        let conn = memory();
        conn.execute_batch(
            "CREATE VIRTUAL TABLE image_vec USING vec0(embedding float[4]);\n\
             CREATE TABLE images(id INTEGER PRIMARY KEY, resource_id TEXT);\n\
             CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT);",
        )
        .unwrap();
        insert(&conn, &record("1988.7.～1994.11.安远木材厂工作")).unwrap();

        assert_eq!(migrate(&conn).unwrap(), 3);
        assert!(!table_exists(&conn, "image_vec").unwrap());
        assert!(!table_exists(&conn, "images").unwrap());
        assert!(!table_exists(&conn, "meta").unwrap());
        assert_eq!(count(&conn).unwrap(), 1);
        assert_eq!(search(&conn, "安远木材厂", 5).unwrap().len(), 1);

        // A second run finds nothing to drop.
        assert_eq!(migrate(&conn).unwrap(), 0);
    }

    #[test]
    fn the_rows_of_a_deleted_note_go() {
        let conn = memory();
        insert(&conn, &record("安远木材厂 work")).unwrap();
        let mut other = record("other text");
        other.resource_id = "other".into();
        other.doc_key = "joplin:other".into();
        insert(&conn, &other).unwrap();

        let removed = delete_documents(
            &conn,
            &["joplin:note".to_string(), "joplin:other".to_string()],
        )
        .unwrap();
        assert_eq!(removed, 2);
        assert_eq!(count(&conn).unwrap(), 0);
        assert!(search(&conn, "安远木材厂", 5).unwrap().is_empty());
    }

    #[test]
    fn a_read_only_open_does_not_create_the_file() {
        let path =
            std::env::temp_dir().join(format!("gc-images-missing-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        assert!(open_read_only(&path).is_err());
        assert!(!path.exists(), "a read never creates the store");
    }

    #[test]
    fn a_short_query_finds_nothing() {
        let conn = memory();
        insert(&conn, &record("大豆和木浆")).unwrap();
        assert!(search(&conn, "大豆", 5).unwrap().is_empty());
    }
}
