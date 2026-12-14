//! A folder source, offline: the formats and titles, the incremental skip, a
//! changed and a deleted file, what is skipped with a reason, the shrink guard,
//! and one embedding job per changed file. No test touches the network.

use anyhow::Result;
use gc::config::FolderSource;
use gc::folder::{self, Counts};
use gc::import;
use gc::phase0::embed::Template;
use rusqlite::{params, Connection};
use std::path::{Path, PathBuf};
use std::time::Duration;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gc-folder-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn open(db: &Path) -> (Connection, Template) {
    let (conn, template) = gc::xposts::open(db).unwrap();
    conn.execute_batch(import::SOURCE_FILES_SCHEMA).unwrap();
    (conn, template)
}

fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, text).unwrap();
}

fn source(dir: &Path) -> FolderSource {
    FolderSource {
        id: "notes".to_string(),
        path: dir.to_path_buf(),
        images: true,
        exclude: Vec::new(),
        include: Vec::new(),
    }
}

/// The same folder with the two new settings changed.
fn settings(dir: &Path, images: bool, exclude: &[&str]) -> FolderSource {
    FolderSource {
        id: "notes".to_string(),
        path: dir.to_path_buf(),
        images,
        exclude: exclude.iter().map(|pattern| pattern.to_string()).collect(),
        include: Vec::new(),
    }
}

/// The route a PDF with a text layer takes on this build.
fn pdf_route() -> &'static str {
    if cfg!(target_os = "macos") {
        gc::pdf::ROUTE_PDFKIT
    } else {
        gc::pdf::ROUTE_PDF_EXTRACT
    }
}

fn index(conn: &mut Connection, dir: &Path, template: Template) -> Counts {
    folder::index_folder(conn, &source(dir), template, false, false).unwrap()
}

fn rescan(conn: &mut Connection, dir: &Path, template: Template, allow_shrink: bool) -> Counts {
    folder::index_folder(conn, &source(dir), template, false, allow_shrink).unwrap()
}

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn documents(conn: &Connection) -> i64 {
    count(
        conn,
        "select count(*) from documents where source = 'folder:notes'",
    )
}

fn pending_jobs(conn: &Connection) -> i64 {
    count(
        conn,
        "select count(*) from jobs where status = 'pending' and kind = 'embed_document'",
    )
}

fn titles(conn: &Connection) -> Vec<String> {
    let mut stmt = conn
        .prepare("select title from documents where source = 'folder:notes' order by doc_key")
        .unwrap();
    stmt.query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn passages(conn: &Connection, doc_key: &str) -> Vec<String> {
    let mut stmt = conn
        .prepare("select body from passages where doc_key = ?1 order by ordinal")
        .unwrap();
    stmt.query_map(params![doc_key], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// What `gc jobs run` would do between two scans.
fn finish_jobs(conn: &Connection) {
    conn.execute("update jobs set status = 'done'", []).unwrap();
}

#[test]
fn two_markdown_files_and_one_html_file_index_with_the_right_titles() -> Result<()> {
    let dir = temp_dir("formats");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    write(
        &notes.join("alpha.md"),
        "# The Alpha Note\n\nAlpha body text.\n",
    );
    write(
        &notes.join("beta.txt"),
        "A plain text file with no heading.\n",
    );
    write(
        &notes.join("gamma.html"),
        "<html><head><title>Ignored</title></head><body><h1>Gamma</h1>\
         <p>Gamma <b>body</b> text.</p></body></html>",
    );

    let counts = index(&mut conn, &notes, template);
    assert_eq!(counts.files_seen, 3);
    assert_eq!(counts.new, 3);
    assert_eq!(counts.changed, 0);
    assert_eq!(documents(&conn), 3);
    assert_eq!(titles(&conn), vec!["The Alpha Note", "beta", "gamma"]);

    // The HTML file is stored as text, without its tags.
    let body: String = conn.query_row(
        "select body from documents where doc_key = 'folder:notes:gamma.html'",
        [],
        |row| row.get(0),
    )?;
    assert!(body.contains("Gamma"), "{body}");
    assert!(body.contains("body"), "{body}");
    assert!(!body.contains('<'), "{body}");
    assert_eq!(counts.jobs, 3, "one job per new file");
    Ok(())
}

#[test]
fn an_unchanged_rescan_reads_nothing_and_queues_no_job() -> Result<()> {
    let dir = temp_dir("unchanged");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    write(&notes.join("one.md"), "# One\n\nFirst file.\n");
    write(&notes.join("two.md"), "# Two\n\nSecond file.\n");
    index(&mut conn, &notes, template);
    finish_jobs(&conn);
    assert_eq!(pending_jobs(&conn), 0);

    // A file the scanner may stat but must not read.
    let sealed = notes.join("one.md");
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o000);
    std::fs::set_permissions(&sealed, mode)?;

    let counts = rescan(&mut conn, &notes, template, false);
    assert_eq!(counts.files_seen, 2);
    assert_eq!(counts.new, 0);
    assert_eq!(counts.changed, 0);
    assert_eq!(counts.unchanged, 2);
    assert_eq!(counts.passages, 0);
    assert_eq!(counts.jobs, 0);
    assert_eq!(pending_jobs(&conn), 0);

    let readable = std::os::unix::fs::PermissionsExt::from_mode(0o644);
    std::fs::set_permissions(&sealed, readable)?;
    Ok(())
}

#[test]
fn an_edited_file_replaces_its_passages_and_queues_one_job() -> Result<()> {
    let dir = temp_dir("edited");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    let path = notes.join("note.md");
    write(&path, "# Note\n\nOld text.\n");
    index(&mut conn, &notes, template);
    finish_jobs(&conn);
    let before = passages(&conn, "folder:notes:note.md");
    assert_eq!(before.len(), 1);

    // A new size and a new mtime, then new text.
    write(&path, "# Note\n\nNew text that replaced the old one.\n");
    let counts = rescan(&mut conn, &notes, template, false);
    assert_eq!(counts.changed, 1);
    assert_eq!(counts.new, 0);
    assert_eq!(counts.jobs, 1);
    assert_eq!(pending_jobs(&conn), 1);

    let after = passages(&conn, "folder:notes:note.md");
    assert!(
        after.iter().all(|text| text.contains("New text")),
        "{after:?}"
    );
    assert_eq!(
        after.len(),
        1,
        "the old passage row was replaced, not kept beside the new one"
    );
    assert_eq!(documents(&conn), 1);
    Ok(())
}

#[test]
fn a_deleted_file_is_removed_with_its_passages_and_job() -> Result<()> {
    let dir = temp_dir("deleted");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    write(&notes.join("keep.md"), "# Keep\n\nStays.\n");
    write(&notes.join("drop.md"), "# Drop\n\nGoes away.\n");
    write(&notes.join("third.md"), "# Third\n\nStays too.\n");
    index(&mut conn, &notes, template);
    finish_jobs(&conn);

    std::fs::remove_file(notes.join("drop.md"))?;
    let counts = rescan(&mut conn, &notes, template, false);
    assert_eq!(counts.deleted, 1);
    assert_eq!(documents(&conn), 2);
    assert_eq!(
        count(
            &conn,
            "select count(*) from passages where doc_key = 'folder:notes:drop.md'"
        ),
        0
    );
    // The fingerprint goes too, so a file put back is new again.
    assert_eq!(
        count(
            &conn,
            "select count(*) from source_files where path = 'folder:notes:drop.md'"
        ),
        0
    );
    Ok(())
}

#[test]
fn a_binary_file_a_big_file_and_a_hidden_folder_are_skipped_with_reasons() -> Result<()> {
    let dir = temp_dir("skips");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    write(&notes.join("good.md"), "# Good\n\nReadable.\n");
    std::fs::write(notes.join("blob.md"), b"text then a NUL\x00byte").unwrap();
    std::fs::write(notes.join("tool.exe"), b"MZ not a format we read").unwrap();
    std::fs::write(notes.join("pack.zip"), b"PK not a format we read").unwrap();
    std::fs::write(notes.join("cache.pyc"), b"not a format we read").unwrap();
    let big = "x".repeat(2 * 1024 * 1024 + 1);
    write(&notes.join("big.txt"), &big);
    write(&notes.join(".hidden.md"), "# Hidden\n\nNot read.\n");
    write(&notes.join(".secret/inside.md"), "# Inside\n\nNot read.\n");
    write(
        &notes.join("package/node_modules/dep/readme.md"),
        "# Dep\n\nNot read.\n",
    );
    std::os::unix::fs::symlink(notes.join("good.md"), notes.join("link.md"))?;

    let counts = index(&mut conn, &notes, template);
    assert_eq!(counts.new, 1, "only good.md is indexed");
    assert_eq!(documents(&conn), 1);
    assert_eq!(counts.skipped.get("binary"), Some(&1));
    assert_eq!(
        counts.skipped.get("over cap"),
        Some(&1),
        "2 MB is the text cap"
    );
    assert_eq!(counts.skipped.get("hidden file"), Some(&1));
    assert_eq!(counts.skipped.get("hidden folder"), Some(&1));
    assert_eq!(counts.skipped.get("build folder"), Some(&1));
    assert_eq!(counts.skipped.get("symlink"), Some(&1));
    assert_eq!(
        counts.ignored, 3,
        "the .exe, .zip and .pyc files are passed over without a reason"
    );
    assert!(
        !counts.skipped.contains_key("unsupported type"),
        "an extension off the list makes no skip reason: {:?}",
        counts.skipped
    );
    Ok(())
}

/// A path inside the fixture folder.
fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/folder")
        .join(name)
}

/// Copy a fixture into the folder under test.
fn place(notes: &Path, name: &str, as_name: &str) {
    std::fs::create_dir_all(notes).unwrap();
    std::fs::copy(fixture(name), notes.join(as_name)).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn an_image_with_text_is_read_by_ocr_and_titled_by_its_file_name() -> Result<()> {
    let dir = temp_dir("ocr");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    place(&notes, "one-word.png", "screenshot.png");

    let counts = index(&mut conn, &notes, template);
    assert_eq!(counts.new, 1);
    assert_eq!(counts.jobs, 1);
    assert_eq!(titles(&conn), vec!["screenshot"]);

    let body: String = conn.query_row(
        "select body from documents where doc_key = 'folder:notes:screenshot.png'",
        [],
        |row| row.get(0),
    )?;
    assert!(
        body.to_uppercase().contains("HELLO"),
        "the OCR text is the body: {body:?}"
    );

    let (extractor, version, quality): (String, String, String) = conn.query_row(
        "select extractor, extractor_version, quality from content_versions
         where doc_key = 'folder:notes:screenshot.png'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    assert_eq!(extractor, "apple-vision");
    assert!(!version.is_empty());
    assert_eq!(quality, "ocr");
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn an_image_with_no_text_is_skipped_not_stored() -> Result<()> {
    let dir = temp_dir("ocr-empty");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    place(&notes, "no-text.png", "blank.png");

    let counts = index(&mut conn, &notes, template);
    assert_eq!(counts.new, 0);
    assert_eq!(counts.jobs, 0);
    assert_eq!(documents(&conn), 0, "no empty document is stored");
    assert_eq!(counts.skipped.get("no-text-in-image"), Some(&1));
    Ok(())
}

/// A file that really has no text is remembered, and the next scan reuses that
/// row instead of reading the file again.
#[cfg(target_os = "macos")]
#[test]
fn a_no_text_image_is_remembered_and_not_read_again() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("no-text-cache");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    place(&notes, "no-text.png", "blank.png");

    let first = index(&mut conn, &notes, template);
    assert_eq!(first.skipped.get("no-text-in-image"), Some(&1));
    assert_eq!(
        count(
            &conn,
            "select count(*) from folder_skip_prints where reason = 'no-text-in-image'"
        ),
        1,
        "an image with no text is remembered"
    );

    // The file cannot be read now, and its size, mtime and inode did not change.
    // A scan that reuses the cache does not read it; one that re-reads it fails.
    let path = notes.join("blank.png");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000))?;
    let second = index(&mut conn, &notes, template);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
    assert_eq!(second.skipped.get("no-text-in-image"), Some(&1));
    assert_eq!(second.files_seen, 1);
    assert_eq!(second.new, 0);
    Ok(())
}

/// OCR that fails is a helper failure, not a file with no text: the next scan
/// reads the image again, and says the reason again.
#[cfg(target_os = "macos")]
#[test]
fn an_ocr_error_is_not_cached_and_is_tried_again() -> Result<()> {
    let dir = temp_dir("ocr-error");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    std::fs::create_dir_all(&notes)?;
    // A `.png` that no image reader can open.
    std::fs::write(notes.join("broken.png"), b"this is not an image")?;

    let first = index(&mut conn, &notes, template);
    assert_eq!(
        first.skipped.get("ocr-error"),
        Some(&1),
        "{:?}",
        first.skipped
    );
    assert_eq!(
        count(&conn, "select count(*) from folder_skip_prints"),
        0,
        "a helper failure must not be cached"
    );

    let second = index(&mut conn, &notes, template);
    assert_eq!(
        second.skipped.get("ocr-error"),
        Some(&1),
        "the second scan tries the file again: {:?}",
        second.skipped
    );
    assert_eq!(count(&conn, "select count(*) from folder_skip_prints"), 0);
    Ok(())
}

/// A PDF no reader can get text out of is a helper failure as well.
#[test]
fn a_pdf_unreadable_skip_is_not_cached_and_is_tried_again() -> Result<()> {
    let dir = temp_dir("pdf-retry");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    place(&notes, "scan.pdf", "scan.pdf");

    let first = index(&mut conn, &notes, template);
    assert_eq!(first.skipped.get("pdf-unreadable"), Some(&1));
    assert_eq!(
        count(&conn, "select count(*) from folder_skip_prints"),
        0,
        "a PDF the readers failed on must not be cached"
    );

    let second = index(&mut conn, &notes, template);
    assert_eq!(
        second.skipped.get("pdf-unreadable"),
        Some(&1),
        "the second scan tries the file again: {:?}",
        second.skipped
    );
    assert_eq!(count(&conn, "select count(*) from folder_skip_prints"), 0);
    Ok(())
}

#[test]
fn a_pdf_with_a_text_layer_is_read_page_by_page() -> Result<()> {
    let dir = temp_dir("pdf");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    place(&notes, "two-pages.pdf", "report.pdf");

    let counts = index(&mut conn, &notes, template);
    assert_eq!(counts.new, 1);
    assert_eq!(counts.jobs, 1);
    assert_eq!(titles(&conn), vec!["report"]);

    let body: String = conn.query_row(
        "select body from documents where doc_key = 'folder:notes:report.pdf'",
        [],
        |row| row.get(0),
    )?;
    assert!(body.contains("First page"), "{body:?}");
    assert!(body.contains("Second page"), "{body:?}");

    // macOS reads the text layer through PDFKit; a build without it falls back
    // to pdf-extract. Both name the route in the version row.
    let extractor: String = conn.query_row(
        "select extractor from content_versions where doc_key = 'folder:notes:report.pdf'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(extractor, pdf_route());
    Ok(())
}

#[test]
fn a_pdf_with_an_unknown_encoding_is_a_skip_not_a_crash() -> Result<()> {
    let dir = temp_dir("pdf-gbk");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    place(&notes, "gbk.pdf", "chinese.pdf");
    write(&notes.join("plain.md"), "# Plain\n\nStill indexed.\n");

    // pdf-extract panics on this font encoding. PDFKit reads it instead, and a
    // build without PDFKit counts it as pdf-unreadable. Either way the scan goes
    // on and the markdown file is indexed.
    let counts = index(&mut conn, &notes, template);
    if cfg!(target_os = "macos") {
        assert_eq!(counts.new, 2, "PDFKit reads the GBK file");
        assert_eq!(documents(&conn), 2);
        let body: String = conn.query_row(
            "select body from documents where doc_key = 'folder:notes:chinese.pdf'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(body.trim(), "test", "{body:?}");
    } else {
        assert_eq!(counts.new, 1, "the markdown file is still indexed");
        assert_eq!(documents(&conn), 1);
        assert_eq!(counts.skipped.get("pdf-unreadable"), Some(&1));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn a_pdf_version_row_names_the_route_and_the_page_counts() -> Result<()> {
    let dir = temp_dir("pdf-version");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    // Page one has a text layer, page two is a picture: one document, two routes.
    place(&notes, "mixed.pdf", "mixed.pdf");

    let counts = index(&mut conn, &notes, template);
    assert_eq!(counts.new, 1);
    let body: String = conn.query_row(
        "select body from documents where doc_key = 'folder:notes:mixed.pdf'",
        [],
        |row| row.get(0),
    )?;
    assert!(body.contains("First page"), "{body:?}");
    assert!(body.to_uppercase().contains("HELL"), "{body:?}");

    let (extractor, quality, pages, ocr_pages): (String, String, i64, i64) = conn.query_row(
        "select extractor, quality, pages, ocr_pages from content_versions
         where doc_key = 'folder:notes:mixed.pdf'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    assert_eq!(extractor, gc::pdf::ROUTE_PDFKIT);
    assert_eq!(quality, "text");
    assert_eq!(pages, 2);
    assert_eq!(ocr_pages, 1, "the picture page came from OCR");
    Ok(())
}

#[test]
fn a_pdf_page_with_nothing_readable_is_pdf_unreadable() -> Result<()> {
    let dir = temp_dir("pdf-scan");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    // A page of one blue rectangle: no text layer, and nothing for Vision.
    place(&notes, "scan.pdf", "scan.pdf");

    let counts = index(&mut conn, &notes, template);
    assert_eq!(counts.new, 0);
    assert_eq!(documents(&conn), 0);
    assert_eq!(counts.skipped.get("pdf-unreadable"), Some(&1));
    Ok(())
}

#[test]
fn an_image_over_the_media_cap_is_skipped() -> Result<()> {
    let dir = temp_dir("media-cap");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    std::fs::create_dir_all(&notes)?;
    // A sparse file of 26 MB: the size decides before anything is read.
    let file = std::fs::File::create(notes.join("huge.png"))?;
    file.set_len(26 * 1024 * 1024)?;

    let counts = index(&mut conn, &notes, template);
    assert_eq!(counts.skipped.get("over cap"), Some(&1));
    assert_eq!(documents(&conn), 0);
    Ok(())
}

#[test]
fn a_half_empty_folder_deletes_nothing_without_allow_shrink() -> Result<()> {
    let dir = temp_dir("shrink");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    for name in ["a", "b", "c", "d"] {
        write(
            &notes.join(format!("{name}.md")),
            &format!("# {name}\n\nText.\n"),
        );
    }
    index(&mut conn, &notes, template);
    assert_eq!(documents(&conn), 4);

    // Three of the four files vanish: a folder that is now half empty.
    for name in ["b", "c", "d"] {
        std::fs::remove_file(notes.join(format!("{name}.md")))?;
    }
    let counts = rescan(&mut conn, &notes, template, false);
    assert_eq!(counts.deleted, 0, "the guard held the deletions back");
    assert_eq!(counts.shrunk, Some((1, 4)));
    assert_eq!(documents(&conn), 4);

    let counts = rescan(&mut conn, &notes, template, true);
    assert_eq!(counts.deleted, 3);
    assert_eq!(documents(&conn), 1);
    Ok(())
}

#[test]
fn a_dry_run_writes_nothing() -> Result<()> {
    let dir = temp_dir("dry");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    write(&notes.join("note.md"), "# Note\n\nBody.\n");
    let counts = folder::index_folder(&mut conn, &source(&notes), template, true, false).unwrap();
    assert_eq!(counts.new, 1);
    assert_eq!(counts.passages, 1);
    assert_eq!(counts.jobs, 1);
    assert_eq!(documents(&conn), 0);
    assert_eq!(
        count(&conn, "select count(*) from source_files"),
        0,
        "a dry run stores no fingerprint"
    );
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn a_picture_is_indexed_and_other_files_are_ignored() -> Result<()> {
    let dir = temp_dir("whitelist");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    place(&notes, "one-word.png", "hello.png");
    std::fs::write(notes.join("setup.exe"), b"MZ binary").unwrap();
    std::fs::write(notes.join("photos.zip"), b"PK archive").unwrap();
    std::fs::write(notes.join("module.pyc"), b"byte code").unwrap();

    let counts = index(&mut conn, &notes, template);
    assert_eq!(counts.files_seen, 1, "only the picture is seen");
    assert_eq!(counts.new, 1, "the picture is indexed");
    assert_eq!(counts.jobs, 1);
    assert_eq!(counts.ignored, 3, "one number for the other three");
    assert_eq!(
        counts.skipped_total(),
        0,
        "an extension off the list is not a skip: {:?}",
        counts.skipped
    );
    assert_eq!(titles(&conn), vec!["hello"]);
    Ok(())
}

#[test]
fn a_gitignore_keeps_a_subfolder_out_and_counts_its_files() -> Result<()> {
    let dir = temp_dir("gitignore");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    write(&notes.join("kept.md"), "# Kept\n\nReadable.\n");
    write(&notes.join("drafts/one.md"), "# One\n\nNot read.\n");
    write(&notes.join("drafts/two.md"), "# Two\n\nNot read.\n");
    write(&notes.join(".gitignore"), "drafts/\n");

    let counts = index(&mut conn, &notes, template);
    assert_eq!(counts.files_seen, 1, "only kept.md is a candidate");
    assert_eq!(documents(&conn), 1);
    assert_eq!(
        counts.ignored, 2,
        "the two drafts are one number, with no reason"
    );
    assert_eq!(
        counts.skipped_total(),
        0,
        "a gitignore rule makes no reason"
    );
    Ok(())
}

#[test]
fn a_negation_rule_keeps_the_file_in() -> Result<()> {
    let dir = temp_dir("negation");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    write(&notes.join("a.md"), "# A\n\nReadable.\n");
    write(&notes.join("keep.md"), "# Keep\n\nReadable too.\n");
    write(&notes.join(".gitignore"), "*.md\n!keep.md\n");

    let counts = index(&mut conn, &notes, template);
    assert_eq!(counts.files_seen, 1);
    assert_eq!(titles(&conn), vec!["Keep"]);
    Ok(())
}

#[test]
fn a_nested_gitignore_applies_in_its_own_folder() -> Result<()> {
    let dir = temp_dir("nested");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    write(&notes.join("top.md"), "# Top\n\nReadable.\n");
    write(&notes.join("sub/keep.md"), "# Sub keep\n\nReadable.\n");
    write(&notes.join("sub/drop.md"), "# Sub drop\n\nNot read.\n");
    write(&notes.join("sub/.gitignore"), "drop.md\n");

    let counts = index(&mut conn, &notes, template);
    assert_eq!(counts.files_seen, 2);
    let mut found = titles(&conn);
    found.sort();
    assert_eq!(found, vec!["Sub keep", "Top"]);
    Ok(())
}

#[test]
fn a_file_that_becomes_ignored_is_deleted_with_its_passages() -> Result<()> {
    let dir = temp_dir("newly-ignored");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    write(&notes.join("a.md"), "# A\n\nReadable.\n");
    write(&notes.join("b.md"), "# B\n\nReadable.\n");
    write(&notes.join("c.md"), "# C\n\nReadable.\n");
    write(&notes.join("d.md"), "# D\n\nReadable.\n");
    index(&mut conn, &notes, template);
    assert_eq!(documents(&conn), 4);
    finish_jobs(&conn);

    write(&notes.join(".gitignore"), "b.md\n");
    let counts = rescan(&mut conn, &notes, template, false);
    assert_eq!(counts.deleted, 1, "the ignored file leaves the index");
    assert_eq!(documents(&conn), 3);
    assert_eq!(
        count(
            &conn,
            "select count(*) from passages where doc_key = 'folder:notes:b.md'"
        ),
        0,
        "its passages go with it"
    );
    assert_eq!(
        count(
            &conn,
            "select count(*) from source_files where path = 'folder:notes:b.md'"
        ),
        0,
        "and so does its fingerprint"
    );
    Ok(())
}

#[test]
fn the_shrink_guard_still_protects_a_gitignore_that_removes_most_files() -> Result<()> {
    let dir = temp_dir("ignore-shrink");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    for name in ["a", "b", "c", "d"] {
        write(
            &notes.join(format!("{name}.md")),
            &format!("# {name}\n\nReadable.\n"),
        );
    }
    index(&mut conn, &notes, template);
    assert_eq!(documents(&conn), 4);

    // A rule that ignores everything: the folder now holds no indexed file.
    write(&notes.join(".gitignore"), "*.md\n");
    let counts = rescan(&mut conn, &notes, template, false);
    assert_eq!(counts.deleted, 0, "the guard held the deletions back");
    assert_eq!(counts.shrunk, Some((0, 4)));
    assert_eq!(documents(&conn), 4);

    let counts = rescan(&mut conn, &notes, template, true);
    assert_eq!(counts.deleted, 4);
    assert_eq!(documents(&conn), 0);
    Ok(())
}

#[test]
fn a_folder_with_no_gitignore_still_skips_build_and_hidden_folders() -> Result<()> {
    let dir = temp_dir("no-gitignore");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    write(&notes.join("note.md"), "# Note\n\nReadable.\n");
    write(
        &notes.join("node_modules/pkg/readme.md"),
        "# Pkg\n\nNot read.\n",
    );
    write(
        &notes.join("target/debug/note.md"),
        "# Built\n\nNot read.\n",
    );
    write(&notes.join(".cache/note.md"), "# Hidden\n\nNot read.\n");

    let counts = index(&mut conn, &notes, template);
    assert_eq!(counts.files_seen, 1);
    assert_eq!(counts.skipped.get("build folder"), Some(&2));
    assert_eq!(counts.skipped.get("hidden folder"), Some(&1));
    assert_eq!(documents(&conn), 1);
    Ok(())
}

#[test]
fn a_missing_folder_is_a_loud_error() {
    let dir = temp_dir("missing");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let absent = dir.join("not-there");
    let error = folder::index_folder(&mut conn, &source(&absent), template, false, false)
        .unwrap_err()
        .to_string();
    assert!(error.contains("is not a directory"), "{error}");
}

#[test]
fn stats_reports_each_subfolder_with_its_counts_and_skip_reasons() -> Result<()> {
    let dir = temp_dir("stats");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    write(&notes.join("keep/a.md"), "# A\n\nReadable.\n");
    write(&notes.join("keep/b.md"), "# B\n\nReadable.\n");
    std::fs::write(notes.join("keep/blob.txt"), b"text\0binary").unwrap();
    write(&notes.join("scans/c.md"), "# C\n\nReadable.\n");
    write(
        &notes.join("scans/.cache/hidden.md"),
        "# Hidden\n\nNot read.\n",
    );
    place(&notes, "two-pages.pdf", "scans/report.pdf");

    let counts = index(&mut conn, &notes, template);
    assert_eq!(counts.files_seen, 5);

    let found = folder::stats(&conn, "notes", 2)?;
    assert_eq!(found.id, "notes");
    assert!(found.scanned_at.is_some(), "the last scan is recorded");
    assert_eq!(found.files_seen, Some(5));

    let keep = found
        .rows
        .iter()
        .find(|row| row.subfolder == "keep")
        .expect("a row for keep");
    assert_eq!(keep.documents, 2);
    assert_eq!(keep.text, 2);
    assert_eq!(keep.images, 0);
    assert_eq!(keep.passages, 2);
    assert_eq!(keep.skipped.get("binary"), Some(&1));

    let scans = found
        .rows
        .iter()
        .find(|row| row.subfolder == "scans")
        .expect("a row for scans");
    assert_eq!(scans.documents, 2);
    assert_eq!(scans.text, 1);
    assert_eq!(scans.pdfs, 1);
    assert_eq!(
        scans.passages, 2,
        "one from the note, one from the PDF body"
    );
    assert_eq!(scans.skipped.get("hidden folder"), Some(&1));

    // One part of the path names the subfolder instead.
    let shallow = folder::stats(&conn, "notes", 1)?;
    assert_eq!(shallow.rows.len(), 2);
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn images_off_leaves_the_pictures_alone_and_removes_their_documents_on_a_real_run() -> Result<()> {
    let dir = temp_dir("images-off");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    write(&notes.join("note.md"), "# Note\n\nReadable.\n");
    place(&notes, "one-word.png", "scan.png");

    let counts = folder::index_folder(&mut conn, &source(&notes), template, false, false)?;
    assert_eq!(counts.new, 2);
    assert_eq!(documents(&conn), 2);

    // The dry run counts the picture document that would go, and writes nothing.
    let dry = folder::index_folder(
        &mut conn,
        &settings(&notes, false, &[]),
        template,
        true,
        false,
    )?;
    assert_eq!(
        dry.deleted, 1,
        "the picture document is counted before it goes"
    );
    assert_eq!(dry.new, 0);
    assert_eq!(documents(&conn), 2, "a dry run writes nothing");

    let counts = folder::index_folder(
        &mut conn,
        &settings(&notes, false, &[]),
        template,
        false,
        false,
    )?;
    assert_eq!(counts.files_seen, 1, "the picture is not seen at all");
    assert_eq!(counts.deleted, 1);
    assert_eq!(documents(&conn), 1, "only the text file is left");
    assert_eq!(titles(&conn), vec!["Note"]);
    assert_eq!(
        counts.skipped_total(),
        0,
        "an image is passed over like an unknown extension: {:?}",
        counts.skipped
    );
    assert_eq!(
        count(
            &conn,
            "select count(*) from source_files where path = 'folder:notes:scan.png'"
        ),
        0,
        "the fingerprint of the picture goes with it"
    );
    Ok(())
}

#[test]
fn an_exclude_glob_keeps_the_subtree_out_and_deletes_what_it_held() -> Result<()> {
    let dir = temp_dir("exclude");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    write(&notes.join("keep.md"), "# Keep\n\nReadable.\n");
    write(&notes.join("text/three.md"), "# Three\n\nReadable.\n");
    write(&notes.join("photos/one.md"), "# One\n\nNot read.\n");
    write(&notes.join("photos/two.md"), "# Two\n\nNot read.\n");

    let counts = index(&mut conn, &notes, template);
    assert_eq!(counts.files_seen, 4);
    assert_eq!(documents(&conn), 4);

    let counts = folder::index_folder(
        &mut conn,
        &settings(&notes, true, &["photos/**"]),
        template,
        false,
        false,
    )?;
    assert_eq!(
        counts.files_seen, 2,
        "only the files outside photos are seen"
    );
    assert_eq!(
        counts.skipped_total(),
        0,
        "an excluded path makes no skip reason: {:?}",
        counts.skipped
    );
    assert_eq!(counts.ignored, 0, "and it is not counted as ignored either");
    assert_eq!(counts.deleted, 2, "the subtree leaves the index");
    assert_eq!(documents(&conn), 2);
    assert_eq!(
        count(
            &conn,
            "select count(*) from source_files where path like 'folder:notes:photos/%'"
        ),
        0
    );
    let mut left = titles(&conn);
    left.sort();
    assert_eq!(left, vec!["Keep", "Three"]);
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn turning_images_off_still_obeys_the_shrink_guard() -> Result<()> {
    let dir = temp_dir("images-off-shrink");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    write(&notes.join("note.md"), "# Note\n\nReadable.\n");
    for name in ["one", "two", "three"] {
        place(&notes, "one-word.png", &format!("{name}.png"));
    }
    let counts = folder::index_folder(&mut conn, &source(&notes), template, false, false)?;
    assert_eq!(counts.new, 4);
    assert_eq!(documents(&conn), 4);

    // Three of the four documents would go at once: the guard holds them back.
    let counts = folder::index_folder(
        &mut conn,
        &settings(&notes, false, &[]),
        template,
        false,
        false,
    )?;
    assert_eq!(counts.deleted, 0, "the guard held the deletions back");
    assert_eq!(counts.shrunk, Some((1, 4)));
    assert_eq!(documents(&conn), 4);

    let counts = folder::index_folder(
        &mut conn,
        &settings(&notes, false, &[]),
        template,
        false,
        true,
    )?;
    assert_eq!(counts.deleted, 3);
    assert_eq!(documents(&conn), 1);
    Ok(())
}

#[test]
fn a_refresh_reads_a_file_whose_size_and_mtime_did_not_change() -> Result<()> {
    let dir = temp_dir("refresh");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    write(&notes.join("note.md"), "# Note\n\nReadable.\n");
    index(&mut conn, &notes, template);

    // An older reader stored weaker text for the same bytes on disk.
    conn.execute(
        "update documents set body = 'stale' where doc_key = 'folder:notes:note.md'",
        [],
    )?;
    conn.execute(
        "delete from content_versions where doc_key = 'folder:notes:note.md'",
        [],
    )?;

    let plain = folder::index_folder(&mut conn, &source(&notes), template, false, false)?;
    assert_eq!(plain.unchanged, 1, "size and mtime say unchanged");
    let counts = folder::index_folder_with(
        &mut conn,
        &source(&notes),
        template,
        folder::Scan {
            refresh: true,
            ..folder::Scan::default()
        },
    )?;
    assert_eq!(counts.changed, 1, "a refresh reads the file again");
    let body: String = conn.query_row(
        "select body from documents where doc_key = 'folder:notes:note.md'",
        [],
        |row| row.get(0),
    )?;
    assert!(body.contains("Readable"), "{body:?}");
    Ok(())
}

#[test]
fn a_file_that_gives_no_text_is_not_read_again_until_it_changes() -> Result<()> {
    let dir = temp_dir("skip-cache");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    // A NUL byte is a `binary` skip: the file is read, gives no text, and makes
    // no document.
    let one = notes.join("one.txt");
    let two = notes.join("two.txt");
    write(&one, "a\u{0}b\n");
    write(&two, "c\u{0}d\n");
    let counts = index(&mut conn, &notes, template);
    assert_eq!(counts.skipped.get("binary"), Some(&2));
    assert_eq!(documents(&conn), 0);
    assert_eq!(
        count(
            &conn,
            "select count(*) from folder_skip_prints where source = 'folder:notes'"
        ),
        2,
        "what the read found is kept, or the next scan reads it again"
    );

    // The bytes change but the size and the mtime stay: the file is not read
    // again, so the reason it gave the first time is the reason it gives now.
    let modified = std::fs::metadata(&one)?.modified()?;
    std::fs::write(&one, "# A\n")?;
    std::fs::File::options()
        .write(true)
        .open(&one)?
        .set_modified(modified)?;
    let counts = index(&mut conn, &notes, template);
    assert_eq!(counts.new, 0, "a file that did not change is not read");
    // Both are still `binary` skips: `one.txt` now holds text, and it would be
    // a document if the scan had read it.
    assert_eq!(counts.skipped.get("binary"), Some(&2));
    assert_eq!(documents(&conn), 0);

    // A changed mtime is a changed file: it is read again, and a file that now
    // holds text is indexed.
    let modified = std::fs::metadata(&two)?.modified()?;
    std::fs::write(&two, "# B\n")?;
    std::fs::File::options()
        .write(true)
        .open(&two)?
        .set_modified(modified + Duration::from_secs(10))?;
    let counts = index(&mut conn, &notes, template);
    assert_eq!(counts.new, 1);
    assert_eq!(documents(&conn), 1);
    assert_eq!(titles(&conn), vec!["B".to_string()]);
    assert_eq!(
        count(
            &conn,
            "select count(*) from folder_skip_prints where source = 'folder:notes'"
        ),
        1,
        "the file that now gives text keeps no skip row"
    );

    // `--refresh` reads every file again, whatever the cache says.
    let counts = folder::index_folder_with(
        &mut conn,
        &source(&notes),
        template,
        folder::Scan {
            refresh: true,
            ..folder::Scan::default()
        },
    )?;
    assert_eq!(counts.new, 1);
    assert_eq!(documents(&conn), 2);
    Ok(())
}

#[test]
fn a_path_filter_reads_one_file_and_touches_nothing_else() -> Result<()> {
    let dir = temp_dir("path-filter");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    write(&notes.join("a.md"), "# A\n\nFirst.\n");
    write(&notes.join("sub/b.md"), "# B\n\nSecond.\n");
    write(&notes.join("c.md"), "# C\n\nThird.\n");
    index(&mut conn, &notes, template);
    assert_eq!(documents(&conn), 3);
    let before = count(&conn, "select count(*) from passages");

    // c.md leaves the folder, but the narrowed scan never looks at it.
    std::fs::remove_file(notes.join("c.md"))?;
    let counts = folder::index_folder_with(
        &mut conn,
        &source(&notes),
        template,
        folder::Scan {
            refresh: true,
            paths: vec!["sub/b.md".to_string()],
            ..folder::Scan::default()
        },
    )?;
    assert_eq!(counts.files_seen, 1, "only the named file is read");
    assert_eq!(counts.deleted, 0, "a file it did not read is not deleted");
    let seen: i64 = conn.query_row(
        "select files_seen from folder_scans where source = 'folder:notes'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(seen, 3, "the record of the last full scan is kept");
    assert_eq!(documents(&conn), 3);
    assert_eq!(
        count(&conn, "select count(*) from passages"),
        before,
        "the other documents keep their passages"
    );

    // A path that matches no file is a clear error, not an empty run.
    let error = folder::index_folder_with(
        &mut conn,
        &source(&notes),
        template,
        folder::Scan {
            paths: vec!["nope.md".to_string()],
            ..folder::Scan::default()
        },
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("nope.md"), "{error}");
    Ok(())
}

#[test]
fn a_refresh_of_unchanged_text_queues_no_job() -> Result<()> {
    let dir = temp_dir("refresh-same");
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let notes = dir.join("notes");
    write(&notes.join("note.md"), "# Note\n\nReadable.\n");
    index(&mut conn, &notes, template);
    let before: String = conn.query_row("select group_concat(id) from passages", [], |row| {
        row.get(0)
    })?;

    let counts = folder::index_folder_with(
        &mut conn,
        &source(&notes),
        template,
        folder::Scan {
            refresh: true,
            ..folder::Scan::default()
        },
    )?;

    assert_eq!(counts.unchanged, 1, "the text came back the same");
    assert_eq!(counts.changed, 0);
    assert_eq!(counts.jobs, 0, "no embedding job for unchanged text");
    let after: String = conn.query_row("select group_concat(id) from passages", [], |row| {
        row.get(0)
    })?;
    assert_eq!(
        after, before,
        "the passages and their vectors are not replaced"
    );
    Ok(())
}

/// A folder with an `include` list is a whitelist: a path that is not named is
/// never read, so a folder added tomorrow cannot slip in.
#[test]
fn an_include_list_keeps_only_the_paths_it_names() {
    let dir = temp_dir("include");
    write(
        &dir.join("keep/a.md"),
        "# Kept\n\nA paragraph about the tide.",
    );
    write(&dir.join("keep/deep/b.md"), "# Deep\n\nAnother paragraph.");
    write(&dir.join("drop/c.md"), "# Dropped\n\nNot named, not read.");
    write(
        &dir.join("added later/d.md"),
        "# Added later\n\nThis folder is not on the list.",
    );
    write(
        &dir.join("one file.md"),
        "# One\n\nThe loose file that is named.",
    );
    write(
        &dir.join("two file.md"),
        "# Two\n\nThe loose file that is not.",
    );

    let (mut conn, template) = open(&dir.join("phase0.db"));
    let mut folder = source(&dir);
    folder.include = vec!["keep".to_string(), "one *.md".to_string()];
    folder::index_folder(&mut conn, &folder, template, false, false).unwrap();

    assert_eq!(titles(&conn), vec!["Kept", "Deep", "One"]);
}
