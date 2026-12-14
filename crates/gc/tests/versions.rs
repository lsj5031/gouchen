//! Two versions of one thing in a small index: the default list shows only the
//! newest, `--history` shows both and marks the old one, and the newer one wins
//! even when the older text matches the query better.

use gc::phase0::search::{self, Options};
use rusqlite::{params, Connection};
use std::path::PathBuf;

/// A throwaway directory holding one index.
struct TempDb {
    dir: PathBuf,
}

impl TempDb {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("gc-versions-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self { dir }
    }

    fn path(&self) -> PathBuf {
        self.dir.join("phase0.db")
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn empty_index(db: &TempDb) -> Connection {
    gc::vec::load();
    let conn = Connection::open(db.path()).expect("open index");
    conn.execute_batch(gc::phase0::DOCUMENTS_SCHEMA)
        .expect("documents schema");
    // Three dimensions, so the vectors stay readable in the test.
    conn.execute_batch(&gc::phase0::embed::schema(3))
        .expect("passage schema");
    // The columns a query reads, as the bot adds them: `passages.parent_id`
    // and `documents.content_key`.
    search::ensure_indexes(&conn).expect("indexes");
    conn
}

#[allow(clippy::too_many_arguments)]
fn document(conn: &Connection, doc_key: &str, url: &str, title: &str, body: &str, date: &str) {
    conn.execute(
        "INSERT INTO documents (doc_key, source, external_id, title, body, markup,
            text_bytes, chars, han_chars, is_empty, is_bookmark, source_url,
            parent_id, created, updated)
         VALUES (?1, 'vesper', ?1, ?2, ?3, 'html-stripped', ?4, ?5, 0, 0, 0, ?6, NULL, ?7, NULL)",
        params![
            doc_key,
            title,
            body,
            body.len() as i64,
            body.chars().count() as i64,
            url,
            date
        ],
    )
    .expect("insert document");
}

fn passage(conn: &Connection, doc_key: &str, title: &str, body: &str, vector: [f32; 3]) {
    conn.execute(
        "INSERT INTO passages (doc_key, source, title, body, ordinal)
         VALUES (?1, 'vesper', ?2, ?3, 0)",
        params![doc_key, title, body],
    )
    .expect("insert passage");
    let id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO passage_vec (rowid, embedding) VALUES (?1, ?2)",
        params![id, gc::vec::vector_blob(&vector)],
    )
    .expect("insert vector");
}

const QUERY: &str = "diesel tank rust pressure test";
const URL: &str = "https://example.com/diesel-tank";
const TITLE: &str = "Diesel tank";

/// The old text carries the query six times, the new one once, so BM25 and the
/// vector both prefer the old version.
fn two_versions(db: &TempDb) -> Connection {
    let conn = empty_index(db);
    let old_body = "diesel tank rust pressure test ".repeat(6);
    let new_body =
        "diesel tank rust pressure test comes back once here, then the page talks about something else for a while, so the words repeat no more.".to_string();
    document(
        &conn,
        "vesper:1",
        URL,
        TITLE,
        &old_body,
        "2024-01-01T00:00:00.000Z",
    );
    document(
        &conn,
        "vesper:2",
        URL,
        TITLE,
        &new_body,
        "2026-06-01T00:00:00.000Z",
    );
    passage(&conn, "vesper:1", TITLE, &old_body, [1.0, 0.0, 0.0]);
    passage(&conn, "vesper:2", TITLE, &new_body, [0.6, 0.8, 0.0]);
    conn.execute_batch("INSERT INTO passages_fts(passages_fts) VALUES('rebuild');")
        .expect("rebuild fts");
    conn
}

#[test]
fn default_list_shows_only_the_newest_version() {
    let db = TempDb::new("newest");
    let conn = two_versions(&db);

    let result =
        search::search_with_vector(&conn, QUERY, &[1.0, 0.0, 0.0], 50, 5, Options::default())
            .expect("search");

    assert_eq!(result.fused.len(), 1, "one cluster, one slot");
    assert_eq!(result.fused[0].doc_key, "vesper:2", "the newest version");
    assert_eq!(
        result.fused[0].note.as_deref(),
        Some("newest of 2 versions, an older one matched"),
        "the list says that an older version matched"
    );
    assert_eq!(result.hidden_versions, 1);
    assert!(
        result.bm25.iter().all(|p| p.doc_key == "vesper:2"),
        "the BM25 list shows the newest version too"
    );
}

#[test]
fn history_shows_both_and_marks_the_old_one() {
    let db = TempDb::new("history");
    let conn = two_versions(&db);

    let opts = Options {
        history: true,
        ..Default::default()
    };
    let result =
        search::search_with_vector(&conn, QUERY, &[1.0, 0.0, 0.0], 50, 5, opts).expect("search");

    assert_eq!(result.fused.len(), 2, "both versions");
    assert_eq!(
        result.fused[0].doc_key, "vesper:1",
        "the better match comes first in history mode"
    );
    assert_eq!(
        result.fused[0].note.as_deref(),
        Some("old version 2024-01-01 · superseded by 2026-06-01"),
        "the old version carries both dates"
    );
    assert_eq!(result.fused[1].doc_key, "vesper:2");
    assert_eq!(
        result.fused[1].note.as_deref(),
        Some("newest of 2 versions")
    );
    assert_eq!(result.hidden_versions, 0);
}

#[test]
fn equal_dates_keep_the_later_copy_as_newest() {
    let db = TempDb::new("ties");
    let conn = empty_index(&db);
    let date = "2025-11-01T04:04:00.011Z";
    for key in ["vesper:380", "vesper:2060"] {
        document(
            &conn,
            key,
            "https://example.com/a",
            "A post",
            "same text",
            date,
        );
        passage(&conn, key, "A post", "same text", [1.0, 0.0, 0.0]);
    }
    conn.execute_batch("INSERT INTO passages_fts(passages_fts) VALUES('rebuild');")
        .expect("rebuild fts");

    let vers = search::versions(&conn).expect("versions");
    let first = &vers["vesper:380"];
    let second = &vers["vesper:2060"];
    assert_eq!(first.cluster, second.cluster);
    assert_eq!(first.versions, 2);
    assert_eq!(second.newest_key, "vesper:2060", "the later row wins a tie");

    let result = search::search_with_vector(
        &conn,
        "same text",
        &[1.0, 0.0, 0.0],
        50,
        5,
        Options::default(),
    )
    .expect("search");
    assert_eq!(result.fused.len(), 1);
    assert_eq!(result.fused[0].doc_key, "vesper:2060");
}

#[test]
fn a_document_without_a_url_or_a_body_key_is_a_cluster_of_its_own() {
    assert_eq!(search::cluster_of(None, None, "joplin:1"), "doc:joplin:1");
    assert_eq!(
        search::cluster_of(Some("  "), None, "joplin:2"),
        "doc:joplin:2"
    );
    // A short file answers with an empty key: still its own cluster.
    assert_eq!(
        search::cluster_of(None, Some(""), "folder:inbox:a.pdf"),
        "doc:folder:inbox:a.pdf"
    );
    assert_eq!(
        search::cluster_of(Some("https://example.com/a/ "), None, "vesper:1"),
        "https://example.com/a"
    );
    // The same body is one cluster, whatever file it came from.
    assert_eq!(
        search::cluster_of(None, Some("content:0123456789abcdef"), "folder:inbox:a.pdf"),
        "content:0123456789abcdef"
    );
    // A URL wins: a page and its copy are versions, not copies of one file.
    assert_eq!(
        search::cluster_of(Some("https://x.nz/a"), Some("content:01"), "a"),
        "https://x.nz/a"
    );
}

/// One body, two files, one hit — and `gc show` lists both places.
#[test]
fn two_copies_of_one_file_are_one_hit() {
    let dir = std::env::temp_dir().join(format!("gc-copies-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("phase0.db");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(gc::phase0::DOCUMENTS_SCHEMA).unwrap();
    conn.execute_batch(
        "CREATE TABLE passages (id INTEGER PRIMARY KEY, doc_key TEXT NOT NULL,
             ordinal INTEGER NOT NULL, body TEXT NOT NULL);",
    )
    .unwrap();
    search::ensure_indexes(&conn).unwrap();
    let body = "Statement and tax invoice Metro Water account 4021876 total due 184.20 ".repeat(4);
    // `external_id` is the file name, as a folder scan stores it: the copy key
    // holds that name, not the folder it sits in.
    for (key, source) in [
        ("folder:onedrive:bill.pdf", "folder:onedrive"),
        ("folder:inbox:bill.pdf", "folder:inbox"),
    ] {
        conn.execute(
            "INSERT INTO documents (doc_key, source, external_id, title, body, markup,
                 text_bytes, chars, han_chars, is_empty, is_bookmark)
             VALUES (?1, ?2, 'bill.pdf', 'bill', ?3, '', 0, 0, 0, 0, 0)",
            rusqlite::params![key, source, body],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO passages (doc_key, ordinal, body) VALUES (?1, 0, ?2)",
            rusqlite::params![key, "Metro Water total due 184.20"],
        )
        .unwrap();
    }
    gc::dedupe::fill_missing(&conn).unwrap();
    let vers = search::versions(&conn).unwrap();
    let one = &vers["folder:onedrive:bill.pdf"];
    let two = &vers["folder:inbox:bill.pdf"];
    assert_eq!(one.cluster, two.cluster, "one cluster for one body");
    assert_eq!(one.newest_key, two.newest_key);
    assert_eq!(one.versions, 2);
    let places = gc::dedupe::locations(&conn, "folder:inbox:bill.pdf").unwrap();
    assert_eq!(places.len(), 2);
    assert_eq!(places[0], "folder:inbox:bill.pdf", "its own place first");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The window in which `--recent` can change an order. With half-life 8 years
/// the multiplier is 8/(8 + years), so an older hit keeps its place unless the
/// newer hit scores more than (8 + age_old) / (8 + age_new) times less.
#[test]
fn recent_decay_changes_order_only_inside_its_window() {
    assert!(
        (search::recent_multiplier(8.0) - 0.5).abs() < 1e-12,
        "half at 8 years"
    );
    assert!((search::recent_multiplier(0.0) - 1.0).abs() < 1e-12);
    assert!(
        search::recent_multiplier(1000.0) > 0.0,
        "a very old hit never reaches zero"
    );

    // Two years old and clearly stronger: still first.
    let old_strong = 0.0328 * search::recent_multiplier(2.0);
    let fresh_weak = 0.0091 * search::recent_multiplier(0.02);
    assert!(old_strong > fresh_weak);

    // Inside the window (scores within 2x over 8 years) the order changes.
    let old_close = 0.0190 * search::recent_multiplier(8.0);
    let fresh_close = 0.0120 * search::recent_multiplier(0.0);
    assert!(old_close < fresh_close);

    // Outside it (more than 2x over 8 years) the order holds.
    let old_high = 0.0300 * search::recent_multiplier(8.0);
    let fresh_low = 0.0140 * search::recent_multiplier(0.0);
    assert!(old_high > fresh_low);

    // Age from a stored date: 3,653 days is ten years of 365.25 days.
    let age = search::age_years(Some("1970-01-01T00:00:00.000Z"), 3653.0);
    assert!((age - 10.0).abs() < 0.01, "age was {age}");
    assert_eq!(search::age_years(None, 3653.0), 0.0, "no date, no decay");
}
