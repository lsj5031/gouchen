//! One document, one hit: copies of the same text share a cluster key.
//!
//! A document from a URL clusters by its URL. A file has no URL, so the same
//! PDF in two folders used to be two documents in every list. Such a file now
//! clusters by a hash of its body: the same text is one document, whatever the
//! file is called and wherever it sits.
//!
//! Normalising is whitespace only: every run of spaces, tabs and newlines
//! becomes one space and the ends are trimmed. Case and punctuation stay as they
//! are. `$184.20` and `$15144` are not the same amount, and an invoice number is
//! not case-insensitive; a normaliser that changed either would merge documents
//! that only look alike.
//!
//! A body under [`FLOOR`] characters is too small to prove a copy. A title and
//! a line of text can be the same in two unrelated documents, so those keep a
//! cluster of their own: it is safer to show a stub twice than to hide one.
//!
//! Nothing is deleted. Every copy keeps its row, its path and its passages; the
//! key only decides how many hits a list shows. So a re-index of one file adds
//! no second location, and a delete of one copy leaves the document standing
//! while another copy exists.

use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use std::path::Path;

/// The fewest characters, after normalising, that can prove a copy. Below
/// this a document keeps a cluster of its own.
pub const FLOOR: usize = 200;
/// The prefix of a body key, so a key can never be mistaken for a URL.
pub const PREFIX: &str = "content:";

/// The body with every run of whitespace turned into one space.
pub fn normalise(body: &str) -> String {
    body.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The file name without its extension, from a path.
pub fn stem_of(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match name.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem.to_string(),
        _ => name.to_string(),
    }
}

/// The cluster key of one file, or `None` when its body is too short to prove a
/// copy.
///
/// The key holds the body **and the file name**. Ten blank consent forms have
/// the same body and different lot numbers in their names; merging them would
/// hide nine of them behind one title. Two copies of one file in two folders
/// have the same name and the same body, so they still merge.
pub fn fingerprint(body: &str, path: &str) -> Option<String> {
    let text = normalise(body);
    if text.chars().count() < FLOOR {
        return None;
    }
    let name = normalise(&stem_of(path));
    Some(format!(
        "{PREFIX}{:016x}",
        hash(&format!("{text}\u{1f}{name}"))
    ))
}

/// FNV-1a, 64-bit. Small, stable, and enough for a few thousand documents: two
/// bodies would need the same characters to collide on purpose.
fn hash(text: &str) -> u64 {
    let mut value: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        value ^= u64::from(*byte);
        value = value.wrapping_mul(0x0000_0100_0000_01b3);
    }
    value
}

/// Add `documents.content_key` and its index when they are not there. The
/// column is NULL on every document that came from a URL: a URL is its key.
pub fn ensure_column(conn: &Connection) -> Result<()> {
    let has: i64 = conn.query_row(
        "SELECT count(*) FROM pragma_table_info('documents') WHERE name = 'content_key'",
        [],
        |row| row.get(0),
    )?;
    if has == 0 {
        conn.execute_batch("ALTER TABLE documents ADD COLUMN content_key TEXT;")?;
    }
    conn.execute_batch("CREATE INDEX IF NOT EXISTS documents_content ON documents (content_key);")?;
    Ok(())
}

/// How much of the index has a key, and how many copies share one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counts {
    /// Documents in the index.
    pub documents: usize,
    /// Documents with a body key (a file with enough text).
    pub keyed: usize,
    /// Files with too little text to prove a copy.
    pub short: usize,
    /// Documents that came from a URL, and so cluster by it.
    pub urls: usize,
    /// Body keys that more than one document shares.
    pub groups: usize,
    /// Documents that are a second or later copy: `sum(size - 1)`.
    pub copies: usize,
    /// The copied groups, largest first: `(key, keys)`.
    pub worst: Vec<(String, Vec<String>)>,
}

/// Write the key of every document that has none. A document with a URL gets
/// NULL: its URL is its key. Runs in one pass over the documents that need it,
/// so a scan that wrote one new file reads one body.
pub fn fill_missing(conn: &Connection) -> Result<usize> {
    ensure_column(conn)?;
    let mut stmt = conn.prepare(
        "SELECT doc_key, body, external_id FROM documents
         WHERE content_key IS NULL AND (source_url IS NULL OR trim(source_url) = '')",
    )?;
    let rows: Vec<(String, String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    drop(stmt);
    let mut written = 0;
    let mut update = conn.prepare("UPDATE documents SET content_key = ?2 WHERE doc_key = ?1")?;
    for (key, body, path) in rows {
        if let Some(fingerprint) = fingerprint(&body, &path) {
            update.execute(params![key, fingerprint])?;
            written += 1;
        } else {
            // A short file is answered, so it is not read again: an empty key
            // means "too short to prove a copy".
            update.execute(params![key, ""])?;
        }
    }
    Ok(written)
}

/// Recompute every key, and report what the index holds. `rebuild` clears the
/// keys first, so a changed normaliser reaches the documents already there.
pub fn rebuild(conn: &Connection) -> Result<Counts> {
    ensure_column(conn)?;
    conn.execute_batch("UPDATE documents SET content_key = NULL;")?;
    fill_missing(conn)?;
    counts(conn)
}

/// What the index holds now.
pub fn counts(conn: &Connection) -> Result<Counts> {
    let mut out = Counts {
        documents: count(conn, "SELECT count(*) FROM documents", None)?,
        keyed: count(
            conn,
            "SELECT count(*) FROM documents WHERE content_key LIKE ?1",
            Some(&format!("{PREFIX}%")),
        )?,
        short: count(
            conn,
            "SELECT count(*) FROM documents WHERE content_key = ''",
            None,
        )?,
        urls: count(
            conn,
            "SELECT count(*) FROM documents
             WHERE source_url IS NOT NULL AND trim(source_url) <> ''",
            None,
        )?,
        ..Counts::default()
    };
    let mut stmt = conn.prepare(
        "SELECT content_key, count(*) AS n FROM documents
         WHERE content_key LIKE ?1
         GROUP BY content_key HAVING n > 1 ORDER BY n DESC, content_key",
    )?;
    let groups: Vec<(String, usize)> = stmt
        .query_map(params![format!("{PREFIX}%")], |row| {
            Ok((row.get(0)?, row.get::<_, i64>(1)? as usize))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(stmt);
    out.groups = groups.len();
    out.copies = groups.iter().map(|(_, n)| n - 1).sum();
    let mut places =
        conn.prepare("SELECT doc_key FROM documents WHERE content_key = ?1 ORDER BY doc_key")?;
    for (key, _) in &groups {
        let keys: Vec<String> = places
            .query_map(params![key], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        out.worst.push((key.clone(), keys));
    }
    Ok(out)
}

fn count(conn: &Connection, sql: &str, param: Option<&str>) -> Result<usize> {
    let value: i64 = match param {
        Some(param) => conn.query_row(sql, params![param], |row| row.get(0))?,
        None => conn.query_row(sql, [], |row| row.get(0))?,
    };
    Ok(value as usize)
}

/// Every place the document of `key` is stored, its own first. One place when
/// the document is alone, and an empty list for a document with no key.
pub fn locations(conn: &Connection, key: &str) -> Result<Vec<String>> {
    ensure_column(conn)?;
    let content: Option<Option<String>> = conn
        .query_row(
            "SELECT content_key FROM documents WHERE doc_key = ?1",
            params![key],
            |row| row.get(0),
        )
        .ok();
    let Some(Some(content)) = content else {
        return Ok(Vec::new());
    };
    if !content.starts_with(PREFIX) {
        return Ok(Vec::new());
    }
    let mut stmt =
        conn.prepare("SELECT doc_key FROM documents WHERE content_key = ?1 ORDER BY doc_key")?;
    let mut out: Vec<String> = stmt
        .query_map(params![content], |row| row.get(0))?
        .collect::<Result<Vec<_>, _>>()?;
    out.sort_by_key(|place| place != key);
    Ok(out)
}

/// `gc dedupe`: what the index holds, and every group of copies.
pub fn run(db: &Path, rebuild_keys: bool) -> Result<()> {
    let conn = Connection::open(db).with_context(|| format!("cannot open {}", db.display()))?;
    crate::vec::load();
    let counts = if rebuild_keys {
        rebuild(&conn)?
    } else {
        fill_missing(&conn)?;
        counts(&conn)?
    };
    say!(info, "documents: {}", counts.documents);
    say!(info, "by url:    {}", counts.urls);
    say!(
        info,
        "by body:   {} ({} too short)",
        counts.keyed,
        counts.short
    );
    say!(
        info,
        "copies:    {} group(s), {} extra document(s)",
        counts.groups,
        counts.copies
    );
    for (_, keys) in &counts.worst {
        say!(info,);
        for key in keys {
            say!(info, "  {key}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn long(prefix: &str) -> String {
        format!(
            "{prefix} {}",
            "the same body repeated for a copy ".repeat(12)
        )
    }

    fn memory() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE documents (doc_key TEXT PRIMARY KEY, source TEXT NOT NULL,
                 external_id TEXT NOT NULL, title TEXT NOT NULL, body TEXT NOT NULL,
                 source_url TEXT, content_key TEXT, created TEXT, updated TEXT);",
        )
        .unwrap();
        conn
    }

    /// A document whose file name is the last part of its key, as a folder row
    /// stores it in `external_id`.
    fn add(conn: &Connection, key: &str, body: &str) {
        let name = key.rsplit(':').next().unwrap_or(key);
        conn.execute(
            "INSERT OR REPLACE INTO documents (doc_key, source, external_id, title, body)
             VALUES (?1, 'folder:inbox', ?2, 'a title', ?3)",
            params![key, name, body],
        )
        .unwrap();
    }

    #[test]
    fn whitespace_does_not_split_a_copy_but_case_and_punctuation_do() {
        let one = long("Statement and tax invoice");
        let broken = one.replace(" ", "\n ");
        assert_eq!(
            fingerprint(&one, "bill.pdf"),
            fingerprint(&broken, "bill.pdf")
        );
        assert_eq!(
            fingerprint(&format!("  {one}  "), "bill.pdf"),
            fingerprint(&one, "bill.pdf")
        );
        assert_ne!(
            fingerprint(&one, "bill.pdf"),
            fingerprint(&one.to_uppercase(), "bill.pdf")
        );
        assert_ne!(
            fingerprint(&format!("{one} Total due: $184.20"), "bill.pdf"),
            fingerprint(&format!("{one} Total due: $15144"), "bill.pdf")
        );
    }

    /// Ten blank consent forms share a body and differ in the lot number in
    /// the file name: they must not merge.
    #[test]
    fn a_different_name_keeps_two_forms_apart() {
        let body = long("Certificate of design work");
        assert_ne!(
            fingerprint(&body, "LOT 1 - Arch COW.pdf"),
            fingerprint(&body, "LOT 3 - Arch COW.pdf")
        );
        // A copy is the same name in another folder, whatever the path.
        assert_eq!(
            fingerprint(&body, "Subdivision/BCO10271427/5. LOT 1 - Arch COW.pdf"),
            fingerprint(&body, "5. LOT 1 - Arch COW.pdf")
        );
        assert_eq!(stem_of("a/b/name.v2.pdf"), "name.v2");
        assert_eq!(stem_of("no extension"), "no extension");
        assert_eq!(stem_of(""), "");
    }

    #[test]
    fn a_stub_is_too_short_to_prove_a_copy() {
        assert_eq!(fingerprint("", "a.pdf"), None);
        assert_eq!(fingerprint("Metro Water bill", "a.pdf"), None);
        assert_eq!(fingerprint(&"x".repeat(FLOOR - 1), "a.pdf"), None);
        assert!(fingerprint(&"x".repeat(FLOOR), "a.pdf").is_some());
        // The floor is on the collapsed text, which keeps one space per gap:
        // 100 one-letter words are 199 characters, 101 are 201.
        assert_eq!(fingerprint(&"x ".repeat(100), "a.pdf"), None);
        assert!(fingerprint(&"x ".repeat(101), "a.pdf").is_some());
    }

    #[test]
    fn two_copies_get_one_key_and_a_stub_gets_none() {
        let conn = memory();
        add(&conn, "folder:onedrive:a.pdf", &long("one"));
        add(&conn, "folder:inbox:a.pdf", &long("one"));
        add(&conn, "folder:onedrive:stub.pdf", "Metro Water bill");
        assert_eq!(fill_missing(&conn).unwrap(), 2);
        let counts = counts(&conn).unwrap();
        assert_eq!(counts.documents, 3);
        assert_eq!(counts.keyed, 2);
        assert_eq!(counts.short, 1);
        assert_eq!(counts.groups, 1);
        assert_eq!(counts.copies, 1);
        assert_eq!(
            locations(&conn, "folder:inbox:a.pdf").unwrap(),
            vec!["folder:inbox:a.pdf", "folder:onedrive:a.pdf"]
        );
        assert!(locations(&conn, "folder:onedrive:stub.pdf")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn running_twice_changes_nothing() {
        let conn = memory();
        add(&conn, "folder:onedrive:a.pdf", &long("one"));
        add(&conn, "folder:inbox:a.pdf", &long("one"));
        fill_missing(&conn).unwrap();
        let first = counts(&conn).unwrap();
        assert_eq!(fill_missing(&conn).unwrap(), 0, "nothing new to read");
        assert_eq!(counts(&conn).unwrap(), first);
        // A re-index of the same file writes the same row, not a second copy.
        add(&conn, "folder:inbox:a.pdf", &long("one"));
        conn.execute(
            "DELETE FROM documents WHERE doc_key = 'folder:inbox:a.pdf'",
            [],
        )
        .unwrap();
        add(&conn, "folder:inbox:a.pdf", &long("one"));
        fill_missing(&conn).unwrap();
        assert_eq!(counts(&conn).unwrap(), first);
    }

    #[test]
    fn a_rebuild_reaches_documents_already_keyed() {
        let conn = memory();
        add(&conn, "folder:onedrive:a.pdf", &long("one"));
        add(&conn, "folder:inbox:a.pdf", &long("one"));
        fill_missing(&conn).unwrap();
        let changed = "a different body, now long enough to key ".repeat(10);
        conn.execute("UPDATE documents SET body = ?1", params![changed])
            .unwrap();
        assert_eq!(rebuild(&conn).unwrap().groups, 1);
        conn.execute("UPDATE documents SET body = 'x'", []).unwrap();
        let counts = rebuild(&conn).unwrap();
        assert_eq!(counts.groups, 0, "two short stubs are not one document");
        assert_eq!(counts.short, 2);
    }
}
