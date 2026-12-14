//! Stage 4, first half: every passage knows its parent.
//!
//! A parent is a section of a document: a page of a PDF, a numbered or
//! capitalised heading block. A document with no detected break has no parent
//! row at all — `parent_id` stays NULL and the whole document is its parent,
//! which is the fallback rule and needs no write.
//!
//! Sections are found from the passages already stored, so nothing is
//! re-chunked and nothing is re-embedded.

use anyhow::Result;
use rusqlite::Connection;
use std::time::Instant;

/// What a backfill did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Summary {
    /// Documents that hold at least one detected break.
    pub documents: usize,
    /// Passages that now carry a parent id.
    pub passages: usize,
    /// Parents written: one per section.
    pub parents: usize,
    pub ms: u128,
}

/// The column and its index. Additive: a passage of an older index has no
/// parent and works as before.
pub fn ensure_column(conn: &Connection) -> Result<()> {
    let has: i64 = conn.query_row(
        "SELECT count(*) FROM pragma_table_info('passages') WHERE name = 'parent_id'",
        [],
        |row| row.get(0),
    )?;
    if has == 0 {
        conn.execute_batch("ALTER TABLE passages ADD COLUMN parent_id TEXT;")?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS passages_parent ON passages (doc_key, parent_id);",
    )?;
    Ok(())
}

/// Fill the parents of every document that can have sections: a folder file
/// with page or heading breaks. A note, an email, a web page and a feed item
/// are one parent each, so they are left NULL.
pub fn fill(conn: &Connection) -> Result<Summary> {
    let started = Instant::now();
    let mut summary = Summary::default();
    let keys: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT doc_key FROM documents WHERE source LIKE 'folder:%' ORDER BY doc_key",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    for key in &keys {
        let (sections, passages) = fill_document(conn, key)?;
        if sections > 0 {
            summary.documents += 1;
            summary.parents += sections;
            summary.passages += passages;
        }
    }
    summary.ms = started.elapsed().as_millis();
    Ok(summary)
}

/// Fill one document. Returns the sections written and the passages they cover,
/// or zeros when the document has no break.
pub fn fill_document(conn: &Connection, doc_key: &str) -> Result<(usize, usize)> {
    let rows: Vec<(i64, String)> = {
        let mut stmt = conn.prepare_cached(
            "SELECT ordinal, body FROM passages WHERE doc_key = ?1 ORDER BY ordinal",
        )?;
        let rows = stmt.query_map([doc_key], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    if rows.len() < 2 {
        clear(conn, doc_key)?;
        return Ok((0, 0));
    }
    let mut starts: Vec<i64> = vec![rows[0].0];
    for index in 1..rows.len() {
        if starts_section(&rows[index - 1].1, &rows[index].1) {
            starts.push(rows[index].0);
        }
    }
    if starts.len() < 2 {
        clear(conn, doc_key)?;
        return Ok((0, 0));
    }
    let mut stmt = conn.prepare_cached(
        "UPDATE passages SET parent_id = ?1 WHERE doc_key = ?2 AND ordinal >= ?3 AND ordinal < ?4",
    )?;
    for (index, start) in starts.iter().enumerate() {
        let end = starts.get(index + 1).copied().unwrap_or(i64::MAX);
        let parent = format!("{doc_key}#{start}");
        stmt.execute(rusqlite::params![parent, doc_key, start, end])?;
    }
    Ok((starts.len(), rows.len()))
}

/// A document with fewer than two sections is one parent: the whole document,
/// which is what a NULL means. Clearing keeps a re-run honest after a rule
/// changes.
fn clear(conn: &Connection, doc_key: &str) -> Result<()> {
    conn.prepare_cached(
        "UPDATE passages SET parent_id = NULL WHERE doc_key = ?1 AND parent_id IS NOT NULL",
    )?
    .execute([doc_key])?;
    Ok(())
}

/// Does `current` open a new section after `previous`?
///
/// Three markers, in order of how sure they are: a page break in the previous
/// passage, a page footer ending it, or a heading line opening this one.
pub fn starts_section(previous: &str, current: &str) -> bool {
    if previous.contains('\u{c}') {
        return true;
    }
    if previous.lines().any(is_page_line) {
        return true;
    }
    match first_line(current) {
        Some(line) => is_numbered_heading(line) || is_caps_heading(line),
        None => false,
    }
}

fn first_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

/// A footer like `Page 3`, `Page 3 of 12`, `- 3 -` or `3`.
pub fn is_page_line(line: &str) -> bool {
    let line = line
        .trim()
        .trim_matches(|c: char| c == '-' || c == '\u{2013}' || c == ' ')
        .trim();
    if line.is_empty() {
        return false;
    }
    let lower = line.to_lowercase();
    if let Some(rest) = lower.strip_prefix("page ") {
        let rest = rest.trim();
        let number = rest.split(" of ").next().unwrap_or(rest).trim();
        return !number.is_empty()
            && number.chars().all(|c| c.is_ascii_digit())
            && number.len() <= 4;
    }
    line.chars().all(|c| c.is_ascii_digit()) && line.len() <= 4
}

/// `3.2 Water supply`, `12.`, `4) Fees`.
fn is_numbered_heading(line: &str) -> bool {
    if line.chars().count() > 80 {
        return false;
    }
    let mut words = line.split_whitespace();
    let Some(head) = words.next() else {
        return false;
    };
    let head = head.trim_end_matches(['.', ')']);
    if head.is_empty() || !head.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return false;
    }
    // A section number, not an amount: `3.2`, `12`, `4.1.1`. Each part is one
    // or two digits, so `184.20` is a sum, and the word after it must be a
    // word, so `184.20 30 Nov 2026` stays a sum.
    let parts: Vec<&str> = head.split('.').collect();
    if parts.len() > 3 || parts.iter().any(|part| part.is_empty() || part.len() > 2) {
        return false;
    }
    match words.next() {
        Some(word) => word.chars().any(|c| c.is_alphabetic()),
        None => false,
    }
}

/// `LAND INFORMATION MEMORANDUM`, `LIM 12/11/2021`.
fn is_caps_heading(line: &str) -> bool {
    let count = line.chars().count();
    if !(3..=60).contains(&count) {
        return false;
    }
    let letters: Vec<char> = line.chars().filter(|c| c.is_alphabetic()).collect();
    if letters.len() < 3 || !letters.iter().all(|c| c.is_uppercase()) {
        return false;
    }
    // `GST` alone is a tax code in the middle of a bill, not a heading.
    letters.len() >= 4 || line.split_whitespace().count() >= 2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_footer_ends_a_section() {
        assert!(is_page_line("Page 3"));
        assert!(is_page_line("Page 3 of 12"));
        assert!(is_page_line("- 12 -"));
        assert!(!is_page_line("Statement and tax invoice"));
        assert!(!is_page_line("Page"));
    }

    #[test]
    fn a_heading_opens_one() {
        assert!(is_numbered_heading("3.2 Water supply"));
        assert!(is_numbered_heading("12. Fees"));
        assert!(!is_numbered_heading("184.20"));
        assert!(is_caps_heading("LAND INFORMATION MEMORANDUM"));
        assert!(!is_caps_heading("Statement and tax invoice"));
        assert!(!is_caps_heading("GST"));
    }

    #[test]
    fn a_bill_without_breaks_keeps_one_parent() {
        let first = "Statement and tax invoice Metro Water Services Limited";
        let second = "184.20 30 Nov 2026 Account number: 4021876-03";
        assert!(!starts_section(first, second));
    }

    #[test]
    fn a_page_break_is_a_section() {
        assert!(starts_section("... end of page \u{c}", "next page"));
    }
}
