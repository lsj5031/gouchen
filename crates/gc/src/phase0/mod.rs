//! Throwaway Phase 0 index: one flat `documents` table and one trigram FTS5
//! index. No clustering, no sync, no dedupe. That is Phase 1 work.

use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub mod embed;
pub mod jex;
pub mod search;
pub mod text;
pub mod vesper;

/// The flat documents table. A second index copies it, so it is public.
pub const DOCUMENTS_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS documents (
    doc_key      TEXT PRIMARY KEY,
    source       TEXT NOT NULL,
    external_id  TEXT NOT NULL,
    title        TEXT NOT NULL,
    body         TEXT NOT NULL,
    markup       TEXT NOT NULL,
    text_bytes   INTEGER NOT NULL,
    chars        INTEGER NOT NULL,
    han_chars    INTEGER NOT NULL,
    is_empty     INTEGER NOT NULL,
    is_bookmark  INTEGER NOT NULL,
    source_url   TEXT,
    parent_id    TEXT,
    created      TEXT,
    updated      TEXT
);
-- A query looks a cluster up by its URL, so the index is on the same expression
-- `cluster_of` uses: the URL without spaces or trailing slashes.
CREATE INDEX IF NOT EXISTS documents_cluster ON documents (rtrim(trim(source_url), '/'));
";

#[derive(Default)]
struct Stats {
    documents: usize,
    bytes: usize,
    chars: usize,
    han: usize,
    empty: usize,
    bookmarks: usize,
    with_source_url: usize,
    urls: BTreeSet<String>,
}

impl Stats {
    fn add(&mut self, body: &str, source_url: Option<&str>) {
        let (han, chars) = text::counts(body);
        self.documents += 1;
        self.bytes += body.len();
        self.chars += chars;
        self.han += han;
        if body.trim().is_empty() {
            self.empty += 1;
        }
        if text::is_bookmark(body) {
            self.bookmarks += 1;
        }
        if source_url.is_some_and(|u| !u.trim().is_empty()) {
            self.with_source_url += 1;
        }
        self.urls.extend(text::urls(body));
    }

    fn han_share(&self) -> f64 {
        if self.chars == 0 {
            0.0
        } else {
            100.0 * self.han as f64 / self.chars as f64
        }
    }
}

pub fn default_path() -> Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .context("HOME is not set, so the default phase0.db path is unknown")?;
    Ok(PathBuf::from(home).join(".local/share/corpus/phase0.db"))
}

pub fn build(jex_path: &Path, vesper_path: &Path, out: &Path) -> Result<()> {
    let scan = jex::scan(jex_path)?;
    let (backup, repairs) = vesper::load(vesper_path)?;

    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    for suffix in ["", "-wal", "-shm"] {
        let path = PathBuf::from(format!("{}{suffix}", out.display()));
        if path.exists() {
            std::fs::remove_file(&path)
                .with_context(|| format!("cannot replace {}", path.display()))?;
        }
    }

    let mut conn =
        Connection::open(out).with_context(|| format!("cannot create {}", out.display()))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    // A committing writer keeps a consistent database on a power loss, and the
    // last transaction may be lost. The collector commits often and can redo
    // the batch, so the cheaper setting is the right one (the operator notes).
    conn.pragma_update(None, "synchronous", "NORMAL")?;

    let mut joplin = Stats::default();
    let mut vesper = Stats::default();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut duplicates: Vec<String> = Vec::new();
    {
        let tx = conn.transaction()?;
        {
            let mut insert = tx.prepare(
                "INSERT INTO documents (doc_key, source, external_id, title, body, markup,
                    text_bytes, chars, han_chars, is_empty, is_bookmark, source_url,
                    parent_id, created, updated)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            )?;

            for note in &scan.notes {
                let key = format!("joplin:{}", note.id);
                if !seen.insert(key.clone()) {
                    duplicates.push(key);
                    continue;
                }
                let (han, chars) = text::counts(&note.body);
                let markup = if note.markup_language == 2 {
                    "html"
                } else {
                    "markdown"
                };
                insert.execute(params![
                    key,
                    "joplin-lite",
                    note.id,
                    note.title,
                    note.body,
                    markup,
                    note.body.len() as i64,
                    chars as i64,
                    han as i64,
                    i64::from(note.body.trim().is_empty()),
                    i64::from(text::is_bookmark(&note.body)),
                    note.source_url,
                    note.parent_id,
                    note.created,
                    note.updated,
                ])?;
                joplin.add(&note.body, note.source_url.as_deref());
            }

            for article in &backup.articles {
                let mut body = text::strip_html(&article.content);
                if body.trim().is_empty() {
                    body = article.snippet.clone();
                }
                let key = format!("vesper:{}", article.id);
                if !seen.insert(key.clone()) {
                    duplicates.push(key);
                    continue;
                }
                let (han, chars) = text::counts(&body);
                insert.execute(params![
                    key,
                    "vesper",
                    article.id.to_string(),
                    article.title,
                    body,
                    "html-stripped",
                    body.len() as i64,
                    chars as i64,
                    han as i64,
                    i64::from(body.trim().is_empty()),
                    i64::from(text::is_bookmark(&body)),
                    article.link,
                    Option::<String>::None,
                    article.iso_date,
                    Option::<String>::None,
                ])?;
                vesper.add(&body, Some(article.link.as_str()));
            }
        }
        tx.commit()?;
    }

    let stored: i64 = conn.query_row("SELECT count(*) FROM documents", [], |row| row.get(0))?;
    drop(conn);

    let skips = &scan.skips;
    say!(info, "phase 0 index (throwaway; not the collector)");
    say!(info, "database: {}", out.display());
    say!(info,);
    for (name, stats) in [("joplin-lite", &joplin), ("vesper", &vesper)] {
        say!(info, "{name}");
        say!(info, "  documents:                 {}", stats.documents);
        say!(info, "  plain text bytes:          {}", stats.bytes);
        say!(
            info,
            "  Han share:                 {:.1}% ({} Han of {} non-space chars)",
            stats.han_share(),
            stats.han,
            stats.chars
        );
        say!(info, "  empty bodies:              {}", stats.empty);
        say!(info, "  body is only links:        {}", stats.bookmarks);
        say!(
            info,
            "  documents with a URL:      {}",
            stats.with_source_url
        );
        say!(info, "  distinct linked URLs:      {}", stats.urls.len());
        say!(info,);
    }
    say!(info, "jex archive");
    say!(info, "  entries read:              {}", scan.entries);
    say!(
        info,
        "  parsed cleanly:            {}",
        if scan.clean { "yes" } else { "no" }
    );
    if let Some(error) = &scan.error {
        say!(warn, "  archive error:             {error}");
    }
    say!(info, "  notes kept:                {}", scan.notes.len());
    say!(info, "  skipped notebooks:         {}", skips.notebooks);
    say!(info, "  skipped tags:              {}", skips.tags);
    say!(info, "  skipped note_tags:         {}", skips.note_tags);
    say!(info, "  skipped resource items:    {}", skips.resources);
    say!(
        info,
        "  skipped resource files:    {}",
        skips.resource_files
    );
    say!(info, "  skipped directories:       {}", skips.directories);
    say!(info, "  skipped encrypted notes:   {}", skips.encrypted);
    say!(info, "  skipped conflict copies:   {}", skips.conflict);
    say!(info, "  skipped deleted notes:     {}", skips.deleted);
    say!(info, "  skipped malformed items:   {}", skips.malformed);
    say!(info, "  skipped other entries:     {}", skips.other_entries);
    say!(info, "  skipped unreadable items:  {}", skips.unreadable);
    say!(info, "  skipped other types:       {:?}", skips.other_types);
    say!(info,);
    say!(info, "vesper backup");
    say!(info, "  version:                   {:?}", backup.version);
    say!(info, "  feeds:                     {}", backup.feeds.len());
    say!(
        info,
        "  articles:                  {}",
        backup.articles.len()
    );
    say!(info, "  repaired lone surrogates:  {repairs}");
    say!(info,);
    say!(info, "duplicate keys skipped:      {}", duplicates.len());
    for key in duplicates.iter().take(5) {
        say!(info, "  example duplicate:         {key}");
    }
    say!(info,);
    say!(info, "totals");
    say!(info, "  documents table:           {stored}");

    Ok(())
}
