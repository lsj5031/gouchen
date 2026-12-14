//! Stage 3: reorder the fused candidates with a local cross-encoder.
//!
//! The server is the same `llama-server` binary the embeddings come from, in
//! rerank mode: `--reranking` plus a reranker GGUF. `POST /rerank` takes a query
//! and up to `POOL` texts and returns one score per text, so this adds no
//! dependency and no model download at query time.
//!
//! A query either uses the order this server gives or fails. It never answers
//! the fused order instead: two runs of one query must not differ, and a call
//! that timed out at 800 ms and a call that finished at 450 ms did exactly that
//! (two bills swapped places between runs). One generous budget, no retry: a
//! retry cost two calls of latency and bought nothing a bigger ceiling gives.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::sync::OnceLock;
use std::time::Duration;

/// The base URL of a local server in rerank mode. Port 8082, because 8080
/// serves the embedding model and one llama-server loads one model.
pub const DEFAULT_URL: &str = "http://127.0.0.1:8082";
/// How long one call may take. A warm call costs about 450 ms here; this is six
/// times that, so a busy machine still gets its order. Past it the query fails,
/// because a different list on some runs is worse than an error.
pub const DEFAULT_TIMEOUT_MS: u64 = 3_000;
/// Candidates the reranker sees. The server's cost is linear in the characters
/// it reads, and one candidate is a whole passage. Measured 2026-12-12 on this
/// machine, against the live server and both question sets: at 12, p50 492–641 ms
/// and p95 572–1,222 ms; at 6, p50 319–338 ms and p95 384–512 ms, with
/// `eval/questions.json` at hit@1 0.90 / hit@5 1.00 and `eval/zh-questions.json`
/// at 0.80 / 0.80 strict (1.00 at hit@5 with a copy counted) — the same numbers
/// at k=5 and k=50. Six is the choice. A candidate past the sixth keeps its fused
/// order, so one fused at 7–12 can no longer climb into the top five; none of the
/// twenty-five questions has one, at either depth. `GC_RERANK_POOL` changes the
/// number without a rebuild. See the benchmark notes.
pub const POOL: usize = 6;
/// Two scores within this many logits are a tie, and the tie-break decides.
pub const TIE: f64 = 0.1;

/// One score per document, in the order given.
#[derive(Deserialize)]
struct Response {
    results: Vec<Item>,
}

#[derive(Deserialize)]
struct Item {
    index: usize,
    relevance_score: f64,
}

pub struct Reranker {
    url: String,
    http: reqwest::blocking::Client,
    timeout_ms: u64,
}

impl Reranker {
    pub fn new(base_url: &str, timeout_ms: u64) -> Result<Self> {
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_millis(timeout_ms.max(1)))
            .build()
            .context("cannot build the rerank HTTP client")?;
        Ok(Self {
            url: format!("{}/rerank", base_url.trim_end_matches('/')),
            http,
            timeout_ms: timeout_ms.max(1),
        })
    }

    /// The server the environment names, or the default loopback one.
    pub fn from_env() -> Result<Self> {
        let url = std::env::var("GC_RERANK_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
        let timeout = std::env::var("GC_RERANK_TIMEOUT_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(DEFAULT_TIMEOUT_MS);
        Self::new(&url, timeout)
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// Score every document against the query. The server returns them sorted,
    /// so the answer is put back into input order here.
    pub fn score(&self, query: &str, documents: &[String]) -> Result<Vec<f64>> {
        if documents.is_empty() {
            return Ok(Vec::new());
        }
        let body = serde_json::json!({
            "query": query,
            "documents": documents,
            "top_n": documents.len(),
        });
        let response = self
            .http
            .post(&self.url)
            .timeout(Duration::from_millis(self.timeout_ms))
            .json(&body)
            .send()
            .with_context(|| format!("cannot call {}", self.url))?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().unwrap_or_default();
            bail!("{} returned {status}: {}", self.url, text.trim());
        }
        let parsed: Response = response.json().context("unexpected rerank JSON")?;
        let mut scores = vec![f64::NEG_INFINITY; documents.len()];
        let mut seen = 0;
        for item in parsed.results {
            if let Some(slot) = scores.get_mut(item.index) {
                *slot = item.relevance_score;
                seen += 1;
            }
        }
        if seen != documents.len() {
            bail!(
                "asked to rank {} documents, got {seen} scores",
                documents.len()
            );
        }
        Ok(scores)
    }
}

/// How many candidates the reranker sees. `GC_RERANK_POOL` changes it, which is
/// how the lengths below were compared on one build.
pub fn pool() -> usize {
    static READ: OnceLock<usize> = OnceLock::new();
    *READ.get_or_init(|| {
        std::env::var("GC_RERANK_POOL")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(POOL)
    })
}

/// The one reranker a process uses, built from the environment on first use.
pub fn shared() -> Result<&'static Reranker> {
    static SHARED: OnceLock<std::result::Result<Reranker, String>> = OnceLock::new();
    match SHARED.get_or_init(|| Reranker::from_env().map_err(|e| e.to_string())) {
        Ok(reranker) => Ok(reranker),
        Err(error) => bail!("{error}"),
    }
}

/// The new order of `ids` after scoring the first `pool` of them, best first.
///
/// A document climbs past another only when it wins by more than `TIE` logits,
/// so a pack of near-equal scores keeps the order the fusion gave it. A copy of
/// one file in another folder does not climb on its date alone: the two question
/// sets disagree about which copy is the one to show, so the score decides and
/// the fused order breaks a tie. The documents past `pool` keep their fused
/// order after them.
pub fn order(scores: &[f64], ids: &[i64]) -> Vec<i64> {
    let head_len = scores.len().min(ids.len());
    // Start from the fused order and climb by insertion: a comparator with a
    // tolerance is not transitive, and `sort_by` may reject one.
    let mut head: Vec<usize> = (0..head_len).collect();
    for index in 1..head.len() {
        let mut position = index;
        while position > 0 {
            let above = head[position - 1];
            let here = head[position];
            let margin = scores[here] - scores[above];
            let climbs = margin > TIE;
            if !climbs {
                break;
            }
            head.swap(position - 1, position);
            position -= 1;
        }
    }
    let mut out: Vec<i64> = head.into_iter().map(|index| ids[index]).collect();
    out.extend(ids.iter().skip(head_len).copied());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_better_score_moves_a_document_up() {
        let ids = [10, 20, 30];
        let scores = [-3.0, 8.5, 1.0];
        assert_eq!(order(&scores, &ids), vec![20, 30, 10]);
    }

    #[test]
    fn a_tie_keeps_the_fused_order() {
        let ids = [10, 20, 30];
        assert_eq!(order(&[1.0, 1.0, 1.0], &ids), vec![10, 20, 30]);
    }

    #[test]
    fn a_tie_does_not_move_a_different_document() {
        let ids = [10, 20];
        assert_eq!(order(&[4.02, 4.08], &ids), vec![10, 20]);
    }

    #[test]
    fn documents_past_the_pool_keep_their_place() {
        let ids = [1, 2, 3, 4];
        assert_eq!(order(&[0.0, 5.0], &ids), vec![2, 1, 3, 4]);
    }

    #[test]
    fn a_dead_server_is_an_error_the_caller_can_fall_back_from() {
        let reranker = Reranker::new("http://127.0.0.1:9", 200).unwrap();
        let error = reranker.score("q", &["a".to_string()]).unwrap_err();
        assert!(error.to_string().contains("cannot call"));
    }
}
