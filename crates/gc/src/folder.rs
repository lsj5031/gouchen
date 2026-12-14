//! A folder source: point `gc` at a directory and index what is in it.
//!
//! Only the folders listed under `folders:` in `sources.yaml` are read. Each
//! file becomes one document with the key `folder:<id>:<path relative to the
//! folder>`, so the folder can move and the identity stays. The title is the
//! first Markdown heading, else the file name without its extension.
//!
//! Text, images and PDFs all become text:
//!
//! - `.md`, `.markdown`, `.txt`, `.rst`, `.org`, `.csv`, `.json` are read as
//!   they are, and `.html`/`.htm` have their tags stripped.
//! - `.png`, `.jpg`, `.jpeg`, `.heic`, `.tif`, `.tiff`, `.webp` go through the
//!   OCR backend (`apple-vision` on macOS), and the recognised text is the body.
//! - `.pdf` is read page by page: the text layer through PDFKit, and a page with
//!   no text is rendered and read by Apple Vision. A page that still gives
//!   nothing is a `pdf-unreadable` skip. See [`crate::pdf`].
//! - `.doc` and `.rtf` go through macOS `textutil` (`textutil -convert txt
//!   -stdout`). A machine without that tool skips them as `no textutil`, with a
//!   reason: a file is never indexed with no text and never dropped in silence.
//!   See [`crate::textutil`].
//! - `.docx` is read by the same reader the inbox uses,
//!   [`crate::inbox::docx_text`]: the word processing XML, one paragraph per
//!   block. There is one reader for it, not two.
//!
//! A text file is capped at 2 MB, an image, a PDF, a `.doc` or a `.rtf` at 25 MB.
//!
//! The scan is incremental in the same way `gc import` is: one `source_files`
//! row per file (path, size, mtime, sha256). A file whose size and mtime match
//! is skipped without being read, hashed or OCR'd. A file that was read and
//! gave no text is remembered in `folder_skip_prints` (path, size, mtime, inode
//! and reason), so a folder that did not change is not read again and not
//! OCR'd again: one scan of this folder cost 5.7 s in images that return no
//! text before that table existed, and 30 ms after. Only an outcome the file
//! itself fixes is remembered: a page, an image or a byte sequence with no text
//! in it. When OCR, `textutil` or the PDF reader fails, the next scan tries the
//! file again, and logs the reason again. A changed file has its
//! passages and FTS rows replaced and queues one `embed_document` job. A file
//! that left the folder is deleted, under the same shrink guard: less than half
//! of the folder's stored documents deletes nothing unless `allow_shrink` is
//! set.

use anyhow::{bail, Context, Result};
use ignore::overrides::{Override, OverrideBuilder};
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Instant, UNIX_EPOCH};

use crate::import::{self, Doc};
use crate::ocr::han::{Read, Trial, Turn};
use crate::phase0::embed::{self, Template};
use crate::phase0::text;

/// The prefix of `documents.source`. The id follows, so each folder keeps its
/// own documents and its own shrink guard.
pub const SOURCE_PREFIX: &str = "folder";
/// The largest text file this source reads.
pub const TEXT_MAX_BYTES: u64 = 2 * 1024 * 1024;
/// The largest image or PDF this source reads.
pub const MEDIA_MAX_BYTES: u64 = 25 * 1024 * 1024;
/// Text formats.
const TEXT_EXTENSIONS: [&str; 9] = [
    "md", "markdown", "txt", "rst", "org", "html", "htm", "csv", "json",
];
/// Images, read through the OCR backend.
const IMAGE_EXTENSIONS: [&str; 7] = ["png", "jpg", "jpeg", "heic", "tif", "tiff", "webp"];
/// PDFs, whose text layer is read directly.
const PDF_EXTENSIONS: [&str; 1] = ["pdf"];
/// Word 97 and Rich Text, read by `textutil`.
const CONVERT_EXTENSIONS: [&str; 2] = ["doc", "rtf"];
/// Word's XML package, read by the inbox reader.
const DOCX_EXTENSIONS: [&str; 1] = ["docx"];
/// Directories that are never entered, besides any name that starts with a dot.
const SKIP_DIRS: [&str; 6] = [
    ".git",
    "node_modules",
    "target",
    "venv",
    ".venv",
    "__pycache__",
];
/// How much of a text file is sniffed for a NUL byte.
const HEAD_BYTES: usize = 8192;
/// What the version row says about an image.
pub const OCR_EXTRACTOR: &str = "apple-vision";
pub const OCR_VERSION: &str = "vision-1";
/// An image whose Han text PP-OCRv6 medium read again and replaced. Vision is
/// still the first reader; `vision-2` says a second one finished the job.
pub const OCR_VERSION_HAN: &str = "vision-2";
/// The version of every PDF route: a new route gets a new name, not a new
/// number, so `content_versions.extractor` is what says how a page was read.
pub const PDF_VERSION: &str = "1";

/// `documents.source` for one folder.
pub fn source_of(id: &str) -> String {
    format!("{SOURCE_PREFIX}:{id}")
}

/// What one folder's scan did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Counts {
    pub files_seen: usize,
    pub new: usize,
    pub changed: usize,
    pub unchanged: usize,
    pub deleted: usize,
    pub passages: usize,
    pub jobs: usize,
    /// Skipped files and folders, by reason.
    pub skipped: BTreeMap<String, usize>,
    /// Files whose extension this source does not read. One number, and no
    /// document, skip reason or report line is made for them.
    pub ignored: usize,
    /// (seen, stored) when the shrink guard held the deletions back.
    pub shrunk: Option<(usize, usize)>,
    /// Where the scan spent its time. Only `--timings` fills it in.
    pub timings: Timings,
}

impl Counts {
    pub fn skipped_total(&self) -> usize {
        self.skipped.values().sum()
    }

    fn skip(&mut self, reason: &str) {
        *self.skipped.entry(reason.to_string()).or_insert(0) += 1;
    }
}

/// Where one folder's scan spent its time, in microseconds. `compare` is the
/// whole per-file loop, and the fields that name a part of it are parts of that
/// number, not additions to it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Timings {
    /// The `ignore` walk: one `readdir` and one `stat` per entry.
    pub walk_us: u128,
    /// The second pass that counts the files the walk left out.
    pub count_us: u128,
    /// The exclude, include and `--path` filters.
    pub filter_us: u128,
    /// The stored text of every document the index holds for this folder.
    pub known_us: u128,
    /// The whole per-file loop.
    pub compare_us: u128,
    /// One `stat` per candidate file, inside the loop.
    pub stat_us: u128,
    /// One `source_files` lookup per candidate file, inside the loop.
    pub lookup_us: u128,
    /// The path, the format and the tool check of one candidate.
    pub head_us: u128,
    /// The stored document of a file whose fingerprint matched.
    pub hit_us: u128,
    /// The one write transaction.
    pub write_us: u128,
    /// Fingerprints and the row that records the scan.
    pub record_us: u128,
}

impl Timings {
    pub fn total(&self) -> u128 {
        self.walk_us
            + self.count_us
            + self.filter_us
            + self.known_us
            + self.compare_us
            + self.write_us
            + self.record_us
    }

    fn ms(us: u128) -> String {
        format!("{:.1}", us as f64 / 1000.0)
    }

    pub fn line(&self) -> String {
        format!(
            "walk {} ms, count {} ms, filter {} ms, known {} ms, compare {} ms \
             (stat {}, lookup {}, head {}, hit {}), write {} ms, record {} ms, total {} ms",
            Self::ms(self.walk_us),
            Self::ms(self.count_us),
            Self::ms(self.filter_us),
            Self::ms(self.known_us),
            Self::ms(self.compare_us),
            Self::ms(self.stat_us),
            Self::ms(self.lookup_us),
            Self::ms(self.head_us),
            Self::ms(self.hit_us),
            Self::ms(self.write_us),
            Self::ms(self.record_us),
            Self::ms(self.total())
        )
    }
}

/// The last scan of each folder, kept so `gc folder stats` can report per
/// subfolder without walking the folder again. A cloud folder downloads a
/// placeholder on read, so reading the folder twice is not free.
pub const SCAN_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS folder_scans (
    source     TEXT PRIMARY KEY,
    scanned_at TEXT NOT NULL,
    files_seen INTEGER NOT NULL,
    ignored    INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS folder_skips (
    source TEXT NOT NULL,
    path   TEXT NOT NULL,
    reason TEXT NOT NULL,
    PRIMARY KEY (source, path)
);
";

/// What a file that gave no document looked like when it was read, so the next
/// scan skips it without reading it again. A file that changed has a different
/// size, mtime or inode, so it is read again.
pub const SKIP_PRINTS_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS folder_skip_prints (
    source TEXT NOT NULL,
    path   TEXT NOT NULL,
    size   INTEGER NOT NULL,
    mtime  INTEGER NOT NULL,
    inode  INTEGER NOT NULL,
    reason TEXT NOT NULL,
    PRIMARY KEY (source, path)
);
";

/// One file that was read and gave no document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkipPrint {
    pub size: i64,
    pub mtime: i64,
    pub inode: i64,
    pub reason: String,
}

/// The inode of a file, which changes when a file is replaced rather than
/// edited. A platform without one stores 0.
#[cfg(unix)]
fn inode_of(meta: &std::fs::Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt;
    meta.ino() as i64
}

#[cfg(not(unix))]
fn inode_of(_meta: &std::fs::Metadata) -> i64 {
    0
}

/// The files this folder's last scan read and could not index, by path.
fn skip_prints(conn: &Connection, source: &str) -> Result<BTreeMap<String, SkipPrint>> {
    let mut out = BTreeMap::new();
    let mut stmt = conn.prepare(
        "SELECT path, size, mtime, inode, reason FROM folder_skip_prints WHERE source = ?1",
    )?;
    let mut rows = stmt.query(params![source])?;
    while let Some(row) = rows.next()? {
        out.insert(
            row.get(0)?,
            SkipPrint {
                size: row.get(1)?,
                mtime: row.get(2)?,
                inode: row.get(3)?,
                reason: row.get(4)?,
            },
        );
    }
    Ok(out)
}

/// Record what this scan found unreadable, and forget every file it did not
/// find unreadable: a file that now gives text is read again next time it
/// changes, not served from this table.
fn store_skip_prints(
    conn: &Connection,
    source: &str,
    prints: &[(String, SkipPrint)],
    full: bool,
    scanned: &[String],
) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    if full {
        tx.execute(
            "DELETE FROM folder_skip_prints WHERE source = ?1",
            params![source],
        )?;
    } else {
        let mut drop =
            tx.prepare("DELETE FROM folder_skip_prints WHERE source = ?1 AND path = ?2")?;
        for rel in scanned {
            drop.execute(params![source, rel])?;
        }
    }
    {
        let mut add = tx.prepare(
            "INSERT OR REPLACE INTO folder_skip_prints (source, path, size, mtime, inode, reason)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        for (rel, print) in prints {
            add.execute(params![
                source,
                rel,
                print.size,
                print.mtime,
                print.inode,
                print.reason
            ])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// A skip the next scan may reuse: the file itself holds no text, so nothing
/// about it can change while its size, mtime and inode stay the same. A helper
/// that failed is not one of these: the failure may pass next time, and the
/// file must be tried again rather than hidden for ever.
fn permanent_skip(reason: &str) -> bool {
    matches!(
        reason,
        "no text" | "no-text-in-image" | "binary" | "not UTF-8"
    )
}

/// Note a file this scan could not index, and keep the way it looked so the next
/// scan does not read it again. A helper failure is logged and counted, then
/// forgotten: only a file with no text of its own is cached.
fn skip_note(
    counts: &mut Counts,
    log: &mut Vec<(String, String)>,
    prints: &mut Vec<(String, SkipPrint)>,
    rel: &str,
    reason: &str,
    meta: &std::fs::Metadata,
    mtime: i64,
) {
    note_skip(counts, log, reason, rel);
    if !permanent_skip(reason) {
        return;
    }
    prints.push((
        rel.to_string(),
        SkipPrint {
            size: meta.len() as i64,
            mtime,
            inode: inode_of(meta),
            reason: reason.to_string(),
        },
    ));
}

/// How a log line names one file of a folder without naming the file: `item 3
/// of folder `papers``. The number is the place of the file in the scan, in
/// path order, so the same folder gives the same number on the next scan.
fn item_label(folder: &str, item: usize) -> String {
    format!("item {item} of folder `{folder}`")
}

/// One skipped file or folder, with the reason, as the last scan saw it.
fn note_skip(counts: &mut Counts, log: &mut Vec<(String, String)>, reason: &str, path: &str) {
    counts.skip(reason);
    log.push((path.to_string(), reason.to_string()));
}

/// The `exclude` patterns of one folder, as the walker reads them. A pattern is
/// an exclusion, so it is handed to the `ignore` crate with its `!` form.
fn overrides_for(root: &Path, folder: &crate::config::FolderSource) -> Result<Override> {
    let mut builder = OverrideBuilder::new(root);
    for pattern in &folder.exclude {
        let rule = if pattern.starts_with('!') {
            pattern.clone()
        } else {
            format!("!{pattern}")
        };
        builder.add(&rule).with_context(|| {
            format!(
                "folder `{}` has the `exclude` pattern `{pattern}`",
                folder.id
            )
        })?;
    }
    builder
        .build()
        .with_context(|| format!("folder `{}` has a bad `exclude` list", folder.id))
}

/// Is this path one the folder's `exclude` patterns drop?
fn excluded(overrides: &Override, root: &Path, path: &Path, is_dir: bool) -> bool {
    let Ok(rel) = path.strip_prefix(root) else {
        return false;
    };
    if rel.as_os_str().is_empty() {
        return false;
    }
    overrides.matched(rel, is_dir).is_ignore()
}

/// Does one `include` entry name this path, hold it, or sit under it? The
/// parent folders of an entry answer yes, so the walk reaches the entry.
fn entry_holds(entry: &str, rel: &str) -> bool {
    entry == rel
        || rel.starts_with(&format!("{entry}/"))
        || entry.starts_with(&format!("{rel}/"))
        || glob_match(entry, rel)
}

/// `*` matches any run of characters, `?` one character.
fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut mark = 0usize;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            p += 1;
            mark = t;
        } else if let Some(at) = star {
            p = at + 1;
            mark += 1;
            t = mark;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

/// Is this path kept by the `include` list? An empty list keeps everything,
/// which is how a folder without a whitelist behaves.
pub fn include_holds(entries: &[String], rel: &str) -> bool {
    entries.is_empty() || entries.iter().any(|entry| entry_holds(entry, rel))
}

/// Is this path inside an `include` entry? A parent of an entry does not count:
/// `Documents` does not cover `Documents/Scanned Documents`.
pub fn include_covers(entries: &[String], rel: &str) -> bool {
    entries.iter().any(|entry| {
        entry == rel || rel.starts_with(&format!("{entry}/")) || glob_match(entry, rel)
    })
}

/// Which reader a file needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Text,
    Image,
    Pdf,
    /// A `.doc` or a `.rtf`: text that needs a tool to be read.
    Convert,
    /// A `.docx`: a zip of XML, read in the process.
    Docx,
}

impl Format {
    /// `None` means the extension is not on the list, or images are off for
    /// this folder: the file is passed over as if it were not there.
    fn of(path: &Path, images: bool) -> Option<Self> {
        let ext = extension(path);
        if TEXT_EXTENSIONS.contains(&ext.as_str()) {
            Some(Format::Text)
        } else if images && IMAGE_EXTENSIONS.contains(&ext.as_str()) {
            Some(Format::Image)
        } else if PDF_EXTENSIONS.contains(&ext.as_str()) {
            Some(Format::Pdf)
        } else if CONVERT_EXTENSIONS.contains(&ext.as_str()) {
            Some(Format::Convert)
        } else if DOCX_EXTENSIONS.contains(&ext.as_str()) {
            Some(Format::Docx)
        } else {
            None
        }
    }

    fn cap(self) -> u64 {
        match self {
            Format::Text => TEXT_MAX_BYTES,
            Format::Image | Format::Pdf | Format::Convert | Format::Docx => MEDIA_MAX_BYTES,
        }
    }
}

/// What one scan may do.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scan {
    /// Read and compare, write nothing.
    pub dry_run: bool,
    /// Delete even when less than half of the folder's documents would stay.
    pub allow_shrink: bool,
    /// Read every candidate file again, even when its size and mtime match.
    /// This is how a changed reader is applied to files that did not change.
    pub refresh: bool,
    /// Only these paths, relative to the folder. Nothing else is read, and no
    /// document outside them is touched.
    pub paths: Vec<String>,
    /// Read a Han page or image again with PP-OCRv6 medium. `--vision-only`
    /// turns it off, which is how a replaced page goes back to Vision text.
    pub han: bool,
    /// Print where the scan spent its time.
    pub timings: bool,
}

/// Index one folder. `dry_run` reads and compares, prints nothing and writes
/// nothing.
pub fn index_folder(
    conn: &mut Connection,
    folder: &crate::config::FolderSource,
    template: Template,
    dry_run: bool,
    allow_shrink: bool,
) -> Result<Counts> {
    index_folder_with(
        conn,
        folder,
        template,
        Scan {
            dry_run,
            allow_shrink,
            refresh: false,
            paths: Vec::new(),
            han: true,
            timings: false,
        },
    )
}

/// The same scan, with every choice named.
pub fn index_folder_with(
    conn: &mut Connection,
    folder: &crate::config::FolderSource,
    template: Template,
    scan: Scan,
) -> Result<Counts> {
    let dry_run = scan.dry_run;
    let allow_shrink = scan.allow_shrink;
    let root = &folder.path;
    if !root.is_dir() {
        bail!(
            "folder `{}` is not a directory.\n\
             Check the `path` of that folder in sources.yaml.",
            folder.id
        );
    }
    // The version row of an image or a PDF needs the fetch schema.
    conn.execute_batch(crate::fetch::STATE_SCHEMA)?;
    conn.execute_batch(SCAN_SCHEMA)?;
    conn.execute_batch(SKIP_PRINTS_SCHEMA)?;
    crate::fetch::migrate(conn)?;

    let overrides = overrides_for(root, folder)?;
    let mut counts = Counts::default();
    let mut timings = Timings::default();
    let mut files: Vec<PathBuf> = Vec::new();
    let mut skips: Vec<(String, String)> = Vec::new();
    let total = walk(
        root,
        &mut files,
        &mut counts,
        folder,
        &overrides,
        &mut skips,
        &mut timings,
    )?;
    let filtering = Instant::now();
    files.sort();
    // An excluded path is dropped here, before any of them is opened.
    files.retain(|path| !excluded(&overrides, root, path, false));
    // A folder with an `include` list is a whitelist: a path that is not named
    // is dropped before it is opened, so a new folder on disk cannot slip in.
    files.retain(|path| {
        relative(root, path)
            .map(|rel| include_holds(&folder.include, &rel))
            .unwrap_or(false)
    });
    // Everything the scan passed over, in one number: files a `.gitignore` or
    // `.ignore` excludes, and files whose extension this source does not read.
    counts.ignored = total.saturating_sub(files.len());

    // `--path` narrows the scan to the files named. A path that matches nothing
    // is an error, not a silent empty run.
    let only: Option<BTreeSet<String>> = if scan.paths.is_empty() {
        None
    } else {
        let wanted: BTreeSet<String> = scan
            .paths
            .iter()
            .map(|path| path.trim().trim_start_matches("./").to_string())
            .filter(|path| !path.is_empty())
            .collect();
        let present: BTreeSet<String> = files
            .iter()
            .filter_map(|path| relative(root, path).ok())
            .collect();
        for want in &wanted {
            if !present.contains(want) {
                bail!(
                    "no file in folder `{}` matches --path `{want}`.\n\
                     The path is relative to the folder, for example `notes/today.md`. It may \
                     also be left out by the folder's `images: false` or `exclude` settings.",
                    folder.id
                );
            }
        }
        files.retain(|path| {
            relative(root, path)
                .map(|rel| wanted.contains(&rel))
                .unwrap_or(false)
        });
        counts.ignored = 0;
        Some(wanted)
    };
    timings.filter_us = filtering.elapsed().as_micros();

    let source = source_of(&folder.id);
    let reading = Instant::now();
    let known = import::existing(conn, &source)?;
    timings.known_us = reading.elapsed().as_micros();
    let comparing = Instant::now();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut work: Vec<Doc> = Vec::new();
    let mut prints: Vec<(String, import::Fingerprint)> = Vec::new();
    let mut versions: Vec<Version> = Vec::new();
    let mut indexed: Vec<Doc> = Vec::new();
    let mut ocr: Option<Box<dyn crate::ocr::OcrBackend>> = None;
    // What the last scan read and could not index, and what this one found.
    let cached_skips = skip_prints(conn, &source)?;
    let mut skip_prints_out: Vec<(String, SkipPrint)> = Vec::new();
    // A narrowed scan rewrites the cache rows of the files it looked at only.
    let mut scanned: Vec<String> = Vec::new();

    for (place, path) in files.iter().enumerate() {
        // Every log line of this scan names the file by its place in the scan,
        // in path order, and never by its path or its file name.
        let item = item_label(&folder.id, place + 1);
        counts.files_seen += 1;
        let head = Instant::now();
        let rel = relative(root, path)?;
        let doc_key = format!("{}:{rel}", source_of(&folder.id));
        let stat = Instant::now();
        let meta = match std::fs::metadata(path) {
            Ok(meta) => meta,
            Err(error) => bail!("cannot read {item}: {error}"),
        };
        timings.stat_us += stat.elapsed().as_micros();
        if only.is_some() {
            scanned.push(rel.clone());
        }
        let Some(format) = Format::of(path, folder.images) else {
            continue;
        };
        if meta.len() > format.cap() {
            note_skip(&mut counts, &mut skips, "over cap", &rel);
            // The stored copy of a file that is now too big stays as it is.
            seen.insert(doc_key);
            continue;
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        // A format that needs a tool is checked once, before any file is read:
        // with no tool every `.doc` and `.rtf` is a skip with a reason, and the
        // stored text of an earlier scan stays as it is.
        if format == Format::Convert && !crate::textutil::available() {
            note_skip(&mut counts, &mut skips, "no textutil", &rel);
            seen.insert(doc_key);
            continue;
        }

        // A file an earlier scan read and could not index is not read again
        // while its size, mtime and inode agree: the reason it gave is reported
        // again. `--refresh` reads it again, as it reads every other file.
        if !scan.refresh {
            if let Some(cached) = cached_skips.get(&rel) {
                if permanent_skip(&cached.reason)
                    && cached.size == meta.len() as i64
                    && cached.mtime == mtime
                    && cached.inode == inode_of(&meta)
                {
                    note_skip(&mut counts, &mut skips, &cached.reason, &rel);
                    seen.insert(doc_key);
                    skip_prints_out.push((rel.clone(), cached.clone()));
                    continue;
                }
            }
        }

        timings.head_us += head.elapsed().as_micros();
        let stored_at = Instant::now();
        let stored = import::stored_fingerprint(conn, &doc_key)?;
        timings.lookup_us += stored_at.elapsed().as_micros();
        if let (Some(print), true) = (&stored, known.contains_key(&doc_key)) {
            if scan.refresh {
                // Size and mtime would say unchanged, but the reader changed,
                // so the text is read again and compared on its content.
                let _ = print;
            } else if print.size == meta.len() as i64 && print.mtime == mtime {
                // Size and mtime agree, so nothing is read, hashed or OCR'd.
                let hit = Instant::now();
                counts.unchanged += 1;
                seen.insert(doc_key.clone());
                indexed.push(known[&doc_key].clone());
                timings.hit_us += hit.elapsed().as_micros();
                continue;
            }
        }

        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) => bail!("cannot read {item}: {error}"),
        };
        let digest = format!("{:x}", Sha256::digest(&bytes));
        let print = import::Fingerprint {
            size: meta.len() as i64,
            mtime,
            digest: digest.clone(),
        };
        let content_changed = scan.refresh
            || match (&stored, known.contains_key(&doc_key)) {
                (Some(print), true) => print.digest != digest,
                _ => true,
            };
        if !content_changed {
            counts.unchanged += 1;
            seen.insert(doc_key.clone());
            indexed.push(known[&doc_key].clone());
            prints.push((doc_key, print));
            continue;
        }

        let (body, markup, version, pdf_pages) = match format {
            Format::Text => {
                if bytes[..bytes.len().min(HEAD_BYTES)].contains(&0) {
                    skip_note(
                        &mut counts,
                        &mut skips,
                        &mut skip_prints_out,
                        &rel,
                        "binary",
                        &meta,
                        mtime,
                    );
                    seen.insert(doc_key);
                    continue;
                }
                let raw = match String::from_utf8(bytes) {
                    Ok(raw) => raw,
                    Err(_) => {
                        skip_note(
                            &mut counts,
                            &mut skips,
                            &mut skip_prints_out,
                            &rel,
                            "not UTF-8",
                            &meta,
                            mtime,
                        );
                        seen.insert(doc_key);
                        continue;
                    }
                };
                if matches!(extension(path).as_str(), "html" | "htm") {
                    (text::strip_html(&raw), "html-stripped", None, None)
                } else {
                    (raw, "markdown", None, None)
                }
            }
            Format::Image => {
                let backend = match &ocr {
                    Some(backend) => backend,
                    None => ocr.insert(crate::ocr::open(None)?),
                };
                match backend.recognize(&bytes) {
                    Ok(found) if found.is_empty() => {
                        skip_note(
                            &mut counts,
                            &mut skips,
                            &mut skip_prints_out,
                            &rel,
                            "no-text-in-image",
                            &meta,
                            mtime,
                        );
                        seen.insert(doc_key);
                        continue;
                    }
                    Ok(found) => {
                        let mut body = found.text();
                        let mut version = OCR_VERSION;
                        if scan.han && crate::ocr::han::has_han(&body) {
                            match second_reader(&bytes, &body) {
                                Ok(Some(read)) => {
                                    if read.turn != Turn::None {
                                        say!(
                                            info,
                                            "  {item}: turned {} degrees for the second reader",
                                            read.turn.degrees()
                                        );
                                    }
                                    body = read.text;
                                    version = OCR_VERSION_HAN;
                                }
                                Ok(None) => say!(warn,                                    "  {item}: Vision text kept: the second reader found fewer Han \
                                     characters than Vision did"
                                ),
                                Err(error) => {
                                    say!(warn, "  {item}: Vision text kept on this image: {error}")
                                }
                            }
                        }
                        (body, "ocr-text", Some((OCR_EXTRACTOR, version)), None)
                    }
                    Err(error) => {
                        say!(error, "  {item}: OCR failed: {error}");
                        skip_note(
                            &mut counts,
                            &mut skips,
                            &mut skip_prints_out,
                            &rel,
                            "ocr-error",
                            &meta,
                            mtime,
                        );
                        seen.insert(doc_key);
                        continue;
                    }
                }
            }
            Format::Convert => match crate::textutil::to_text(path) {
                Ok(found) if found.trim().is_empty() => {
                    skip_note(
                        &mut counts,
                        &mut skips,
                        &mut skip_prints_out,
                        &rel,
                        "no text",
                        &meta,
                        mtime,
                    );
                    seen.insert(doc_key);
                    continue;
                }
                Ok(found) => (
                    found,
                    "textutil",
                    Some((crate::textutil::EXTRACTOR, crate::textutil::VERSION)),
                    None,
                ),
                Err(error) => {
                    say!(error, "  {item}: {error}");
                    skip_note(
                        &mut counts,
                        &mut skips,
                        &mut skip_prints_out,
                        &rel,
                        "textutil-failed",
                        &meta,
                        mtime,
                    );
                    seen.insert(doc_key);
                    continue;
                }
            },
            Format::Docx => match crate::inbox::docx_text(&bytes) {
                Ok(found) if found.trim().is_empty() => {
                    skip_note(
                        &mut counts,
                        &mut skips,
                        &mut skip_prints_out,
                        &rel,
                        "no text",
                        &meta,
                        mtime,
                    );
                    seen.insert(doc_key);
                    continue;
                }
                Ok(found) => (found, "docx-text", None, None),
                Err(error) => {
                    say!(error, "  {item}: {error:#}");
                    skip_note(
                        &mut counts,
                        &mut skips,
                        &mut skip_prints_out,
                        &rel,
                        "docx-unreadable",
                        &meta,
                        mtime,
                    );
                    seen.insert(doc_key);
                    continue;
                }
            },
            Format::Pdf => match crate::pdf::read_with_han(path, &bytes, scan.han, &doc_key) {
                Ok(found) => {
                    if let Err(error) = crate::pdf::record_pages(conn, &doc_key, &found) {
                        say!(
                            error,
                            "  {item}: the per-page record was not written: {error}"
                        );
                    }
                    let pages = (found.page_count(), found.ocr_pages);
                    (
                        found.text(),
                        "pdf-text",
                        Some((found.route, found.extractor_version())),
                        Some(pages),
                    )
                }
                Err(error) => {
                    say!(error, "  {item}: {error}");
                    skip_note(
                        &mut counts,
                        &mut skips,
                        &mut skip_prints_out,
                        &rel,
                        "pdf-unreadable",
                        &meta,
                        mtime,
                    );
                    seen.insert(doc_key);
                    continue;
                }
            },
        };

        let title = match format {
            Format::Text => title_of(path, &body),
            _ => stem_of(path),
        };
        let doc = Doc {
            external_id: rel.clone(),
            doc_key: doc_key.clone(),
            title,
            body,
            markup,
            source_url: None,
            parent_id: None,
            created: None,
            updated: Some(crate::fetch::chrono_like(mtime)),
            bookmark: false,
            links: Vec::new(),
        };
        counts.passages += embed::chunk(&doc.body, embed::TARGET_CHARS, embed::OVERLAP_CHARS).len();
        // A refresh reads the file again, but a file whose text came back the
        // same is not rewritten and not embedded again.
        let changed = match known.get(&doc_key) {
            Some(old) if old.text_matches(&doc) => {
                counts.unchanged += 1;
                false
            }
            Some(_) => {
                counts.changed += 1;
                true
            }
            None => {
                counts.new += 1;
                true
            }
        };
        if let Some((extractor, extractor_version)) = version {
            versions.push(Version {
                doc_key: doc_key.clone(),
                extractor,
                extractor_version,
                quality: if extractor == OCR_EXTRACTOR || extractor == crate::pdf::ROUTE_PDF_VISION
                {
                    "ocr"
                } else {
                    "text"
                },
                pages: pdf_pages.map(|(pages, _)| pages),
                ocr_pages: pdf_pages.map(|(_, ocr)| ocr),
                text_hash: format!("{:x}", Sha256::digest(doc.body.as_bytes())),
            });
        }
        seen.insert(doc_key.clone());
        prints.push((doc_key, print));
        indexed.push(doc.clone());
        if changed {
            work.push(doc);
        }
    }

    timings.compare_us = comparing.elapsed().as_micros();

    // A document whose file left the folder goes, with its passages, vectors,
    // FTS rows and any pending job.
    let mut stale: Vec<&Doc> = known
        .values()
        .filter(|doc| !seen.contains(&doc.doc_key))
        // A narrowed scan only ever drops a document it was asked to read.
        .filter(|doc| match &only {
            Some(wanted) => wanted.contains(&doc.external_id),
            None => true,
        })
        .collect();
    stale.sort_by(|a, b| a.doc_key.cmp(&b.doc_key));

    // The same guard as `gc import`: a folder that suddenly holds less than
    // half of what the index holds deletes nothing.
    let present = known.len() - stale.len();
    let shrunk = if !stale.is_empty() && present * 2 < known.len() {
        Some((present, known.len()))
    } else {
        None
    };
    counts.shrunk = shrunk;
    if shrunk.is_some() && !allow_shrink {
        stale.clear();
    }
    counts.deleted = stale.len();

    counts.timings = timings;
    if dry_run {
        counts.jobs = indexed
            .iter()
            .filter(|doc| {
                known
                    .get(&doc.doc_key)
                    .is_none_or(|old| !old.text_matches(doc))
            })
            .filter(|doc| !doc.body.trim().is_empty())
            .count();
        return Ok(counts);
    }

    let all: Vec<&Doc> = indexed.iter().collect();
    let editing: Vec<&Doc> = work.iter().collect();
    // The version rows go in the same transaction as the documents they name,
    // so a failure cannot leave a document with no provenance.
    let writing = Instant::now();
    counts.jobs = import::write(conn, &source, &all, &editing, &stale, template, &versions)?;
    timings.write_us = writing.elapsed().as_micros();
    let recording = Instant::now();
    for (key, print) in &prints {
        import::store_fingerprint(conn, key, print)?;
    }
    for doc in &stale {
        conn.execute(
            "DELETE FROM source_files WHERE path = ?1",
            params![doc.doc_key],
        )?;
    }
    // The unreadable files of this scan replace the last scan's, so a file that
    // now gives text is read again when it changes.
    store_skip_prints(conn, &source, &skip_prints_out, only.is_none(), &scanned)?;
    // A narrowed scan is not a scan of the folder, so it does not replace what
    // the last full scan recorded: `gc folder stats` would lose every reason.
    if only.is_none() {
        write_scan(conn, &source, &counts, &skips)?;
    }
    timings.record_us = recording.elapsed().as_micros();
    counts.timings = timings;
    Ok(counts)
}

/// Keep what this scan saw, so `gc folder stats` reports the last scan without
/// walking the folder again.
fn write_scan(
    conn: &Connection,
    source: &str,
    counts: &Counts,
    skips: &[(String, String)],
) -> Result<()> {
    conn.execute(
        "DELETE FROM folder_skips WHERE source = ?1",
        params![source],
    )?;
    {
        let mut insert = conn.prepare(
            "INSERT OR REPLACE INTO folder_skips (source, path, reason) VALUES (?1, ?2, ?3)",
        )?;
        for (path, reason) in skips {
            insert.execute(params![source, path, reason])?;
        }
    }
    conn.execute(
        "INSERT INTO folder_scans (source, scanned_at, files_seen, ignored)
         VALUES (?1, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), ?2, ?3)
         ON CONFLICT(source) DO UPDATE SET
            scanned_at = excluded.scanned_at,
            files_seen = excluded.files_seen,
            ignored = excluded.ignored",
        params![source, counts.files_seen as i64, counts.ignored as i64],
    )?;
    Ok(())
}

/// One `content_versions` row for a page whose text was extracted by a tool.
pub(crate) struct Version {
    pub(crate) doc_key: String,
    pub(crate) extractor: &'static str,
    pub(crate) extractor_version: &'static str,
    pub(crate) quality: &'static str,
    /// Pages in the PDF, and how many of them came from OCR.
    pub(crate) pages: Option<usize>,
    pub(crate) ocr_pages: Option<usize>,
    pub(crate) text_hash: String,
}

/// Record how the text of an image or a PDF was made. There are no raw bytes
/// for these pages, so `raw_state` says `released` from the start and
/// `gc blobs gc` never claims them.
pub(crate) fn write_version(conn: &Connection, version: &Version) -> Result<()> {
    conn.execute(
        "INSERT INTO content_versions (doc_key, version, extractor, extractor_version,
            quality, source_url, raw_hash, raw_blob, text_hash, captured_at, raw_state,
            pages, ocr_pages)
         VALUES (?1, 1, ?2, ?3, ?4, ?1, NULL, NULL, ?5,
            strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), 'released', ?6, ?7)
         ON CONFLICT(doc_key) DO UPDATE SET
            extractor = excluded.extractor,
            extractor_version = excluded.extractor_version,
            quality = excluded.quality,
            source_url = excluded.source_url,
            text_hash = excluded.text_hash,
            pages = excluded.pages,
            ocr_pages = excluded.ocr_pages,
            captured_at = excluded.captured_at",
        params![
            version.doc_key,
            version.extractor,
            version.extractor_version,
            version.quality,
            version.text_hash,
            version.pages.map(|pages| pages as i64),
            version.ocr_pages.map(|pages| pages as i64)
        ],
    )?;
    Ok(())
}

/// Walk the folder with the `ignore` crate, so `.gitignore` and `.ignore` are
/// honoured exactly as ripgrep honours them, and return the files to consider
/// plus how many regular files the folder holds at all.
///
/// Only what lives inside the folder decides: no global gitignore, no global
/// excludes file, and no `.gitignore` above the root. A `.gitignore` works even
/// when the folder is not a git repository. The `exclude` patterns of the
/// folder are handed to the same walker, so an excluded path is never opened.
fn walk(
    root: &Path,
    files: &mut Vec<PathBuf>,
    counts: &mut Counts,
    folder: &crate::config::FolderSource,
    overrides: &Override,
    log: &mut Vec<(String, String)>,
    timings: &mut Timings,
) -> Result<usize> {
    let skipped: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let counter = Arc::clone(&skipped);
    let root_path = root.to_path_buf();
    let include = folder.include.clone();
    let mut builder = ignore::WalkBuilder::new(root);
    builder
        .hidden(false)
        .parents(false)
        .ignore(true)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(false)
        .require_git(false)
        .follow_links(false)
        .overrides(overrides.clone())
        .filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            let path = entry.path();
            let rel = path
                .strip_prefix(&root_path)
                .map(|rel| rel.to_string_lossy().to_string())
                .unwrap_or_else(|_| path.to_string_lossy().to_string());
            let name = entry.file_name().to_string_lossy().to_string();
            let kind = entry.file_type();
            let is_dir = kind.map(|kind| kind.is_dir()).unwrap_or(false);
            let reason = if !include.is_empty() && !include_holds(&include, &rel) {
                Some("not in include list")
            } else if kind.map(|kind| kind.is_symlink()).unwrap_or(false) {
                Some("symlink")
            } else if SKIP_DIRS.contains(&name.as_str()) && is_dir {
                Some("build folder")
            } else if name == ".gitignore" || name == ".ignore" {
                // The rules themselves are read by the walker, never indexed.
                None
            } else if name.starts_with('.') {
                Some(if is_dir {
                    "hidden folder"
                } else {
                    "hidden file"
                })
            } else {
                None
            };
            match reason {
                Some(reason) => {
                    let mut list = counter.lock().expect("the skip log");
                    list.push((rel, reason.to_string()));
                    false
                }
                None => true,
            }
        });

    let mut seen: usize = 0;
    let walking = Instant::now();
    for entry in builder.build() {
        let entry = entry.with_context(|| format!("cannot walk {}", root.display()))?;
        if entry.depth() == 0 {
            continue;
        }
        let Some(kind) = entry.file_type() else {
            continue;
        };
        if !kind.is_file() {
            continue;
        }
        if Format::of(entry.path(), folder.images).is_some() {
            files.push(entry.path().to_path_buf());
        }
    }
    for (path, reason) in skipped.lock().expect("the skip log").iter() {
        note_skip(counts, log, reason, path);
    }
    timings.walk_us = walking.elapsed().as_micros();

    // One cheap pass, so the files `ignore` left out can be reported as a single
    // number without giving them a reason.
    let counting = Instant::now();
    seen += visible_files(root, root, overrides, &folder.include)?;
    timings.count_us = counting.elapsed().as_micros();
    Ok(seen)
}

/// Every regular file in the folder that is not hidden, not a symlink, not in a
/// build folder and not excluded. It opens nothing; it only counts.
fn visible_files(
    dir: &Path,
    root: &Path,
    overrides: &Override,
    include: &[String],
) -> Result<usize> {
    let mut total = 0usize;
    for entry in std::fs::read_dir(dir).with_context(|| format!("cannot list {}", dir.display()))? {
        let entry = entry.with_context(|| format!("cannot list {}", dir.display()))?;
        let name = entry.file_name().to_string_lossy().to_string();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() || name.starts_with('.') {
            continue;
        }
        if excluded(overrides, root, &entry.path(), kind.is_dir()) {
            continue;
        }
        if kind.is_dir() {
            if SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            let rel = relative(root, &entry.path()).unwrap_or_default();
            if !include.is_empty() && !include_holds(include, &rel) {
                continue;
            }
            total += visible_files(&entry.path(), root, overrides, include)?;
        } else if kind.is_file() {
            total += 1;
        }
    }
    Ok(total)
}

/// Read one picture again with PP-OCRv6 medium. `Ok(None)` means no turn gave
/// usable text, so the caller keeps what Vision read. The models load once per
/// process and are shared; a load that failed stays failed.
fn second_reader(image: &[u8], vision: &str) -> Result<Option<Read>> {
    let reader = crate::ocr::han::open_once()?;
    let picture = crate::ocr::han::decode(image)?;
    match reader.trial(&picture, vision)? {
        Trial::Taken(read) => Ok(Some(read)),
        Trial::Rejected { .. } | Trial::TooFewHan { .. } => Ok(None),
    }
}

fn extension(path: &Path) -> String {
    path.extension()
        .map(|ext| ext.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// The path relative to the folder, with `/` separators.
fn relative(root: &Path, path: &Path) -> Result<String> {
    let rest = path
        .strip_prefix(root)
        .with_context(|| format!("{} is not inside {}", path.display(), root.display()))?;
    let parts: Vec<String> = rest
        .components()
        .map(|part| part.as_os_str().to_string_lossy().to_string())
        .collect();
    Ok(parts.join("/"))
}

/// The file name without its extension, for an image or a PDF.
fn stem_of(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_else(|| path.display().to_string())
}

/// The first Markdown heading, else the file name without its extension.
fn title_of(path: &Path, body: &str) -> String {
    for line in body.lines().take(50) {
        let trimmed = line.trim();
        if !trimmed.starts_with('#') {
            continue;
        }
        let heading = trimmed.trim_start_matches('#');
        if heading.len() == trimmed.len() {
            continue;
        }
        let heading = heading.trim().trim_end_matches('#').trim();
        if !heading.is_empty() {
            return heading.to_string();
        }
    }
    stem_of(path)
}

/// `gc folder index`: every listed folder, or the one `--id` names.
pub fn run(config_path: &Path, db: &Path, id: Option<&str>, scan: Scan) -> Result<()> {
    let dry_run = scan.dry_run;
    let allow_shrink = scan.allow_shrink;
    let folders = crate::config::load_folders(config_path)?;
    if folders.is_empty() {
        bail!(
            "config file {} has no `folders` list.\n\
             Add one, for example:\n\n    \
             folders:\n      - id: notes\n        path: ~/Documents/notes\n",
            config_path.display()
        );
    }
    let chosen: Vec<&crate::config::FolderSource> = match id {
        Some(id) => {
            let found: Vec<&crate::config::FolderSource> =
                folders.iter().filter(|folder| folder.id == id).collect();
            if found.is_empty() {
                let names: Vec<&str> = folders.iter().map(|folder| folder.id.as_str()).collect();
                bail!(
                    "no folder with id `{id}` in {}. Listed: {}",
                    config_path.display(),
                    names.join(", ")
                );
            }
            found
        }
        None => folders.iter().collect(),
    };

    let started_at = Instant::now();
    let (mut conn, template) = crate::xposts::open(db)?;
    conn.execute_batch(import::SOURCE_FILES_SCHEMA)?;
    conn.execute_batch(crate::fetch::STATE_SCHEMA)?;
    crate::fetch::migrate(&conn)?;

    say!(info, "gc folder index");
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
    if dry_run {
        say!(info, "dry run: nothing is written");
    }
    if scan.refresh {
        say!(
            info,
            "refresh: every file is read again, whatever its size and mtime say"
        );
    }
    if !scan.paths.is_empty() {
        say!(
            info,
            "paths: only the {} file(s) named with --path are read",
            scan.paths.len()
        );
    }
    say!(info,);

    let mut total = Counts::default();
    // A folder whose shrink guard held the deletions back stops the run after
    // the report, so an unattended run is not reported as normal.
    let mut guarded: Option<String> = None;
    for folder in chosen {
        // A folder that is not there is expected but wrong: `warn`.
        let level = if folder.path.is_dir() {
            crate::logs::Level::Info
        } else {
            crate::logs::Level::Warn
        };
        crate::logs::emit(
            level,
            format_args!(
                "folder `{}`: {}",
                folder.id,
                if folder.path.is_dir() {
                    "found"
                } else {
                    "not found"
                }
            ),
        );
        let mut settings: Vec<String> = Vec::new();
        if !folder.images {
            settings.push("images: off".to_string());
        }
        if !folder.exclude.is_empty() {
            settings.push(format!("exclude: {}", folder.exclude.join(", ")));
        }
        if !settings.is_empty() {
            say!(info, "  settings:      {}", settings.join("; "));
        }
        let counts = index_folder_with(&mut conn, folder, template, scan.clone())?;
        say!(info, "  files seen:    {}", counts.files_seen);
        say!(info, "  new:           {}", counts.new);
        say!(info, "  changed:       {}", counts.changed);
        say!(info, "  unchanged:     {}", counts.unchanged);
        say!(info, "  deleted:       {}", counts.deleted);
        if counts.skipped_total() > 0 {
            let parts: Vec<String> = counts
                .skipped
                .iter()
                .map(|(reason, count)| format!("{reason} {count}"))
                .collect();
            say!(
                info,
                "  skipped:       {} ({})",
                counts.skipped_total(),
                parts.join(", ")
            );
        }
        if counts.ignored > 0 {
            say!(info, "  ignored:       {} other files", counts.ignored);
        }
        say!(info, "  passages added: {}", counts.passages);
        say!(info, "  jobs queued:   {}", counts.jobs);
        if scan.timings {
            say!(info, "  timings:       {}", counts.timings.line());
        }
        if let Some((present, stored)) = counts.shrunk {
            if !allow_shrink {
                if !dry_run {
                    guarded = Some(folder.id.clone());
                }
                say!(info,);
                say!(
                    warn,
                    "  WARNING: the folder holds {present} indexed files but the index holds \
                     {stored} documents for it."
                );
                say!(
                    info,
                    "  Nothing was deleted. If the loss is real, run again with --allow-shrink."
                );
            }
        }
        total.files_seen += counts.files_seen;
        total.new += counts.new;
        total.changed += counts.changed;
        total.unchanged += counts.unchanged;
        total.deleted += counts.deleted;
        total.passages += counts.passages;
        total.jobs += counts.jobs;
        total.ignored += counts.ignored;
        for (reason, count) in counts.skipped {
            *total.skipped.entry(reason).or_insert(0) += count;
        }
        say!(info,);
    }

    say!(
        info,
        "files seen: {}, new: {}, changed: {}, unchanged: {}, deleted: {}",
        total.files_seen,
        total.new,
        total.changed,
        total.unchanged,
        total.deleted
    );
    say!(info, "skipped: {}", total.skipped_total());
    if total.ignored > 0 {
        say!(info, "ignored: {} other files", total.ignored);
    }
    say!(info, "passages added: {}", total.passages);
    say!(info, "jobs queued: {}", total.jobs);
    if let Some(id) = guarded {
        bail!(
            "folder `{id}` holds fewer than half of the files the index holds for it, so nothing \
             was deleted and the run stops here.\n\
             Fix the folder, or run `gc folder index --allow-shrink` when the loss is real."
        );
    }
    if !dry_run {
        // New passages need their parent before a query asks for neighbours. A
        // scan that changed no text changed no passage either, so the parents
        // it already has are still right.
        if total.new + total.changed == 0 {
            say!(info, "parents: unchanged (no text was added or changed)");
        } else {
            let filling = Instant::now();
            let parents = crate::retrieval::parents::fill(&conn)?;
            say!(
                info,
                "parents: {} in {} documents, {} passages",
                parents.parents,
                parents.documents,
                parents.passages
            );
            if scan.timings {
                say!(info, "parents: {} ms", filling.elapsed().as_millis());
            }
        }
    }
    if scan.timings {
        say!(info, "elapsed: {} ms", started_at.elapsed().as_millis());
    }
    Ok(())
}

/// One line of `gc folder stats`: one subfolder of one folder source.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StatsRow {
    pub subfolder: String,
    pub documents: usize,
    pub images: usize,
    pub pdfs: usize,
    pub text: usize,
    pub other: usize,
    pub passages: usize,
    pub skipped: BTreeMap<String, usize>,
}

impl StatsRow {
    pub fn skipped_total(&self) -> usize {
        self.skipped.values().sum()
    }
}

/// What the index holds for one folder source, and what its last scan skipped.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FolderStats {
    pub source: String,
    pub id: String,
    pub scanned_at: Option<String>,
    pub files_seen: Option<i64>,
    pub ignored: Option<i64>,
    pub rows: Vec<StatsRow>,
}

/// The subfolder a path belongs to: its first `depth` parts, without the file
/// name. A file at the top of the folder belongs to `.`.
fn group_of(rel: &str, depth: usize) -> String {
    let parts: Vec<&str> = rel.split('/').collect();
    let take = parts.len().saturating_sub(1).min(depth);
    if take == 0 {
        ".".to_string()
    } else {
        parts[..take].join("/")
    }
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
    let found: i64 = conn.query_row(
        "select count(*) from sqlite_master where type = 'table' and name = ?1",
        params![name],
        |row| row.get(0),
    )?;
    Ok(found > 0)
}

/// Read the index for one folder source. Nothing is walked and nothing is
/// written: the document counts come from `documents`, and the skip reasons
/// from the last real scan.
pub fn stats(conn: &Connection, id: &str, depth: usize) -> Result<FolderStats> {
    let depth = depth.max(1);
    let source = source_of(id);
    let mut out = FolderStats {
        source: source.clone(),
        id: id.to_string(),
        ..FolderStats::default()
    };

    let mut rows: BTreeMap<String, StatsRow> = BTreeMap::new();
    {
        let mut stmt = conn.prepare(
            "select d.external_id, count(p.id) from documents d
             left join passages p on p.doc_key = d.doc_key
             where d.source = ?1
             group by d.doc_key",
        )?;
        let mut found = stmt.query(params![source])?;
        while let Some(row) = found.next()? {
            let rel: String = row.get(0)?;
            let passages: i64 = row.get(1)?;
            let entry = rows.entry(group_of(&rel, depth)).or_default();
            entry.documents += 1;
            entry.passages += passages.max(0) as usize;
            match Format::of(Path::new(&rel), true) {
                Some(Format::Image) => entry.images += 1,
                Some(Format::Pdf) => entry.pdfs += 1,
                // A `.doc`, a `.rtf` or a `.docx` is text in a package.
                Some(Format::Text | Format::Convert | Format::Docx) => entry.text += 1,
                None => entry.other += 1,
            }
        }
    }
    if table_exists(conn, "folder_skips")? {
        let mut stmt = conn.prepare("select path, reason from folder_skips where source = ?1")?;
        let mut found = stmt.query(params![source])?;
        while let Some(row) = found.next()? {
            let path: String = row.get(0)?;
            let reason: String = row.get(1)?;
            let entry = rows.entry(group_of(&path, depth)).or_default();
            *entry.skipped.entry(reason).or_insert(0) += 1;
        }
    }
    if table_exists(conn, "folder_scans")? {
        let mut stmt = conn.prepare(
            "select scanned_at, files_seen, ignored from folder_scans where source = ?1",
        )?;
        let mut found = stmt.query(params![source])?;
        if let Some(row) = found.next()? {
            out.scanned_at = Some(row.get(0)?);
            out.files_seen = Some(row.get(1)?);
            out.ignored = Some(row.get(2)?);
        }
    }

    out.rows = rows
        .into_iter()
        .map(|(name, mut row)| {
            row.subfolder = name;
            row
        })
        .collect();
    // Most images first: that is where an `images: false` would matter.
    out.rows.sort_by(|a, b| {
        b.images
            .cmp(&a.images)
            .then(b.documents.cmp(&a.documents))
            .then(a.subfolder.cmp(&b.subfolder))
    });
    Ok(out)
}

/// The folder ids the index knows about, even ones no longer in the config.
fn indexed_ids(conn: &Connection) -> Result<Vec<String>> {
    let mut ids: BTreeSet<String> = BTreeSet::new();
    let prefix = format!("{SOURCE_PREFIX}:");
    {
        let mut stmt = conn.prepare("select distinct source from documents")?;
        let mut found = stmt.query([])?;
        while let Some(row) = found.next()? {
            let source: String = row.get(0)?;
            if let Some(id) = source.strip_prefix(&prefix) {
                ids.insert(id.to_string());
            }
        }
    }
    if table_exists(conn, "folder_scans")? {
        let mut stmt = conn.prepare("select source from folder_scans")?;
        let mut found = stmt.query([])?;
        while let Some(row) = found.next()? {
            let source: String = row.get(0)?;
            if let Some(id) = source.strip_prefix(&prefix) {
                ids.insert(id.to_string());
            }
        }
    }
    Ok(ids.into_iter().collect())
}

fn shorten(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    let mut out: String = text.chars().take(width.saturating_sub(1)).collect();
    out.push('~');
    out
}

/// `gc folder stats`: what the index holds per subfolder. Read-only, and it
/// never walks the folder.
pub fn run_stats(config_path: &Path, db: &Path, id: Option<&str>, depth: usize) -> Result<()> {
    let conn = Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("cannot open {} for reading", db.display()))?;
    let ids: Vec<String> = match id {
        Some(id) => vec![id.to_string()],
        None => indexed_ids(&conn)?,
    };
    if ids.is_empty() {
        bail!(
            "the index {} holds no folder documents yet.\nRun `gc folder index` first.",
            db.display()
        );
    }
    let paths = crate::config::load_folders(config_path).unwrap_or_default();

    say!(info, "gc folder stats");
    say!(info, "database:  {}", db.display());
    say!(info,);
    for id in &ids {
        let found = stats(&conn, id, depth)?;
        match paths.iter().find(|folder| &folder.id == id) {
            Some(folder) => say!(info, "folder `{id}`: {}", folder.path.display()),
            None => say!(info, "folder `{id}` (not in the config)"),
        }
        match (&found.scanned_at, found.files_seen, found.ignored) {
            (Some(at), Some(seen), Some(ignored)) => say!(
                info,
                "last scan: {at} ({} files seen, {} ignored other files)",
                seen,
                ignored
            ),
            _ => say!(
                info,
                "last scan: none recorded (skip reasons come from a real run of `gc folder \
                 index`)"
            ),
        }
        say!(info,);
        if found.rows.is_empty() {
            say!(info, "  the index holds no documents for this folder");
            say!(info,);
            continue;
        }
        say!(
            info,
            "  {:<40}  {:>5}  {:>6}  {:>5}  {:>5}  {:>8}  {:>7}",
            "subfolder",
            "docs",
            "images",
            "pdfs",
            "text",
            "passages",
            "skipped"
        );
        let mut total = StatsRow::default();
        for row in &found.rows {
            say!(
                info,
                "  {:<40}  {:>5}  {:>6}  {:>5}  {:>5}  {:>8}  {:>7}",
                shorten(&row.subfolder, 40),
                row.documents,
                row.images,
                row.pdfs,
                row.text,
                row.passages,
                row.skipped_total()
            );
            if !row.skipped.is_empty() {
                let parts: Vec<String> = row
                    .skipped
                    .iter()
                    .map(|(reason, count)| format!("{reason} {count}"))
                    .collect();
                say!(info, "  {:<40}  skipped: {}", "", parts.join(", "));
            }
            total.documents += row.documents;
            total.images += row.images;
            total.pdfs += row.pdfs;
            total.text += row.text;
            total.passages += row.passages;
            for (reason, count) in &row.skipped {
                *total.skipped.entry(reason.clone()).or_insert(0) += count;
            }
        }
        say!(
            info,
            "  {:<40}  {:>5}  {:>6}  {:>5}  {:>5}  {:>8}  {:>7}",
            "total",
            total.documents,
            total.images,
            total.pdfs,
            total.text,
            total.passages,
            total.skipped_total()
        );
        if !total.skipped.is_empty() {
            let parts: Vec<String> = total
                .skipped
                .iter()
                .map(|(reason, count)| format!("{reason} {count}"))
                .collect();
            say!(info, "  {:<40}  skipped: {}", "", parts.join(", "));
        }
        say!(info,);
    }
    Ok(())
}

/// `gc folder probe <path>`: read one file the way the indexer does, print
/// what came back, and change nothing.
pub fn probe(path: &Path) -> Result<()> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("cannot read {}: check the path", path.display()))?;
    if !meta.is_file() {
        bail!("{} is not a file", path.display());
    }
    let format = Format::of(path, true).ok_or_else(|| {
        anyhow::anyhow!(
            "{} is not a format the folder source reads. It reads text, images, PDFs, and \
             `.doc` or `.rtf` through textutil, and `.docx`.",
            path.display()
        )
    })?;
    let bytes = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;

    say!(info, "gc folder probe");
    say!(info, "file:       {}", path.display());
    say!(info, "size:       {} bytes", meta.len());
    if meta.len() > format.cap() {
        say!(
            info,
            "note:       over the {} byte cap of this source, so a scan would skip it",
            format.cap()
        );
    }

    match format {
        Format::Text => {
            if bytes[..bytes.len().min(HEAD_BYTES)].contains(&0) {
                say!(info, "kind:       text");
                say!(
                    info,
                    "result:     binary, so a scan would skip it as `binary`"
                );
                return Ok(());
            }
            let raw = String::from_utf8_lossy(&bytes).to_string();
            let body = if matches!(extension(path).as_str(), "html" | "htm") {
                text::strip_html(&raw)
            } else {
                raw
            };
            print_probe("text", 1, &[body.chars().count()], 0, &body);
        }
        Format::Image => {
            let backend = crate::ocr::open(None)?;
            let found = backend.recognize(&bytes)?;
            let body = found.text();
            if body.trim().is_empty() {
                say!(info, "kind:       image");
                say!(info, "route:      {}", backend.name());
                say!(
                    info,
                    "result:     no text, so a scan would skip it as `no-text-in-image`"
                );
                return Ok(());
            }
            print_probe(backend.name(), 1, &[body.chars().count()], 1, &body);
        }
        Format::Docx => {
            let body = crate::inbox::docx_text(&bytes)?;
            if body.trim().is_empty() {
                say!(info, "kind:       docx");
                say!(
                    info,
                    "result:     no text, so a scan would skip it as `no text`"
                );
                return Ok(());
            }
            print_probe("docx-text", 1, &[body.chars().count()], 0, &body);
        }
        Format::Convert => {
            if !crate::textutil::available() {
                say!(info, "kind:       document");
                say!(
                    info,
                    "result:     no textutil on this machine, so a scan would skip it"
                );
                return Ok(());
            }
            let body = crate::textutil::to_text(path)?;
            if body.trim().is_empty() {
                say!(info, "kind:       document");
                say!(
                    info,
                    "result:     no text, so a scan would skip it as `no text`"
                );
                return Ok(());
            }
            print_probe(
                crate::textutil::EXTRACTOR,
                1,
                &[body.chars().count()],
                0,
                &body,
            );
        }
        Format::Pdf => {
            let found = crate::pdf::read(path, &bytes, "pdf")?;
            say!(info, "kind:       pdf");
            say!(info, "route:      {}", found.route);
            say!(
                info,
                "pages:      {} ({} came from OCR)",
                found.page_count(),
                found.ocr_pages
            );
            let body = found.text();
            if body.trim().is_empty() {
                say!(
                    info,
                    "result:     no text on any page, so a scan would skip it"
                );
                return Ok(());
            }
            print_probe(
                found.route,
                found.page_count(),
                &found.page_chars(),
                found.ocr_pages,
                &body,
            );
        }
    }
    Ok(())
}

/// The page-by-page numbers, then the opening words.
fn print_probe(route: &str, pages: usize, chars: &[usize], ocr: usize, body: &str) {
    say!(info, "route:      {route}");
    let shown: Vec<String> = chars
        .iter()
        .take(12)
        .map(|count| count.to_string())
        .collect();
    let more = if chars.len() > 12 {
        format!(" (+{} more)", chars.len() - 12)
    } else {
        String::new()
    };
    say!(
        info,
        "characters: {} ({} pages{more})",
        shown.join(", "),
        if pages == 0 { chars.len() } else { pages }
    );
    if chars.len() > 18 {
        let tail: Vec<String> = chars
            .iter()
            .skip(chars.len() - 6)
            .map(|count| count.to_string())
            .collect();
        say!(info, "last pages: {}", tail.join(", "));
    }
    say!(
        info,
        "total:      {} characters",
        chars.iter().sum::<usize>()
    );
    if ocr > 0 {
        say!(info, "from OCR:   {ocr} pages");
    }
    let opening: String = body
        .chars()
        .take(120)
        .collect::<String>()
        .replace(['\n', '\r', '\t'], " ");
    say!(info, "first 120:  {}", opening.trim());
}

#[cfg(test)]
mod tests {
    use super::{item_label, permanent_skip};

    /// A reader failure names the folder and the place of the file in the
    /// scan, and never the file: no path, no folder path, no extension. The
    /// reason still says what went wrong.
    #[test]
    fn a_reader_failure_names_the_folder_and_the_item_but_no_file() {
        let label = item_label("papers", 3);
        let line = format!("  {label}: OCR failed: the engine found no text");
        for bad in ["/", ".pdf", ".jpg", ".docx", ".epub", "Users"] {
            assert!(!line.contains(bad), "{bad} in {line}");
        }
        assert!(line.contains("papers"), "the folder stays: {line}");
        assert!(line.contains("item 3"), "the item stays: {line}");
        assert!(line.contains("OCR failed"), "the reason stays: {line}");
        assert!(
            line.contains("the engine found no text"),
            "the detail stays: {line}"
        );
    }

    /// The unreadable-file error keeps the folder and the item, and loses the
    /// path.
    #[test]
    fn an_unreadable_item_names_the_folder_and_never_the_path() {
        let item = item_label("papers", 3);
        let line = format!("cannot read {item}: Permission denied (os error 13)");
        for bad in ["/", ".pdf", "Users"] {
            assert!(!line.contains(bad), "{bad} in {line}");
        }
        assert!(line.contains("papers"), "{line}");
        assert!(line.contains("item 3"), "{line}");
        assert!(line.contains("Permission denied"), "{line}");
    }

    /// Only a file with no text of its own is remembered. A helper that failed
    /// is asked again next run, so its reason never reaches the cache. This is
    /// the one place that decides, for OCR, `textutil` and the PDF reader
    /// alike: their failures are logged on every run, never cached.
    #[test]
    fn only_a_no_text_outcome_is_remembered() {
        for reason in ["no text", "no-text-in-image", "binary", "not UTF-8"] {
            assert!(permanent_skip(reason), "{reason}");
        }
        for reason in [
            "ocr-error",
            "textutil-failed",
            "pdf-unreadable",
            "docx-unreadable",
        ] {
            assert!(!permanent_skip(reason), "{reason}");
        }
    }
}
