//! Phase 2 item 4, offline: a capture stays while its document does, a blob
//! with a live claim is never removed, a release takes the bytes of a page that
//! ended terminal, and a restore checks every hash. No test touches the network.

use anyhow::Result;
use flate2::write::GzEncoder;
use flate2::Compression;
use gc::{blobs, fetch};
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};

/// The timestamp every test passes in, so `released_at` is fixed.
const NOW: i64 = 1_796_000_000;
const CAPTURED: &str = "2026-11-15T00:00:00Z";

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gc-blobs-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn open(dir: &Path) -> Connection {
    let (conn, _) = gc::xposts::open(&dir.join("phase0.db")).unwrap();
    conn.execute_batch(fetch::STATE_SCHEMA).unwrap();
    fetch::migrate(&conn).unwrap();
    conn
}

/// Write a gzip capture the way `gc fetch` does, and return its hash.
fn write_capture(dir: &Path, raw: &[u8]) -> String {
    let hash = format!("{:x}", Sha256::digest(raw));
    let blobs = dir.join("blobs");
    std::fs::create_dir_all(&blobs).unwrap();
    let file = std::fs::File::create(blobs.join(format!("{hash}.gz"))).unwrap();
    let mut writer = GzEncoder::new(file, Compression::default());
    writer.write_all(raw).unwrap();
    writer.finish().unwrap();
    hash
}

fn claim(conn: &Connection, doc_key: &str, hash: &str) {
    conn.execute(
        "INSERT INTO content_versions (doc_key, version, extractor, extractor_version,
            quality, source_url, raw_hash, raw_blob, text_hash, captured_at)
         VALUES (?1, 1, 'tinyfish', '1', 'full', 'https://example.com/' || ?1,
            ?2, 'blobs/' || ?2 || '.gz', 'text', ?3)",
        params![doc_key, hash, CAPTURED],
    )
    .unwrap();
}

fn state(conn: &Connection, doc_key: &str) -> (String, Option<String>) {
    conn.query_row(
        "SELECT raw_state, released_at FROM content_versions WHERE doc_key = ?1",
        params![doc_key],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

fn file_of(dir: &Path, hash: &str) -> PathBuf {
    dir.join("blobs").join(format!("{hash}.gz"))
}

#[test]
fn a_capture_stays_while_its_document_does() -> Result<()> {
    let dir = temp_dir("kept");
    let conn = open(&dir);
    let hash = write_capture(&dir, b"a page from last year");
    claim(&conn, "web:a", &hash);
    let db = dir.join("phase0.db");

    let plan = blobs::plan(&conn, &db)?;
    assert_eq!(plan.claims, 1);
    assert_eq!(plan.kept, 1);
    assert!(
        plan.releases.is_empty(),
        "no time limit, so nothing expires"
    );
    assert_eq!(plan.freed(), 0);

    blobs::run_gc(&db, false, NOW)?;
    assert!(file_of(&dir, &hash).is_file());
    assert_eq!(state(&conn, "web:a"), ("retained".to_string(), None));
    Ok(())
}

#[test]
fn a_dry_run_lists_what_would_go_and_changes_nothing() -> Result<()> {
    let dir = temp_dir("dry-run");
    let conn = open(&dir);
    let orphan = write_capture(&dir, b"bytes nobody claims");
    let db = dir.join("phase0.db");

    let plan = blobs::plan(&conn, &db)?;
    assert_eq!(plan.releases.len(), 1);
    assert!(plan.freed() > 0);

    blobs::run_gc(&db, true, NOW)?;
    assert!(
        file_of(&dir, &orphan).is_file(),
        "a dry run removes nothing"
    );
    assert_eq!(blobs::plan(&conn, &db)?.releases.len(), 1);

    blobs::run_gc(&db, false, NOW)?;
    assert!(!file_of(&dir, &orphan).exists());
    assert!(blobs::plan(&conn, &db)?.releases.is_empty());
    Ok(())
}

#[test]
fn two_documents_on_one_blob_keep_it_until_both_let_go() -> Result<()> {
    let dir = temp_dir("shared");
    let conn = open(&dir);
    let hash = write_capture(&dir, b"one page, two notes");
    claim(&conn, "web:one", &hash);
    claim(&conn, "web:two", &hash);
    let db = dir.join("phase0.db");

    let plan = blobs::plan(&conn, &db)?;
    assert!(plan.releases.is_empty(), "one live claim keeps the bytes");
    assert_eq!(plan.kept, 1);

    // One document goes away: the other still needs the bytes.
    conn.execute("DELETE FROM content_versions WHERE doc_key = 'web:one'", [])?;
    let plan = blobs::plan(&conn, &db)?;
    assert!(plan.releases.is_empty(), "the second claim keeps the bytes");

    // The second document goes too: now the blob goes.
    conn.execute("DELETE FROM content_versions WHERE doc_key = 'web:two'", [])?;
    let plan = blobs::plan(&conn, &db)?;
    assert_eq!(plan.releases.len(), 1);
    assert_eq!(plan.releases[0].hash, hash);
    assert_eq!(plan.releases[0].reason, "no claim");

    blobs::run_gc(&db, false, NOW)?;
    assert!(!file_of(&dir, &hash).exists());
    Ok(())
}

#[test]
fn a_terminal_failure_releases_its_bytes_and_keeps_the_reason() -> Result<()> {
    let dir = temp_dir("failed");
    let conn = open(&dir);
    let url = "https://example.com/missing";
    let hash = write_capture(&dir, b"a page that answered 404");
    conn.execute(
        "INSERT INTO fetch_state (url, status, reason, attempts, retry_at, updated_at)
         VALUES (?1, 'failed', '404: page_not_found', 1, NULL, ?2)",
        params![url, CAPTURED],
    )?;
    conn.execute(
        "INSERT INTO capture_holds (url, hash, path, bytes, captured_at, reason)
         VALUES (?1, ?2, ?3, 40, ?4, '404: page_not_found')",
        params![url, hash, format!("blobs/{hash}.gz"), CAPTURED],
    )?;
    let db = dir.join("phase0.db");

    let plan = blobs::plan(&conn, &db)?;
    assert_eq!(plan.releases.len(), 1);
    assert!(
        plan.releases[0].reason.contains("404: page_not_found"),
        "{:?}",
        plan.releases[0].reason
    );
    assert_eq!(
        plan.releases[0].owners,
        vec!["held page on example.com".to_string()],
        "the site, never the address"
    );

    // The line that a redirected run writes: the prefix stays, the URL does not.
    let body = blobs::release_line(&plan.releases[0]);
    assert!(!body.contains("http"), "{body}");
    assert!(body.contains("held page on example.com"), "{body}");
    assert!(
        body.contains(&hash),
        "the hash still finds the page: {body}"
    );
    let mut file = Vec::new();
    gc::logs::write_to(&mut file, gc::logs::Level::Info, false, &body)?;
    let written = String::from_utf8(file)?;
    assert!(
        written.contains(" info  "),
        "a file keeps the time and the level: {written}"
    );
    assert!(!written.contains("http"), "no URL in a file: {written}");

    blobs::run_gc(&db, false, NOW)?;
    assert!(!file_of(&dir, &hash).exists());
    let (status, reason, updated): (String, String, String) = conn.query_row(
        "SELECT status, reason, updated_at FROM fetch_state WHERE url = ?1",
        params![url],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    assert_eq!(status, "failed");
    assert_eq!(reason, "404: page_not_found");
    assert_eq!(updated, CAPTURED);
    let released: Option<String> = conn.query_row(
        "SELECT released_at FROM capture_holds WHERE url = ?1",
        params![url],
        |row| row.get(0),
    )?;
    assert!(released.is_some());
    Ok(())
}

#[test]
fn a_retry_keeps_the_bytes_until_the_state_is_terminal() -> Result<()> {
    let dir = temp_dir("retry");
    let conn = open(&dir);
    let url = "https://example.com/slow";
    let hash = write_capture(&dir, b"a page on a backoff");
    conn.execute(
        "INSERT INTO fetch_state (url, status, reason, attempts, retry_at, updated_at)
         VALUES (?1, 'retry', 'rate limited', 1, 1, ?2)",
        params![url, CAPTURED],
    )?;
    conn.execute(
        "INSERT INTO capture_holds (url, hash, path, bytes, captured_at, reason)
         VALUES (?1, ?2, ?3, 10, ?4, 'rate limited')",
        params![url, hash, format!("blobs/{hash}.gz"), CAPTURED],
    )?;
    let db = dir.join("phase0.db");

    let plan = blobs::plan(&conn, &db)?;
    assert!(plan.releases.is_empty(), "a bounded retry keeps the bytes");
    assert_eq!(plan.held, 1);
    blobs::run_gc(&db, false, NOW)?;
    assert!(file_of(&dir, &hash).is_file());

    // The retry ends in a bot check: the bytes go.
    conn.execute(
        "UPDATE fetch_state SET status = 'bot-check', reason = 'bot-check: just a moment'
         WHERE url = ?1",
        params![url],
    )?;
    assert_eq!(blobs::plan(&conn, &db)?.releases.len(), 1);
    Ok(())
}

#[test]
fn a_blob_with_no_file_is_not_an_error() -> Result<()> {
    let dir = temp_dir("gone");
    let conn = open(&dir);
    // A claim whose file is already gone: the hash stays, the bytes do not.
    claim(&conn, "web:gone", "0123456789abcdef");
    let db = dir.join("phase0.db");

    let plan = blobs::plan(&conn, &db)?;
    assert!(plan.releases.is_empty(), "nothing on disk to release");
    assert_eq!(plan.kept, 1);
    blobs::run_gc(&db, false, NOW)?;
    assert_eq!(state(&conn, "web:gone").0, "retained");
    Ok(())
}

#[test]
fn a_backup_copies_every_retained_capture() -> Result<()> {
    let dir = temp_dir("backup");
    let conn = open(&dir);
    let kept = write_capture(&dir, b"a retained page");
    let shared = write_capture(&dir, b"a page two documents saved");
    claim(&conn, "web:kept", &kept);
    claim(&conn, "web:one", &shared);
    claim(&conn, "web:two", &shared);
    let db = dir.join("phase0.db");

    let to = dir.join("backup");
    blobs::backup(&conn, &db, &to)?;
    assert!(to.join("phase0.db").is_file());
    assert!(to.join("blobs").join(format!("{kept}.gz")).is_file());
    assert!(
        to.join("blobs").join(format!("{shared}.gz")).is_file(),
        "a shared blob is copied once"
    );

    // A second backup into the same folder is refused.
    assert!(blobs::backup(&conn, &db, &to).is_err());
    Ok(())
}

#[test]
fn a_restore_with_a_missing_blob_keeps_the_version_row_and_reports_it() -> Result<()> {
    let dir = temp_dir("restore-missing");
    let conn = open(&dir);
    let hash = write_capture(&dir, b"a page whose bytes will go missing");
    claim(&conn, "web:page", &hash);
    let db = dir.join("phase0.db");
    let to = dir.join("backup");
    blobs::backup(&conn, &db, &to)?;
    std::fs::remove_file(to.join("blobs").join(format!("{hash}.gz")))?;

    let restored = dir.join("restored").join("phase0.db");
    blobs::restore(&to, &restored, false)?;
    let (restored_conn, _) = gc::xposts::open(&restored)?;
    let (state, raw_blob): (String, Option<String>) = restored_conn.query_row(
        "SELECT raw_state, raw_blob FROM content_versions WHERE doc_key = 'web:page'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(
        state, "missing",
        "the version row stays and says it is unavailable"
    );
    assert!(raw_blob.is_some(), "the hash and name stay");
    let documents: i64 =
        restored_conn.query_row("SELECT count(*) FROM documents", [], |row| row.get(0))?;
    assert_eq!(documents, 0, "the index restored even with no bytes");

    // Restore refuses to overwrite without --force.
    assert!(blobs::restore(&to, &restored, false).is_err());
    Ok(())
}

#[test]
fn a_corrupt_blob_is_caught_by_its_hash() -> Result<()> {
    let dir = temp_dir("restore-corrupt");
    let conn = open(&dir);
    let hash = write_capture(&dir, b"the real bytes");
    claim(&conn, "web:page", &hash);
    let db = dir.join("phase0.db");
    let to = dir.join("backup");
    blobs::backup(&conn, &db, &to)?;

    // Same name, different bytes: the hash is the only thing that can tell.
    let path = to.join("blobs").join(format!("{hash}.gz"));
    let file = std::fs::File::create(&path)?;
    let mut writer = GzEncoder::new(file, Compression::default());
    writer.write_all(b"bytes that do not match the name")?;
    writer.finish()?;

    let restored = dir.join("restored").join("phase0.db");
    blobs::restore(&to, &restored, false)?;
    let (restored_conn, _) = gc::xposts::open(&restored)?;
    let state: String = restored_conn.query_row(
        "SELECT raw_state FROM content_versions WHERE doc_key = 'web:page'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(state, "corrupt");
    Ok(())
}
