//! The XPostSaver connector: identity, re-import, digest cursor and search.

use anyhow::Result;
use gc::config;
use gc::phase0::search;
use gc::xposts::{self, Sync};
use rusqlite::{params, Connection};
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gc-xposts-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("phase0.db")
}

fn documents(conn: &Connection, source: &str) -> i64 {
    conn.query_row(
        "SELECT count(*) FROM documents WHERE source = ?1",
        params![source],
        |row| row.get(0),
    )
    .unwrap()
}

fn passages(conn: &Connection) -> i64 {
    conn.query_row("SELECT count(*) FROM passages", [], |row| row.get(0))
        .unwrap()
}

fn body_of(conn: &Connection, doc_key: &str) -> String {
    conn.query_row(
        "SELECT body FROM documents WHERE doc_key = ?1",
        params![doc_key],
        |row| row.get(0),
    )
    .unwrap()
}

/// The same expression the search command uses for its BM25 list.
fn hits(conn: &Connection, phrase: &str) -> Vec<(String, String)> {
    let expr = search::fts_query(phrase);
    assert!(!expr.is_empty(), "the query should produce trigrams");
    let mut stmt = conn
        .prepare(
            "SELECT p.doc_key, p.body FROM passages_fts f
             JOIN passages p ON p.rowid = f.rowid
             WHERE passages_fts MATCH ?1 ORDER BY rank",
        )
        .unwrap();
    let rows = stmt
        .query_map(params![expr], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap();
    rows.collect::<Result<Vec<_>, _>>().unwrap()
}

#[test]
fn the_same_export_twice_changes_nothing() {
    let path = temp_db("same-twice");
    let (mut conn, template) = xposts::open(&path).unwrap();
    let first = fixture("x-saved-posts-2026-12-09.jsonl");

    let Sync::Imported { report, .. } =
        xposts::sync(&mut conn, "xposts", &first, template, false).unwrap()
    else {
        panic!("the first import must not be skipped");
    };
    assert_eq!(report.read, 4, "four posts carry an ID");
    assert_eq!(report.added, 4);
    assert_eq!(report.without_id, 1);
    assert_eq!(report.malformed, 1);
    assert_eq!(documents(&conn, "xpostsaver"), 4);
    let passages_before = passages(&conn);
    assert!(passages_before >= 4, "every post with text gets a passage");

    let again = xposts::sync(&mut conn, "xposts", &first, template, false).unwrap();
    let Sync::Unchanged { posts, .. } = again else {
        panic!("the same digest must be a no-op");
    };
    assert_eq!(posts, 4);
    assert_eq!(documents(&conn, "xpostsaver"), 4, "no duplicate rows");
    assert_eq!(passages(&conn), passages_before, "no new passages");

    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn a_later_export_adds_one_post_and_updates_one() {
    let path = temp_db("later-export");
    let (mut conn, template) = xposts::open(&path).unwrap();
    let first = fixture("x-saved-posts-2026-12-09.jsonl");
    let second = fixture("x-saved-posts-2026-12-10.jsonl");

    xposts::sync(&mut conn, "xposts", &first, template, false).unwrap();
    let Sync::Imported { report, .. } =
        xposts::sync(&mut conn, "xposts", &second, template, false).unwrap()
    else {
        panic!("a new digest must be imported");
    };

    assert_eq!(report.added, 1, "the pipe post is new");
    assert_eq!(report.updated, 1, "the bridge post changed");
    assert_eq!(report.unchanged, 2);
    assert_eq!(report.kept, 1, "the post the export dropped keeps its row");
    assert_eq!(documents(&conn, "xpostsaver"), 5);

    const BRIDGE: &str = "xpostsaver:1900000000000000001";
    const TANKS: &str = "xpostsaver:1900000000000000002";
    const PIPE: &str = "xpostsaver:1900000000000000005";

    assert!(body_of(&conn, BRIDGE).contains("starts in April"));
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM documents WHERE doc_key = ?1",
            params![BRIDGE],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1,
        "an edit updates the row, it does not add one"
    );
    assert!(
        conn.query_row(
            "SELECT count(*) FROM passages WHERE doc_key = ?1 AND body LIKE '%starts in March%'",
            params![BRIDGE],
            |row| row.get::<_, i64>(0)
        )
        .unwrap()
            == 0,
        "the old passage text must be gone"
    );
    assert!(body_of(&conn, PIPE).contains("2.5 degree fall"));
    assert!(
        body_of(&conn, TANKS).contains("pressure-test"),
        "a post missing from the newer export stays as it was"
    );

    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn a_post_is_found_by_a_phrase_from_its_body() {
    let path = temp_db("search");
    let (mut conn, template) = xposts::open(&path).unwrap();
    xposts::sync(
        &mut conn,
        "xposts",
        &fixture("x-saved-posts-2026-12-09.jsonl"),
        template,
        false,
    )
    .unwrap();

    let english = hits(&conn, "pressure-test the diesel tanks");
    assert!(
        english
            .iter()
            .any(|(key, _)| key == "xpostsaver:1900000000000000002"),
        "expected the tank post, got {english:?}"
    );

    let chinese = hits(&conn, "安远木材厂的旧账本");
    assert!(
        chinese
            .iter()
            .any(|(key, _)| key == "xpostsaver:1900000000000000003"),
        "expected the ledger post, got {chinese:?}"
    );

    // Provenance travels with the passage: handle, post URL, saved date.
    let (title, source, url, date): (String, String, String, String) = conn
        .query_row(
            "SELECT p.title, p.source, d.source_url, COALESCE(d.updated, d.created)
             FROM passages p JOIN documents d ON d.doc_key = p.doc_key
             WHERE p.doc_key = ?1 LIMIT 1",
            params!["xpostsaver:1900000000000000002"],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(title, "@boatyard");
    assert_eq!(source, "xpostsaver");
    assert_eq!(
        url,
        "https://x.com/boatyard/status/1900000000000000002?ref=feed"
    );
    assert!(date.starts_with("2026-12-02"), "saved date, got {date}");

    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn a_post_with_no_id_and_no_status_url_is_skipped() {
    let scan = xposts::scan_text(
        "{\"url\":\"https://example.com/x\",\"text\":\"nothing to identify\"}\n\
         {\"url\":\"https://x.com/a/status/42\",\"text\":\"URL is enough\"}\n",
    );
    assert_eq!(scan.posts.len(), 1);
    assert_eq!(scan.posts[0].id, "42");
    assert_eq!(scan.without_id, 1);
}

fn write_config(name: &str, body: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gc-xposts-config-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("sources.yaml");
    std::fs::write(&path, body).unwrap();
    path
}

fn config_error(path: &Path) -> String {
    match config::load_xpostsaver(path) {
        Ok(_) => panic!("this config must not load"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn a_missing_path_is_a_clear_error() {
    let path = write_config(
        "no-path",
        "sources:\n  - type: xpostsaver\n    name: xposts\n",
    );
    let message = config_error(&path);
    assert!(message.contains("path"), "{message}");
    assert!(message.contains("xpostsaver"), "{message}");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn a_config_without_an_xpostsaver_source_is_a_clear_error() {
    let path = write_config(
        "only-rss",
        "corpus_dir: ~/.local/share/corpus\nsources:\n  - type: rss\n    name: feeds\n",
    );
    let message = config_error(&path);
    assert!(
        message.contains("no source with `type: xpostsaver`"),
        "{message}"
    );
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn a_complete_source_loads_with_the_path() {
    let path = write_config(
        "complete",
        "sources:\n  - type: xpostsaver\n    name: xposts\n    path: /tmp/x-saved-posts.jsonl\n",
    );
    let sources = config::load_xpostsaver(&path).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].name, "xposts");
    assert_eq!(sources[0].path, PathBuf::from("/tmp/x-saved-posts.jsonl"));
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}
