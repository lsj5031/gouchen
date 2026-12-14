//! Phase 2 item 2: a fetched page becomes an article.
//!
//! One URL that you chose goes to a reader service, and what comes back is
//! stored as an article document (`source = web`) with its URL, fetch time, a
//! gzip raw capture in `blobs/` and one `content_versions` row naming the
//! extractor. The note that saved the page stays reachable through
//! `item_links`, and the article is found by the same search as any document.
//!
//! TinyFish is the primary reader: it renders the page in a browser and takes
//! up to 10 URLs in one call. Jina Reader is the fallback for a URL TinyFish
//! could not take because of a 429 or a 5xx. A 404, a login wall or a bot check
//! stays terminal and is never handed to the second provider.
//!
//! Nothing here decides on its own to fetch. `gc fetch` names one URL;
//! `gc fetch --queue N` takes the first N unresolved bookmarks.
//!
//! Network safety is the RSS one: `rss::check_url` refuses the target URL before
//! it is sent and the body is capped. Nothing here asks a site for the page
//! itself; the reader decides what it will fetch, and its answer is the record.

use anyhow::{bail, Context, Result};
use flate2::write::GzEncoder;
use flate2::Compression;
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read as _, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::phase0::embed::{self, Template};
use crate::phase0::text;
use crate::rss;

/// `documents.source` and `passages.source` for a fetched page.
pub const SOURCE: &str = "web";
/// `documents.markup`: text from the reader service, not HTML.
pub const MARKUP: &str = "reader-text";
/// The extractor named in `content_versions` per provider.
pub const EXTRACTOR_TINYFISH: &str = "tinyfish";
pub const EXTRACTOR_JINA: &str = "jina-reader";
pub const EXTRACTOR_VERSION: &str = "1";

/// The same cap the RSS source uses for one response.
const MAX_BODY_BYTES: usize = 5 * 1024 * 1024;
/// Below this many non-space characters a page is thin.
pub const MIN_CHARS: usize = 200;
/// The reason an item page is refused. A Hacker News text post links to its own
/// comment thread, which is never the article.
pub const ITEM_PAGE_REASON: &str = "Hacker News item page: a comment thread, not the article";

/// A Hacker News item page. The queue never takes one, and the fetch path
/// refuses it with the same reason.
pub fn is_item_page(url: &str) -> bool {
    text::host_of(url).eq_ignore_ascii_case("news.ycombinator.com")
}
/// At or above this many it is a full article; between the two it is a summary.
const FULL_CHARS: usize = 2000;
/// Attempts before a rate-limited URL becomes a terminal failure.
pub const MAX_ATTEMPTS: i64 = 4;
/// The shortest gap between two requests to one host.
const PER_HOST: Duration = Duration::from_secs(2);
/// The window a bucket counts in.
const WINDOW: i64 = 60;

pub const STATE_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS fetch_state (
    url         TEXT PRIMARY KEY,
    status      TEXT NOT NULL,
    reason      TEXT,
    attempts    INTEGER NOT NULL DEFAULT 0,
    retry_at    INTEGER,
    updated_at  TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS fetch_window (
    provider      TEXT PRIMARY KEY,
    window_start  INTEGER NOT NULL,
    issued        INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS fetch_host (
    host      TEXT PRIMARY KEY,
    last_at   INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS content_versions (
    doc_key           TEXT PRIMARY KEY,
    version           INTEGER NOT NULL,
    extractor         TEXT NOT NULL,
    extractor_version TEXT NOT NULL,
    quality           TEXT NOT NULL,
    source_url        TEXT NOT NULL,
    raw_hash          TEXT,
    raw_blob          TEXT,
    text_hash         TEXT NOT NULL,
    captured_at       TEXT NOT NULL,
    feed_chars        INTEGER,
    boilerplate_ratio REAL,
    raw_state         TEXT NOT NULL DEFAULT 'retained',
    released_at       TEXT,
    -- The URL of the walled page this text stands in for, when it is a copy
    -- from another site. Null for a page fetched from its own URL.
    substitute_for    TEXT
);
-- Bytes captured for a URL whose page was refused, so a retry can compare.
-- They are released as soon as `fetch_state` says the URL is terminal.
CREATE TABLE IF NOT EXISTS capture_holds (
    url         TEXT PRIMARY KEY,
    hash        TEXT NOT NULL,
    path        TEXT NOT NULL,
    bytes       INTEGER NOT NULL,
    captured_at TEXT NOT NULL,
    reason      TEXT,
    released_at TEXT
);
";

/// Add the two comparison columns to a `content_versions` table that predates
/// them. `CREATE TABLE IF NOT EXISTS` does nothing to an existing table.
pub fn migrate(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare("PRAGMA table_info(content_versions)")?;
    let names: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<_, _>>()?;
    for (name, kind) in [
        ("feed_chars", "INTEGER"),
        ("boilerplate_ratio", "REAL"),
        ("raw_state", "TEXT NOT NULL DEFAULT 'retained'"),
        ("released_at", "TEXT"),
        ("pages", "INTEGER"),
        ("ocr_pages", "INTEGER"),
        ("substitute_for", "TEXT"),
    ] {
        if !names.iter().any(|existing| existing == name) {
            conn.execute_batch(&format!(
                "ALTER TABLE content_versions ADD COLUMN {name} {kind}"
            ))?;
        }
    }
    Ok(())
}

pub(crate) fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn now_iso() -> String {
    chrono_like(now_unix())
}

pub(crate) fn chrono_like(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rest = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        (rest % 3600) / 60,
        rest % 60
    )
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

// ---------------------------------------------------------------- the reader

/// What a reader service returns for one page.
#[derive(Debug, Clone)]
pub struct Read {
    pub title: Option<String>,
    pub text: String,
    pub raw: Vec<u8>,
    pub final_url: String,
    /// The provider that produced this text.
    pub extractor: &'static str,
}

/// The provider answered 429. The queue uses the gap, then backs off itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimited {
    pub retry_after: Option<i64>,
}

impl std::fmt::Display for RateLimited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.retry_after {
            Some(secs) => write!(f, "rate limited by the reader service; retry after {secs}s"),
            None => write!(f, "rate limited by the reader service"),
        }
    }
}

impl std::error::Error for RateLimited {}

/// A per-URL failure from a provider. `retryable` is true for 429 and 5xx, and
/// only then is the URL handed to the fallback provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderError {
    pub status: Option<u16>,
    pub message: String,
    pub retryable: bool,
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.status {
            Some(status) => write!(f, "{}: {}", status, self.message),
            None => write!(f, "{}", self.message),
        }
    }
}

impl std::error::Error for ProviderError {}

impl ProviderError {
    /// Worth another try after a wait: the service is busy, not refusing.
    pub fn retryable(status: Option<u16>) -> bool {
        matches!(status, Some(429) | Some(500..=599))
    }

    /// Worth the second reader: the first service would not take the URL, or
    /// said it was refused. This is the reader's answer, not the page's, so the
    /// other reader gets one try before the URL is terminal.
    pub fn wants_fallback(status: Option<u16>) -> bool {
        matches!(
            status,
            Some(401) | Some(403) | Some(408) | Some(425) | Some(429) | Some(500..=599)
        )
    }
}

/// A reader service. TinyFish is the primary one, Jina the fallback. A third
/// provider is one more `impl Reader`; the queue does not change.
pub trait Reader {
    fn name(&self) -> &'static str;
    fn extractor(&self) -> &'static str;
    fn read(&self, url: &str) -> Result<Read>;

    /// Up to `max_urls()` URLs in one call. The default is one `read` each,
    /// which is all Jina can do.
    fn read_batch(&self, urls: &[String]) -> Vec<(String, Result<Read>)> {
        urls.iter()
            .map(|url| (url.clone(), self.read(url)))
            .collect()
    }

    fn max_urls(&self) -> usize {
        1
    }
}

// -------------------------------------------------------------------- Jina

pub struct Jina {
    client: reqwest::blocking::Client,
    key: Option<String>,
    base: String,
}

impl Jina {
    pub fn new(base: &str, key: Option<String>) -> Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(40))
            .redirect(reqwest::redirect::Policy::limited(3))
            .gzip(true)
            .user_agent("gouchen/0.1 (+local corpus reader)")
            .build()
            .context("cannot build the reader client")?;
        Ok(Self {
            client,
            key,
            base: base.trim_end_matches('/').to_string(),
        })
    }
}

impl Reader for Jina {
    fn name(&self) -> &'static str {
        "jina"
    }

    fn extractor(&self) -> &'static str {
        EXTRACTOR_JINA
    }

    fn read(&self, url: &str) -> Result<Read> {
        rss::check_url(url)?;
        let target = format!("{}/{}", self.base, url);
        let mut builder = self
            .client
            .get(&target)
            .header("Accept", "text/plain")
            .header("X-Return-Format", "markdown");
        if let Some(key) = &self.key {
            builder = builder.header("Authorization", format!("Bearer {key}"));
        }
        let response = builder
            .send()
            .with_context(|| format!("cannot reach the reader service for {url}"))?;
        let status = response.status().as_u16();
        if status == 429 {
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<i64>().ok())
                .filter(|secs| *secs > 0);
            return Err(anyhow::Error::new(RateLimited { retry_after }));
        }
        if !(200..300).contains(&status) {
            return Err(anyhow::Error::new(ProviderError {
                status: Some(status),
                message: format!("the reader service answered {status} for {url}"),
                retryable: ProviderError::retryable(Some(status)),
            }));
        }
        let final_url = response
            .headers()
            .get("x-final-url")
            .and_then(|value| value.to_str().ok())
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| url.to_string());
        let mut raw = Vec::new();
        response
            .take((MAX_BODY_BYTES + 1) as u64)
            .read_to_end(&mut raw)
            .with_context(|| format!("cannot read the reader response for {url}"))?;
        rss::check_size(raw.len())?;
        let body = String::from_utf8_lossy(&raw).to_string();
        let (title, text) = split_reader_text(&body);
        Ok(Read {
            title,
            text,
            raw,
            final_url,
            extractor: EXTRACTOR_JINA,
        })
    }
}

/// Jina answers with a short header, `Markdown Content:` and then the page.
/// A plain body without that header is used as it is.
pub fn split_reader_text(body: &str) -> (Option<String>, String) {
    let mut title = None;
    let rest = body;
    let mut content_at = None;
    for (index, line) in body.lines().enumerate() {
        let trimmed = line.trim();
        if let Some(value) = trimmed.strip_prefix("Title:") {
            let value = value.trim();
            if !value.is_empty() {
                title = Some(value.to_string());
            }
        }
        if trimmed.eq_ignore_ascii_case("markdown content:") {
            content_at = Some(index);
            break;
        }
    }
    let tail: String = match content_at {
        Some(at) => body.lines().skip(at + 1).collect::<Vec<_>>().join("\n"),
        None => rest.to_string(),
    };
    (title, tail.trim().to_string())
}

// ----------------------------------------------------------------- TinyFish

#[derive(Debug, serde::Deserialize)]
struct TinyFishResponse {
    #[serde(default)]
    results: Vec<TinyFishResult>,
    #[serde(default)]
    errors: Vec<TinyFishError>,
}

#[derive(Debug, serde::Deserialize)]
struct TinyFishResult {
    #[serde(default)]
    url: String,
    #[serde(default)]
    final_url: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    text: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct TinyFishError {
    #[serde(default)]
    url: String,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    status: Option<u16>,
}

/// TinyFish: `POST https://api.fetch.tinyfish.ai`, up to 10 URLs in one call.
/// It renders the page in a real browser and strips boilerplate.
pub struct TinyFish {
    client: reqwest::blocking::Client,
    key: String,
    url: String,
}

impl TinyFish {
    pub fn new(url: &str, key: String) -> Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(90))
            .redirect(reqwest::redirect::Policy::limited(3))
            .gzip(true)
            .user_agent("gouchen/0.1 (+local corpus reader)")
            .build()
            .context("cannot build the reader client")?;
        Ok(Self {
            client,
            key,
            url: url.to_string(),
        })
    }

    /// The whole response body of one call, as given.
    fn call(&self, urls: &[String]) -> Result<TinyFishResponse> {
        let body = serde_json::json!({ "urls": urls, "format": "markdown" });
        let response = self
            .client
            .post(&self.url)
            .header("X-API-Key", &self.key)
            .json(&body)
            .send()
            .context("cannot reach TinyFish")?;
        let status = response.status().as_u16();
        if status == 429 {
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<i64>().ok())
                .filter(|secs| *secs > 0);
            return Err(anyhow::Error::new(RateLimited { retry_after }));
        }
        let text = response
            .text()
            .context("cannot read the TinyFish response")?;
        if !(200..300).contains(&status) {
            return Err(anyhow::Error::new(ProviderError {
                status: Some(status),
                message: format!("TinyFish answered {status}"),
                retryable: ProviderError::retryable(Some(status)),
            }));
        }
        serde_json::from_str(&text)
            .with_context(|| format!("the TinyFish response is not the expected JSON: {text:.200}"))
    }
}

impl Reader for TinyFish {
    fn name(&self) -> &'static str {
        "tinyfish"
    }

    fn extractor(&self) -> &'static str {
        EXTRACTOR_TINYFISH
    }

    fn max_urls(&self) -> usize {
        10
    }

    fn read(&self, url: &str) -> Result<Read> {
        rss::check_url(url)?;
        let results = self.read_batch(&[url.to_string()]);
        match results.into_iter().next() {
            Some((_, Ok(read))) => Ok(read),
            Some((_, Err(error))) => Err(error),
            None => bail!("TinyFish returned nothing for {url}"),
        }
    }

    fn read_batch(&self, urls: &[String]) -> Vec<(String, Result<Read>)> {
        for url in urls {
            if let Err(error) = rss::check_url(url) {
                return vec![(url.clone(), Err(error))];
            }
        }
        let response = match self.call(urls) {
            Ok(response) => response,
            Err(error) => {
                return urls
                    .iter()
                    .map(|url| (url.clone(), Err(clone_error(&error))))
                    .collect();
            }
        };
        let mut by_url: BTreeMap<String, TinyFishResult> = BTreeMap::new();
        for result in response.results {
            by_url.insert(result.url.clone(), result);
        }
        let mut failures: BTreeMap<String, TinyFishError> = BTreeMap::new();
        for error in response.errors {
            failures.insert(error.url.clone(), error);
        }
        urls.iter()
            .map(|url| {
                if let Some(result) = by_url.remove(url) {
                    let raw = serde_json::to_vec(&serde_json::json!({
                        "url": result.url,
                        "final_url": result.final_url,
                        "title": result.title,
                        "text": result.text,
                    }))
                    .unwrap_or_default();
                    return (
                        url.clone(),
                        Ok(Read {
                            title: result.title.filter(|title| !title.trim().is_empty()),
                            text: result.text.unwrap_or_default(),
                            raw,
                            final_url: result.final_url.unwrap_or_else(|| url.clone()),
                            extractor: EXTRACTOR_TINYFISH,
                        }),
                    );
                }
                let error = failures.remove(url);
                let status = error.as_ref().and_then(|error| error.status);
                let message = error
                    .as_ref()
                    .and_then(|error| error.error.clone())
                    .unwrap_or_else(|| "TinyFish returned no result for this URL".to_string());
                (
                    url.clone(),
                    Err(anyhow::Error::new(ProviderError {
                        status,
                        message,
                        retryable: ProviderError::retryable(status),
                    })),
                )
            })
            .collect()
    }
}

fn clone_error(error: &anyhow::Error) -> anyhow::Error {
    if let Some(limited) = error.downcast_ref::<RateLimited>() {
        return anyhow::Error::new(limited.clone());
    }
    if let Some(provider) = error.downcast_ref::<ProviderError>() {
        return anyhow::Error::new(provider.clone());
    }
    anyhow::anyhow!("{error}")
}

// ------------------------------------------------------------ classification

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quality {
    Full,
    Summary,
    Thin,
}

impl Quality {
    pub fn as_str(self) -> &'static str {
        match self {
            Quality::Full => "full",
            Quality::Summary => "summary",
            Quality::Thin => "thin",
        }
    }
}

/// What one page turned out to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Article {
        quality: Quality,
        chars: usize,
    },
    Refused {
        status: &'static str,
        reason: String,
    },
}

/// Walls that a short page is likely to be instead of an article.
const WALLS: &[(&str, &str)] = &[
    ("sign in to continue", "login wall"),
    ("log in to continue", "login wall"),
    ("sign in to read", "login wall"),
    ("enter your email to continue", "email wall"),
    ("subscribe to continue", "paywall"),
    ("subscribe to read", "paywall"),
    ("this article is for subscribers", "paywall"),
    ("accept all cookies", "cookie wall"),
    ("we value your privacy", "cookie wall"),
    ("access denied", "access denied"),
];

/// Pages that are a bot check, whatever their length. They are terminal and
/// are never stored as an article.
const BOT_CHECKS: &[&str] = &[
    "just a moment",
    "attention required",
    "enable javascript and cookies to continue",
    "checking your browser before accessing",
    "cf-browser-verification",
    "cf_chl_opt",
    "cloudflare ray id",
    "verify you are human",
    "are you a robot",
];

/// Full, summary or thin. A bot check, a wall or a near-empty page is a
/// terminal refusal with the reason; it is never stored as an article.
pub fn classify(text: &str) -> Outcome {
    let lower = text.to_ascii_lowercase();
    for marker in BOT_CHECKS {
        if lower.contains(marker) {
            return Outcome::Refused {
                status: "bot-check",
                reason: format!("bot-check: {marker}"),
            };
        }
    }
    let chars = text.chars().filter(|c| !c.is_whitespace()).count();
    if chars >= MIN_CHARS {
        let quality = if chars >= FULL_CHARS {
            Quality::Full
        } else {
            Quality::Summary
        };
        return Outcome::Article { quality, chars };
    }
    for (marker, reason) in WALLS {
        if lower.contains(marker) {
            return Outcome::Refused {
                status: "blocked",
                reason: (*reason).to_string(),
            };
        }
    }
    Outcome::Refused {
        status: "thin",
        reason: format!("thin: {chars} characters"),
    }
}

// ------------------------------------------------- a copy from another site

/// Sites whose page is a post or a thread, never a copy of an article. A search
/// for a headline finds these first, and none of them holds the text.
const SOCIAL_HOSTS: &[&str] = &[
    "facebook.com",
    "x.com",
    "twitter.com",
    "reddit.com",
    "instagram.com",
    "linkedin.com",
    "t.me",
];

/// The shortest copy that can stand in for an article: three times a thin page,
/// so a cookie banner with a headline in it cannot pass the guard.
pub const SUBSTITUTE_MIN_CHARS: usize = 600;

/// Where the title search goes.
const SEARCH_URL: &str = "https://api.search.tinyfish.ai";

/// Words that carry no meaning in a headline, so the match ignores them.
const STOPWORDS: &[&str] = &[
    "a", "an", "the", "of", "in", "on", "at", "to", "for", "and", "or", "but", "is", "are", "was",
    "were", "be", "been", "it", "its", "this", "that", "these", "those", "with", "by", "from",
    "as", "do", "does", "did", "has", "have", "had", "not", "no", "up", "out", "about", "into",
    "over", "after", "before", "than", "then", "so", "if", "how", "why", "what", "who", "when",
    "where", "will", "would", "can", "could", "should", "we", "you", "your", "our", "their", "his",
    "her", "they", "he", "she", "i", "me", "my", "us", "them", "there", "here", "new",
];

/// One search result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub title: String,
    pub url: String,
}

/// What finds a copy: one search for a title, the way TinyFish Search does it.
pub trait Search {
    fn search(&self, query: &str) -> Result<Vec<Hit>>;
}

/// TinyFish Search: `GET https://api.search.tinyfish.ai?query=...`.
pub struct TinyFishSearch {
    client: reqwest::blocking::Client,
    key: String,
    url: String,
}

impl TinyFishSearch {
    pub fn new(key: String) -> Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::limited(3))
            .gzip(true)
            .user_agent("gouchen/0.1 (+local corpus reader)")
            .build()
            .context("cannot build the search client")?;
        Ok(Self {
            client,
            key,
            url: SEARCH_URL.to_string(),
        })
    }
}

impl Search for TinyFishSearch {
    fn search(&self, query: &str) -> Result<Vec<Hit>> {
        let address = format!("{}?query={}", self.url, encode_query(query));
        let response = self
            .client
            .get(&address)
            .header("X-API-Key", &self.key)
            .send()
            .context("cannot reach the TinyFish search")?;
        let status = response.status().as_u16();
        if status == 429 {
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<i64>().ok())
                .filter(|secs| *secs > 0);
            return Err(anyhow::Error::new(RateLimited { retry_after }));
        }
        let text = response
            .text()
            .context("cannot read the TinyFish search response")?;
        if !(200..300).contains(&status) {
            bail!(
                "the TinyFish search answered {status}: {}",
                text.chars().take(200).collect::<String>()
            );
        }
        let value: serde_json::Value = serde_json::from_str(&text).with_context(|| {
            format!(
                "the search response is not JSON: {}",
                text.chars().take(200).collect::<String>()
            )
        })?;
        let mut hits: Vec<Hit> = Vec::new();
        for item in value
            .get("results")
            .and_then(|item| item.as_array())
            .into_iter()
            .flatten()
        {
            let url = item
                .get("url")
                .and_then(|one| one.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if url.is_empty() {
                continue;
            }
            let title = item
                .get("title")
                .and_then(|one| one.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            hits.push(Hit { title, url });
        }
        Ok(hits)
    }
}

/// What one copy attempt gave: its text, a reason it did not, or no budget left.
enum CopyAnswer {
    Read(Read),
    Refused(String),
    NoBudget,
}

/// Percent-encode one query value. The search takes a query string, and the
/// headline can hold anything.
fn encode_query(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The words that carry the meaning of a title: lowercased, punctuation dropped,
/// one-letter words and stopwords removed.
fn significant_words(title: &str) -> BTreeSet<String> {
    title
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .filter(|word| word.chars().count() > 1 || !word.is_ascii())
        .filter(|word| !STOPWORDS.contains(word))
        .map(str::to_string)
        .collect()
}

/// True when every significant word of the stub's title is one of the
/// candidate's, and the stub has at least two of them. A one-word title matches
/// too much to be a guard, so it never passes.
pub fn title_matches(stub: &str, candidate: &str) -> bool {
    let wanted = significant_words(stub);
    let found = significant_words(candidate);
    wanted.len() >= 2 && wanted.iter().all(|word| found.contains(word))
}

/// True when this host is a social site.
fn is_social(host: &str) -> bool {
    let host = host.trim_start_matches("www.").to_ascii_lowercase();
    SOCIAL_HOSTS
        .iter()
        .any(|site| host == *site || host.ends_with(&format!(".{site}")))
}

/// A page of links is an index, not an article: at least ten lines, and most of
/// them one link and nothing else.
fn looks_like_index(text: &str) -> bool {
    let mut lines = 0usize;
    let mut links = 0usize;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        lines += 1;
        let stripped = line.trim_start_matches(&['-', '*', '+', ' '][..]).trim();
        if stripped.starts_with('[') && stripped.ends_with(')') {
            links += 1;
        }
    }
    lines >= 10 && links * 2 > lines
}

/// The two outcomes a search may answer. A thin page is a real answer from the
/// reader about the page itself, so it is never searched for.
pub fn is_searchable(report: &Report) -> bool {
    match report {
        Report::Refused { status, .. } => status == "bot-check",
        Report::Failed { reason } => reason.contains("login_required"),
        _ => false,
    }
}

/// The title of the RSS stub for this URL. A stub holds the headline and
/// nothing else, so the headline is the whole query.
fn stub_title(conn: &Connection, key: &str) -> Result<Option<String>> {
    let mut stmt = conn.prepare(
        "SELECT title, source_url FROM documents
         WHERE source = 'rss' AND source_url IS NOT NULL",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (title, stored) = row?;
        if text::match_url(&stored) == key && !title.trim().is_empty() {
            return Ok(Some(title));
        }
    }
    Ok(None)
}

// ------------------------------------------------------------- rate limiting

/// A fixed-window bucket: at most `per_minute` requests in one 60 s window.
/// The window is saved in `fetch_window`, so a second run does not start a
/// fresh minute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bucket {
    per_minute: u32,
    window_start: i64,
    issued: u32,
}

impl Bucket {
    pub fn new(per_minute: u32) -> Self {
        Self {
            per_minute: per_minute.max(1),
            window_start: 0,
            issued: 0,
        }
    }

    pub fn load(conn: &Connection, provider: &str, per_minute: u32, now: i64) -> Result<Self> {
        let stored: Option<(i64, i64)> = conn
            .query_row(
                "SELECT window_start, issued FROM fetch_window WHERE provider = ?1",
                params![provider],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let mut bucket = Self::new(per_minute);
        if let Some((window_start, issued)) = stored {
            bucket.window_start = window_start;
            bucket.issued = issued.clamp(0, per_minute as i64) as u32;
        }
        bucket.roll(now);
        Ok(bucket)
    }

    pub fn save(&self, conn: &Connection, provider: &str) -> Result<()> {
        conn.execute(
            "INSERT INTO fetch_window (provider, window_start, issued) VALUES (?1, ?2, ?3)
             ON CONFLICT(provider) DO UPDATE SET window_start = excluded.window_start,
                issued = excluded.issued",
            params![provider, self.window_start, self.issued],
        )?;
        Ok(())
    }

    fn roll(&mut self, now: i64) {
        if now - self.window_start >= WINDOW || now < self.window_start {
            self.window_start = now;
            self.issued = 0;
        }
    }

    /// Count one request. `None` means go now; `Some(secs)` is the wait.
    pub fn take(&mut self, now: i64) -> Option<i64> {
        self.roll(now);
        if self.issued < self.per_minute {
            self.issued += 1;
            return None;
        }
        Some((self.window_start + WINDOW - now).max(1))
    }
}

/// The wait before the next attempt: the service's own gap, else 1/2/4/8 min.
pub fn backoff(attempts: i64, retry_after: Option<i64>) -> i64 {
    if let Some(secs) = retry_after {
        return secs.clamp(1, 60 * 60);
    }
    let minutes = 1_i64 << (attempts.clamp(1, 4) - 1);
    minutes * 60
}

/// Seconds still needed before this host may be asked again.
fn host_gap(conn: &Connection, host: &str, now: i64) -> Result<i64> {
    let last: Option<i64> = conn
        .query_row(
            "SELECT last_at FROM fetch_host WHERE host = ?1",
            params![host],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match last {
        Some(at) => (at + PER_HOST.as_secs() as i64 - now).max(0),
        None => 0,
    })
}

fn mark_host(conn: &Connection, host: &str, now: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO fetch_host (host, last_at) VALUES (?1, ?2)
         ON CONFLICT(host) DO UPDATE SET last_at = excluded.last_at",
        params![host, now],
    )?;
    Ok(())
}

/// The length of the RSS text for the same page, when a feed already carried it.
fn feed_chars_for(conn: &Connection, url: &str) -> Result<Option<i64>> {
    let wanted = text::match_url(url);
    // A feed document that the page already replaced is the article itself, so
    // its length says nothing about what the feed carried.
    let mut stmt = conn.prepare(
        "SELECT chars, source_url FROM documents
         WHERE source = 'rss' AND source_url IS NOT NULL AND chars > 0
           AND markup <> ?1",
    )?;
    let rows = stmt.query_map(params![crate::rss::MARKUP_ARTICLE], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut best: Option<i64> = None;
    for row in rows {
        let (chars, stored) = row?;
        if text::match_url(&stored) == wanted {
            best = Some(best.map_or(chars, |seen| seen.max(chars)));
        }
    }
    Ok(best)
}

// --------------------------------------------------------------- the report

/// A note that saved the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub doc_key: String,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Report {
    Article {
        doc_key: String,
        quality: Quality,
        chars: usize,
        passages: usize,
        notes: Vec<Link>,
        provider: &'static str,
    },
    Already {
        doc_key: String,
        notes: Vec<Link>,
    },
    Refused {
        status: String,
        reason: String,
    },
    Waiting {
        retry_at: i64,
        reason: String,
    },
    Failed {
        reason: String,
    },
    Skipped {
        reason: String,
    },
    /// The page itself was refused, and a copy of the same story was stored
    /// under its own URL. The original keeps its stub.
    Substitute {
        doc_key: String,
        site: String,
        chars: usize,
        original: String,
        reason: String,
    },
}

impl Report {
    pub fn label(&self) -> &'static str {
        match self {
            Report::Article { .. } => "article",
            Report::Already { .. } => "already indexed",
            Report::Refused { status, .. } => match status.as_str() {
                "thin" => "thin",
                "bot-check" => "bot check",
                _ => "blocked",
            },
            Report::Waiting { .. } => "rate limited",
            Report::Failed { .. } => "failed",
            Report::Skipped { .. } => "skipped",
            Report::Substitute { .. } => "substitute copy",
        }
    }
}

/// The notes whose `item_links` name this page.
pub fn notes_for_url(conn: &Connection, url: &str) -> Result<Vec<Link>> {
    let wanted = text::match_url(url);
    let mut stmt = conn.prepare(
        "SELECT d.doc_key, d.title, l.url FROM item_links l
         JOIN documents d ON d.doc_key = l.doc_key
         WHERE d.source = 'joplin-lite' AND d.is_bookmark = 1",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut links: Vec<Link> = Vec::new();
    for row in rows {
        let (doc_key, title, stored) = row?;
        if text::match_url(&stored) == wanted && !links.iter().any(|link| link.doc_key == doc_key) {
            links.push(Link { doc_key, title });
        }
    }
    Ok(links)
}

fn indexed_key(conn: &Connection, url: &str) -> Result<Option<String>> {
    let wanted = text::match_url(url);
    let mut stmt = conn.prepare(
        "SELECT doc_key, source_url FROM documents
         WHERE source = 'web' AND source_url IS NOT NULL",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (doc_key, stored) = row?;
        if text::match_url(&stored) == wanted {
            return Ok(Some(doc_key));
        }
    }
    Ok(None)
}

struct State {
    status: String,
    reason: String,
    attempts: i64,
    retry_at: i64,
}

fn state_of(conn: &Connection, url: &str) -> Result<Option<State>> {
    Ok(conn
        .query_row(
            "SELECT status, coalesce(reason, ''), attempts, coalesce(retry_at, 0)
             FROM fetch_state WHERE url = ?1",
            params![url],
            |row| {
                Ok(State {
                    status: row.get(0)?,
                    reason: row.get(1)?,
                    attempts: row.get(2)?,
                    retry_at: row.get(3)?,
                })
            },
        )
        .optional()?)
}

fn set_state(
    conn: &Connection,
    url: &str,
    status: &str,
    reason: Option<&str>,
    attempts: i64,
    retry_at: Option<i64>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO fetch_state (url, status, reason, attempts, retry_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(url) DO UPDATE SET status = excluded.status,
            reason = excluded.reason, attempts = excluded.attempts,
            retry_at = excluded.retry_at, updated_at = excluded.updated_at",
        params![url, status, reason, attempts, retry_at, now_iso()],
    )?;
    Ok(())
}

// ------------------------------------------------------------------ storage

fn doc_key_for(url: &str) -> String {
    let digest = Sha256::digest(url.as_bytes());
    format!("web:{}", &format!("{digest:x}")[..32])
}

pub(crate) fn blob_dir(db: &Path) -> PathBuf {
    db.parent()
        .map(|parent| parent.join("blobs"))
        .unwrap_or_else(|| PathBuf::from("blobs"))
}

/// Write the gzip capture, if the same bytes are not there already.
fn capture(db: &Path, raw: &[u8]) -> Result<(String, String)> {
    let hash = format!("{:x}", Sha256::digest(raw));
    let dir = blob_dir(db);
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("cannot create the blob folder {}", dir.display()))?;
    let name = format!("{hash}.gz");
    let path = dir.join(&name);
    if !path.is_file() {
        let file = std::fs::File::create(&path)
            .with_context(|| format!("cannot write {}", path.display()))?;
        let mut writer = GzEncoder::new(file, Compression::default());
        writer
            .write_all(raw)
            .with_context(|| format!("cannot compress the capture {}", path.display()))?;
        writer.finish()?;
    }
    Ok((hash, format!("blobs/{name}")))
}

/// Keep the bytes of a refused capture, keyed by URL, until the URL is
/// terminal. The hold names the hash; the file is the same content-addressed
/// blob a stored capture would use.
fn hold_capture(conn: &Connection, db: &Path, url: &str, raw: &[u8], reason: &str) -> Result<()> {
    let (hash, blob) = capture(db, raw)?;
    let bytes = blob_path_of(db, &blob)
        .metadata()
        .map(|meta| meta.len() as i64)
        .unwrap_or(0);
    conn.execute(
        "INSERT INTO capture_holds (url, hash, path, bytes, captured_at, reason, released_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)
         ON CONFLICT(url) DO UPDATE SET hash = excluded.hash, path = excluded.path,
            bytes = excluded.bytes, captured_at = excluded.captured_at,
            reason = excluded.reason, released_at = NULL",
        params![url, hash, blob, bytes, now_iso(), reason],
    )?;
    Ok(())
}

/// `blobs/<name>.gz` or an absolute path, as a path on disk.
pub(crate) fn blob_path_of(db: &Path, blob: &str) -> PathBuf {
    match blob.strip_prefix("blobs/") {
        Some(name) => blob_dir(db).join(name),
        None => PathBuf::from(blob),
    }
}

/// The RSS document for this URL, when the feed carried a stub that the page
/// should replace. A short feed body means the entry held a title, a link and
/// nothing else, which is what Hacker News publishes.
fn rss_stub_for(conn: &Connection, url: &str) -> Result<Option<(String, Option<String>)>> {
    let wanted = text::match_url(url);
    let mut stmt = conn.prepare(
        "SELECT doc_key, source_url, chars, markup, parent_id FROM documents
         WHERE source = 'rss' AND source_url IS NOT NULL",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, Option<String>>(4)?,
        ))
    })?;
    for row in rows {
        let (doc_key, stored, chars, markup, parent) = row?;
        if text::match_url(&stored) != wanted {
            continue;
        }
        if markup == crate::rss::MARKUP_ARTICLE || chars < MIN_CHARS as i64 {
            return Ok(Some((doc_key, parent)));
        }
    }
    Ok(None)
}

/// Is this URL already a terminal refusal? A URL that a wall or a 404 stopped
/// is never queued again.
pub fn url_is_terminal(conn: &Connection, url: &str) -> Result<bool> {
    // A poll may run before any page was ever fetched, so the table is made
    // here; `IF NOT EXISTS` costs nothing.
    conn.execute_batch(STATE_SCHEMA)?;
    let found: Option<String> = conn
        .query_row(
            "SELECT status FROM fetch_state WHERE url = ?1
             AND status IN ('blocked', 'thin', 'bot-check', 'failed')",
            params![text::match_url(url)],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

/// Store the page: document, passages, FTS rows, one job, one version row.
fn store(
    conn: &mut Connection,
    template: Template,
    db: &Path,
    url: &str,
    page: &Read,
    quality: Quality,
    substitute_for: Option<&str>,
) -> Result<(String, usize)> {
    // A copy from another site is its own document, under its own key: it never
    // takes the stub, and it never stands in for the original.
    let (doc_key, source, markup, parent) = match substitute_for {
        Some(_) => (doc_key_for(url), SOURCE, MARKUP, None),
        None => match rss_stub_for(conn, url)? {
            Some((doc_key, parent)) => (
                doc_key,
                crate::rss::SOURCE,
                crate::rss::MARKUP_ARTICLE,
                parent,
            ),
            None => (doc_key_for(url), SOURCE, MARKUP, None),
        },
    };
    // A page stored before this rule sits beside the stub. One document per URL
    // means the older copy goes.
    if substitute_for.is_none() {
        if let Some(web) = indexed_key(conn, url)? {
            if web != doc_key {
                remove_article(conn, &web)?;
            }
        }
    }
    let title = page
        .title
        .clone()
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| text::host_of(url));
    // A reader can hand back an image as a base64 `data:` URI, and its page
    // furniture as link-only lines. Neither is text to search.
    let body = text::clean_body(&page.text);
    let (han, chars) = text::counts(&body);
    let (raw_hash, raw_blob) = capture(db, &page.raw)?;
    let text_hash = format!("{:x}", Sha256::digest(body.as_bytes()));
    let iso = now_iso();
    // Quality comes from the text; the feed comparison is extra evidence. The
    // ratio is the share of the feed text the extraction does not carry.
    // A feed body under the thin threshold is a stub, not a summary. Comparing
    // the page with it would report a ratio that means nothing, so it stays
    // null and the quality of the page is the record.
    let feed_chars = feed_chars_for(conn, url)?.filter(|feed| *feed >= MIN_CHARS as i64);
    let boilerplate = feed_chars.map(|feed| (1.0 - (chars as f64 / feed as f64)).clamp(0.0, 1.0));

    let tx = conn.transaction()?;
    let mut passages = 0usize;
    {
        tx.execute(
            "INSERT INTO documents (doc_key, source, external_id, title, body, markup,
                text_bytes, chars, han_chars, is_empty, is_bookmark, source_url,
                parent_id, created, updated)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, 0, ?10, ?11, ?12, ?12)
             ON CONFLICT(doc_key) DO UPDATE SET
                title = excluded.title, body = excluded.body, markup = excluded.markup,
                text_bytes = excluded.text_bytes, chars = excluded.chars,
                han_chars = excluded.han_chars, is_empty = excluded.is_empty,
                source_url = excluded.source_url, updated = excluded.updated",
            params![
                doc_key,
                source,
                url,
                title,
                body,
                markup,
                body.len() as i64,
                chars as i64,
                han as i64,
                url,
                parent,
                iso
            ],
        )?;
        let old: Vec<(i64, String, String)> = {
            let mut stmt = tx.prepare("SELECT id, title, body FROM passages WHERE doc_key = ?1")?;
            let rows = stmt.query_map(params![doc_key], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
            rows.collect::<Result<_, _>>()?
        };
        for (id, old_title, old_body) in &old {
            tx.execute(
                "INSERT INTO passages_fts(passages_fts, rowid, title, body)
                 VALUES ('delete', ?1, ?2, ?3)",
                params![id, old_title, old_body],
            )?;
            tx.execute("DELETE FROM passage_vec WHERE rowid = ?1", params![id])?;
        }
        tx.execute("DELETE FROM passages WHERE doc_key = ?1", params![doc_key])?;

        let pieces = embed::chunk(&body, embed::TARGET_CHARS, embed::OVERLAP_CHARS);
        for (ordinal, piece) in pieces.iter().enumerate() {
            tx.execute(
                "INSERT INTO passages (doc_key, source, title, body, ordinal)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                // The same source as the document: an article that replaced a
                // feed entry is a feed passage, not a web one.
                params![doc_key, source, title, piece, ordinal as i64],
            )?;
            let id = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO passages_fts(rowid, title, body) VALUES (?1, ?2, ?3)",
                params![id, title, piece],
            )?;
            passages += 1;
        }

        tx.execute(
            "INSERT INTO content_versions (doc_key, version, extractor, extractor_version,
                quality, source_url, raw_hash, raw_blob, text_hash, captured_at,
                feed_chars, boilerplate_ratio, substitute_for, raw_state)
             VALUES (?1, 1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'retained')
             ON CONFLICT(doc_key) DO UPDATE SET
                version = excluded.version, extractor = excluded.extractor,
                extractor_version = excluded.extractor_version,
                quality = excluded.quality, source_url = excluded.source_url,
                raw_hash = excluded.raw_hash, raw_blob = excluded.raw_blob,
                text_hash = excluded.text_hash, captured_at = excluded.captured_at,
                feed_chars = excluded.feed_chars,
                boilerplate_ratio = excluded.boilerplate_ratio,
                substitute_for = excluded.substitute_for,
                raw_state = 'retained', released_at = NULL",
            params![
                doc_key,
                page.extractor,
                EXTRACTOR_VERSION,
                quality.as_str(),
                url,
                raw_hash,
                raw_blob,
                text_hash,
                iso,
                feed_chars,
                boilerplate,
                substitute_for
            ],
        )?;

        if !pieces.is_empty() {
            crate::jobs::enqueue(&tx, &doc_key, template)?;
        }
    }
    tx.commit()?;
    Ok((doc_key, passages))
}

/// Remove an article, its passages, vectors, FTS rows, queued job and version.
fn remove_article(conn: &mut Connection, doc_key: &str) -> Result<()> {
    let tx = conn.transaction()?;
    {
        let old: Vec<(i64, String, String)> = {
            let mut stmt = tx.prepare("SELECT id, title, body FROM passages WHERE doc_key = ?1")?;
            let rows = stmt.query_map(params![doc_key], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
            rows.collect::<Result<_, _>>()?
        };
        for (id, title, body) in &old {
            tx.execute(
                "INSERT INTO passages_fts(passages_fts, rowid, title, body)
                 VALUES ('delete', ?1, ?2, ?3)",
                params![id, title, body],
            )?;
            tx.execute("DELETE FROM passage_vec WHERE rowid = ?1", params![id])?;
        }
        tx.execute("DELETE FROM passages WHERE doc_key = ?1", params![doc_key])?;
        tx.execute(
            "DELETE FROM jobs WHERE status = 'pending'
             AND json_extract(payload, '$.doc_key') = ?1",
            params![doc_key],
        )?;
        tx.execute(
            "DELETE FROM content_versions WHERE doc_key = ?1",
            params![doc_key],
        )?;
        tx.execute("DELETE FROM documents WHERE doc_key = ?1", params![doc_key])?;
    }
    tx.commit()?;
    Ok(())
}

// ------------------------------------------------------------------- fetching

/// The queue: a primary provider, an optional fallback, one bucket each, and
/// the per-host throttle.
pub struct Fetcher<'a> {
    pub primary: &'a dyn Reader,
    pub fallback: Option<&'a dyn Reader>,
    pub primary_bucket: Bucket,
    pub fallback_bucket: Option<Bucket>,
    pub refresh: bool,
    /// The title search, when `fetch.fallback_by_search` is on.
    pub search: Option<&'a dyn Search>,
    /// Most search results tried for one walled page.
    pub substitute_results: usize,
}

impl<'a> Fetcher<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        conn: &Connection,
        primary: &'a dyn Reader,
        fallback: Option<&'a dyn Reader>,
        primary_per_minute: u32,
        fallback_per_minute: u32,
        refresh: bool,
    ) -> Result<Self> {
        migrate(conn)?;
        let primary_bucket = Bucket::load(conn, primary.name(), primary_per_minute, now_unix())?;
        let fallback_bucket = match fallback {
            Some(reader) => Some(Bucket::load(
                conn,
                reader.name(),
                fallback_per_minute,
                now_unix(),
            )?),
            None => None,
        };
        Ok(Self {
            primary,
            fallback,
            primary_bucket,
            fallback_bucket,
            refresh,
            search: None,
            substitute_results: 0,
        })
    }

    fn save_windows(&self, conn: &Connection) -> Result<()> {
        self.primary_bucket.save(conn, self.primary.name())?;
        if let (Some(fallback), Some(bucket)) = (self.fallback, &self.fallback_bucket) {
            bucket.save(conn, fallback.name())?;
        }
        Ok(())
    }

    /// One host at a time, at least 2 s apart. The gap lives in `fetch_host`,
    /// so it holds across jobs and across runs, not only inside one batch.
    fn throttle(&mut self, conn: &Connection, urls: &[String]) -> Result<()> {
        let now = now_unix();
        let mut wait = 0;
        for url in urls {
            wait = wait.max(host_gap(conn, &text::host_of(url), now)?);
        }
        if wait > 0 {
            std::thread::sleep(Duration::from_secs(wait as u64));
        }
        let stamp = now_unix();
        for url in urls {
            mark_host(conn, &text::host_of(url), stamp)?;
        }
        Ok(())
    }

    /// The URLs that still deserve a request, with their stored state.
    fn ready(&self, conn: &Connection, urls: &[String]) -> Result<Vec<String>> {
        let mut out = Vec::new();
        for url in urls {
            let key = text::match_url(url);
            if !self.refresh {
                if let Some(doc_key) = indexed_key(conn, url)? {
                    let _ = doc_key;
                    continue;
                }
            }
            match state_of(conn, &key)? {
                Some(state)
                    if matches!(state.status.as_str(), "blocked" | "thin" | "bot-check")
                        && !self.refresh =>
                {
                    continue;
                }
                Some(state) if state.retry_at > now_unix() => continue,
                _ => out.push(url.clone()),
            }
        }
        Ok(out)
    }

    /// Fetch up to `max_urls()` URLs in one provider call.
    pub fn fetch_batch(
        &mut self,
        conn: &mut Connection,
        template: Template,
        db: &Path,
        urls: &[String],
    ) -> Result<Vec<(String, Report)>> {
        let ready = self.ready(conn, urls)?;
        let mut out: Vec<(String, Report)> = Vec::new();
        for url in urls {
            if !ready.contains(url) {
                out.push((url.clone(), self.explain(conn, url)?));
            }
        }
        if ready.is_empty() {
            return Ok(out);
        }

        let mut allowed = Vec::new();
        for url in &ready {
            // The rule that keeps an item page out of the queue holds here too:
            // a comment thread is not the article, and no reader is asked for
            // it. The refusal is recorded, so it is loud rather than a skip.
            if is_item_page(url) {
                let key = text::match_url(url);
                set_state(conn, &key, "blocked", Some(ITEM_PAGE_REASON), 1, None)?;
                out.push((
                    url.clone(),
                    Report::Refused {
                        status: "blocked".to_string(),
                        reason: ITEM_PAGE_REASON.to_string(),
                    },
                ));
                continue;
            }
            allowed.push(url.clone());
        }
        if allowed.is_empty() {
            return Ok(out);
        }

        // One bucket token per provider call, and the whole batch waits.
        if let Some(wait) = self.primary_bucket.take(now_unix()) {
            self.save_windows(conn)?;
            for url in &allowed {
                out.push((
                    url.clone(),
                    Report::Waiting {
                        retry_at: now_unix() + wait,
                        reason: format!("provider budget spent; next call in {wait}s"),
                    },
                ));
            }
            out.sort_by(|a, b| a.0.cmp(&b.0));
            return Ok(out);
        }
        self.save_windows(conn)?;
        self.throttle(conn, &allowed)?;

        let results = self.primary.read_batch(&allowed);
        let mut by_url: BTreeMap<String, Result<Read>> = results.into_iter().collect();
        let mut needs_fallback: Vec<String> = Vec::new();
        for url in &allowed {
            let Some(result) = by_url.remove(url) else {
                needs_fallback.push(url.clone());
                continue;
            };
            match result {
                Ok(read) => match self.finish(conn, template, db, url, &read, true)? {
                    Some(report) => out.push((url.clone(), report)),
                    None => needs_fallback.push(url.clone()),
                },
                Err(error) => {
                    // A rate limit is the service's own budget, not the page's
                    // answer. The other reader has its own bucket, so it gets a
                    // try before the URL waits.
                    if error.downcast_ref::<RateLimited>().is_some() && self.fallback.is_some() {
                        needs_fallback.push(url.clone());
                        continue;
                    }
                    if let Some(provider) = error.downcast_ref::<ProviderError>() {
                        if ProviderError::wants_fallback(provider.status) && self.fallback.is_some()
                        {
                            needs_fallback.push(url.clone());
                            continue;
                        }
                    }
                    // A reader that says it was blocked may be blocked on its
                    // own address. The second reader gets one try; after that
                    // the refusal is recorded and nothing fetches the page.
                    if self.fallback.is_some()
                        && error.to_string().to_ascii_lowercase().contains("bot")
                    {
                        needs_fallback.push(url.clone());
                        continue;
                    }
                    out.push((url.clone(), self.failure(conn, url, &error)?));
                }
            }
        }

        for url in needs_fallback {
            let report = self.fallback_fetch(conn, template, db, &url)?;
            out.push((url, report));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        // A walled page gets one search by its title. This is the last resort:
        // the original keeps its stub and its own state.
        if self.search.is_some() {
            for index in 0..out.len() {
                let (url, report) = out[index].clone();
                if let Some(replacement) = self.substitute(conn, template, db, &url, &report)? {
                    out[index] = (url, replacement);
                }
            }
        }
        Ok(out)
    }

    /// Search for a copy of a walled page, and store the first one that passes
    /// the guard as its own document. Nothing here changes the original.
    fn substitute(
        &mut self,
        conn: &mut Connection,
        template: Template,
        db: &Path,
        url: &str,
        report: &Report,
    ) -> Result<Option<Report>> {
        let Some(search) = self.search else {
            return Ok(None);
        };
        if !is_searchable(report) {
            return Ok(None);
        }
        let key = text::match_url(url);
        let Some(title) = stub_title(conn, &key)? else {
            self.note_no_copy(conn, url, "the stub has no title to search for")?;
            return Ok(None);
        };
        let hits = match search.search(&title) {
            Ok(hits) => hits,
            Err(error) => {
                self.note_no_copy(conn, url, &format!("the title search failed: {error}"))?;
                return Ok(None);
            }
        };
        let original_host = text::host_of(url).to_ascii_lowercase();
        let reason = match report {
            Report::Refused { reason, .. } => reason.clone(),
            Report::Failed { reason } => reason.clone(),
            _ => String::new(),
        };
        let mut refused: Vec<String> = Vec::new();
        let mut tried = 0usize;
        for hit in &hits {
            if tried >= self.substitute_results.max(1) {
                break;
            }
            let host = text::host_of(&hit.url).to_ascii_lowercase();
            if host == original_host {
                refused.push("the same site".to_string());
                continue;
            }
            if is_social(&host) {
                refused.push("a social site".to_string());
                continue;
            }
            // A Hacker News item is its own comment thread, and the fetch path
            // already refuses one as an article. It is not a copy either.
            if is_item_page(&hit.url) {
                refused.push("a comment thread".to_string());
                continue;
            }
            if text::match_url(&hit.url) == key {
                continue;
            }
            if !title_matches(&title, &hit.title) {
                refused.push("a different title".to_string());
                continue;
            }
            tried += 1;
            let read = match self.read_copy(conn, &hit.url)? {
                CopyAnswer::NoBudget => {
                    refused.push("the reader budget".to_string());
                    break;
                }
                CopyAnswer::Refused(why) => {
                    refused.push(format!("{host}: {why}"));
                    continue;
                }
                CopyAnswer::Read(read) => read,
            };
            let body = text::clean_body(&read.text);
            let quality = match classify(&body) {
                Outcome::Refused { reason, .. } => {
                    refused.push(format!("{host}: {reason}"));
                    continue;
                }
                Outcome::Article { quality, chars } => {
                    if chars < SUBSTITUTE_MIN_CHARS {
                        refused.push(format!("{host}: {chars} characters"));
                        continue;
                    }
                    quality
                }
            };
            if looks_like_index(&read.text) {
                refused.push(format!("{host}: a page of links"));
                continue;
            }
            if let Some(existing) = indexed_key(conn, &hit.url)? {
                refused.push(format!("{host}: already indexed as {existing}"));
                continue;
            }
            let (_, chars) = text::counts(&body);
            let (doc_key, _passages) =
                store(conn, template, db, &hit.url, &read, quality, Some(url))?;
            set_state(conn, &text::match_url(&hit.url), "stored", None, 1, None)?;
            return Ok(Some(Report::Substitute {
                doc_key,
                site: host,
                chars,
                original: url.to_string(),
                reason,
            }));
        }
        let why = format!(
            "{} results, {} tried, {}",
            hits.len(),
            tried,
            if refused.is_empty() {
                "none passed the guard".to_string()
            } else {
                refused.join("; ")
            }
        );
        self.note_no_copy(conn, url, &why)?;
        Ok(None)
    }

    /// One copy through the readers, one at a time, on the same buckets. The
    /// per-host gap holds too: two results from one site are two requests to
    /// it, so the second waits as any other fetch to that host does.
    fn read_copy(&mut self, conn: &mut Connection, url: &str) -> Result<CopyAnswer> {
        if self.primary_bucket.take(now_unix()).is_some() {
            self.save_windows(conn)?;
            return Ok(CopyAnswer::NoBudget);
        }
        self.save_windows(conn)?;
        self.throttle(conn, &[url.to_string()])?;
        match self.primary.read(url) {
            Ok(read) => Ok(CopyAnswer::Read(read)),
            Err(error) => match self.fallback {
                Some(fallback) => {
                    let spent = match &mut self.fallback_bucket {
                        Some(bucket) => bucket.take(now_unix()).is_some(),
                        None => false,
                    };
                    if spent {
                        self.save_windows(conn)?;
                        return Ok(CopyAnswer::NoBudget);
                    }
                    self.save_windows(conn)?;
                    match fallback.read(url) {
                        Ok(read) => Ok(CopyAnswer::Read(read)),
                        Err(second) => Ok(CopyAnswer::Refused(second.to_string())),
                    }
                }
                None => Ok(CopyAnswer::Refused(error.to_string())),
            },
        }
    }

    /// A failed search is a record, not a silent skip: the original keeps its
    /// status and gains the reason.
    fn note_no_copy(&self, conn: &Connection, url: &str, why: &str) -> Result<()> {
        let key = text::match_url(url);
        let Some(state) = state_of(conn, &key)? else {
            return Ok(());
        };
        let reason = format!("{}; no substitute: {why}", state.reason);
        let retry_at = if state.retry_at > 0 {
            Some(state.retry_at)
        } else {
            None
        };
        set_state(
            conn,
            &key,
            &state.status,
            Some(&reason),
            state.attempts,
            retry_at,
        )
    }

    /// One URL: the batch path with one element, so both behave the same.
    pub fn fetch(
        &mut self,
        conn: &mut Connection,
        template: Template,
        db: &Path,
        url: &str,
    ) -> Result<Report> {
        let mut results = self.fetch_batch(conn, template, db, &[url.to_string()])?;
        results
            .pop()
            .map(|(_, report)| report)
            .context("no result for the URL")
    }

    /// Why a URL is not being fetched.
    fn explain(&self, conn: &Connection, url: &str) -> Result<Report> {
        if let Some(doc_key) = indexed_key(conn, url)? {
            return Ok(Report::Already {
                doc_key,
                notes: notes_for_url(conn, url)?,
            });
        }
        let key = text::match_url(url);
        if let Some(state) = state_of(conn, &key)? {
            if matches!(state.status.as_str(), "blocked" | "thin" | "bot-check") {
                return Ok(Report::Skipped {
                    reason: format!("{} on an earlier try: {}", state.status, state.reason),
                });
            }
            if state.retry_at > now_unix() {
                return Ok(Report::Waiting {
                    retry_at: state.retry_at,
                    reason: state.reason.clone(),
                });
            }
        }
        Ok(Report::Skipped {
            reason: "not fetched".to_string(),
        })
    }

    /// Classify and store, or record the refusal. `None` means the page wants
    /// the fallback provider; `allow_fallback` is false on the second reader, so
    /// a refusal there is final.
    fn finish(
        &mut self,
        conn: &mut Connection,
        template: Template,
        db: &Path,
        url: &str,
        read: &Read,
        allow_fallback: bool,
    ) -> Result<Option<Report>> {
        let key = text::match_url(url);
        let combined = format!("{}\n{}", read.title.as_deref().unwrap_or(""), read.text);
        match classify(&combined) {
            Outcome::Refused { status, reason } => {
                let existing = indexed_key(conn, url)?;
                if let Some(doc_key) = existing {
                    // The page is now a wall. A re-check removes what was
                    // stored before the rule existed.
                    if self.refresh {
                        remove_article(conn, &doc_key)?;
                    }
                }
                hold_capture(conn, db, &key, &read.raw, &reason)?;
                set_state(conn, &key, status, Some(&reason), 1, None)?;
                // A bot check is often the reader's own block, not the page's,
                // so the browser-rendering reader gets one try. A wall or a thin
                // page is what the page is: terminal, and loud.
                if status == "bot-check" && allow_fallback && self.fallback.is_some() {
                    return Ok(None);
                }
                Ok(Some(Report::Refused {
                    status: status.to_string(),
                    reason,
                }))
            }
            Outcome::Article { quality, chars } => {
                let (doc_key, passages) = store(conn, template, db, &key, read, quality, None)?;
                set_state(conn, &key, "stored", None, 1, None)?;
                Ok(Some(Report::Article {
                    doc_key,
                    quality,
                    chars,
                    passages,
                    notes: notes_for_url(conn, &key)?,
                    provider: read.extractor,
                }))
            }
        }
    }

    fn failure(
        &mut self,
        conn: &mut Connection,
        url: &str,
        error: &anyhow::Error,
    ) -> Result<Report> {
        let key = text::match_url(url);
        let attempts = state_of(conn, &key)?
            .map(|state| state.attempts)
            .unwrap_or(0)
            + 1;
        // A provider that answers with a bot block gives no page text to
        // classify, so its own word for it is the reason.
        let message = error.to_string();
        if error.downcast_ref::<RateLimited>().is_none()
            && message.to_ascii_lowercase().contains("bot")
        {
            let reason = format!("bot-check: {message}");
            if self.refresh {
                if let Some(doc_key) = indexed_key(conn, url)? {
                    remove_article(conn, &doc_key)?;
                }
            }
            set_state(conn, &key, "bot-check", Some(&reason), attempts, None)?;
            return Ok(Report::Refused {
                status: "bot-check".to_string(),
                reason,
            });
        }
        if let Some(limited) = error.downcast_ref::<RateLimited>() {
            if attempts >= MAX_ATTEMPTS {
                set_state(
                    conn,
                    &key,
                    "failed",
                    Some(&format!("rate limited {attempts} times")),
                    attempts,
                    None,
                )?;
                return Ok(Report::Failed {
                    reason: format!("rate limited {attempts} times"),
                });
            }
            let wait = backoff(attempts, limited.retry_after);
            set_state(
                conn,
                &key,
                "retry",
                Some(&limited.to_string()),
                attempts,
                Some(now_unix() + wait),
            )?;
            return Ok(Report::Waiting {
                retry_at: now_unix() + wait,
                reason: limited.to_string(),
            });
        }
        set_state(
            conn,
            &key,
            "failed",
            Some(&error.to_string()),
            attempts,
            None,
        )?;
        Ok(Report::Failed {
            reason: error.to_string(),
        })
    }

    fn fallback_fetch(
        &mut self,
        conn: &mut Connection,
        template: Template,
        db: &Path,
        url: &str,
    ) -> Result<Report> {
        let Some(fallback) = self.fallback else {
            return Ok(Report::Failed {
                reason: "the primary provider refused the URL and no fallback is set".to_string(),
            });
        };
        let Some(bucket) = self.fallback_bucket.as_mut() else {
            return Ok(Report::Failed {
                reason: "no fallback bucket".to_string(),
            });
        };
        if let Some(wait) = bucket.take(now_unix()) {
            self.save_windows(conn)?;
            return Ok(Report::Waiting {
                retry_at: now_unix() + wait,
                reason: format!("fallback budget spent; next call in {wait}s"),
            });
        }
        self.save_windows(conn)?;
        match fallback.read(url) {
            Ok(read) => match self.finish(conn, template, db, url, &read, false)? {
                Some(report) => Ok(report),
                None => Ok(Report::Failed {
                    reason: "the fallback page could not be classified".to_string(),
                }),
            },
            Err(error) => self.failure(conn, url, &error),
        }
    }
}

/// The primary reader named in the config, with the key it needs.
pub fn reader_from(cfg: &crate::config::Reader) -> Result<Box<dyn Reader>> {
    match cfg.provider.as_str() {
        "tinyfish" => {
            let key = cfg
                .key
                .clone()
                .context("the tinyfish key is missing; that cannot happen after load_reader")?;
            Ok(Box::new(TinyFish::new(&cfg.base_url, key)?))
        }
        "jina" => Ok(Box::new(Jina::new(&cfg.base_url, cfg.key.clone())?)),
        other => bail!("reader provider `{other}` is not built"),
    }
}

/// The fallback reader, when the config asks for one: the other service, never
/// our own client. TinyFish first, Jina behind it; the reverse for a config that
/// still names Jina first.
pub fn fallback_from(cfg: &crate::config::Reader) -> Result<Option<Box<dyn Reader>>> {
    if !cfg.fallback {
        return Ok(None);
    }
    Ok(Some(if cfg.provider == "tinyfish" {
        Box::new(Jina::new(
            crate::config::DEFAULT_JINA_BASE,
            cfg.fallback_key.clone(),
        )?)
    } else {
        let key = cfg
            .fallback_key
            .clone()
            .context("the tinyfish key is missing; that cannot happen after load_reader")?;
        Box::new(TinyFish::new(crate::config::DEFAULT_TINYFISH_BASE, key)?)
    }))
}

/// Work one claimed `fetch_page` job. The job is marked done for every terminal
/// outcome and given the queue's backoff for a rate limit or an error.
pub fn run_fetch_job(
    conn: &mut Connection,
    job: &crate::jobs::Job,
    cfg: &crate::config::Reader,
    template: Template,
    db: &Path,
) -> Result<String> {
    let payload: crate::jobs::FetchPayload = serde_json::from_str(&job.payload)
        .with_context(|| format!("job {} has a payload that is not a fetch payload", job.id))?;
    let url = payload.url;
    let primary = reader_from(cfg)?;
    let fallback = fallback_from(cfg)?;
    let mut fetcher = Fetcher::new(
        conn,
        primary.as_ref(),
        fallback.as_deref(),
        cfg.per_minute,
        cfg.fallback_per_minute,
        false,
    )?;
    let report = fetcher.fetch(conn, template, db, &url)?;
    let line = line_of(&site_key(&url), &report);
    match &report {
        // A failure that may pass goes back to the queue with its reason.
        Report::Waiting { reason, .. } => crate::jobs::fail_job(conn, job, reason)?,
        _ => crate::jobs::finish_job(conn, job)?,
    }
    Ok(line)
}

/// The host of a URL, and nothing else. A log line may say which site, never
/// which page: the page is in `fetch_state`, where it is needed.
pub fn site_key(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    if host.is_empty() {
        "unknown site".to_string()
    } else {
        host.to_ascii_lowercase()
    }
}

/// The same text with the URL swapped for its site. An error from the reader or
/// the fallback search repeats the URL, and the line may not carry it.
pub fn redact_url(text: &str, url: &str) -> String {
    text.replace(url, &site_key(url))
}

/// What one fetch job says, in words a log line may hold: the site, the
/// doc_key when there is one, and the reason. Never the URL.
fn line_of(host: &str, report: &Report) -> String {
    match report {
        Report::Article {
            doc_key,
            quality,
            chars,
            ..
        } => format!(
            "{host}: article {doc_key} ({}, {chars} characters)",
            quality.as_str()
        ),
        Report::Already { doc_key, .. } => format!("{host}: already indexed as {doc_key}"),
        Report::Refused { status, reason } => format!("{host}: {status} ({reason}), terminal"),
        Report::Substitute { doc_key, site, .. } => {
            format!("{host}: a copy from {site} stored as {doc_key}, terminal")
        }
        Report::Skipped { reason } => format!("{host}: skipped, {reason}"),
        Report::Waiting { reason, .. } => format!("{host}: {reason}, will retry"),
        Report::Failed { reason } => format!("{host}: {reason}, terminal"),
    }
}

/// Fetch one URL with one provider and no fallback. The batch path is
/// `Fetcher`; this stays for a single call in tests and small tools.
pub fn fetch_one(
    conn: &mut Connection,
    template: Template,
    reader: &dyn Reader,
    bucket: &mut Bucket,
    db: &Path,
    url: &str,
) -> Result<Report> {
    let mut fetcher = Fetcher::new(conn, reader, None, bucket.per_minute(), 0, false)?;
    fetcher.primary_bucket = bucket.clone();
    let report = fetcher.fetch(conn, template, db, url)?;
    *bucket = fetcher.primary_bucket.clone();
    Ok(report)
}

impl Bucket {
    pub fn per_minute(&self) -> u32 {
        self.per_minute
    }
}

/// `gc fetch`: one URL, or the first `queue` unresolved bookmarks.
pub fn run(
    config_path: &Path,
    db: &Path,
    url: Option<&str>,
    queue: usize,
    refresh: bool,
) -> Result<()> {
    let reader_config = crate::config::load_reader(config_path)?;
    let fetch_config = crate::config::load_fetch(config_path)?;
    let (mut conn, template) = crate::xposts::open(db)?;
    conn.execute_batch(STATE_SCHEMA)?;

    migrate(&conn)?;
    let primary = reader_from(&reader_config)?;
    let fallback = fallback_from(&reader_config)?;

    say!(info, "gc fetch");
    say!(info, "database:  {}", db.display());
    say!(
        info,
        "reader:    {} at {} ({} calls a minute, up to {} URLs a call{})",
        primary.name(),
        reader_config.base_url,
        reader_config.per_minute,
        primary.max_urls(),
        match &fallback {
            Some(fallback) => format!(
                "; fallback {} at {} calls a minute",
                fallback.name(),
                reader_config.fallback_per_minute
            ),
            None => String::new(),
        }
    );
    say!(
        info,
        "embeddings: deferred; run `gc jobs run` to embed the fetched text"
    );
    if fetch_config.fallback_by_search {
        say!(
            info,
            "search:    a walled page is searched by its title, {} copy at most",
            fetch_config.search_max_results
        );
    }
    if refresh {
        say!(
            info,
            "refresh:    a stored page is read again, and a wall removes it"
        );
    }
    say!(info,);

    let targets: Vec<String> = match url {
        Some(url) => vec![url.to_string()],
        None => {
            if queue == 0 {
                bail!("give one URL, or --queue <N> for the unresolved bookmark queue.");
            }
            crate::bookmarks::entries(&conn, true, queue)?
                .into_iter()
                .map(|entry| entry.url)
                .collect()
        }
    };
    if targets.is_empty() {
        say!(
            info,
            "nothing to fetch: the queue has no unresolved bookmark."
        );
        return Ok(());
    }

    let search: Option<Box<dyn Search>> = if fetch_config.fallback_by_search {
        let key = if reader_config.provider == "tinyfish" {
            reader_config.key.clone()
        } else {
            reader_config.fallback_key.clone()
        };
        let key = key.context(
            "`fetch.fallback_by_search` is on, so the title search needs the TinyFish key:\n\
             1. `reader.tinyfish.api_key` in the config (keep the file private)\n\
             2. the TINYFISH_API_KEY environment variable\n\
             3. `tinyfish connect`, which writes ~/.tinyfish/config.json\n\
             No request was made.",
        )?;
        Some(Box::new(TinyFishSearch::new(key)?))
    } else {
        None
    };
    let mut fetcher = Fetcher::new(
        &conn,
        primary.as_ref(),
        fallback.as_deref(),
        reader_config.per_minute,
        reader_config.fallback_per_minute,
        refresh,
    )?;
    fetcher.search = search.as_deref();
    fetcher.substitute_results = fetch_config.search_max_results;

    let mut counts = Counts::default();
    let per_call = primary
        .max_urls()
        .min(reader_config.max_urls_per_call)
        .max(1);
    let chunks: Vec<&[String]> = targets.chunks(per_call).collect();
    let mut done = 0usize;
    for chunk in &chunks {
        let results = fetcher.fetch_batch(&mut conn, template, db, chunk)?;
        for (target, report) in results {
            done += 1;
            say!(info, "[{done}/{}] {target}", targets.len());
            print_report(&report);
            counts.add(&report);
            say!(info,);
        }
    }

    say!(info,        "articles: {}, already indexed: {}, blocked: {}, bot checks: {}, thin: {}, rate limited: {}, failed: {}, skipped: {}, substitute copies: {}",
        counts.articles,
        counts.already,
        counts.blocked,
        counts.bot_checks,
        counts.thin,
        counts.waiting,
        counts.failed,
        counts.skipped,
        counts.substitutes
    );
    say!(
        info,
        "providers: tinyfish {}, jina {}",
        counts.tinyfish,
        counts.jina
    );
    Ok(())
}

fn print_report(report: &Report) {
    say!(info, "  {}", report.label());
    match report {
        Report::Article {
            doc_key,
            quality,
            chars,
            passages,
            notes,
            provider,
        } => {
            say!(
                info,
                "  stored as {doc_key} by {provider} ({}, {chars} characters, {passages} passages)",
                quality.as_str()
            );
            print_notes(notes);
        }
        Report::Already { doc_key, notes } => {
            say!(info, "  already in the index as {doc_key}");
            print_notes(notes);
        }
        Report::Refused { status, reason } => {
            say!(error, "  {status}: {reason}");
            say!(warn, "  terminal: this URL is not retried");
        }
        Report::Waiting { retry_at, reason } => {
            say!(info, "  {reason}");
            say!(info, "  next try after {}", chrono_like(*retry_at));
        }
        Report::Failed { reason } => say!(error, "  {reason}"),
        Report::Skipped { reason } => say!(warn, "  {reason}"),
        Report::Substitute {
            doc_key,
            site,
            chars,
            original,
            reason,
        } => {
            say!(info, "  {reason}");
            say!(
                info,
                "  stored a copy from {site} as {doc_key} ({chars} characters)"
            );
            say!(
                info,
                "  this is a copy of the same story, not the original: {original}"
            );
        }
    }
}

fn print_notes(notes: &[Link]) {
    if notes.is_empty() {
        say!(info, "  notes: none (no bookmark points at this URL)");
        return;
    }
    say!(info, "  notes: {}", notes.len());
    for note in notes {
        say!(info, "    {} ({})", note.title, note.doc_key);
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Counts {
    articles: usize,
    already: usize,
    blocked: usize,
    bot_checks: usize,
    thin: usize,
    waiting: usize,
    failed: usize,
    skipped: usize,
    substitutes: usize,
    tinyfish: usize,
    jina: usize,
}

impl Counts {
    fn add(&mut self, report: &Report) {
        match report {
            Report::Article { provider, .. } => {
                self.articles += 1;
                match *provider {
                    "tinyfish" => self.tinyfish += 1,
                    _ => self.jina += 1,
                }
            }
            Report::Already { .. } => self.already += 1,
            Report::Refused { status, .. } if status == "thin" => self.thin += 1,
            Report::Refused { status, .. } if status == "bot-check" => self.bot_checks += 1,
            Report::Refused { .. } => self.blocked += 1,
            Report::Waiting { .. } => self.waiting += 1,
            Report::Failed { .. } => self.failed += 1,
            Report::Skipped { .. } => self.skipped += 1,
            Report::Substitute { .. } => self.substitutes += 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fetched_line_names_the_site_and_never_the_url() {
        let report = Report::Article {
            doc_key: "web:abc123".to_string(),
            quality: Quality::Summary,
            chars: 1_200,
            passages: 3,
            notes: Vec::new(),
            provider: "tinyfish",
        };
        let url = "https://example.com/a/secret-page?token=1";
        let line = line_of(&site_key(url), &report);
        assert!(!line.contains("http"), "{line}");
        assert!(!line.contains('/'), "{line}");
        assert!(!line.contains("secret-page"), "{line}");
        assert!(line.contains("example.com"), "the site stays: {line}");
        assert!(line.contains("web:abc123"), "the doc_key stays: {line}");
        assert!(line.contains("1200"), "the characters stay: {line}");

        let refused = Report::Refused {
            status: "403".to_string(),
            reason: "a wall".to_string(),
        };
        let line = line_of(&site_key(url), &refused);
        assert!(!line.contains("http") && !line.contains('/'), "{line}");

        // An error that repeats the URL loses it too.
        let error = format!("cannot reach the reader service for {url}");
        let redacted = redact_url(&error, url);
        assert!(!redacted.contains("http"), "{redacted}");
        assert!(redacted.contains("example.com"), "{redacted}");
    }

    #[test]
    fn a_long_page_is_a_full_article() {
        let text = "word ".repeat(600);
        assert!(matches!(
            classify(&text),
            Outcome::Article {
                quality: Quality::Full,
                ..
            }
        ));
    }

    #[test]
    fn a_short_page_is_a_summary_and_a_near_empty_one_is_thin() {
        assert!(matches!(
            classify(&"word ".repeat(60)),
            Outcome::Article {
                quality: Quality::Summary,
                ..
            }
        ));
        assert_eq!(
            classify("too short"),
            Outcome::Refused {
                status: "thin",
                reason: "thin: 8 characters".to_string()
            }
        );
    }

    #[test]
    fn a_login_wall_is_a_refusal_with_its_reason() {
        assert_eq!(
            classify("Please sign in to continue reading."),
            Outcome::Refused {
                status: "blocked",
                reason: "login wall".to_string()
            }
        );
    }

    #[test]
    fn a_cloudflare_page_is_a_bot_check_at_any_length() {
        assert_eq!(
            classify("Just a moment...\nEnable JavaScript and cookies to continue"),
            Outcome::Refused {
                status: "bot-check",
                reason: "bot-check: just a moment".to_string()
            }
        );
        assert_eq!(
            classify("Attention Required! | Cloudflare"),
            Outcome::Refused {
                status: "bot-check",
                reason: "bot-check: attention required".to_string()
            }
        );
        assert!(matches!(
            classify(&format!(
                "{} checking your browser before accessing",
                "x ".repeat(3000)
            )),
            Outcome::Refused {
                status: "bot-check",
                ..
            }
        ));
    }

    #[test]
    fn the_bucket_holds_the_rate_and_never_loops() {
        let mut bucket = Bucket::new(2);
        let start = 1_000_000;
        assert!(bucket.take(start).is_none());
        assert!(bucket.take(start).is_none());
        let wait = bucket.take(start).unwrap();
        assert_eq!(wait, 60);
        let later = start + 61;
        assert!(bucket.take(later).is_none());
    }

    #[test]
    fn a_bucket_window_survives_a_second_run() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(STATE_SCHEMA).unwrap();
        let start = 1_000_000;
        let mut first = Bucket::load(&conn, "tinyfish", 2, start).unwrap();
        assert!(first.take(start).is_none());
        assert!(first.take(start).is_none());
        first.save(&conn, "tinyfish").unwrap();

        // A second run in the same minute must not start a fresh window.
        let mut second = Bucket::load(&conn, "tinyfish", 2, start + 5).unwrap();
        assert_eq!(second.take(start + 5), Some(55));
        // A run in the next minute starts one.
        let mut third = Bucket::load(&conn, "tinyfish", 2, start + 61).unwrap();
        assert!(third.take(start + 61).is_none());
    }

    #[test]
    fn backoff_honours_the_service_then_doubles() {
        assert_eq!(backoff(1, Some(7)), 7);
        assert_eq!(backoff(1, None), 60);
        assert_eq!(backoff(2, None), 120);
        assert_eq!(backoff(3, None), 240);
        assert_eq!(backoff(9, None), 480);
    }

    #[test]
    fn tracking_parameters_do_not_split_a_page() {
        assert_eq!(
            text::match_url("https://a.com/x?utm_source=tw&utm_medium=social"),
            "https://a.com/x"
        );
        assert_eq!(
            text::match_url("https://a.com/x?id=7&utm_source=tw"),
            "https://a.com/x?id=7"
        );
        assert_ne!(
            text::match_url("https://a.com/x?id=7"),
            text::match_url("https://a.com/x?id=8")
        );
    }

    #[test]
    fn a_per_url_error_is_retryable_only_for_429_and_5xx() {
        assert!(ProviderError::retryable(Some(429)));
        assert!(ProviderError::retryable(Some(503)));
        assert!(!ProviderError::retryable(Some(404)));
        assert!(!ProviderError::retryable(None));
    }
}
