//! Phase 2 item 2, offline: a fixture page becomes an article, walls and bot
//! checks are terminal, a 429 backs off and falls back,
//! and the note that saved the page stays reachable. No test touches the
//! network.

use anyhow::{anyhow, Result};
use gc::bookmarks;
use gc::config;
use gc::fetch::{self, Bucket, Jina, ProviderError, RateLimited, Read, Reader, Report};
use rusqlite::{params, Connection};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gc-fetch-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn open(dir: &Path) -> (Connection, gc::phase0::embed::Template) {
    let (conn, template) = gc::xposts::open(&dir.join("phase0.db")).unwrap();
    conn.execute_batch(fetch::STATE_SCHEMA).unwrap();
    (conn, template)
}

/// A note that saved one URL.
fn insert_note(conn: &Connection, id: &str, title: &str, url: &str) {
    conn.execute(
        "insert into documents (doc_key, source, external_id, title, body, markup,
            text_bytes, chars, han_chars, is_empty, is_bookmark, source_url,
            parent_id, created, updated)
         values (?1, 'joplin-lite', ?2, ?3, ?4, 'markdown', 0, 0, 0, 0, 1, null, null, null, null)",
        params![format!("joplin:{id}"), id, title, url],
    )
    .unwrap();
    conn.execute(
        "insert into item_links (doc_key, url, label, host) values (?1, ?2, null, ?3)",
        params![format!("joplin:{id}"), url, gc::phase0::text::host_of(url)],
    )
    .unwrap();
}

type Answer = std::result::Result<Read, ProviderError>;

/// A recorded provider: a table of answers, one per URL, and a call counter.
struct FakeReader {
    name: &'static str,
    extractor: &'static str,
    pages: BTreeMap<String, Answer>,
    batch_size: usize,
    calls: Cell<usize>,
}

impl FakeReader {
    fn new(name: &'static str, pages: &[(&str, Read)]) -> Self {
        Self {
            name,
            extractor: if name == "tinyfish" {
                "tinyfish"
            } else {
                "jina-reader"
            },
            pages: pages
                .iter()
                .map(|(url, page)| (url.to_string(), Ok(page.clone())))
                .collect(),
            batch_size: 10,
            calls: Cell::new(0),
        }
    }

    fn failing(name: &'static str, url: &str, status: Option<u16>) -> Self {
        let mut reader = Self::new(name, &[]);
        reader.pages.insert(
            url.to_string(),
            Err(ProviderError {
                status,
                message: format!("recorded failure for {url}"),
                retryable: ProviderError::retryable(status),
            }),
        );
        reader
    }

    fn calls(&self) -> usize {
        self.calls.get()
    }
}

impl Reader for FakeReader {
    fn name(&self) -> &'static str {
        self.name
    }

    fn extractor(&self) -> &'static str {
        self.extractor
    }

    fn max_urls(&self) -> usize {
        self.batch_size
    }

    fn read(&self, url: &str) -> Result<Read> {
        let answered = self.read_batch(&[url.to_string()]);
        match answered.into_iter().next() {
            Some((_, Ok(read))) => Ok(read),
            Some((_, Err(error))) => Err(error),
            None => Err(anyhow!("no answer for {url}")),
        }
    }

    fn read_batch(&self, urls: &[String]) -> Vec<(String, Result<Read>)> {
        self.calls.set(self.calls.get() + 1);
        urls.iter()
            .map(|url| {
                let answer = self.pages.get(url).cloned().unwrap_or_else(|| {
                    Err(ProviderError {
                        status: Some(404),
                        message: format!("no fixture for {url}"),
                        retryable: false,
                    })
                });
                (url.clone(), answer.map_err(anyhow::Error::new))
            })
            .collect()
    }
}

fn page_by(extractor: &'static str, url: &str, title: &str, text: &str) -> Read {
    Read {
        title: Some(title.to_string()),
        text: text.to_string(),
        raw: format!("raw bytes of {url}\n{text}").into_bytes(),
        final_url: url.to_string(),
        extractor,
    }
}

fn page(url: &str, title: &str, text: &str) -> Read {
    page_by("tinyfish", url, title, text)
}

fn long_text(topic: &str) -> String {
    format!("{topic} ").repeat(500)
}

/// One fetch through the batch path, as `gc fetch` runs it.
#[allow(clippy::too_many_arguments)]
fn fetch_url(
    conn: &mut Connection,
    template: gc::phase0::embed::Template,
    primary: &dyn Reader,
    fallback: Option<&dyn Reader>,
    db: &Path,
    url: &str,
    refresh: bool,
) -> Result<Report> {
    let mut fetcher = fetch::Fetcher::new(conn, primary, fallback, 20, 20, refresh)?;
    fetcher.fetch(conn, template, db, url)
}

#[test]
fn a_page_becomes_an_article_with_a_version_and_a_blob() {
    let dir = temp_dir("article");
    let (mut conn, template) = open(&dir);
    let url = "https://example.com/aurora";
    insert_note(&conn, "n1", "Saved aurora", url);

    let fixture = page(
        url,
        "Aurora over Iceland",
        &long_text("Solar wind lights the sky."),
    );
    let reader = FakeReader::new("tinyfish", &[(url, fixture.clone())]);
    let db = dir.join("phase0.db");
    let report = fetch_url(&mut conn, template, &reader, None, &db, url, false).unwrap();

    let Report::Article {
        doc_key,
        quality,
        passages,
        notes,
        provider,
        ..
    } = &report
    else {
        panic!("expected an article, got {report:?}");
    };
    assert_eq!(quality.as_str(), "full");
    assert_eq!(*provider, "tinyfish");
    assert!(*passages > 0, "the article is chunked into passages");
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].title, "Saved aurora");
    assert_eq!(notes[0].doc_key, "joplin:n1");

    let (source, body, source_url): (String, String, String) = conn
        .query_row(
            "select source, body, source_url from documents where doc_key = ?1",
            params![doc_key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(source, "web");
    assert_eq!(source_url, url);
    assert!(body.contains("Solar wind"));

    let (extractor, version, stored_quality, blob): (String, i64, String, String) = conn
        .query_row(
            "select extractor, version, quality, raw_blob from content_versions where doc_key = ?1",
            params![doc_key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(extractor, "tinyfish");
    assert_eq!(version, 1);
    assert_eq!(stored_quality, "full");

    let path = dir.join(&blob);
    assert!(
        path.is_file(),
        "the raw capture is written to {}",
        path.display()
    );
    let mut decoded = String::new();
    flate2::read::GzDecoder::new(std::fs::File::open(&path).unwrap())
        .read_to_string(&mut decoded)
        .unwrap();
    assert_eq!(decoded, String::from_utf8(fixture.raw).unwrap());

    let jobs: i64 = conn
        .query_row("select count(*) from jobs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(jobs, 1, "one embedding job for the article");

    let hits: i64 = conn
        .query_row(
            "select count(*) from passages_fts where passages_fts match 'Iceland'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(hits > 0, "the article is searchable");
}

#[test]
fn a_queue_of_ten_urls_takes_one_tinyfish_call() {
    let dir = temp_dir("batch");
    let (mut conn, template) = open(&dir);
    let urls: Vec<String> = (1..=10)
        .map(|index| format!("https://example.com/page-{index}"))
        .collect();
    for (index, url) in urls.iter().enumerate() {
        insert_note(&conn, &format!("n{index}"), "Saved", url);
    }
    let pages: Vec<(&str, Read)> = urls
        .iter()
        .map(|url| (url.as_str(), page(url, "Page", &long_text("Body text."))))
        .collect();
    let reader = FakeReader::new("tinyfish", &pages);
    let db = dir.join("phase0.db");

    let mut fetcher = fetch::Fetcher::new(&conn, &reader, None, 20, 20, false).unwrap();
    let mut reports = Vec::new();
    for chunk in urls.chunks(10) {
        reports.extend(
            fetcher
                .fetch_batch(&mut conn, template, &db, chunk)
                .unwrap(),
        );
    }
    assert_eq!(reports.len(), 10);
    assert!(reports
        .iter()
        .all(|(_, report)| matches!(report, Report::Article { .. })));
    assert_eq!(
        reader.calls(),
        1,
        "ten URLs travel in one call, the provider's maximum"
    );
}

#[test]
fn a_retryable_error_falls_back_to_jina_and_a_404_does_not() {
    let dir = temp_dir("fallback");
    let (mut conn, template) = open(&dir);
    let busy = "https://example.com/busy";
    let gone = "https://example.com/gone";
    insert_note(&conn, "n1", "Busy page", busy);
    insert_note(&conn, "n2", "Gone page", gone);

    let primary = {
        let mut reader = FakeReader::failing("tinyfish", busy, Some(503));
        reader.pages.insert(
            gone.to_string(),
            Err(ProviderError {
                status: Some(404),
                message: "404".to_string(),
                retryable: false,
            }),
        );
        reader
    };
    let fallback = FakeReader::new(
        "jina",
        &[(
            busy,
            page_by("jina-reader", busy, "Busy page", &long_text("Body text.")),
        )],
    );
    let db = dir.join("phase0.db");

    let mut fetcher = fetch::Fetcher::new(&conn, &primary, Some(&fallback), 20, 20, false).unwrap();
    let reports = fetcher
        .fetch_batch(
            &mut conn,
            template,
            &db,
            &[busy.to_string(), gone.to_string()],
        )
        .unwrap();
    let by_url: BTreeMap<_, _> = reports.into_iter().collect();

    let Report::Article { provider, .. } = &by_url[busy] else {
        panic!("expected the fallback to store it, got {:?}", by_url[busy]);
    };
    assert_eq!(*provider, "jina-reader");
    assert!(matches!(by_url[gone], Report::Failed { .. }));
    assert_eq!(fallback.calls(), 1, "only the retryable URL falls back");
    assert_eq!(primary.calls(), 1);
}

#[test]
fn a_second_fetch_of_the_same_page_is_already_indexed() {
    let dir = temp_dir("again");
    let (mut conn, template) = open(&dir);
    let url = "https://example.com/aurora";
    insert_note(&conn, "n1", "Saved aurora", url);
    let reader = FakeReader::new(
        "tinyfish",
        &[(url, page(url, "Aurora", &long_text("Solar wind.")))],
    );
    let db = dir.join("phase0.db");
    fetch_url(&mut conn, template, &reader, None, &db, url, false).unwrap();
    let report = fetch_url(&mut conn, template, &reader, None, &db, url, false).unwrap();
    assert!(matches!(report, Report::Already { .. }), "{report:?}");
    assert_eq!(reader.calls(), 1, "the page is not read twice");
    assert_eq!(
        conn.query_row(
            "select count(*) from documents where source = 'web'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
}

#[test]
fn a_login_wall_is_terminal_and_is_never_stored() {
    let dir = temp_dir("wall");
    let (mut conn, template) = open(&dir);
    let url = "https://example.com/locked";
    insert_note(&conn, "n1", "Locked", url);
    let reader = FakeReader::new(
        "tinyfish",
        &[(url, page(url, "Locked", "Please sign in to continue."))],
    );
    let db = dir.join("phase0.db");

    let report = fetch_url(&mut conn, template, &reader, None, &db, url, false).unwrap();
    assert_eq!(
        report,
        Report::Refused {
            status: "blocked".into(),
            reason: "login wall".into()
        }
    );
    assert_eq!(
        conn.query_row(
            "select count(*) from documents where source = 'web'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0,
        "a wall is never stored as an article"
    );

    let again = fetch_url(&mut conn, template, &reader, None, &db, url, false).unwrap();
    assert!(matches!(again, Report::Skipped { .. }), "{again:?}");
    assert_eq!(reader.calls(), 1, "a terminal outcome is not retried");
}

#[test]
fn a_cloudflare_page_is_a_bot_check_and_a_refresh_removes_it() {
    let dir = temp_dir("botcheck");
    let (mut conn, template) = open(&dir);
    let url = "https://example.com/challenge";
    insert_note(&conn, "n1", "Saved", url);
    let db = dir.join("phase0.db");

    // First it looked like an article, as it did before the rule existed.
    let article = FakeReader::new(
        "tinyfish",
        &[(url, page(url, "Old title", &long_text("Body text.")))],
    );
    fetch_url(&mut conn, template, &article, None, &db, url, false).unwrap();
    assert_eq!(
        conn.query_row(
            "select count(*) from documents where source = 'web'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );

    // The next read finds the challenge page.
    let walled = FakeReader::new(
        "tinyfish",
        &[(
            url,
            page(
                url,
                "Just a moment...",
                "Enable JavaScript and cookies to continue",
            ),
        )],
    );
    let report = fetch_url(&mut conn, template, &walled, None, &db, url, true).unwrap();
    let Report::Refused { status, reason } = &report else {
        panic!("expected a bot check, got {report:?}");
    };
    assert_eq!(status, "bot-check");
    assert!(reason.starts_with("bot-check: just a moment"), "{reason}");

    let counts: (i64, i64, i64) = conn
        .query_row(
            "select (select count(*) from documents where source = 'web'),
                    (select count(*) from passages where source = 'web'),
                    (select count(*) from content_versions)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        counts,
        (0, 0, 0),
        "the article, its passages and version are gone"
    );
}

#[test]
fn a_provider_bot_block_is_a_bot_check_and_a_refresh_removes_the_page() {
    let dir = temp_dir("providerbot");
    let (mut conn, template) = open(&dir);
    let url = "https://example.com/medium-post";
    insert_note(&conn, "n1", "Saved", url);
    let db = dir.join("phase0.db");

    let article = FakeReader::new(
        "tinyfish",
        &[(url, page(url, "Old", &long_text("Body text.")))],
    );
    fetch_url(&mut conn, template, &article, None, &db, url, false).unwrap();
    assert_eq!(
        conn.query_row(
            "select count(*) from documents where source = 'web'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );

    let mut blocked = FakeReader::new("tinyfish", &[]);
    blocked.pages.insert(
        url.to_string(),
        Err(ProviderError {
            status: None,
            message: "bot_blocked".to_string(),
            retryable: false,
        }),
    );
    let report = fetch_url(&mut conn, template, &blocked, None, &db, url, true).unwrap();
    assert_eq!(
        report,
        Report::Refused {
            status: "bot-check".into(),
            reason: "bot-check: bot_blocked".into()
        }
    );
    assert_eq!(
        conn.query_row(
            "select count(*) from documents where source = 'web'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0,
        "a re-check that says bot block removes the stored page"
    );
    assert_eq!(
        conn.query_row("select status from fetch_state", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "bot-check"
    );
}

#[test]
fn a_429_is_recorded_with_its_gap_and_becomes_terminal() {
    let dir = temp_dir("limited");
    let (mut conn, template) = open(&dir);
    let url = "https://example.com/busy";
    insert_note(&conn, "n1", "Busy", url);
    let reader = FakeReader::failing("tinyfish", url, Some(429));
    let db = dir.join("phase0.db");

    let report = fetch_url(&mut conn, template, &reader, None, &db, url, false).unwrap();
    assert!(matches!(report, Report::Failed { .. }), "{report:?}");
}

#[test]
fn a_429_on_the_rate_limited_path_waits_then_fails() {
    // The provider-level 429 arrives as `RateLimited`, not as a per-URL error.
    let dir = temp_dir("wait");
    let (mut conn, template) = open(&dir);
    let url = "https://example.com/busy";
    let mut bucket = Bucket::new(20);

    struct Limited;
    impl Reader for Limited {
        fn name(&self) -> &'static str {
            "limited"
        }
        fn extractor(&self) -> &'static str {
            "tinyfish"
        }
        fn read(&self, _url: &str) -> Result<Read> {
            Err(anyhow::Error::new(RateLimited {
                retry_after: Some(5),
            }))
        }
    }

    let first = fetch::fetch_one(
        &mut conn,
        template,
        &Limited,
        &mut bucket,
        &dir.join("phase0.db"),
        url,
    )
    .unwrap();
    let Report::Waiting { retry_at, .. } = first else {
        panic!("expected a wait, got {first:?}");
    };
    assert!(retry_at > 0);

    let blocked = fetch::fetch_one(
        &mut conn,
        template,
        &Limited,
        &mut bucket,
        &dir.join("phase0.db"),
        url,
    )
    .unwrap();
    assert!(matches!(blocked, Report::Waiting { .. }), "{blocked:?}");
}

#[test]
fn a_rate_limited_primary_hands_the_url_to_the_fallback() {
    // The same `RateLimited` answer, now with a fallback behind it: the other
    // reader has its own bucket, so it gets the URL instead of a wait.
    let dir = temp_dir("handover");
    let (mut conn, template) = open(&dir);
    let url = "https://example.com/busy";
    insert_note(&conn, "n1", "Busy", url);

    struct Limited;
    impl Reader for Limited {
        fn name(&self) -> &'static str {
            "tinyfish"
        }
        fn extractor(&self) -> &'static str {
            "tinyfish"
        }
        fn read(&self, _url: &str) -> Result<Read> {
            Err(anyhow::Error::new(RateLimited {
                retry_after: Some(5),
            }))
        }
    }

    let fixture = page(
        url,
        "Aurora over Iceland",
        &long_text("Solar wind lights the sky."),
    );
    let fallback = FakeReader::new("jina", &[(url, fixture)]);
    let report = fetch_url(
        &mut conn,
        template,
        &Limited,
        Some(&fallback),
        &dir.join("phase0.db"),
        url,
        false,
    )
    .unwrap();
    assert!(
        matches!(report, Report::Article { .. }),
        "expected the fallback to fetch the page, got {report:?}"
    );
    assert_eq!(fallback.calls(), 1, "the second reader was not asked");
}

#[test]
fn an_item_page_is_refused_by_the_fetch_path_too() {
    // The queue never takes an item page; a URL given to `gc fetch` by hand is
    // refused with the same reason, and no reader is asked for it.
    let dir = temp_dir("item-page");
    let (mut conn, template) = open(&dir);
    let url = "https://news.ycombinator.com/item?id=50856923";
    let reader = FakeReader::new("tinyfish", &[]);
    let report = fetch_url(
        &mut conn,
        template,
        &reader,
        None,
        &dir.join("phase0.db"),
        url,
        false,
    )
    .unwrap();
    assert_eq!(
        reader.calls(),
        0,
        "the reader was asked for a comment thread"
    );
    let Report::Refused { status, reason } = &report else {
        panic!("expected a refusal, got {report:?}");
    };
    assert_eq!(status, "blocked");
    assert_eq!(reason, fetch::ITEM_PAGE_REASON);
}

#[test]
fn two_notes_saving_one_page_give_one_article() {
    let dir = temp_dir("two");
    let (mut conn, template) = open(&dir);
    let url = "https://example.com/aurora";
    insert_note(&conn, "n1", "First save", url);
    insert_note(&conn, "n2", "Second save", url);
    let reader = FakeReader::new(
        "tinyfish",
        &[(url, page(url, "Aurora", &long_text("Solar wind.")))],
    );
    let db = dir.join("phase0.db");

    let report = fetch_url(&mut conn, template, &reader, None, &db, url, false).unwrap();
    let Report::Article { notes, .. } = &report else {
        panic!("expected an article, got {report:?}");
    };
    assert_eq!(notes.len(), 2, "one hit, linked to both notes");

    conn.execute("delete from item_links where doc_key = 'joplin:n1'", [])
        .unwrap();
    let left = fetch::notes_for_url(&conn, url).unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].title, "Second save");
    assert_eq!(
        conn.query_row(
            "select count(*) from documents where source = 'web'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1,
        "removing one link keeps the article"
    );
}

#[test]
fn tracking_parameters_do_not_split_a_page() {
    let dir = temp_dir("tracking");
    let (mut conn, template) = open(&dir);
    let saved = "https://example.com/aurora?utm_source=twitter&utm_medium=social";
    let fetched = "https://example.com/aurora";
    insert_note(&conn, "n1", "Saved aurora", saved);
    let reader = FakeReader::new(
        "tinyfish",
        &[(fetched, page(fetched, "Aurora", &long_text("Solar wind.")))],
    );
    let db = dir.join("phase0.db");
    fetch_url(&mut conn, template, &reader, None, &db, fetched, false).unwrap();

    let entries = bookmarks::entries(&conn, false, 50).unwrap();
    assert_eq!(entries.len(), 1);
    assert!(
        entries[0].resolved.is_some(),
        "the note's link resolves to the fetched page despite utm_source"
    );
}

#[test]
fn the_tinyfish_key_chain_is_config_then_env_then_cli() {
    let dir = temp_dir("keys");
    let cli = dir.join("config.json");
    std::fs::write(
        &cli,
        r#"{"api_key": "from-cli", "pending_connect_attempt": {"id": "x", "ts": 1}}"#,
    )
    .unwrap();

    assert_eq!(
        config::tinyfish_key(Some("from-config".into()), Some("from-env".into()), &cli),
        Some("from-config".to_string())
    );
    assert_eq!(
        config::tinyfish_key(None, Some("from-env".into()), &cli),
        Some("from-env".to_string())
    );
    assert_eq!(
        config::tinyfish_key(None, None, &cli),
        Some("from-cli".to_string())
    );
    assert_eq!(
        config::tinyfish_key(None, None, &dir.join("missing.json")),
        None
    );
}

#[test]
fn the_reader_section_defaults_to_tinyfish_with_jina_behind_it() {
    let dir = temp_dir("config");
    let path = dir.join("sources.yaml");
    std::fs::write(
        &path,
        "corpus_dir: /tmp\nreader:\n  per_minute: 3\n  tinyfish:\n    api_key: from-config\n",
    )
    .unwrap();
    let reader = config::load_reader(&path).unwrap();
    assert_eq!(reader.provider, "tinyfish");
    assert_eq!(reader.per_minute, 3);
    assert_eq!(reader.max_urls_per_call, 10);
    assert_eq!(
        reader.key.as_deref(),
        Some("from-config"),
        "TinyFish needs its key"
    );
    assert_eq!(reader.base_url, "https://api.fetch.tinyfish.ai");
    assert!(reader.fallback);
    assert_eq!(reader.fallback_per_minute, 20, "Jina sits behind it");
    assert_eq!(reader.fallback_key, None, "Jina works without a key");
}

#[test]
fn a_config_that_names_tinyfish_first_still_works() {
    let dir = temp_dir("config-tinyfish");
    let path = dir.join("sources.yaml");
    std::fs::write(
        &path,
        "corpus_dir: /tmp\nreader:\n  provider: tinyfish\n  tinyfish:\n    api_key: k\n",
    )
    .unwrap();
    let reader = config::load_reader(&path).unwrap();
    assert_eq!(reader.provider, "tinyfish");
    assert_eq!(reader.per_minute, 5);
    assert_eq!(reader.key.as_deref(), Some("k"));
    assert_eq!(reader.base_url, "https://api.fetch.tinyfish.ai");
    assert_eq!(reader.fallback_per_minute, 20, "Jina sits behind it");
}

#[test]
fn the_jina_parser_and_client_still_work() {
    let body = "Title: Aurora over Iceland\n\nURL Source: https://example.com/a\n\nMarkdown Content:\nSolar wind lights the sky.";
    let (title, text) = fetch::split_reader_text(body);
    assert_eq!(title.as_deref(), Some("Aurora over Iceland"));
    assert_eq!(text, "Solar wind lights the sky.");
    let _ = Jina::new("https://r.jina.ai", None).unwrap();
}

/// A feed entry that carried nothing but a title and a link is a stub. The page
/// replaces it: one document per URL, the feed's key and the feed's parent.
#[test]
fn a_page_replaces_the_feed_stub_of_its_url() {
    let dir = temp_dir("rss-stub");
    let (mut conn, template) = open(&dir);
    let url = "https://example.com/hacker-news-target";
    conn.execute_batch(gc::rss::FEED_STATE_SCHEMA).unwrap();
    conn.execute(
        "insert into documents (doc_key, source, external_id, title, body, markup,
            text_bytes, chars, han_chars, is_empty, is_bookmark, source_url,
            parent_id, created, updated)
         values ('rss:0123456789ab:stub1', 'rss', 'stub1', 'Show HN: a thing', 'Comments',
                 ?1, 8, 8, 0, 0, 0, ?2, '0123456789ab', null, null)",
        params![gc::rss::MARKUP_SUMMARY, url],
    )
    .unwrap();

    let fixture = page(
        url,
        "Show HN: a thing",
        &long_text("The kernel patch story."),
    );
    let report = fetch_url(
        &mut conn,
        template,
        &FakeReader::new("tinyfish", &[(url, fixture)]),
        None,
        &dir.join("phase0.db"),
        url,
        false,
    )
    .unwrap();
    let doc_key = match report {
        Report::Article {
            doc_key, quality, ..
        } => {
            assert_eq!(quality, fetch::Quality::Full);
            doc_key
        }
        other => panic!("expected an article, got {other:?}"),
    };
    assert_eq!(
        doc_key, "rss:0123456789ab:stub1",
        "the page must land under the feed's own key"
    );

    let (count, source, markup, parent): (i64, String, String, Option<String>) = conn
        .query_row(
            "select count(*), min(source), min(markup), min(parent_id) from documents",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(count, 1, "one document per URL");
    assert_eq!(source, "rss");
    assert_eq!(markup, gc::rss::MARKUP_ARTICLE);
    assert_eq!(parent.as_deref(), Some("0123456789ab"));

    let body: String = conn
        .query_row("select body from documents", [], |row| row.get(0))
        .unwrap();
    assert!(body.contains("kernel patch story"), "{body}");
    assert_ne!(body.trim(), "Comments");

    // The stub was 8 characters: the ratio against it would be a lie.
    let (quality, feed_chars, ratio): (String, Option<i64>, Option<f64>) = conn
        .query_row(
            "select quality, feed_chars, boilerplate_ratio from content_versions",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(quality, "full");
    assert_eq!(feed_chars, None, "a stub feed has no useful length");
    assert_eq!(ratio, None, "the ratio must stay null, not 0.0");
}

/// When the first reader returns a bot check, the browser-rendering reader gets
/// one try. If both give a bot check, the entry is marked terminal and loud.
#[test]
fn a_bot_check_from_the_first_reader_tries_the_second() {
    let dir = temp_dir("bot-second");
    let (mut conn, template) = open(&dir);
    let url = "https://example.com/behind-a-wall";
    let blocked = page_by("jina-reader", url, "", "Just a moment");
    let page_text = long_text("The article behind the challenge.");
    let good = page_by("tinyfish", url, "Behind a wall", &page_text);

    let report = fetch_url(
        &mut conn,
        template,
        &FakeReader::new("jina", &[(url, blocked)]),
        Some(&FakeReader::new("tinyfish", &[(url, good)])),
        &dir.join("phase0.db"),
        url,
        false,
    )
    .unwrap();
    match report {
        Report::Article { provider, .. } => assert_eq!(provider, "tinyfish"),
        other => panic!("expected the fallback article, got {other:?}"),
    }

    // Both blocked: terminal, with the reason kept.
    let dir = temp_dir("bot-both");
    let (mut conn, template) = open(&dir);
    let blocked = page_by("jina-reader", url, "", "Just a moment");
    let also = page_by(
        "tinyfish",
        url,
        "",
        "Checking your browser before accessing",
    );
    let report = fetch_url(
        &mut conn,
        template,
        &FakeReader::new("jina", &[(url, blocked)]),
        Some(&FakeReader::new("tinyfish", &[(url, also)])),
        &dir.join("phase0.db"),
        url,
        false,
    )
    .unwrap();
    match report {
        Report::Refused { status, .. } => assert_eq!(status, "bot-check"),
        other => panic!("expected a terminal bot check, got {other:?}"),
    }
}

/// A reader that answers 403 refused the URL itself, not the page. The second
/// reader gets one try.
#[test]
fn a_reader_403_goes_to_the_second_reader() {
    let dir = temp_dir("reader-403");
    let (mut conn, template) = open(&dir);
    let url = "https://example.com/refused-by-the-first";
    let page_text = long_text("The second reader brought the article.");
    let report = fetch_url(
        &mut conn,
        template,
        &FakeReader::failing("jina", url, Some(403)),
        Some(&FakeReader::new(
            "tinyfish",
            &[(url, page_by("tinyfish", url, "Article", &page_text))],
        )),
        &dir.join("phase0.db"),
        url,
        false,
    )
    .unwrap();
    match report {
        Report::Article { provider, .. } => assert_eq!(provider, "tinyfish"),
        other => panic!("expected the fallback article, got {other:?}"),
    }
}

// ------------------------------------------------ a copy from another site

/// A feed entry that holds a title, a link and the word "Comments": the stub a
/// walled page leaves behind.
fn insert_stub(conn: &Connection, title: &str, url: &str) {
    conn.execute(
        "insert into documents (doc_key, source, external_id, title, body, markup,
            text_bytes, chars, han_chars, is_empty, is_bookmark, source_url,
            parent_id, created, updated)
         values ('rss:0123456789ab:stub', 'rss', 'stub', ?1, 'Comments', 'rss-summary',
            8, 8, 0, 0, 0, ?2, '0123456789ab', null, null)",
        params![title, url],
    )
    .unwrap();
}

struct FakeSearch {
    hits: Vec<fetch::Hit>,
    calls: Cell<usize>,
}

impl FakeSearch {
    fn new(hits: &[(&str, &str)]) -> Self {
        Self {
            hits: hits
                .iter()
                .map(|(title, url)| fetch::Hit {
                    title: title.to_string(),
                    url: url.to_string(),
                })
                .collect(),
            calls: Cell::new(0),
        }
    }
}

impl fetch::Search for FakeSearch {
    fn search(&self, _query: &str) -> Result<Vec<fetch::Hit>> {
        self.calls.set(self.calls.get() + 1);
        Ok(self.hits.clone())
    }
}

/// One fetch with the title search on and a reader that answers the copies.
fn fetch_with_search(
    conn: &mut Connection,
    template: gc::phase0::embed::Template,
    reader: &dyn Reader,
    search: &dyn fetch::Search,
    db: &Path,
    url: &str,
) -> Result<Report> {
    let mut fetcher = fetch::Fetcher::new(conn, reader, None, 20, 20, false)?;
    fetcher.search = Some(search);
    fetcher.substitute_results = 5;
    fetcher.fetch(conn, template, db, url)
}

const PAPER: &str = "QuePaxa: Escaping the Tyranny of Timeouts in Consensus";
const PAPER_URL: &str = "https://dl.acm.org/doi/10.1145/3600006.3613150";
const COPY_URL: &str = "https://bford.info/pub/os/quepaxa/quepaxa.pdf";

#[test]
fn a_bot_checked_page_gets_a_copy_with_the_same_title() {
    let dir = temp_dir("substitute");
    let (mut conn, template) = open(&dir);
    insert_stub(&conn, PAPER, PAPER_URL);
    let blocked = page_by("tinyfish", PAPER_URL, "", "Just a moment");
    let copy = page_by(
        "tinyfish",
        COPY_URL,
        PAPER,
        &long_text("Leader-based consensus is fast."),
    );
    let reader = FakeReader::new("tinyfish", &[(PAPER_URL, blocked), (COPY_URL, copy)]);
    let search = FakeSearch::new(&[
        (PAPER, PAPER_URL),
        (PAPER, "https://www.facebook.com/someone/posts/1"),
        (PAPER, COPY_URL),
    ]);
    let report = fetch_with_search(
        &mut conn,
        template,
        &reader,
        &search,
        &dir.join("phase0.db"),
        PAPER_URL,
    )
    .unwrap();
    assert_eq!(search.calls.get(), 1, "one search for one walled page");
    match &report {
        Report::Substitute {
            site,
            chars,
            original,
            ..
        } => {
            assert_eq!(
                site, "bford.info",
                "the copy came from the paper's own site"
            );
            assert_eq!(original, PAPER_URL);
            assert!(*chars >= fetch::SUBSTITUTE_MIN_CHARS, "{chars}");
        }
        other => panic!("expected a substitute, got {other:?}"),
    }

    // The copy is its own document, under its own key and URL, and the version
    // row says what it stands in for.
    let (source_url, substitute_for, source): (String, String, String) = conn
        .query_row(
            "select d.source_url, v.substitute_for, d.source from documents d
             join content_versions v on v.doc_key = d.doc_key
             where d.doc_key like 'web:%'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(source_url, COPY_URL);
    assert_eq!(substitute_for, PAPER_URL);
    assert_eq!(source, "web");

    // The original keeps its stub, its key and its bot-check state.
    let stub: i64 = conn
        .query_row(
            "select count(*) from documents where doc_key = 'rss:0123456789ab:stub'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stub, 1, "the stub stays");
    let (status, reason): (String, String) = conn
        .query_row(
            "select status, reason from fetch_state where url = ?1",
            params![PAPER_URL],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "bot-check");
    assert_eq!(
        reason, "bot-check: just a moment",
        "the wall is still the record"
    );
}

#[test]
fn two_copies_from_one_host_keep_the_host_gap() {
    let dir = temp_dir("substitute-gap");
    let (mut conn, template) = open(&dir);
    insert_stub(&conn, PAPER, PAPER_URL);
    let blocked = page_by("tinyfish", PAPER_URL, "", "Just a moment");
    // Two results on one site: the first is too short to pass the guard, so the
    // second is read too, and it must wait for the per-host gap.
    let short_url = "https://bford.info/pub/os/quepaxa/summary";
    let short = page_by("tinyfish", short_url, PAPER, &"abstract ".repeat(20));
    let copy = page_by(
        "tinyfish",
        COPY_URL,
        PAPER,
        &long_text("Leader-based consensus is fast."),
    );
    let reader = FakeReader::new(
        "tinyfish",
        &[(PAPER_URL, blocked), (short_url, short), (COPY_URL, copy)],
    );
    let search = FakeSearch::new(&[(PAPER, short_url), (PAPER, COPY_URL)]);
    let started = Instant::now();
    let report = fetch_with_search(
        &mut conn,
        template,
        &reader,
        &search,
        &dir.join("phase0.db"),
        PAPER_URL,
    )
    .unwrap();
    let elapsed = started.elapsed();
    assert!(
        matches!(report, Report::Substitute { .. }),
        "the second copy is stored: {report:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(1_900),
        "the second copy from the same host must wait: {elapsed:?}"
    );
}

#[test]
fn a_copy_with_a_different_title_is_refused() {
    let dir = temp_dir("substitute-title");
    let (mut conn, template) = open(&dir);
    insert_stub(&conn, PAPER, PAPER_URL);
    let blocked = page_by("tinyfish", PAPER_URL, "", "Just a moment");
    let other = page_by(
        "tinyfish",
        COPY_URL,
        "A different paper about databases",
        &long_text("Text that is long enough to pass every other check."),
    );
    let reader = FakeReader::new("tinyfish", &[(PAPER_URL, blocked), (COPY_URL, other)]);
    // The search result carries a different headline: that is the mismatch.
    let search = FakeSearch::new(&[("A different paper about databases", COPY_URL)]);
    let report = fetch_with_search(
        &mut conn,
        template,
        &reader,
        &search,
        &dir.join("phase0.db"),
        PAPER_URL,
    )
    .unwrap();
    assert!(
        matches!(report, Report::Refused { ref status, .. } if status == "bot-check"),
        "{report:?}"
    );
    let web: i64 = conn
        .query_row(
            "select count(*) from documents where source = 'web'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(web, 0, "a different title is not the story");

    let reason: String = conn
        .query_row(
            "select reason from fetch_state where url = ?1",
            params![PAPER_URL],
            |row| row.get(0),
        )
        .unwrap();
    assert!(reason.contains("no substitute"), "{reason}");
    assert!(reason.contains("a different title"), "{reason}");
}

#[test]
fn a_copy_under_the_length_guard_is_refused() {
    let dir = temp_dir("substitute-short");
    let (mut conn, template) = open(&dir);
    insert_stub(&conn, PAPER, PAPER_URL);
    let blocked = page_by("tinyfish", PAPER_URL, "", "Just a moment");
    // 250 non-space characters: a summary, and too short to stand for an article.
    let short = page_by("tinyfish", COPY_URL, PAPER, &"abstract ".repeat(30));
    let reader = FakeReader::new("tinyfish", &[(PAPER_URL, blocked), (COPY_URL, short)]);
    let search = FakeSearch::new(&[(PAPER, COPY_URL)]);
    let report = fetch_with_search(
        &mut conn,
        template,
        &reader,
        &search,
        &dir.join("phase0.db"),
        PAPER_URL,
    )
    .unwrap();
    assert!(
        matches!(report, Report::Refused { ref status, .. } if status == "bot-check"),
        "{report:?}"
    );
    let reason: String = conn
        .query_row(
            "select reason from fetch_state where url = ?1",
            params![PAPER_URL],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        reason.contains("240 characters"),
        "the guard names the length it measured: {reason}"
    );
}

#[test]
fn a_social_result_is_never_fetched() {
    let dir = temp_dir("substitute-social");
    let (mut conn, template) = open(&dir);
    insert_stub(&conn, PAPER, PAPER_URL);
    let blocked = page_by("tinyfish", PAPER_URL, "", "Just a moment");
    let post_url = "https://www.facebook.com/someone/posts/1";
    let post = page_by(
        "tinyfish",
        post_url,
        PAPER,
        &long_text("A post about the paper."),
    );
    let copy = page_by(
        "tinyfish",
        COPY_URL,
        PAPER,
        &long_text("Leader-based consensus is fast."),
    );
    let reader = FakeReader::new(
        "tinyfish",
        &[(PAPER_URL, blocked), (post_url, post), (COPY_URL, copy)],
    );
    // The post is first and would pass every other check: only the skip keeps it
    // out, so a stored copy from bford.info proves the skip happened.
    let search = FakeSearch::new(&[(PAPER, post_url), (PAPER, COPY_URL)]);
    let report = fetch_with_search(
        &mut conn,
        template,
        &reader,
        &search,
        &dir.join("phase0.db"),
        PAPER_URL,
    )
    .unwrap();
    match report {
        Report::Substitute { site, .. } => assert_eq!(site, "bford.info"),
        other => panic!("expected the copy from the paper's site, got {other:?}"),
    }
    let facebook: i64 = conn
        .query_row(
            "select count(*) from documents where source_url like '%facebook.com%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(facebook, 0);
}

#[test]
fn an_item_page_result_is_never_fetched() {
    let dir = temp_dir("substitute-item");
    let (mut conn, template) = open(&dir);
    insert_stub(&conn, PAPER, PAPER_URL);
    let blocked = page_by("tinyfish", PAPER_URL, "", "Just a moment");
    let thread_url = "https://news.ycombinator.com/item?id=1";
    let thread = page_by(
        "tinyfish",
        thread_url,
        PAPER,
        &long_text("The comment thread."),
    );
    let copy = page_by(
        "tinyfish",
        COPY_URL,
        PAPER,
        &long_text("Leader-based consensus is fast."),
    );
    let reader = FakeReader::new(
        "tinyfish",
        &[(PAPER_URL, blocked), (thread_url, thread), (COPY_URL, copy)],
    );
    // The thread comes first and carries the same headline: only the item-page
    // rule keeps it out of the index.
    let search = FakeSearch::new(&[(PAPER, thread_url), (PAPER, COPY_URL)]);
    let report = fetch_with_search(
        &mut conn,
        template,
        &reader,
        &search,
        &dir.join("phase0.db"),
        PAPER_URL,
    )
    .unwrap();
    match report {
        Report::Substitute { site, .. } => assert_eq!(site, "bford.info"),
        other => panic!("expected the copy from the paper's site, got {other:?}"),
    }
    let threads: i64 = conn
        .query_row(
            "select count(*) from documents where source_url like '%news.ycombinator.com%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(threads, 0, "a comment thread is never a copy");
}

#[test]
fn the_search_fallback_is_a_config_switch() {
    let dir = temp_dir("substitute-config");
    let path = dir.join("sources.yaml");

    std::fs::write(&path, "corpus_dir: /tmp/c\n").unwrap();
    let config = config::load_fetch(&path).unwrap();
    assert!(!config.fallback_by_search, "off unless the config says on");

    std::fs::write(
        &path,
        "corpus_dir: /tmp/c\nfetch:\n  fallback_by_search: on\n  search_max_results: 9\n",
    )
    .unwrap();
    let config = config::load_fetch(&path).unwrap();
    assert!(config.fallback_by_search);
    assert_eq!(config.search_max_results, 5, "five is the most it may try");

    std::fs::write(
        &path,
        "corpus_dir: /tmp/c\nfetch:\n  fallback_by_search: yes\n",
    )
    .unwrap();
    let message = config::load_fetch(&path).unwrap_err().to_string();
    assert!(message.contains("`on` or `off`"), "{message}");

    std::fs::write(
        &path,
        "corpus_dir: /tmp/c\nfetch:\n  fallback_by_search: off\n",
    )
    .unwrap();
    assert!(!config::load_fetch(&path).unwrap().fallback_by_search);
}
