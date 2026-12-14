//! Reader for a Joplin JEX export: a tar stream of item files.
//!
//! Each item file holds the item body, a blank line, then `key: value` lines.
//! A note has no `title` field: its first body line is the title.

use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;

pub const TYPE_NOTE: u8 = 1;

#[derive(Debug)]
pub struct Note {
    pub id: String,
    pub title: String,
    pub body: String,
    pub markup_language: u64,
    pub source_url: Option<String>,
    pub parent_id: Option<String>,
    pub created: Option<String>,
    pub updated: Option<String>,
}

#[derive(Debug, Default)]
pub struct Skips {
    pub notebooks: usize,
    pub tags: usize,
    pub note_tags: usize,
    pub resources: usize,
    pub other_types: BTreeMap<u8, usize>,
    pub encrypted: usize,
    pub conflict: usize,
    pub deleted: usize,
    pub malformed: usize,
    pub resource_files: usize,
    pub directories: usize,
    pub other_entries: usize,
    pub unreadable: usize,
}

impl Skips {
    /// The counts that are not zero, in one line. `None` means every item in
    /// the archive became a note or was not an item at all.
    pub fn line(&self) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        let mut add = |name: &str, count: usize| {
            if count > 0 {
                parts.push(format!("{name} {count}"));
            }
        };
        add("malformed", self.malformed);
        add("unreadable", self.unreadable);
        add("encrypted", self.encrypted);
        add("conflict", self.conflict);
        add("deleted", self.deleted);
        add("notebook", self.notebooks);
        add("tag", self.tags);
        add("note tag", self.note_tags);
        add("resource", self.resources);
        for (kind, count) in &self.other_types {
            add(&format!("type {kind}"), *count);
        }
        (!parts.is_empty()).then(|| parts.join(", "))
    }
}

#[derive(Debug)]
pub struct Scan {
    pub notes: Vec<Note>,
    pub skips: Skips,
    pub entries: usize,
    pub clean: bool,
    pub error: Option<String>,
}

struct Item<'a> {
    body: &'a str,
    fields: Vec<(&'a str, &'a str)>,
}

impl Item<'_> {
    fn field(&self, key: &str) -> Option<&str> {
        self.fields.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
    }
}

/// The body is everything before the last `\n\nid: `; the rest is the field block.
/// An item with an empty body starts at `id: `.
fn parse_item(text: &str) -> Option<Item<'_>> {
    let (body, props) = match text.rfind("\n\nid: ") {
        Some(i) => (&text[..i], &text[i + 2..]),
        None if text.starts_with("id: ") => ("", text),
        None => return None,
    };
    let mut fields = Vec::new();
    for line in props.lines() {
        match line.split_once(": ") {
            Some((k, v)) => fields.push((k.trim(), v.trim())),
            None => {
                if let Some((k, v)) = line.split_once(':') {
                    fields.push((k.trim(), v.trim()));
                }
            }
        }
    }
    if fields.is_empty() {
        return None;
    }
    Some(Item { body, fields })
}

/// A note's first body line is its title in this format.
fn split_title(text: &str) -> (String, String) {
    let mut parts = text.splitn(2, '\n');
    let title = parts.next().unwrap_or("").trim().to_string();
    let body = parts
        .next()
        .unwrap_or("")
        .trim_start_matches(['\n', '\r'])
        .to_string();
    (title, body)
}

pub fn scan(path: &Path) -> Result<Scan> {
    let file =
        File::open(path).with_context(|| format!("cannot open JEX archive {}", path.display()))?;
    let mut archive = tar::Archive::new(std::io::BufReader::new(file));
    let mut scan = Scan {
        notes: Vec::new(),
        skips: Skips::default(),
        entries: 0,
        clean: true,
        error: None,
    };

    let entries = match archive.entries() {
        Ok(entries) => entries,
        Err(e) => {
            scan.clean = false;
            scan.error = Some(format!("cannot read the tar stream: {e}"));
            return Ok(scan);
        }
    };

    for entry in entries {
        let mut entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                scan.clean = false;
                scan.error = Some(format!("stopped after {} entries: {e}", scan.entries));
                break;
            }
        };
        scan.entries += 1;

        let entry_type = entry.header().entry_type();
        let is_dir = entry_type.is_dir();
        let name = match entry.path() {
            Ok(path) => path.to_string_lossy().to_string(),
            Err(_) => {
                scan.skips.unreadable += 1;
                continue;
            }
        };
        let in_resources = name.starts_with("resources/") || name.starts_with("./resources/");
        if is_dir {
            scan.skips.directories += 1;
            continue;
        }
        if in_resources {
            scan.skips.resource_files += 1;
            continue;
        }
        if !entry_type.is_file() {
            // PAX or GNU long-name headers, not items.
            scan.skips.other_entries += 1;
            continue;
        }

        let mut text = String::new();
        if entry.read_to_string(&mut text).is_err() {
            scan.skips.unreadable += 1;
            continue;
        }

        let Some(item) = parse_item(&text) else {
            scan.skips.malformed += 1;
            continue;
        };

        let ty: u8 = item
            .field("type_")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if ty != TYPE_NOTE {
            match ty {
                2 => scan.skips.notebooks += 1,
                4 => scan.skips.resources += 1,
                5 => scan.skips.tags += 1,
                6 => scan.skips.note_tags += 1,
                other => *scan.skips.other_types.entry(other).or_insert(0) += 1,
            }
            continue;
        }
        if item.field("encryption_applied") == Some("1") {
            scan.skips.encrypted += 1;
            continue;
        }
        if item.field("is_conflict") == Some("1") {
            scan.skips.conflict += 1;
            continue;
        }
        if item
            .field("deleted_time")
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(0)
            > 0
        {
            scan.skips.deleted += 1;
            continue;
        }

        let markup_language: u64 = item
            .field("markup_language")
            .and_then(|v| v.parse().ok())
            .unwrap_or(1);
        let (mut title, mut body) = split_title(item.body);
        if markup_language == 2 {
            title = super::text::strip_html(&title);
            body = super::text::strip_html(&body);
        }

        let non_empty = |key: &str| {
            item.field(key)
                .filter(|v| !v.trim().is_empty())
                .map(str::to_string)
        };

        scan.notes.push(Note {
            id: item.field("id").unwrap_or("").to_string(),
            title,
            body,
            markup_language,
            source_url: non_empty("source_url"),
            parent_id: non_empty("parent_id"),
            created: non_empty("created_time"),
            updated: non_empty("updated_time"),
        });
    }

    Ok(scan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_skips_that_happened_make_one_line() {
        let mut skips = Skips {
            malformed: 2,
            deleted: 1,
            notebooks: 4,
            ..Skips::default()
        };
        skips.other_types.insert(9, 3);
        let line = skips.line().unwrap();
        assert_eq!(line, "malformed 2, deleted 1, notebook 4, type 9 3");
        assert!(Skips::default().line().is_none());
    }
}
