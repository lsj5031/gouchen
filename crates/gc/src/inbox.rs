//! The inbox: a file sent to the bot lands here, and is indexed as one folder.
//!
//! An upload is checked against a whitelist, then written under
//! `<inbox>/<YYYY-MM-DD>/<sha256 prefix>/<name>`. An archive is unpacked into
//! that same directory, one level deep, and each member goes through the same
//! whitelist. The folder is then read by the ordinary folder source
//! (`crate::folder`) with the id `inbox`, so text, images, PDFs, chunking, the
//! embedding job and the shrink guard are the same code the OneDrive folder
//! uses.
//!
//! The bot does not fail an upload because the embedding server is down: the
//! folder scan queues one job per changed document, and the reply says so.

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::{Cursor, Read};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::{FolderSource, InboxConfig};
use crate::phase0::embed::Template;

/// The folder id. Documents land as `folder:inbox:<path>`.
pub const ID: &str = "inbox";
/// What a skipped file says when its extension is not on the list.
pub const UNSUPPORTED: &str = "unsupported";
pub const TOO_BIG: &str = "too big";
pub const ENCRYPTED: &str = "encrypted";
pub const NESTED: &str = "nested archive";
pub const DUPLICATE: &str = "duplicate";
pub const UNSAFE: &str = "unsafe path";

/// Every extension the inbox takes, for the help text and the docs.
pub const ACCEPTED: &str = "pdf, docx, doc, rtf, epub, txt, md, html, csv, json, jpg, jpeg, png, heic, tiff, webp, zip, tar, tar.gz, tgz, 7z, rar";

const PLAIN: [&str; 4] = ["txt", "md", "csv", "json"];
const HTML: [&str; 2] = ["html", "htm"];
const CONVERT: [&str; 2] = ["docx", "epub"];
/// Word 97 and Rich Text: text that `textutil` reads. See [`crate::textutil`].
const OFFICE: [&str; 2] = ["doc", "rtf"];
const IMAGES: [&str; 6] = ["jpg", "jpeg", "png", "heic", "tiff", "webp"];
const PDF: [&str; 1] = ["pdf"];
const ARCHIVES: [&str; 4] = ["zip", "tar", "7z", "rar"];

/// One file as the bot received it.
#[derive(Debug, Clone)]
pub struct Upload {
    pub name: String,
    pub bytes: Vec<u8>,
}

/// What one batch of uploads did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    /// Files written under the inbox folder.
    pub files_written: usize,
    /// Documents the scan created or changed.
    pub indexed: usize,
    pub passages: usize,
    /// Embedding jobs waiting when the scan finished.
    pub queued: usize,
    /// (name, reason), in the order they were met.
    pub skipped: Vec<(String, String)>,
}

impl Report {
    fn skip(&mut self, name: &str, reason: &str) {
        self.skipped.push((name.to_string(), reason.to_string()));
    }

    pub fn skipped_with(&self, reason: &str) -> usize {
        self.skipped.iter().filter(|(_, why)| why == reason).count()
    }
}

/// The folder the scan reads. `id` is what makes the documents `folder:inbox:*`.
pub fn folder_source(cfg: &InboxConfig) -> FolderSource {
    FolderSource {
        id: ID.to_string(),
        path: cfg.path.clone(),
        images: true,
        exclude: Vec::new(),
        include: Vec::new(),
    }
}

/// Today as `YYYY-MM-DD`, from the system clock. No crate and no `date` call.
pub fn day_string(now: i64) -> String {
    let (year, month, day) = civil_from_days(now.div_euclid(86_400));
    format!("{year:04}-{month:02}-{day:02}")
}

/// Howard Hinnant's `civil_from_days`, the calendar without a date crate.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn extension(name: &str) -> String {
    let lower = name.to_lowercase();
    if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        return "tar.gz".to_string();
    }
    Path::new(&lower)
        .extension()
        .map(|ext| ext.to_string_lossy().to_string())
        .unwrap_or_default()
}

fn is_archive(name: &str) -> bool {
    let ext = extension(name);
    ARCHIVES.contains(&ext.as_str()) || ext == "tar.gz"
}

/// The file name on its own: no directory, no leading dot, no separator.
pub fn safe_name(name: &str) -> String {
    let base = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("file")
        .trim()
        .trim_start_matches('.');
    let cleaned: String = base
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || " ._-()[]".contains(ch) {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim().trim_matches('.').to_string();
    if cleaned.is_empty() {
        "file".to_string()
    } else {
        cleaned
    }
}

/// A member path that stays inside the extraction directory. An absolute path,
/// a `..` component or a prefix is refused.
///
/// A leading `./` is dropped, not refused: `tar -czf x.tgz .` writes every
/// member as `./notes/a.txt`, and Rust parses that with a leading `CurDir`.
/// The same rule holds for zip, tar, rar and 7z, because they all call here.
pub fn safe_member(name: &str) -> Option<PathBuf> {
    let path = Path::new(name);
    if path.is_absolute() {
        return None;
    }
    let mut out = PathBuf::new();
    let mut leading = true;
    for part in path.components() {
        match part {
            Component::Normal(part) => {
                out.push(part);
                leading = false;
            }
            Component::CurDir if leading => continue,
            _ => return None,
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

/// The digests already in the index for this folder, so the same bytes are
/// never indexed twice.
fn stored_digest(conn: &Connection, digest: &str) -> Result<bool> {
    let found: Option<String> = conn
        .query_row(
            "SELECT path FROM source_files WHERE digest = ?1 AND path LIKE 'folder:inbox:%' LIMIT 1",
            params![digest],
            |row| row.get(0),
        )
        .ok();
    Ok(found.is_some())
}

/// Index every file already under the inbox that the index does not hold yet.
///
/// A process killed between the write and the folder scan leaves a file here
/// with no document, and the file came from a chat message that was already
/// answered or dropped. This is the way back in. It is the same folder scan an
/// upload runs, so a file the index already holds by digest and path is skipped:
/// a second run adds no document.
pub fn sweep(
    conn: &mut Connection,
    cfg: &InboxConfig,
    template: Template,
) -> Result<crate::folder::Counts> {
    conn.execute_batch(crate::import::SOURCE_FILES_SCHEMA)
        .context("cannot create the source_files table")?;
    std::fs::create_dir_all(&cfg.path)
        .with_context(|| format!("cannot create the inbox at {}", cfg.path.display()))?;
    let folder = folder_source(cfg);
    crate::folder::index_folder(conn, &folder, template, false, true)
}

/// `gc inbox run`: the sweep, then the embedding it queued.
pub fn run(config_path: &Path, db_path: &Path) -> Result<()> {
    let cfg = crate::config::load_inbox(config_path)?;
    let telegram = crate::config::load_telegram(config_path)?;
    // `open` builds the schema, so a file that has never been used as an index
    // still works.
    let (mut conn, template) = crate::xposts::open(db_path)?;
    let counts = sweep(&mut conn, &cfg, template)?;
    say!(info, "inbox:    {}", cfg.path.display());
    say!(
        info,
        "files:    {} seen, {} new, {} changed, {} unchanged",
        counts.files_seen,
        counts.new,
        counts.changed,
        counts.unchanged
    );
    say!(info, "passages: {}", counts.passages);
    say!(info, "vectors:  {} job(s) queued", counts.jobs);
    for (reason, count) in &counts.skipped {
        say!(info, "skipped:  {count} {reason}");
    }
    if counts.jobs > 0 {
        match crate::jobs::drain(
            db_path,
            &telegram.embedding_url,
            &telegram.embedding_model,
            Some(500),
            900,
        ) {
            Ok(()) => {}
            Err(error) => say!(
                warn,
                "embedding: {error:#}\n           the jobs wait; `gc jobs run` finishes them"
            ),
        }
    }
    let status = crate::jobs::status_of(&conn)?;
    say!(
        info,
        "queue:    {} pending, {} done, {} failed",
        status.pending,
        status.done,
        status.failed
    );
    Ok(())
}

/// Take a batch of uploads: write them, then index the inbox folder.
pub fn ingest(
    conn: &mut Connection,
    cfg: &InboxConfig,
    template: Template,
    uploads: Vec<Upload>,
) -> Result<Report> {
    // The folder scan and the digest check both need this table.
    conn.execute_batch(crate::import::SOURCE_FILES_SCHEMA)
        .context("cannot create the source_files table")?;
    std::fs::create_dir_all(&cfg.path)
        .with_context(|| format!("cannot create the inbox at {}", cfg.path.display()))?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let day = cfg.path.join(day_string(now));
    std::fs::create_dir_all(&day).with_context(|| format!("cannot create {}", day.display()))?;

    let mut report = Report::default();
    let mut seen: HashSet<String> = HashSet::new();
    for upload in uploads {
        take(conn, cfg, &day, &mut seen, &mut report, &upload)?;
    }

    if report.files_written > 0 {
        let folder = folder_source(cfg);
        let counts = crate::folder::index_folder(conn, &folder, template, false, true)?;
        report.indexed = counts.new + counts.changed;
        report.passages = counts.passages;
        report.queued = counts.jobs;
    }
    Ok(report)
}

/// One upload: size, digest, then the file or the archive.
fn take(
    conn: &Connection,
    cfg: &InboxConfig,
    day: &Path,
    seen: &mut HashSet<String>,
    report: &mut Report,
    upload: &Upload,
) -> Result<()> {
    let name = safe_name(&upload.name);
    if upload.bytes.len() as u64 > cfg.max_file_bytes {
        report.skip(
            &name,
            &format!(
                "{TOO_BIG}: {:.1} MB (limit {} MB)",
                upload.bytes.len() as f64 / 1_048_576.0,
                cfg.max_file_bytes / 1_048_576
            ),
        );
        return Ok(());
    }
    let digest = format!("{:x}", Sha256::digest(&upload.bytes));
    if is_archive(&name) {
        if seen.contains(&digest) || stored_digest(conn, &digest)? {
            report.skip(&name, DUPLICATE);
            return Ok(());
        }
        let dir = day.join(&digest[..12]);
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;
        let mut budget = Budget { files: 0, bytes: 0 };
        match extension(&name).as_str() {
            "zip" => unzip(conn, cfg, &dir, &mut budget, report, &name, &upload.bytes)?,
            "tar" => untar(
                conn,
                cfg,
                &dir,
                &mut budget,
                report,
                Cursor::new(&upload.bytes),
            )?,
            "tar.gz" => {
                let decoded = flate2::read::GzDecoder::new(Cursor::new(&upload.bytes));
                untar(conn, cfg, &dir, &mut budget, report, decoded)?
            }
            "7z" => seven(conn, cfg, &dir, &mut budget, report, &name, &upload.bytes)?,
            "rar" => rar(conn, cfg, &dir, &mut budget, report, &name, &upload.bytes)?,
            other => report.skip(&name, &format!("{UNSUPPORTED} archive: .{other}")),
        }
        seen.insert(digest);
        return Ok(());
    }
    let dir = day.join(&digest[..12]);
    place(conn, cfg, &dir, seen, report, &name, &upload.bytes)
        .map(|_| ())
        .map_err(|error| error.context(format!("cannot take {name}")))
}

/// Write one file into `dir`, converting what the folder source cannot read.
/// Returns true when a file was written.
#[allow(clippy::too_many_arguments)]
fn place(
    conn: &Connection,
    cfg: &InboxConfig,
    dir: &Path,
    seen: &mut HashSet<String>,
    report: &mut Report,
    display: &str,
    bytes: &[u8],
) -> Result<bool> {
    let name = safe_name(display);
    let ext = extension(&name);
    let plain = PLAIN.contains(&ext.as_str());
    let html = HTML.contains(&ext.as_str());
    let convert = CONVERT.contains(&ext.as_str());
    let office = OFFICE.contains(&ext.as_str());
    let image = IMAGES.contains(&ext.as_str());
    let pdf = PDF.contains(&ext.as_str());
    if !(plain || html || convert || office || image || pdf) {
        report.skip(display, UNSUPPORTED);
        return Ok(false);
    }
    // A `.doc` or a `.rtf` needs `textutil`. With no tool the upload is skipped
    // with a reason the reply names, not indexed with no text.
    if office && !crate::textutil::available() {
        report.skip(display, "no textutil");
        return Ok(false);
    }
    let digest = format!("{:x}", Sha256::digest(bytes));
    if seen.contains(&digest) || stored_digest(conn, &digest)? {
        report.skip(display, DUPLICATE);
        return Ok(false);
    }
    if bytes.len() as u64 > cfg.max_file_bytes {
        report.skip(
            display,
            &format!("{TOO_BIG}: {:.1} MB", bytes.len() as f64 / 1_048_576.0),
        );
        return Ok(false);
    }
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let stem = Path::new(&name)
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_else(|| name.clone());

    let (target_name, body) = if html || convert || office {
        let text = if html {
            let raw = String::from_utf8_lossy(bytes).to_string();
            main_content(&raw).unwrap_or_else(|| body_text(&raw))
        } else if ext == "docx" {
            docx_text(bytes).with_context(|| format!("cannot read {display} as a .docx"))?
        } else if ext == "epub" {
            epub_text(bytes).with_context(|| format!("cannot read {display} as an .epub"))?
        } else {
            match crate::textutil::to_text_of(bytes, &name) {
                Ok(text) => text,
                Err(error) => {
                    report.skip(display, &format!("textutil failed: {error:#}"));
                    return Ok(false);
                }
            }
        };
        if text.trim().is_empty() {
            report.skip(display, "no text");
            return Ok(false);
        }
        let title = if html {
            article_title(&String::from_utf8_lossy(bytes)).unwrap_or_else(|| stem.clone())
        } else {
            stem.clone()
        };
        let body = format!("# {title}\n\n{}\n", text.trim());
        // The original goes beside the text, with an extension the folder
        // source does not read, so a later look can compare the two.
        let original = dir.join(format!("{name}.orig"));
        std::fs::write(&original, bytes)
            .with_context(|| format!("cannot write {}", original.display()))?;
        (format!("{name}.txt"), body.into_bytes())
    } else if plain {
        if std::str::from_utf8(bytes).is_err() {
            report.skip(display, "not UTF-8");
            return Ok(false);
        }
        (name.clone(), bytes.to_vec())
    } else {
        (name.clone(), bytes.to_vec())
    };

    let target = dir.join(&target_name);
    if !safe_target(dir, &target) {
        report.skip(display, UNSAFE);
        return Ok(false);
    }
    std::fs::write(&target, &body).with_context(|| format!("cannot write {}", target.display()))?;
    seen.insert(digest);
    report.files_written += 1;
    Ok(true)
}

/// True when `target` stays inside `dir`, on the resolved path.
fn safe_target(dir: &Path, target: &Path) -> bool {
    let Ok(dir) = dir.canonicalize() else {
        return false;
    };
    match target
        .parent()
        .and_then(|parent| parent.canonicalize().ok())
    {
        Some(parent) => parent.starts_with(&dir),
        None => false,
    }
}

/// What one archive may bring.
struct Budget {
    files: usize,
    bytes: u64,
}

impl Budget {
    /// The reason this member is over a cap, if it is.
    fn over(&self, size: u64, cfg: &InboxConfig) -> Option<String> {
        if self.files >= cfg.max_files_per_archive {
            return Some(format!(
                "over max_files_per_archive ({})",
                cfg.max_files_per_archive
            ));
        }
        if self.bytes.saturating_add(size) > cfg.max_archive_bytes {
            return Some(format!(
                "over max_archive_mb ({} MB)",
                cfg.max_archive_bytes / 1_048_576
            ));
        }
        None
    }

    fn take(&mut self, size: u64) {
        self.files += 1;
        self.bytes = self.bytes.saturating_add(size);
    }
}

fn unzip(
    conn: &Connection,
    cfg: &InboxConfig,
    dir: &Path,
    budget: &mut Budget,
    report: &mut Report,
    archive_name: &str,
    bytes: &[u8],
) -> Result<()> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).with_context(|| "the .zip cannot be read")?;
    // A member that needs a password fails here, before anything is written.
    let mut encrypted = false;
    let mut unreadable = false;
    for index in 0..archive.len() {
        match archive.by_index(index) {
            Ok(file) => {
                if file.encrypted() {
                    encrypted = true;
                    break;
                }
            }
            Err(error) => {
                let text = error.to_string().to_lowercase();
                if text.contains("password") || text.contains("encrypt") {
                    encrypted = true;
                } else {
                    unreadable = true;
                }
                break;
            }
        }
    }
    if encrypted {
        report.skip(archive_name, ENCRYPTED);
        return Ok(());
    }
    if unreadable {
        report.skip(archive_name, "not a .zip");
        return Ok(());
    }
    // One set for the whole archive: a member that appears twice is written
    // once and the second copy is reported as a duplicate.
    let mut seen: HashSet<String> = HashSet::new();
    for index in 0..archive.len() {
        let mut file = archive
            .by_index(index)
            .with_context(|| "the .zip has a member that cannot be read")?;
        if file.is_dir() {
            continue;
        }
        let raw = file.name().unwrap_or_default().to_string();
        if metadata_entry(&raw) {
            continue;
        }
        let display = raw.clone();
        if let Some(reason) = guard(cfg, budget, report, &display, &raw, file.size()) {
            let _ = reason;
            continue;
        }
        let mut body = Vec::new();
        file.by_ref()
            .take(cfg.max_file_bytes + 1)
            .read_to_end(&mut body)?;
        budget.take(body.len() as u64);
        write_member(conn, cfg, dir, &mut seen, report, &raw, &body)?;
    }
    Ok(())
}

/// Entries an archive tool made, not files you wrote: a macOS resource fork
/// (`__MACOSX/`, `._*`), a Finder record (`.DS_Store`) or the classic `Icon\r`.
/// They are dropped in silence, the way a folder is, because a real file must
/// never vanish without a reason but a resource fork is not a file at all.
fn metadata_entry(raw: &str) -> bool {
    if raw.split('/').any(|part| part == "__MACOSX") {
        return true;
    }
    let name = raw.rsplit('/').next().unwrap_or(raw);
    name == ".DS_Store" || name.starts_with("._") || name == "Icon\r" || name == "Icon"
}

/// The checks every archive member goes through before it is read. Returns the
/// reason it was skipped, when it was.
fn guard(
    cfg: &InboxConfig,
    budget: &Budget,
    report: &mut Report,
    display: &str,
    raw: &str,
    size: u64,
) -> Option<String> {
    let reason = if safe_member(raw).is_none() {
        Some(UNSAFE.to_string())
    } else if is_archive(raw) {
        Some(NESTED.to_string())
    } else if size > cfg.max_file_bytes {
        Some(format!("{TOO_BIG}: {:.1} MB", size as f64 / 1_048_576.0))
    } else {
        budget.over(size, cfg)
    };
    if let Some(reason) = &reason {
        report.skip(display, reason);
    }
    reason
}

fn write_member(
    conn: &Connection,
    cfg: &InboxConfig,
    dir: &Path,
    seen: &mut HashSet<String>,
    report: &mut Report,
    raw: &str,
    body: &[u8],
) -> Result<()> {
    let Some(rel) = safe_member(raw) else {
        report.skip(raw, UNSAFE);
        return Ok(());
    };
    let target = dir.join(&rel);
    let Some(parent) = target.parent() else {
        report.skip(raw, UNSAFE);
        return Ok(());
    };
    std::fs::create_dir_all(parent)
        .with_context(|| format!("cannot create {}", parent.display()))?;
    if !safe_target(dir, &target) {
        report.skip(raw, UNSAFE);
        return Ok(());
    }
    let name = rel
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| raw.to_string());
    place(conn, cfg, parent, seen, report, &name, body)?;
    Ok(())
}

fn untar<R: Read>(
    conn: &Connection,
    cfg: &InboxConfig,
    dir: &Path,
    budget: &mut Budget,
    report: &mut Report,
    reader: R,
) -> Result<()> {
    let mut archive = tar::Archive::new(reader);
    let mut seen: HashSet<String> = HashSet::new();
    for entry in archive.entries()? {
        let mut entry = entry.with_context(|| "the .tar has a member that cannot be read")?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let raw = entry
            .path()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        if metadata_entry(&raw) {
            continue;
        }
        let display = raw.clone();
        if guard(cfg, budget, report, &display, &raw, entry.size()).is_some() {
            continue;
        }
        let mut body = Vec::new();
        entry
            .by_ref()
            .take(cfg.max_file_bytes + 1)
            .read_to_end(&mut body)?;
        budget.take(body.len() as u64);
        write_member(conn, cfg, dir, &mut seen, report, &raw, &body)?;
    }
    Ok(())
}

fn seven(
    conn: &Connection,
    cfg: &InboxConfig,
    dir: &Path,
    budget: &mut Budget,
    report: &mut Report,
    name: &str,
    bytes: &[u8],
) -> Result<()> {
    let temp = dir.join(format!(".{name}.tmp"));
    std::fs::write(&temp, bytes).with_context(|| format!("cannot write {}", temp.display()))?;
    let opened = sevenz_rust::SevenZReader::open(&temp, sevenz_rust::Password::empty());
    let mut reader = match opened {
        Ok(reader) => reader,
        Err(_) => {
            std::fs::remove_file(&temp).ok();
            report.skip(name, ENCRYPTED);
            return Ok(());
        }
    };
    let mut refused: Vec<(String, String)> = Vec::new();
    let mut bodies: Vec<(String, Vec<u8>)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut failure: Option<String> = None;
    let result = reader.for_each_entries(|entry, reader| {
        if entry.is_directory() {
            return Ok(true);
        }
        let raw = entry.name().to_string();
        if metadata_entry(&raw) {
            return Ok(true);
        }
        if safe_member(&raw).is_none() {
            refused.push((raw, UNSAFE.to_string()));
            return Ok(true);
        }
        if is_archive(&raw) {
            refused.push((raw, NESTED.to_string()));
            return Ok(true);
        }
        if entry.size() > cfg.max_file_bytes {
            refused.push((raw, TOO_BIG.to_string()));
            return Ok(true);
        }
        if let Some(reason) = budget.over(entry.size(), cfg) {
            refused.push((raw, reason));
            return Ok(true);
        }
        let mut body = Vec::new();
        match reader.take(cfg.max_file_bytes + 1).read_to_end(&mut body) {
            Ok(_) => {
                // Count the member now, like zip, tar and rar do, so the caps
                // stop the archive at this member and not after the last one.
                budget.take(body.len() as u64);
                bodies.push((raw, body));
            }
            Err(error) => failure = Some(error.to_string()),
        }
        Ok(true)
    });
    std::fs::remove_file(&temp).ok();
    for (raw, reason) in &refused {
        report.skip(raw, reason);
    }
    if let Some(error) = failure {
        report.skip(name, &format!("read failed: {error}"));
    }
    if let Err(error) = result {
        report.skip(name, &format!("not a .7z: {error}"));
        return Ok(());
    }
    for (raw, body) in bodies {
        write_member(conn, cfg, dir, &mut seen, report, &raw, &body)?;
    }
    Ok(())
}

fn rar(
    conn: &Connection,
    cfg: &InboxConfig,
    dir: &Path,
    budget: &mut Budget,
    report: &mut Report,
    name: &str,
    bytes: &[u8],
) -> Result<()> {
    let temp = dir.join(format!(".{name}.tmp"));
    std::fs::write(&temp, bytes).with_context(|| format!("cannot write {}", temp.display()))?;
    let opened = unrar::Archive::new(&temp).open_for_processing();
    let mut archive = match opened {
        Ok(archive) => archive,
        Err(_) => {
            std::fs::remove_file(&temp).ok();
            report.skip(name, ENCRYPTED);
            return Ok(());
        }
    };
    if archive.has_encrypted_headers() {
        std::fs::remove_file(&temp).ok();
        report.skip(name, ENCRYPTED);
        return Ok(());
    }
    let mut seen: HashSet<String> = HashSet::new();
    loop {
        let header = match archive.read_header() {
            Ok(Some(header)) => header,
            Ok(None) => break,
            Err(error) => {
                report.skip(name, &format!("not a .rar: {error}"));
                break;
            }
        };
        let entry = header.entry();
        let raw = entry.filename.to_string_lossy().to_string();
        let size = entry.unpacked_size;
        let metadata = metadata_entry(&raw);
        if metadata {
            archive = match header.skip() {
                Ok(next) => next,
                Err(_) => break,
            };
            continue;
        }
        if !entry.is_file() || guard(cfg, budget, report, &raw, &raw, size).is_some() {
            archive = match header.skip() {
                Ok(next) => next,
                Err(_) => break,
            };
            continue;
        }
        match header.read() {
            Ok((body, next)) => {
                budget.take(body.len() as u64);
                write_member(conn, cfg, dir, &mut seen, report, &raw, &body)?;
                archive = next;
            }
            Err(error) => {
                report.skip(name, &format!("encrypted or unreadable: {error}"));
                break;
            }
        }
    }
    std::fs::remove_file(&temp).ok();
    Ok(())
}

/// The article inside an HTML page, with the menus and the footer gone.
pub fn main_content(html: &str) -> Option<String> {
    let mut reader = dom_smoothie::Readability::new(html, None, None).ok()?;
    let article = reader.parse().ok()?;
    let text = article.text_content.to_string();
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

/// The title Readability found, for the heading line.
pub fn article_title(html: &str) -> Option<String> {
    let mut reader = dom_smoothie::Readability::new(html, None, None).ok()?;
    let article = reader.parse().ok()?;
    let title = article.title.trim().to_string();
    if title.is_empty() {
        None
    } else {
        Some(title)
    }
}

/// The text of a page after the strip, for a page Readability cannot read.
pub fn body_text(html: &str) -> String {
    crate::phase0::text::strip_html(html)
}

/// The text of a `.docx`: the word processing XML, one line per paragraph.
pub fn docx_text(bytes: &[u8]) -> Result<String> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).with_context(|| "the .docx is not a zip file")?;
    let mut xml = String::new();
    archive
        .by_name("word/document.xml")
        .context("the .docx holds no word/document.xml")?
        .read_to_string(&mut xml)?;
    let spaced = xml
        .replace("</w:p>", "\n\n")
        .replace("<w:tab/>", "\t")
        .replace("<w:br/>", "\n");
    Ok(crate::phase0::text::strip_html(&spaced))
}

/// The text of an `.epub`: every XHTML chapter, in the order the zip names them.
pub fn epub_text(bytes: &[u8]) -> Result<String> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).with_context(|| "the .epub is not a zip file")?;
    let mut names: Vec<String> = (0..archive.len())
        .filter_map(|index| {
            archive
                .by_index(index)
                .ok()
                .map(|file| file.name().unwrap_or_default().to_string())
        })
        .filter(|name| {
            let lower = name.to_lowercase();
            (lower.ends_with(".xhtml") || lower.ends_with(".html") || lower.ends_with(".htm"))
                && !lower.contains("nav")
                && !lower.contains("toc")
        })
        .collect();
    names.sort();
    if names.is_empty() {
        bail!("the .epub holds no XHTML chapter");
    }
    let mut out = String::new();
    for name in names {
        let mut chapter = String::new();
        archive.by_name(&name)?.read_to_string(&mut chapter)?;
        out.push_str(&body_text(&chapter));
        out.push_str("\n\n");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_day_is_a_calendar_day() {
        assert_eq!(day_string(0), "1970-01-01");
        assert_eq!(day_string(1_797_000_000), "2026-12-11");
    }

    #[test]
    fn a_member_that_climbs_out_is_refused() {
        assert!(safe_member("../etc/passwd").is_none());
        assert!(safe_member("/etc/passwd").is_none());
        assert!(safe_member("a/../../b").is_none());
        assert!(safe_member("notes/a.txt").is_some());
        assert!(safe_member("a.txt").is_some());
    }

    #[test]
    fn a_leading_cur_dir_is_dropped_not_refused() {
        assert_eq!(
            safe_member("./notes/a.txt"),
            Some(PathBuf::from("notes/a.txt"))
        );
        assert_eq!(safe_member("./a.txt"), Some(PathBuf::from("a.txt")));
        assert!(safe_member("./").is_none());
        assert!(safe_member("./../etc/passwd").is_none());
        assert!(safe_member("./notes/./b.txt").is_some());
    }

    #[test]
    fn only_a_white_list_extension_is_taken() {
        assert!(ACCEPTED.contains("epub"));
        assert_eq!(extension("Report.PDF"), "pdf");
        assert_eq!(extension("book.tar.gz"), "tar.gz");
        assert_eq!(extension("book.tgz"), "tar.gz");
        assert!(is_archive("a.zip"));
        assert!(is_archive("a.tar.gz"));
        assert!(!is_archive("a.doc"));
    }

    #[test]
    fn a_name_keeps_no_directory() {
        assert_eq!(safe_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_name("photo.jpg"), "photo.jpg");
        assert_eq!(safe_name(""), "file");
    }

    #[test]
    fn the_main_content_of_a_page_is_its_article() {
        let html = "<html><body><nav>Home About Contact</nav>\
            <article><h1>The Bearing</h1><p>Sail trim matters more than horsepower.</p></article>\
            <footer>Copyright 2026</footer></body></html>";
        let text = main_content(html).unwrap();
        assert!(text.contains("Sail trim matters more"), "{text}");
    }
}
