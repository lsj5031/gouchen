//! The embedding job queue.
//!
//! A connector writes documents, passages and FTS rows, then puts one pending
//! job per changed document in `jobs` and commits. It never calls the embedding
//! server, so a slow or stopped server cannot stall an import. `gc jobs run`
//! claims a job, embeds that document's passages with the index template,
//! writes `passage_vec`, and marks the job done in the same transaction.
//!
//! Claims are made inside an immediate transaction, so two workers never take
//! the same job. A failed embedding leaves the job pending with a growing wait;
//! after five attempts it becomes failed, and `gc jobs retry --failed` returns
//! it to the queue.

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::phase0::embed::{Client, Template};
use crate::xposts::Embedder;

/// Embed one document's passages.
pub const KIND_EMBED_DOCUMENT: &str = "embed_document";
/// Fetch one bookmarked URL with the reader service.
pub const KIND_FETCH_PAGE: &str = "fetch_page";
/// Attempts before a job is marked failed.
pub const MAX_ATTEMPTS: i64 = 5;
/// How long a job may stay `running` before it is taken back.
pub const STUCK_AFTER_SECONDS: i64 = 15 * 60;

pub const JOBS_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS jobs (
    id          INTEGER PRIMARY KEY,
    kind        TEXT NOT NULL,
    payload     TEXT NOT NULL,
    status      TEXT NOT NULL DEFAULT 'pending',
    attempts    INTEGER NOT NULL DEFAULT 0,
    last_error  TEXT,
    run_after   INTEGER NOT NULL DEFAULT 0,
    created     TEXT NOT NULL,
    updated     TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS jobs_status_id ON jobs (status, id);
";

/// What an `embed_document` job needs. The template is fixed when the job is
/// queued, so a later model change cannot mix two vector spaces in one index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbedPayload {
    pub doc_key: String,
    pub template: String,
}

/// What a `fetch_page` job needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchPayload {
    pub url: String,
}

/// Queue one page fetch, unless the same URL already waits in the queue.
/// The URL must already be canonical (`text::match_url`).
pub fn enqueue_fetch(conn: &Connection, url: &str) -> Result<bool> {
    let payload = serde_json::to_string(&FetchPayload {
        url: url.to_string(),
    })?;
    let inserted = conn.execute(
        "INSERT INTO jobs (kind, payload, status, attempts, run_after, created, updated)
         SELECT ?1, ?2, 'pending', 0, 0,
                strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
         WHERE NOT EXISTS (
                 SELECT 1 FROM jobs
                 WHERE kind = ?1 AND payload = ?2 AND status IN ('pending', 'running'))",
        params![KIND_FETCH_PAGE, payload],
    )?;
    Ok(inserted > 0)
}

/// One claimed job.
#[derive(Debug, Clone)]
pub struct Job {
    pub id: i64,
    pub kind: String,
    pub payload: String,
    pub attempts: i64,
}

impl Job {
    /// The document this job embeds, for a log line.
    pub fn doc_key(&self) -> String {
        serde_json::from_str::<EmbedPayload>(&self.payload)
            .map(|payload| payload.doc_key)
            .unwrap_or_else(|_| self.payload.clone())
    }

    /// The URL a fetch job reads, for a log line.
    pub fn url(&self) -> String {
        serde_json::from_str::<FetchPayload>(&self.payload)
            .map(|payload| payload.url)
            .unwrap_or_else(|_| self.payload.clone())
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Wait before the next attempt: 1, 2, 4, 8 minutes.
fn backoff(attempts: i64) -> i64 {
    let minutes = 1_i64 << (attempts.clamp(1, 4) - 1);
    minutes * 60
}

/// Open the index and create the queue if it is not there yet.
pub fn open(db: &Path) -> Result<(Connection, Template)> {
    let (conn, template) = crate::xposts::open(db)?;
    conn.execute_batch(JOBS_SCHEMA)?;
    Ok((conn, template))
}

/// Queue one document, unless it already has vectors or a job is waiting.
///
/// The vector check is what stops a re-import of already embedded text from
/// queuing work a second time. It also covers the upgrade path: a database
/// built before this table existed has its vectors, so nothing is enqueued.
pub fn enqueue(conn: &Connection, doc_key: &str, template: Template) -> Result<bool> {
    let payload = serde_json::to_string(&EmbedPayload {
        doc_key: doc_key.to_string(),
        template: template.name().to_string(),
    })?;
    let inserted = conn.execute(
        "INSERT INTO jobs (kind, payload, status, attempts, run_after, created, updated)
         SELECT ?1, ?2, 'pending', 0, 0,
                strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
         WHERE NOT EXISTS (
                 SELECT 1 FROM jobs
                 WHERE kind = ?1 AND payload = ?2 AND status IN ('pending', 'running'))
           AND NOT EXISTS (
                 SELECT 1 FROM passage_vec v JOIN passages p ON p.id = v.rowid
                 WHERE p.doc_key = ?3)",
        params![KIND_EMBED_DOCUMENT, payload, doc_key],
    )?;
    Ok(inserted > 0)
}

/// Take the oldest job that is ready. The claim is one immediate transaction,
/// so two workers cannot both take it.
pub fn claim(conn: &mut Connection) -> Result<Option<Job>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let job = tx
        .query_row(
            "SELECT id, kind, payload, attempts FROM jobs
             WHERE status = 'pending' AND run_after <= ?1
             ORDER BY id LIMIT 1",
            params![now_unix()],
            |row| {
                Ok(Job {
                    id: row.get(0)?,
                    kind: row.get(1)?,
                    payload: row.get(2)?,
                    attempts: row.get(3)?,
                })
            },
        )
        .optional()?;
    let Some(job) = job else {
        tx.commit()?;
        return Ok(None);
    };
    let claimed = tx.execute(
        "UPDATE jobs SET status = 'running',
                         updated = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
         WHERE id = ?1 AND status = 'pending'",
        params![job.id],
    )?;
    tx.commit()?;
    Ok((claimed == 1).then_some(job))
}

/// Mark a job done. Visible to the fetch path, which commits its own work.
pub fn finish_job(conn: &Connection, job: &Job) -> Result<()> {
    finish(conn, job)
}

/// Record a failure: a growing wait, then a terminal `failed`.
pub fn fail_job(conn: &Connection, job: &Job, error: &str) -> Result<()> {
    fail(conn, job, error)
}

fn fail(conn: &Connection, job: &Job, error: &str) -> Result<()> {
    let attempts = job.attempts + 1;
    let (status, run_after) = if attempts >= MAX_ATTEMPTS {
        ("failed", 0)
    } else {
        ("pending", now_unix() + backoff(attempts))
    };
    conn.execute(
        "UPDATE jobs SET status = ?2, attempts = ?3, last_error = ?4, run_after = ?5,
                         updated = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
         WHERE id = ?1",
        params![job.id, status, attempts, error, run_after],
    )?;
    Ok(())
}

fn finish(conn: &Connection, job: &Job) -> Result<()> {
    conn.execute(
        "UPDATE jobs SET status = 'done', last_error = NULL,
                         updated = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
         WHERE id = ?1",
        params![job.id],
    )?;
    Ok(())
}

/// Embed one claimed job's passages and store the vectors. The vectors and the
/// `done` mark commit together, so a crash leaves the job running (and it is
/// reclaimed by `gc jobs retry --stuck`, or by the same document being queued
/// again) rather than half written.
///
/// Returns the number of passages embedded.
pub fn run_job(
    conn: &mut Connection,
    job: &Job,
    embedder: &dyn Embedder,
    fallback: Template,
) -> Result<usize> {
    if job.kind != KIND_EMBED_DOCUMENT {
        let error = format!("unknown job kind `{}`", job.kind);
        fail(conn, job, &error)?;
        bail!("{error}");
    }
    let payload: EmbedPayload = serde_json::from_str(&job.payload)
        .with_context(|| format!("job {} has a payload that is not valid JSON", job.id))?;
    // Never embed a job with a template the queue did not name.
    let template = match Template::parse(&payload.template) {
        Ok(template) => template,
        Err(error) => {
            let error = format!(
                "the job names template `{}`, which this build does not know: {error}. The index \
                 is `{}`",
                payload.template,
                fallback.name()
            );
            fail(conn, job, &error)?;
            bail!("{error}");
        }
    };
    if template.name() != payload.template {
        let error = format!(
            "the job names template `{}` but this build read `{}`; the job is not embedded",
            payload.template,
            template.name()
        );
        fail(conn, job, &error)?;
        bail!("{error}");
    }
    if template.dim() != fallback.dim() {
        let error = format!(
            "the job was queued for template `{}` ({} dimensions) but the index is `{}` ({} dimensions)",
            template.name(),
            template.dim(),
            fallback.name(),
            fallback.dim()
        );
        fail(conn, job, &error)?;
        bail!("{error}");
    }

    let passages: Vec<(i64, String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT id, title, body FROM passages WHERE doc_key = ?1 ORDER BY ordinal, id",
        )?;
        let rows = stmt.query_map(params![payload.doc_key], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    if passages.is_empty() {
        finish(conn, job)?;
        return Ok(0);
    }

    let inputs: Vec<String> = passages
        .iter()
        .map(|(_, title, body)| template.document(title, body))
        .collect();
    let vectors = match embedder.embed(&inputs) {
        Ok(vectors) => vectors,
        Err(error) => {
            fail(conn, job, &format!("{error:#}"))?;
            return Err(error);
        }
    };
    if vectors.len() != inputs.len() {
        let error = format!(
            "the embedder returned {} vectors for {} passages",
            vectors.len(),
            inputs.len()
        );
        fail(conn, job, &error)?;
        bail!("{error}");
    }
    for vector in &vectors {
        if vector.len() != template.dim() {
            let error = format!(
                "expected {} dimensions, got {}",
                template.dim(),
                vector.len()
            );
            fail(conn, job, &error)?;
            bail!("{error}");
        }
    }

    let tx = conn.transaction()?;
    {
        let mut drop_vec = tx.prepare("DELETE FROM passage_vec WHERE rowid = ?1")?;
        let mut add_vec =
            tx.prepare("INSERT INTO passage_vec (rowid, embedding) VALUES (?1, ?2)")?;
        for ((id, _, _), vector) in passages.iter().zip(vectors.iter()) {
            drop_vec.execute(params![id])?;
            add_vec.execute(params![id, crate::vec::vector_blob(vector)])?;
        }
        finish(&tx, job)?;
    }
    tx.commit()?;
    Ok(passages.len())
}

#[derive(Debug, Default)]
pub struct Status {
    pub pending: i64,
    pub running: i64,
    pub done: i64,
    pub failed: i64,
    /// Age of the oldest waiting job, in seconds.
    pub oldest_pending: Option<i64>,
    /// Vectors stored for the whole index, and passages still waiting for one.
    pub vectors: i64,
    pub without_vectors: i64,
}

pub fn status_of(conn: &Connection) -> Result<Status> {
    let mut status = Status::default();
    let mut stmt = conn.prepare("SELECT status, count(*) FROM jobs GROUP BY status")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    for row in rows {
        let (name, count) = row?;
        match name.as_str() {
            "pending" => status.pending = count,
            "running" => status.running = count,
            "done" => status.done = count,
            "failed" => status.failed = count,
            _ => {}
        }
    }
    status.oldest_pending = conn
        .query_row(
            "SELECT strftime('%s', 'now') - strftime('%s', min(created))
             FROM jobs WHERE status = 'pending'",
            [],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()?
        .flatten();
    // A count on the vec0 table is fast; a per-passage lookup is not, so the
    // difference stands in for "passages without a vector". A connector deletes
    // a passage's vector with the passage, so the two counts stay in step.
    status.vectors = conn.query_row("SELECT count(*) FROM passage_vec", [], |row| row.get(0))?;
    let passages: i64 = conn.query_row("SELECT count(*) FROM passages", [], |row| row.get(0))?;
    status.without_vectors = (passages - status.vectors).max(0);
    Ok(status)
}

/// Take back the jobs a dead worker left `running`. A job whose `updated` is
/// older than `stuck_after` seconds gains one attempt: below `MAX_ATTEMPTS` it
/// goes back to `pending`, and at the limit it ends as `failed` with the reason
/// recorded. A job that kills every worker therefore stops after the limit,
/// instead of being reclaimed for ever.
pub fn reclaim_stuck(conn: &Connection, stuck_after: i64) -> Result<usize> {
    let count = conn.execute(
        "UPDATE jobs SET attempts = attempts + 1, run_after = 0,
                         last_error = 'the worker stopped before it finished',
                         status = CASE WHEN attempts + 1 >= ?2 THEN 'failed'
                                       ELSE 'pending' END,
                         updated = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
         WHERE status = 'running'
           AND updated < strftime('%Y-%m-%dT%H:%M:%SZ', 'now', ?1)",
        params![format!("-{} seconds", stuck_after.max(0)), MAX_ATTEMPTS],
    )?;
    Ok(count)
}

/// Put the failed jobs back in the queue with a clean attempt count.
pub fn retry_failed(conn: &Connection) -> Result<usize> {
    let count = conn.execute(
        "UPDATE jobs SET status = 'pending', attempts = 0, last_error = NULL, run_after = 0,
                         updated = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
         WHERE status = 'failed'",
        [],
    )?;
    Ok(count)
}

fn age(seconds: i64) -> String {
    if seconds < 60 {
        format!("{seconds} s")
    } else if seconds < 3600 {
        format!("{} min", seconds / 60)
    } else if seconds < 86_400 {
        format!("{} h", seconds / 3600)
    } else {
        format!("{} d", seconds / 86_400)
    }
}

/// `gc jobs run`: work the queue until it is empty or the cap is reached.
pub fn run(
    db: &Path,
    base_url: &str,
    model: &str,
    max_jobs: Option<usize>,
    once: bool,
    stuck_after: i64,
) -> Result<()> {
    // `--once` is one job: a person who types it wants one job, not the queue.
    let cap = if once { Some(1) } else { max_jobs };
    run_with_config(db, base_url, model, cap, stuck_after, None)
}

/// Drain the queue: up to `cap` jobs, or all of it when `cap` is `None` or
/// `Some(0)`. The bot uses this after an upload so the files it just added are
/// embedded in the same request; a 69-file upload must not stop after one.
pub fn drain(
    db: &Path,
    base_url: &str,
    model: &str,
    cap: Option<usize>,
    stuck_after: i64,
) -> Result<()> {
    let cap = match cap {
        None | Some(0) => None,
        Some(cap) => Some(cap),
    };
    run_with_config(db, base_url, model, cap, stuck_after, None)
}

/// `gc jobs run`, with the config file a `fetch_page` job needs.
pub fn run_with_config(
    db: &Path,
    base_url: &str,
    model: &str,
    cap: Option<usize>,
    stuck_after: i64,
    config_path: Option<&Path>,
) -> Result<()> {
    let (mut conn, template) = open(db)?;
    // The embedding client is built when the first embed job arrives, so a
    // queue of page fetches works without an embedding server.
    let mut client: Option<Client> = None;
    let mut reader_config: Option<crate::config::Reader> = None;

    say!(info, "gc jobs run");
    say!(
        info,
        "database:  {} ({} template, {} dimensions)",
        db.display(),
        template.name(),
        template.dim()
    );
    say!(info, "embedding: {base_url} as `{model}`");
    say!(
        info,
        "cap:       {}",
        match cap {
            Some(cap) => format!("{cap} job(s)"),
            None => "no cap".to_string(),
        }
    );
    let reclaimed = reclaim_stuck(&conn, stuck_after)?;
    if reclaimed > 0 {
        say!(info, "reclaimed: {reclaimed} stuck job(s) back to pending");
    }
    say!(info,);

    let mut done = 0usize;
    let mut empty = 0usize;
    let mut failed = 0usize;
    let mut handled = 0usize;
    loop {
        if cap.is_some_and(|cap| handled >= cap) {
            break;
        }
        let Some(job) = claim(&mut conn)? else {
            break;
        };
        handled += 1;
        if job.kind == KIND_FETCH_PAGE {
            let cfg = match &reader_config {
                Some(cfg) => cfg.clone(),
                None => {
                    let path = match config_path {
                        Some(path) => path.to_path_buf(),
                        None => crate::config::default_path()?,
                    };
                    let cfg = crate::config::load_reader(&path)?;
                    reader_config = Some(cfg.clone());
                    cfg
                }
            };
            match crate::fetch::run_fetch_job(&mut conn, &job, &cfg, template, db) {
                Ok(line) => say!(info, "job {} {line}", job.id),
                Err(error) => {
                    failed += 1;
                    fail(&conn, &job, &format!("{error:#}"))?;
                    // The site, never the URL: a log line may say where, not
                    // which page. The URL stays in `fetch_state`.
                    let site = crate::fetch::site_key(&job.url());
                    let reason = crate::fetch::redact_url(&format!("{error:#}"), &job.url());
                    say!(error, "job {} {site}: failed: {reason}", job.id);
                }
            }
            continue;
        }
        let doc_key = job.doc_key();
        let client = match &client {
            Some(client) => client,
            None => {
                let built = Client::with_dim(base_url, model, template.dim())?;
                client = Some(built);
                client.as_ref().unwrap()
            }
        };
        match run_job(&mut conn, &job, client, template) {
            Ok(0) => {
                empty += 1;
                say!(warn, "job {} {doc_key}: no passages, marked done", job.id);
            }
            Ok(passages) => {
                done += 1;
                say!(
                    info,
                    "job {} {doc_key}: {passages} passages embedded",
                    job.id
                );
            }
            Err(error) => {
                failed += 1;
                let state = conn.query_row(
                    "SELECT status, attempts FROM jobs WHERE id = ?1",
                    params![job.id],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                )?;
                say!(
                    error,
                    "job {} {doc_key}: {} after {} attempt(s): {error:#}",
                    job.id,
                    if state.0 == "failed" {
                        "failed"
                    } else {
                        "will retry"
                    },
                    state.1
                );
            }
        }
    }

    let status = status_of(&conn)?;
    say!(info,);
    say!(
        info,
        "handled: {handled} of {} (done: {done}, empty: {empty}, errors: {failed})",
        match cap {
            Some(cap) => cap.to_string(),
            None => "no cap".to_string(),
        }
    );
    say!(
        info,
        "queue:   {} pending, {} running, {} done, {} failed",
        status.pending,
        status.running,
        status.done,
        status.failed
    );
    Ok(())
}

/// `gc jobs status`.
pub fn run_status(db: &Path) -> Result<()> {
    let (conn, _template) = open(db)?;
    let status = status_of(&conn)?;
    say!(info, "gc jobs status");
    say!(info, "database: {}", db.display());
    say!(info,);
    say!(info, "pending:  {}", status.pending);
    match status.oldest_pending {
        Some(seconds) => say!(info, "  oldest: {}", age(seconds)),
        None => say!(info, "  oldest: none"),
    }
    say!(info, "running:  {}", status.running);
    say!(info, "done:     {}", status.done);
    say!(info, "failed:   {}", status.failed);
    say!(info,);
    say!(
        info,
        "index:    {} vectors, {} passages without one",
        status.vectors,
        status.without_vectors
    );
    Ok(())
}

/// `gc jobs retry --failed` and `gc jobs retry --stuck`.
pub fn run_retry(db: &Path, failed: bool, stuck: bool, stuck_after: i64) -> Result<()> {
    if !failed && !stuck {
        bail!(
            "nothing to retry. Use `gc jobs retry --failed` for the failed jobs, \
             or `gc jobs retry --stuck` for the ones a dead worker left running."
        );
    }
    let (conn, _template) = open(db)?;
    say!(info, "gc jobs retry");
    say!(info, "database: {}", db.display());
    if failed {
        let count = retry_failed(&conn)?;
        say!(info, "requeued: {count} failed job(s)");
    }
    if stuck {
        let count = reclaim_stuck(&conn, stuck_after)?;
        say!(info, "reclaimed: {count} stuck job(s)");
    }
    Ok(())
}
