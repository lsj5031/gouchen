//! Reader for an XPostSaver export, and the indexer that puts its posts beside
//! the other sources.
//!
//! The export is JSONL: one saved post per line, as the userscript writes it
//! (`id`, `url`, `author`, `handle`, `text`, `date`, `saved_at`, `quoted`).
//! Nothing is fetched from X. A post that X no longer shows keeps its row here,
//! because the export is a record of what you saved.
//!
//! Identity is the post's own status ID, so a newer export updates a post
//! instead of adding it twice. The export file's SHA-256 is the connector
//! cursor: the same file again is a no-op.

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::phase0::embed::{self, Client, Template};
use crate::phase0::text;

/// `documents.source` and `passages.source` for this connector.
pub const SOURCE: &str = "xpostsaver";
/// The post text arrives as plain text, not Markdown or HTML.
pub const MARKUP: &str = "x-post";

/// The post this one quotes, verbatim as the export gives it.
#[derive(Debug, Clone, Deserialize)]
pub struct Quoted {
    #[serde(default)]
    pub handle: String,
    #[serde(default)]
    pub text: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Post {
    /// Normalised to the status ID by `scan`, which is the stable key.
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub handle: String,
    #[serde(default)]
    pub text: String,
    /// When the post was published.
    #[serde(default)]
    pub date: String,
    /// when you saved it.
    #[serde(default)]
    pub saved_at: String,
    #[serde(default)]
    pub quoted: Option<Quoted>,
}

#[derive(Debug, Default)]
pub struct Scan {
    pub posts: Vec<Post>,
    pub lines: usize,
    pub malformed: usize,
    /// A line with no ID and no `/status/<digits>` in its URL.
    pub without_id: usize,
    pub duplicates: usize,
}

pub fn scan(path: &Path) -> Result<Scan> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read XPostSaver export {}", path.display()))?;
    Ok(scan_text(&raw))
}

pub fn scan_text(raw: &str) -> Scan {
    let mut scan = Scan::default();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for line in raw.lines() {
        let line = line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() {
            continue;
        }
        scan.lines += 1;
        let mut post: Post = match serde_json::from_str(line) {
            Ok(post) => post,
            Err(_) => {
                scan.malformed += 1;
                continue;
            }
        };
        let Some(id) = post_id(&post) else {
            scan.without_id += 1;
            continue;
        };
        if !seen.insert(id.clone()) {
            scan.duplicates += 1;
            continue;
        }
        post.id = id;
        scan.posts.push(post);
    }
    scan
}

/// The post's own status ID. The export writes it, but a line saved by an older
/// version may have an empty `id`, so the canonical URL is the fallback.
pub fn post_id(post: &Post) -> Option<String> {
    let id = post.id.trim();
    if !id.is_empty() {
        return Some(id.to_string());
    }
    let after = post.url.trim().split_once("/status/")?.1;
    let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
    (!digits.is_empty()).then_some(digits)
}

/// What shows as the title of a post: the handle it was written by.
pub fn title_of(post: &Post) -> String {
    for candidate in [&post.handle, &post.author] {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    format!("x post {}", post.id)
}

/// The stored text: the post itself, then the post it quotes. Both verbatim.
pub fn body_of(post: &Post) -> String {
    let mut body = post.text.trim().to_string();
    if let Some(quoted) = post.quoted.as_ref() {
        let text = quoted.text.trim();
        if !text.is_empty() {
            let who = quoted.handle.trim();
            body = if body.is_empty() {
                text.to_string()
            } else if who.is_empty() {
                format!("{body}\n\n> {text}")
            } else {
                format!("{body}\n\n> {who}: {text}")
            };
        }
    }
    body
}

fn non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// One `documents` row, in the shape this connector writes it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Doc {
    doc_key: String,
    title: String,
    body: String,
    url: Option<String>,
    /// The post's own date.
    created: Option<String>,
    /// the date you saved it, which is what an answer shows as its date.
    updated: Option<String>,
}

fn doc_of(post: &Post) -> Doc {
    Doc {
        doc_key: format!("{SOURCE}:{}", post.id),
        title: title_of(post),
        body: body_of(post),
        url: non_empty(&post.url),
        created: non_empty(&post.date),
        updated: non_empty(&post.saved_at),
    }
}

/// The embedding call, behind a trait so a test can index without a server.
pub trait Embedder {
    fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>>;
}

impl Embedder for Client {
    fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>> {
        let (vectors, _) = Client::embed(self, inputs)?;
        Ok(vectors)
    }
}

pub const CURSOR_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS source_cursor (
    source_id  TEXT PRIMARY KEY,
    digest     TEXT NOT NULL,
    posts      INTEGER NOT NULL,
    updated_at TEXT NOT NULL
);
";

/// Open the index, create what it needs, and report the template it was built
/// with. The template decides the chunk prompts and the vector size.
pub fn open(db: &Path) -> Result<(Connection, Template)> {
    crate::vec::load();
    let conn = Connection::open(db).with_context(|| format!("cannot open {}", db.display()))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    // A second writer waits instead of failing at once: a hand-run command can
    // meet the nightly run, and the database or the run must not be disturbed.
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    // Writers run in NORMAL, so a commit does not fsync every time; the WAL is
    // still consistent on a crash (the operator notes).
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    let template = template_of(&conn);
    conn.execute_batch(crate::phase0::DOCUMENTS_SCHEMA)?;
    // The whole-document trigram table was written and never read. It goes,
    // and with it the rows an older index still carries.
    conn.execute_batch("DROP TABLE IF EXISTS documents_fts")?;
    conn.execute_batch(&embed::schema(template.dim()))?;
    conn.execute_batch(CURSOR_SCHEMA)?;
    conn.execute_batch(crate::jobs::JOBS_SCHEMA)?;
    conn.execute_batch(crate::import::ITEM_LINKS_SCHEMA)?;
    Ok((conn, template))
}

/// The model that built this index. An index with no `meta` row is the
/// EmbeddingGemma 2 one, as in the search command.
pub fn template_of(conn: &Connection) -> Template {
    conn.query_row("SELECT value FROM meta WHERE key = 'template'", [], |row| {
        row.get::<_, String>(0)
    })
    .ok()
    .and_then(|value| Template::parse(&value).ok())
    .unwrap_or(Template::Gemma)
}

pub fn digest_of(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn cursor(conn: &Connection, source_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT digest FROM source_cursor WHERE source_id = ?1",
            params![source_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?)
}

#[derive(Debug, Default)]
pub struct Report {
    pub read: usize,
    pub added: usize,
    pub updated: usize,
    pub unchanged: usize,
    /// Rows this connector holds that the export no longer lists.
    pub kept: usize,
    pub without_id: usize,
    pub duplicates: usize,
    pub malformed: usize,
    pub passages: usize,
    pub empty: usize,
    /// Rows this connector holds after the import.
    pub stored: usize,
}

/// What one export did.
#[derive(Debug)]
pub enum Sync {
    /// The digest matches the cursor: the export has not changed.
    Unchanged {
        posts: usize,
        digest: String,
    },
    Imported {
        report: Report,
        digest: String,
    },
}

/// Read one export and index it, unless its digest is the one already recorded.
pub fn sync(
    conn: &mut Connection,
    source_id: &str,
    export: &Path,
    template: Template,
    force: bool,
) -> Result<Sync> {
    let bytes = std::fs::read(export).with_context(|| {
        format!(
            "cannot read XPostSaver export {}\n\
             The `{source_id}` source points at this file. Check its `path` in sources.yaml.",
            export.display()
        )
    })?;
    let digest = digest_of(&bytes);

    if !force {
        if let Some(previous) = cursor(conn, source_id)? {
            if previous == digest {
                let posts = stored(conn)?;
                return Ok(Sync::Unchanged { posts, digest });
            }
        }
    }

    let raw = std::str::from_utf8(&bytes)
        .with_context(|| format!("{} is not UTF-8 text", export.display()))?;
    let scan = scan_text(raw);
    if scan.posts.is_empty() {
        bail!(
            "{} holds no readable posts ({} lines read, {} malformed, {} without an ID)",
            export.display(),
            scan.lines,
            scan.malformed,
            scan.without_id
        );
    }
    let report = import(conn, source_id, &digest, &scan, template)?;
    Ok(Sync::Imported { report, digest })
}

/// Rows this connector holds.
pub fn stored(conn: &Connection) -> Result<usize> {
    let count: i64 = conn.query_row(
        "SELECT count(*) FROM documents WHERE source = ?1",
        params![SOURCE],
        |row| row.get(0),
    )?;
    Ok(count as usize)
}

fn existing(conn: &Connection) -> Result<BTreeMap<String, Doc>> {
    let mut stmt = conn.prepare(
        "SELECT doc_key, title, body, source_url, created, updated
         FROM documents WHERE source = ?1",
    )?;
    let rows = stmt.query_map(params![SOURCE], |row| {
        Ok(Doc {
            doc_key: row.get(0)?,
            title: row.get(1)?,
            body: row.get(2)?,
            url: row.get(3)?,
            created: row.get(4)?,
            updated: row.get(5)?,
        })
    })?;
    let mut out = BTreeMap::new();
    for row in rows {
        let doc = row?;
        out.insert(doc.doc_key.clone(), doc);
    }
    Ok(out)
}

fn passage_counts(conn: &Connection) -> Result<BTreeMap<String, i64>> {
    let mut stmt =
        conn.prepare("SELECT doc_key, count(*) FROM passages WHERE source = ?1 GROUP BY doc_key")?;
    let rows = stmt.query_map(params![SOURCE], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    let mut out = BTreeMap::new();
    for row in rows {
        let (key, count) = row?;
        out.insert(key, count);
    }
    Ok(out)
}

/// Upsert every post and index the new and edited ones. Their passages get a
/// pending `embed_document` job; the worker embeds them later, so this command
/// never waits on the model server.
pub fn import(
    conn: &mut Connection,
    source_id: &str,
    digest: &str,
    scan: &Scan,
    template: Template,
) -> Result<Report> {
    let known = existing(conn)?;
    let counts = passage_counts(conn)?;

    let docs: Vec<Doc> = scan.posts.iter().map(doc_of).collect();
    let mut report = Report {
        read: scan.posts.len(),
        malformed: scan.malformed,
        without_id: scan.without_id,
        duplicates: scan.duplicates,
        ..Default::default()
    };

    // A document needs work when it is new, when its stored text changed, or
    // when it has text but no passages yet.
    let mut changed: Vec<usize> = Vec::new();
    for (index, doc) in docs.iter().enumerate() {
        match known.get(&doc.doc_key) {
            None => {
                report.added += 1;
                changed.push(index);
            }
            Some(old) if old != doc => {
                report.updated += 1;
                changed.push(index);
            }
            Some(_) => {
                let indexed = counts.get(&doc.doc_key).copied().unwrap_or(0);
                if !doc.body.trim().is_empty() && indexed == 0 {
                    report.updated += 1;
                    changed.push(index);
                } else {
                    report.unchanged += 1;
                }
            }
        }
    }
    report.empty = docs.iter().filter(|d| d.body.trim().is_empty()).count();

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

    let tx = conn.transaction()?;
    {
        let mut upsert = tx.prepare(
            "INSERT INTO documents (doc_key, source, external_id, title, body, markup,
                text_bytes, chars, han_chars, is_empty, is_bookmark, source_url,
                parent_id, created, updated)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, NULL, ?13, ?14)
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
                created = excluded.created,
                updated = excluded.updated",
        )?;
        let mut old_ids = tx.prepare("SELECT id FROM passages WHERE doc_key = ?1")?;
        let mut drop_vec = tx.prepare("DELETE FROM passage_vec WHERE rowid = ?1")?;
        let mut drop_passages = tx.prepare("DELETE FROM passages WHERE doc_key = ?1")?;
        let mut add_passage = tx.prepare(
            "INSERT INTO passages (doc_key, source, title, body, ordinal)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;

        for (index, pieces) in &plan {
            let doc = &docs[*index];
            let (han, chars) = text::counts(&doc.body);
            upsert.execute(params![
                doc.doc_key,
                SOURCE,
                &doc.doc_key[SOURCE.len() + 1..],
                doc.title,
                doc.body,
                MARKUP,
                doc.body.len() as i64,
                chars as i64,
                han as i64,
                i64::from(doc.body.trim().is_empty()),
                i64::from(text::is_bookmark(&doc.body)),
                doc.url,
                doc.created,
                doc.updated,
            ])?;

            let ids: Vec<i64> = old_ids
                .query_map(params![doc.doc_key], |row| row.get(0))?
                .collect::<Result<_, _>>()?;
            for id in ids {
                drop_vec.execute(params![id])?;
            }
            drop_passages.execute(params![doc.doc_key])?;

            for (ordinal, piece) in pieces.iter().enumerate() {
                add_passage.execute(params![
                    doc.doc_key,
                    SOURCE,
                    doc.title,
                    piece,
                    ordinal as i64
                ])?;
                report.passages += 1;
            }
            crate::jobs::enqueue(&tx, &doc.doc_key, template)?;
        }
    }

    if !plan.is_empty() {
        // Both indexes are external content, so a rebuild is the safe update.
        // The passage index is external content, so a rebuild is the safe
        // update.
        tx.execute_batch("INSERT INTO passages_fts(passages_fts) VALUES('rebuild');")?;
    }
    tx.execute(
        "INSERT INTO source_cursor (source_id, digest, posts, updated_at)
         VALUES (?1, ?2, ?3, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
         ON CONFLICT(source_id) DO UPDATE SET
            digest = excluded.digest,
            posts = excluded.posts,
            updated_at = excluded.updated_at",
        params![source_id, digest, report.read as i64],
    )?;
    tx.commit()?;

    let wanted: BTreeSet<&String> = docs.iter().map(|doc| &doc.doc_key).collect();
    report.kept = known.keys().filter(|key| !wanted.contains(key)).count();
    report.stored = stored(conn)?;
    Ok(report)
}

pub fn print(report: &Report, digest: &str) {
    say!(info, "  posts read:                {}", report.read);
    say!(info, "  new documents:             {}", report.added);
    say!(info, "  updated documents:         {}", report.updated);
    say!(info, "  unchanged documents:       {}", report.unchanged);
    say!(info, "  kept, not in this export:  {}", report.kept);
    say!(info, "  skipped, no post id:       {}", report.without_id);
    say!(info, "  duplicate ids:             {}", report.duplicates);
    say!(info, "  malformed lines:           {}", report.malformed);
    say!(info, "  empty texts:               {}", report.empty);
    say!(info, "  passages indexed:          {}", report.passages);
    say!(info, "  documents stored:          {}", report.stored);
    say!(info, "  export digest:             {}…", &digest[..12]);
}

/// The startup line for one source, with the same rule as the imports: the
/// source, the kind, and whether the file is there. Never the path.
fn source_line(name: &str, path: &Path) -> String {
    format!(
        "source `{name}`: xpostsaver export, {}",
        if path.is_file() { "found" } else { "not found" }
    )
}

/// The error a missing export gives. It names the source and never the file:
/// the same rule as the imports.
fn missing_export(name: &str) -> String {
    format!(
        "the XPostSaver export is missing.\n\
         The `{name}` source in sources.yaml points at this file.\n\
         Use Export in XPostSaver, then set `path` to the new file."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_source_line_names_the_source_and_never_its_path() {
        let found = source_line("xposts", Path::new("/tmp/gc-test-export.jsonl"));
        assert!(!found.contains('/'), "{found}");
        assert!(!found.contains("Users"), "{found}");
        assert!(!found.contains("jsonl"), "{found}");
        assert!(found.contains("xposts"), "the source stays: {found}");
        assert!(
            found.contains("xpostsaver export"),
            "the kind stays: {found}"
        );
        assert!(found.contains("found"), "{found}");

        let missing = source_line("xposts", Path::new("/tmp/gc-test-absent.jsonl"));
        assert!(missing.contains("not found"), "{missing}");
    }

    #[test]
    fn a_missing_export_names_no_path() {
        let message = missing_export("xposts");
        assert!(!message.contains('/'), "{message}");
        assert!(!message.contains("Users"), "{message}");
        assert!(!message.contains("jsonl"), "{message}");
        assert!(message.contains("xposts"), "the source stays: {message}");
        assert!(message.contains("sources.yaml"), "the fix stays: {message}");
    }
}

/// `gc xposts import`: every `type: xpostsaver` entry in the config.
pub fn run(config_path: &Path, db: &Path, force: bool) -> Result<()> {
    let sources = crate::config::load_xpostsaver(config_path)?;
    let (mut conn, template) = open(db)?;

    say!(info, "gc xposts import");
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

    for source in &sources {
        // A source that is not there is expected but wrong: `warn`.
        let level = if source.path.is_file() {
            crate::logs::Level::Info
        } else {
            crate::logs::Level::Warn
        };
        crate::logs::emit(
            level,
            format_args!("{}", source_line(&source.name, &source.path)),
        );
        if !source.path.is_file() {
            bail!("{}", missing_export(&source.name));
        }
        match sync(&mut conn, &source.name, &source.path, template, force)? {
            Sync::Unchanged { posts, digest } => {
                say!(
                    info,
                    "  unchanged: export digest {}…, {posts} documents stored; nothing to do",
                    &digest[..12]
                );
            }
            Sync::Imported { report, digest } => print(&report, &digest),
        }
        say!(info,);
    }
    Ok(())
}
