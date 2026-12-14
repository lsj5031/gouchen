//! The inbox, offline: the whitelist, archive extraction, the traversal guard,
//! an encrypted archive, a nested archive, a duplicate and the caps. No test
//! touches the network and no test reads a real image or PDF.

use anyhow::Result;
use gc::config::InboxConfig;
use gc::inbox::{self, Report, Upload};
use gc::phase0::embed::Template;
use rusqlite::Connection;
use std::io::Write;
use std::path::{Path, PathBuf};
use zip::unstable::write::FileOptionsExt;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gc-inbox-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn config(dir: &Path) -> InboxConfig {
    InboxConfig {
        path: dir.join("inbox"),
        max_file_bytes: 1024 * 1024,
        max_files_per_archive: 200,
        max_archive_bytes: 8 * 1024 * 1024,
    }
}

fn open(dir: &Path) -> (Connection, Template) {
    let (conn, template) = gc::xposts::open(&dir.join("phase0.db")).unwrap();
    (conn, template)
}

fn take(
    conn: &mut Connection,
    cfg: &InboxConfig,
    template: Template,
    name: &str,
    bytes: Vec<u8>,
) -> Report {
    inbox::ingest(
        conn,
        cfg,
        template,
        vec![Upload {
            name: name.to_string(),
            bytes,
        }],
    )
    .unwrap()
}

fn documents(conn: &Connection) -> i64 {
    conn.query_row(
        "select count(*) from documents where source = 'folder:inbox'",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

fn zip_of(files: &[(&str, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(&mut out));
        for (name, body) in files {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(body.as_bytes()).unwrap();
        }
        writer.finish().unwrap();
    }
    out
}

fn encrypted_zip_of(name: &str, body: &str) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(&mut out));
        let options = zip::write::SimpleFileOptions::default()
            .with_deprecated_encryption(b"secret")
            .unwrap();
        writer.start_file(name, options).unwrap();
        writer.write_all(body.as_bytes()).unwrap();
        writer.finish().unwrap();
    }
    out
}

#[test]
fn a_text_file_is_indexed_and_an_unknown_one_is_skipped() -> Result<()> {
    let dir = temp_dir("whitelist");
    let (mut conn, template) = open(&dir);
    let cfg = config(&dir);
    let mut report = take(
        &mut conn,
        &cfg,
        template,
        "notes.md",
        b"# Harbour notes\n\nThe tide turns at four.".to_vec(),
    );
    report.skipped.extend(
        inbox::ingest(
            &mut conn,
            &cfg,
            template,
            vec![Upload {
                name: "tool.exe".to_string(),
                bytes: b"MZ".to_vec(),
            }],
        )?
        .skipped,
    );
    assert_eq!(report.indexed, 1, "{report:?}");
    assert_eq!(documents(&conn), 1);
    assert_eq!(report.skipped_with(inbox::UNSUPPORTED), 1);
    let (name, reason) = &report.skipped[0];
    assert_eq!(name, "tool.exe");
    assert_eq!(reason, inbox::UNSUPPORTED);
    let title: String = conn.query_row(
        "select title from documents where source = 'folder:inbox'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(title, "Harbour notes");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn a_zip_gives_one_document_per_member() -> Result<()> {
    let dir = temp_dir("zip");
    let (mut conn, template) = open(&dir);
    let cfg = config(&dir);
    let bytes = zip_of(&[("a.txt", "first file"), ("b.md", "# Second\n\nbody")]);
    let report = take(&mut conn, &cfg, template, "bundle.zip", bytes);
    assert_eq!(report.indexed, 2, "{report:?}");
    assert_eq!(report.skipped.len(), 0, "{report:?}");
    assert_eq!(documents(&conn), 2);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn a_zip_of_mac_metadata_reports_nothing_skipped() -> Result<()> {
    let dir = temp_dir("zip-metadata");
    let (mut conn, template) = open(&dir);
    let cfg = config(&dir);
    let bytes = zip_of(&[
        ("test index/a.txt", "the only real file"),
        ("__MACOSX/test index/._a.txt", "resource fork"),
        ("__MACOSX/._b.pdf", "resource fork"),
        ("test index/.DS_Store", "finder record"),
        ("test index/._c.pdf", "resource fork beside a real name"),
        ("Icon\r", "classic icon"),
    ]);
    let report = take(&mut conn, &cfg, template, "bundle.zip", bytes);
    assert_eq!(report.indexed, 1, "{report:?}");
    assert_eq!(report.skipped.len(), 0, "{report:?}");
    assert_eq!(documents(&conn), 1);
    let junk: Vec<PathBuf> = walk(&cfg.path)
        .into_iter()
        .filter(|path| {
            let text = path.to_string_lossy().to_string();
            text.contains("__MACOSX") || text.ends_with(".DS_Store") || text.contains("/._")
        })
        .collect();
    assert!(junk.is_empty(), "macOS metadata was written: {junk:?}");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}

#[test]
fn a_member_that_climbs_out_of_the_folder_is_refused() -> Result<()> {
    let dir = temp_dir("slip");
    let (mut conn, template) = open(&dir);
    let cfg = config(&dir);
    let bytes = zip_of(&[("../escape.txt", "should not land"), ("ok.txt", "fine")]);
    let report = take(&mut conn, &cfg, template, "slip.zip", bytes);
    assert_eq!(report.skipped_with(inbox::UNSAFE), 1, "{report:?}");
    assert_eq!(report.indexed, 1, "{report:?}");
    assert!(!cfg.path.join("escape.txt").exists());
    assert!(!dir.join("escape.txt").exists());
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn an_encrypted_archive_is_skipped_and_named() -> Result<()> {
    let dir = temp_dir("encrypted");
    let (mut conn, template) = open(&dir);
    let cfg = config(&dir);
    let bytes = encrypted_zip_of("secret.txt", "not for you");
    let report = take(&mut conn, &cfg, template, "locked.zip", bytes);
    assert_eq!(report.skipped_with(inbox::ENCRYPTED), 1, "{report:?}");
    assert_eq!(report.indexed, 0, "{report:?}");
    assert_eq!(report.skipped[0].0, "locked.zip");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn an_archive_inside_an_archive_is_skipped() -> Result<()> {
    let dir = temp_dir("nested");
    let (mut conn, template) = open(&dir);
    let cfg = config(&dir);
    let inner = zip_of(&[("deep.txt", "inner")]);
    let mut out = Vec::new();
    {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(&mut out));
        writer
            .start_file("inner.zip", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(&inner).unwrap();
        writer
            .start_file("outer.txt", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"outer").unwrap();
        writer.finish().unwrap();
    }
    let report = take(&mut conn, &cfg, template, "bundle.zip", out);
    assert_eq!(report.skipped_with(inbox::NESTED), 1, "{report:?}");
    assert_eq!(report.indexed, 1, "{report:?}");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn the_same_bytes_are_indexed_once() -> Result<()> {
    let dir = temp_dir("duplicate");
    let (mut conn, template) = open(&dir);
    let cfg = config(&dir);
    let body = b"# Tide table\n\nHigh water at 06:12.".to_vec();
    let first = take(&mut conn, &cfg, template, "tide.md", body.clone());
    assert_eq!(first.indexed, 1, "{first:?}");
    let second = take(&mut conn, &cfg, template, "tide-again.md", body);
    assert_eq!(second.skipped_with(inbox::DUPLICATE), 1, "{second:?}");
    assert_eq!(second.indexed, 0, "{second:?}");
    assert_eq!(documents(&conn), 1);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn an_archive_over_the_file_cap_stops_and_says_so() -> Result<()> {
    let dir = temp_dir("cap");
    let (mut conn, template) = open(&dir);
    let mut cfg = config(&dir);
    cfg.max_files_per_archive = 1;
    let bytes = zip_of(&[("one.txt", "one"), ("two.txt", "two")]);
    let report = take(&mut conn, &cfg, template, "many.zip", bytes);
    assert_eq!(report.indexed, 1, "{report:?}");
    assert_eq!(
        report
            .skipped
            .iter()
            .filter(|(_, reason)| reason.contains("max_files_per_archive"))
            .count(),
        1,
        "{report:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn a_tar_gz_is_unpacked_too() -> Result<()> {
    let dir = temp_dir("targz");
    let (mut conn, template) = open(&dir);
    let cfg = config(&dir);
    let mut tar_bytes = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut tar_bytes);
        let mut header = tar::Header::new_gnu();
        header.set_size(9);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "inside.txt", &b"tar body\n"[..])
            .unwrap();
        builder.finish().unwrap();
    }
    let mut gz = Vec::new();
    {
        let mut encoder = flate2::write::GzEncoder::new(&mut gz, flate2::Compression::fast());
        encoder.write_all(&tar_bytes).unwrap();
        encoder.finish().unwrap();
    }
    let report = take(&mut conn, &cfg, template, "bundle.tar.gz", gz);
    assert_eq!(report.indexed, 1, "{report:?}");
    assert_eq!(documents(&conn), 1);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// A small `.7z`, written by the same crate that reads it, so the test needs
/// no `7z` binary.
fn seven_z_of(name: &str, files: &[(&str, &str)]) -> Vec<u8> {
    let path = std::env::temp_dir().join(format!("gc-seven-{}-{name}.7z", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut writer = sevenz_rust::SevenZWriter::create(&path).unwrap();
    for (member, body) in files {
        let mut entry = sevenz_rust::SevenZArchiveEntry::default();
        entry.name = (*member).to_string();
        entry.has_stream = true;
        writer
            .push_archive_entry(entry, Some(body.as_bytes()))
            .unwrap();
    }
    writer.finish().unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    bytes
}

#[test]
fn a_seven_z_over_the_file_cap_stops_at_the_cap() -> Result<()> {
    let dir = temp_dir("7z-count");
    let (mut conn, template) = open(&dir);
    let mut cfg = config(&dir);
    cfg.max_files_per_archive = 2;
    let bytes = seven_z_of(
        "count",
        &[
            ("one.txt", "first"),
            ("two.txt", "second"),
            ("three.txt", "third"),
        ],
    );
    let report = take(&mut conn, &cfg, template, "bundle.7z", bytes);
    assert_eq!(report.indexed, 2, "{report:?}");
    assert_eq!(
        report
            .skipped
            .iter()
            .filter(|(_, reason)| reason.contains("max_files_per_archive"))
            .count(),
        1,
        "{report:?}"
    );
    assert_eq!(documents(&conn), 2);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn a_seven_z_over_the_archive_cap_stops_at_the_cap() -> Result<()> {
    let dir = temp_dir("7z-bytes");
    let (mut conn, template) = open(&dir);
    let mut cfg = config(&dir);
    cfg.max_archive_bytes = 20;
    let bytes = seven_z_of(
        "bytes",
        &[
            ("one.txt", "fifteen bytes 1"),
            ("two.txt", "fifteen bytes 2"),
        ],
    );
    let report = take(&mut conn, &cfg, template, "bundle.7z", bytes);
    assert_eq!(report.indexed, 1, "{report:?}");
    assert_eq!(
        report
            .skipped
            .iter()
            .filter(|(_, reason)| reason.contains("max_archive_mb"))
            .count(),
        1,
        "{report:?}"
    );
    assert_eq!(documents(&conn), 1);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn a_tarball_built_from_dot_keeps_its_files() -> Result<()> {
    // `tar -czf x.tgz .` writes every member as `./name`, which Rust parses
    // with a leading `CurDir`.
    let dir = temp_dir("tarball-dot");
    let (mut conn, template) = open(&dir);
    let cfg = config(&dir);
    let source = dir.join("source");
    std::fs::create_dir_all(source.join("notes"))?;
    std::fs::write(source.join("notes/a.txt"), "first file")?;
    std::fs::write(source.join("b.md"), "# Second\n\nbody")?;
    let mut tar_bytes = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut tar_bytes);
        builder.append_dir_all(".", &source)?;
        builder.finish()?;
    }
    let mut gz = Vec::new();
    {
        let mut encoder = flate2::write::GzEncoder::new(&mut gz, flate2::Compression::fast());
        encoder.write_all(&tar_bytes)?;
        encoder.finish()?;
    }
    let report = take(&mut conn, &cfg, template, "bundle.tgz", gz);
    assert_eq!(report.skipped_with(inbox::UNSAFE), 0, "{report:?}");
    assert_eq!(report.indexed, 2, "{report:?}");
    assert_eq!(documents(&conn), 2);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn a_member_that_appears_twice_is_written_once() -> Result<()> {
    let dir = temp_dir("member-twice");
    let (mut conn, template) = open(&dir);
    let cfg = config(&dir);
    let body = "# Tide table\n\nHigh water at 06:12.";
    // A tarball can name one file twice; the zip writer refuses to build one.
    let mut tar_bytes = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut tar_bytes);
        for _ in 0..2 {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "notes/tide.md", body.as_bytes())
                .unwrap();
        }
        builder.finish().unwrap();
    }
    let mut bytes = Vec::new();
    {
        let mut encoder = flate2::write::GzEncoder::new(&mut bytes, flate2::Compression::fast());
        encoder.write_all(&tar_bytes)?;
        encoder.finish()?;
    }
    let report = take(&mut conn, &cfg, template, "bundle.tgz", bytes);
    assert_eq!(report.files_written, 1, "{report:?}");
    assert_eq!(report.indexed, 1, "{report:?}");
    assert_eq!(report.skipped_with(inbox::DUPLICATE), 1, "{report:?}");
    assert_eq!(report.skipped[0].0, "tide.md");
    assert_eq!(documents(&conn), 1);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn a_page_keeps_its_article_and_its_title() -> Result<()> {
    let dir = temp_dir("html");
    let (mut conn, template) = open(&dir);
    let cfg = config(&dir);
    let page = "<html><head><title>Sailing in the Marlborough Sounds</title></head>\n\
        <body><nav>Home About Contact</nav><article><h1>Sailing</h1>\n\
        <p>Tie the reef before the front arrives.</p></article>\n\
        <footer>Copyright 2026</footer></body></html>";
    let report = take(
        &mut conn,
        &cfg,
        template,
        "page.html",
        page.as_bytes().to_vec(),
    );
    assert_eq!(report.indexed, 1, "{report:?}");
    let (title, body): (String, String) = conn.query_row(
        "select title, body from documents where source = 'folder:inbox'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert!(
        title.contains("Sailing") || title.contains("Marlborough"),
        "{title}"
    );
    assert!(body.contains("Tie the reef"), "{body}");
    assert!(!body.contains("Copyright 2026"), "{body}");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn a_docx_gives_its_paragraphs_and_an_epub_its_chapters() -> Result<()> {
    let mut docx = Vec::new();
    {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(&mut docx));
        writer
            .start_file(
                "word/document.xml",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
        writer
            .write_all(
                b"<w:document><w:body><w:p><w:r><w:t>The bearing is 315.</w:t></w:r></w:p>\
                <w:p><w:r><w:t>Wind force four.</w:t></w:r></w:p></w:body></w:document>",
            )
            .unwrap();
        writer.finish().unwrap();
    }
    let text = gc::inbox::docx_text(&docx)?;
    assert!(text.contains("The bearing is 315"), "{text}");
    assert!(text.contains("Wind force four"), "{text}");

    let mut epub = Vec::new();
    {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(&mut epub));
        writer
            .start_file("nav.xhtml", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer
            .write_all(b"<html><body>Contents</body></html>")
            .unwrap();
        writer
            .start_file("chapter1.xhtml", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer
            .write_all(b"<html><body><p>Chapter one starts here.</p></body></html>")
            .unwrap();
        writer.finish().unwrap();
    }
    let text = gc::inbox::epub_text(&epub)?;
    assert!(text.contains("Chapter one starts here"), "{text}");
    assert!(!text.contains("Contents"), "{text}");
    Ok(())
}

#[test]
fn a_file_left_behind_is_swept_once_and_only_once() -> Result<()> {
    let dir = temp_dir("sweep");
    let (mut conn, template) = open(&dir);
    let cfg = config(&dir);
    // What a process killed between the write and the scan leaves behind: a
    // file under the inbox with no document, and no message left to resend it.
    let day = cfg.path.join("2026-12-11").join("8f8fe528fd3e");
    std::fs::create_dir_all(&day).unwrap();
    std::fs::write(
        day.join("sweep note.txt"),
        "水费单的费用是 184.20 元，到期日是 2026-11-20。\n".repeat(5),
    )
    .unwrap();

    let first = inbox::sweep(&mut conn, &cfg, template)?;
    assert_eq!(first.new, 1, "{first:?}");
    assert!(first.passages >= 1, "{first:?}");
    assert_eq!(documents(&conn), 1);

    // The same sweep again: the file and its digest are already stored.
    let second = inbox::sweep(&mut conn, &cfg, template)?;
    assert_eq!(second.new, 0, "{second:?}");
    assert_eq!(second.changed, 0, "{second:?}");
    assert_eq!(second.passages, 0, "{second:?}");
    assert_eq!(documents(&conn), 1, "the same file twice is one document");
    Ok(())
}

#[test]
fn an_upload_is_indexed_and_read_in_one_pass() -> Result<()> {
    let dir = temp_dir("meta-once");
    let (mut conn, template) = open(&dir);
    let cfg = config(&dir);
    let report = take(
        &mut conn,
        &cfg,
        template,
        "Metro Water_Bill_2026_Nov_09 proof.txt",
        "Statement and tax invoice\nMetro Water Services Limited\nTotal due: $184.20\n"
            .as_bytes()
            .to_vec(),
    );
    assert_eq!(report.indexed, 1, "{report:?}");
    // No backfill: the row is there because the ingest path writes it.
    let row: (String, String, String) = conn.query_row(
        "SELECT doc_date, date_source, doc_kind FROM document_meta",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    assert_eq!(row.0, "2026-11-09", "{row:?}");
    assert_eq!(row.1, "filename");
    assert_eq!(row.2, "bill");
    let years: i64 = conn.query_row(
        "SELECT count(*) FROM document_year WHERE year = 2026",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(years, 1);
    Ok(())
}
