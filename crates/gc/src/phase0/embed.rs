//! Chunk documents into titled passages and store their vectors in a sqlite-vec
//! table next to the trigram FTS5 index. The width is the model's: 768 for
//! EmbeddingGemma 2, 1,024 for harrier, 2,048 for Nemotron.

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const DIM: usize = 768;
/// Chunk size and overlap, shared with a connector that indexes new text.
pub const TARGET_CHARS: usize = 800;
pub const OVERLAP_CHARS: usize = 140;

pub fn schema(dim: usize) -> String {
    format!(
        "
CREATE TABLE IF NOT EXISTS passages (
    id       INTEGER PRIMARY KEY,
    doc_key  TEXT NOT NULL,
    source   TEXT NOT NULL,
    title    TEXT NOT NULL,
    body     TEXT NOT NULL,
    ordinal  INTEGER NOT NULL
);
CREATE VIRTUAL TABLE IF NOT EXISTS passage_vec USING vec0(embedding float[{dim}]);
CREATE VIRTUAL TABLE IF NOT EXISTS passages_fts USING fts5(
    title,
    body,
    content='passages',
    content_rowid='rowid',
    tokenize='trigram'
);
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
-- A passage is looked up by its document on every query. Without this index
-- each lookup scans the whole table.
CREATE INDEX IF NOT EXISTS passages_doc_key ON passages (doc_key);
"
    )
}

/// Which model built an index, and the prompt conventions its card states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Template {
    Gemma,
    Harrier,
    Nemotron,
}

impl Template {
    pub fn parse(name: &str) -> Result<Self> {
        match name {
            "gemma" => Ok(Template::Gemma),
            "harrier" => Ok(Template::Harrier),
            "nemotron" => Ok(Template::Nemotron),
            other => bail!("unknown template `{other}`; use gemma, harrier or nemotron"),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Template::Gemma => "gemma",
            Template::Harrier => "harrier",
            Template::Nemotron => "nemotron",
        }
    }

    pub fn dim(self) -> usize {
        match self {
            Template::Gemma => DIM,
            Template::Harrier => 1024,
            Template::Nemotron => 2048,
        }
    }

    /// What the card says to put on the document side.
    pub fn document(self, title: &str, text: &str) -> String {
        let clean = title.trim().replace('|', " ");
        let clean = if clean.is_empty() {
            "none".to_string()
        } else {
            clean
        };
        match self {
            Template::Gemma => format!("title: {clean} | text: {}", text.trim()),
            // Harrier asks for no instruction on the document side.
            Template::Harrier => format!("{clean}\n\n{}", text.trim()),
            Template::Nemotron => format!("passage: {clean}\n\n{}", text.trim()),
        }
    }

    /// What the card says to put on the query side.
    pub fn query(self, query: &str) -> String {
        match self {
            Template::Gemma => format!("task: search result | query: {}", query.trim()),
            // The card's `web_search_query` prompt, verbatim.
            Template::Harrier => format!(
                "Instruct: Given a web search query, retrieve relevant passages that answer the query\nQuery: {}",
                query.trim()
            ),
            Template::Nemotron => format!("query: {}", query.trim()),
        }
    }
}

/// EmbeddingGemma 2 document prompt.
pub fn document_prompt(title: &str, text: &str) -> String {
    Template::Gemma.document(title, text)
}

/// EmbeddingGemma 2 query prompt (SearchQuery task).
pub fn query_prompt(query: &str) -> String {
    Template::Gemma.query(query)
}

#[derive(Deserialize)]
struct EmbeddingResponse {
    data: Vec<EmbeddingItem>,
    usage: Option<Usage>,
}

#[derive(Deserialize)]
struct EmbeddingItem {
    index: usize,
    embedding: Vec<f32>,
}

#[derive(Deserialize)]
struct Usage {
    prompt_tokens: Option<i64>,
}

pub struct Client {
    base_url: String,
    model: String,
    http: reqwest::blocking::Client,
    /// Checked only when the caller says which model built the index.
    dim: Option<usize>,
}

impl Client {
    pub fn new(base_url: &str, model: &str) -> Result<Self> {
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(300))
            .build()
            .context("cannot build the HTTP client")?;
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            model: model.to_string(),
            http,
            dim: None,
        })
    }

    pub fn with_dim(base_url: &str, model: &str, dim: usize) -> Result<Self> {
        let mut client = Self::new(base_url, model)?;
        client.dim = Some(dim);
        Ok(client)
    }

    /// Returns the vectors in input order and the prompt tokens the server counted.
    pub fn embed(&self, inputs: &[String]) -> Result<(Vec<Vec<f32>>, i64)> {
        let url = format!("{}/v1/embeddings", self.base_url);
        let body = serde_json::json!({
            "model": self.model,
            "encoding_format": "float",
            "input": inputs,
        });
        let response = self
            .http
            .post(&url)
            .json(&body)
            .send()
            .with_context(|| format!("cannot call {url}. Is llama-server running?"))?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().unwrap_or_default();
            bail!("{url} returned {status}: {}", text.trim());
        }
        let parsed: EmbeddingResponse = response.json().context("unexpected embedding JSON")?;
        let mut data = parsed.data;
        data.sort_by_key(|item| item.index);
        if data.len() != inputs.len() {
            bail!("asked for {} embeddings, got {}", inputs.len(), data.len());
        }
        if let Some(dim) = self.dim {
            for item in &data {
                if item.embedding.len() != dim {
                    bail!("expected {dim} dimensions, got {}", item.embedding.len());
                }
            }
        }
        let tokens = parsed.usage.and_then(|u| u.prompt_tokens).unwrap_or(0);
        Ok((
            data.into_iter().map(|item| item.embedding).collect(),
            tokens,
        ))
    }
}

fn is_break(c: char) -> bool {
    matches!(c, '\n' | '。' | '！' | '？' | '.' | '!' | '?' | '；' | ';')
}

/// Split text into windows of about `target` characters, cut at a sentence or
/// line break when one is near the end, with `overlap` characters carried over.
pub fn chunk(body: &str, target: usize, overlap: usize) -> Vec<String> {
    let chars: Vec<char> = body.chars().collect();
    if chars.is_empty() {
        return Vec::new();
    }
    let mut pieces = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        let mut end = (start + target).min(chars.len());
        if end < chars.len() {
            let floor = start + target / 2;
            if let Some(cut) = (floor..end).rev().find(|&i| is_break(chars[i])) {
                end = cut + 1;
            }
        }
        let piece: String = chars[start..end].iter().collect();
        let piece = piece.trim();
        if !piece.is_empty() {
            pieces.push(piece.to_string());
        }
        if end >= chars.len() {
            break;
        }
        start = end.saturating_sub(overlap).max(start + 1);
    }
    pieces
}

fn f32_blob(values: &[f32]) -> Vec<u8> {
    crate::vec::vector_blob(values)
}

fn llama_pid() -> Option<u32> {
    let out = std::process::Command::new("pgrep")
        .args(["-f", "llama-server"])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()?
        .trim()
        .parse()
        .ok()
}

fn rss_kb(pid: u32) -> u64 {
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output();
    match out {
        Ok(out) => String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .unwrap_or(0),
        Err(_) => 0,
    }
}

fn file_mb(path: &Path) -> f64 {
    std::fs::metadata(path)
        .map(|m| m.len() as f64 / (1024.0 * 1024.0))
        .unwrap_or(0.0)
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

pub struct Options {
    pub batch: usize,
    pub limit: Option<usize>,
    /// Model whose prompt conventions and dimension this index uses.
    pub template: Template,
    /// Database that holds the `documents` table. Defaults to `db` itself.
    pub from: Option<PathBuf>,
}

/// Copy `documents` from the baseline index so the new index stays self-contained.
fn copy_documents(conn: &Connection, from: &Path) -> Result<()> {
    conn.execute(
        "ATTACH DATABASE ?1 AS src",
        params![from.display().to_string()],
    )?;
    conn.execute_batch(
        "INSERT OR IGNORE INTO documents SELECT * FROM src.documents;
         DETACH DATABASE src;",
    )?;
    Ok(())
}

pub fn run(db: &Path, base_url: &str, model: &str, options: &Options) -> Result<()> {
    crate::vec::load();
    let size_before = file_mb(db);
    let started = Instant::now();
    let dim = options.template.dim();

    let mut conn = Connection::open(db).with_context(|| format!("cannot open {}", db.display()))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    // NORMAL: commits survive the process, and the file stays consistent on a
    // power loss; only the last commit may be lost, and a rebuild covers that.
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    if let Some(from) = &options.from {
        if from != db {
            conn.execute_batch(super::DOCUMENTS_SCHEMA)?;
            copy_documents(&conn, from)?;
        }
    }
    conn.execute_batch(&schema(dim))?;
    conn.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES ('template', ?1)",
        params![options.template.name()],
    )?;
    conn.execute_batch(
        "INSERT INTO passages_fts(passages_fts) VALUES('delete-all');
         DELETE FROM passages;
         DELETE FROM passage_vec;",
    )?;

    let mut passages = 0usize;
    {
        let tx = conn.transaction()?;
        {
            let mut insert = tx.prepare(
                "INSERT INTO passages (doc_key, source, title, body, ordinal)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            let mut docs =
                tx.prepare("SELECT doc_key, source, title, body FROM documents ORDER BY rowid")?;
            let mut rows = docs.query([])?;
            let mut seen = 0usize;
            while let Some(row) = rows.next()? {
                if let Some(limit) = options.limit {
                    if seen >= limit {
                        break;
                    }
                }
                seen += 1;
                let doc_key: String = row.get(0)?;
                let source: String = row.get(1)?;
                let title: String = row.get(2)?;
                let body: String = row.get(3)?;
                for (ordinal, piece) in chunk(&body, TARGET_CHARS, OVERLAP_CHARS).iter().enumerate()
                {
                    insert.execute(params![doc_key, source, title, piece, ordinal as i64])?;
                    passages += 1;
                }
            }
        }
        tx.commit()?;
    }

    let client = Client::with_dim(base_url, model, dim)?;
    let pid = llama_pid();
    let mut peak_rss_kb = 0u64;
    let mut latencies: Vec<f64> = Vec::new();
    let mut tokens_total: i64 = 0;
    let mut embedded = 0usize;
    let mut last_id: i64 = 0;

    loop {
        let batch_rows: Vec<(i64, String, String, String)> = {
            let mut stmt = conn.prepare(
                "SELECT id, doc_key, title, body FROM passages WHERE id > ?1 ORDER BY id LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![last_id, options.batch as i64], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        if batch_rows.is_empty() {
            break;
        }

        let inputs: Vec<String> = batch_rows
            .iter()
            .map(|(_, _, title, body)| options.template.document(title, body))
            .collect();

        let request_start = Instant::now();
        let (vectors, tokens) = client.embed(&inputs)?;
        latencies.push(request_start.elapsed().as_secs_f64());
        tokens_total += tokens;

        {
            let tx = conn.transaction()?;
            {
                let mut insert =
                    tx.prepare("INSERT INTO passage_vec (rowid, embedding) VALUES (?1, ?2)")?;
                for ((id, _, _, _), vector) in batch_rows.iter().zip(vectors.iter()) {
                    insert.execute(params![id, f32_blob(vector)])?;
                }
            }
            tx.commit()?;
        }

        embedded += batch_rows.len();
        last_id = batch_rows.last().map(|row| row.0).unwrap_or(last_id);
        if let Some(pid) = pid {
            peak_rss_kb = peak_rss_kb.max(rss_kb(pid));
        }
        if latencies.len().is_multiple_of(20) {
            let elapsed = started.elapsed().as_secs_f64();
            say!(
                info,
                "  {embedded}/{passages} passages, {:.1}/s, {:.0}s elapsed",
                embedded as f64 / elapsed,
                elapsed
            );
        }
    }

    conn.execute_batch("INSERT INTO passages_fts(passages_fts) VALUES('rebuild');")?;
    conn.pragma_update(None, "wal_checkpoint", "TRUNCATE")?;
    drop(conn);

    let wall = started.elapsed().as_secs_f64();
    let mut sorted = latencies.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let size_after = file_mb(db);
    let per_second = if wall > 0.0 {
        embedded as f64 / wall
    } else {
        0.0
    };
    let mean_tokens = if embedded > 0 {
        tokens_total as f64 / embedded as f64
    } else {
        0.0
    };

    say!(info, "passages: {passages}");
    say!(info, "passages embedded: {embedded}");
    say!(
        info,
        "mean tokens per passage: {mean_tokens:.1} (server usage, includes the prompt prefix)"
    );
    say!(
        info,
        "embeddings per second (end to end, HTTP included): {per_second:.1}"
    );
    say!(
        info,
        "batched request latency: p50 {:.0} ms, p95 {:.0} ms ({} requests, batch {})",
        percentile(&sorted, 0.50) * 1000.0,
        percentile(&sorted, 0.95) * 1000.0,
        latencies.len(),
        options.batch
    );
    say!(
        info,
        "peak llama-server RSS: {:.0} MB",
        peak_rss_kb as f64 / 1024.0
    );
    say!(
        info,
        "phase0.db before: {size_before:.0} MB, after: {size_after:.0} MB"
    );
    say!(info, "wall clock: {wall:.1} s ({:.1} min)", wall / 60.0);
    say!(
        info,
        "metrics: {}",
        serde_json::json!({
            "passages": passages,
            "embedded": embedded,
            "tokens_total": tokens_total,
            "mean_tokens_per_passage": mean_tokens,
            "requests": latencies.len(),
            "batch": options.batch,
            "p50_ms": percentile(&sorted, 0.50) * 1000.0,
            "p95_ms": percentile(&sorted, 0.95) * 1000.0,
            "peak_rss_mb": peak_rss_kb as f64 / 1024.0,
            "db_before_mb": size_before,
            "db_after_mb": size_after,
            "wall_s": wall,
            "per_second": per_second,
            "target_chars": TARGET_CHARS,
            "overlap_chars": OVERLAP_CHARS,
            "dimensions": dim,
            "template": options.template.name()
        })
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_keeps_short_text_whole() {
        assert_eq!(chunk("短文本。", 800, 140), vec!["短文本。"]);
        assert!(chunk("", 800, 140).is_empty());
    }

    #[test]
    fn chunk_overlaps_by_the_configured_amount() {
        let text: String = "0123456789".repeat(20); // 200 chars
        let pieces = chunk(&text, 60, 10);
        assert!(pieces.len() > 1, "expected several pieces");
        for pair in pieces.windows(2) {
            let tail: String = pair[0]
                .chars()
                .rev()
                .take(10)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            assert!(
                pair[1].starts_with(&tail),
                "second piece should repeat the overlap"
            );
        }
    }

    #[test]
    fn prompts_match_the_model_card() {
        assert_eq!(document_prompt("", " body "), "title: none | text: body");
        assert_eq!(
            document_prompt("a|b", "x"),
            "title: a b | text: x",
            "a pipe in the title must not break the format"
        );
        assert_eq!(query_prompt("极光"), "task: search result | query: 极光");
    }
}
