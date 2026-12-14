//! The pictures pasted inside a note, and the text on them.
//!
//! A Joplin note can carry a picture three ways: bytes written into the note as
//! a base64 `data:` URI, a `:/<resource id>` pointer to a file beside it in the
//! export, or a Markdown image whose target is one of those two. The OCR text of
//! each picture is put into the body right after the marker, on a line that
//! starts with `[image text]`, so a screenshot of a CV is found by the same
//! search as a typed page.
//!
//! The pixels are read once. `images.db` beside the index keeps the text of
//! every image already read, keyed by its resource id (or by a hash of its
//! bytes for a `data:` URI), so a second import reads the store, not the image.

use anyhow::{Context, Result};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::config::OcrConfig;
use crate::ocr::{self, store, OcrBackend};

/// The line that says the text below it came from a picture, not from the note.
pub const MARKER: &str = "[image text]";

/// What the caps did in one import. A picture that a cap stopped is counted
/// here as well as printed, so the run summary can show it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Tally {
    /// Pictures that gave text to the body.
    pub read: usize,
    /// Pictures past `max_images_per_note`.
    pub over_pictures: usize,
    /// Pictures larger than `max_image_bytes`.
    pub over_bytes: usize,
    /// Pictures whose text was cut at `max_text_per_image`.
    pub text_cut: usize,
}

impl Tally {
    pub fn add(&mut self, other: &Tally) {
        self.read += other.read;
        self.over_pictures += other.over_pictures;
        self.over_bytes += other.over_bytes;
        self.text_cut += other.text_cut;
    }

    pub fn any(&self) -> bool {
        self.read + self.over_pictures + self.over_bytes + self.text_cut > 0
    }
}

/// Raster formats Vision reads. SVG is markup, not a picture.
const RASTER: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff", "heic", "heif",
];

/// Where the bytes of one picture are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// Bytes written into the note as a `data:` URI.
    Data(Vec<u8>),
    /// A `:/<resource id>` pointer: the file is beside the note in the export.
    Resource(String),
}

/// One picture in a body, and where its marker ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Embedded {
    /// Byte offset just past the marker: the OCR text goes here.
    pub at: usize,
    pub source: Source,
}

fn is_hex32(bytes: &[u8]) -> bool {
    bytes.len() == 32 && bytes.iter().all(u8::is_ascii_hexdigit)
}

/// A `:/<32 hex>` pointer without the prefix.
fn resource_id(target: &str) -> Option<String> {
    let id = target.trim().strip_prefix(":/")?;
    let bytes = id.as_bytes();
    if id.len() == 32 && is_hex32(bytes) {
        Some(id.to_ascii_lowercase())
    } else {
        None
    }
}

/// The base64 bytes of a `data:` URI, when the URI is well formed.
fn data_uri_bytes(uri: &str) -> Option<Vec<u8>> {
    let rest = uri.trim().strip_prefix("data:")?;
    let comma = rest.find(',')?;
    let header = &rest[..comma];
    if header.is_empty() || header.len() > 120 {
        return None;
    }
    let media = header.split(';').next()?;
    let is_image = media.starts_with("image/") && !media.contains("svg");
    if !is_image || !header.contains("base64") {
        return None;
    }
    let payload: String = rest[comma + 1..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | '-' | '_'))
        .collect();
    base64_decode(&payload)
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for c in input.bytes() {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b'\n' | b'\r' | b' ' | b'\t' => continue,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    (!out.is_empty()).then_some(out)
}

/// The Markdown image that starts at `at`: where it ends, and its target.
fn markdown_image(body: &str, at: usize) -> Option<(usize, &str)> {
    let rest = &body[at + 2..];
    let label_end = rest.find("](")?;
    let after = &rest[label_end + 2..];
    let target_end = after.find(')')?;
    let end = at + 2 + label_end + 2 + target_end + 1;
    Some((end, after[..target_end].trim()))
}

fn classify(target: &str) -> Option<Source> {
    if let Some(bytes) = data_uri_bytes(target) {
        return Some(Source::Data(bytes));
    }
    resource_id(target).map(Source::Resource)
}

/// Every picture in a body, in order, non-overlapping.
pub fn embedded(body: &str) -> Vec<Embedded> {
    let bytes = body.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"![") {
            if let Some((end, target)) = markdown_image(body, i) {
                if let Some(source) = classify(target) {
                    out.push(Embedded { at: end, source });
                }
                i = end;
                continue;
            }
            i += 2;
            continue;
        }
        if bytes[i..].starts_with(b"data:") {
            let rest = &body[i..];
            let payload_end = rest
                .find(',')
                .map(|comma| {
                    comma
                        + 1
                        + rest[comma + 1..]
                            .chars()
                            .take_while(|c| {
                                c.is_ascii_alphanumeric()
                                    || matches!(c, '+' | '/' | '=' | '-' | '_')
                            })
                            .map(char::len_utf8)
                            .sum::<usize>()
                })
                .unwrap_or(0);
            match data_uri_bytes(&rest[..payload_end.max(5)]) {
                Some(bytes) => {
                    out.push(Embedded {
                        at: i + payload_end,
                        source: Source::Data(bytes),
                    });
                    i += payload_end;
                }
                None => i += 5,
            }
            continue;
        }
        if bytes[i..].starts_with(b":/") {
            let end = (i + 34).min(body.len());
            if let Some(id) = body.get(i..end).and_then(resource_id) {
                out.push(Embedded {
                    at: end,
                    source: Source::Resource(id),
                });
                i = end;
                continue;
            }
            i += 2;
            continue;
        }
        i += 1;
    }
    out
}

/// The resource ids a body points at, without repeats.
pub fn wanted(body: &str) -> BTreeSet<String> {
    embedded(body)
        .into_iter()
        .filter_map(|image| match image.source {
            Source::Resource(id) => Some(id),
            Source::Data(_) => None,
        })
        .collect()
}

/// The bytes of the wanted pictures, and the ones too large to read.
#[derive(Debug, Default)]
pub struct Resources {
    pub bytes: HashMap<String, Vec<u8>>,
    /// Resource id and file size, for a picture over `max_image_bytes`.
    pub too_large: BTreeMap<String, u64>,
}

/// The bytes of the named resources, read from the export in one pass.
pub fn resource_bytes(
    export: &Path,
    wanted: &BTreeSet<String>,
    caps: &OcrConfig,
) -> Result<Resources> {
    let mut found = Resources::default();
    if wanted.is_empty() {
        return Ok(found);
    }
    let file = std::fs::File::open(export)
        .with_context(|| format!("cannot open JEX archive {}", export.display()))?;
    let mut archive = tar::Archive::new(std::io::BufReader::new(file));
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
        let Some((id, extension)) = rest.rsplit_once('.') else {
            continue;
        };
        let id = id.to_ascii_lowercase();
        if !wanted.contains(&id)
            || found.bytes.contains_key(&id)
            || found.too_large.contains_key(&id)
        {
            continue;
        }
        if !RASTER.contains(&extension.to_ascii_lowercase().as_str()) {
            continue;
        }
        if entry.header().size().unwrap_or(0) > caps.max_image_bytes as u64 {
            found
                .too_large
                .insert(id, entry.header().size().unwrap_or(0));
            continue;
        }
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        if bytes.len() <= caps.max_image_bytes {
            found.bytes.insert(id, bytes);
        } else {
            found.too_large.insert(id, bytes.len() as u64);
        }
        if found.bytes.len() == wanted.len() {
            break;
        }
    }
    Ok(found)
}

/// The OCR text of the pictures in this import, read from `images.db` when it
/// is there and from the pixels only when it is not.
pub struct Images {
    db: Option<Connection>,
    backend: Option<Box<dyn OcrBackend>>,
    /// Set once the backend could not be opened: the rest of the import then
    /// runs without image text instead of failing.
    unavailable: bool,
    seen: HashMap<String, String>,
    /// Rows the store refused to take. A store that cannot be written means
    /// the next import reads every picture again, so it is counted and named.
    insert_failures: usize,
}

impl Images {
    /// `db` is the index file; the OCR store is `images.db` beside it.
    pub fn beside_index(db: &Path) -> Self {
        let path = db.with_file_name("images.db");
        let mut images = Self {
            db: None,
            backend: None,
            unavailable: false,
            seen: HashMap::new(),
            insert_failures: 0,
        };
        match store::open(&path) {
            Ok(conn) => images.db = Some(conn),
            Err(error) => {
                say!(warn,                "  warning: cannot use the OCR store {}: {error:#}. Every picture is read again \
                 this run.",
                path.display()
            )
            }
        }
        images
    }

    /// How many rows the store refused. A locked or full file shows up here.
    pub fn insert_failures(&self) -> usize {
        self.insert_failures
    }

    /// Forget the pictures of the notes that left the index.
    pub fn forget(&self, doc_keys: &[String]) -> Result<usize> {
        let Some(db) = &self.db else {
            return Ok(0);
        };
        store::delete_documents(db, doc_keys)
    }

    /// The text `images.db` already holds, without reading a pixel. Text that
    /// was read before must not vanish because this read was skipped.
    fn stored(&mut self, key: &str) -> Option<String> {
        if let Some(text) = self.seen.get(key) {
            return Some(text.clone());
        }
        let db = self.db.as_ref()?;
        let text: Option<String> = db
            .query_row(
                "SELECT text FROM image_text WHERE resource_id = ?1",
                rusqlite::params![key],
                |row| row.get(0),
            )
            .ok();
        if let Some(text) = &text {
            self.seen.insert(key.to_string(), text.clone());
        }
        text
    }

    /// The text of one picture. `None` means the pixels could not be read.
    fn text(
        &mut self,
        key: &str,
        bytes: &[u8],
        doc: (&str, &str),
        ordinal: usize,
    ) -> Option<String> {
        if let Some(text) = self.stored(key) {
            return Some(text);
        }
        if self.unavailable {
            return None;
        }
        if self.backend.is_none() {
            match ocr::open(None) {
                Ok(backend) => self.backend = Some(backend),
                Err(error) => {
                    say!(
                        warn,
                        "  warning: no OCR backend, image text is skipped: {error:#}"
                    );
                    self.unavailable = true;
                    return None;
                }
            }
        }
        let backend = self.backend.as_ref()?;
        let started = std::time::Instant::now();
        let text = match backend.recognize(bytes) {
            Ok(text) => text,
            Err(error) => {
                say!(error, "  warning: cannot read image {key}: {error:#}");
                return None;
            }
        };
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        let body = text.text();
        if let Some(db) = &self.db {
            let record =
                store::Record::new(key, doc.0, doc.1, ordinal as i64, backend.name(), &text, ms);
            if let Err(error) = store::insert(db, &record) {
                self.insert_failures += 1;
                if self.insert_failures == 1 {
                    say!(
                        error,
                        "  warning: cannot write the OCR text of picture {key} to images.db: \
                         {error:#}"
                    );
                }
            }
        }
        self.seen.insert(key.to_string(), body.clone());
        Some(body)
    }
}

/// The text, cut at `max` characters. The flag says a cap was hit.
fn shorten(text: &str, max: usize) -> (String, bool) {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max {
        return (trimmed.to_string(), false);
    }
    let cut: String = trimmed.chars().take(max).collect();
    (cut.trim_end().to_string(), true)
}

/// Put the OCR text of every picture after its marker.
///
/// Returns the new body, how many pictures gave text, and what the caps
/// stopped. A picture a cap stops prints a line: it is never dropped in
/// silence. An unreadable or missing picture adds nothing: the marker stays.
pub fn inline(
    body: &str,
    images: &[Embedded],
    resources: &Resources,
    reader: &mut Images,
    doc: (&str, &str),
    caps: &OcrConfig,
) -> (String, usize, Tally) {
    let mut tally = Tally::default();
    if images.is_empty() {
        return (body.to_string(), 0, tally);
    }
    let mut out = String::with_capacity(body.len() + 256);
    let mut last = 0;
    let mut read = 0;
    for (ordinal, image) in images.iter().enumerate() {
        out.push_str(&body[last..image.at]);
        last = image.at;
        let picture = ordinal + 1;
        let (key, bytes) = match &image.source {
            Source::Data(bytes) => (data_key(bytes), Some(bytes.as_slice())),
            Source::Resource(id) => (id.clone(), resources.bytes.get(id).map(Vec::as_slice)),
        };

        // Text the store already holds comes first, whatever the cap says: a
        // picture that is not read tonight must not lose the text read before.
        if ordinal >= caps.max_images_per_note {
            tally.over_pictures += 1;
            if let Some(text) = reader.stored(&key) {
                say!(warn,                    "note {}: picture {picture} over max_images_per_note ({}), kept the stored text",
                    doc.0, caps.max_images_per_note
                );
                put(&mut out, &text);
                read += 1;
                tally.read += 1;
            } else {
                say!(
                    warn,
                    "note {}: picture {picture} skipped, over max_images_per_note ({})",
                    doc.0,
                    caps.max_images_per_note
                );
            }
            continue;
        }

        if let Some(bytes) = bytes {
            if bytes.len() > caps.max_image_bytes {
                tally.over_bytes += 1;
                if let Some(text) = reader.stored(&key) {
                    say!(
                        warn,
                        "note {}: picture {picture} over max_image_bytes ({} bytes, cap {}), kept \
                         the stored text",
                        doc.0,
                        bytes.len(),
                        caps.max_image_bytes
                    );
                    put(&mut out, &text);
                    read += 1;
                    tally.read += 1;
                } else {
                    say!(
                        warn,
                        "note {}: picture {picture} skipped, over max_image_bytes ({} bytes, cap \
                         {})",
                        doc.0,
                        bytes.len(),
                        caps.max_image_bytes
                    );
                }
                continue;
            }
        } else if let Some(size) = resources.too_large.get(&key) {
            tally.over_bytes += 1;
            if let Some(text) = reader.stored(&key) {
                say!(
                    warn,
                    "note {}: picture {picture} over max_image_bytes ({size} bytes, cap {}), kept \
                     the stored text",
                    doc.0,
                    caps.max_image_bytes
                );
                put(&mut out, &text);
                read += 1;
                tally.read += 1;
            } else {
                say!(
                    warn,
                    "note {}: picture {picture} skipped, over max_image_bytes ({size} bytes, cap \
                     {})",
                    doc.0,
                    caps.max_image_bytes
                );
            }
            continue;
        }

        let text = match bytes {
            Some(bytes) => reader.text(&key, bytes, doc, ordinal),
            // A picture the archive no longer holds still has its text in the
            // store, and that text is used when it is there.
            None => reader.stored(&key),
        };
        let Some(text) = text else {
            continue;
        };
        let (text, cut) = shorten(&text, caps.max_text_per_image);
        if cut {
            say!(
                warn,
                "note {}: picture {picture} text cut at {} characters, over max_text_per_image",
                doc.0,
                caps.max_text_per_image
            );
            tally.text_cut += 1;
        }
        if text.is_empty() {
            continue;
        }
        put(&mut out, &text);
        read += 1;
        tally.read += 1;
    }
    out.push_str(&body[last..]);
    (out, read, tally)
}

/// The store key of a picture written into the note as bytes.
fn data_key(bytes: &[u8]) -> String {
    let hash = format!("{:x}", Sha256::digest(bytes));
    format!("data:{}", &hash[..32])
}

fn put(out: &mut String, text: &str) {
    out.push_str("\n\n");
    out.push_str(MARKER);
    out.push(' ');
    out.push_str(text);
    out.push_str("\n\n");
}

/// True when a rebuilt body carries fewer picture texts than the stored one.
/// The stored body is then kept: the pictures did not change, the read did.
pub fn keeps_stored_body(stored: &str, rebuilt: &str) -> bool {
    stored.matches(MARKER).count() > rebuilt.matches(MARKER).count()
}

/// The path of the OCR store beside an index: `phase0.db` -> `images.db`.
pub fn store_path(db: &Path) -> PathBuf {
    db.with_file_name("images.db")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(max_images_per_note: usize, max_text_per_image: usize) -> OcrConfig {
        OcrConfig {
            max_image_bytes: crate::config::DEFAULT_MAX_IMAGE_BYTES,
            max_images_per_note,
            max_text_per_image,
            defaults: Vec::new(),
        }
    }

    #[test]
    fn a_data_uri_is_a_picture_a_resource_pointer_is_too() {
        let body = "x\n\n![a](data:image/png;base64,aGVsbG8=)\n\n![b](:/0123456789abcdef0123456789abcdef)\n\ny";
        let found = embedded(body);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].source, Source::Data(b"hello".to_vec()));
        assert_eq!(
            found[1].source,
            Source::Resource("0123456789abcdef0123456789abcdef".to_string())
        );
    }

    #[test]
    fn a_remote_image_is_not_a_picture_we_can_read() {
        assert!(embedded("![a](https://example.com/a.png)").is_empty());
        assert!(embedded("![a](:/short)").is_empty());
    }

    #[test]
    fn text_is_inserted_after_its_marker() {
        let body = "before\n\n![cv](data:image/png;base64,aGVsbG8=)\n\nafter";
        let found = embedded(body);
        let mut reader = Images {
            db: None,
            backend: None,
            unavailable: true,
            insert_failures: 0,
            seen: HashMap::from([(
                format!("data:{}", &format!("{:x}", Sha256::digest(b"hello"))[..32]),
                "杜喜秀 简历".to_string(),
            )]),
        };
        let (out, read, tally) = inline(
            body,
            &found,
            &Resources::default(),
            &mut reader,
            ("joplin:1", "A note"),
            &caps(50, 20_000),
        );
        assert_eq!(read, 1);
        assert_eq!(tally.read, 1);
        assert_eq!(tally.over_pictures + tally.over_bytes, 0);
        assert!(out.contains("[image text] 杜喜秀 简历"), "{out}");
        assert!(
            out.contains("![cv](data:image/png;base64,aGVsbG8=)"),
            "the marker stays"
        );
        assert!(out.starts_with("before"));
        assert!(out.ends_with("after"));
    }

    #[test]
    fn an_empty_result_adds_nothing() {
        let body = "![x](:/0123456789abcdef0123456789abcdef)";
        let found = embedded(body);
        let mut reader = Images {
            db: None,
            backend: None,
            unavailable: true,
            insert_failures: 0,
            seen: HashMap::from([(
                "0123456789abcdef0123456789abcdef".to_string(),
                "   ".to_string(),
            )]),
        };
        let (out, read, tally) = inline(
            body,
            &found,
            &Resources::default(),
            &mut reader,
            ("joplin:1", "A note"),
            &caps(50, 20_000),
        );
        assert_eq!(read, 0);
        assert_eq!(tally.read, 0);
        assert_eq!(out, body);
    }

    #[test]
    fn a_body_that_lost_picture_text_keeps_the_stored_one() {
        let stored = "x\n\n[image text] one\n\ny";
        let rebuilt = "x\n\n![a](:/0123456789abcdef0123456789abcdef)\n\ny";
        assert!(keeps_stored_body(stored, rebuilt));
        assert!(!keeps_stored_body(stored, stored));
        assert!(!keeps_stored_body(rebuilt, stored));
        assert!(!keeps_stored_body("plain", "plain"));
    }

    #[test]
    fn a_picture_past_the_cap_is_counted_not_read() {
        let body = "![a](:/0123456789abcdef0123456789abcdef)\n\
                    ![b](:/fedcba9876543210fedcba9876543210)";
        let found = embedded(body);
        let mut reader = Images {
            db: None,
            backend: None,
            unavailable: true,
            insert_failures: 0,
            // The second picture has no stored text, so the cap drops it.
            seen: HashMap::from([(
                "0123456789abcdef0123456789abcdef".to_string(),
                "one".to_string(),
            )]),
        };
        let mut resources = Resources::default();
        resources.bytes.insert(
            "0123456789abcdef0123456789abcdef".to_string(),
            b"one".to_vec(),
        );
        resources.bytes.insert(
            "fedcba9876543210fedcba9876543210".to_string(),
            b"two".to_vec(),
        );
        let (out, read, tally) = inline(
            body,
            &found,
            &resources,
            &mut reader,
            ("joplin:1", "A note"),
            &caps(1, 20_000),
        );
        assert_eq!(read, 1);
        assert_eq!(tally.over_pictures, 1);
        assert!(out.contains("[image text] one"), "{out}");
        assert!(!out.contains("[image text] two"), "{out}");
    }
}
