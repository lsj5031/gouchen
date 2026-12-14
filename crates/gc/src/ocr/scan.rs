//! Which images the export holds, and which note each one sits in.
//!
//! Joplin writes an image into a note body as `:/<resource id>`, so the note's
//! text maps a resource to its note and its place in that note. The binary
//! lives beside the note in the same tar, under `resources/`. Some resources
//! are not linked from any note any more; they are still in the archive.

use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::Path;

use super::super::phase0::jex;

/// Formats Vision reads as a picture. SVG is left out: it is markup, not a raster.
const RASTER: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff", "heic", "heif",
];

#[derive(Debug, Clone)]
pub struct ImageRef {
    pub resource_id: String,
    /// Empty when no note links this image.
    pub doc_key: String,
    pub title: String,
    /// Which image of the note, 0-based, by first appearance.
    pub ordinal: i64,
    pub extension: String,
}

#[derive(Debug, Default)]
pub struct Tally {
    /// Raster resource files in the archive.
    pub in_archive: usize,
    /// Of those, the ones to read.
    pub wanted: usize,
    /// Wanted but never reached because of `--limit`.
    pub left: usize,
}

/// Resource id to the note that shows it.
pub fn links(jex_path: &Path) -> Result<HashMap<String, ImageRef>> {
    let scan = jex::scan(jex_path)?;
    let mut map: HashMap<String, ImageRef> = HashMap::new();
    for note in &scan.notes {
        let doc_key = format!("joplin:{}", note.id);
        let mut ordinal = 0;
        for resource_id in resource_ids(&note.body) {
            if map.contains_key(&resource_id) {
                continue;
            }
            map.insert(
                resource_id.clone(),
                ImageRef {
                    resource_id,
                    doc_key: doc_key.clone(),
                    title: note.title.clone(),
                    ordinal,
                    extension: String::new(),
                },
            );
            ordinal += 1;
        }
    }
    Ok(map)
}

/// The `:/<id>` references of a note body, in order, without repeats.
fn resource_ids(body: &str) -> Vec<String> {
    const HEX: usize = 32;
    let bytes = body.as_bytes();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i + 2 + HEX <= bytes.len() {
        if bytes[i] == b':' && bytes[i + 1] == b'/' {
            let start = i + 2;
            let candidate = &bytes[start..start + HEX];
            if candidate.iter().all(u8::is_ascii_hexdigit) {
                // All ASCII hex, so this slice is valid UTF-8.
                let id = std::str::from_utf8(candidate).expect("hex digits are UTF-8");
                if !out.iter().any(|seen| seen.as_str() == id) {
                    out.push(id.to_ascii_lowercase());
                }
                i = start + HEX;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// What to read and what to leave alone.
pub struct Plan<'a> {
    pub links: &'a HashMap<String, ImageRef>,
    pub skip: &'a HashSet<String>,
    pub force: bool,
    pub limit: Option<usize>,
}

/// Calls `visit` with the bytes of every raster resource the plan wants.
pub fn for_each_image<F>(jex_path: &Path, plan: &Plan, mut visit: F) -> Result<Tally>
where
    F: FnMut(&ImageRef, &[u8]) -> Result<()>,
{
    let file = File::open(jex_path)
        .with_context(|| format!("cannot open JEX archive {}", jex_path.display()))?;
    let mut archive = tar::Archive::new(std::io::BufReader::new(file));
    let mut tally = Tally::default();
    for entry in archive.entries()? {
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let name = entry.path()?.to_string_lossy().to_string();
        let name = name.strip_prefix("./").unwrap_or(&name);
        let Some(rest) = name.strip_prefix("resources/") else {
            continue;
        };
        let Some((rid, extension)) = rest.rsplit_once('.') else {
            continue;
        };
        let extension = extension.to_ascii_lowercase();
        if !RASTER.contains(&extension.as_str()) {
            continue;
        }
        tally.in_archive += 1;

        let rid = rid.to_ascii_lowercase();
        if !plan.force && plan.skip.contains(&rid) {
            continue;
        }
        if plan.limit.is_some_and(|limit| tally.wanted >= limit) {
            tally.left += 1;
            continue;
        }
        let mut image = plan.links.get(&rid).cloned().unwrap_or(ImageRef {
            resource_id: rid.clone(),
            doc_key: String::new(),
            title: String::new(),
            ordinal: 0,
            extension: String::new(),
        });
        image.extension = extension;

        let mut bytes = Vec::new();
        entry
            .read_to_end(&mut bytes)
            .with_context(|| format!("cannot read {name} from the archive"))?;
        tally.wanted += 1;
        visit(&image, &bytes)?;
    }
    Ok(tally)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_keep_their_note_order_and_skip_repeats() {
        let body = "![a](:/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa)\ntext ![b](:/BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB)\n![a again](:/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa)";
        let ids = resource_ids(body);
        assert_eq!(
            ids,
            vec![
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string()
            ]
        );
    }

    #[test]
    fn links_that_are_not_resource_ids_are_left_alone() {
        assert!(resource_ids("https://example.com/x and :/short").is_empty());
    }
}
