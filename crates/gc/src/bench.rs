//! `gc bench`: measure the query path on a frozen question set.
//!
//! It calls `search::search_with_options`, the same function `gc query` and
//! `gc bot` call, so the numbers describe the real path and not a copy of it.
//! The question file is the ground truth: one expected document per question,
//! and nothing in this module changes the ranking.

use anyhow::{bail, Context, Result};
use rusqlite::Connection;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;

use crate::phase0::embed::Client;
use crate::phase0::search::{self, Options as SearchOptions, Passage};

/// Candidates each arm returns before fusion, unless `--pool` says otherwise.
pub const DEFAULT_POOL: usize = 100;

/// One question, as the file holds it. Exactly one expectation is set.
#[derive(Debug, Clone, Deserialize)]
pub struct Question {
    pub id: String,
    pub question: String,
    #[serde(default)]
    pub expect_doc_key: Option<String>,
    #[serde(default)]
    pub expect_source_url: Option<String>,
    /// Why this question is in the set.
    #[serde(default)]
    pub note: String,
    /// `false` when an earlier run saw the document change rank.
    #[serde(default)]
    pub stable: Option<bool>,
}

impl Question {
    /// The document this question expects, for a report line.
    fn expected(&self) -> &str {
        self.expect_doc_key
            .as_deref()
            .or(self.expect_source_url.as_deref())
            .unwrap_or("nothing")
    }
}

/// Read and check the question file.
pub fn load(path: &Path) -> Result<Vec<Question>> {
    let text = std::fs::read_to_string(path).with_context(|| {
        format!(
            "cannot read the question file {}\nExpected a JSON array of questions.",
            path.display()
        )
    })?;
    let questions: Vec<Question> = serde_json::from_str(&text).with_context(|| {
        format!(
            "cannot parse {} as a JSON array of questions",
            path.display()
        )
    })?;
    if questions.is_empty() {
        bail!("{} holds no questions", path.display());
    }
    let mut ids: Vec<&str> = Vec::new();
    for question in &questions {
        if question.id.trim().is_empty() {
            bail!("a question in {} has an empty `id`", path.display());
        }
        if ids.contains(&question.id.as_str()) {
            bail!(
                "{} names the question `{}` twice",
                path.display(),
                question.id
            );
        }
        ids.push(&question.id);
        if question.question.trim().is_empty() {
            bail!("question `{}` has empty text", question.id);
        }
        if question.expect_doc_key.is_some() == question.expect_source_url.is_some() {
            bail!(
                "question `{}` must have exactly one of `expect_doc_key` and `expect_source_url`",
                question.id
            );
        }
    }
    Ok(questions)
}

/// 1-based rank of the expected document, or `None` when it is not in the list.
pub fn rank_of(hits: &[Passage], question: &Question) -> Option<usize> {
    hits.iter()
        .position(|hit| {
            if let Some(key) = &question.expect_doc_key {
                return hit.doc_key == *key;
            }
            match (&question.expect_source_url, hit.url.as_deref()) {
                (Some(want), Some(url)) => want.trim_end_matches('/') == url.trim_end_matches('/'),
                _ => false,
            }
        })
        .map(|position| position + 1)
}

/// The body key of a document: two files with the same key are one document,
/// and either path is an answer.
fn content_key_of(conn: &Connection, key: &str) -> Option<String> {
    let content: Option<String> = conn
        .query_row(
            "SELECT content_key FROM documents WHERE doc_key = ?1",
            rusqlite::params![key],
            |row| row.get(0),
        )
        .ok()
        .flatten();
    content.filter(|key| key.starts_with(crate::dedupe::PREFIX))
}

/// 1-based rank of the expected document, counting a copy of it: the same body
/// in another place is the same document, and that is what a list now shows.
pub fn rank_of_any_copy(
    conn: &Connection,
    hits: &[Passage],
    question: &Question,
) -> Result<Option<usize>> {
    let want_content = question
        .expect_doc_key
        .as_deref()
        .and_then(|key| content_key_of(conn, key));
    for (position, hit) in hits.iter().enumerate() {
        if let Some(key) = &question.expect_doc_key {
            if hit.doc_key == *key {
                return Ok(Some(position + 1));
            }
            if let Some(want) = &want_content {
                if content_key_of(conn, &hit.doc_key).as_ref() == Some(want) {
                    return Ok(Some(position + 1));
                }
            }
            continue;
        }
        if let (Some(want), Some(url)) = (&question.expect_source_url, hit.url.as_deref()) {
            if want.trim_end_matches('/') == url.trim_end_matches('/') {
                return Ok(Some(position + 1));
            }
        }
    }
    Ok(None)
}

/// The nearest-rank percentile of a sorted list, the rule `phase0/embed.rs` uses.
fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let index = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[index.min(sorted.len() - 1)]
}

fn ms(seconds: f64) -> f64 {
    seconds * 1000.0
}

/// What one question did at one k, over every repeat.
struct Tally {
    /// The strict rank: the expected document itself, not a copy of it.
    ranks: Vec<Option<usize>>,
    /// The same with a copy of the expected document counted. A different
    /// measure, printed beside the strict one, never in its place.
    copy_ranks: Vec<Option<usize>>,
    latencies: Vec<f64>,
    /// The fused order of the first repeat, cut to five.
    order: Vec<String>,
}

/// What one benchmark run needs. Flat fields keep the caller readable.
pub struct Options<'a> {
    pub db: &'a Path,
    pub base_url: &'a str,
    pub model: &'a str,
    pub questions: &'a Path,
    pub ks: &'a [usize],
    /// Candidates each arm returns before fusion. `None` uses 100, which is
    /// what `gc query` asks for by default.
    pub pool: Option<usize>,
    pub vector_weight: f64,
    pub no_url_weight: f64,
    pub repeat: usize,
    /// Reorder each candidate list with the local cross-encoder.
    pub rerank: bool,
    pub warm: bool,
    pub out: Option<&'a Path>,
}

/// `gc bench`: every question, every k, every repeat.
pub fn run(options: &Options) -> Result<()> {
    let Options {
        db,
        base_url,
        model,
        questions: questions_path,
        ks,
        pool,
        vector_weight,
        no_url_weight,
        repeat,
        rerank,
        warm,
        out,
    } = *options;
    if ks.is_empty() {
        bail!("give at least one `--k`");
    }
    if repeat == 0 {
        bail!("`--repeat` must be at least 1");
    }
    let questions = load(questions_path)?;

    crate::vec::load();
    let conn = Connection::open(db).with_context(|| format!("cannot open {}", db.display()))?;
    let _ = conn.pragma_update(None, "mmap_size", 3_000_000_000_i64);
    search::ensure_indexes(&conn)?;
    let client = Client::new(base_url, model)?;
    let search_options = SearchOptions {
        vector_weight,
        no_url_weight,
        rerank,
        ..SearchOptions::default()
    };

    say!(info, "gc bench");
    say!(info, "database:  {}", db.display());
    say!(
        info,
        "questions: {} ({})",
        questions.len(),
        questions_path.display()
    );
    say!(info, "embedding: {base_url} as `{model}`");
    say!(info,        "k: {ks:?}, pool: {}, repeat: {repeat}, vector weight {vector_weight}, no-URL weight {no_url_weight}",
        pool.map_or(DEFAULT_POOL.to_string(), |pool| pool.to_string())
    );
    say!(info,);

    if warm {
        // The first call carries the model load and the page cache miss. It is
        // run and thrown away so the numbers describe a warm server.
        let started = Instant::now();
        let warm_query = &questions[0].question;
        let result =
            search::search_with_options(&conn, &client, warm_query, ks[0], ks[0], search_options)?;
        say!(
            info,
            "warm: 1 query, {} hits, {:.0} ms (not measured)",
            result.fused.len(),
            ms(started.elapsed().as_secs_f64())
        );
        say!(info,);
    }

    let mut tallies: BTreeMap<(usize, String), Tally> = BTreeMap::new();
    for (number, question) in questions.iter().enumerate() {
        for _round in 0..repeat {
            for k in ks {
                let started = Instant::now();
                let result = search::search_with_options(
                    &conn,
                    &client,
                    &question.question,
                    pool.unwrap_or(DEFAULT_POOL),
                    *k,
                    search_options,
                )?;
                let elapsed = started.elapsed().as_secs_f64();
                let rank = rank_of(&result.fused, question);
                let copy_rank = rank_of_any_copy(&conn, &result.fused, question)?;
                let order: Vec<String> = result
                    .fused
                    .iter()
                    .take(5)
                    .map(|passage| short_key(&passage.doc_key))
                    .collect();
                let tally = tallies
                    .entry((*k, question.id.clone()))
                    .or_insert_with(|| Tally {
                        ranks: Vec::new(),
                        copy_ranks: Vec::new(),
                        latencies: Vec::new(),
                        order: order.clone(),
                    });
                tally.ranks.push(rank);
                tally.copy_ranks.push(copy_rank);
                tally.latencies.push(elapsed);
            }
        }
        let stable = if question.stable == Some(false) {
            "  (marked unstable)"
        } else {
            ""
        };
        say!(info, "{:>2}. {}{stable}", number + 1, question.question);
        say!(info, "    expect: {}", quick(question.expected()));
        for k in ks {
            let tally = &tallies[&(*k, question.id.clone())];
            let hit1 = tally.ranks.iter().filter(|rank| **rank == Some(1)).count();
            let hit5 = tally
                .ranks
                .iter()
                .filter(|rank| rank.is_some_and(|rank| rank <= 5))
                .count();
            let ranks: Vec<String> = tally
                .ranks
                .iter()
                .map(|rank| match rank {
                    Some(rank) => rank.to_string(),
                    None => "-".to_string(),
                })
                .collect();
            let mut sorted = tally.latencies.clone();
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            say!(
                info,
                "    k={k:<3} hit@1 {hit1}/{} hit@5 {hit5}/{}  ranks {}  p50 {:.0} ms",
                tally.ranks.len(),
                tally.ranks.len(),
                ranks.join(","),
                ms(percentile(&sorted, 0.50))
            );
            let copies1 = tally
                .copy_ranks
                .iter()
                .filter(|rank| **rank == Some(1))
                .count();
            let copies5 = tally
                .copy_ranks
                .iter()
                .filter(|rank| rank.is_some_and(|rank| rank <= 5))
                .count();
            say!(info,                "    copies hit@1 {copies1}/{} hit@5 {copies5}/{}  (a copy of the expected document counts)",
                tally.copy_ranks.len(),
                tally.copy_ranks.len()
            );
            if *k == ks[0] {
                say!(info, "    order: {}", tally.order.join(" · "));
            }
        }
        say!(info,);
    }

    // The summary: hit rates over every question, latency over every run.
    let mut summary: Vec<serde_json::Value> = Vec::new();
    for k in ks {
        let mut hits1 = 0usize;
        let mut hits5 = 0usize;
        let mut copy_hits1 = 0usize;
        let mut copy_hits5 = 0usize;
        let mut latencies: Vec<f64> = Vec::new();
        let mut misses: Vec<&str> = Vec::new();
        let mut flaky: Vec<&str> = Vec::new();
        for question in &questions {
            let tally = &tallies[&(*k, question.id.clone())];
            if tally.latencies.is_empty() {
                continue;
            }
            if tally.ranks.first() == Some(&Some(1)) {
                hits1 += 1;
            }
            if tally
                .ranks
                .first()
                .is_some_and(|r| r.is_some_and(|r| r <= 5))
            {
                hits5 += 1;
            } else {
                misses.push(&question.id);
            }
            if tally.copy_ranks.first() == Some(&Some(1)) {
                copy_hits1 += 1;
            }
            if tally
                .copy_ranks
                .first()
                .is_some_and(|r| r.is_some_and(|r| r <= 5))
            {
                copy_hits5 += 1;
            }
            if tally.ranks.windows(2).any(|pair| pair[0] != pair[1]) {
                flaky.push(&question.id);
            }
            latencies.extend(tally.latencies.iter().copied());
        }
        latencies.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let total = questions.len();
        say!(
            info,
            "k={k:<3} hit@1 {:.2}  hit@5 {:.2}  latency p50 {:.1} ms  p95 {:.1} ms  ({} queries)",
            hits1 as f64 / total as f64,
            hits5 as f64 / total as f64,
            ms(percentile(&latencies, 0.50)),
            ms(percentile(&latencies, 0.95)),
            latencies.len()
        );
        // Beside the strict number, never instead of it: a different measure.
        say!(info,            "k={k:<3} copies counted: hit@1 {:.2}  hit@5 {:.2}  (a copy of the expected document counts; not the number above)",
            copy_hits1 as f64 / total as f64,
            copy_hits5 as f64 / total as f64
        );
        if !misses.is_empty() {
            say!(info, "      missed at hit@5: {}", misses.join(", "));
        }
        if !flaky.is_empty() {
            say!(
                info,
                "      rank changed between runs: {}",
                flaky.join(", ")
            );
        }
        summary.push(serde_json::json!({
            "k": k,
            "hit_at_1": hits1 as f64 / total as f64,
            "hit_at_5": hits5 as f64 / total as f64,
            "p50_ms": ms(percentile(&latencies, 0.50)),
            "p95_ms": ms(percentile(&latencies, 0.95)),
            "queries": latencies.len(),
            "missed": misses,
            "flaky": flaky,
        }));
    }

    let last = summary.last().cloned().unwrap_or_default();
    say!(info,);
    say!(
        info,
        "summary: {} questions x {repeat} runs, k={}; hit@1 {:.2}, hit@5 {:.2}, p95 {:.1} ms",
        questions.len(),
        ks.last().copied().unwrap_or(0),
        last["hit_at_1"].as_f64().unwrap_or(0.0),
        last["hit_at_5"].as_f64().unwrap_or(0.0),
        last["p95_ms"].as_f64().unwrap_or(0.0)
    );

    if let Some(path) = out {
        let body = serde_json::json!({
            "database": db.display().to_string(),
            "model": model,
            "questions": questions.len(),
            "repeat": repeat,
            "results": summary,
        });
        std::fs::write(path, serde_json::to_string_pretty(&body)?)
            .with_context(|| format!("cannot write {}", path.display()))?;
        say!(info, "written: {}", path.display());
    }
    Ok(())
}

/// A key that fits on a report line.
fn short_key(doc_key: &str) -> String {
    let chars: Vec<char> = doc_key.chars().collect();
    if chars.len() <= 42 {
        return doc_key.to_string();
    }
    let tail: String = chars[chars.len() - 8..].iter().collect();
    format!("…{tail}")
}

fn quick(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= 60 {
        return text.to_string();
    }
    format!("{}…", chars[..59].iter().collect::<String>())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::phase0::search::Passage;

    fn passage(doc_key: &str, url: Option<&str>) -> Passage {
        Passage {
            id: 1,
            doc_key: doc_key.to_string(),
            title: String::new(),
            source: String::new(),
            url: url.map(str::to_string),
            date: None,
            ordinal: 0,
            total: 1,
            body: String::new(),
            parent: None,
            note: None,
        }
    }

    fn question(key: Option<&str>, url: Option<&str>) -> Question {
        Question {
            id: "q".into(),
            question: "x".into(),
            expect_doc_key: key.map(str::to_string),
            expect_source_url: url.map(str::to_string),
            note: String::new(),
            stable: None,
        }
    }

    #[test]
    fn a_document_is_found_by_its_key() {
        let hits = [passage("a", None), passage("b", None)];
        assert_eq!(rank_of(&hits, &question(Some("b"), None)), Some(2));
        // A copy of the expected document counts: one body, one document.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE documents (doc_key TEXT PRIMARY KEY, content_key TEXT);
             INSERT INTO documents VALUES ('a', ''), ('b', 'content:ab'), ('tw', 'content:ab');",
        )
        .unwrap();
        assert_eq!(
            rank_of_any_copy(&conn, &hits, &question(Some("tw"), None)).unwrap(),
            Some(2),
            "the copy of hit b is the document of b"
        );
        assert_eq!(
            rank_of_any_copy(&conn, &hits, &question(Some("zz"), None)).unwrap(),
            None
        );
        assert_eq!(rank_of(&hits, &question(Some("c"), None)), None);
    }

    #[test]
    fn a_document_is_found_by_its_url_with_a_trailing_slash_ignored() {
        let hits = [passage("a", Some("https://example.com/x"))];
        assert_eq!(
            rank_of(&hits, &question(None, Some("https://example.com/x/"))),
            Some(1)
        );
        assert_eq!(
            rank_of(&hits, &question(None, Some("https://example.com/y"))),
            None
        );
    }

    #[test]
    fn a_question_needs_exactly_one_expectation() {
        let dir = std::env::temp_dir().join(format!("gc-bench-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("questions.json");
        std::fs::write(
            &path,
            r#"[{"id":"a","question":"x","expect_doc_key":"k","expect_source_url":"u","note":""}]"#,
        )
        .unwrap();
        let error = load(&path).expect_err("two expectations must not load");
        assert!(error.to_string().contains("exactly one"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_duplicate_id_is_refused() {
        let dir = std::env::temp_dir().join(format!("gc-bench-dup-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("questions.json");
        std::fs::write(
            &path,
            r#"[{"id":"a","question":"x","expect_doc_key":"k"},
                {"id":"a","question":"y","expect_doc_key":"k"}]"#,
        )
        .unwrap();
        let error = load(&path).expect_err("a duplicate id must not load");
        assert!(error.to_string().contains("twice"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
