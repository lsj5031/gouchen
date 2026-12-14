//! `.doc` and `.rtf` through the folder source and through an archive, with
//! macOS `textutil`. A machine without the tool returns early and prints why:
//! the skip itself is proved in `tests/office_off.rs`, where the tool is taken
//! away on purpose.

use anyhow::Result;
use gc::config::InboxConfig;
use gc::folder::{self, Counts};
use gc::import;
use gc::phase0::embed::Template;
use gc::textutil;
use rusqlite::Connection;
use std::io::Write;
use std::path::{Path, PathBuf};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gc-office-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn open(db: &Path) -> (Connection, Template) {
    let (conn, template) = gc::xposts::open(db).unwrap();
    conn.execute_batch(import::SOURCE_FILES_SCHEMA).unwrap();
    (conn, template)
}

fn source(dir: &Path) -> gc::config::FolderSource {
    gc::config::FolderSource {
        id: "notes".to_string(),
        path: dir.to_path_buf(),
        images: true,
        exclude: Vec::new(),
        include: Vec::new(),
    }
}

fn index(conn: &mut Connection, dir: &Path, template: Template) -> Counts {
    folder::index_folder(conn, &source(dir), template, false, false).unwrap()
}

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn fixture(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/office")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// The two fixtures in the folder, read as text: the title is the file name, the
/// body carries the Chinese line, and the version row says which tool read it.
#[test]
fn a_doc_and_an_rtf_are_read_as_text() -> Result<()> {
    if !textutil::available() {
        eprintln!("no textutil here: the .doc and .rtf reads are not measured on this machine");
        return Ok(());
    }
    let dir = temp_dir("formats");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    std::fs::create_dir_all(&notes)?;
    std::fs::write(notes.join("bill.doc"), fixture("note.doc"))?;
    std::fs::write(notes.join("bill.rtf"), fixture("note.rtf"))?;
    std::fs::write(notes.join("letter.docx"), fixture("note.docx"))?;

    let counts = index(&mut conn, &notes, template);
    assert_eq!(counts.files_seen, 3);
    assert_eq!(counts.new, 3, "all three are read, not ignored: {counts:?}");
    assert_eq!(counts.skipped_total(), 0, "{counts:?}");
    assert_eq!(
        count(
            &conn,
            "select count(*) from documents where source = 'folder:notes'"
        ),
        3
    );

    for key in [
        "folder:notes:bill.doc",
        "folder:notes:bill.rtf",
        "folder:notes:letter.docx",
    ] {
        let (title, body): (String, String) = conn.query_row(
            "select title, body from documents where doc_key = ?1",
            [key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let stem = if key.ends_with("docx") {
            "letter"
        } else {
            "bill"
        };
        assert_eq!(title, stem, "{key}");
        assert!(body.contains("Metro Water Bill 4021876"), "{key}: {body}");
        assert!(body.contains("水费单 2026 年 11 月"), "{key}: {body}");
        assert!(!body.contains("\\fonttbl"), "{key}: {body}");
        assert!(!body.contains("<w:p"), "{key}: {body}");
    }
    // The two files read by a tool carry its name; a `.docx` is read in the
    // process by the inbox reader, so it has no version row to explain.
    for key in ["folder:notes:bill.doc", "folder:notes:bill.rtf"] {
        let (extractor, version): (String, String) = conn.query_row(
            "select extractor, extractor_version from content_versions where doc_key = ?1",
            [key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(
            (extractor.as_str(), version.as_str()),
            ("textutil", "macos-1")
        );
    }
    Ok(())
}

/// A `.docx` that is not a zip is a skip with a reason, and nothing is stored.
#[test]
fn a_broken_docx_is_skipped_with_a_reason() -> Result<()> {
    let dir = temp_dir("broken-docx");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    std::fs::create_dir_all(&notes)?;
    std::fs::write(notes.join("letters.docx"), b"not a zip at all")?;

    let counts = index(&mut conn, &notes, template);
    assert_eq!(counts.new, 0, "{counts:?}");
    assert_eq!(
        counts.skipped.get("docx-unreadable"),
        Some(&1),
        "{counts:?}"
    );
    assert_eq!(
        count(
            &conn,
            "select count(*) from documents where source = 'folder:notes'"
        ),
        0
    );
    Ok(())
}

fn zip_of_members(members: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(&mut out));
        for (name, body) in members {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(body).unwrap();
        }
        writer.finish().unwrap();
    }
    out
}

/// An archive member goes through the same guards as every other format: a `./`
/// name lands under its own name, the same bytes are written once, and a member
/// over the cap is skipped with a reason instead of being dropped.
#[test]
fn an_archived_doc_and_rtf_go_through_the_same_caps() -> Result<()> {
    if !textutil::available() {
        eprintln!("no textutil here: the archive members are not measured on this machine");
        return Ok(());
    }
    let dir = temp_dir("archive");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let cfg = InboxConfig {
        path: dir.join("inbox"),
        max_file_bytes: 256 * 1024,
        max_files_per_archive: 200,
        max_archive_bytes: 8 * 1024 * 1024,
    };
    let mut big = fixture("note.doc");
    big.resize(300 * 1024, b' ');
    let archive = zip_of_members(&[
        ("./note.doc", fixture("note.doc")),
        ("note.rtf", fixture("note.rtf")),
        ("note.docx", fixture("note.docx")),
        ("note.doc", fixture("note.doc")),
        ("wide.doc", big),
    ]);

    let report = gc::inbox::ingest(
        &mut conn,
        &cfg,
        template,
        vec![gc::inbox::Upload {
            name: "bills.zip".to_string(),
            bytes: archive,
        }],
    )?;

    assert_eq!(report.files_written, 3, "{report:?}");
    assert_eq!(report.skipped_with(gc::inbox::DUPLICATE), 1, "{report:?}");
    assert_eq!(report.indexed, 3, "{report:?}");
    let reasons: Vec<&str> = report.skipped.iter().map(|(_, why)| why.as_str()).collect();
    assert!(
        reasons.iter().any(|why| why.starts_with("too big")),
        "the wide member: {report:?}"
    );
    assert_eq!(
        count(
            &conn,
            "select count(*) from documents where source = 'folder:inbox'"
        ),
        3
    );
    for pattern in ["%note%rtf%", "%note%docx%"] {
        let body: String = conn.query_row(
            &format!("select body from documents where doc_key like '{pattern}'"),
            [],
            |row| row.get(0),
        )?;
        assert!(body.contains("水费单"), "{pattern}: {body}");
    }
    Ok(())
}
