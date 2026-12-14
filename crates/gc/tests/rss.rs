//! The RSS connector: OPML, conditional GET, one transaction per feed, replay,
//! failure handling and the address guard. No test touches the network.

use anyhow::{anyhow, Result};
use gc::rss::{self, FeedConfig, Fetch, Request, Response, Sync};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/rss")
        .join(name)
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gc-rss-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// One stand-in for the network, holding recorded responses by URL.
struct Fake {
    responses: BTreeMap<String, Response>,
    requests: RefCell<Vec<Request>>,
}

impl Fake {
    fn new(responses: &[(&str, Response)]) -> Self {
        Self {
            responses: responses
                .iter()
                .map(|(url, response)| (url.to_string(), response.clone()))
                .collect(),
            requests: RefCell::new(Vec::new()),
        }
    }

    fn body(url: &str, body: &str) -> Response {
        Response {
            status: 200,
            etag: Some("\"v1\"".into()),
            last_modified: Some("Wed, 10 Dec 2026 09:00:00 GMT".into()),
            body: body.as_bytes().to_vec(),
            final_url: url.to_string(),
        }
    }
}

impl Fetch for Fake {
    fn get(&self, request: &Request) -> Result<Response> {
        self.requests.borrow_mut().push(request.clone());
        self.responses
            .get(&request.url)
            .cloned()
            .ok_or_else(|| anyhow!("no recorded response for {}", request.url))
    }
}

fn feed(id: &str, url: &str) -> FeedConfig {
    FeedConfig {
        id: id.to_string(),
        name: format!("feed {id}"),
        url: url.to_string(),
        interval_minutes: 60,
    }
}

fn read(name: &str) -> String {
    std::fs::read_to_string(fixture(name)).unwrap()
}

fn counts(conn: &rusqlite::Connection) -> (i64, i64) {
    let documents = conn
        .query_row(
            "select count(*) from documents where source = 'rss'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let passages = conn
        .query_row(
            "select count(*) from passages where source = 'rss'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    (documents, passages)
}

#[test]
fn opml_exports_hold_the_expected_feeds() {
    let reader = rss::parse_opml(&read("feeds.opml")).unwrap();
    let vesper = rss::parse_opml(&read("vesper-subs.opml")).unwrap();
    assert_eq!(reader.len(), 85);
    assert_eq!(vesper.len(), 102);

    let reader_urls: std::collections::BTreeSet<_> = reader.iter().map(|f| &f.url).collect();
    let vesper_urls: std::collections::BTreeSet<_> = vesper.iter().map(|f| &f.url).collect();
    assert_eq!(reader_urls.intersection(&vesper_urls).count(), 23);

    let mut all: Vec<rss::FeedEntry> = Vec::new();
    for feed in reader.iter().chain(vesper.iter()) {
        if !all.iter().any(|known| known.url == feed.url) {
            all.push(feed.clone());
        }
    }
    assert_eq!(all.len(), 164);
}

#[test]
fn opml_merge_keeps_a_known_feed_id() {
    let dir = temp_dir("merge");
    let config = dir.join("sources.yaml");
    std::fs::write(
        &config,
        "corpus_dir: ~/.local/share/corpus\n\n# keep this line\nsources:\n  - type: xpostsaver\n    name: xposts\n    path: ~/x.jsonl\n",
    )
    .unwrap();
    let first = rss::parse_opml(&read("feeds.opml")).unwrap();
    let (added, existing) = rss::merge_into_config(&config, &first[..5]).unwrap();
    assert_eq!((added, existing), (5, 0));
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.contains("# keep this line"), "comment lost:\n{text}");
    assert!(text.contains("type: rss"));
    assert!(text.contains("name: xposts"), "other source lost:\n{text}");

    let feeds = rss::load_rss(&config).unwrap();
    assert_eq!(feeds.len(), 5);
    let id = feeds[0].id.clone();

    let renamed: Vec<rss::FeedEntry> = first[..5]
        .iter()
        .map(|entry| rss::FeedEntry {
            title: format!("renamed {}", entry.title),
            url: entry.url.clone(),
        })
        .collect();
    let (added, existing) = rss::merge_into_config(&config, &renamed).unwrap();
    assert_eq!((added, existing), (0, 5));
    let feeds = rss::load_rss(&config).unwrap();
    assert_eq!(feeds[0].id, id, "the id changed when the feed was renamed");
}

#[test]
fn a_feed_is_indexed_and_an_identical_replay_changes_nothing() {
    let dir = temp_dir("replay");
    let db = dir.join("phase0.db");
    let (mut conn, template) = rss::open(&db).unwrap();
    let url = "https://example.com/feed";
    let fake = Fake::new(&[(url, Fake::body(url, &read("simple.xml")))]);
    let feed = feed("0123456789ab", url);

    let first = match rss::sync_feed(&mut conn, &feed, &fake, template, 10, 1).unwrap() {
        Sync::Updated(report) => report,
        Sync::NotModified { .. } => panic!("first fetch cannot be 304"),
    };
    assert_eq!(first.added, 3);
    assert_eq!(first.summary_only, 2);
    assert!(first.passages >= 3);
    let (documents, passages) = counts(&conn);
    assert_eq!(documents, 3);
    assert_eq!(passages, first.passages as i64);

    let body: String = conn
        .query_row(
            "select body from documents where external_id = 'fixture-entry-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(body.contains("Z 24-200"), "body: {body}");
    assert!(!body.contains('<'), "tags were not removed: {body}");

    let markup: String = conn
        .query_row(
            "select markup from documents where external_id = 'fixture-entry-2'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(markup, rss::MARKUP_SUMMARY);

    let second = match rss::sync_feed(&mut conn, &feed, &fake, template, 10, 1).unwrap() {
        Sync::Updated(report) => report,
        Sync::NotModified { .. } => panic!("a 200 cannot be 304"),
    };
    assert_eq!(second.added, 0);
    assert_eq!(second.updated, 0);
    assert_eq!(counts(&conn), (documents, passages));

    let state = rss::state_of(&conn, &feed.id).unwrap();
    assert_eq!(state.etag.as_deref(), Some("\"v1\""));
    assert!(state.next_poll_at > 0);
    assert_eq!(state.fail_count, 0);
    assert_eq!(fake.requests.borrow().len(), 2);
    assert_eq!(
        fake.requests.borrow()[1].etag.as_deref(),
        Some("\"v1\""),
        "the second request must be conditional"
    );
}

#[test]
fn not_modified_writes_no_document() {
    let dir = temp_dir("304");
    let db = dir.join("phase0.db");
    let (mut conn, template) = rss::open(&db).unwrap();
    let url = "https://example.com/feed";
    let fake = Fake::new(&[(
        url,
        Response {
            status: 304,
            etag: Some("\"v1\"".into()),
            last_modified: None,
            body: Vec::new(),
            final_url: url.to_string(),
        },
    )]);
    let feed = feed("0123456789ac", url);
    match rss::sync_feed(&mut conn, &feed, &fake, template, 10, 1).unwrap() {
        Sync::NotModified { next_poll_at } => assert!(next_poll_at > 0),
        Sync::Updated(_) => panic!("304 must not index anything"),
    }
    assert_eq!(counts(&conn), (0, 0));
}

#[test]
fn a_malformed_feed_leaves_the_corpus_alone() {
    let dir = temp_dir("malformed");
    let db = dir.join("phase0.db");
    let (mut conn, template) = rss::open(&db).unwrap();
    let url = "https://example.com/feed";
    let good = Fake::new(&[(url, Fake::body(url, &read("simple.xml")))]);
    let feed = feed("0123456789ad", url);
    rss::sync_feed(&mut conn, &feed, &good, template, 10, 1).unwrap();
    let before = counts(&conn);

    let bad = Fake::new(&[(url, Fake::body(url, &read("malformed.xml")))]);
    let error = rss::sync_feed(&mut conn, &feed, &bad, template, 10, 1).unwrap_err();
    assert!(
        format!("{error:#}").contains("not a feed"),
        "unexpected error: {error:#}"
    );
    assert_eq!(counts(&conn), before);
    let state = rss::state_of(&conn, &feed.id).unwrap();
    assert_eq!(state.fail_count, 1);
    assert!(state.last_error.unwrap().contains("not a feed"));
}

#[test]
fn a_poll_queues_one_job_and_writes_no_vector() {
    let dir = temp_dir("queue");
    let db = dir.join("phase0.db");
    let (mut conn, template) = rss::open(&db).unwrap();
    let url = "https://example.com/feed";
    let fake = Fake::new(&[(url, Fake::body(url, &read("simple.xml")))]);
    rss::sync_feed(
        &mut conn,
        &feed("0123456789ae", url),
        &fake,
        template,
        10,
        1,
    )
    .unwrap();
    let (documents, passages) = counts(&conn);
    assert_eq!(documents, 3);
    assert!(passages >= 3);
    let vectors: i64 = conn
        .query_row("select count(*) from passage_vec", [], |row| row.get(0))
        .unwrap();
    assert_eq!(vectors, 0, "the poll must leave embedding to the worker");
    let jobs: i64 = conn
        .query_row(
            "select count(*) from jobs where status = 'pending'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(jobs, 3, "one job per changed document");
}

#[test]
fn two_feeds_carrying_one_article_keep_one_document_each() {
    let dir = temp_dir("shared");
    let db = dir.join("phase0.db");
    let (mut conn, template) = rss::open(&db).unwrap();
    let first = "https://one.example.com/feed";
    let second = "https://two.example.com/feed";
    let fake = Fake::new(&[
        (first, Fake::body(first, &read("simple.xml"))),
        (second, Fake::body(second, &read("simple.xml"))),
    ]);
    for (id, url) in [("0123456789b1", first), ("0123456789b2", second)] {
        rss::sync_feed(&mut conn, &feed(id, url), &fake, template, 10, 1).unwrap();
    }
    let (documents, _) = counts(&conn);
    assert_eq!(documents, 6, "one row per (feed, entry)");
    let urls: i64 = conn
        .query_row(
            "select count(*) from documents where source_url = 'https://example.com/z-24-200'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(urls, 2, "both rows share the cluster URL");
}

#[test]
fn limit_caps_the_entries_per_feed() {
    let dir = temp_dir("limit");
    let db = dir.join("phase0.db");
    let (mut conn, template) = rss::open(&db).unwrap();
    let url = "https://example.com/feed";
    let fake = Fake::new(&[(url, Fake::body(url, &read("simple.xml")))]);
    let report = match rss::sync_feed(&mut conn, &feed("0123456789af", url), &fake, template, 2, 1)
        .unwrap()
    {
        Sync::Updated(report) => report,
        Sync::NotModified { .. } => panic!("expected a 200"),
    };
    assert_eq!(report.entries, 2);
    assert_eq!(counts(&conn).0, 2);
}

#[test]
fn atom_entries_are_read() {
    let dir = temp_dir("atom");
    let db = dir.join("phase0.db");
    let (mut conn, template) = rss::open(&db).unwrap();
    let url = "https://example.com/atom";
    let fake = Fake::new(&[(url, Fake::body(url, &read("atom.xml")))]);
    let report = match rss::sync_feed(
        &mut conn,
        &feed("0123456789ba", url),
        &fake,
        template,
        10,
        1,
    )
    .unwrap()
    {
        Sync::Updated(report) => report,
        Sync::NotModified { .. } => panic!("expected a 200"),
    };
    assert_eq!(report.added, 1);
    let title: String = conn
        .query_row(
            "select title from documents where source = 'rss'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(title, "Aurora over the harbour");
}

#[test]
fn private_and_local_addresses_are_refused() {
    for url in [
        "http://127.0.0.1/feed",
        "http://[::1]/feed",
        "http://10.1.2.3/feed",
        "http://127.0.0.1/feed",
        "http://169.254.1.1/feed",
        "http://100.64.0.1/feed",
        "http://[fc00::1]/feed",
        "http://[fe80::1]/feed",
        "file:///etc/passwd",
    ] {
        assert!(rss::check_url(url).is_err(), "{url} should be refused");
    }
    assert!(rss::check_url("https://93.184.216.34/feed").is_ok());
}

#[test]
fn the_body_cap_is_enforced() {
    assert!(rss::check_size(1024).is_ok());
    assert!(rss::check_size(5 * 1024 * 1024 + 1).is_err());
}

#[test]
fn html_becomes_plain_text() {
    let text = rss::html_to_text("<p>Hello <b>world</b> &amp; friends</p><script>bad()</script>");
    assert_eq!(text, "Hello world & friends");
}

/// A fetch that never answers, for a feed whose error must stay transient.
struct Unreachable(&'static str);

impl Fetch for Unreachable {
    fn get(&self, _request: &Request) -> Result<Response> {
        Err(anyhow!(self.0))
    }
}

/// A config with one dead feed, one transient failure and one healthy feed.
/// The dead feed already has three articles in the index.
fn prune_setup(name: &str) -> (PathBuf, PathBuf) {
    let dir = temp_dir(name);
    let config = dir.join("sources.yaml");
    std::fs::write(
        &config,
        "corpus_dir: ~/.local/share/corpus\n\n\
         # keep this line\n\
         sources:\n\
         - type: xpostsaver\n  name: xposts\n  path: ~/x.jsonl\n\
         - type: rss\n  id: 1111111111aa\n  name: Dead\n  url: https://dead.example.com/feed\n\
         - type: rss\n  id: 2222222222bb\n  name: Slow\n  url: https://slow.example.com/feed\n\
         - type: rss\n  id: 3333333333cc\n  name: Fine\n  url: https://fine.example.com/feed\n",
    )
    .unwrap();
    let db = dir.join("phase0.db");
    let (mut conn, template) = rss::open(&db).unwrap();

    let dead = "https://dead.example.com/feed";
    let good = Fake::new(&[(dead, Fake::body(dead, &read("simple.xml")))]);
    let dead_feed = feed("1111111111aa", dead);
    rss::sync_feed(&mut conn, &dead_feed, &good, template, 10, 1).unwrap();
    let gone = Fake::new(&[(
        dead,
        Response {
            status: 404,
            etag: None,
            last_modified: None,
            body: Vec::new(),
            final_url: dead.to_string(),
        },
    )]);
    assert!(rss::sync_feed(&mut conn, &dead_feed, &gone, template, 10, 1).is_err());

    let slow = feed("2222222222bb", "https://slow.example.com/feed");
    let timeout = Unreachable("cannot reach the feed: operation timed out");
    assert!(rss::sync_feed(&mut conn, &slow, &timeout, template, 10, 1).is_err());

    let fine = "https://fine.example.com/feed";
    let ok = Fake::new(&[(fine, Fake::body(fine, &read("simple.xml")))]);
    rss::sync_feed(&mut conn, &feed("3333333333cc", fine), &ok, template, 10, 1).unwrap();

    (config, db)
}

#[test]
fn a_terminal_failure_is_told_from_a_transient_one() {
    use rss::FailureKind::{Terminal, Transient};
    for error in [
        "Mises Wire returned HTTP 403",
        "Takashi Yasui returned HTTP 404",
        "Old blog returned HTTP 410",
        "Schneier on Security: the response is not a feed: unable to parse feed: missing text at position 226",
        "`www.wilsonleephoto.com` cannot be resolved: failed to lookup address information: \
         nodename nor servname provided, or not known",
    ] {
        assert_eq!(rss::classify_failure(error), Terminal, "{error}");
    }
    for error in [
        "cannot reach https://www.sophos.com/en-us/blog: error sending request for url \
         (https://www.sophos.com/en-us/blog): operation timed out",
        "Busy feed returned HTTP 429",
        "Broken service returned HTTP 503",
        "connection reset by peer",
        "`example.com` cannot be resolved: failed to lookup address information: \
         Temporary failure in name resolution",
        "something new that prune has not seen before",
    ] {
        assert_eq!(rss::classify_failure(error), Transient, "{error}");
    }
}

#[test]
fn prune_removes_a_dead_feed_and_keeps_its_documents() {
    let (config, db) = prune_setup("prune");
    let report = rss::prune(&config, &db, false).unwrap();

    assert_eq!(report.removed.len(), 1);
    assert_eq!(report.removed[0].feed.id, "1111111111aa");
    assert!(report.removed[0].error.contains("404"));
    assert_eq!(report.transient.len(), 1);
    assert_eq!(report.transient[0].feed.id, "2222222222bb");
    assert_eq!(report.healthy, 1);
    assert_eq!(report.feeds_before, 3);
    assert_eq!(report.feeds_after, 2);
    assert_eq!(report.documents, 3);

    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.contains("# keep this line"), "comment lost:\n{text}");
    assert!(text.contains("name: xposts"), "other source lost:\n{text}");
    assert!(
        !text.contains("Dead"),
        "dead feed still in the config:\n{text}"
    );
    assert!(
        text.contains("name: Slow"),
        "transient feed was removed:\n{text}"
    );
    assert!(
        text.contains("name: Fine"),
        "healthy feed was removed:\n{text}"
    );
    assert_eq!(rss::load_rss(&config).unwrap().len(), 2);

    let conn = rusqlite::Connection::open(&db).unwrap();
    let dead_state: i64 = conn
        .query_row(
            "select count(*) from feed_state where feed_id = '1111111111aa'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(dead_state, 0, "the removed feed kept its feed_state row");
    let slow_state: i64 = conn
        .query_row(
            "select count(*) from feed_state where feed_id = '2222222222bb'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(slow_state, 1, "the transient feed lost its state");

    let documents: i64 = conn
        .query_row(
            "select count(*) from documents where parent_id = '1111111111aa'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(documents, 3, "prune must not delete indexed articles");
    let passages: i64 = conn
        .query_row(
            "select count(*) from passages where doc_key like 'rss:1111111111aa:%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(passages >= 3, "passages lost: {passages}");
}

#[test]
fn prune_dry_run_changes_nothing() {
    let (config, db) = prune_setup("prune-dry");
    let before = std::fs::read_to_string(&config).unwrap();
    let report = rss::prune(&config, &db, true).unwrap();

    assert_eq!(report.removed.len(), 1);
    assert_eq!(report.transient.len(), 1);
    assert_eq!(report.feeds_after, report.feeds_before);
    assert_eq!(std::fs::read_to_string(&config).unwrap(), before);

    let conn = rusqlite::Connection::open(&db).unwrap();
    let states: i64 = conn
        .query_row("select count(*) from feed_state", [], |row| row.get(0))
        .unwrap();
    assert_eq!(states, 3);
    let documents: i64 = conn
        .query_row(
            "select count(*) from documents where source = 'rss'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(documents, 6);
}

#[test]
fn a_not_modified_answer_is_not_a_redirect() {
    for status in [301, 302, 303, 307, 308] {
        assert!(rss::is_redirect(status), "{status} is a redirect");
    }
    for status in [200, 304, 404] {
        assert!(!rss::is_redirect(status), "{status} must not be a redirect");
    }
}

#[test]
fn a_stub_entry_queues_a_fetch_for_its_own_link() {
    let dir = temp_dir("stub-queue");
    let db = dir.join("phase0.db");
    let (mut conn, template) = rss::open(&db).unwrap();
    let url = "https://example.com/feed";
    let fake = Fake::new(&[(url, Fake::body(url, &read("simple.xml")))]);

    let report = match rss::sync_feed_with(
        &mut conn,
        &feed("0123456789bb", url),
        &fake,
        template,
        10,
        1,
        Some(1),
    )
    .unwrap()
    {
        Sync::Updated(report) => report,
        Sync::NotModified { .. } => panic!("a 200 cannot be 304"),
    };
    assert!(report.queued <= 1, "the cap of 1 was passed: {report:?}");

    let payloads: Vec<String> = conn
        .prepare("select payload from jobs where kind = 'fetch_page' and status = 'pending'")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(payloads.len(), report.queued);
    for payload in &payloads {
        assert!(
            payload.contains("https://example.com/"),
            "the entry's own link is the URL: {payload}"
        );
    }
}

#[test]
fn a_poll_leaves_a_fetched_article_alone() {
    let dir = temp_dir("stub-kept");
    let db = dir.join("phase0.db");
    let (mut conn, template) = rss::open(&db).unwrap();
    let url = "https://example.com/feed";
    let fake = Fake::new(&[(url, Fake::body(url, &read("simple.xml")))]);
    let config = feed("0123456789bc", url);
    rss::sync_feed(&mut conn, &config, &fake, template, 10, 1).unwrap();

    // What a fetched page leaves behind: the article under the entry's key.
    conn.execute(
        "update documents set body = ?1, chars = 4000, markup = ?2
         where external_id = 'fixture-entry-2'",
        rusqlite::params!["the article body the fetch stored", rss::MARKUP_ARTICLE],
    )
    .unwrap();

    let report = match rss::sync_feed(&mut conn, &config, &fake, template, 10, 1).unwrap() {
        Sync::Updated(report) => report,
        Sync::NotModified { .. } => panic!("a 200 cannot be 304"),
    };
    assert_eq!(report.updated, 0, "the poll rewrote a fetched article");
    let body: String = conn
        .query_row(
            "select body from documents where external_id = 'fixture-entry-2'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(body, "the article body the fetch stored");
}

/// A text post in the HN feed points at its own item page. That page is a
/// comment thread; it is never fetched, and the summary stays the stub.
#[test]
fn an_item_page_link_is_never_queued_for_a_fetch() {
    let dir = temp_dir("item-link");
    let db = dir.join("phase0.db");
    let (mut conn, template) = rss::open(&db).unwrap();
    let url = "https://example.com/feed";
    let xml = "<rss version=\"2.0\"><channel><title>t</title><link>https://example.com/</link>\
        <item><title>Ask HN: a question</title>\
        <link>https://news.ycombinator.com/item?id=50856923</link>\
        <guid>item-1</guid><description>Comments</description></item></channel></rss>";
    let fake = Fake::new(&[(url, Fake::body(url, xml))]);
    let report = match rss::sync_feed_with(
        &mut conn,
        &feed("0123456789bd", url),
        &fake,
        template,
        10,
        1,
        Some(20),
    )
    .unwrap()
    {
        Sync::Updated(report) => report,
        Sync::NotModified { .. } => panic!("a 200 cannot be 304"),
    };
    assert_eq!(report.queued, 0, "the item page was queued");
    let jobs: i64 = conn
        .query_row(
            "select count(*) from jobs where kind = 'fetch_page'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(jobs, 0);
}
