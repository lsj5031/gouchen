//! A machine with no `textutil`: `.doc` and `.rtf` are skipped with a reason,
//! never indexed with no text and never dropped in silence.
//!
//! `GC_TEXTUTIL` names the tool. A path that is not a file means the tool is not
//! on this machine, so this binary points it at nothing. The file is its own
//! test binary because the tool is looked for once per process.

use anyhow::Result;
use gc::folder::{self, Counts};
use gc::import;
use rusqlite::Connection;
use std::path::{Path, PathBuf};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gc-office-off-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn without_the_tool_a_doc_and_an_rtf_are_skipped_with_a_reason() -> Result<()> {
    std::env::set_var("GC_TEXTUTIL", "/nonexistent/gc-textutil");
    assert!(
        !gc::textutil::available(),
        "the tool must be gone for this test"
    );

    let dir = temp_dir("skip");
    let (mut conn, template) = gc::xposts::open(&dir.join("phase0.db"))?;
    conn.execute_batch(import::SOURCE_FILES_SCHEMA)?;
    let notes = dir.join("notes");
    std::fs::create_dir_all(&notes)?;
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/office");
    std::fs::copy(fixtures.join("note.doc"), notes.join("bill.doc"))?;
    std::fs::copy(fixtures.join("note.rtf"), notes.join("bill.rtf"))?;
    // A `.docx` needs no tool: it is read in the process, whatever else is here.
    std::fs::copy(fixtures.join("note.docx"), notes.join("letter.docx"))?;

    let folder = gc::config::FolderSource {
        id: "notes".to_string(),
        path: notes.clone(),
        images: true,
        exclude: Vec::new(),
        include: Vec::new(),
    };
    let counts: Counts = folder::index_folder(&mut conn, &folder, template, false, false)?;

    assert_eq!(
        counts.skipped.get("no textutil"),
        Some(&2),
        "both files carry the reason: {counts:?}"
    );
    assert_eq!(counts.new, 1, "only the `.docx` is indexed: {counts:?}");
    let documents: Vec<String> = {
        let mut stmt = conn.prepare(
            "select doc_key from documents where source = 'folder:notes' order by doc_key",
        )?;
        let found = stmt
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        found
    };
    assert_eq!(documents, vec!["folder:notes:letter.docx".to_string()]);
    let mut stmt = conn.prepare("select path, reason from folder_skips order by path")?;
    let kept: Vec<(String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    assert_eq!(
        kept,
        vec![
            ("bill.doc".to_string(), "no textutil".to_string()),
            ("bill.rtf".to_string(), "no textutil".to_string())
        ]
    );
    Ok(())
}

/// The same for an upload: the reply says the file was skipped and why, and no
/// document is written for it.
#[test]
fn an_uploaded_doc_without_the_tool_is_named_in_the_reply() -> Result<()> {
    std::env::set_var("GC_TEXTUTIL", "/nonexistent/gc-textutil");
    assert!(!gc::textutil::available());

    let dir = temp_dir("upload");
    let (mut conn, template) = gc::xposts::open(&dir.join("phase0.db"))?;
    let cfg = gc::config::InboxConfig {
        path: dir.join("inbox"),
        max_file_bytes: 1024 * 1024,
        max_files_per_archive: 200,
        max_archive_bytes: 8 * 1024 * 1024,
    };
    let bytes = std::fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/office/note.rtf"),
    )?;
    let report = gc::inbox::ingest(
        &mut conn,
        &cfg,
        template,
        vec![gc::inbox::Upload {
            name: "bill.rtf".to_string(),
            bytes,
        }],
    )?;
    assert_eq!(report.files_written, 0, "{report:?}");
    assert_eq!(report.indexed, 0, "{report:?}");
    assert_eq!(
        report.skipped,
        vec![("bill.rtf".to_string(), "no textutil".to_string())]
    );
    let conn: &Connection = &conn;
    let documents: i64 = conn.query_row("select count(*) from documents", [], |row| row.get(0))?;
    assert_eq!(documents, 0);
    Ok(())
}
