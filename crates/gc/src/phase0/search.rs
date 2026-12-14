//! Hybrid passage search for the throwaway index: nearest passages from
//! sqlite-vec, BM25 from the trigram index, fused by reciprocal rank fusion.
//!
//! Before the top N, each list keeps only its best-ranked passage per document,
//! so overlapping chunks of one document cannot take two slots.
//!
//! The fused list then keeps one result per cluster, where a cluster is the
//! document's `source_url`, and shows the newest version in that slot. The
//! `--history` and `--recent` options change those two rules; see
//! the version notes.

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use super::embed::{Client, Template};
use crate::retrieval::parse::{self, Filter, FilterKind};

const RRF_K: f64 = 60.0;

/// How a query treats the versions of one thing.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// Show the older versions of a cluster too, marked as superseded.
    pub history: bool,
    /// Mild age decay on the fused score.
    pub recent: bool,
    /// Print how long each part of the query took.
    pub timings: bool,
    /// Weight of the vector arm in the fusion. 1.0 is even with BM25. 0.8 is
    /// the value `gc bench` chose: it takes hit@1 from 0.80 to 0.90 on
    /// `eval/questions.json` and keeps hit@5 at 1.00.
    pub vector_weight: f64,
    /// What a document with no `source_url` keeps of its fused score. 1.0 is
    /// no penalty.
    pub no_url_weight: f64,
    /// Passages to show on each side of a hit. 0 is the hit alone; the bot asks
    /// for 2.
    pub context: usize,
    /// Reorder the fused candidates with the local cross-encoder. When this is
    /// set the rerank decides the order, and a failed rerank fails the query:
    /// it never falls back to a different list on some runs.
    pub rerank: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            history: false,
            recent: false,
            timings: false,
            vector_weight: 0.8,
            no_url_weight: 1.0,
            context: 0,
            rerank: false,
        }
    }
}

/// Milliseconds per part of one query.
#[derive(Debug, Default, Clone, Copy)]
pub struct Timings {
    pub embed_ms: f64,
    pub vector_ms: f64,
    pub bm25_ms: f64,
    pub versions_ms: f64,
    pub fuse_ms: f64,
    /// The filter scan: the passages that hold every filter term.
    pub filter_ms: f64,
    /// The neighbour reads: one query per hit.
    pub context_ms: f64,
    /// The cross-encoder call, including the neighbour reads it needs.
    pub rerank_ms: f64,
    pub fetch_ms: f64,
}

impl Timings {
    pub fn total_ms(&self) -> f64 {
        self.embed_ms
            + self.vector_ms
            + self.bm25_ms
            + self.versions_ms
            + self.fuse_ms
            + self.filter_ms
            + self.context_ms
            + self.rerank_ms
            + self.fetch_ms
    }
}

/// Age at which the `--recent` multiplier is one half.
const HALF_LIFE_YEARS: f64 = 8.0;
const SECONDS_PER_DAY: f64 = 86_400.0;

/// The model that built this index. Older indexes have no meta row, and those
/// are the EmbeddingGemma 2 ones.
fn template_of(conn: &Connection) -> Template {
    conn.query_row("SELECT value FROM meta WHERE key = 'template'", [], |row| {
        row.get::<_, String>(0)
    })
    .ok()
    .and_then(|value| Template::parse(&value).ok())
    .unwrap_or(Template::Gemma)
}

/// The query prompt of the model that built this index.
fn prompt_for(conn: &Connection, query: &str) -> String {
    template_of(conn).query(query)
}

/// The two indexes a query needs: passages by document, and documents by
/// cluster URL. `CREATE INDEX IF NOT EXISTS` is a no-op once they are there, so
/// a read command can call this on an index built before they existed.
pub fn ensure_indexes(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS passages_doc_key ON passages (doc_key);
         CREATE INDEX IF NOT EXISTS documents_cluster
             ON documents (rtrim(trim(source_url), '/'));",
    )?;
    crate::retrieval::parents::ensure_column(conn)?;
    // A copy of a file is found by its body, so every query path needs the
    // column before `versions` reads it.
    crate::dedupe::ensure_column(conn)?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct Passage {
    pub id: i64,
    pub doc_key: String,
    pub title: String,
    pub source: String,
    pub url: Option<String>,
    pub date: Option<String>,
    pub ordinal: i64,
    pub total: i64,
    pub body: String,
    /// The section this passage belongs to. `None` means the whole document is
    /// its parent.
    pub parent: Option<String>,
    /// A version remark, set only by a query that knows the cluster.
    pub note: Option<String>,
}

/// One document's place among the versions of the same thing.
#[derive(Debug, Clone)]
pub struct Version {
    pub cluster: String,
    pub date: Option<String>,
    pub newest_key: String,
    pub newest_date: Option<String>,
    pub versions: usize,
}

/// What makes two documents one thing: the same URL, or the same body text.
/// A file has no URL, so its copies share a `content:` key and show once; a
/// document with neither a URL nor enough text is a cluster of its own.
pub fn cluster_of(url: Option<&str>, content: Option<&str>, doc_key: &str) -> String {
    let url = url.unwrap_or("").trim().trim_end_matches('/');
    if !url.is_empty() {
        return url.to_string();
    }
    match content.map(str::trim) {
        Some(content) if content.starts_with(crate::dedupe::PREFIX) => content.to_string(),
        _ => format!("doc:{doc_key}"),
    }
}

/// The cluster facts for the documents a query touched, with one lookup per
/// cluster instead of a scan of every document. Same rules as `versions`.
fn versions_for(conn: &Connection, keys: &[String]) -> Result<HashMap<String, Version>> {
    let mut out: HashMap<String, Version> = HashMap::new();
    crate::dedupe::ensure_column(conn)?;
    let mut doc = conn.prepare(
        "SELECT source_url, COALESCE(updated, created), content_key FROM documents
         WHERE doc_key = ?1",
    )?;
    let mut newest = conn.prepare(
        "SELECT doc_key, COALESCE(updated, created) FROM documents
         WHERE rtrim(trim(source_url), '/') = ?1
         ORDER BY (COALESCE(updated, created) IS NULL),
                  COALESCE(updated, created) DESC, rowid DESC
         LIMIT 1",
    )?;
    let mut count =
        conn.prepare("SELECT count(*) FROM documents WHERE rtrim(trim(source_url), '/') = ?1")?;
    let mut newest_body = conn.prepare(
        "SELECT doc_key, COALESCE(updated, created) FROM documents
         WHERE content_key = ?1
         ORDER BY (COALESCE(updated, created) IS NULL),
                  COALESCE(updated, created) DESC, rowid DESC
         LIMIT 1",
    )?;
    let mut count_body = conn.prepare("SELECT count(*) FROM documents WHERE content_key = ?1")?;
    for key in keys {
        if out.contains_key(key) {
            continue;
        }
        let row: Option<(Option<String>, Option<String>, Option<String>)> = doc
            .query_row(params![key], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .optional()?;
        let Some((url, date, content)) = row else {
            continue;
        };
        let cluster = cluster_of(url.as_deref(), content.as_deref(), key);
        let has_url = !url
            .as_deref()
            .map(|url| url.trim().trim_end_matches('/'))
            .unwrap_or("")
            .is_empty();
        let by_body = cluster.starts_with(crate::dedupe::PREFIX);
        let (newest_key, newest_date, versions) = if has_url || by_body {
            let found: Option<(String, Option<String>)> = if by_body {
                newest_body
                    .query_row(params![cluster], |row| Ok((row.get(0)?, row.get(1)?)))
                    .optional()?
            } else {
                newest
                    .query_row(params![cluster], |row| Ok((row.get(0)?, row.get(1)?)))
                    .optional()?
            };
            let count: i64 = if by_body {
                count_body.query_row(params![cluster], |row| row.get(0))?
            } else {
                count.query_row(params![cluster], |row| row.get(0))?
            };
            match found {
                Some((newest_key, newest_date)) => (newest_key, newest_date, count as usize),
                None => (key.clone(), date.clone(), 1),
            }
        } else {
            (key.clone(), date.clone(), 1)
        };
        out.insert(
            key.clone(),
            Version {
                cluster,
                date,
                newest_key,
                newest_date,
                versions,
            },
        );
    }
    Ok(out)
}

/// Every document's cluster, date and newest sibling, in one pass over
/// `documents`. The newest is the largest `COALESCE(updated, created)`, and on
/// equal dates the later row, because a re-fetch keeps the article's own date.
pub fn versions(conn: &Connection) -> Result<HashMap<String, Version>> {
    crate::dedupe::ensure_column(conn)?;
    let mut stmt = conn.prepare(
        "SELECT doc_key, source_url, COALESCE(updated, created), rowid, content_key
         FROM documents",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, Option<String>>(4)?,
        ))
    })?;
    let mut grouped: HashMap<String, Vec<(String, Option<String>, i64)>> = HashMap::new();
    for row in rows {
        let (key, url, date, rowid, content) = row?;
        grouped
            .entry(cluster_of(url.as_deref(), content.as_deref(), &key))
            .or_default()
            .push((key, date, rowid));
    }
    let mut out = HashMap::new();
    for (cluster, mut items) in grouped {
        items.sort_by(|a, b| {
            b.1.is_some()
                .cmp(&a.1.is_some())
                .then(b.1.cmp(&a.1))
                .then(b.2.cmp(&a.2))
        });
        let newest_key = items[0].0.clone();
        let newest_date = items[0].1.clone();
        for (key, date, _) in &items {
            out.insert(
                key.clone(),
                Version {
                    cluster: cluster.clone(),
                    date: date.clone(),
                    newest_key: newest_key.clone(),
                    newest_date: newest_date.clone(),
                    versions: items.len(),
                },
            );
        }
    }
    Ok(out)
}

fn day(date: Option<&str>) -> String {
    match date {
        Some(text) => text.get(..10).unwrap_or(text).to_string(),
        None => "no date".to_string(),
    }
}

/// The remark a reader needs to see that a passage is historical, or that a
/// cluster has more than one version.
fn note_for(key: &str, version: &Version, promoted: bool) -> Option<String> {
    if version.versions < 2 {
        return None;
    }
    // Copies of one file are one document: say so, not "versions".
    if version.cluster.starts_with(crate::dedupe::PREFIX) {
        return Some(format!("{} copies, one document", version.versions));
    }
    if key == version.newest_key {
        let newer = if promoted {
            "newest of {} versions, an older one matched"
        } else {
            "newest of {} versions"
        };
        Some(newer.replace("{}", &version.versions.to_string()))
    } else if version.date == version.newest_date {
        Some(format!(
            "old copy · superseded by a later copy saved {}",
            day(version.newest_date.as_deref())
        ))
    } else {
        Some(format!(
            "old version {} · superseded by {}",
            day(version.date.as_deref()),
            day(version.newest_date.as_deref())
        ))
    }
}

/// Days since 1970-01-01, from a civil date (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn parse_day(text: &str) -> Option<i64> {
    let date = text.get(..10)?;
    let mut parts = date.split('-');
    let y = parts.next()?.parse().ok()?;
    let m = parts.next()?.parse().ok()?;
    let d = parts.next()?.parse().ok()?;
    (1..=12).contains(&m).then_some(())?;
    (1..=31).contains(&d).then_some(())?;
    Some(days_from_civil(y, m, d))
}

pub fn now_days() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|span| span.as_secs_f64() / SECONDS_PER_DAY)
        .unwrap_or(0.0)
}

/// Age in years. A document with no date counts as new: an unknown age must
/// not sink a hit.
pub fn age_years(date: Option<&str>, now: f64) -> f64 {
    match date.and_then(parse_day) {
        Some(day) => ((now - day as f64) / 365.25).max(0.0),
        None => 0.0,
    }
}

/// The `--recent` multiplier: `8 / (8 + years)`. A hit keeps its whole score at
/// age 0, halves at 8 years, and never reaches 0.
pub fn recent_multiplier(age: f64) -> f64 {
    HALF_LIFE_YEARS / (HALF_LIFE_YEARS + age.max(0.0))
}

/// How many candidates an arm asks for when a filter must be satisfied. The
/// filter is applied after the arm has ranked, so the arm needs room to lose
/// some: sqlite-vec scans every row whatever `k` is, and FTS stops early.
const FILTER_POOL: usize = 20;

/// Weight of the filtered order in the fusion: the documents a filter left, by
/// their own date. A quarter of one arm: enough to break a tie between two
/// documents of the same kind, not enough to outrank the words of the query.
const FILTERED_ARM_WEIGHT: f64 = 0.25;

/// A filter that ran, and what it left, for the reply line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    pub label: String,
    pub kind: FilterKind,
    /// Documents that hold every filter term.
    pub documents: usize,
}

/// The passages that hold alternatives of every filter, newest document first.
///
/// Each filter is `(alt1) OR (alt2) …`, and each alternative is its words
/// ANDed: `2025-11` is `nov 2025`, `2025-11`, `11/2025` or `2025年11月`. The
/// order is the tie-break for a query that ranks nothing: newest first, then
/// the passage ordinal.
fn filter_passages(conn: &Connection, filters: &[Filter]) -> Result<(Vec<i64>, Vec<usize>)> {
    crate::meta::ensure(conn)?;
    let mut conditions: Vec<String> = Vec::new();
    let mut params: Vec<String> = Vec::new();
    for filter in filters {
        // A kind and a year come from stage 1's index. An amount, a reference
        // and a month written as words keep the text scan: no table holds them.
        let condition = match filter.kind {
            FilterKind::DocumentKind => kind_condition(filter, &mut params),
            FilterKind::Date => date_condition(filter, &mut params),
            _ => text_condition(filter, &mut params),
        };
        if let Some(condition) = condition {
            conditions.push(condition);
        }
    }
    if conditions.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    // One scan of the documents: the documents that hold every filter, and
    // each filter's own count, which is what the reply line shows.
    let counts: String = conditions
        .iter()
        .enumerate()
        .map(|(index, condition)| format!("CASE WHEN {condition} THEN 1 ELSE 0 END AS f{index}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT d.doc_key, {counts} FROM documents d WHERE {} \
         ORDER BY COALESCE(d.updated, d.created) DESC",
        conditions.join(" AND ")
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| {
        let mut counts = Vec::new();
        for index in 0..filters.len() {
            counts.push(row.get::<_, i64>(index + 1)? as usize);
        }
        Ok((row.get::<_, String>(0)?, counts))
    })?;
    let rows = rows.collect::<Result<Vec<_>, _>>()?;
    let documents: Vec<String> = rows.iter().map(|(key, _)| key.clone()).collect();
    let mut per_filter = vec![0_usize; filters.len()];
    for (_, counts) in &rows {
        for (index, count) in counts.iter().enumerate() {
            if *count > 0 {
                per_filter[index] += 1;
            }
        }
    }
    if documents.is_empty() {
        return Ok((Vec::new(), per_filter));
    }
    // Then their passages, in the order a query that ranks nothing shows.
    // A bare number is a reference, and a document that carries it in its own
    // name is the one asked about more often than one that only mentions it in
    // the body; after that the document's own date decides, newest first, and
    // only then the day it was indexed. Measured 2026-12-12: `4021876` used to
    // answer with an insurance statement that only mentions the number, because
    // the tie-break was the indexing day, which both bills share.
    let prefer = filters
        .iter()
        .find(|filter| filter.kind == FilterKind::Reference)
        .map(|filter| format!("%{}%", filter.label.to_lowercase()));
    let mut passed: Vec<String> = Vec::new();
    if let Some(prefer) = &prefer {
        passed.push(prefer.clone());
    }
    passed.extend(documents.iter().cloned());
    let first = if prefer.is_some() { 2 } else { 1 };
    let placeholders = (first..first + documents.len())
        .map(|n| format!("?{n}"))
        .collect::<Vec<_>>()
        .join(", ");
    // The document's own date comes first, not the day it was indexed: every
    // file of one scan shares that day, so it cannot tell two bills apart.
    let order = if prefer.is_some() {
        "(CASE WHEN d.title LIKE ?1 OR d.external_id LIKE ?1 THEN 0 ELSE 1 END), \
         COALESCE(m.doc_date, '') DESC, COALESCE(d.updated, d.created) DESC, \
         p.ordinal ASC, p.id ASC"
    } else {
        "COALESCE(m.doc_date, '') DESC, COALESCE(d.updated, d.created) DESC, \
         p.ordinal ASC, p.id ASC"
    };
    let sql = format!(
        "SELECT p.id FROM passages p JOIN documents d ON d.doc_key = p.doc_key \
         LEFT JOIN document_meta m ON m.doc_key = d.doc_key \
         WHERE p.doc_key IN ({placeholders}) ORDER BY {order}"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(passed.iter()), |row| {
        row.get::<_, i64>(0)
    })?;
    Ok((rows.collect::<Result<Vec<_>, _>>()?, per_filter))
}

/// A kind: one equality lookup per synonym the document may use, over
/// `document_kind`. Same document set as the old `LIKE '%watercare%'` scan, from
/// an index.
fn kind_condition(filter: &Filter, params: &mut Vec<String>) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for alternative in &filter.alternatives {
        for word in alternative {
            params.push(word.to_lowercase());
            let at = params.len();
            parts.push(format!(
                "d.doc_key IN (SELECT doc_key FROM document_kind WHERE word = ?{at})"
            ));
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(format!("({})", parts.join(" OR ")))
}

/// The year a date filter names, when it names one: `2026`, `今年`.
fn filter_year(filter: &Filter) -> Option<i32> {
    if filter.alternatives.len() != 1 || filter.alternatives[0].len() != 1 {
        return None;
    }
    let word = &filter.alternatives[0][0];
    if word.len() != 4 || !word.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    word.parse::<i32>()
        .ok()
        .filter(|year| (1900..=2099).contains(year))
}

/// The year and month a date filter names, when it names a month:
/// `2025-11`, `11/2025`, `nov 2025`, `2025年11月`.
fn filter_month(filter: &Filter) -> Option<(i32, u32)> {
    let month_names = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    for alternative in &filter.alternatives {
        let mut year: Option<i32> = None;
        let mut month: Option<u32> = None;
        for word in alternative {
            let lower = word.to_lowercase();
            if let Ok(value) = lower.parse::<i32>() {
                if (1900..=2099).contains(&value) {
                    year = Some(value);
                }
                continue;
            }
            for (index, name) in month_names.iter().enumerate() {
                if lower == *name {
                    month = Some(index as u32 + 1);
                }
            }
            for separator in ['-', '/', '年', '月'] {
                if let Some((left, right)) = lower.split_once(separator) {
                    for part in [left, right] {
                        if let Ok(value) = part.parse::<i32>() {
                            if (1900..=2099).contains(&value) {
                                year = Some(value);
                            } else if (1..=12).contains(&value) {
                                month = Some(value as u32);
                            }
                        }
                        if let Some(index) = month_names.iter().position(|name| *name == part) {
                            month = Some(index as u32 + 1);
                        }
                    }
                }
            }
        }
        if let (Some(year), Some(month)) = (year, month) {
            let year_text = year.to_string();
            let chinese = [
                "一", "二", "三", "四", "五", "六", "七", "八", "九", "十", "十一", "十二",
            ][(month - 1) as usize];
            let full = format!("{year_text}-{month:02}");
            let chinese_word = format!("{year_text}年{chinese}月");
            let matches = alternative.iter().any(|word| {
                let lower = word.to_lowercase();
                lower == full || lower == chinese_word || lower.contains(&full)
            });
            if matches || alternative.len() == 2 {
                return Some((year, month));
            }
        }
    }
    None
}

/// A date: a year is a range over `doc_date` **or** a year in the text, the
/// title or the path. A month adds the range and keeps the text words, so a
/// document dated `2025` can still answer `nov 2025` from its own text.
fn date_condition(filter: &Filter, params: &mut Vec<String>) -> Option<String> {
    if let Some(year) = filter_year(filter) {
        params.push(year.to_string());
        let low = params.len();
        params.push((year + 1).to_string());
        let high = params.len();
        params.push(year.to_string());
        let same = params.len();
        return Some(format!(
            "(d.doc_key IN (SELECT doc_key FROM document_meta WHERE doc_date >= ?{low} AND doc_date < ?{high}) \
             OR d.doc_key IN (SELECT doc_key FROM document_year WHERE year = ?{same}) \
             OR d.doc_key NOT IN (SELECT doc_key FROM document_meta))"
        ));
    }
    if let Some((year, month)) = filter_month(filter) {
        let low_text = format!("{year}-{month:02}");
        let high_text = if month == 12 {
            format!("{}-01", year + 1)
        } else {
            format!("{year}-{:02}", month + 1)
        };
        params.push(low_text);
        let low = params.len();
        params.push(high_text);
        let high = params.len();
        let range = format!(
            "d.doc_key IN (SELECT doc_key FROM document_meta WHERE doc_date >= ?{low} AND doc_date < ?{high})"
        );
        if let Some(text) = text_condition(filter, params) {
            return Some(format!("({range} OR {text})"));
        }
        return Some(format!("({range})"));
    }
    text_condition(filter, params)
}

/// The old text scan: every alternative is its words ANDed, each word a
/// substring of the body, the title or the path.
fn text_condition(filter: &Filter, params: &mut Vec<String>) -> Option<String> {
    let mut alternatives: Vec<String> = Vec::new();
    for alternative in &filter.alternatives {
        let mut words: Vec<String> = Vec::new();
        for word in alternative {
            params.push(format!("%{}%", word.to_lowercase()));
            let n = params.len();
            // LIKE is case-insensitive for ASCII and the pattern is already
            // lower case, so `lower()` on the column would copy every body for
            // nothing.
            words.push(format!(
                "(d.body LIKE ?{n} OR d.title LIKE ?{n} OR d.external_id LIKE ?{n})"
            ));
        }
        if !words.is_empty() {
            alternatives.push(format!("({})", words.join(" AND ")));
        }
    }
    if alternatives.is_empty() {
        return None;
    }
    Some(format!("({})", alternatives.join(" OR ")))
}

/// Three-character windows over a list of words, ORed together.
pub fn fts_expr(words: &[String]) -> String {
    let mut terms: Vec<String> = Vec::new();
    for raw in words {
        let chars: Vec<char> = raw.chars().collect();
        if chars.len() < 3 {
            continue;
        }
        if chars.len() == 3 {
            terms.push(raw.to_string());
        } else {
            let mut i = 0;
            while i + 3 <= chars.len() {
                terms.push(chars[i..i + 3].iter().collect());
                i += 2;
            }
        }
    }
    terms.dedup();
    terms.truncate(16);
    terms
        .iter()
        .map(|term| format!("\"{}\"", term.replace('"', "")))
        .collect::<Vec<_>>()
        .join(" OR ")
}

/// Three-character windows for the trigram index of the query's own words,
/// ORed together. The parser's filters are not here: they constrain the
/// candidates instead of scoring.
pub fn fts_query(query: &str) -> String {
    fts_expr(&parse::words(query))
}

fn bm25(conn: &Connection, expr: &str, k: usize) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare(
        "SELECT rowid FROM passages_fts WHERE passages_fts MATCH ?1 ORDER BY rank LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![expr, k as i64], |row| row.get::<_, i64>(0))?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

fn nearest(conn: &Connection, blob: &[u8], k: usize) -> Result<Vec<i64>> {
    let mut stmt =
        conn.prepare("SELECT rowid FROM passage_vec WHERE embedding MATCH ?1 AND k = ?2")?;
    let rows = stmt.query_map(params![blob, k as i64], |row| row.get::<_, i64>(0))?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

fn fetch(conn: &Connection, id: i64) -> Result<Option<Passage>> {
    let mut stmt = conn.prepare(
        "SELECT p.id, p.doc_key, p.title, p.source, d.source_url,
                COALESCE(d.updated, d.created), p.ordinal,
                (SELECT count(*) FROM passages WHERE doc_key = p.doc_key), p.body,
                p.parent_id
         FROM passages p LEFT JOIN documents d ON d.doc_key = p.doc_key
         WHERE p.id = ?1",
    )?;
    let mut rows = stmt.query(params![id])?;
    match rows.next()? {
        Some(row) => Ok(Some(Passage {
            id: row.get(0)?,
            doc_key: row.get(1)?,
            title: row.get(2)?,
            source: row.get(3)?,
            url: row.get(4)?,
            date: row.get(5)?,
            ordinal: row.get(6)?,
            total: row.get(7)?,
            body: row.get(8)?,
            parent: row.get(9)?,
            note: None,
        })),
        None => Ok(None),
    }
}

/// The hit with up to `radius` passages on each side, inside the same parent
/// and never past its edges. `None` parents are one parent: the document.
fn context_of(conn: &Connection, passage: &Passage, radius: usize) -> Result<Vec<(i64, String)>> {
    let radius = radius as i64;
    let low = (passage.ordinal - radius).max(0);
    let high = passage.ordinal + radius;
    let mut stmt = conn.prepare_cached(
        "SELECT ordinal, body FROM passages
         WHERE doc_key = ?1 AND parent_id IS ?2 AND ordinal BETWEEN ?3 AND ?4
         ORDER BY ordinal",
    )?;
    let rows = stmt.query_map(params![passage.doc_key, passage.parent, low, high], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// The hit with its neighbours, joined into one block, the hit marked with `▸`.
///
/// Consecutive passages overlap by up to 140 characters; the overlap is dropped
/// at the seam, so the block reads as the document does.
pub fn context_block(context: &[(i64, String)], hit_ordinal: i64) -> String {
    let mut block = String::new();
    for (ordinal, body) in context {
        let piece = body.split_whitespace().collect::<Vec<_>>().join(" ");
        let at = append_without_overlap(&mut block, &piece);
        if *ordinal == hit_ordinal {
            // The marker goes where the hit's own text starts, after the
            // overlap with its neighbour was dropped.
            block.insert(at, '▸');
        }
    }
    block.trim().to_string()
}

/// Append `next`, dropping the characters it repeats from the end of `acc`.
/// Returns the byte index where the appended text starts.
fn append_without_overlap(acc: &mut String, next: &str) -> usize {
    if acc.is_empty() {
        acc.push_str(next);
        return 0;
    }
    // The chunker carries 140 characters over, but a piece is trimmed and a
    // break can shift the seam, so the match is looked for over a wider window.
    let limit = next.len().min(400);
    let mut cut = 0;
    for (index, ch) in next.char_indices() {
        let boundary = index + ch.len_utf8();
        if boundary > limit {
            break;
        }
        if acc.ends_with(&next[..boundary]) {
            cut = boundary;
        }
    }
    if cut == 0 {
        acc.push(' ');
    }
    let at = acc.len();
    acc.push_str(&next[cut..]);
    at
}

/// `gc parents`: fill each passage's parent over the whole index.
pub fn parents(path: &Path) -> Result<()> {
    let conn = Connection::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    ensure_indexes(&conn)?;
    let summary = crate::retrieval::parents::fill(&conn)?;
    say!(
        info,
        "parents: {} in {} documents, {} passages, {} ms",
        summary.parents,
        summary.documents,
        summary.passages,
        summary.ms
    );
    Ok(())
}

/// `gc show`: one document, whole, with the facts a reader needs to place it.
pub fn show(path: &Path, key: &str, limit: Option<usize>) -> Result<()> {
    let conn = Connection::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let Some(document) = document(&conn, key)? else {
        bail!("no document matches `{key}`");
    };
    say!(info, "key:      {}", document.doc_key);
    say!(info, "title:    {}", document.title);
    say!(info, "source:   {}", document.source);
    say!(info, "path:     {}", document.path);
    say!(info, "date:     {}", day_of(document.date.as_deref()));
    if let Some(url) = &document.url {
        say!(info, "url:      {url}");
    }
    if let Some(original) = &document.substitute_for {
        say!(info, "substitute for: {original}");
    }
    // Every place the same text is stored, this one first.
    let places = crate::dedupe::locations(&conn, &document.doc_key)?;
    if places.len() > 1 {
        say!(info, "copies:   {}", places.len());
    }
    say!(info, "passages: {}", document.passages);
    say!(info, "chars:    {}", document.body.chars().count());
    if places.len() > 1 {
        say!(info,);
        let mut places = places.iter();
        say!(
            info,
            "where:    {}",
            places.next().map(String::as_str).unwrap_or("")
        );
        for place in places {
            say!(info, "          {place}");
        }
    }
    say!(info,);
    let body = document.body.trim();
    match limit {
        Some(limit) => say!(info, "{}", take_chars(body, limit).0),
        None => say!(info, "{body}"),
    }
    Ok(())
}

/// The first `max` characters of `text`.
/// The day of a stored timestamp: `2026-12-11T22:02:07Z` is `2026-12-11`.
pub fn day_of(date: Option<&str>) -> &str {
    match date {
        Some(date) if date.len() >= 10 => &date[..10],
        Some(date) => date,
        None => "(none)",
    }
}

fn take_chars(text: &str, max: usize) -> (String, bool) {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max {
        return (text.to_string(), false);
    }
    (chars[..max].iter().collect(), true)
}

/// One document, whole, with what a reader needs to know about it.
#[derive(Debug, Clone)]
pub struct Document {
    pub doc_key: String,
    pub title: String,
    pub source: String,
    pub path: String,
    pub date: Option<String>,
    pub url: Option<String>,
    pub body: String,
    pub passages: i64,
    /// The URL of the walled or bot-checked page this text stands in for, when
    /// the document is a copy from another site.
    pub substitute_for: Option<String>,
}

/// The original's URL for a substitute copy, or `None` for a normal document.
/// A database written before the fetch path may have no `content_versions`
/// table, and then it has no copies to name.
fn substitute_for(conn: &Connection, doc_key: &str) -> Result<Option<String>> {
    let table: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'content_versions'",
        [],
        |row| row.get(0),
    )?;
    if table == 0 {
        return Ok(None);
    }
    Ok(conn
        .query_row(
            "SELECT substitute_for FROM content_versions
             WHERE doc_key = ?1 AND substitute_for IS NOT NULL",
            params![doc_key],
            |row| row.get(0),
        )
        .optional()?)
}

/// A document by its key, or by the tail of its key when that tail is unique.
pub fn document(conn: &Connection, key: &str) -> Result<Option<Document>> {
    let sql = "SELECT d.doc_key, d.title, d.source, d.external_id,
                      COALESCE(d.updated, d.created), d.source_url, d.body,
                      (SELECT count(*) FROM passages WHERE doc_key = d.doc_key)
               FROM documents d WHERE d.doc_key = ?1";
    let read = |row: &rusqlite::Row<'_>| -> rusqlite::Result<Document> {
        Ok(Document {
            doc_key: row.get(0)?,
            title: row.get(1)?,
            source: row.get(2)?,
            path: row.get(3)?,
            date: row.get(4)?,
            url: row.get(5)?,
            body: row.get(6)?,
            passages: row.get(7)?,
            substitute_for: None,
        })
    };
    if let Some(mut document) = conn.query_row(sql, params![key], read).optional()? {
        document.substitute_for = substitute_for(conn, &document.doc_key)?;
        return Ok(Some(document));
    }
    // A key is long. Accept its tail when exactly one document ends with it.
    if key.len() < 8 {
        return Ok(None);
    }
    let mut stmt = conn.prepare(&format!("{sql} OR d.doc_key LIKE ?2 LIMIT 2"))?;
    let rows = stmt.query_map(params![key, format!("%{key}")], read)?;
    let mut found: Vec<Document> = rows.collect::<Result<Vec<_>, _>>()?;
    for document in &mut found {
        document.substitute_for = substitute_for(conn, &document.doc_key)?;
    }
    if found.len() == 1 {
        return Ok(found.into_iter().next());
    }
    Ok(None)
}

fn sort_fused(fused: &mut [(i64, f64)]) {
    fused.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(Ordering::Equal)
            .then(a.0.cmp(&b.0))
    });
}

fn rrf_scored(lists: &[&[i64]]) -> Vec<(i64, f64)> {
    rrf_weighted(&lists.iter().map(|list| (*list, 1.0)).collect::<Vec<_>>())
}

/// The same fusion, with a weight per arm. RRF_K stays fixed.
fn rrf_weighted(lists: &[(&[i64], f64)]) -> Vec<(i64, f64)> {
    let mut scores: HashMap<i64, f64> = HashMap::new();
    for (list, weight) in lists {
        for (rank, id) in list.iter().enumerate() {
            *scores.entry(*id).or_default() += weight / (RRF_K + (rank + 1) as f64);
        }
    }
    let mut fused: Vec<(i64, f64)> = scores.into_iter().collect();
    sort_fused(&mut fused);
    fused
}

fn rrf(lists: &[&[i64]]) -> Vec<i64> {
    rrf_scored(lists).into_iter().map(|(id, _)| id).collect()
}

/// Rank order in, at most one passage per cluster out. In the default mode a
/// cluster shows its newest version, and the older match that put the cluster
/// in the list is replaced by it. With `history` every version stays, and an
/// old one carries the remark that says so.
fn collapse(
    conn: &Connection,
    ids: &[i64],
    vers: &HashMap<String, Version>,
    opts: Options,
) -> Result<Vec<(Passage, bool)>> {
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for id in ids {
        let Some(passage) = fetch(conn, *id)? else {
            continue;
        };
        let info = vers.get(&passage.doc_key);
        let cluster = info
            .map(|v| v.cluster.clone())
            .unwrap_or_else(|| passage.doc_key.clone());
        // History keeps every version, so only the document itself may repeat.
        let slot = if opts.history {
            passage.doc_key.clone()
        } else {
            cluster.clone()
        };
        if seen.contains(&slot) {
            continue;
        }
        let mut shown = passage.clone();
        let mut promoted = false;
        // Copies of one file are the same text, so none of them is newer: the
        // copy that matched keeps its place and its own path.
        let by_body = info
            .map(|v| v.cluster.starts_with(crate::dedupe::PREFIX))
            .unwrap_or(false);
        if !opts.history && !by_body {
            if let Some(info) = info {
                if passage.doc_key != info.newest_key {
                    let target = fetch_by_ordinal(conn, &info.newest_key, passage.ordinal)?
                        .or(fetch_by_ordinal(conn, &info.newest_key, 0)?);
                    if let Some(target) = target {
                        shown = target;
                        promoted = true;
                    }
                }
            }
        }
        shown.note = info.and_then(|v| note_for(&shown.doc_key, v, promoted));
        seen.push(slot);
        out.push((shown, promoted));
    }
    Ok(out)
}

pub struct Result3 {
    pub bm25: Vec<Passage>,
    pub vector: Vec<Passage>,
    pub fused: Vec<Passage>,
    /// Slots the fused top 5 would have spent on a document already shown.
    pub duplicate_slots: usize,
    /// Older versions kept out of the fused list by the default mode.
    pub hidden_versions: usize,
    /// The query embedding, so a caller can show the cosine of a fused hit.
    pub query_vector: Vec<f32>,
    /// The BM25 expression this query used, for a score beside each hit.
    pub expr: String,
    /// The filters the query ran, and how many documents each left.
    pub filter: Vec<Applied>,
    /// The neighbours of each fused hit, by passage id: `(ordinal, body)` in
    /// document order, the hit included. Empty unless `Options::context` > 0.
    pub context: HashMap<i64, Vec<(i64, String)>>,
    pub timings: Timings,
}

pub fn search_with(
    conn: &Connection,
    client: &Client,
    query: &str,
    k: usize,
    show: usize,
) -> Result<Result3> {
    search_with_options(conn, client, query, k, show, Options::default())
}

pub fn search_with_options(
    conn: &Connection,
    client: &Client,
    query: &str,
    k: usize,
    show: usize,
    opts: Options,
) -> Result<Result3> {
    let started = Instant::now();
    let (vectors, _) = client.embed(&[prompt_for(conn, query)])?;
    let embed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let mut result = search_with_vector(conn, query, &vectors[0], k, show, opts)?;
    result.timings.embed_ms = embed_ms;
    Ok(result)
}

/// The query path without the embedding call, so a test can supply the vector.
pub fn search_with_vector(
    conn: &Connection,
    query: &str,
    query_vector: &[f32],
    k: usize,
    show: usize,
    opts: Options,
) -> Result<Result3> {
    let blob = crate::vec::vector_blob(query_vector);
    let mut timings = Timings::default();

    // The parser splits ranking words from filters. A query it cannot
    // structure is plain: no filters, and the old hybrid path, unchanged.
    let parsed = parse::parse(query, parse::Date::today());
    let filter_started = Instant::now();
    let (allowed, per_filter) = if parsed.is_plain() {
        (Vec::new(), Vec::new())
    } else {
        filter_passages(conn, &parsed.filters)?
    };
    timings.filter_ms = filter_started.elapsed().as_secs_f64() * 1000.0;
    let filtered = !parsed.is_plain();
    let allowed_ids: std::collections::HashSet<i64> = allowed.iter().copied().collect();
    // A query of nothing but filters ranks nothing: the filter is the set, in
    // the order `filter_passages` gives, newest document first.
    let rankless = filtered && parsed.ranking.is_empty();
    let pool = if filtered {
        k.saturating_mul(FILTER_POOL)
    } else {
        k
    };
    let keep = |ids: Vec<i64>| -> Vec<i64> {
        ids.into_iter()
            .filter(|id| !filtered || allowed_ids.contains(id))
            .take(k)
            .collect()
    };

    let started = Instant::now();
    let vector_ids = if rankless {
        Vec::new()
    } else {
        keep(nearest(conn, &blob, pool)?)
    };
    timings.vector_ms = started.elapsed().as_secs_f64() * 1000.0;

    let started = Instant::now();
    let expr = if filtered {
        fts_expr(&parsed.ranking)
    } else {
        fts_query(query)
    };
    let bm25_ids = if expr.is_empty() {
        Vec::new()
    } else {
        match bm25(conn, &expr, pool) {
            Ok(ids) => keep(ids),
            Err(e) => {
                say!(warn, "BM25 query failed: {e}");
                Vec::new()
            }
        }
    };
    timings.bm25_ms = started.elapsed().as_secs_f64() * 1000.0;

    // Raw fused order decides the dedupe count; the lists themselves are
    // deduped before fusion so each document competes once.
    // A filter already gives an order: the filtered documents by their own
    // date, newest first. It is a small third arm, so a query with a year and a
    // kind word still ranks by its words but the newest of what matches gets
    // its place. Measured 2026-12-12: `水费单` put the April bill first and the
    // November one second until this arm was added.
    let started = Instant::now();
    let mut scored = if rankless {
        allowed.iter().take(k).map(|id| (*id, 0.0)).collect()
    } else {
        let recent: Vec<i64> = allowed.iter().copied().take(pool).collect();
        if filtered && !recent.is_empty() {
            rrf_weighted(&[
                (&bm25_ids, 1.0),
                (&vector_ids, opts.vector_weight),
                (&recent, FILTERED_ARM_WEIGHT),
            ])
        } else {
            rrf_weighted(&[(&bm25_ids, 1.0), (&vector_ids, opts.vector_weight)])
        }
    };
    if opts.no_url_weight < 1.0 {
        // A document with no URL is a file or a note; the near copies of one
        // PDF share a title but no URL, so they can fill the list.
        for (id, score) in scored.iter_mut() {
            if fetch(conn, *id)?.is_some_and(|passage| passage.url.is_none()) {
                *score *= opts.no_url_weight;
            }
        }
        sort_fused(&mut scored);
    }
    if opts.recent {
        let now = now_days();
        for (id, score) in scored.iter_mut() {
            if let Some(passage) = fetch(conn, *id)? {
                *score *= recent_multiplier(age_years(passage.date.as_deref(), now));
            }
        }
        sort_fused(&mut scored);
    }
    let raw_fused: Vec<i64> = scored.iter().map(|(id, _)| *id).collect();
    let mut trimmed = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for id in &raw_fused {
        if let Some(passage) = fetch(conn, *id)? {
            if seen.contains(&passage.doc_key) {
                continue;
            }
            seen.push(passage.doc_key.clone());
            trimmed.push(*id);
        }
    }
    timings.fuse_ms = started.elapsed().as_secs_f64() * 1000.0;

    // Stage 3: the cross-encoder reads the passage with the first line of the
    // passage on each side, because a window of 800 characters often cuts the
    // sentence that decides the answer. Only the head of the list is scored;
    // the rest keep the fused order.
    //
    // A query that asked for the rerank either gets its order or fails. It must
    // not answer the fused order instead: a call that timed out on one run and
    // finished on the next swapped two bills, so the silent fallback went.
    if opts.rerank && !trimmed.is_empty() {
        let started = Instant::now();
        trimmed = rerank_order(conn, query, &trimmed, crate::retrieval::rerank::pool())
            .context("rerank failed; the query has no order to show")?;
        timings.rerank_ms = started.elapsed().as_secs_f64() * 1000.0;
    }

    // Only the documents this query touched need their cluster facts.
    let started = Instant::now();
    let mut keys: Vec<String> = Vec::new();
    for id in bm25_ids.iter().chain(vector_ids.iter()) {
        if let Some(passage) = fetch(conn, *id)? {
            if !keys.contains(&passage.doc_key) {
                keys.push(passage.doc_key.clone());
            }
        }
    }
    let vers = versions_for(conn, &keys)?;
    timings.versions_ms = started.elapsed().as_secs_f64() * 1000.0;

    let raw_shown = raw_fused.len().min(show.max(5)).min(5);
    let raw_docs: std::collections::BTreeSet<String> = raw_fused
        .iter()
        .take(raw_shown)
        .filter_map(|id| fetch(conn, *id).ok().flatten())
        .map(|p| p.doc_key)
        .collect();
    let duplicate_slots = raw_shown.saturating_sub(raw_docs.len());

    let shown_list = |list: Vec<(Passage, bool)>| -> (Vec<Passage>, usize) {
        let mut hidden = 0;
        let mut out = Vec::new();
        for (passage, promoted) in list.into_iter().take(show) {
            if promoted {
                hidden += 1;
            }
            out.push(passage);
        }
        (out, hidden)
    };
    let started = Instant::now();
    let (bm25_passages, _) = shown_list(collapse(conn, &bm25_ids, &vers, opts)?);
    let (vector_passages, _) = shown_list(collapse(conn, &vector_ids, &vers, opts)?);
    let (fused_passages, hidden_versions) = shown_list(collapse(conn, &trimmed, &vers, opts)?);

    // The neighbours of each hit, one query per hit. This is the whole of
    // stage 4's query cost.
    let neighbours_started = Instant::now();
    let mut context: HashMap<i64, Vec<(i64, String)>> = HashMap::new();
    if opts.context > 0 {
        for passage in &fused_passages {
            context.insert(passage.id, context_of(conn, passage, opts.context)?);
        }
    }
    timings.context_ms = neighbours_started.elapsed().as_secs_f64() * 1000.0;
    timings.fetch_ms = started.elapsed().as_secs_f64() * 1000.0;

    let mut applied: Vec<Applied> = Vec::new();
    if filtered {
        // Every filter is ANDed, so the documents left are the same for all of
        // them; the label says which one a reader asked about.
        for (index, filter) in parsed.filters.iter().enumerate() {
            applied.push(Applied {
                label: filter.label.clone(),
                kind: filter.kind,
                documents: per_filter.get(index).copied().unwrap_or(0),
            });
        }
    }
    Ok(Result3 {
        bm25: bm25_passages,
        vector: vector_passages,
        fused: fused_passages,
        duplicate_slots,
        hidden_versions,
        query_vector: query_vector.to_vec(),
        expr,
        filter: applied,
        context,
        timings,
    })
}

/// The order the cross-encoder gives the head of the fused list.
///
/// Each document is its title, the first 120 characters of the document's first
/// passage, then the hit passage, whole. The opening line is what the neighbours
/// were asked for: it names the document, and it is the part of a bill that says
/// `Total due`. A neighbour's first line was measured and taken out: it moved two
/// of the three known cases the wrong way (see the retrieval notes). A passage is
/// not cut short: shortening it to 600 characters was measured on 2026-12-12 and
/// moved `Resene Waterborne Woodsman Oil Stain` from 1 to 3, so the cost is taken
/// from the number of candidates instead (`rerank::POOL`).
fn rerank_order(conn: &Connection, query: &str, ids: &[i64], pool: usize) -> Result<Vec<i64>> {
    let reranker = crate::retrieval::rerank::shared()?;
    let head: Vec<i64> = ids.iter().copied().take(pool).collect();
    let mut documents = Vec::with_capacity(head.len());

    for id in &head {
        let Some(passage) = fetch(conn, *id)? else {
            documents.push(String::new());

            continue;
        };
        // Title, the document's opening, then the hit and the line on each side
        // of it. A reranker needs the name of the thing: two tax statements
        // differ only in the name on the first line.
        let mut text = flat(&passage.title);
        text.push(' ');
        if let Some(opening) = fetch_by_ordinal(conn, &passage.doc_key, 0)? {
            let lead: String = flat(&opening.body).chars().take(120).collect();
            text.push_str(&lead);
            text.push(' ');
        }
        text.push_str(&flat(&passage.body));
        documents.push(text);
    }
    let scores = reranker.score(query, &documents)?;
    Ok(crate::retrieval::rerank::order(&scores, ids))
}

/// The text on one line, with every run of whitespace made one space.
fn flat(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn quote(body: &str, limit: usize) -> String {
    let cleaned: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = cleaned.chars().collect();
    if chars.len() <= limit {
        return cleaned;
    }
    let mut end = limit;
    for (i, c) in chars.iter().enumerate().take(limit).skip(limit / 2) {
        if matches!(c, '。' | '！' | '？' | '.' | '!' | '?') {
            end = i + 1;
        }
    }
    let mut cut: String = chars[..end].iter().collect();
    cut.push('…');
    cut
}

fn provenance(passage: &Passage) -> String {
    let source = if passage.source == "joplin-lite" {
        "joplin"
    } else {
        &passage.source
    };
    let url = passage.url.as_deref().unwrap_or("no URL");
    let date = passage.date.as_deref().unwrap_or("no date");
    let date = date.get(..10).unwrap_or(date);
    let note = match &passage.note {
        Some(note) => format!(" · {note}"),
        None => String::new(),
    };
    format!(
        "`{}` — {} · {} · {} · passage {} of {}{note}",
        passage.title.trim().replace('\n', " "),
        source,
        url,
        date,
        passage.ordinal + 1,
        passage.total
    )
}

/// BM25 of one passage for one expression, for the printed score.
fn bm25_of(conn: &Connection, expr: &str, id: i64) -> Result<Option<f64>> {
    if expr.is_empty() {
        return Ok(None);
    }
    Ok(conn
        .query_row(
            "SELECT bm25(passages_fts) FROM passages_fts
             WHERE passages_fts MATCH ?1 AND rowid = ?2",
            params![expr, id],
            |row| row.get::<_, f64>(0),
        )
        .optional()?)
}

/// Cosine between the query vector and one stored passage vector.
pub(crate) fn cosine_of(conn: &Connection, query: &[f32], id: i64) -> Result<Option<f64>> {
    if query.is_empty() {
        return Ok(None);
    }
    let blob: Option<Vec<u8>> = conn
        .query_row(
            "SELECT embedding FROM passage_vec WHERE rowid = ?1",
            params![id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(blob) = blob else {
        return Ok(None);
    };
    let vector: Vec<f32> = blob
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    if vector.len() != query.len() {
        return Ok(None);
    }
    let dot: f32 = query.iter().zip(&vector).map(|(a, b)| a * b).sum();
    let left: f32 = query.iter().map(|v| v * v).sum::<f32>().sqrt();
    let right: f32 = vector.iter().map(|v| v * v).sum::<f32>().sqrt();
    if left == 0.0 || right == 0.0 {
        return Ok(None);
    }
    Ok(Some(f64::from(dot / (left * right))))
}

/// Text that OCR read out of an image, from the image index beside this one.
///
/// It is a separate list on purpose: the documents index and its scores stay as
/// they were, and a hit here says which note the picture sits in.
fn print_image_text(db: &Path, query: &str, show: usize) -> Result<()> {
    let images = db.with_file_name("images.db");
    if !images.exists() {
        return Ok(());
    }
    // The query path never writes the store: a read-only open skips the WAL
    // switch and the migration, and a store it cannot read only loses this list.
    let conn = match crate::ocr::store::open_read_only(&images) {
        Ok(conn) => conn,
        Err(error) => {
            say!(
                warn,
                "  warning: cannot read the OCR store {}: {error:#}; the image text list is empty",
                images.display()
            );
            return Ok(());
        }
    };
    let hits = crate::ocr::store::search(&conn, query, show)?;
    if hits.is_empty() {
        return Ok(());
    }
    say!(info, "Image text only (OCR, trigram)");
    for (rank, hit) in hits.iter().enumerate() {
        let (ordinal, page, total) =
            crate::ocr::store::ordinal(&conn, &hit.resource_id)?.unwrap_or((0, 1, 1));
        let page = if page > 1 {
            format!(" · page {page}")
        } else {
            String::new()
        };
        say!(
            info,
            " {:>2}. image {} of {} in note `{}` — joplin · resource {}{page} · bm25 {:.2}",
            rank + 1,
            ordinal + 1,
            total,
            hit.title.trim().replace('\n', " "),
            hit.resource_id,
            hit.score
        );
        say!(
            info,
            "     {}",
            quote(&crate::ocr::store::matching_line(&hit.text, query), 150)
        );
    }
    say!(info,);
    Ok(())
}

/// Where a query reads its vector from, and where it writes it to.
#[derive(Debug, Default, Clone, Copy)]
pub struct VectorFiles<'a> {
    pub read: Option<&'a Path>,
    pub write: Option<&'a Path>,
}

// The command line is the caller, so the arguments stay flat.
#[allow(clippy::too_many_arguments)]
pub fn run(
    db: &Path,
    base_url: &str,
    model: &str,
    query: &str,
    k: usize,
    show: usize,
    opts: Options,
    files: VectorFiles<'_>,
) -> Result<()> {
    crate::vec::load();
    let conn = Connection::open(db).with_context(|| format!("cannot open {}", db.display()))?;
    // The vector scan reads the whole table; a mapping avoids a copy per page.
    let _ = conn.pragma_update(None, "mmap_size", 3_000_000_000_i64);
    ensure_indexes(&conn)?;
    let result = match files.read {
        Some(path) => {
            let blob = std::fs::read(path)
                .with_context(|| format!("cannot read query vector {}", path.display()))?;
            let values: Vec<f32> = blob
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect();
            if values.len() != template_of(&conn).dim() {
                bail!(
                    "{} holds {} values; this index needs {}",
                    path.display(),
                    values.len(),
                    template_of(&conn).dim()
                );
            }
            search_with_vector(&conn, query, &values, k, show, opts)?
        }
        None => {
            let client = Client::new(base_url, model)?;
            search_with_options(&conn, &client, query, k, show, opts)?
        }
    };
    if let Some(path) = files.write {
        std::fs::write(path, crate::vec::vector_blob(&result.query_vector))
            .with_context(|| format!("cannot write query vector {}", path.display()))?;
    }

    let query_vector = result.query_vector.clone();
    let expr = result.expr.clone();

    say!(info, "query: {query}\n");
    for filter in &result.filter {
        say!(
            info,
            "filter: {} ({} documents)",
            filter.label,
            filter.documents
        );
    }
    if result.fused.is_empty() && !result.filter.is_empty() {
        let labels: Vec<&str> = result
            .filter
            .iter()
            .map(|filter| filter.label.as_str())
            .collect();
        say!(
            info,
            "nothing matches {}: no document holds every filter term",
            labels.join(", ")
        );
    }
    let vector_label = format!("Vector only ({} dims)", template_of(&conn).dim());
    for (label, list) in [
        ("BM25 only (trigram, passages)", &result.bm25),
        (vector_label.as_str(), &result.vector),
        ("Fused (RRF)", &result.fused),
    ] {
        say!(info, "{label}");
        for (rank, passage) in list.iter().enumerate() {
            let score = if label == "BM25 only (trigram, passages)" {
                bm25_of(&conn, &expr, passage.id)?.map(|score| format!(" · bm25 {score:.2}"))
            } else if label == vector_label {
                cosine_of(&conn, &query_vector, passage.id)?
                    .map(|score| format!(" · cos {score:.3}"))
            } else {
                None
            };
            say!(
                info,
                " {:>2}. {}{}",
                rank + 1,
                provenance(passage),
                score.unwrap_or_default()
            );
            say!(info, "     {}", quote(&passage.body, 150));
            if let Some(context) = result.context.get(&passage.id) {
                let block = context_block(context, passage.ordinal);
                if block.chars().count() > 150 {
                    say!(info, "     context: {}", quote(&block, 900));
                }
            }
        }
        say!(info,);
    }
    if result.filter.is_empty() {
        print_image_text(db, query, show)?;
    } else {
        // The image text lives in images.db, which has no document key to
        // filter on. A list it cannot narrow would contradict the filter.
        say!(
            warn,
            "Image text only (OCR, trigram): skipped, the filter cannot reach images.db\n"
        );
    }

    say!(
        info,
        "duplicate document slots in the raw fused top 5: {}",
        result.duplicate_slots
    );
    if opts.history {
        say!(
            info,
            "versions: every version of each cluster, with the date of the newer one"
        );
    } else {
        say!(
            info,
            "versions: newest of each cluster; older matches replaced by a newer version: {}",
            result.hidden_versions
        );
    }
    if opts.recent {
        say!(
            info,
            "age decay: on, score × 8/(8 + years), so half at 8 years"
        );
    }
    if opts.timings {
        let t = result.timings;
        say!(
            info,
            "timings: embed {:.0} ms · filter {:.0} ms · vector {:.0} ms · bm25 {:.0} ms · \
             versions {:.0} ms · fuse {:.0} ms · rerank {:.0} ms · fetch {:.0} ms · total {:.0} ms",
            t.embed_ms,
            t.filter_ms,
            t.vector_ms,
            t.bm25_ms,
            t.versions_ms,
            t.fuse_ms,
            t.rerank_ms,
            t.fetch_ms,
            t.total_ms()
        );
    }
    Ok(())
}

pub struct Question {
    pub number: usize,
    pub query: String,
    pub meta: String,
}

pub fn parse_questions(text: &str) -> Vec<Question> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let Some((number, rest)) = trimmed.split_once(". ") else {
            continue;
        };
        let Ok(number) = number.parse::<usize>() else {
            continue;
        };
        let (query, meta) = match rest.split_once(" — ") {
            Some((query, meta)) => (query, meta),
            None => (rest, ""),
        };
        let query = query.trim();
        let query = query
            .strip_prefix('"')
            .and_then(|q| q.strip_suffix('"'))
            .unwrap_or(query);
        out.push(Question {
            number,
            query: query.to_string(),
            meta: meta.trim().to_string(),
        });
    }
    out
}

pub fn report(
    db: &Path,
    questions: &[Question],
    base_url: &str,
    model: &str,
    k: usize,
    show: usize,
    out: &Path,
) -> Result<()> {
    crate::vec::load();
    let conn = Connection::open(db).with_context(|| format!("cannot open {}", db.display()))?;
    let client = Client::new(base_url, model)?;

    let counts: (i64, i64) = (
        conn.query_row("SELECT count(*) FROM passages", [], |r| r.get(0))?,
        conn.query_row("SELECT count(DISTINCT doc_key) FROM documents", [], |r| {
            r.get(0)
        })?,
    );

    let mut text = String::new();
    text.push_str("# Phase 0 gate run\n\n");
    text.push_str(&format!(
        "Frozen questions: {} (from `gouchen-questions.md`, unchanged).\n\n",
        questions.len()
    ));
    text.push_str(&format!(
        "- Corpus: {} passages over {} documents, trigram FTS5 + sqlite-vec 768d, model `{}`\n",
        counts.0, counts.1, model
    ));
    text.push_str(&format!(
        "- Each list takes {k} candidates. Fusion is reciprocal rank fusion with k = {RRF_K:.0}, the setting chosen before this run and not tuned here.\n"
    ));
    text.push_str(
        "- Before the top list, each list keeps only its best passage per document, so overlapping chunks cannot take two slots.\n\
         - Quoted passages are raw text from the index. No model rewrote or summarised anything.\n\n",
    );

    let mut duplicate_total = 0usize;
    for question in questions {
        let result = search_with(&conn, &client, &question.query, k, show)?;
        duplicate_total += result.duplicate_slots;

        text.push_str(&format!(
            "## Q{}. {}\n\n*{}*\n\n",
            question.number, question.query, question.meta
        ));
        for (label, list) in [
            ("BM25", &result.bm25),
            ("Vector", &result.vector),
            ("Fused", &result.fused),
        ] {
            text.push_str(&format!("**{label}**\n\n"));
            if list.is_empty() {
                text.push_str("_no hits_\n\n");
                continue;
            }
            for (rank, passage) in list.iter().enumerate() {
                text.push_str(&format!(
                    "{}. {}\n\n   > {}\n\n",
                    rank + 1,
                    provenance(passage),
                    quote(&passage.body, 320)
                ));
            }
        }
        text.push_str(&format!(
            "Duplicate document slots in the unfused top 5: {}\n\n",
            result.duplicate_slots
        ));
        say!(info, "Q{} {} done", question.number, question.query);
    }

    text.push_str(&format!(
        "\nDedupe freed {} slots across the {} questions.\n",
        duplicate_total,
        questions.len()
    ));

    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(out, &text).with_context(|| format!("cannot write {}", out.display()))?;
    say!(
        info,
        "wrote {} ({} questions, dedupe freed {} slots)",
        out.display(),
        questions.len(),
        duplicate_total
    );
    Ok(())
}

#[derive(Debug, Clone)]
pub struct Target {
    pub number: usize,
    pub doc_key: String,
    pub ordinal: i64,
    /// "cross" for the other-language query, "same" for the paraphrase.
    pub kind: String,
    pub query: String,
}

/// Tab-separated: number, doc_key, ordinal (0-based), kind, query.
pub fn parse_targets(text: &str) -> Vec<Target> {
    let mut out = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() < 5 {
            continue;
        }
        let (Ok(number), Ok(ordinal)) = (fields[0].trim().parse(), fields[2].trim().parse()) else {
            continue;
        };
        out.push(Target {
            number,
            doc_key: fields[1].to_string(),
            ordinal,
            kind: fields[3].trim().to_string(),
            query: fields[4].trim().to_string(),
        });
    }
    out
}

/// Where the known item sits in one list. Both are 1-based.
#[derive(Debug, Clone, Copy, Default)]
pub struct Rank {
    pub passage: Option<usize>,
    pub document: Option<usize>,
}

fn rank_in(conn: &Connection, ids: &[i64], target: i64, doc: &str) -> Result<Rank> {
    let mut rank = Rank::default();
    let mut stmt = conn.prepare("SELECT doc_key FROM passages WHERE id = ?1")?;
    for (index, id) in ids.iter().enumerate() {
        if rank.passage.is_none() && *id == target {
            rank.passage = Some(index + 1);
        }
        if rank.document.is_none() {
            let owner: Option<String> = stmt.query_row(params![id], |row| row.get(0)).ok();
            if owner.as_deref() == Some(doc) {
                rank.document = Some(index + 1);
            }
        }
        if rank.passage.is_some() && rank.document.is_some() {
            break;
        }
    }
    Ok(rank)
}

#[derive(Default, Clone, Copy)]
struct Tally {
    n: usize,
    hit5: usize,
    hit10: usize,
    reciprocal: f64,
    doc_hit5: usize,
    doc_hit10: usize,
}

impl Tally {
    fn add(&mut self, rank: Rank) {
        self.n += 1;
        if let Some(position) = rank.passage {
            if position <= 5 {
                self.hit5 += 1;
            }
            if position <= 10 {
                self.hit10 += 1;
            }
            self.reciprocal += 1.0 / position as f64;
        }
        if let Some(position) = rank.document {
            if position <= 5 {
                self.doc_hit5 += 1;
            }
            if position <= 10 {
                self.doc_hit10 += 1;
            }
        }
    }

    fn row(&self, label: &str) -> String {
        let n = self.n.max(1) as f64;
        format!(
            "| {label} | {} | {:.0}% | {:.0}% | {:.3} | {:.0}% | {:.0}% |\n",
            self.n,
            100.0 * self.hit5 as f64 / n,
            100.0 * self.hit10 as f64 / n,
            self.reciprocal / n,
            100.0 * self.doc_hit5 as f64 / n,
            100.0 * self.doc_hit10 as f64 / n
        )
    }
}

fn show_rank(rank: Option<usize>) -> String {
    match rank {
        Some(position) => position.to_string(),
        None => "—".to_string(),
    }
}

struct Found {
    number: usize,
    kind: String,
    query: String,
    bm25: Rank,
    vector: Rank,
    fused: Rank,
}

/// Known-item recall: start from a passage in the index and rank it for two
/// queries. Dedupe is off here, because dropping a document's second-best chunk
/// would hide the target passage for reasons that are not ranking.
pub fn recall(
    db: &Path,
    targets: &[Target],
    base_url: &str,
    model: &str,
    k: usize,
    out: &Path,
) -> Result<()> {
    crate::vec::load();
    let conn = Connection::open(db).with_context(|| format!("cannot open {}", db.display()))?;
    let client = Client::new(base_url, model)?;

    let mut found: Vec<Found> = Vec::new();
    for target in targets {
        let passage = fetch_by_ordinal(&conn, &target.doc_key, target.ordinal)?
            .with_context(|| format!("no passage {} in {}", target.ordinal, target.doc_key))?;
        let (vectors, _) = client.embed(&[prompt_for(&conn, &target.query)])?;
        let blob = crate::vec::vector_blob(&vectors[0]);
        let vector_ids = nearest(&conn, &blob, k)?;
        let expr = fts_query(&target.query);
        let bm25_ids = if expr.is_empty() {
            Vec::new()
        } else {
            bm25(&conn, &expr, k).unwrap_or_else(|e| {
                say!(warn, "BM25 query failed: {e}");
                Vec::new()
            })
        };
        let fused_ids = rrf(&[&bm25_ids, &vector_ids]);
        found.push(Found {
            number: target.number,
            kind: target.kind.clone(),
            query: target.query.clone(),
            bm25: rank_in(&conn, &bm25_ids, passage.id, &target.doc_key)?,
            vector: rank_in(&conn, &vector_ids, passage.id, &target.doc_key)?,
            fused: rank_in(&conn, &fused_ids, passage.id, &target.doc_key)?,
        });
        say!(info, "T{} {} done", target.number, target.kind);
    }

    let mut cross = [Tally::default(); 3];
    let mut same = [Tally::default(); 3];
    for item in &found {
        let bucket = if item.kind == "cross" {
            &mut cross
        } else {
            &mut same
        };
        bucket[0].add(item.bm25);
        bucket[1].add(item.vector);
        bucket[2].add(item.fused);
    }

    let mut text = String::new();
    text.push_str("| list | queries | Recall@5 | Recall@10 | MRR | document in top 5 | document in top 10 |\n");
    text.push_str("| --- | --- | --- | --- | --- | --- | --- |\n");
    for (i, label) in ["BM25", "Vector", "Fused"].iter().enumerate() {
        text.push_str(&cross[i].row(label));
    }
    text.push('\n');
    for (i, label) in ["BM25", "Vector", "Fused"].iter().enumerate() {
        text.push_str(&same[i].row(label));
    }

    let mut detail = String::new();
    let mut current = 0usize;
    for item in &found {
        if item.number != current {
            current = item.number;
            let first = &targets.iter().find(|t| t.number == current).unwrap();
            let passage = fetch_by_ordinal(&conn, &first.doc_key, first.ordinal)?;
            detail.push_str(&format!(
                "\n### T{}. {}\n\n",
                current,
                passage.as_ref().map(provenance).unwrap_or_default()
            ));
            if let Some(p) = &passage {
                detail.push_str(&format!("\n> {}\n\n", quote(&p.body, 420)));
            }
        }
        detail.push_str(&format!(
            "**{}** `{}` → BM25 {}, Vector {}, Fused {} (document: {}, {}, {})\n\n",
            item.kind,
            item.query,
            show_rank(item.bm25.passage),
            show_rank(item.vector.passage),
            show_rank(item.fused.passage),
            show_rank(item.bm25.document),
            show_rank(item.vector.document),
            show_rank(item.fused.document)
        ));
    }

    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(out, format!("{text}{detail}"))
        .with_context(|| format!("cannot write {}", out.display()))?;
    say!(
        info,
        "wrote {} ({} queries over {} targets)",
        out.display(),
        found.len(),
        found.iter().map(|f| f.number).max().unwrap_or(0)
    );
    Ok(())
}

fn fetch_by_ordinal(conn: &Connection, doc_key: &str, ordinal: i64) -> Result<Option<Passage>> {
    let id: Option<i64> = conn
        .query_row(
            "SELECT id FROM passages WHERE doc_key = ?1 AND ordinal = ?2",
            params![doc_key, ordinal],
            |row| row.get(0),
        )
        .optional()?;
    match id {
        Some(id) => fetch(conn, id),
        None => Ok(None),
    }
}

fn bm25_scored(conn: &Connection, expr: &str, k: usize) -> Result<Vec<(i64, f64)>> {
    let mut stmt = conn.prepare(
        "SELECT rowid, rank FROM passages_fts WHERE passages_fts MATCH ?1 ORDER BY rank LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![expr, k as i64], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?))
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

fn nearest_scored(conn: &Connection, blob: &[u8], k: usize) -> Result<Vec<(i64, f64)>> {
    let mut stmt = conn.prepare(
        "SELECT rowid, distance FROM passage_vec WHERE embedding MATCH ?1 AND k = ?2 ORDER BY distance",
    )?;
    let rows = stmt.query_map(params![blob, k as i64], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?))
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

fn weighted_rrf(keyword: &[(i64, f64)], vector: &[(i64, f64)], wv: f64, wk: f64) -> Vec<i64> {
    let mut scores: HashMap<i64, f64> = HashMap::new();
    for (rank, (id, _)) in vector.iter().enumerate() {
        *scores.entry(*id).or_default() += wv / (RRF_K + (rank + 1) as f64);
    }
    for (rank, (id, _)) in keyword.iter().enumerate() {
        *scores.entry(*id).or_default() += wk / (RRF_K + (rank + 1) as f64);
    }
    let mut fused: Vec<(i64, f64)> = scores.into_iter().collect();
    fused.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(Ordering::Equal)
            .then(a.0.cmp(&b.0))
    });
    fused.into_iter().map(|(id, _)| id).collect()
}

/// A keyword hit counts as a real match only when it is rare in its own units:
/// the query appears in the hit as written, or its longest word appears as a
/// whole word and that word sits in no more than RARE_DF passages of the corpus.
const RARE_DF: i64 = 100;

fn gate(conn: &Connection, query: &str, top: Option<&Passage>) -> Result<Option<String>> {
    let Some(top) = top else {
        return Ok(None);
    };
    let normalize = |text: &str| {
        text.to_lowercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let wanted = normalize(query);
    let body = normalize(&format!("{} {}", top.title, top.body));
    if !wanted.is_empty() && body.contains(&wanted) {
        return Ok(Some("phrase".to_string()));
    }
    let Some(word) = query.split_whitespace().max_by_key(|t| t.chars().count()) else {
        return Ok(None);
    };
    if word.chars().count() < 4 {
        return Ok(None);
    }
    let word = word.to_lowercase();
    let present = body
        .split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '-' | '/' | '.' | ':')))
        .any(|w| w == word);
    if !present {
        return Ok(None);
    }
    let df: i64 = conn
        .query_row(
            "SELECT count(*) FROM passages_fts WHERE passages_fts MATCH ?1",
            params![format!("\"{}\"", word.replace('"', ""))],
            |row| row.get(0),
        )
        .unwrap_or(i64::MAX);
    if df <= RARE_DF {
        Ok(Some(format!("rare word {word}, {df} passages")))
    } else {
        Ok(None)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    VectorOnly,
    Gated,
    RrfTwoToOne,
    RrfFourToOne,
    KeywordFirst,
}

impl Policy {
    pub const ALL: [Policy; 5] = [
        Policy::VectorOnly,
        Policy::Gated,
        Policy::RrfTwoToOne,
        Policy::RrfFourToOne,
        Policy::KeywordFirst,
    ];

    fn label(self) -> &'static str {
        match self {
            Policy::VectorOnly => "1. Vector only",
            Policy::Gated => "2. Score gate: vector list, BM25 fused in only when the gate fires",
            Policy::RrfTwoToOne => "3a. Weighted RRF 2:1 (vector : keyword)",
            Policy::RrfFourToOne => "3b. Weighted RRF 4:1 (vector : keyword)",
            Policy::KeywordFirst => "4. Keyword first when the gate fires, else vector",
        }
    }

    fn rank_list(self, keyword: &[(i64, f64)], vector: &[(i64, f64)], fired: bool) -> Vec<i64> {
        let ids = |list: &[(i64, f64)]| list.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        match self {
            Policy::VectorOnly => ids(vector),
            Policy::Gated => {
                if fired {
                    weighted_rrf(keyword, vector, 1.0, 1.0)
                } else {
                    ids(vector)
                }
            }
            Policy::RrfTwoToOne => weighted_rrf(keyword, vector, 2.0, 1.0),
            Policy::RrfFourToOne => weighted_rrf(keyword, vector, 4.0, 1.0),
            Policy::KeywordFirst => {
                if fired {
                    ids(keyword)
                } else {
                    ids(vector)
                }
            }
        }
    }
}

pub struct Identifier {
    pub query: String,
    pub doc_key: String,
}

pub fn parse_identifiers(text: &str) -> Vec<Identifier> {
    let mut out = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() < 2 {
            continue;
        }
        out.push(Identifier {
            query: fields[0].trim().to_string(),
            doc_key: fields[1].trim().to_string(),
        });
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub fn policies(
    db: &Path,
    targets: &[Target],
    identifiers: &[Identifier],
    base_url: &str,
    model: &str,
    k: usize,
    out: &Path,
) -> Result<()> {
    crate::vec::load();
    let conn = Connection::open(db).with_context(|| format!("cannot open {}", db.display()))?;
    let client = Client::new(base_url, model)?;

    let mut cross = [Tally::default(); 5];
    let mut same = [Tally::default(); 5];
    let mut fired_total = 0usize;
    let mut gp: Vec<String> = Vec::new();

    for target in targets {
        let passage = fetch_by_ordinal(&conn, &target.doc_key, target.ordinal)?
            .with_context(|| format!("no passage {} in {}", target.ordinal, target.doc_key))?;
        let (vectors, _) = client.embed(&[prompt_for(&conn, &target.query)])?;
        let blob = crate::vec::vector_blob(&vectors[0]);
        let vector = nearest_scored(&conn, &blob, k)?;
        let expr = fts_query(&target.query);
        let keyword = if expr.is_empty() {
            Vec::new()
        } else {
            bm25_scored(&conn, &expr, k).unwrap_or_default()
        };
        let top = match keyword.first() {
            Some((id, _)) => fetch(&conn, *id)?,
            None => None,
        };
        let reason = gate(&conn, &target.query, top.as_ref())?;
        let fired = reason.is_some();
        if fired {
            fired_total += 1;
        }

        let mut cells = Vec::new();
        for policy in Policy::ALL {
            let list = policy.rank_list(&keyword, &vector, fired);
            let rank = rank_in(&conn, &list, passage.id, &target.doc_key)?;
            let bucket = if target.kind == "cross" {
                &mut cross
            } else {
                &mut same
            };
            bucket[Policy::ALL.iter().position(|p| *p == policy).unwrap()].add(rank);
            cells.push(show_rank(rank.passage));
        }
        gp.push(format!(
            "| T{} {} | `{}` | {} | {} |\n",
            target.number,
            target.kind,
            target.query,
            if fired {
                reason.clone().unwrap_or_default()
            } else {
                "not fired".to_string()
            },
            cells.join(" | ")
        ));
        say!(info, "T{} {} done", target.number, target.kind);
    }

    let mut gid = Vec::new();
    let mut first: [usize; 5] = [0; 5];
    let mut in_list: [usize; 5] = [0; 5];
    for ident in identifiers {
        let (vectors, _) = client.embed(&[prompt_for(&conn, &ident.query)])?;
        let blob = crate::vec::vector_blob(&vectors[0]);
        let vector = nearest_scored(&conn, &blob, k)?;
        let expr = fts_query(&ident.query);
        let keyword = if expr.is_empty() {
            Vec::new()
        } else {
            bm25_scored(&conn, &expr, k).unwrap_or_default()
        };
        let top = match keyword.first() {
            Some((id, _)) => fetch(&conn, *id)?,
            None => None,
        };
        let reason = gate(&conn, &ident.query, top.as_ref())?;
        let fired = reason.is_some();
        let target_id: Option<i64> = conn
            .query_row(
                "SELECT id FROM passages WHERE doc_key = ?1 ORDER BY ordinal LIMIT 1",
                params![ident.doc_key],
                |row| row.get(0),
            )
            .optional()?;
        let mut cells = Vec::new();
        for (index, policy) in Policy::ALL.iter().enumerate() {
            let list = policy.rank_list(&keyword, &vector, fired);
            let rank = match target_id {
                Some(id) => rank_in(&conn, &list, id, &ident.doc_key)?,
                None => Rank::default(),
            };
            if rank.document == Some(1) {
                first[index] += 1;
            }
            if rank.document.is_some() {
                in_list[index] += 1;
            }
            cells.push(show_rank(rank.document));
        }
        gid.push(format!(
            "| `{}` | {} | {} |\n",
            ident.query,
            if fired {
                reason.clone().unwrap_or_default()
            } else {
                "not fired".to_string()
            },
            cells.join(" | ")
        ));
        say!(info, "identifier {} done", ident.query);
    }

    let header = |title: &str, tallies: &[Tally; 5]| {
        let mut s = format!("## {title}\n\n| policy | queries | Recall@5 | Recall@10 | MRR | doc in top 5 | doc in top 10 |\n| --- | --- | --- | --- | --- | --- | --- |\n");
        for (index, policy) in Policy::ALL.iter().enumerate() {
            s.push_str(&tallies[index].row(policy.label()));
        }
        s.push('\n');
        s
    };

    let mut text = String::new();
    text.push_str(&header("Cross-language queries", &cross));
    text.push_str(&header("Same-language paraphrase", &same));
    text.push_str(&format!(
        "Gate fired on {fired_total} of {} queries.\n\n",
        targets.len()
    ));
    text.push_str(
        "## Identifier lookups: is the right document first?\n\n| policy | first place | document in the 50 candidates |\n| --- | --- | --- |\n",
    );
    for (index, policy) in Policy::ALL.iter().enumerate() {
        text.push_str(&format!(
            "| {} | {} of {} | {} of {} |\n",
            policy.label(),
            first[index],
            identifiers.len(),
            in_list[index],
            identifiers.len()
        ));
    }
    text.push_str(&format!(
        "\n### Per identifier\n\n| query | gate | {} |\n| --- | --- | {} |\n",
        Policy::ALL
            .iter()
            .map(|p| p.label())
            .collect::<Vec<_>>()
            .join(" | "),
        Policy::ALL
            .iter()
            .map(|_| "---")
            .collect::<Vec<_>>()
            .join(" | ")
    ));
    for row in &gid {
        text.push_str(row);
    }
    text.push_str(&format!(
        "\n### Per query: rank of the target passage\n\n| query | gate | {} |\n| --- | --- | {} |\n",
        Policy::ALL
            .iter()
            .map(|p| p.label())
            .collect::<Vec<_>>()
            .join(" | "),
        Policy::ALL.iter().map(|_| "---").collect::<Vec<_>>().join(" | ")
    ));
    for row in &gp {
        text.push_str(row);
    }

    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(out, text).with_context(|| format!("cannot write {}", out.display()))?;
    say!(info, "wrote {}", out.display());
    Ok(())
}

/// Cross-encoder reranking over a candidate list, through the rerank endpoint
/// of a second llama-server. One request holds up to `batch` query/passage pairs.
pub struct RerankClient {
    base: String,
    path: &'static str,
    model: String,
    http: reqwest::blocking::Client,
}

#[derive(Deserialize)]
struct RerankResponse {
    results: Vec<RerankItem>,
}

#[derive(Deserialize)]
struct RerankItem {
    index: usize,
    #[serde(alias = "score")]
    relevance_score: f64,
}

impl RerankClient {
    pub fn new(base_url: &str, model: &str) -> Result<Self> {
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(600))
            .build()
            .context("cannot build the HTTP client")?;
        let base = base_url.trim_end_matches('/').to_string();
        let mut client = Self {
            base: base.clone(),
            path: "/v1/rerank",
            model: model.to_string(),
            http,
        };
        // The route moved between builds, so ask with one short pair first.
        let probe = vec!["probe".to_string()];
        if client.post(&probe, "probe").is_ok() {
            return Ok(client);
        }
        client.path = "/rerank";
        match client.post(&probe, "probe") {
            Ok(_) => Ok(client),
            Err(e) => bail!("no rerank endpoint at {base} (/v1/rerank or /rerank): {e}"),
        }
    }

    pub fn route(&self) -> String {
        format!("{}{}", self.base, self.path)
    }

    fn post(&self, documents: &[String], query: &str) -> Result<Vec<f64>> {
        let url = self.route();
        let body = serde_json::json!({
            "model": self.model,
            "query": query,
            "documents": documents,
        });
        let response = self
            .http
            .post(&url)
            .json(&body)
            .send()
            .with_context(|| format!("cannot call {url}. Is the rerank server running?"))?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().unwrap_or_default();
            bail!("{url} returned {status}: {}", text.trim());
        }
        let parsed: RerankResponse = response.json().context("unexpected rerank JSON")?;
        let mut scores = vec![f64::NEG_INFINITY; documents.len()];
        for item in parsed.results {
            if item.index < scores.len() {
                scores[item.index] = item.relevance_score;
            }
        }
        if scores.contains(&f64::NEG_INFINITY) {
            bail!(
                "{url} scored {} of {} documents",
                scores.iter().filter(|s| **s != f64::NEG_INFINITY).count(),
                documents.len()
            );
        }
        Ok(scores)
    }

    /// Scores every candidate; the result is in the input order.
    fn scores(&self, query: &str, documents: &[String], batch: usize) -> Result<Vec<f64>> {
        let mut out = Vec::with_capacity(documents.len());
        for chunk in documents.chunks(batch.max(1)) {
            out.extend(self.post(chunk, query)?);
        }
        Ok(out)
    }
}

pub struct RerankSettings {
    pub base_url: String,
    pub model: String,
    pub rerank_url: String,
    pub rerank_model: String,
    pub rerank_path: std::path::PathBuf,
    pub k: usize,
    pub batch: usize,
}

/// What the cross-encoder sees: the title, then the passage text.
fn passage_text(passage: &Passage) -> String {
    format!("{}\n\n{}", passage.title.trim(), passage.body.trim())
}

/// New order for one candidate list, and the wall clock the calls took.
fn reranked_order(
    conn: &Connection,
    client: &RerankClient,
    query: &str,
    ids: &[i64],
    batch: usize,
) -> Result<(Vec<i64>, f64)> {
    let started = Instant::now();
    let mut passages = Vec::new();
    for id in ids {
        if let Some(passage) = fetch(conn, *id)? {
            passages.push(passage);
        }
    }
    let documents: Vec<String> = passages.iter().map(passage_text).collect();
    let scores = client.scores(query, &documents, batch)?;
    let mut order: Vec<usize> = (0..passages.len()).collect();
    order.sort_by(|a, b| {
        scores[*b]
            .partial_cmp(&scores[*a])
            .unwrap_or(Ordering::Equal)
            .then(a.cmp(b))
    });
    let ids = order.into_iter().map(|i| passages[i].id).collect();
    Ok((ids, started.elapsed().as_secs_f64() * 1000.0))
}

fn ms_stats(values: &[f64]) -> (f64, f64, f64) {
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    let pick = |p: f64| {
        if sorted.is_empty() {
            0.0
        } else {
            sorted[(((sorted.len() - 1) as f64 * p).round() as usize).min(sorted.len() - 1)]
        }
    };
    let mean = if sorted.is_empty() {
        0.0
    } else {
        sorted.iter().sum::<f64>() / sorted.len() as f64
    };
    (mean, pick(0.5), pick(0.95))
}

pub fn rerank(
    db: &Path,
    targets: &[Target],
    identifiers: &[Identifier],
    settings: &RerankSettings,
    out: &Path,
) -> Result<()> {
    crate::vec::load();
    let conn = Connection::open(db).with_context(|| format!("cannot open {}", db.display()))?;
    let client = Client::new(&settings.base_url, &settings.model)?;
    let reranker = RerankClient::new(&settings.rerank_url, &settings.rerank_model)?;
    let k = settings.k;

    // Column order: vector as given, vector reranked, keyword first as given,
    // keyword first reranked.
    let mut cross = [Tally::default(); 4];
    let mut same = [Tally::default(); 4];
    let mut vector_ms: Vec<f64> = Vec::new();
    let mut keyword_ms: Vec<f64> = Vec::new();
    let mut rows: Vec<String> = Vec::new();
    let mut fired_total = 0usize;

    for target in targets {
        let passage = fetch_by_ordinal(&conn, &target.doc_key, target.ordinal)?
            .with_context(|| format!("no passage {} in {}", target.ordinal, target.doc_key))?;
        let (vectors, _) = client.embed(&[prompt_for(&conn, &target.query)])?;
        let blob = crate::vec::vector_blob(&vectors[0]);
        let vector = nearest_scored(&conn, &blob, k)?;
        let expr = fts_query(&target.query);
        let keyword = if expr.is_empty() {
            Vec::new()
        } else {
            bm25_scored(&conn, &expr, k).unwrap_or_default()
        };
        let top = match keyword.first() {
            Some((id, _)) => fetch(&conn, *id)?,
            None => None,
        };
        let fired = gate(&conn, &target.query, top.as_ref())?.is_some();
        if fired {
            fired_total += 1;
        }

        let vector_ids: Vec<i64> = vector.iter().map(|(id, _)| *id).collect();
        let keyword_first = Policy::KeywordFirst.rank_list(&keyword, &vector, fired);

        let (vector_reranked, vector_clock) =
            reranked_order(&conn, &reranker, &target.query, &vector_ids, settings.batch)?;
        let (keyword_reranked, keyword_clock) = if keyword_first == vector_ids {
            (vector_reranked.clone(), vector_clock)
        } else {
            reranked_order(
                &conn,
                &reranker,
                &target.query,
                &keyword_first,
                settings.batch,
            )?
        };
        vector_ms.push(vector_clock);
        keyword_ms.push(keyword_clock);

        let ranks = [
            rank_in(&conn, &vector_ids, passage.id, &target.doc_key)?,
            rank_in(&conn, &vector_reranked, passage.id, &target.doc_key)?,
            rank_in(&conn, &keyword_first, passage.id, &target.doc_key)?,
            rank_in(&conn, &keyword_reranked, passage.id, &target.doc_key)?,
        ];
        let bucket = if target.kind == "cross" {
            &mut cross
        } else {
            &mut same
        };
        for (index, rank) in ranks.iter().enumerate() {
            bucket[index].add(*rank);
        }
        rows.push(format!(
            "| T{} {} | `{}` | {} | {} | {} | {} |\n",
            target.number,
            target.kind,
            target.query,
            show_rank(ranks[0].passage),
            show_rank(ranks[1].passage),
            show_rank(ranks[2].passage),
            show_rank(ranks[3].passage),
        ));
        say!(info, "T{} {} done", target.number, target.kind);
    }

    let mut gid: Vec<String> = Vec::new();
    let mut first: [usize; 4] = [0; 4];
    let mut in_list: [usize; 4] = [0; 4];
    for ident in identifiers {
        let (vectors, _) = client.embed(&[prompt_for(&conn, &ident.query)])?;
        let blob = crate::vec::vector_blob(&vectors[0]);
        let vector = nearest_scored(&conn, &blob, k)?;
        let expr = fts_query(&ident.query);
        let keyword = if expr.is_empty() {
            Vec::new()
        } else {
            bm25_scored(&conn, &expr, k).unwrap_or_default()
        };
        let top = match keyword.first() {
            Some((id, _)) => fetch(&conn, *id)?,
            None => None,
        };
        let fired = gate(&conn, &ident.query, top.as_ref())?.is_some();
        let vector_ids: Vec<i64> = vector.iter().map(|(id, _)| *id).collect();
        let keyword_first = Policy::KeywordFirst.rank_list(&keyword, &vector, fired);
        let (vector_reranked, _) =
            reranked_order(&conn, &reranker, &ident.query, &vector_ids, settings.batch)?;
        let (keyword_reranked, _) = if keyword_first == vector_ids {
            (vector_reranked.clone(), 0.0)
        } else {
            reranked_order(
                &conn,
                &reranker,
                &ident.query,
                &keyword_first,
                settings.batch,
            )?
        };

        let target_id: Option<i64> = conn
            .query_row(
                "SELECT id FROM passages WHERE doc_key = ?1 ORDER BY ordinal LIMIT 1",
                params![ident.doc_key],
                |row| row.get(0),
            )
            .optional()?;
        let mut cells = Vec::new();
        for (index, list) in [
            vector_ids.as_slice(),
            vector_reranked.as_slice(),
            keyword_first.as_slice(),
            keyword_reranked.as_slice(),
        ]
        .iter()
        .enumerate()
        {
            let rank = match target_id {
                Some(id) => rank_in(&conn, list, id, &ident.doc_key)?,
                None => Rank::default(),
            };
            if rank.document == Some(1) {
                first[index] += 1;
            }
            if rank.document.is_some() {
                in_list[index] += 1;
            }
            cells.push(show_rank(rank.document));
        }
        gid.push(format!(
            "| `{}` | {} | {} | {} | {} |\n",
            ident.query, cells[0], cells[1], cells[2], cells[3]
        ));
        say!(info, "identifier {} done", ident.query);
    }

    let labels = [
        "1. Vector only (no rerank)",
        "2. Vector top 50, reranked",
        "3. Keyword first (no rerank)",
        "4. Keyword first top 50, reranked",
    ];
    let header = |title: &str, tallies: &[Tally; 4]| {
        let mut s = format!("### {title}\n\n| list | queries | Recall@5 | Recall@10 | MRR | doc in top 5 | doc in top 10 |\n| --- | --- | --- | --- | --- | --- | --- |\n");
        for (index, label) in labels.iter().enumerate() {
            s.push_str(&tallies[index].row(label));
        }
        s.push('\n');
        s
    };

    let (v_mean, v_p50, v_p95) = ms_stats(&vector_ms);
    let (k_mean, k_p50, k_p95) = ms_stats(&keyword_ms);
    let size_mb = std::fs::metadata(&settings.rerank_path)
        .map(|m| m.len() as f64 / (1024.0 * 1024.0))
        .unwrap_or(0.0);

    let mut text = String::new();
    text.push_str(&header("Cross-language queries", &cross));
    text.push_str(&header("Same-language paraphrase", &same));
    text.push_str(&format!(
        "Gate fired on {fired_total} of {} queries.\n\n",
        targets.len()
    ));
    text.push_str("### Identifier lookups: is the right document first?\n\n| list | first place | document in the 50 candidates |\n| --- | --- | --- |\n");
    for (index, label) in labels.iter().enumerate() {
        text.push_str(&format!(
            "| {label} | {} of {} | {} of {} |\n",
            first[index],
            identifiers.len(),
            in_list[index],
            identifiers.len()
        ));
    }
    text.push_str("\n### Per identifier\n\n| query | 1. Vector only | 2. Vector reranked | 3. Keyword first | 4. Keyword first reranked |\n| --- | --- | --- | --- | --- |\n");
    for row in &gid {
        text.push_str(row);
    }
    text.push_str(&format!(
        "\n## Cost\n\n- Reranker: `{}`, {} MB on disk, endpoint `{}`.\n- {} query/passage pairs per request.\n\n| rerank of 50 candidates | mean | p50 | p95 |\n| --- | --- | --- | --- |\n| vector list, {} queries | {v_mean:.0} ms | {v_p50:.0} ms | {v_p95:.0} ms |\n| keyword-first list, {} queries | {k_mean:.0} ms | {k_p50:.0} ms | {k_p95:.0} ms |\n\n## Appendix: rank of the target passage\n\n| query | 1. Vector only | 2. Vector reranked | 3. Keyword first | 4. Keyword first reranked |\n| --- | --- | --- | --- | --- |\n",
        settings.rerank_model,
        size_mb.round() as i64,
        reranker.route(),
        settings.batch,
        vector_ms.len(),
        keyword_ms.len()
    ));
    for row in &rows {
        text.push_str(row);
    }

    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(out, text).with_context(|| format!("cannot write {}", out.display()))?;
    say!(info, "wrote {}", out.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_targets_reads_tabs() {
        let text = "1\tjc:abc\t2\tcross\tun cerro escarpado\n2\tjc:abc\t2\tsame\t山不高但陡\n";
        let targets = parse_targets(text);
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].doc_key, "jc:abc");
        assert_eq!(targets[0].ordinal, 2);
        assert_eq!(targets[0].kind, "cross");
        assert_eq!(targets[1].query, "山不高但陡");
    }

    /// A year filter is satisfied by the structured date **or** by the year in
    /// the text: a `low` 2024 date must not hide the 2026 in the body, and a
    /// document with no metadata row must not be hidden either.
    #[test]
    fn a_low_date_does_not_hide_the_year_in_the_text() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE documents (doc_key TEXT PRIMARY KEY, source TEXT NOT NULL,
                 external_id TEXT NOT NULL, title TEXT NOT NULL, body TEXT NOT NULL,
                 created TEXT, updated TEXT);
             CREATE TABLE passages (id INTEGER PRIMARY KEY, doc_key TEXT NOT NULL,
                 ordinal INTEGER NOT NULL, body TEXT NOT NULL);",
        )
        .unwrap();
        crate::meta::ensure(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO documents VALUES ('a', 'folder:inbox', 'a.pdf', '2024 note',
                 'water 2026 charges', NULL, NULL);
             INSERT INTO documents VALUES ('b', 'folder:inbox', 'b.pdf', 'other',
                 'no year here at all', NULL, NULL);
             INSERT INTO documents VALUES ('c', 'folder:inbox', 'c.pdf', 'no metadata',
                 'the statement for 2026', NULL, NULL);
             INSERT INTO passages VALUES (1, 'a', 1, 'water 2026 charges');
             INSERT INTO passages VALUES (2, 'b', 1, 'no year here at all');
             INSERT INTO passages VALUES (3, 'c', 1, 'the statement for 2026');",
        )
        .unwrap();
        // A wrong, `low` date of 2024, and 2026 in the text.
        conn.execute(
            "INSERT INTO document_meta (doc_key, title, doc_date, date_source, date_confidence,
                 doc_kind, kind_source, kind_confidence, language, parties, amounts, refs, built)
             VALUES ('a', '2024 note', '2024-05', 'filename', 'low', 'bill', 'text', 'high',
                 'en', '[]', '[]', '[]', '2026-12-12')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO document_year (year, doc_key) VALUES (2026, 'a')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO document_meta (doc_key, title, doc_date, date_source, date_confidence,
                 doc_kind, kind_source, kind_confidence, language, parties, amounts, refs, built)
             VALUES ('b', 'other', '2024-05', 'filename', 'low', 'other', 'none', 'low',
                 'en', '[]', '[]', '[]', '2026-12-12')",
            [],
        )
        .unwrap();

        let parsed = parse::parse("2026", parse::Date::today());
        let (ids, _) = filter_passages(&conn, &parsed.filters).unwrap();
        let keys: Vec<String> = ids
            .iter()
            .map(|id| {
                conn.query_row("SELECT doc_key FROM passages WHERE id = ?1", [id], |row| {
                    row.get::<_, String>(0)
                })
                .unwrap()
            })
            .collect();
        assert!(
            keys.contains(&"a".to_string()),
            "the low 2024 date hid 2026: {keys:?}"
        );
        assert!(
            keys.contains(&"c".to_string()),
            "no metadata row hid it: {keys:?}"
        );
        assert!(
            !keys.contains(&"b".to_string()),
            "2024 is not 2026: {keys:?}"
        );
    }

    /// A filter's order is the documents' own dates, newest first, and a
    /// reference query puts the document that carries the number in its own
    /// name first: the day a file was indexed cannot tell two bills apart.
    /// Measured 2026-12-12 on `4021876`, which answered with an insurance
    /// statement that only mentions the number.
    #[test]
    fn a_filter_orders_by_document_date_and_reference_name() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE documents (doc_key TEXT PRIMARY KEY, source TEXT NOT NULL,
                 external_id TEXT NOT NULL, title TEXT NOT NULL, body TEXT NOT NULL,
                 created TEXT, updated TEXT);
             CREATE TABLE passages (id INTEGER PRIMARY KEY, doc_key TEXT NOT NULL,
                 ordinal INTEGER NOT NULL, body TEXT NOT NULL);",
        )
        .unwrap();
        crate::meta::ensure(&conn).unwrap();
        // Three documents of the same scan: one indexing day for all of them.
        conn.execute_batch(
            "INSERT INTO documents VALUES ('apr', 'folder:inbox',
                 'Metro Water_Bill_4021876-03_2026_Apr_09.pdf', 'Metro Water Bill April',
                 'Tax Invoice 4021876', '2026-12-11T22:02:07Z', '2026-12-11T22:02:07Z');
             INSERT INTO documents VALUES ('nov', 'folder:inbox',
                 'Metro Water_Bill_4021876-03_2026_Nov_09.pdf', 'Metro Water Bill November',
                 'Tax Invoice 4021876', '2026-12-11T22:02:07Z', '2026-12-11T22:02:07Z');
             INSERT INTO documents VALUES ('ins', 'folder:inbox',
                 '01-1842-0243628-46_Statement_2026-11-11.pdf', 'Statement of Accounts',
                 'Your accounts as at 11 November 2026, account 4021876',
                 '2026-12-11T22:02:07Z', '2026-12-11T22:02:07Z');
             INSERT INTO passages VALUES (1, 'apr', 0, 'Tax Invoice 4021876');
             INSERT INTO passages VALUES (2, 'nov', 0, 'Tax Invoice 4021876');
             INSERT INTO passages VALUES (3, 'ins', 0, 'Your accounts, account 4021876');",
        )
        .unwrap();
        for (doc_key, doc_date) in [
            ("apr", "2026-04-09"),
            ("nov", "2026-11-09"),
            ("ins", "2026-11-11"),
        ] {
            conn.execute(
                "INSERT INTO document_meta (doc_key, title, doc_date, date_source, date_confidence,
                     doc_kind, kind_source, kind_confidence, language, parties, amounts, refs, built)
                 VALUES (?1, ?2, ?3, 'filename', 'high', 'bill', 'text', 'high',
                     'en', '[]', '[]', '[]', '2026-12-12')",
                rusqlite::params![doc_key, doc_key, doc_date],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO document_year (year, doc_key) VALUES (2026, ?1)",
                [doc_key],
            )
            .unwrap();
        }

        let keys = |filters: &[parse::Filter]| {
            let (ids, _) = filter_passages(&conn, filters).unwrap();
            ids.iter()
                .map(|id| {
                    conn.query_row("SELECT doc_key FROM passages WHERE id = ?1", [id], |row| {
                        row.get::<_, String>(0)
                    })
                    .unwrap()
                })
                .collect::<Vec<String>>()
        };

        let by_date = parse::parse("2026", parse::Date::today());
        assert_eq!(keys(&by_date.filters), vec!["ins", "nov", "apr"]);

        let by_reference = parse::parse("4021876", parse::Date::today());
        assert_eq!(
            keys(&by_reference.filters),
            vec!["nov", "apr", "ins"],
            "the bills carry the number in their name; the statement only in the body"
        );
    }

    #[test]
    fn fts_query_splits_long_chinese_runs() {
        let expr = fts_query("极光是怎么形成的");
        assert!(expr.contains('"'), "terms should be quoted: {expr}");
        assert!(expr.contains(" OR "), "terms should be ORed: {expr}");
        assert_eq!(fts_query("a b"), "", "single characters are dropped");
    }

    #[test]
    fn parse_questions_reads_the_frozen_file() {
        let text = "1. 西区这边哪家店的二手 Z 24-200 便宜 — P/C2E, H, evidence: a listing\n\
                    2. \"Markie\" — X, M, the project note\n";
        let questions = parse_questions(text);
        assert_eq!(questions.len(), 2);
        assert_eq!(questions[0].number, 1);
        assert_eq!(questions[0].query, "西区这边哪家店的二手 Z 24-200 便宜");
        assert_eq!(questions[1].query, "Markie", "outer quotes are dropped");
        assert!(questions[1].meta.starts_with("X, M"));
    }
}
