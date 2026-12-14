//! Phase 2 item 4: raw capture retention.
//!
//! A capture is kept for as long as its document exists. The reader services
//! return markdown, not HTML, so there is no re-extraction from the raw bytes
//! to protect; the capture is evidence of what a provider answered, and it is
//! small. Nothing expires by time.
//!
//! What `gc blobs gc` releases is a capture that no live claim needs any more:
//! a blob left behind when a refresh replaced a page, or one whose document was
//! deleted. A blob is content-addressed, so one file can serve several
//! documents, and a blob that any live claim still names is never removed.
//!
//! A capture taken for a page that was refused is held in `capture_holds`. It
//! goes as soon as `fetch_state` says the URL is terminal, and the URL, the
//! reason and the time stay in that row.
//!
//! Hash and availability are separate facts. A version row that names a hash
//! whose file is gone is not an error: the capture is simply unavailable, and
//! `gc restore` says so for each one.

use anyhow::{bail, Context, Result};
use flate2::read::GzDecoder;
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};

use crate::fetch;

/// A URL in one of these states will not be tried again, so its bytes go.
const TERMINAL: [&str; 4] = ["failed", "bot-check", "blocked", "thin"];

/// One blob that the plan would release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub hash: String,
    pub path: PathBuf,
    pub bytes: u64,
    pub reason: String,
    /// What stops claiming these bytes: a document key, and a held page named
    /// by its site, never by its URL.
    pub owners: Vec<String>,
}

/// What a retention pass would do, and what it would keep.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    pub releases: Vec<Release>,
    /// Claims a stored document still holds.
    pub kept: usize,
    pub kept_bytes: u64,
    /// Version rows that name a capture.
    pub claims: usize,
    /// Captures held for a URL that is still being retried.
    pub held: usize,
}

impl Plan {
    /// Bytes on disk that a purge would free.
    pub fn freed(&self) -> u64 {
        self.releases.iter().map(|release| release.bytes).sum()
    }
}

#[derive(Debug, Clone)]
struct Claim {
    doc_key: String,
    state: String,
    blob: String,
}

#[derive(Debug, Clone)]
struct Hold {
    url: String,
    blob: String,
    reason: String,
    terminal: bool,
}

/// Read every claim, hold and file, and decide what can go. Changes nothing.
pub fn plan(conn: &Connection, db: &Path) -> Result<Plan> {
    let mut claims: BTreeMap<String, Vec<Claim>> = BTreeMap::new();
    let mut plan = Plan::default();
    {
        let mut stmt = conn.prepare(
            "SELECT doc_key, raw_hash, raw_blob, raw_state
             FROM content_versions WHERE raw_hash IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        for row in rows {
            let (doc_key, hash, blob, state) = row?;
            plan.claims += 1;
            claims.entry(hash).or_default().push(Claim {
                doc_key,
                state,
                blob: blob.unwrap_or_default(),
            });
        }
    }

    let mut holds: BTreeMap<String, Vec<Hold>> = BTreeMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT url, hash, path, reason FROM capture_holds WHERE released_at IS NULL",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?;
        for row in rows {
            let (url, hash, path, reason) = row?;
            let status: Option<String> = conn
                .query_row(
                    "SELECT status FROM fetch_state WHERE url = ?1",
                    params![url],
                    |row| row.get(0),
                )
                .ok();
            let terminal = status
                .as_deref()
                .map(|status| TERMINAL.contains(&status))
                .unwrap_or(true);
            if !terminal {
                plan.held += 1;
            }
            holds.entry(hash).or_default().push(Hold {
                url,
                blob: path,
                reason: reason.unwrap_or_default(),
                terminal,
            });
        }
    }

    let mut on_disk: BTreeSet<String> = BTreeSet::new();
    let dir = fetch::blob_dir(db);
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(hash) = name.strip_suffix(".gz") {
                on_disk.insert(hash.to_string());
            }
        }
    }

    let mut hashes: BTreeSet<String> = BTreeSet::new();
    hashes.extend(claims.keys().cloned());
    hashes.extend(holds.keys().cloned());
    hashes.extend(on_disk.iter().cloned());

    for hash in hashes {
        let mine: &[Claim] = claims.get(&hash).map(|v| v.as_slice()).unwrap_or(&[]);
        let mine_holds: &[Hold] = holds.get(&hash).map(|v| v.as_slice()).unwrap_or(&[]);
        let blob = mine
            .iter()
            .map(|claim| claim.blob.clone())
            .find(|blob| !blob.is_empty())
            .or_else(|| mine_holds.first().map(|hold| hold.blob.clone()))
            .unwrap_or_else(|| format!("blobs/{hash}.gz"));
        let path = fetch::blob_path_of(db, &blob);
        let bytes = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);

        // A stored document keeps its capture for as long as the document is
        // there. A retry that can still win keeps its own.
        let live = mine.iter().any(|claim| claim.state == "retained");
        let retrying = mine_holds.iter().any(|hold| !hold.terminal);
        if live || retrying {
            plan.kept += 1;
            plan.kept_bytes += bytes;
            continue;
        }
        if !on_disk.contains(&hash) {
            // The bytes are already gone and no claim still expects them.
            continue;
        }

        let reason = match mine_holds.first() {
            Some(hold) if hold.reason.is_empty() => "terminal failure".to_string(),
            Some(hold) => format!("terminal failure: {}", hold.reason),
            None => "no claim".to_string(),
        };
        // A held page is named by its site and a count, never by its URL: the
        // address stays in `capture_holds` and `fetch_state`, where the hash on
        // this line finds it again.
        let mut held_by_site: BTreeMap<String, usize> = BTreeMap::new();
        for hold in mine_holds {
            *held_by_site.entry(fetch::site_key(&hold.url)).or_insert(0) += 1;
        }
        let mut owners: Vec<String> = mine.iter().map(|claim| claim.doc_key.clone()).collect();
        owners.extend(held_by_site.into_iter().map(|(site, count)| match count {
            1 => format!("held page on {site}"),
            count => format!("{count} held pages on {site}"),
        }));
        owners.dedup();
        plan.releases.push(Release {
            hash,
            path,
            bytes,
            reason,
            owners,
        });
    }
    Ok(plan)
}

/// One release as one line: the file, its size, the reason and the owners. No
/// URL, no title and no home path, so the line can go to a log file.
pub fn release_line(release: &Release) -> String {
    format!(
        "blobs/{}.gz  {}  {}  [{}]",
        release.hash,
        human(release.bytes),
        release.reason,
        release.owners.join(", ")
    )
}

/// Print a plan. With `dry_run` nothing on disk changes.
pub fn run_gc(db: &Path, dry_run: bool, now: i64) -> Result<()> {
    let (conn, _) = crate::xposts::open(db)?;
    conn.execute_batch(fetch::STATE_SCHEMA)?;
    fetch::migrate(&conn)?;

    let plan = plan(&conn, db)?;
    say!(
        info,
        "raw captures: {} claims, {} kept, {} held",
        plan.claims,
        plan.kept,
        plan.held
    );
    say!(
        info,
        "window: none, a capture stays while its document does"
    );
    if plan.releases.is_empty() {
        say!(info, "nothing to release");
        return Ok(());
    }
    for release in &plan.releases {
        say!(info, "  - {}", release_line(release));
    }
    if dry_run {
        say!(
            info,
            "dry run: {} blobs would be released, {} freed; nothing changed",
            plan.releases.len(),
            human(plan.freed())
        );
        return Ok(());
    }

    let stamp = fetch::chrono_like(now);
    let mut freed = 0u64;
    let mut gone = 0usize;
    for release in &plan.releases {
        match std::fs::remove_file(&release.path) {
            Ok(()) => {
                freed += release.bytes;
                gone += 1;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("cannot remove {}", release.path.display()));
            }
        }
        conn.execute(
            "UPDATE content_versions SET raw_state = 'released', released_at = ?2
             WHERE raw_hash = ?1 AND raw_state = 'retained'",
            params![release.hash, stamp],
        )?;
        conn.execute(
            "UPDATE capture_holds SET released_at = ?2
             WHERE hash = ?1 AND released_at IS NULL",
            params![release.hash, stamp],
        )?;
    }
    say!(
        info,
        "released {} blobs, {} freed ({gone} files removed)",
        plan.releases.len(),
        human(freed)
    );
    Ok(())
}

/// Copy the index and every retained capture into `to`. A capture whose file is
/// missing is named; the backup still succeeds.
pub fn backup(conn: &Connection, db: &Path, to: &Path) -> Result<()> {
    let target = to.join("phase0.db");
    if target.exists() {
        bail!(
            "{} already exists; choose an empty folder for the backup",
            target.display()
        );
    }
    std::fs::create_dir_all(to.join("blobs"))
        .with_context(|| format!("cannot create {}", to.display()))?;
    conn.execute("VACUUM INTO ?1", params![target.to_string_lossy()])?;

    let mut copied: BTreeSet<String> = BTreeSet::new();
    let mut bytes = 0u64;
    let mut missing = 0usize;
    let mut stmt = conn.prepare(
        "SELECT raw_hash, raw_blob FROM content_versions
         WHERE raw_hash IS NOT NULL AND raw_state = 'retained'",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
    })?;
    for row in rows {
        let (hash, blob) = row?;
        if !copied.insert(hash.clone()) {
            continue;
        }
        let source = fetch::blob_path_of(db, blob.as_deref().unwrap_or_default());
        if !source.is_file() {
            say!(
                warn,
                "capture {hash} is missing here; the backup has no bytes for it"
            );
            missing += 1;
            continue;
        }
        std::fs::copy(&source, to.join("blobs").join(format!("{hash}.gz")))
            .with_context(|| format!("cannot copy {}", source.display()))?;
        bytes += std::fs::metadata(&source)
            .map(|meta| meta.len())
            .unwrap_or(0);
    }
    say!(info, "index:    {}", target.display());
    say!(
        info,
        "captures: {} files, {}",
        copied.len() - missing,
        human(bytes)
    );
    if missing > 0 {
        say!(
            info,
            "missing:  {missing} captured pages had no bytes to copy"
        );
    }
    Ok(())
}

/// Restore a backup into `db` and verify every retained capture against its
/// name. A missing or corrupt blob is reported; the index still restores, and
/// the version row says the capture is unavailable.
pub fn restore(from: &Path, db: &Path, force: bool) -> Result<()> {
    let source = from.join("phase0.db");
    if !source.is_file() {
        bail!("{} holds no phase0.db", from.display());
    }
    if db.exists() {
        if !force {
            bail!("{} exists; pass --force to replace it", db.display());
        }
        std::fs::remove_file(db)?;
    }
    for suffix in ["-wal", "-shm"] {
        let side = PathBuf::from(format!("{}{suffix}", db.display()));
        let _ = std::fs::remove_file(side);
    }
    if let Some(parent) = db.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(&source, db)
        .with_context(|| format!("cannot copy {} to {}", source.display(), db.display()))?;

    let (conn, _) = crate::xposts::open(db)?;
    conn.execute_batch(fetch::STATE_SCHEMA)?;
    fetch::migrate(&conn)?;

    let documents: i64 = conn.query_row("SELECT count(*) FROM documents", [], |row| row.get(0))?;
    let mut rows: Vec<(String, String, Option<String>)> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT doc_key, raw_hash, raw_blob FROM content_versions
             WHERE raw_hash IS NOT NULL AND raw_state = 'retained'",
        )?;
        let mapped = stmt.query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get::<_, Option<String>>(2)?))
        })?;
        for row in mapped {
            rows.push(row?);
        }
    }

    let mut verified = 0usize;
    let mut missing = 0usize;
    let mut corrupt = 0usize;
    for (doc_key, hash, blob) in rows {
        let source = from.join("blobs").join(format!("{hash}.gz"));
        if !source.is_file() {
            missing += 1;
            conn.execute(
                "UPDATE content_versions SET raw_state = 'missing' WHERE doc_key = ?1",
                params![doc_key],
            )?;
            say!(
                warn,
                "missing capture {hash} for {doc_key}: capture unavailable"
            );
            continue;
        }
        match digest_of(&source) {
            Ok(found) if found == hash => {
                let dest = fetch::blob_path_of(db, blob.as_deref().unwrap_or_default());
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::copy(&source, &dest)
                    .with_context(|| format!("cannot copy {}", source.display()))?;
                verified += 1;
            }
            Ok(found) => {
                corrupt += 1;
                conn.execute(
                    "UPDATE content_versions SET raw_state = 'corrupt' WHERE doc_key = ?1",
                    params![doc_key],
                )?;
                say!(
                    info,
                    "corrupt capture {hash} for {doc_key}: file hashes to {found}, not kept"
                );
            }
            Err(error) => {
                corrupt += 1;
                conn.execute(
                    "UPDATE content_versions SET raw_state = 'corrupt' WHERE doc_key = ?1",
                    params![doc_key],
                )?;
                say!(error, "corrupt capture {hash} for {doc_key}: {error}");
            }
        }
    }
    say!(info, "index:    {} ({documents} documents)", db.display());
    say!(
        info,
        "captures: {verified} verified, {missing} missing, {corrupt} corrupt"
    );
    Ok(())
}

/// The sha256 of the bytes inside a gzip capture. The name is that hash.
fn digest_of(path: &Path) -> Result<String> {
    let file =
        std::fs::File::open(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut decoder = GzDecoder::new(file);
    let mut raw = Vec::new();
    decoder
        .read_to_end(&mut raw)
        .with_context(|| format!("{} is not a gzip capture", path.display()))?;
    Ok(format!("{:x}", Sha256::digest(&raw)))
}

fn human(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let value = bytes as f64;
    if value >= KB * KB {
        format!("{:.1} MB", value / (KB * KB))
    } else if value >= KB {
        format!("{:.1} KB", value / KB)
    } else {
        format!("{bytes} B")
    }
}
