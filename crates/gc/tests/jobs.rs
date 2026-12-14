//! The embedding job queue: enqueue on change, the claim, the worker, failure
//! and retry, and the upgrade of a database that predates the `jobs` table.
//! No test touches the network.

use anyhow::{anyhow, Result};
use gc::jobs::{self, EmbedPayload, MAX_ATTEMPTS};
use gc::phase0::embed::Template;
use gc::rss::{self, FeedConfig, Fetch, Request, Response};
use gc::xposts::Embedder;
use rusqlite::{params, Connection};
use std::cell::RefCell;
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/rss")
        .join(name)
}

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gc-jobs-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("phase0.db")
}

/// A stand-in for the network.
struct Fake {
    body: RefCell<String>,
    url: String,
}

impl Fake {
    fn new(body: &str) -> Self {
        Self {
            body: RefCell::new(body.to_string()),
            url: "https://example.com/feed".to_string(),
        }
    }
}

impl Fetch for Fake {
    fn get(&self, _request: &Request) -> Result<Response> {
        Ok(Response {
            status: 200,
            etag: None,
            last_modified: None,
            body: self.body.borrow().as_bytes().to_vec(),
            final_url: self.url.clone(),
        })
    }
}

/// A stand-in for llama-server: a vector per input, or an error.
struct FakeEmbedder {
    dim: usize,
}

impl Embedder for FakeEmbedder {
    fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>> {
        Ok(inputs
            .iter()
            .enumerate()
            .map(|(index, _)| {
                let mut vector = vec![0.05_f32; self.dim];
                vector[index % self.dim] = 1.0;
                vector
            })
            .collect())
    }
}

struct Down;

impl Embedder for Down {
    fn embed(&self, _inputs: &[String]) -> Result<Vec<Vec<f32>>> {
        Err(anyhow!("the embedding server is down"))
    }
}

fn feed() -> FeedConfig {
    FeedConfig {
        id: "0123456789ab".to_string(),
        name: "feed".to_string(),
        url: "https://example.com/feed".to_string(),
        interval_minutes: 60,
    }
}

/// Poll the simple fixture once. It carries three entries.
fn poll(conn: &mut Connection, template: Template, limit: usize) {
    let xml = std::fs::read_to_string(fixture("simple.xml")).unwrap();
    let fake = Fake::new(&xml);
    rss::sync_feed(conn, &feed(), &fake, template, limit, 1).unwrap();
}

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn vectors(conn: &Connection) -> i64 {
    count(conn, "select count(*) from passage_vec")
}

fn job_state(conn: &Connection, id: i64) -> (String, i64, Option<String>, i64) {
    conn.query_row(
        "select status, attempts, last_error, run_after from jobs where id = ?1",
        params![id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )
    .unwrap()
}

#[test]
fn a_changed_poll_queues_one_job_per_document() {
    let db = temp_db("enqueue");
    let (mut conn, template) = rss::open(&db).unwrap();
    poll(&mut conn, template, 10);

    assert_eq!(vectors(&conn), 0, "the poll must not embed");
    assert_eq!(count(&conn, "select count(*) from jobs"), 3);

    let payload: String = conn
        .query_row("select payload from jobs order by id limit 1", [], |row| {
            row.get(0)
        })
        .unwrap();
    let payload: EmbedPayload = serde_json::from_str(&payload).unwrap();
    assert!(
        payload.doc_key.starts_with("rss:0123456789ab:"),
        "{payload:?}"
    );
    assert_eq!(payload.template, template.name());

    let status = jobs::status_of(&conn).unwrap();
    assert_eq!(status.pending, 3);
    assert_eq!(status.done, 0);
}

#[test]
fn an_unchanged_poll_queues_nothing_new() {
    let db = temp_db("unchanged");
    let (mut conn, template) = rss::open(&db).unwrap();
    poll(&mut conn, template, 10);
    assert_eq!(count(&conn, "select count(*) from jobs"), 3);

    // A second poll finds the same three entries with the same text.
    poll(&mut conn, template, 10);
    assert_eq!(
        count(&conn, "select count(*) from jobs"),
        3,
        "an unchanged document must not be queued twice"
    );
}

#[test]
fn the_worker_writes_vectors_and_marks_the_job_done() {
    let db = temp_db("worker");
    let (mut conn, template) = rss::open(&db).unwrap();
    poll(&mut conn, template, 10);

    let job = jobs::claim(&mut conn).unwrap().expect("a queued job");
    let passages: i64 = conn
        .query_row(
            "select count(*) from passages where doc_key = ?1",
            params![job.doc_key()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(passages >= 1);

    let embedded = jobs::run_job(
        &mut conn,
        &job,
        &FakeEmbedder {
            dim: template.dim(),
        },
        template,
    )
    .unwrap();
    assert_eq!(embedded as i64, passages);
    assert_eq!(vectors(&conn), passages);

    let state = job_state(&conn, job.id);
    assert_eq!(state.0, "done");
    assert_eq!(vectors(&conn), passages, "each passage has one vector");
    let missing: i64 = conn
        .query_row(
            "select count(*) from passages p where p.doc_key = ?1
             and not exists (select 1 from passage_vec v where v.rowid = p.id)",
            params![job.doc_key()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(missing, 0);
}

#[test]
fn two_workers_do_not_take_the_same_job() {
    let db = temp_db("claim");
    let (mut conn, template) = rss::open(&db).unwrap();
    poll(&mut conn, template, 2);
    assert_eq!(
        count(&conn, "select count(*) from jobs where status='pending'"),
        2
    );

    // Two connections, as two worker processes would have.
    let mut first = Connection::open(&db).unwrap();
    let mut second = Connection::open(&db).unwrap();
    let one = jobs::claim(&mut first).unwrap().expect("first claim");
    let two = jobs::claim(&mut second).unwrap().expect("second claim");
    assert_ne!(one.id, two.id, "two workers took the same job");
    assert!(
        jobs::claim(&mut first).unwrap().is_none(),
        "only two are queued"
    );
    assert_eq!(
        count(&conn, "select count(*) from jobs where status='running'"),
        2
    );
}

#[test]
fn a_failing_embedder_retries_then_fails() {
    let db = temp_db("fail");
    let (mut conn, template) = rss::open(&db).unwrap();
    poll(&mut conn, template, 2);
    let id: i64 = conn
        .query_row("select min(id) from jobs", [], |row| row.get(0))
        .unwrap();

    let mut seen = Vec::new();
    for attempt in 1..=MAX_ATTEMPTS {
        conn.execute("update jobs set run_after = 0 where id = ?1", params![id])
            .unwrap();
        let job = jobs::claim(&mut conn).unwrap().expect("a job to claim");
        assert_eq!(job.id, id);
        assert!(jobs::run_job(&mut conn, &job, &Down, template).is_err());
        let state = job_state(&conn, id);
        assert_eq!(state.1, attempt, "attempts must count");
        seen.push(state);
    }

    let (last_status, attempts, last_error, _) = seen.last().unwrap();
    assert_eq!(last_status, "failed");
    assert_eq!(*attempts, MAX_ATTEMPTS);
    assert!(last_error.as_deref().unwrap_or("").contains("down"));
    // The earlier failures went back to pending with a growing wait.
    assert_eq!(seen[0].0, "pending");
    assert!(seen[0].3 > 0, "a retry must wait");
    assert!(seen[1].3 > seen[0].3, "the wait must grow");

    let status = jobs::status_of(&conn).unwrap();
    assert_eq!(status.failed, 1);
    assert_eq!(status.pending, 1, "the other job is still waiting");

    assert_eq!(jobs::retry_failed(&conn).unwrap(), 1);
    let (state, attempts, error, run_after) = job_state(&conn, id);
    assert_eq!(state, "pending");
    assert_eq!(attempts, 0);
    assert_eq!(error, None);
    assert_eq!(run_after, 0);

    // And it can then be embedded.
    let job = jobs::claim(&mut conn).unwrap().expect("the retried job");
    jobs::run_job(
        &mut conn,
        &job,
        &FakeEmbedder {
            dim: template.dim(),
        },
        template,
    )
    .unwrap();
    assert_eq!(job_state(&conn, id).0, "done");
}

#[test]
fn an_old_database_upgrades_and_skips_embedded_documents() {
    let db = temp_db("upgrade");
    let (mut conn, template) = rss::open(&db).unwrap();
    poll(&mut conn, template, 10);

    // The old code wrote its vectors inline and had no queue at all.
    let doc_key: String = conn
        .query_row(
            "select doc_key from documents where source = 'rss' order by doc_key limit 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let ids: Vec<i64> = conn
        .prepare("select id from passages where doc_key = ?1")
        .unwrap()
        .query_map(params![doc_key], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    for id in &ids {
        conn.execute(
            "insert into passage_vec (rowid, embedding) values (?1, ?2)",
            params![id, gc::vec::vector_blob(&vec![0.5_f32; template.dim()])],
        )
        .unwrap();
    }
    conn.execute_batch("drop index if exists jobs_status_id; drop table jobs;")
        .unwrap();

    // Opening it now creates the table in place, with the data intact.
    let (conn, template) = jobs::open(&db).unwrap();
    assert_eq!(
        count(&conn, "select count(*) from documents where source='rss'"),
        3
    );
    assert_eq!(count(&conn, "select count(*) from jobs"), 0);

    assert!(
        !jobs::enqueue(&conn, &doc_key, template).unwrap(),
        "a document that already has vectors must not be queued"
    );
    let other: String = conn
        .query_row(
            "select doc_key from documents where source = 'rss' and doc_key != ?1 limit 1",
            params![doc_key],
            |row| row.get(0),
        )
        .unwrap();
    assert!(jobs::enqueue(&conn, &other, template).unwrap());
    assert_eq!(count(&conn, "select count(*) from jobs"), 1);
}

#[test]
fn a_stuck_job_is_reclaimed_and_then_completes() {
    let db = temp_db("stuck");
    let (mut conn, template) = rss::open(&db).unwrap();
    poll(&mut conn, template, 2);
    let job = jobs::claim(&mut conn).unwrap().expect("a queued job");
    assert_eq!(job_state(&conn, job.id).0, "running");

    // The worker died twenty minutes ago.
    conn.execute(
        "update jobs set updated = strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-20 minutes')
         where id = ?1",
        params![job.id],
    )
    .unwrap();
    assert_eq!(jobs::reclaim_stuck(&conn, 15 * 60).unwrap(), 1);
    let (state, attempts, error, run_after) = job_state(&conn, job.id);
    assert_eq!(state, "pending");
    assert_eq!(attempts, 1, "a reclaim counts as an attempt");
    assert!(error.unwrap_or_default().contains("worker stopped"));
    assert_eq!(run_after, 0);

    let job = jobs::claim(&mut conn).unwrap().expect("the reclaimed job");
    jobs::run_job(
        &mut conn,
        &job,
        &FakeEmbedder {
            dim: template.dim(),
        },
        template,
    )
    .unwrap();
    assert_eq!(job_state(&conn, job.id).0, "done");
}

#[test]
fn a_job_that_kills_every_worker_ends_failed_at_the_limit() {
    let db = temp_db("reclaim-limit");
    let (mut conn, template) = rss::open(&db).unwrap();
    poll(&mut conn, template, 2);
    let mut job = jobs::claim(&mut conn).unwrap().expect("a queued job");

    // The worker dies every time, so each reclaim is one attempt and no run
    // ever finishes. At MAX_ATTEMPTS the job must stop instead of coming back.
    let mut seen = Vec::new();
    for _ in 0..MAX_ATTEMPTS {
        conn.execute(
            "update jobs set updated = strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-20 minutes')
             where id = ?1",
            params![job.id],
        )
        .unwrap();
        assert_eq!(jobs::reclaim_stuck(&conn, 15 * 60).unwrap(), 1);
        seen.push(job_state(&conn, job.id));
        if seen.last().unwrap().0 == "failed" {
            break;
        }
        job = jobs::claim(&mut conn).unwrap().expect("the reclaimed job");
    }

    let (status, attempts, error, _) = seen.last().unwrap();
    assert_eq!(*status, "failed");
    assert_eq!(*attempts, MAX_ATTEMPTS);
    assert!(error.as_deref().unwrap_or("").contains("worker stopped"));
    assert_eq!(
        seen.len() as i64,
        MAX_ATTEMPTS,
        "exactly one attempt per reclaim"
    );
    // A failed job is not reclaimed again.
    assert_eq!(jobs::reclaim_stuck(&conn, 15 * 60).unwrap(), 0);
}

#[test]
fn a_job_running_for_a_minute_is_left_alone() {
    let db = temp_db("not-stuck");
    let (mut conn, template) = rss::open(&db).unwrap();
    poll(&mut conn, template, 2);
    let job = jobs::claim(&mut conn).unwrap().expect("a queued job");
    conn.execute(
        "update jobs set updated = strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-1 minutes')
         where id = ?1",
        params![job.id],
    )
    .unwrap();

    assert_eq!(jobs::reclaim_stuck(&conn, 15 * 60).unwrap(), 0);
    assert_eq!(job_state(&conn, job.id).0, "running");
    assert_eq!(job_state(&conn, job.id).1, 0);
}

#[test]
fn a_job_with_an_unknown_template_fails_and_names_it() {
    let db = temp_db("unknown-template");
    let (mut conn, template) = rss::open(&db).unwrap();
    poll(&mut conn, template, 1);

    let mut job = jobs::claim(&mut conn).unwrap().expect("a job to claim");
    let mut payload: EmbedPayload = serde_json::from_str(&job.payload).unwrap();
    payload.template = "gone".to_string();
    job.payload = serde_json::to_string(&payload).unwrap();

    let error = jobs::run_job(
        &mut conn,
        &job,
        &FakeEmbedder {
            dim: template.dim(),
        },
        template,
    )
    .unwrap_err()
    .to_string();

    assert!(error.contains("`gone`"), "{error}");
    let (status, attempts, last_error, _) = job_state(&conn, job.id);
    assert_eq!(status, "pending", "a failed attempt goes back to the queue");
    assert_eq!(attempts, 1);
    assert!(last_error.unwrap_or_default().contains("`gone`"));
    assert_eq!(vectors(&conn), 0, "no vector is written with a guess");
}
