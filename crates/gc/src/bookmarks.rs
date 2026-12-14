//! The bookmark queue: Joplin notes that are links, and which of them already
//! point at a page the corpus holds.
//!
//! Reads only. It runs no query against the network and changes no row.

use anyhow::{Context, Result};
use rusqlite::Connection;
use std::collections::BTreeMap;
use std::path::Path;

use crate::phase0::text;

/// One bookmark link, with the note it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub doc_key: String,
    pub note_title: String,
    pub url: String,
    pub host: String,
    pub label: Option<String>,
    /// The indexed document that holds this page, when there is one.
    pub resolved: Option<String>,
}

/// Every bookmark link, in URL order.
///
/// A link resolves when its canonical URL is the `source_url` of an indexed
/// document, or the URL another note already records in `item_links`. The note
/// itself never resolves its own link.
pub fn entries(conn: &Connection, unresolved_only: bool, limit: usize) -> Result<Vec<Entry>> {
    let mut indexed: BTreeMap<String, String> = BTreeMap::new();
    {
        // A clipped note and a fetched article can share one URL. The article
        // wins, so a bookmark resolves to the page, not to its own note.
        let mut stmt = conn.prepare(
            "SELECT doc_key, source_url FROM documents
             WHERE source_url IS NOT NULL AND trim(source_url) <> ''
             ORDER BY is_bookmark ASC, rowid ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (doc_key, url) = row?;
            indexed.entry(text::match_url(&url)).or_insert(doc_key);
        }
    }
    {
        // A page another note already cites, when that note is not itself a
        // bookmark: the article may be indexed under a different URL.
        let mut stmt = conn.prepare(
            "SELECT l.url, l.doc_key FROM item_links l
             JOIN documents d ON d.doc_key = l.doc_key
             WHERE d.is_bookmark = 0",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (url, doc_key) = row?;
            indexed.entry(text::match_url(&url)).or_insert(doc_key);
        }
    }

    let mut out = Vec::new();
    let mut stmt = conn.prepare(
        "SELECT d.doc_key, d.title, l.url, l.host, l.label
         FROM item_links l
         JOIN documents d ON d.doc_key = l.doc_key
         WHERE d.source = 'joplin-lite' AND d.is_bookmark = 1
         ORDER BY l.url, d.doc_key",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, Option<String>>(4)?,
        ))
    })?;
    for row in rows {
        let (doc_key, note_title, url, host, label) = row?;
        let resolved = indexed
            .get(&text::match_url(&url))
            .filter(|target| **target != doc_key)
            .cloned();
        if unresolved_only && resolved.is_some() {
            continue;
        }
        out.push(Entry {
            doc_key,
            note_title,
            url,
            host,
            label,
            resolved,
        });
        if out.len() >= limit {
            break;
        }
    }
    Ok(out)
}

/// Counts over the whole queue, not over one page of it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub bookmarks: usize,
    pub resolved: usize,
    pub unresolved: usize,
}

pub fn counts(conn: &Connection) -> Result<Counts> {
    let all = entries(conn, false, usize::MAX)?;
    let resolved = all.iter().filter(|entry| entry.resolved.is_some()).count();
    Ok(Counts {
        bookmarks: all.len(),
        resolved,
        unresolved: all.len() - resolved,
    })
}

/// `gc bookmarks list`. Prints and changes nothing.
pub fn run(db: &Path, unresolved_only: bool, limit: usize) -> Result<()> {
    let (conn, _template) =
        crate::xposts::open(db).with_context(|| format!("cannot open {}", db.display()))?;
    let counts = counts(&conn)?;
    let entries = entries(&conn, unresolved_only, limit)?;

    say!(info, "gc bookmarks list");
    say!(info, "database:  {}", db.display());
    say!(
        info,
        "bookmark links: {} (resolved: {}, unresolved: {})",
        counts.bookmarks,
        counts.resolved,
        counts.unresolved
    );
    say!(
        info,
        "listing:   {} (limit {}), no network call",
        if unresolved_only {
            "unresolved only"
        } else {
            "all"
        },
        limit
    );
    say!(info,);
    for entry in &entries {
        say!(
            info,
            "{} | {} | {} | {} | {}",
            entry.url,
            entry.host,
            entry.label.as_deref().unwrap_or("-"),
            entry.note_title,
            match &entry.resolved {
                Some(doc_key) => format!("resolved: {doc_key}"),
                None => "unresolved".to_string(),
            }
        );
    }
    if entries.len() < counts.bookmarks && !unresolved_only {
        say!(info,);
        say!(info, "{} more not shown", counts.bookmarks - entries.len());
    }
    Ok(())
}
