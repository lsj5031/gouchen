//! The RSS source: OPML import, conditional GET, and an incremental indexer.
//!
//! One row per (feed, entry), keyed `rss:<feed id>:<entry id>`. The feed's own
//! validators (ETag, Last-Modified), its next poll time and its failure state
//! live in `feed_state`, beside the articles in `documents`.
//!
//! Text is chunked and embedded by the same code as the other sources
//! (the tokenizer rule). A feed is fetched and parsed before the write
//! transaction opens, and the documents, passages, vectors, FTS rows and the
//! feed state all commit together.

use anyhow::{bail, Context, Result};
use feed_rs::parser;
use quick_xml::events::Event;
use quick_xml::Reader;
use reqwest::blocking::Client as HttpClient;
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::phase0::embed::{self, Template};
use crate::phase0::text;

/// `documents.source` and `passages.source` for this connector.
pub const SOURCE: &str = "rss";
/// The entry carried full text from the feed.
pub const MARKUP_CONTENT: &str = "rss-content";
/// The entry carried only a summary; it is not the full article.
pub const MARKUP_SUMMARY: &str = "rss-summary";
/// The entry was a stub, and the article was fetched for it. The body is the
/// page, not the feed, and a poll never puts the stub back.
pub const MARKUP_ARTICLE: &str = "rss-article";

const MAX_BODY_BYTES: usize = 5 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_INTERVAL_MINUTES: u32 = 60;
const THROTTLE: Duration = Duration::from_secs(2);

pub const FEED_STATE_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS feed_state (
    feed_id        TEXT PRIMARY KEY,
    etag           TEXT,
    last_modified  TEXT,
    next_poll_at   INTEGER NOT NULL DEFAULT 0,
    fail_count     INTEGER NOT NULL DEFAULT 0,
    last_error     TEXT,
    updated_at     TEXT NOT NULL
);
";

/// One `type: rss` entry in the config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedConfig {
    /// Persistent identity. A rename or a moved URL keeps it.
    pub id: String,
    pub name: String,
    pub url: String,
    pub interval_minutes: u32,
}

/// One feed as an OPML export names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedEntry {
    pub title: String,
    pub url: String,
}

/// The feed's stored validators and schedule.
#[derive(Debug, Default, Clone)]
pub struct FeedState {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub next_poll_at: i64,
    pub fail_count: i64,
    pub last_error: Option<String>,
}

/// One conditional GET.
#[derive(Debug, Clone)]
pub struct Request {
    pub url: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

/// What came back. `status` is the final status after redirects.
#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub body: Vec<u8>,
    pub final_url: String,
}

/// The network, behind a trait so tests run offline.
pub trait Fetch {
    fn get(&self, request: &Request) -> Result<Response>;
}

#[derive(Debug, Default, Clone)]
pub struct Report {
    pub entries: usize,
    pub added: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub passages: usize,
    pub summary_only: usize,
    pub empty: usize,
    /// Page fetches queued for entries that carried no article.
    pub queued: usize,
}

#[derive(Debug)]
pub enum Sync {
    Updated(Report),
    NotModified { next_poll_at: i64 },
}

/// A feed's document as this connector writes it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Doc {
    doc_key: String,
    external_id: String,
    title: String,
    body: String,
    markup: &'static str,
    url: Option<String>,
    created: Option<String>,
    updated: Option<String>,
}

/// OPML capture: every `outline` with an `xmlUrl`, in document order.
pub fn parse_opml(xml: &str) -> Result<Vec<FeedEntry>> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut feeds = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) | Ok(Event::Empty(event))
                if event.name().as_ref().eq_ignore_ascii_case("outline") =>
            {
                let mut url = None;
                let mut title = None;
                for attribute in event.attributes().flatten() {
                    let key = attribute.key.as_ref().to_ascii_lowercase();
                    let value = clean_text(&attribute.value);
                    match key.as_str() {
                        "xmlurl" => url = Some(value),
                        "text" | "title" => title = Some(value),
                        _ => {}
                    }
                }
                if let Some(url) = url {
                    let url = url.trim().to_string();
                    if !url.is_empty() {
                        feeds.push(FeedEntry {
                            title: title.unwrap_or_default().trim().to_string(),
                            url,
                        });
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(error) => bail!("the OPML could not be read: {error}"),
            _ => {}
        }
    }
    if feeds.is_empty() {
        bail!("the OPML holds no `outline` with an `xmlUrl`");
    }
    Ok(feeds)
}

/// The persistent id for a feed URL. The first 12 hex characters of its SHA-256.
pub fn feed_id(url: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(url.trim().as_bytes());
    let digest = format!("{:x}", hasher.finalize());
    digest[..12].to_string()
}

fn yaml_key<'a>(value: &'a serde_yaml::Value, key: &str) -> Option<&'a serde_yaml::Value> {
    value
        .as_mapping()?
        .get(serde_yaml::Value::String(key.to_string()))
}

fn yaml_str(value: &serde_yaml::Value, key: &str) -> Option<String> {
    yaml_key(value, key)?
        .as_str()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

/// Merge OPML feeds into `sources.yaml`. A feed already in the file, by URL or
/// by name, keeps its `id`; a new one gets the hash of its URL. Other keys and
/// entries stay as they are.
pub fn merge_into_config(path: &Path, feeds: &[FeedEntry]) -> Result<(usize, usize)> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read config file {}", path.display()))?;
    let mut value: serde_yaml::Value = serde_yaml::from_str(&text)
        .with_context(|| format!("cannot parse config file {} as YAML", path.display()))?;

    let mapping = value
        .as_mapping_mut()
        .context("the config file is not a YAML mapping")?;
    if !mapping.contains_key(serde_yaml::Value::String("sources".into())) {
        mapping.insert(
            serde_yaml::Value::String("sources".into()),
            serde_yaml::Value::Sequence(Vec::new()),
        );
    }
    let sources = mapping
        .get_mut(serde_yaml::Value::String("sources".into()))
        .and_then(|value| value.as_sequence_mut())
        .context("`sources` in the config file is not a list")?;

    let mut added = 0usize;
    let mut existing = 0usize;
    for feed in feeds {
        let url = feed.url.trim().to_string();
        if url.is_empty() {
            continue;
        }
        let title = if feed.title.trim().is_empty() {
            url.clone()
        } else {
            feed.title.trim().to_string()
        };
        let found = sources.iter_mut().find(|entry| {
            yaml_str(entry, "url").as_deref() == Some(url.as_str())
                || (yaml_str(entry, "type").as_deref() == Some("rss")
                    && yaml_str(entry, "name").as_deref() == Some(title.as_str()))
        });
        match found {
            Some(entry) => {
                existing += 1;
                let map = entry
                    .as_mapping_mut()
                    .context("a `sources` entry is not a YAML mapping")?;
                map.insert("type".into(), "rss".into());
                map.insert("name".into(), title.into());
                map.insert("url".into(), url.clone().into());
                if !map.contains_key(serde_yaml::Value::String("id".into())) {
                    map.insert("id".into(), feed_id(&url).into());
                }
            }
            None => {
                added += 1;
                let mut map = serde_yaml::Mapping::new();
                map.insert("type".into(), "rss".into());
                map.insert("id".into(), feed_id(&url).into());
                map.insert("name".into(), title.into());
                map.insert("url".into(), url.clone().into());
                sources.push(serde_yaml::Value::Mapping(map));
            }
        }
    }

    let mut out = serde_yaml::to_string(&value).context("cannot write the config back as YAML")?;
    // Keep the comment lines that sat just above `sources:` in the old file.
    if let Some(block) = comments_before(&text, "sources:") {
        out = out.replace("\nsources:", &format!("\n{block}sources:"));
    }
    std::fs::write(path, out)
        .with_context(|| format!("cannot write config file {}", path.display()))?;
    Ok((added, existing))
}

/// The comment and blank lines immediately above `key` in `text`.
fn comments_before(text: &str, key: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let at = lines.iter().position(|line| line.trim_end() == key)?;
    let mut start = at;
    while start > 0 {
        let line = lines[start - 1].trim();
        if line.is_empty() || line.starts_with('#') {
            start -= 1;
        } else {
            break;
        }
    }
    if start == at {
        return None;
    }
    Some(format!("{}\n", lines[start..at].join("\n")))
}

/// Read the `type: rss` entries. Missing `id` or `url`, and a repeated `id`,
/// are clear errors.
pub fn load_rss(path: &Path) -> Result<Vec<FeedConfig>> {
    let text = std::fs::read_to_string(path).with_context(|| {
        format!(
            "cannot read config file {}\nExpected a sources.yaml with a `sources` list.",
            path.display()
        )
    })?;
    let value: serde_yaml::Value = serde_yaml::from_str(&text)
        .with_context(|| format!("cannot parse config file {} as YAML", path.display()))?;
    let sources = yaml_key(&value, "sources")
        .and_then(|value| value.as_sequence())
        .cloned()
        .unwrap_or_default();

    let mut feeds: Vec<FeedConfig> = Vec::new();
    // The id and the place of its source entry, so a shared id can name both
    // places without printing either address.
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for (index, entry) in sources.iter().enumerate() {
        if yaml_str(entry, "type").as_deref() != Some("rss") {
            continue;
        }
        let url = yaml_str(entry, "url").with_context(|| {
            format!(
                "sources[{index}] (`type: rss`) in {} has no `url`.\nGive it the feed address.",
                path.display()
            )
        })?;
        let id = yaml_str(entry, "id").with_context(|| {
            format!(
                "sources[{index}] (`type: rss`) in {} has no `id`.\n\
                 The id is what keeps the feed's state when it is renamed; run \
                 `gc rss opml <file>` to add it.",
                path.display()
            )
        })?;
        if !id.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            bail!(
                "sources[{index}] in {} has id `{id}`. Use lowercase hex, letters and dashes only.",
                path.display()
            );
        }
        if let Some(previous_index) = seen.get(&id) {
            bail!(
                "two `type: rss` sources in {} share the id `{id}` (sources {previous_index} \
                 and {index}).\nEach feed needs its own id.",
                path.display()
            );
        }
        // The id, not the URL: a feed with no name says its line with a word a
        // log file may hold.
        let name = yaml_str(entry, "name").unwrap_or_else(|| id.clone());
        let interval = yaml_key(entry, "interval_minutes")
            .and_then(|value| value.as_u64())
            .map(|minutes| minutes.clamp(5, 24 * 60) as u32)
            .unwrap_or(DEFAULT_INTERVAL_MINUTES);
        seen.insert(id.clone(), index);
        feeds.push(FeedConfig {
            id,
            name,
            url,
            interval_minutes: interval,
        });
    }
    Ok(feeds)
}

/// Open the index and create what this source needs.
pub fn open(db: &Path) -> Result<(Connection, Template)> {
    let (conn, template) = crate::xposts::open(db)?;
    conn.execute_batch(FEED_STATE_SCHEMA)?;
    Ok((conn, template))
}

pub fn state_of(conn: &Connection, feed_id: &str) -> Result<FeedState> {
    let state = conn
        .query_row(
            "SELECT etag, last_modified, next_poll_at, fail_count, last_error
             FROM feed_state WHERE feed_id = ?1",
            params![feed_id],
            |row| {
                Ok(FeedState {
                    etag: row.get(0)?,
                    last_modified: row.get(1)?,
                    next_poll_at: row.get(2)?,
                    fail_count: row.get(3)?,
                    last_error: row.get(4)?,
                })
            },
        )
        .optional()?;
    Ok(state.unwrap_or_default())
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn schedule_next(interval_minutes: u32) -> i64 {
    let base = i64::from(interval_minutes) * 60;
    let spread = base / 10;
    let noise = (now_unix().unsigned_abs() % spread.unsigned_abs().max(1)) as i64;
    now_unix() + base - spread + noise
}

fn record_failure(conn: &Connection, feed_id: &str, error: &str) -> Result<i64> {
    let state = state_of(conn, feed_id)?;
    let fail_count = state.fail_count + 1;
    let wait = match fail_count {
        0 | 1 => 3600,
        2 => 7200,
        3 => 14400,
        _ => 86400,
    };
    let next = now_unix() + wait;
    conn.execute(
        "INSERT INTO feed_state (feed_id, next_poll_at, fail_count, last_error, updated_at)
         VALUES (?1, ?2, ?3, ?4, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
         ON CONFLICT(feed_id) DO UPDATE SET
            next_poll_at = excluded.next_poll_at,
            fail_count = excluded.fail_count,
            last_error = excluded.last_error,
            updated_at = excluded.updated_at",
        params![feed_id, next, fail_count, error],
    )?;
    Ok(fail_count)
}

fn record_success(
    conn: &Connection,
    feed_id: &str,
    validators: (&Option<String>, &Option<String>),
    next: i64,
) -> Result<()> {
    conn.execute(
        "INSERT INTO feed_state
            (feed_id, etag, last_modified, next_poll_at, fail_count, last_error, updated_at)
         VALUES (?1, ?2, ?3, ?4, 0, NULL, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
         ON CONFLICT(feed_id) DO UPDATE SET
            etag = coalesce(excluded.etag, feed_state.etag),
            last_modified = coalesce(excluded.last_modified, feed_state.last_modified),
            next_poll_at = excluded.next_poll_at,
            fail_count = 0,
            last_error = NULL,
            updated_at = excluded.updated_at",
        params![feed_id, validators.0, validators.1, next],
    )?;
    Ok(())
}

/// Character check for one address: public only.
fn is_public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                return false;
            }
            let first = v6.segments()[0];
            // fc00::/7 (unique local) and fe80::/10 (link local).
            !(first & 0xfe00 == 0xfc00 || first & 0xffc0 == 0xfe80)
        }
    }
}

fn is_public_v4(address: Ipv4Addr) -> bool {
    let octets = address.octets();
    !(address.is_loopback()
        || address.is_private()
        || address.is_link_local()
        || address.is_broadcast()
        || address.is_unspecified()
        || address.is_multicast()
        || (octets[0] == 100 && (64..=127).contains(&octets[1])))
}

/// Parse a URL and refuse one that could reach this machine or a local network.
/// The host is resolved now, and every address it answers with must be public.
pub fn check_url(url: &str) -> Result<reqwest::Url> {
    let parsed = reqwest::Url::parse(url).with_context(|| format!("`{url}` is not a URL"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!("`{url}` does not use http or https, so it is refused");
    }
    let host = parsed.host_str().context("the URL has no host")?;
    if let Ok(address) = host.parse::<IpAddr>() {
        if !is_public(address) {
            bail!("`{url}` points at a private or local address, so it is refused");
        }
        return Ok(parsed);
    }
    let port = parsed.port_or_known_default().unwrap_or(80);
    let addresses: Vec<_> = (host, port)
        .to_socket_addrs()
        .with_context(|| format!("`{host}` cannot be resolved"))?
        .collect();
    if addresses.is_empty() {
        bail!("`{host}` resolves to no address");
    }
    for address in addresses {
        if !is_public(address.ip()) {
            bail!(
                "`{url}` resolves to {}, a private or local address, so it is refused",
                address.ip()
            );
        }
    }
    Ok(parsed)
}

/// The real network. Redirects are followed by hand so each hop is checked.
pub struct HttpFetch {
    client: HttpClient,
}

impl HttpFetch {
    pub fn new() -> Result<Self> {
        let client = HttpClient::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .gzip(true)
            .user_agent("gouchen/0.1 (+local corpus reader)")
            .build()
            .context("cannot build the HTTP client")?;
        Ok(Self { client })
    }
}

/// A status that moves the request to another URL. `304 Not Modified` is not one
/// of them: it is the answer to a conditional GET, and it has no Location.
pub fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

fn header(response: &reqwest::blocking::Response, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

impl Fetch for HttpFetch {
    fn get(&self, request: &Request) -> Result<Response> {
        let mut url = check_url(&request.url)?;
        for _hop in 0..=MAX_REDIRECTS {
            let mut builder = self.client.get(url.clone());
            if let Some(etag) = &request.etag {
                builder = builder.header("If-None-Match", etag);
            }
            if let Some(since) = &request.last_modified {
                builder = builder.header("If-Modified-Since", since);
            }
            let response = builder
                .send()
                .with_context(|| format!("cannot reach {url}"))?;
            let status = response.status().as_u16();
            if is_redirect(status) {
                let location = header(&response, "location")
                    .with_context(|| format!("{url} redirected without a Location"))?;
                let next = url
                    .join(&location)
                    .context("the redirect target is not a URL")?;
                url = check_url(next.as_str())?;
                continue;
            }
            let etag = header(&response, "etag");
            let last_modified = header(&response, "last-modified");
            let mut body = Vec::new();
            response
                .take((MAX_BODY_BYTES + 1) as u64)
                .read_to_end(&mut body)
                .with_context(|| format!("cannot read the body of {url}"))?;
            check_size(body.len())?;
            return Ok(Response {
                status,
                etag,
                last_modified,
                body,
                final_url: url.to_string(),
            });
        }
        bail!("{} redirected more than {MAX_REDIRECTS} times", request.url)
    }
}

/// Refuse a response larger than the cap.
pub fn check_size(len: usize) -> Result<()> {
    if len > MAX_BODY_BYTES {
        bail!("the response is {len} bytes, over the {MAX_BODY_BYTES}-byte cap");
    }
    Ok(())
}

/// Plain text from feed HTML: tags removed, common entities decoded, runs of
/// blank lines collapsed. No article extraction happens here.
pub fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    loop {
        let Some(at) = rest.find('<') else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let lower = rest.to_ascii_lowercase();
        let mut skipped = false;
        for (open, close) in [("<script", "</script>"), ("<style", "</style>")] {
            if lower.starts_with(open) {
                match lower.find(close) {
                    Some(end) => rest = &rest[end + close.len()..],
                    None => return clean_text(&out),
                }
                skipped = true;
                break;
            }
        }
        if skipped {
            continue;
        }
        let Some(end) = rest.find('>') else {
            break;
        };
        let tag = rest[..=end].to_ascii_lowercase();
        if tag.starts_with("</p")
            || tag.starts_with("</div")
            || tag.starts_with("</li")
            || tag.starts_with("<br")
            || tag.starts_with("</h")
        {
            out.push('\n');
        }
        rest = &rest[end + 1..];
    }
    clean_text(&out)
}

fn clean_text(text: &str) -> String {
    let decoded = text
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'");
    let mut lines: Vec<String> = Vec::new();
    for line in decoded.lines() {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() {
            if lines.last().is_some_and(|last| !last.is_empty()) {
                lines.push(String::new());
            }
        } else {
            lines.push(line);
        }
    }
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    lines.join("\n").trim().to_string()
}

/// The entry's stable id: its guid, else its link, else a hash of title+date.
fn entry_id(id: &str, link: &str, title: &str, date: &str) -> String {
    let id = id.trim();
    if !id.is_empty() {
        return id.to_string();
    }
    let link = link.trim();
    if !link.is_empty() {
        return link.to_string();
    }
    let mut hasher = Sha256::new();
    hasher.update(format!("{title}\u{1f}{date}").as_bytes());
    format!("{:x}", hasher.finalize())[..16].to_string()
}

fn docs_from_feed(xml: &[u8], feed_id: &str, limit: usize) -> Result<Vec<Doc>> {
    let feed = parser::parse(xml).context("the response is not a feed")?;
    let mut docs = Vec::new();
    for entry in feed.entries {
        if docs.len() >= limit {
            break;
        }
        let link = entry
            .links
            .first()
            .map(|link| link.href.clone())
            .unwrap_or_default();
        let title = entry
            .title
            .map(|title| clean_text(&title.content))
            .unwrap_or_default();
        let published = entry
            .published
            .or(entry.updated)
            .map(|date| date.timestamp().to_string());
        let content = entry
            .content
            .and_then(|content| content.body)
            .map(|html| text::clean_body(&html_to_text(&html)))
            .filter(|text| !text.is_empty());
        let (body, markup) = match content {
            Some(text) => (text, MARKUP_CONTENT),
            None => {
                let summary = entry
                    .summary
                    .map(|summary| text::clean_body(&html_to_text(&summary.content)))
                    .unwrap_or_default();
                (summary, MARKUP_SUMMARY)
            }
        };
        if body.trim().is_empty() {
            continue;
        }
        let id = entry_id(&entry.id, &link, &title, published.as_deref().unwrap_or(""));
        docs.push(Doc {
            doc_key: format!("{}:{}:{}", SOURCE, feed_id, id),
            external_id: id,
            title: if title.is_empty() {
                format!("rss entry {}", &link)
            } else {
                title
            },
            body,
            markup,
            url: (!link.trim().is_empty()).then_some(link),
            created: published.clone(),
            updated: published,
        });
    }
    Ok(docs)
}

fn existing(conn: &Connection, feed_id: &str) -> Result<BTreeMap<String, Doc>> {
    let prefix = format!("{}:{}:", SOURCE, feed_id);
    let mut stmt = conn.prepare(
        "SELECT doc_key, external_id, title, body, markup, source_url, created, updated
         FROM documents WHERE doc_key LIKE ?1",
    )?;
    let rows = stmt.query_map(params![format!("{prefix}%")], |row| {
        let markup: String = row.get(4)?;
        Ok(Doc {
            doc_key: row.get(0)?,
            external_id: row.get(1)?,
            title: row.get(2)?,
            body: row.get(3)?,
            markup: match markup.as_str() {
                MARKUP_SUMMARY => MARKUP_SUMMARY,
                MARKUP_ARTICLE => MARKUP_ARTICLE,
                _ => MARKUP_CONTENT,
            },
            url: row.get(5)?,
            created: row.get(6)?,
            updated: row.get(7)?,
        })
    })?;
    let mut out = BTreeMap::new();
    for row in rows {
        let doc = row?;
        out.insert(doc.doc_key.clone(), doc);
    }
    Ok(out)
}

fn passage_count(conn: &Connection, doc_key: &str) -> Result<i64> {
    let count = conn.query_row(
        "SELECT count(*) FROM passages WHERE doc_key = ?1",
        params![doc_key],
        |row| row.get(0),
    )?;
    Ok(count)
}

/// Fetch, parse and index one feed. The fetch and parse happen before the
/// transaction; documents, passages, FTS rows, one `embed_document` job per
/// changed document and the feed state commit together at the end. Embedding is
/// left to `gc jobs run`, so a slow or stopped server cannot stall the poll.
pub fn sync_feed(
    conn: &mut Connection,
    feed: &FeedConfig,
    fetch: &dyn Fetch,
    template: Template,
    limit: usize,
    attempts: u32,
) -> Result<Sync> {
    sync_feed_with(conn, feed, fetch, template, limit, attempts, None)
}

/// The same poll, with a cap on the page fetches it may queue for entries that
/// carried a stub instead of an article. `None` queues nothing.
#[allow(clippy::too_many_arguments)]
pub fn sync_feed_with(
    conn: &mut Connection,
    feed: &FeedConfig,
    fetch: &dyn Fetch,
    template: Template,
    limit: usize,
    attempts: u32,
    fetch_cap: Option<usize>,
) -> Result<Sync> {
    let state = state_of(conn, &feed.id)?;
    let request = Request {
        url: feed.url.clone(),
        etag: state.etag.clone(),
        last_modified: state.last_modified.clone(),
    };

    let mut last_error = None;
    let mut response = None;
    for attempt in 0..attempts.max(1) {
        match fetch.get(&request) {
            Ok(answer) => {
                response = Some(answer);
                break;
            }
            Err(error) => {
                last_error = Some(format!("{error:#}"));
                if attempt + 1 < attempts.max(1) {
                    std::thread::sleep(Duration::from_secs(1 << attempt));
                }
            }
        }
    }
    let Some(response) = response else {
        // A reader's error repeats the URL, and this text goes into the log and
        // into `feed_state`; the site is what those two may hold.
        let message = crate::fetch::redact_url(
            &last_error.unwrap_or_else(|| "the fetch failed".into()),
            &feed.url,
        );
        record_failure(conn, &feed.id, &message)?;
        bail!("{}: {message}", feed.name);
    };

    if response.status == 304 {
        let next = schedule_next(feed.interval_minutes);
        record_success(
            conn,
            &feed.id,
            (&response.etag, &response.last_modified),
            next,
        )?;
        return Ok(Sync::NotModified { next_poll_at: next });
    }
    if !(200..300).contains(&response.status) {
        let message = format!("{} returned HTTP {}", feed.name, response.status);
        record_failure(conn, &feed.id, &message)?;
        bail!("{message}");
    }

    let docs = match docs_from_feed(&response.body, &feed.id, limit) {
        Ok(docs) => docs,
        Err(error) => {
            let message = format!("{}: {error:#}", feed.name);
            record_failure(conn, &feed.id, &message)?;
            bail!("{message}");
        }
    };

    let known = existing(conn, &feed.id)?;
    let mut report = Report {
        entries: docs.len(),
        ..Default::default()
    };
    let mut changed: Vec<usize> = Vec::new();
    for (index, doc) in docs.iter().enumerate() {
        if doc.markup == MARKUP_SUMMARY {
            report.summary_only += 1;
        }
        match known.get(&doc.doc_key) {
            // The page was fetched for this entry. The article is the better
            // body, so a poll leaves it alone; `gc fetch --refresh` is the way
            // to read the page again.
            Some(old) if old.markup == MARKUP_ARTICLE => {
                report.unchanged += 1;
            }
            None => {
                report.added += 1;
                changed.push(index);
            }
            Some(old) if old != doc => {
                report.updated += 1;
                changed.push(index);
            }
            Some(_) => {
                if passage_count(conn, &doc.doc_key)? == 0 {
                    report.updated += 1;
                    changed.push(index);
                } else {
                    report.unchanged += 1;
                }
            }
        }
    }
    report.empty = docs.iter().filter(|doc| doc.body.trim().is_empty()).count();

    // Chunk before the write transaction. Embedding is left to `gc jobs run`.
    let mut plan: Vec<(usize, Vec<String>)> = Vec::new();
    for index in &changed {
        let doc = &docs[*index];
        let pieces = embed::chunk(&doc.body, embed::TARGET_CHARS, embed::OVERLAP_CHARS);
        if pieces.is_empty() {
            continue;
        }
        plan.push((*index, pieces));
    }

    let next = schedule_next(feed.interval_minutes);
    let tx = conn.transaction()?;
    {
        let mut old_passages =
            tx.prepare("SELECT id, title, body FROM passages WHERE doc_key = ?1")?;
        let mut fts_passage_delete = tx.prepare(
            "INSERT INTO passages_fts(passages_fts, rowid, title, body)
             VALUES ('delete', ?1, ?2, ?3)",
        )?;
        let mut drop_vec = tx.prepare("DELETE FROM passage_vec WHERE rowid = ?1")?;
        let mut drop_passages = tx.prepare("DELETE FROM passages WHERE doc_key = ?1")?;
        let mut upsert = tx.prepare(
            "INSERT INTO documents (doc_key, source, external_id, title, body, markup,
                text_bytes, chars, han_chars, is_empty, is_bookmark, source_url,
                parent_id, created, updated)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
             ON CONFLICT(doc_key) DO UPDATE SET
                source = excluded.source,
                external_id = excluded.external_id,
                title = excluded.title,
                body = excluded.body,
                markup = excluded.markup,
                text_bytes = excluded.text_bytes,
                chars = excluded.chars,
                han_chars = excluded.han_chars,
                is_empty = excluded.is_empty,
                is_bookmark = excluded.is_bookmark,
                source_url = excluded.source_url,
                parent_id = excluded.parent_id,
                created = excluded.created,
                updated = excluded.updated",
        )?;
        let mut add_passage = tx.prepare(
            "INSERT INTO passages (doc_key, source, title, body, ordinal)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        let mut fts_passage_insert =
            tx.prepare("INSERT INTO passages_fts(rowid, title, body) VALUES (?1, ?2, ?3)")?;
        for (index, pieces) in &plan {
            let doc = &docs[*index];

            let passages: Vec<(i64, String, String)> = old_passages
                .query_map(params![doc.doc_key], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect::<Result<_, _>>()?;
            for (id, title, body) in &passages {
                fts_passage_delete.execute(params![id, title, body])?;
                drop_vec.execute(params![id])?;
            }
            drop_passages.execute(params![doc.doc_key])?;

            let (han, chars) = text::counts(&doc.body);
            upsert.execute(params![
                doc.doc_key,
                SOURCE,
                doc.external_id,
                doc.title,
                doc.body,
                doc.markup,
                doc.body.len() as i64,
                chars as i64,
                han as i64,
                i64::from(doc.body.trim().is_empty()),
                i64::from(text::is_bookmark(&doc.body)),
                doc.url,
                feed.id,
                doc.created,
                doc.updated,
            ])?;
            for (ordinal, piece) in pieces.iter().enumerate() {
                add_passage.execute(params![
                    doc.doc_key,
                    SOURCE,
                    doc.title,
                    piece,
                    ordinal as i64
                ])?;
                let id = tx.last_insert_rowid();
                fts_passage_insert.execute(params![id, doc.title, piece])?;
                report.passages += 1;
            }
            crate::jobs::enqueue(&tx, &doc.doc_key, template)?;
        }

        record_success(
            &tx,
            &feed.id,
            (&response.etag, &response.last_modified),
            next,
        )?;
    }
    tx.commit()?;
    if let Some(cap) = fetch_cap {
        report.queued = queue_stub_fetches(conn, &docs, &known, cap)?;
    }
    Ok(Sync::Updated(report))
}

/// Queue a page fetch for each entry that carried no article, at most `cap` of
/// them. The URL is the entry's own link, which is the article for every feed
/// that links out; the link a feed puts in its summary is never read.
fn queue_stub_fetches(
    conn: &Connection,
    docs: &[Doc],
    known: &BTreeMap<String, Doc>,
    cap: usize,
) -> Result<usize> {
    let mut queued = 0usize;
    for doc in docs {
        if queued >= cap {
            break;
        }
        if doc.markup != MARKUP_SUMMARY {
            continue;
        }
        let Some(url) = doc.url.as_deref() else {
            continue;
        };
        if !url.starts_with("http://") && !url.starts_with("https://") {
            continue;
        }
        // A Hacker News text post links to its own item page: a comment thread,
        // not the article. The entry's link is the only URL a fetch may use,
        // and an item page must never be it.
        if crate::fetch::is_item_page(url) {
            continue;
        }
        // A body with a line of text is a summary. A stub is not the entry.
        if text::counts(&doc.body).1 >= crate::fetch::MIN_CHARS {
            continue;
        }
        if known
            .get(&doc.doc_key)
            .is_some_and(|old| old.markup == MARKUP_ARTICLE)
        {
            continue;
        }
        if crate::fetch::url_is_terminal(conn, url)? {
            continue;
        }
        // The queue holds canonical URLs, so two spellings of one page are one job.
        if crate::jobs::enqueue_fetch(conn, &text::match_url(url))? {
            queued += 1;
        }
    }
    Ok(queued)
}

/// `gc rss opml`: report the feeds, and with `--write` add them to the config.
pub fn run_opml(file: &Path, config: &Path, write: bool) -> Result<()> {
    let xml = std::fs::read_to_string(file)
        .with_context(|| format!("cannot read OPML file {}", file.display()))?;
    let feeds = parse_opml(&xml)?;
    let mut unique: Vec<FeedEntry> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for feed in &feeds {
        if seen.insert(feed.url.clone()) {
            unique.push(feed.clone());
        }
    }
    say!(info, "gc rss opml");
    say!(info, "file:    {}", file.display());
    say!(info, "config:  {}", config.display());
    say!(
        info,
        "feeds:   {} in the file, {} unique",
        feeds.len(),
        unique.len()
    );
    for feed in unique.iter().take(10) {
        say!(info, "  {:<12} {}", feed_id(&feed.url), feed.title);
    }
    if unique.len() > 10 {
        say!(info, "  ... {} more", unique.len() - 10);
    }
    if write {
        let (added, existing) = merge_into_config(config, &unique)?;
        say!(
            info,
            "config updated: {added} added, {existing} already known"
        );
    } else {
        say!(
            info,
            "nothing written; add --write to merge these into the config"
        );
    }
    Ok(())
}

/// The status of a URL that answered with an HTTP error, from a recorded error.
fn http_status(text: &str) -> Option<u16> {
    let marker = "returned http ";
    let at = text.find(marker)? + marker.len();
    let digits: String = text[at..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

/// Why a feed stopped working. `Terminal` means another try will not help.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    Terminal,
    Transient,
}

/// Split a recorded `last_error` into terminal and transient. A 403, 404 or 410,
/// a body that is not a feed, and a domain that no longer resolves are terminal.
/// A timeout, a reset, a 429, a 5xx and a temporary DNS failure are transient.
/// Anything unknown counts as transient, so prune keeps it.
pub fn classify_failure(last_error: &str) -> FailureKind {
    let text = last_error.to_ascii_lowercase();
    for marker in [
        "timed out",
        "timeout",
        "connection reset",
        "connection refused",
        "connection closed",
        "broken pipe",
        "temporary failure",
        "try again",
        "too many requests",
        "unexpected eof",
    ] {
        if text.contains(marker) {
            return FailureKind::Transient;
        }
    }
    if let Some(status) = http_status(&text) {
        return match status {
            403 | 404 | 410 => FailureKind::Terminal,
            _ => FailureKind::Transient,
        };
    }
    if text.contains("not a feed") || text.contains("unable to parse feed") {
        return FailureKind::Terminal;
    }
    for marker in [
        "nodename nor servname",
        "no such host",
        "nxdomain",
        "name or service not known",
        "cannot be resolved",
        "failed to lookup",
    ] {
        if text.contains(marker) {
            return FailureKind::Terminal;
        }
    }
    FailureKind::Transient
}

/// One feed that prune looked at, with its recorded error.
#[derive(Debug, Clone)]
pub struct Pruned {
    pub feed: FeedConfig,
    pub error: String,
}

#[derive(Debug, Default)]
pub struct PruneReport {
    /// Feeds with a terminal error; these leave the config.
    pub removed: Vec<Pruned>,
    /// Feeds with a transient error; these stay.
    pub transient: Vec<Pruned>,
    /// Feeds with no recorded failure.
    pub healthy: usize,
    pub documents: i64,
    pub passages: i64,
    pub feeds_before: usize,
    pub feeds_after: usize,
}

fn feed_counts(conn: &Connection, feed_id: &str) -> Result<(i64, i64)> {
    let documents = conn.query_row(
        "SELECT count(*) FROM documents WHERE source = ?1 AND parent_id = ?2",
        params![SOURCE, feed_id],
        |row| row.get(0),
    )?;
    let passages = conn.query_row(
        "SELECT count(*) FROM passages WHERE doc_key LIKE ?1",
        params![format!("{}:{}:%", SOURCE, feed_id)],
        |row| row.get(0),
    )?;
    Ok((documents, passages))
}

/// Drop the `type: rss` entries whose `id` is in `ids`. Other entries and the
/// comments above `sources:` stay as they are.
fn remove_from_config(path: &Path, ids: &BTreeSet<String>) -> Result<usize> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read config file {}", path.display()))?;
    let mut value: serde_yaml::Value = serde_yaml::from_str(&text)
        .with_context(|| format!("cannot parse config file {} as YAML", path.display()))?;
    let removed = {
        let mapping = value
            .as_mapping_mut()
            .context("the config file is not a YAML mapping")?;
        let sources = mapping
            .get_mut(serde_yaml::Value::String("sources".into()))
            .and_then(|value| value.as_sequence_mut())
            .context("`sources` in the config file is not a list")?;
        let before = sources.len();
        sources.retain(|entry| {
            if yaml_str(entry, "type").as_deref() != Some("rss") {
                return true;
            }
            match yaml_str(entry, "id") {
                Some(id) => !ids.contains(&id),
                None => true,
            }
        });
        before - sources.len()
    };
    if removed == 0 {
        return Ok(0);
    }
    let mut out = serde_yaml::to_string(&value).context("cannot write the config back as YAML")?;
    if let Some(block) = comments_before(&text, "sources:") {
        out = out.replace("\nsources:", &format!("\n{block}sources:"));
    }
    std::fs::write(path, out)
        .with_context(|| format!("cannot write config file {}", path.display()))?;
    Ok(removed)
}

/// Remove the feeds whose recorded failure is terminal. Documents, passages and
/// vectors already in the index stay; only the config entry and its
/// `feed_state` row go.
pub fn prune(config_path: &Path, db: &Path, dry_run: bool) -> Result<PruneReport> {
    let feeds = load_rss(config_path)?;
    let (mut conn, _template) = open(db)?;
    let mut report = PruneReport {
        feeds_before: feeds.len(),
        ..Default::default()
    };
    let mut ids: BTreeSet<String> = BTreeSet::new();
    for feed in &feeds {
        match state_of(&conn, &feed.id)?.last_error {
            None => report.healthy += 1,
            Some(error) => match classify_failure(&error) {
                FailureKind::Terminal => {
                    ids.insert(feed.id.clone());
                    report.removed.push(Pruned {
                        feed: feed.clone(),
                        error,
                    });
                }
                FailureKind::Transient => report.transient.push(Pruned {
                    feed: feed.clone(),
                    error,
                }),
            },
        }
    }
    for pruned in &report.removed {
        let (documents, passages) = feed_counts(&conn, &pruned.feed.id)?;
        report.documents += documents;
        report.passages += passages;
    }
    if !dry_run && !ids.is_empty() {
        remove_from_config(config_path, &ids)?;
        let tx = conn.transaction()?;
        for id in &ids {
            tx.execute("DELETE FROM feed_state WHERE feed_id = ?1", params![id])?;
        }
        tx.commit()?;
    }
    report.feeds_after = if dry_run {
        report.feeds_before
    } else {
        report.feeds_before - report.removed.len()
    };
    Ok(report)
}

/// `gc rss prune`: remove the feeds that will not come back.
pub fn run_prune(config_path: &Path, db: &Path, dry_run: bool) -> Result<()> {
    let report = prune(config_path, db, dry_run)?;
    say!(info, "gc rss prune");
    say!(info, "config:    {}", config_path.display());
    say!(info, "database:  {}", db.display());
    say!(
        info,
        "mode:      {}",
        if dry_run {
            "dry run, nothing written"
        } else {
            "writing"
        }
    );
    say!(info,);
    say!(
        info,
        "feeds:     {} in the config, {} with a recorded failure",
        report.feeds_before,
        report.removed.len() + report.transient.len()
    );
    say!(
        info,
        "terminal:  {}, transient: {}",
        report.removed.len(),
        report.transient.len()
    );
    say!(info,);
    if report.removed.is_empty() {
        say!(info, "removed:   nothing");
    } else {
        say!(info, "removed:");
        for pruned in &report.removed {
            say!(info, "  {}  {}", pruned.feed.id, pruned.feed.name);
            say!(info, "      {}", pruned.error);
        }
    }
    say!(info,);
    if !report.transient.is_empty() {
        say!(info, "kept (transient, another try can work):");
        for pruned in &report.transient {
            say!(info, "  {}  {}", pruned.feed.id, pruned.feed.name);
            say!(info, "      {}", pruned.error);
        }
    }
    say!(
        info,
        "kept {} feeds with no recorded failure",
        report.healthy
    );
    say!(info,);
    say!(
        info,
        "index:     {} documents and {} passages of the removed feeds stay",
        report.documents,
        report.passages
    );
    if dry_run {
        say!(
            info,
            "config:    unchanged, {} feeds would be left ({} now)",
            report.feeds_before - report.removed.len(),
            report.feeds_before
        );
    } else {
        say!(
            info,
            "config:    {} feeds left ({} before)",
            report.feeds_after,
            report.feeds_before
        );
    }
    Ok(())
}

/// `gc rss poll`: one pass over the feeds, honouring `next_poll_at`.
pub fn run_poll(
    config_path: &Path,
    db: &Path,
    limit: usize,
    attempts: u32,
    force: bool,
) -> Result<()> {
    let feeds = load_rss(config_path)?;
    if feeds.is_empty() {
        bail!(
            "config file {} has no `type: rss` source. Run `gc rss opml <file> --write` first.",
            config_path.display()
        );
    }
    let (mut conn, template) = open(db)?;
    let fetcher = HttpFetch::new()?;
    let now = now_unix();
    // The same switch the importer uses: with `auto_queue: true` a poll queues
    // a page fetch for each entry that carried a stub, at most
    // `max_per_import` of them.
    let fetch_config = crate::config::load_fetch(config_path)?;
    let fetch_cap = fetch_config
        .auto_queue
        .then_some(fetch_config.max_per_import);

    say!(info, "gc rss poll");
    say!(info, "config:    {}", config_path.display());
    say!(
        info,
        "database:  {} ({} template, {} dimensions)",
        db.display(),
        template.name(),
        template.dim()
    );
    say!(
        info,
        "embedding: deferred; run `gc jobs run` to embed the queued passages"
    );
    say!(info,);

    let mut last_by_host: BTreeMap<String, SystemTime> = BTreeMap::new();
    let mut updated = 0usize;
    let mut not_modified = 0usize;
    let mut failed = 0usize;
    for feed in &feeds {
        let state = state_of(&conn, &feed.id)?;
        if !force && state.next_poll_at > now {
            say!(info, "{}: not due until {}", feed.name, state.next_poll_at);
            continue;
        }
        let host = reqwest::Url::parse(&feed.url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string))
            .unwrap_or_default();
        if let Some(last) = last_by_host.get(&host) {
            if let Ok(since) = last.elapsed() {
                if since < THROTTLE {
                    std::thread::sleep(THROTTLE - since);
                }
            }
        }
        last_by_host.insert(host, SystemTime::now());

        match sync_feed_with(
            &mut conn, feed, &fetcher, template, limit, attempts, fetch_cap,
        ) {
            Ok(Sync::NotModified { next_poll_at }) => {
                not_modified += 1;
                say!(
                    info,
                    "{}: not modified, next poll {next_poll_at}",
                    feed.name
                );
            }
            Ok(Sync::Updated(report)) => {
                updated += 1;
                say!(info,                    "{}: {} entries, {} new, {} updated, {} unchanged, {} passages, {} summary-only, {} page fetches queued",
                    feed.name,
                    report.entries,
                    report.added,
                    report.updated,
                    report.unchanged,
                    report.passages,
                    report.summary_only,
                    report.queued
                );
            }
            Err(error) => {
                failed += 1;
                say!(error, "{}: failed: {error:#}", feed.name);
            }
        }
    }
    say!(info,);
    say!(
        info,
        "feeds updated: {updated}, not modified: {not_modified}, failed: {failed}"
    );
    Ok(())
}
