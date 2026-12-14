//! Phase 2 item 3, offline: an import queues page fetches only when the config
//! asks for it, never twice for one URL, and the version row records the feed
//! comparison. No test touches the network.

use anyhow::Result;
use gc::fetch::{self, Read, Reader};
use gc::import;
use gc::rss::{Fetch, Request, Response};
use rusqlite::{params, Connection};
use std::path::{Path, PathBuf};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gc-queue-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_jex(path: &Path, notes: &[(&str, &str, &str)]) {
    let file = std::fs::File::create(path).unwrap();
    let mut builder = tar::Builder::new(file);
    for (id, title, body) in notes {
        let text = format!(
            "{title}\n{body}\n\nid: {id}\ntype_: 1\nmarkup_language: 1\n\
             created_time: 2026-01-01T00:00:00Z\nupdated_time: 2026-01-02T00:00:00Z\n"
        );
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(0);
        builder
            .append_data(&mut header, format!("{id}.md"), text.as_bytes())
            .unwrap();
    }
    builder.finish().unwrap();
}

fn write_config(path: &Path, jex: &Path, fetch_section: &str) {
    let text = format!(
        "corpus_dir: {}\n{fetch_section}\nsources:\n  - type: joplin-lite\n    name: joplin\n    path: {}\n",
        path.parent().unwrap().display(),
        jex.display()
    );
    std::fs::write(path, text).unwrap();
}

fn fetch_jobs(conn: &Connection) -> i64 {
    conn.query_row(
        "select count(*) from jobs where kind = 'fetch_page'",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

fn bookmark_notes(count: usize) -> Vec<(String, String, String)> {
    (1..=count)
        .map(|index| {
            (
                format!("n{index}"),
                format!("Saved {index}"),
                format!("https://example.com/page-{index}"),
            )
        })
        .collect()
}

fn notes_of(rows: &[(String, String, String)]) -> Vec<(&str, &str, &str)> {
    rows.iter()
        .map(|(id, title, body)| (id.as_str(), title.as_str(), body.as_str()))
        .collect()
}

#[test]
fn auto_queue_off_queues_nothing() {
    let dir = temp_dir("off");
    let jex = dir.join("export.jex");
    let notes = bookmark_notes(3);
    write_jex(&jex, &notes_of(&notes));
    let config = dir.join("sources.yaml");
    write_config(&config, &jex, "");
    let db = dir.join("phase0.db");

    import::run(&config, &db, false, false, false).unwrap();
    let conn = Connection::open(&db).unwrap();
    assert_eq!(fetch_jobs(&conn), 0);
    assert_eq!(
        conn.query_row("select count(*) from documents", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        3
    );
}

#[test]
fn auto_queue_on_queues_up_to_the_cap_and_never_twice() {
    let dir = temp_dir("on");
    let jex = dir.join("export.jex");
    let notes = bookmark_notes(8);
    write_jex(&jex, &notes_of(&notes));
    let config = dir.join("sources.yaml");
    write_config(
        &config,
        &jex,
        "fetch:\n  auto_queue: true\n  max_per_import: 5\n",
    );
    let db = dir.join("phase0.db");

    import::run(&config, &db, false, false, false).unwrap();
    let conn = Connection::open(&db).unwrap();
    assert_eq!(fetch_jobs(&conn), 5, "the cap holds");

    // A second import of the same file is skipped, so it queues nothing.
    drop(conn);
    import::run(&config, &db, false, false, false).unwrap();
    let conn = Connection::open(&db).unwrap();
    assert_eq!(fetch_jobs(&conn), 5, "a skipped file queues nothing");

    // A forced read queues the rest, at most the cap again, and never twice
    // for one URL.
    drop(conn);
    import::run(&config, &db, true, false, false).unwrap();
    let conn = Connection::open(&db).unwrap();
    assert_eq!(
        fetch_jobs(&conn),
        8,
        "the cap applies per import, URLs never repeat"
    );
    let duplicates: i64 = conn
        .query_row(
            "select count(*) from (select payload from jobs where kind = 'fetch_page'
             group by payload having count(*) > 1)",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(duplicates, 0);

    let urls: Vec<String> = conn
        .prepare("select payload from jobs where kind = 'fetch_page' order by id")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(urls[0].contains("example.com/page-1"));
}

#[test]
fn two_notes_with_one_url_queue_one_job() {
    let dir = temp_dir("dup");
    let jex = dir.join("export.jex");
    let notes = [
        ("n1", "First save", "https://example.com/same"),
        (
            "n2",
            "Second save",
            "https://example.com/same?utm_source=news",
        ),
    ];
    write_jex(&jex, &notes);
    let config = dir.join("sources.yaml");
    write_config(&config, &jex, "fetch:\n  auto_queue: true\n");
    let db = dir.join("phase0.db");

    import::run(&config, &db, false, false, false).unwrap();
    let conn = Connection::open(&db).unwrap();
    assert_eq!(fetch_jobs(&conn), 1, "one page, one job");
}

#[test]
fn an_indexed_or_failed_url_is_not_queued() {
    let dir = temp_dir("skip");
    let jex = dir.join("export.jex");
    let notes = [
        ("n1", "Already here", "https://example.com/known"),
        ("n2", "Blocked before", "https://example.com/wall"),
        ("n3", "Fresh", "https://example.com/fresh"),
    ];
    write_jex(&jex, &notes);
    let config = dir.join("sources.yaml");
    write_config(&config, &jex, "fetch:\n  auto_queue: true\n");
    let db = dir.join("phase0.db");

    {
        let (conn, _) = gc::xposts::open(&db).unwrap();
        conn.execute_batch(fetch::STATE_SCHEMA).unwrap();
        conn.execute(
            "insert into documents (doc_key, source, external_id, title, body, markup,
                text_bytes, chars, han_chars, is_empty, is_bookmark, source_url,
                parent_id, created, updated)
             values ('rss:known', 'rss', 'known', 'Known', 'Body.', 'rss-content',
                5, 5, 0, 0, 0, 'https://example.com/known', null, null, null)",
            [],
        )
        .unwrap();
        conn.execute(
            "insert into fetch_state (url, status, reason, attempts, updated_at)
             values ('https://example.com/wall', 'bot-check', 'bot-check: just a moment', 1, 'now')",
            [],
        )
        .unwrap();
    }

    import::run(&config, &db, false, false, false).unwrap();
    let conn = Connection::open(&db).unwrap();
    assert_eq!(fetch_jobs(&conn), 1, "only the fresh URL is queued");
    let payload: String = conn
        .query_row(
            "select payload from jobs where kind = 'fetch_page'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(payload.contains("example.com/fresh"), "{payload}");
}

// ------------------------------------------------------- the feed comparison

struct FakeReader {
    page: Read,
}

impl Reader for FakeReader {
    fn name(&self) -> &'static str {
        "tinyfish"
    }
    fn extractor(&self) -> &'static str {
        "tinyfish"
    }
    fn read(&self, _url: &str) -> Result<Read> {
        Ok(self.page.clone())
    }
}

#[test]
fn the_version_row_records_the_feed_comparison() {
    let dir = temp_dir("boilerplate");
    let db = dir.join("phase0.db");
    let (mut conn, template) = gc::xposts::open(&db).unwrap();
    conn.execute_batch(fetch::STATE_SCHEMA).unwrap();
    let url = "https://example.com/aurora";
    let feed = "Solar wind lights the sky. ".repeat(40); // 1080 characters
    conn.execute(
        "insert into documents (doc_key, source, external_id, title, body, markup,
            text_bytes, chars, han_chars, is_empty, is_bookmark, source_url,
            parent_id, created, updated)
         values ('rss:aurora', 'rss', 'aurora', 'Aurora', ?1, 'rss-content',
            ?2, ?2, 0, 0, 0, ?3, null, null, null)",
        params![feed, feed.len() as i64, url],
    )
    .unwrap();

    let page = Read {
        title: Some("Aurora".into()),
        text: "Solar wind lights the sky. ".repeat(30), // 810 characters
        raw: b"raw".to_vec(),
        final_url: url.into(),
        extractor: "tinyfish",
    };
    let reader = FakeReader { page };
    let mut fetcher = fetch::Fetcher::new(&conn, &reader, None, 20, 20, false).unwrap();
    fetcher.fetch(&mut conn, template, &db, url).unwrap();

    let (feed_chars, ratio, quality): (i64, f64, String) = conn
        .query_row(
            "select feed_chars, boilerplate_ratio, quality from content_versions",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    let stored_feed: i64 = conn
        .query_row(
            "select chars from documents where doc_key = 'rss:aurora'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let page_chars: i64 = conn
        .query_row(
            "select chars from documents where source = 'web'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(feed_chars, stored_feed, "the feed length is the stored one");
    assert!(
        (ratio - (1.0 - page_chars as f64 / stored_feed as f64)).abs() < 1e-6,
        "the ratio is the share of feed text the extraction misses: {ratio}"
    );
    assert!(
        (0.1..0.6).contains(&ratio),
        "the page is shorter than the feed but not empty: {ratio}"
    );
    assert_eq!(
        quality, "summary",
        "quality comes from the text, not the feed"
    );

    let hosts: i64 = conn
        .query_row("select count(*) from fetch_host", [], |row| row.get(0))
        .unwrap();
    assert_eq!(hosts, 1, "the per-host gap is kept for the next job");
}
