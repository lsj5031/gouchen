//! Stage 1: metadata over the text already in the index. Rules, no model.
//!
//! One `document_meta` row per document: `doc_date`, `doc_kind`, `language`,
//! `parties`, `amounts`, `refs`, each with the source it came from and a
//! `high`/`low` confidence. Two side tables hold what a filter needs as an
//! index instead of a `LIKE '%…%'` scan: `document_year` (every year the text,
//! title or path holds) and `document_kind` (every kind word the document
//! uses, from `retrieval::synonyms`).
//!
//! The date rule is the safety argument: a date filter is satisfied by the
//! structured date **or** by the year in the text, the title or the path. A
//! wrong or `low` date can add a document to a filtered set, never remove one,
//! and a document with no row at all is not filtered at all.

use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use std::time::Instant;

/// The three tables. `ensure` runs this, and so does every command that reads
/// or writes them.
pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS document_meta (
    doc_key         TEXT PRIMARY KEY,
    title           TEXT NOT NULL,
    doc_date        TEXT,
    date_source     TEXT,
    date_confidence TEXT,
    doc_kind        TEXT NOT NULL,
    kind_source     TEXT NOT NULL,
    kind_confidence TEXT NOT NULL,
    language        TEXT NOT NULL,
    parties         TEXT NOT NULL,
    amounts         TEXT NOT NULL,
    refs            TEXT NOT NULL,
    built           TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS document_meta_date ON document_meta (doc_date);
CREATE INDEX IF NOT EXISTS document_meta_kind ON document_meta (doc_kind);
-- One row per kind word a document uses: `watercare`, `bill`, `水费`. The kind
-- filter is an equality lookup here instead of a LIKE over every body.
CREATE TABLE IF NOT EXISTS document_kind (
    word    TEXT NOT NULL,
    doc_key TEXT NOT NULL,
    PRIMARY KEY (word, doc_key)
) WITHOUT ROWID;
-- One row per year in the text, the title or the path: the escape that keeps a
-- wrong date from hiding a document.
CREATE TABLE IF NOT EXISTS document_year (
    year    INTEGER NOT NULL,
    doc_key TEXT NOT NULL,
    PRIMARY KEY (year, doc_key)
) WITHOUT ROWID;
"#;

pub fn ensure(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA)
        .context("cannot create the metadata tables")
}

/// The coarse kinds, in the order they win when several words are present. A
/// `tax invoice` is an invoice, not a bill.
const KINDS: &[(&str, &str)] = &[
    ("tax invoice", "invoice"),
    ("invoice", "invoice"),
    ("receipt", "receipt"),
    ("statement", "statement"),
    ("bill", "bill"),
    ("contract", "contract"),
    ("agreement", "contract"),
];

/// Words that only count in the filename or the title: `note` and `letter` sit
/// in prose all day ("note that …"), so a body match would call half the
/// archive a note.
const TITLE_KINDS: &[(&str, &str)] = &[("letter", "letter"), ("memo", "memo"), ("note", "note")];

const MONTHS: [&str; 12] = [
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
];

const AMOUNT_LABELS: [&str; 6] = ["total", "amount", "gst", "due", "balance", "sum"];

const REF_LABELS: [&str; 7] = [
    "account",
    "invoice",
    "ref",
    "reference",
    "ird",
    "gst",
    "policy",
];

/// One document's metadata, as the rules read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extracted {
    pub doc_date: Option<String>,
    pub date_source: Option<&'static str>,
    pub date_confidence: Option<&'static str>,
    pub doc_kind: &'static str,
    pub kind_source: &'static str,
    pub kind_confidence: &'static str,
    pub language: &'static str,
    pub parties: Vec<String>,
    pub amounts: Vec<(String, String)>,
    pub refs: Vec<String>,
}

/// What a backfill did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Stats {
    pub documents: usize,
    pub dates_high: usize,
    pub dates_low: usize,
    pub dates_none: usize,
    pub from_filename: usize,
    pub from_text: usize,
    pub from_mtime: usize,
    pub kinds_high: usize,
    pub kinds_low: usize,
    pub kinds_other: usize,
    pub en: usize,
    pub zh: usize,
    pub mixed: usize,
    pub parties: usize,
    pub amounts: usize,
    pub refs: usize,
    pub millis: u128,
}

/// The alphanumeric runs of a string, lower case: `2026_Nov_09` is
/// `["2026", "nov", "09"]`, so a pattern is a test on neighbouring runs.
fn runs(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        // ASCII only: a CJK mark is a separator here, so `2026年11月9日` is
        // three runs and the year/month/day pattern reads it.
        if ch.is_ascii_alphanumeric() {
            current.push(ch.to_ascii_lowercase());
        } else if !current.is_empty() {
            out.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

fn month_of(run: &str) -> Option<u32> {
    if run.len() < 3 || run.len() > 9 {
        return None;
    }
    MONTHS
        .iter()
        .position(|name| *name == run || (run.len() == 3 && name.starts_with(run)))
        .map(|index| index as u32 + 1)
}

fn digits(run: &str) -> Option<u32> {
    if run.is_empty() || run.len() > 4 || !run.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    run.parse().ok()
}

fn day_date(year: u32, month: u32, day: u32) -> Option<String> {
    if !(1900..=2099).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some(format!("{year:04}-{month:02}-{day:02}"))
}

fn month_date(year: u32, month: u32) -> Option<String> {
    if !(1900..=2099).contains(&year) || !(1..=12).contains(&month) {
        return None;
    }
    Some(format!("{year:04}-{month:02}"))
}

/// A date in a name or in text, with `high` for a whole day and `low` for a
/// month or a year alone. `year_only` is allowed in a file name and refused in
/// prose: `Licensed Agent REAA 2008` and `Holidays Act 2003` are statute
/// numbers, not dates, and they were three wrong dates in twenty documents.
fn read_date(runs: &[String], year_only: bool) -> Option<(String, &'static str)> {
    for i in 0..runs.len() {
        // `2026 nov 09`, `2026-11-09`, `2026 11 09`, `2026年11月9日`.
        if let Some(year) = digits(&runs[i]).filter(|year| (1900..=2099).contains(year)) {
            if i + 2 < runs.len() {
                let month = month_of(&runs[i + 1]).or_else(|| digits(&runs[i + 1]));
                let day = digits(&runs[i + 2]);
                if let (Some(month), Some(day)) = (month, day) {
                    if let Some(date) = day_date(year, month, day) {
                        return Some((date, "high"));
                    }
                }
            }
            if i + 1 < runs.len() {
                if let Some(month) = month_of(&runs[i + 1]).or_else(|| digits(&runs[i + 1])) {
                    if let Some(date) = month_date(year, month) {
                        return Some((date, "low"));
                    }
                }
            }
            if year_only {
                let year = year.to_string();
                return Some((year, "low"));
            }
            continue;
        }
        // `19 november 2026`.
        if i + 2 < runs.len() {
            let first = digits(&runs[i]);
            let month = month_of(&runs[i + 1]);
            let last = digits(&runs[i + 2]).filter(|year| (1900..=2099).contains(year));
            if let (Some(first), Some(month), Some(year)) = (first, month, last) {
                if let Some(date) = day_date(year, month, first) {
                    return Some((date, "high"));
                }
            }
        }
        // `28/11/2026`, day first as this archive writes it.
        if i + 2 < runs.len() {
            let first = digits(&runs[i]);
            let second = digits(&runs[i + 1]);
            let year = digits(&runs[i + 2]).filter(|year| (1900..=2099).contains(year));
            if let (Some(first), Some(second), Some(year)) = (first, second, year) {
                let (day, month) = if second <= 12 {
                    (first, second)
                } else {
                    (second, first)
                };
                if let Some(date) = day_date(year, month, day) {
                    return Some((date, "high"));
                }
            }
        }
        // `20261128`, `24112026`.
        if runs[i].len() == 8 && runs[i].bytes().all(|b| b.is_ascii_digit()) {
            let head: u32 = runs[i][..4].parse().unwrap_or(0);
            let (year, month, day) = if (1900..=2099).contains(&head) {
                (
                    head,
                    runs[i][4..6].parse().unwrap_or(0),
                    runs[i][6..].parse().unwrap_or(0),
                )
            } else {
                (
                    runs[i][4..].parse().unwrap_or(0),
                    runs[i][2..4].parse().unwrap_or(0),
                    runs[i][..2].parse().unwrap_or(0),
                )
            };
            if let Some(date) = day_date(year, month, day) {
                return Some((date, "high"));
            }
        }
        // `november 2026`.
        if let (Some(month), Some(year)) = (
            month_of(&runs[i]),
            runs.get(i + 1).and_then(|run| digits(run)),
        ) {
            if (1900..=2099).contains(&year) {
                if let Some(date) = month_date(year, month) {
                    return Some((date, "low"));
                }
            }
        }
    }
    None
}

fn date_from_epoch(seconds: i64) -> Option<String> {
    let days = seconds.div_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    day_date(year as u32, month as u32, day as u32)
}

/// The date, in the order stage 1 approved: the filename, then the first 2,000
/// characters, then the file's mtime.
fn read_document_date(
    name: &str,
    body: &str,
    mtime: Option<i64>,
) -> (Option<String>, Option<&'static str>, Option<&'static str>) {
    let from_name = read_date(&runs(name), true);
    let head: String = body.chars().take(2_000).collect();
    // A year alone is a name's business, never prose's.
    let from_text = read_date(&runs(&head), false);
    // The filename first, but a whole day from the text beats a year alone in
    // a name: `Annie report 2026.pdf` is not dated 2026, its text says 19
    // November 2026.
    match (from_name, from_text) {
        (Some((date, "high")), _) => return (Some(date), Some("filename"), Some("high")),
        (_, Some((date, "high"))) => return (Some(date), Some("text"), Some("high")),
        (Some((date, confidence)), _) => return (Some(date), Some("filename"), Some(confidence)),
        (None, Some((date, confidence))) => return (Some(date), Some("text"), Some(confidence)),
        (None, None) => {}
    }
    // A file's mtime is a guess about the document, so it is `low`: the text
    // year still has to be able to add the document to a filtered set.
    if let Some(seconds) = mtime {
        if let Some(date) = date_from_epoch(seconds) {
            return (Some(date), Some("mtime"), Some("low"));
        }
    }
    (None, None, None)
}

fn read_kind(path_title: &str, head: &str) -> (String, &'static str, &'static str) {
    let named = path_title.to_lowercase();
    for (word, kind) in KINDS.iter().chain(TITLE_KINDS.iter()) {
        if contains_word(&named, word) {
            return (kind.to_string(), "filename", "high");
        }
    }
    let head = head.to_lowercase();
    for (word, kind) in KINDS {
        if contains_word(&head, word) {
            return (kind.to_string(), "text", "high");
        }
    }
    ("other".to_string(), "none", "low")
}

/// The synonym check from `retrieval::synonyms`: a CJK phrase anywhere, an
/// ASCII phrase on a word boundary.
fn contains_word(haystack: &str, needle: &str) -> bool {
    crate::retrieval::synonyms::matches_word(haystack, needle)
}

fn read_language(body: &str) -> &'static str {
    let mut han = 0_usize;
    let mut letters = 0_usize;
    for ch in body.chars().take(20_000) {
        if ('\u{4e00}'..='\u{9fff}').contains(&ch) {
            han += 1;
        } else if ch.is_alphabetic() {
            letters += 1;
        }
    }
    let total = han + letters;
    if total == 0 {
        return "en";
    }
    let share = han as f64 / total as f64;
    if share >= 0.30 {
        "zh"
    } else if share <= 0.02 {
        "en"
    } else {
        "mixed"
    }
}

/// Capitalised runs of two or more words, with a company suffix preferred.
fn read_parties(head: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let skip = [
        "the",
        "this",
        "please",
        "if",
        "your",
        "our",
        "dear",
        "date",
        "page",
        "account",
        "total",
        "invoice",
        "statement",
        "bill",
        "note",
        "from",
        "to",
        "term",
        "due",
        "gst",
        "number",
    ];
    let words: Vec<&str> = head.split_whitespace().collect();
    let mut run: Vec<&str> = Vec::new();
    let flush = |run: &mut Vec<&str>, out: &mut Vec<String>| {
        if run.len() >= 2 {
            let text = run
                .join(" ")
                .trim_matches(|c: char| !c.is_alphanumeric())
                .to_string();
            if !out.contains(&text) && out.len() < 8 {
                out.push(text);
            }
        }
        run.clear();
    };
    for word in words {
        let clean = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '&');
        let first = clean.chars().next().unwrap_or(' ');
        let capitalised = first.is_uppercase() && clean.len() > 1;
        let lower = clean.to_lowercase();
        if capitalised && !skip.contains(&lower.as_str()) {
            run.push(clean);
        } else {
            flush(&mut run, &mut out);
        }
        if run.len() >= 5 {
            flush(&mut run, &mut out);
        }
    }
    flush(&mut run, &mut out);
    out
}

/// A number at `from`: digits, a thousands comma dropped, a decimal point
/// kept. Returns the value and the index after it.
fn number_at(chars: &[char], from: usize) -> (Option<String>, usize) {
    let mut i = from;
    let mut seen = false;
    let mut value = String::new();
    while i < chars.len() {
        let ch = chars[i];
        if ch.is_ascii_digit() {
            seen = true;
            value.push(ch);
        } else if ch == ',' && seen {
            // A thousands separator, kept out of the value.
        } else if ch == '.' && seen {
            value.push(ch);
        } else {
            break;
        }
        i += 1;
    }
    // A trailing dot is punctuation, not a decimal point.
    while value.ends_with('.') {
        value.pop();
    }
    if !seen || value.is_empty() {
        (None, i)
    } else {
        (Some(value), i)
    }
}

fn read_amounts(body: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let lower = body.to_lowercase();
    let currency = if lower.contains("nzd") {
        "NZD"
    } else if lower.contains('元') {
        "CNY"
    } else {
        "$"
    };
    let chars: Vec<char> = body.chars().collect();
    let mut i = 0;
    while i < chars.len() && out.len() < 20 {
        let mut take = false;
        let mut from = i;
        if chars[i] == '$' {
            // `$ 184.20` and `$184.20` are both written.
            from = i + 1;
            while from < chars.len() && chars[from].is_whitespace() {
                from += 1;
            }
            take = from < chars.len() && chars[from].is_ascii_digit();
        } else if chars[i].is_ascii_digit() && (i == 0 || !chars[i - 1].is_ascii_digit()) {
            // `Total 184.20`, `GST 12.50`, and `1,234.56 元`.
            let mut start = i;
            while start > 0 && (chars[start - 1].is_alphanumeric() || chars[start - 1] == ':') {
                start -= 1;
            }
            let label: String = chars[start..i].iter().collect();
            let label = label.trim_end_matches(':').to_lowercase();
            let after = chars
                .get(i..)
                .map(|rest| rest.iter().take(20).collect::<String>());
            take = AMOUNT_LABELS.contains(&label.as_str())
                || after.is_some_and(|after| after.contains('元'));
            from = i;
        }
        if !take {
            i += 1;
            continue;
        }
        let (value, next) = number_at(&chars, from);
        if let Some(value) = value {
            if !out.iter().any(|(seen, _)| *seen == value) {
                out.push((value, currency.to_string()));
            }
        }
        i = next.max(i + 1);
    }
    out
}

fn read_refs(body: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let runs = runs(body);
    for (index, run) in runs.iter().enumerate() {
        let long_digits = run.len() >= 5 && run.bytes().all(|b| b.is_ascii_digit());
        let mixed = run.len() >= 5
            && run.bytes().any(|b| b.is_ascii_digit())
            && run.bytes().any(|b| b.is_ascii_alphabetic());
        if !long_digits && !mixed {
            continue;
        }
        let mut text = run.clone();
        if let Some(previous) = index.checked_sub(1).and_then(|i| runs.get(i)) {
            if REF_LABELS.contains(&previous.as_str()) {
                text = format!("{previous} {text}");
            }
        }
        if !out.contains(&text) && out.len() < 20 {
            out.push(text);
        }
    }
    out
}

/// The years a document holds, as 4-digit runs that are not part of a decimal
/// or a thousands group: `0.1975` and `1,975` are not years.
pub fn years_in(text: &str) -> Vec<i64> {
    let chars: Vec<char> = text.chars().collect();
    let mut out: Vec<i64> = Vec::new();
    let mut i = 0;
    while i + 4 <= chars.len() {
        let window = &chars[i..i + 4];
        let all_digits = window.iter().all(char::is_ascii_digit);
        if all_digits {
            let before = if i == 0 { ' ' } else { chars[i - 1] };
            let after = chars.get(i + 4).copied().unwrap_or(' ');
            let bounded = !before.is_ascii_digit()
                && before != '.'
                && before != ','
                && !after.is_ascii_digit();
            if bounded {
                if let Ok(year) = window.iter().collect::<String>().parse::<i64>() {
                    if (1900..=2099).contains(&year) && !out.contains(&year) {
                        out.push(year);
                    }
                }
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// Every kind word the document uses, from the synonym table plus its coarse
/// kind. The kind filter is an equality lookup over these. A word is a plain
/// substring, as the `LIKE '%…%'` scan was: `water` inside `watercare`, `bill`
/// inside `bills`, so the same documents come back from an index.
pub fn kind_words(title_and_path: &str, body: &str, kind: &str) -> Vec<String> {
    let mut words: Vec<String> = vec![kind.to_string()];
    let haystack = format!("{title_and_path}\n{body}").to_lowercase();
    for entry in crate::retrieval::synonyms::KINDS {
        for synonym in entry.synonyms {
            let word = synonym.to_lowercase();
            if words.contains(&word) {
                continue;
            }
            if haystack.contains(&word) {
                words.push(word);
            }
        }
    }
    words
}

/// The rules, for one document. Pure: no database, no clock.
pub fn extract(title: &str, path: &str, body: &str, mtime: Option<i64>) -> Extracted {
    // The name, not the folders around it: an inbox path starts
    // `2026-12-11/...`, and that day is not the document's date.
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let path_title = format!("{path} {title}");
    let name_title = format!("{name} {title}");
    let head: String = body.chars().take(2_000).collect();
    let (doc_date, date_source, date_confidence) = read_document_date(&name_title, body, mtime);
    let (doc_kind, kind_source, kind_confidence) = read_kind(&path_title, &head);
    let kind = doc_kind.as_str();
    Extracted {
        doc_date,
        date_source,
        date_confidence,
        doc_kind: match kind {
            "invoice" => "invoice",
            "receipt" => "receipt",
            "statement" => "statement",
            "bill" => "bill",
            "contract" => "contract",
            "letter" => "letter",
            "memo" => "memo",
            "note" => "note",
            _ => "other",
        },
        kind_source,
        kind_confidence,
        language: read_language(body),
        parties: read_parties(&head),
        amounts: read_amounts(&head),
        refs: read_refs(&head),
    }
}

fn json_array(items: &[String]) -> String {
    let escaped: Vec<String> = items
        .iter()
        .map(|item| {
            let text = item.replace('\\', "\\\\").replace('"', "\\\"");
            format!("\"{text}\"")
        })
        .collect();
    format!("[{}]", escaped.join(","))
}

fn json_amounts(items: &[(String, String)]) -> String {
    let escaped: Vec<String> = items
        .iter()
        .map(|(value, currency)| format!("{{\"value\":\"{value}\",\"currency\":\"{currency}\"}}"))
        .collect();
    format!("[{}]", escaped.join(","))
}

/// Write one document's row and its two index tables. Idempotent: the row is
/// replaced and the word and year rows are rewritten.
pub fn build(
    conn: &Connection,
    doc_key: &str,
    title: &str,
    path: &str,
    body: &str,
    mtime: Option<i64>,
) -> Result<Extracted> {
    let meta = extract(title, path, body, mtime);
    let built = crate::inbox::day_string(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
    );
    conn.execute(
        "INSERT OR REPLACE INTO document_meta
         (doc_key, title, doc_date, date_source, date_confidence, doc_kind, kind_source,
          kind_confidence, language, parties, amounts, refs, built)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            doc_key,
            title,
            meta.doc_date,
            meta.date_source,
            meta.date_confidence,
            meta.doc_kind,
            meta.kind_source,
            meta.kind_confidence,
            meta.language,
            json_array(&meta.parties),
            json_amounts(&meta.amounts),
            json_array(&meta.refs),
            built,
        ],
    )?;
    conn.execute(
        "DELETE FROM document_kind WHERE doc_key = ?1",
        params![doc_key],
    )?;
    for word in kind_words(&format!("{path} {title}"), body, meta.doc_kind) {
        conn.execute(
            "INSERT OR IGNORE INTO document_kind (word, doc_key) VALUES (?1, ?2)",
            params![word, doc_key],
        )?;
    }
    conn.execute(
        "DELETE FROM document_year WHERE doc_key = ?1",
        params![doc_key],
    )?;
    let mut years = years_in(&format!("{path} {title}\n{body}"));
    if let Some(date) = &meta.doc_date {
        if let Ok(year) = date[..4].parse::<i64>() {
            if !years.contains(&year) {
                years.push(year);
            }
        }
    }
    for year in years {
        conn.execute(
            "INSERT OR IGNORE INTO document_year (year, doc_key) VALUES (?1, ?2)",
            params![year, doc_key],
        )?;
    }
    Ok(meta)
}

/// One pass over the documents the table does not hold yet. The bot runs this
/// after its inbox sweep, and `gc meta backfill` runs it over everything.
pub fn fill_missing(conn: &mut Connection) -> Result<Stats> {
    ensure(conn)?;
    let rows: Vec<(String, String, String, String, Option<i64>)> = {
        let mut stmt = conn.prepare(
            "SELECT d.doc_key, d.title, d.external_id, d.body, s.mtime
             FROM documents d
             LEFT JOIN document_meta m ON m.doc_key = d.doc_key
             LEFT JOIN source_files s ON s.path = d.source || ':' || d.external_id
             WHERE m.doc_key IS NULL",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    Ok(write_all(conn, &rows))
}

/// One pass over every document, used by `gc meta backfill --rebuild`.
pub fn rebuild(conn: &mut Connection) -> Result<Stats> {
    ensure(conn)?;
    let rows: Vec<(String, String, String, String, Option<i64>)> = {
        let mut stmt = conn.prepare(
            "SELECT d.doc_key, d.title, d.external_id, d.body, s.mtime
             FROM documents d
             LEFT JOIN source_files s ON s.path = d.source || ':' || d.external_id",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    Ok(write_all(conn, &rows))
}

type Row = (String, String, String, String, Option<i64>);

fn write_all(conn: &mut Connection, rows: &[Row]) -> Stats {
    let started = Instant::now();
    let mut stats = Stats::default();
    let tx = conn.transaction();
    let Ok(tx) = tx else {
        return stats;
    };
    for (key, title, path, body, mtime) in rows {
        let Ok(meta) = build(&tx, key, title, path, body, *mtime) else {
            continue;
        };
        stats.documents += 1;
        match meta.date_confidence {
            Some("high") => stats.dates_high += 1,
            Some("low") => stats.dates_low += 1,
            _ => stats.dates_none += 1,
        }
        match meta.date_source {
            Some("filename") => stats.from_filename += 1,
            Some("text") => stats.from_text += 1,
            Some("mtime") => stats.from_mtime += 1,
            _ => {}
        }
        if meta.kind_confidence == "high" {
            stats.kinds_high += 1;
        } else {
            stats.kinds_low += 1;
            if meta.doc_kind == "other" {
                stats.kinds_other += 1;
            }
        }
        match meta.language {
            "zh" => stats.zh += 1,
            "mixed" => stats.mixed += 1,
            _ => stats.en += 1,
        }
        if !meta.parties.is_empty() {
            stats.parties += 1;
        }
        if !meta.amounts.is_empty() {
            stats.amounts += 1;
        }
        if !meta.refs.is_empty() {
            stats.refs += 1;
        }
    }
    if tx.commit().is_err() {
        return stats;
    }
    stats.millis = started.elapsed().as_millis();
    stats
}

/// `gc meta backfill`, and the same pass at the start of `gc bot`.
pub fn run(db_path: &std::path::Path, rebuild_all: bool) -> Result<Stats> {
    let mut conn =
        Connection::open(db_path).with_context(|| format!("cannot open {}", db_path.display()))?;
    if rebuild_all {
        rebuild(&mut conn)
    } else {
        fill_missing(&mut conn)
    }
}

/// `gc meta show`: one row, as `gc meta backfill` wrote it.
pub fn show(db_path: &std::path::Path, key: &str) -> Result<()> {
    let conn =
        Connection::open(db_path).with_context(|| format!("cannot open {}", db_path.display()))?;
    ensure(&conn)?;
    let mut stmt = conn.prepare(
        "SELECT doc_date, date_source, date_confidence, doc_kind, kind_source, kind_confidence,
                language, parties, amounts, refs
         FROM document_meta WHERE doc_key = ?1",
    )?;
    let row = stmt.query_row(params![key], |row| {
        Ok([
            row.get::<_, Option<String>>(0)?.unwrap_or_default(),
            row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, String>(6)?,
            row.get::<_, String>(7)?,
            row.get::<_, String>(8)?,
            row.get::<_, String>(9)?,
        ])
    });
    let columns = [
        "doc_date",
        "date_source",
        "date_confidence",
        "doc_kind",
        "kind_source",
        "kind_confidence",
        "language",
        "parties",
        "amounts",
        "refs",
    ];
    match row {
        Ok(values) => {
            say!(info, "key: {key}");
            for (column, value) in columns.iter().zip(values) {
                say!(info, "{column}: {value}");
            }
            Ok(())
        }
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            say!(warn, "no metadata row for {key}. Run `gc meta backfill`.");
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date_of(
        path: &str,
        body: &str,
    ) -> (Option<String>, Option<&'static str>, Option<&'static str>) {
        read_document_date(path, body, None)
    }

    #[test]
    fn a_filename_gives_a_whole_day_at_high() {
        let (date, source, confidence) = date_of("Metro Water_Bill_4021876-03_2026_Nov_09.pdf", "");
        assert_eq!(date.as_deref(), Some("2026-11-09"));
        assert_eq!(source, Some("filename"));
        assert_eq!(confidence, Some("high"));
    }

    #[test]
    fn the_three_filename_shapes_the_stage_named() {
        assert_eq!(
            date_of("2026_Nov_09 statement.pdf", "").0.as_deref(),
            Some("2026-11-09")
        );
        assert_eq!(
            date_of("24112026 water.pdf", "").0.as_deref(),
            Some("2026-11-24")
        );
        assert_eq!(
            date_of("20261128 rates.pdf", "").0.as_deref(),
            Some("2026-11-28")
        );
    }

    #[test]
    fn a_month_or_a_year_alone_is_low() {
        let (date, _, confidence) = date_of("Metro Water_Bill_2026_Nov.pdf", "");
        assert_eq!(date.as_deref(), Some("2026-11"));
        assert_eq!(confidence, Some("low"));
        let (date, _, confidence) = date_of("notes 2026.pdf", "");
        assert_eq!(date.as_deref(), Some("2026"));
        assert_eq!(confidence, Some("low"));
    }

    #[test]
    fn the_text_is_read_when_the_filename_holds_no_date() {
        let (date, source, confidence) =
            date_of("Annie report.pdf", "End Year Report\n19 November 2026\n");
        assert_eq!(date.as_deref(), Some("2026-11-19"));
        assert_eq!(source, Some("text"));
        assert_eq!(confidence, Some("high"));
        assert_eq!(
            date_of("scan.pdf", "水费单 2026年11月9日").0.as_deref(),
            Some("2026-11-09")
        );
        assert_eq!(
            date_of("scan.pdf", "2026-11-28").0.as_deref(),
            Some("2026-11-28")
        );
    }

    #[test]
    fn the_folder_a_file_sits_in_is_not_its_date() {
        let meta = extract(
            "Metro Water Bill",
            "2026-12-11/8f8fe528fd3e/Metro Water_Bill_4021876-03_2026_Nov_09.pdf",
            "",
            None,
        );
        assert_eq!(meta.doc_date.as_deref(), Some("2026-11-09"));
        assert_eq!(meta.date_source, Some("filename"));
        assert_eq!(meta.date_confidence, Some("high"));
    }

    #[test]
    fn a_whole_day_in_the_text_beats_a_year_in_the_name() {
        let meta = extract(
            "Annie report 2026",
            "2026-12-11/8f8fe528fd3e/Annie report 2026.pdf",
            "End Year Report\n19 November 2026\n",
            None,
        );
        assert_eq!(meta.doc_date.as_deref(), Some("2026-11-19"));
        assert_eq!(meta.date_source, Some("text"));
        assert_eq!(meta.date_confidence, Some("high"));
    }

    #[test]
    fn the_first_two_thousand_characters_only() {
        let mut body = "x".repeat(2_500);
        body.push_str(" 19 November 2026");
        assert_eq!(date_of("plain.pdf", &body).0, None);
    }

    /// A statute number is not a date: `REAA 2008`, `Holidays Act 2003`.
    #[test]
    fn a_year_alone_in_prose_is_not_a_date() {
        let meta = extract(
            "LIM",
            "243 Example Road - LIM.pdf",
            "Licensed Agent REAA 2008 is passing over the information",
            None,
        );
        assert_eq!(meta.doc_date, None, "a statute number is not a date");
        let meta = extract(
            "Leave Policy",
            "leave policy.pdf",
            "in accordance with the Holidays Act 2003",
            None,
        );
        assert_eq!(meta.doc_date, None);
    }

    #[test]
    fn a_month_or_a_whole_day_may_still_come_from_prose() {
        let meta = extract("FYI", "fyi.txt", "19 November 2026", None);
        assert_eq!(meta.doc_date.as_deref(), Some("2026-11-19"));
        assert_eq!(meta.date_confidence, Some("high"));
        let meta = extract("FYI", "fyi.txt", "Rates from November 2026", None);
        assert_eq!(meta.doc_date.as_deref(), Some("2026-11"));
        assert_eq!(meta.date_confidence, Some("low"));
    }

    #[test]
    fn the_mtime_is_the_last_source_and_it_is_low() {
        let (date, source, confidence) =
            read_document_date("plain.pdf", "no date here", Some(1_797_030_518));
        // Seconds since the epoch are UTC: 12:08 NZDT on the 12th is the 11th.
        assert_eq!(date.as_deref(), Some("2026-12-11"));
        assert_eq!(source, Some("mtime"));
        assert_eq!(confidence, Some("low"));
    }

    #[test]
    fn a_kind_comes_from_the_filename_first() {
        let meta = extract(
            "Metro Water bill",
            "Metro Water_Bill_4021876.pdf",
            "Your account is ready",
            None,
        );
        assert_eq!(meta.doc_kind, "bill");
        assert_eq!(meta.kind_source, "filename");
        let meta = extract("Tax invoice 88", "88.pdf", "", None);
        assert_eq!(meta.doc_kind, "invoice");
        let meta = extract("Story", "story.txt", "a plain essay about rivers", None);
        assert_eq!(meta.doc_kind, "other");
        assert_eq!(meta.kind_confidence, "low");
    }

    #[test]
    fn note_only_counts_in_a_name_not_in_prose() {
        let meta = extract("Meeting", "meeting.txt", "Note that the rent is due", None);
        assert_eq!(meta.doc_kind, "other");
        let meta = extract("Meeting note", "meeting-note.txt", "", None);
        assert_eq!(meta.doc_kind, "note");
    }

    #[test]
    fn language_is_counted_not_guessed() {
        assert_eq!(read_language("The water bill is due"), "en");
        assert_eq!(
            read_language("水费单的费用是 184.20 元，到期日十一月"),
            "zh"
        );
        let mixed =
            read_language("Metro Water 水费单 2026 年 11 月 9 日 account 4021876 total 184.20");
        assert!(mixed == "mixed" || mixed == "en", "{mixed}");
    }

    #[test]
    fn years_skip_decimals_and_thousands() {
        assert_eq!(years_in("0.1975 and 1,975.00"), Vec::<i64>::new());
        assert_eq!(years_in("in 2026."), vec![2026]);
        assert_eq!(years_in("2026年11月9日"), vec![2026]);
        assert_eq!(years_in("2026-11-09"), vec![2026]);
    }

    #[test]
    fn amounts_keep_the_value_and_the_currency() {
        let meta = extract("Bill", "bill.pdf", "Total due: $ 184.20 and $ 307.63", None);
        assert_eq!(
            meta.amounts,
            vec![
                ("184.20".to_string(), "$".to_string()),
                ("307.63".to_string(), "$".to_string())
            ]
        );
        let meta = extract("Bill", "bill.pdf", "NZD $ 1,234.56", None);
        assert_eq!(meta.amounts[0], ("1234.56".to_string(), "NZD".to_string()));
    }

    #[test]
    fn refs_keep_the_word_that_names_them() {
        let meta = extract(
            "Bill",
            "bill.pdf",
            "Account 4021876 and invoice 4021876-03",
            None,
        );
        assert!(
            meta.refs.contains(&"account 4021876".to_string()),
            "{:?}",
            meta.refs
        );
    }

    #[test]
    fn kind_words_hold_the_synonyms_the_filter_asks_for() {
        let words = kind_words(
            "Watercare_Bill_2026_Nov_09.pdf Watercare bill",
            "Your Watercare account",
            "bill",
        );
        assert!(words.contains(&"watercare".to_string()));
        assert!(words.contains(&"water".to_string()));
        assert!(words.contains(&"bill".to_string()));
    }
}
