//! Incremental import for the export-based sources: a Joplin JEX archive and a
//! Vesper backup.
//!
//! Each file's fingerprint (size, mtime, SHA-256) is kept in `source_files`. An
//! import whose fingerprint matches the stored one is skipped. When the file
//! changed, only the notes whose stored text differs are written: their
//! passages are replaced and one `embed_document` job is queued. Unchanged
//! documents, passages and vectors are left alone. A note that left the export
//! stays in the index; deletion is still undecided.

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;
use std::time::UNIX_EPOCH;

use crate::notes;
use crate::phase0::embed::{self, Template};
use crate::phase0::text;
use crate::phase0::{jex, vesper};

/// One row per export file, keyed by the resolved path.
pub const SOURCE_FILES_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS source_files (
    path       TEXT PRIMARY KEY,
    size       INTEGER NOT NULL,
    mtime      INTEGER NOT NULL,
    digest     TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
";

/// Which reader a file needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Joplin,
    Vesper,
}

impl Kind {
    pub fn parse(name: &str) -> Result<Self> {
        match name {
            crate::config::JOPLIN => Ok(Kind::Joplin),
            crate::config::VESPER => Ok(Kind::Vesper),
            other => bail!("unknown export type `{other}`; use joplin-lite or vesper"),
        }
    }

    pub fn source(self) -> &'static str {
        match self {
            Kind::Joplin => "joplin-lite",
            Kind::Vesper => "vesper",
        }
    }

    /// What the kind is called in a log line: a word a reader knows, never the
    /// config's own key.
    pub fn label(self) -> &'static str {
        match self {
            Kind::Joplin => "markdown export",
            Kind::Vesper => "vesper export",
        }
    }
}

/// Size, mtime and content hash of one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fingerprint {
    pub size: i64,
    pub mtime: i64,
    pub digest: String,
}

/// Hash the file in one streaming pass, so a 800 MB archive is never held in
/// memory twice.
pub fn fingerprint(path: &Path) -> Result<Fingerprint> {
    let meta = std::fs::metadata(path).with_context(|| "cannot read the export")?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut file = std::fs::File::open(path).with_context(|| "cannot open the export")?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .with_context(|| "cannot read the export")?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(Fingerprint {
        size: meta.len() as i64,
        mtime,
        digest: format!("{:x}", hasher.finalize()),
    })
}

pub fn stored_fingerprint(conn: &Connection, path: &str) -> Result<Option<Fingerprint>> {
    Ok(conn
        .query_row(
            "SELECT size, mtime, digest FROM source_files WHERE path = ?1",
            params![path],
            |row| {
                Ok(Fingerprint {
                    size: row.get(0)?,
                    mtime: row.get(1)?,
                    digest: row.get(2)?,
                })
            },
        )
        .optional()?)
}

pub fn store_fingerprint(conn: &Connection, path: &str, print: &Fingerprint) -> Result<()> {
    conn.execute(
        "INSERT INTO source_files (path, size, mtime, digest, updated_at)
         VALUES (?1, ?2, ?3, ?4, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
         ON CONFLICT(path) DO UPDATE SET
            size = excluded.size,
            mtime = excluded.mtime,
            digest = excluded.digest,
            updated_at = excluded.updated_at",
        params![path, print.size, print.mtime, print.digest],
    )?;
    Ok(())
}

/// What one file did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The fingerprint matched, so nothing was read.
    Skipped { digest: String },
    Imported {
        scanned: usize,
        new: usize,
        changed: usize,
        unchanged: usize,
        /// (doc_key, title) of the notes removed from the index. In a dry run,
        /// the notes that would be removed.
        deleted: Vec<(String, String)>,
        jobs: usize,
        /// Page fetches queued for unresolved bookmark links.
        queued: usize,
        dry_run: bool,
        /// (seen, stored) when the shrink guard held the deletions back.
        shrunk: Option<(usize, usize)>,
        /// Pictures the OCR caps stopped or cut.
        caps: notes::Tally,
    },
}

/// Totals for one `gc import` run.
#[derive(Debug, Default)]
pub struct Report {
    pub files_read: usize,
    pub files_skipped: usize,
    pub scanned: usize,
    pub new: usize,
    pub changed: usize,
    pub unchanged: usize,
    pub deleted: usize,
    pub jobs: usize,
    pub queued: usize,
    /// Pictures the OCR caps stopped or cut, summed over the files.
    pub caps: notes::Tally,
}

impl Report {
    fn add(&mut self, outcome: &Outcome) {
        match outcome {
            Outcome::Skipped { .. } => self.files_skipped += 1,
            Outcome::Imported {
                scanned,
                new,
                changed,
                unchanged,
                deleted,
                jobs,
                queued,
                caps,
                ..
            } => {
                self.files_read += 1;
                self.scanned += scanned;
                self.new += new;
                self.changed += changed;
                self.unchanged += unchanged;
                self.deleted += deleted.len();
                self.jobs += jobs;
                self.queued += queued;
                self.caps.add(caps);
            }
        }
    }
}

/// One document as this importer writes it. The folder source builds the same
/// value and writes it with `write`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Doc {
    pub doc_key: String,
    pub external_id: String,
    pub title: String,
    pub body: String,
    pub markup: &'static str,
    pub source_url: Option<String>,
    pub parent_id: Option<String>,
    pub created: Option<String>,
    pub updated: Option<String>,
    /// The bookmark decision, stored in `documents.is_bookmark`.
    pub bookmark: bool,
    /// Every link destination in the body, stored in `item_links`.
    pub links: Vec<text::Link>,
}

impl Doc {
    /// The text this importer compares. `bookmark` and `links` are derived from
    /// the body and are refreshed on every read, so they are not compared.
    pub fn text_matches(&self, other: &Doc) -> bool {
        self.doc_key == other.doc_key
            && self.external_id == other.external_id
            && self.title == other.title
            && self.body == other.body
            && self.markup == other.markup
            && self.source_url == other.source_url
            && self.parent_id == other.parent_id
            && self.created == other.created
            && self.updated == other.updated
    }
}

/// One row per (note, link). A citation keeps its note as its own document.
pub const ITEM_LINKS_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS item_links (
    doc_key  TEXT NOT NULL,
    url      TEXT NOT NULL,
    label    TEXT,
    host     TEXT NOT NULL,
    PRIMARY KEY (doc_key, url)
);
CREATE INDEX IF NOT EXISTS item_links_url ON item_links (url);
";

fn joplin_docs(
    notes: &[jex::Note],
    images: &mut Option<notes::Images>,
    resources: &notes::Resources,
    caps: &crate::config::OcrConfig,
) -> (Vec<Doc>, BTreeMap<String, usize>, notes::Tally) {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut docs = Vec::new();
    let mut image_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut tally = notes::Tally::default();
    for note in notes {
        let doc_key = format!("joplin:{}", note.id);
        if !seen.insert(doc_key.clone()) {
            continue;
        }
        let bookmark = text::is_bookmark_note(&note.body, note.source_url.as_deref());
        let mut links = text::links(&note.body);
        // A bookmark saved as an empty note carries its URL in `source_url`.
        if bookmark && links.is_empty() {
            if let Some(url) = note.source_url.as_deref() {
                links.push(text::Link {
                    url: url.to_string(),
                    label: None,
                });
            }
        }
        // A picture pasted into the note keeps its marker, and the text read
        // from its pixels goes right after it.
        let (body, images_read) = match images {
            Some(reader) => {
                let (body, read, stopped) = notes::inline(
                    &note.body,
                    &notes::embedded(&note.body),
                    resources,
                    reader,
                    (doc_key.as_str(), note.title.as_str()),
                    caps,
                );
                tally.add(&stopped);
                (body, read)
            }
            None => (note.body.clone(), 0),
        };
        if images_read > 0 {
            image_counts.insert(doc_key.clone(), images_read);
        }
        docs.push(Doc {
            doc_key,
            external_id: note.id.clone(),
            title: note.title.clone(),
            // No base64 image bytes, no empty image marker, no link-only line.
            body: text::clean_body(&body),
            markup: if note.markup_language == 2 {
                "html"
            } else {
                "markdown"
            },
            source_url: note.source_url.clone(),
            parent_id: note.parent_id.clone(),
            created: note.created.clone(),
            updated: note.updated.clone(),
            bookmark,
            links,
        });
    }
    (docs, image_counts, tally)
}

fn vesper_docs(articles: &[vesper::Article]) -> Vec<Doc> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut docs = Vec::new();
    for article in articles {
        let doc_key = format!("vesper:{}", article.id);
        if !seen.insert(doc_key.clone()) {
            continue;
        }
        let mut body = text::strip_html(&article.content);
        if body.trim().is_empty() {
            body = article.snippet.clone();
        }
        body = text::clean_body(&body);
        docs.push(Doc {
            doc_key,
            external_id: article.id.to_string(),
            title: article.title.clone(),
            body,
            markup: "html-stripped",
            source_url: Some(article.link.clone()),
            parent_id: None,
            created: article.iso_date.clone(),
            updated: None,
            // The bookmark rule is about notes; an article is never one.
            bookmark: false,
            links: Vec::new(),
        });
    }
    docs
}

/// The stored text of every document this source already holds.
pub fn existing(conn: &Connection, source: &str) -> Result<BTreeMap<String, Doc>> {
    let mut stmt = conn.prepare(
        "SELECT doc_key, external_id, title, body, markup, source_url, parent_id, created, updated
         FROM documents WHERE source = ?1",
    )?;
    let rows = stmt.query_map(params![source], |row| {
        let markup: String = row.get(4)?;
        Ok(Doc {
            doc_key: row.get(0)?,
            external_id: row.get(1)?,
            title: row.get(2)?,
            body: row.get(3)?,
            markup: match markup.as_str() {
                "html" => "html",
                "markdown" => "markdown",
                "ocr-text" => "ocr-text",
                "pdf-text" => "pdf-text",
                _ => "html-stripped",
            },
            source_url: row.get(5)?,
            parent_id: row.get(6)?,
            created: row.get(7)?,
            updated: row.get(8)?,
            bookmark: false,
            links: Vec::new(),
        })
    })?;
    let mut out = BTreeMap::new();
    for row in rows {
        let doc = row?;
        out.insert(doc.doc_key.clone(), doc);
    }
    Ok(out)
}

/// Write the new and changed documents, replace their passages, update both FTS
/// indexes row by row, and queue one embedding job each. One transaction.
pub(crate) fn write(
    conn: &mut Connection,
    source: &str,
    seen: &[&Doc],
    work: &[&Doc],
    stale: &[&Doc],
    template: Template,
    versions: &[crate::folder::Version],
) -> Result<usize> {
    let mut jobs = 0usize;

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
        let mut drop_job = tx.prepare(
            "DELETE FROM jobs WHERE status = 'pending'
             AND json_extract(payload, '$.doc_key') = ?1",
        )?;
        let mut drop_doc = tx.prepare("DELETE FROM documents WHERE doc_key = ?1")?;
        let mut set_bookmark = tx.prepare(
            "UPDATE documents SET is_bookmark = ?2
             WHERE doc_key = ?1 AND is_bookmark <> ?2",
        )?;
        let mut old_links =
            tx.prepare("SELECT url, label, host FROM item_links WHERE doc_key = ?1 ORDER BY url")?;
        let mut drop_links = tx.prepare("DELETE FROM item_links WHERE doc_key = ?1")?;
        let mut add_link = tx.prepare(
            "INSERT OR IGNORE INTO item_links (doc_key, url, label, host) VALUES (?1, ?2, ?3, ?4)",
        )?;

        for doc in work {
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
                source,
                doc.external_id,
                doc.title,
                doc.body,
                doc.markup,
                doc.body.len() as i64,
                chars as i64,
                han as i64,
                i64::from(doc.body.trim().is_empty()),
                // The bookmark rule is the one the reader applied, not a second
                // guess from the stored text.
                i64::from(doc.bookmark),
                doc.source_url,
                doc.parent_id,
                doc.created,
                doc.updated,
            ])?;
            let pieces = embed::chunk(&doc.body, embed::TARGET_CHARS, embed::OVERLAP_CHARS);
            for (ordinal, piece) in pieces.iter().enumerate() {
                add_passage.execute(params![
                    doc.doc_key,
                    source,
                    doc.title,
                    piece,
                    ordinal as i64
                ])?;
                let id = tx.last_insert_rowid();
                fts_passage_insert.execute(params![id, doc.title, piece])?;
            }
            if !pieces.is_empty() && crate::jobs::enqueue(&tx, &doc.doc_key, template)? {
                jobs += 1;
            }
        }

        // A note that left the export goes, with its passages, vectors, FTS rows
        // and any pending job. No job is queued for it.
        for doc in stale {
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
            drop_job.execute(params![doc.doc_key])?;
            drop_links.execute(params![doc.doc_key])?;
            drop_doc.execute(params![doc.doc_key])?;
        }

        // The bookmark flag and the link list are derived from the body, so a
        // read refreshes them for every note it saw, changed or not. The text
        // of an unchanged note is not written again.
        for doc in seen {
            if source == "joplin-lite" {
                set_bookmark.execute(params![doc.doc_key, i64::from(doc.bookmark)])?;
            }
            let stored: Vec<(String, Option<String>, String)> = old_links
                .query_map(params![doc.doc_key], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect::<Result<_, _>>()?;
            let wanted: Vec<(String, Option<String>, String)> = {
                let mut wanted: Vec<_> = doc
                    .links
                    .iter()
                    .map(|link| {
                        (
                            link.url.clone(),
                            link.label.clone(),
                            text::host_of(&link.url),
                        )
                    })
                    .collect();
                wanted.sort();
                wanted
            };
            if stored == wanted {
                continue;
            }
            drop_links.execute(params![doc.doc_key])?;
            for (url, label, host) in &wanted {
                add_link.execute(params![doc.doc_key, url, label, host])?;
            }
        }

        // The version rows commit with the documents: a document can never end
        // up stored with no row that says how its text was read.
        for version in versions {
            crate::folder::write_version(&tx, version)?;
        }
    }
    tx.commit()?;
    // Every document written here — a folder scan, an inbox upload, a Joplin
    // import — gets its metadata row in the same pass, so a new file needs no
    // second command. Only the documents with no row are read.
    if let Err(error) = crate::meta::fill_missing(conn) {
        say!(warn, "metadata: {error:#} (run `gc meta backfill`)");
    }
    // A file that copies an existing one is found here, by its body, so it
    // shows as one document from the first query after it lands.
    if let Err(error) = crate::dedupe::fill_missing(conn) {
        say!(warn, "copies: {error:#} (run `gc dedupe`)");
    }
    Ok(jobs)
}

/// Every URL the index already holds, in matching form.
fn indexed_urls(conn: &Connection) -> Result<BTreeSet<String>> {
    let mut stmt = conn.prepare(
        "SELECT source_url FROM documents
         WHERE source_url IS NOT NULL AND trim(source_url) <> ''",
    )?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut out = BTreeSet::new();
    for row in rows {
        out.insert(text::match_url(&row?));
    }
    Ok(out)
}

/// A URL whose last fetch ended in a wall, a bot check or a hard failure is not
/// queued again.
fn terminal(conn: &Connection, url: &str) -> Result<bool> {
    let found: Option<String> = conn
        .query_row(
            "SELECT status FROM fetch_state WHERE url = ?1
             AND status IN ('blocked', 'thin', 'bot-check', 'failed')",
            params![url],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

/// Queue a page fetch for each bookmark link that resolves to nothing. One job
/// per URL, never for an indexed, queued or terminally failed page, and never
/// more than `cap` jobs.
fn queue_fetches(conn: &Connection, docs: &[Doc], cap: usize) -> Result<usize> {
    let indexed = indexed_urls(conn)?;
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut queued = 0usize;
    for doc in docs.iter().filter(|doc| doc.bookmark) {
        for link in &doc.links {
            if queued >= cap {
                return Ok(queued);
            }
            if !link.url.starts_with("http://") && !link.url.starts_with("https://") {
                continue;
            }
            let key = text::match_url(&link.url);
            if !seen.insert(key.clone()) {
                continue;
            }
            if indexed.contains(&key) || terminal(conn, &key)? {
                continue;
            }
            if crate::jobs::enqueue_fetch(conn, &key)? {
                queued += 1;
            }
        }
    }
    Ok(queued)
}

/// Import one export file, unless its fingerprint matches the stored one.
///
/// A note that is no longer in the file is deleted, unless the file holds less
/// than half of what the index holds for that source and `allow_shrink` is off.
/// `dry_run` reads and compares, prints nothing, and writes nothing.
/// The index file this connection writes, as SQLite reports it, so a test
/// index in a temporary folder keeps its OCR store beside it.
fn index_path(conn: &Connection) -> Option<std::path::PathBuf> {
    let mut stmt = conn.prepare("PRAGMA database_list").ok()?;
    let mut rows = stmt.query([]).ok()?;
    while let Ok(Some(row)) = rows.next() {
        let name: String = row.get(1).ok()?;
        if name != "main" {
            continue;
        }
        let file: String = row.get(2).ok()?;
        return (!file.is_empty()).then(|| std::path::PathBuf::from(file));
    }
    None
}

/// One `content_versions` row per note whose pictures gave text: the extractor,
/// the quality, and how many pictures of the note were read.
/// The version rows of the notes whose pictures gave text.
fn image_versions(work: &[&Doc], counts: &BTreeMap<String, usize>) -> Vec<crate::folder::Version> {
    work.iter()
        .filter_map(|doc| {
            let read = *counts.get(&doc.doc_key)?;
            (read > 0).then(|| crate::folder::Version {
                doc_key: doc.doc_key.clone(),
                extractor: crate::folder::OCR_EXTRACTOR,
                extractor_version: crate::folder::OCR_VERSION,
                quality: "ocr",
                pages: None,
                ocr_pages: Some(read),
                text_hash: format!("{:x}", Sha256::digest(doc.body.as_bytes())),
            })
        })
        .collect()
}

/// The startup line for one source. A log line says which source, what kind it
/// is and whether the file is where the config says, and never the path itself:
/// a missing export still shows at a glance.
fn source_line(name: &str, kind: Kind, path: &std::path::Path) -> String {
    format!(
        "source `{name}`: {}, {}",
        kind.label(),
        if path.is_file() { "found" } else { "not found" }
    )
}

/// The error a missing export gives. It names no path: a log line may say that
/// the export is missing, never where it lives. The source line printed before
/// it already says which source this was.
fn missing_export() -> String {
    "the export is missing. Check the `path` of its source in sources.yaml.".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_source_line_names_the_source_and_never_its_path() {
        let found = source_line(
            "joplin",
            Kind::Joplin,
            std::path::Path::new("/tmp/gc-test-export.jex"),
        );
        assert!(!found.contains('/'), "{found}");
        assert!(!found.contains("Users"), "{found}");
        assert!(!found.contains(".jex"), "{found}");
        assert!(found.contains("joplin"), "the source stays: {found}");
        assert!(found.contains("markdown export"), "the kind stays: {found}");
        assert!(found.contains("found"), "{found}");

        let missing = source_line(
            "joplin",
            Kind::Joplin,
            std::path::Path::new("/tmp/gc-test-absent.jex"),
        );
        assert!(missing.contains("not found"), "{missing}");
        assert!(!missing.contains('/'), "{missing}");
    }

    #[test]
    fn a_missing_export_names_no_path() {
        let message = missing_export();
        assert!(!message.contains('/'), "{message}");
        assert!(!message.contains("Users"), "{message}");
        assert!(!message.contains(".jex"), "{message}");
        assert!(message.contains("missing"), "the reason stays: {message}");
        assert!(message.contains("sources.yaml"), "the fix stays: {message}");
    }
}

#[allow(clippy::too_many_arguments)]
pub fn import_file(
    conn: &mut Connection,
    kind: Kind,
    path: &Path,
    template: Template,
    force: bool,
    allow_shrink: bool,
    dry_run: bool,
    auto_queue: Option<usize>,
    caps: &crate::config::OcrConfig,
) -> Result<Outcome> {
    if !path.is_file() {
        bail!("{}", missing_export());
    }
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let key = resolved.display().to_string();
    let print = fingerprint(path)?;

    if !force {
        if let Some(stored) = stored_fingerprint(conn, &key)? {
            if stored == print {
                return Ok(Outcome::Skipped {
                    digest: print.digest,
                });
            }
        }
    }

    // The text on a note's pictures is read from `images.db` beside the index,
    // and from the pixels only for a picture that store has not seen. A dry run
    // reads no pixels, because it writes nothing.
    let mut images: Option<notes::Images> = None;
    let mut image_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut resources = notes::Resources::default();
    let mut tallies = notes::Tally::default();
    let mut docs = match kind {
        Kind::Joplin => {
            let scan = jex::scan(path)?;
            if !scan.clean {
                if let Some(error) = &scan.error {
                    say!(warn, "  warning: {error}");
                }
            }
            // Items the reader chose not to import are counted, never silent.
            if let Some(line) = scan.skips.line() {
                say!(info, "  items skipped: {line}");
            }
            if !dry_run {
                images = index_path(conn).map(|db| notes::Images::beside_index(&db));
                if images.is_some() {
                    let wanted: BTreeSet<String> = scan
                        .notes
                        .iter()
                        .flat_map(|note| notes::wanted(&note.body))
                        .collect();
                    resources = notes::resource_bytes(path, &wanted, caps)?;
                }
            }
            let (docs, counts, tally) = joplin_docs(&scan.notes, &mut images, &resources, caps);
            image_counts = counts;
            tallies = tally;
            docs
        }
        Kind::Vesper => {
            let (backup, _repairs) = vesper::load(path)?;
            vesper_docs(&backup.articles)
        }
    };

    let known = existing(conn, kind.source())?;
    // A rebuild that lost picture text keeps the stored body. A failed read, a
    // resource that left the archive or a cap must not take text that the index
    // already holds out of the search.
    if kind == Kind::Joplin {
        for doc in docs.iter_mut() {
            let Some(old) = known.get(&doc.doc_key) else {
                continue;
            };
            if notes::keeps_stored_body(&old.body, &doc.body) {
                say!(
                    warn,
                    "  note {}: kept the stored picture text, this read would have lost it",
                    doc.doc_key
                );
                doc.body = old.body.clone();
            }
        }
    }
    let seen: BTreeSet<&str> = docs.iter().map(|doc| doc.doc_key.as_str()).collect();

    let mut new = 0usize;
    let mut changed = 0usize;
    let mut unchanged = 0usize;
    let mut work: Vec<&Doc> = Vec::new();
    for doc in &docs {
        match known.get(&doc.doc_key) {
            None => {
                new += 1;
                work.push(doc);
            }
            Some(old) if !old.text_matches(doc) => {
                changed += 1;
                work.push(doc);
            }
            Some(_) => unchanged += 1,
        }
    }

    let all: Vec<&Doc> = docs.iter().collect();
    let mut stale: Vec<&Doc> = known
        .values()
        .filter(|doc| !seen.contains(doc.doc_key.as_str()))
        .collect();
    stale.sort_by(|a, b| a.doc_key.cmp(&b.doc_key));

    // A truncated or half-written export must not empty the index. Only the
    // fast backup-restore case matters: less than half of what is stored.
    let shrunk = if !stale.is_empty() && docs.len() * 2 < known.len() {
        Some((docs.len(), known.len()))
    } else {
        None
    };
    if shrunk.is_some() && !allow_shrink {
        stale.clear();
    }

    let deleted: Vec<(String, String)> = stale
        .iter()
        .map(|doc| (doc.doc_key.clone(), doc.title.clone()))
        .collect();

    if dry_run {
        return Ok(Outcome::Imported {
            scanned: docs.len(),
            new,
            changed,
            unchanged,
            deleted,
            jobs: 0,
            queued: 0,
            dry_run: true,
            shrunk,
            caps: notes::Tally::default(),
        });
    }

    let versions = image_versions(&work, &image_counts);
    conn.execute_batch(crate::fetch::STATE_SCHEMA)?;
    crate::fetch::migrate(conn)?;
    let jobs = write(
        conn,
        kind.source(),
        &all,
        &work,
        &stale,
        template,
        &versions,
    )?;
    // The pictures of a note that left the export go with it, so an OCR row
    // cannot answer a query for a document the index no longer holds.
    if !stale.is_empty() {
        if let Some(reader) = &images {
            let keys: Vec<String> = stale.iter().map(|doc| doc.doc_key.clone()).collect();
            match reader.forget(&keys) {
                Ok(0) => {}
                Ok(removed) => say!(
                    info,
                    "  OCR rows removed: {removed} for {} deleted note(s)",
                    keys.len()
                ),
                Err(error) => say!(warn, "  warning: cannot remove the OCR rows: {error:#}"),
            }
        }
    }
    if let Some(reader) = &images {
        let failures = reader.insert_failures();
        if failures > 0 {
            say!(info, "  OCR rows not written: {failures}");
        }
    }
    let queued = match auto_queue {
        Some(cap) if kind == Kind::Joplin => queue_fetches(conn, &docs, cap)?,
        _ => 0,
    };
    store_fingerprint(conn, &key, &print)?;
    Ok(Outcome::Imported {
        scanned: docs.len(),
        new,
        changed,
        unchanged,
        deleted,
        jobs,
        queued,
        dry_run: false,
        shrunk,
        caps: tallies,
    })
}

/// `gc import`: every `type: joplin-lite` and `type: vesper` source.
pub fn run(
    config_path: &Path,
    db: &Path,
    force: bool,
    allow_shrink: bool,
    dry_run: bool,
) -> Result<()> {
    let sources = crate::config::load_exports(config_path)?;
    if sources.is_empty() {
        bail!(
            "config file {} has no `type: joplin-lite` or `type: vesper` source.",
            config_path.display()
        );
    }
    let fetch_config = crate::config::load_fetch(config_path)?;
    let ocr = crate::config::load_ocr(config_path)?;
    let (mut conn, template) = crate::xposts::open(db)?;
    conn.execute_batch(SOURCE_FILES_SCHEMA)?;
    conn.execute_batch(crate::fetch::STATE_SCHEMA)?;

    say!(info, "gc import");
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
    say!(
        info,
        "ocr caps:  max_image_bytes {} ({} MB), max_images_per_note {}, max_text_per_image {}",
        ocr.max_image_bytes,
        ocr.max_image_bytes / (1024 * 1024),
        ocr.max_images_per_note,
        ocr.max_text_per_image
    );
    if let Some(note) = ocr.default_note() {
        say!(info, "           {note}");
    }
    if dry_run {
        say!(info, "dry run: nothing is written");
    }
    say!(info,);

    let mut report = Report::default();
    // A source whose shrink guard held the deletions back stops the run after
    // the report: the export is suspect, and an unattended run must not carry
    // on as if the night was normal.
    let mut guarded: Option<String> = None;
    for source in &sources {
        let kind = Kind::parse(&source.kind)?;
        // A source that is not there is expected but wrong: `warn`.
        let level = if source.path.is_file() {
            crate::logs::Level::Info
        } else {
            crate::logs::Level::Warn
        };
        crate::logs::emit(
            level,
            format_args!("{}", source_line(&source.name, kind, &source.path)),
        );
        let outcome = import_file(
            &mut conn,
            kind,
            &source.path,
            template,
            force,
            allow_shrink,
            dry_run,
            if fetch_config.auto_queue && !dry_run {
                Some(fetch_config.max_per_import)
            } else {
                None
            },
            &ocr,
        )?;
        match &outcome {
            Outcome::Skipped { digest } => say!(
                info,
                "  skipped: size, mtime and sha256 {}… match the last import; \
                 use --force to import anyway",
                &digest[..12]
            ),
            Outcome::Imported {
                scanned,
                new,
                changed,
                unchanged,
                deleted,
                jobs,
                queued,
                dry_run,
                shrunk,
                caps,
            } => {
                say!(info, "  notes scanned: {scanned}");
                say!(info, "  notes new:     {new}");
                say!(info, "  notes changed: {changed}");
                say!(info, "  notes unchanged: {unchanged}");
                say!(info, "  notes deleted: {}", deleted.len());
                say!(info, "  jobs queued:   {jobs}");
                say!(info, "  page fetches queued: {queued}");
                if caps.any() {
                    say!(
                        info,
                        "  pictures read: {}, skipped: {} (over max_images_per_note {}, over \
                         max_image_bytes {}, over max_text_per_image {})",
                        caps.read,
                        caps.over_pictures + caps.over_bytes,
                        caps.over_pictures,
                        caps.over_bytes,
                        caps.text_cut
                    );
                }
                if let Some((seen, stored)) = shrunk {
                    if !allow_shrink {
                        if !dry_run {
                            guarded = Some(source.name.clone());
                        }
                        say!(info,);
                        say!(
                            warn,
                            "  WARNING: the file holds {seen} notes but the index holds \
                             {stored} for this source."
                        );
                        say!(
                            info,
                            "  Nothing was deleted. If the loss is real, run again with \
                             --allow-shrink."
                        );
                    }
                }
                if *dry_run && !deleted.is_empty() {
                    say!(info,);
                    say!(info, "  would delete (dry run, nothing written):");
                    for (doc_key, title) in deleted.iter().take(20) {
                        say!(info, "    {doc_key}  {title}");
                    }
                    if deleted.len() > 20 {
                        say!(info, "    … and {} more", deleted.len() - 20);
                    }
                }
            }
        }
        report.add(&outcome);
        say!(info,);
    }

    say!(
        info,
        "files read: {}, files skipped: {}",
        report.files_read,
        report.files_skipped
    );
    say!(
        info,
        "notes scanned: {}, new: {}, changed: {}, unchanged: {}, deleted: {}",
        report.scanned,
        report.new,
        report.changed,
        report.unchanged,
        report.deleted
    );
    say!(info, "jobs queued: {}", report.jobs);
    say!(
        info,
        "pictures read: {}, skipped: {} (over max_images_per_note {}, over max_image_bytes {}, \
         over max_text_per_image {})",
        report.caps.read,
        report.caps.over_pictures + report.caps.over_bytes,
        report.caps.over_pictures,
        report.caps.over_bytes,
        report.caps.text_cut
    );
    say!(
        info,
        "page fetches queued: {} ({})",
        report.queued,
        if fetch_config.auto_queue {
            format!(
                "auto_queue on, at most {} per import",
                fetch_config.max_per_import
            )
        } else {
            "auto_queue off, fetches stay manual".to_string()
        }
    );
    if let Some(name) = guarded {
        bail!(
            "source `{name}` holds fewer than half of the notes the index holds, so nothing was \
             deleted and the run stops here.\n\
             Fix the export, or run `gc import --allow-shrink` when the loss is real."
        );
    }
    if !dry_run {
        // New passages need their parent before a query asks for neighbours.
        let parents = crate::retrieval::parents::fill(&conn)?;
        say!(
            info,
            "parents: {} in {} documents, {} passages",
            parents.parents,
            parents.documents,
            parents.passages
        );
    }
    Ok(())
}
