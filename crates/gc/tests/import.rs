//! Incremental import for the export-based sources: the fingerprint skip, the
//! per-note diff, the queued jobs, and the notes that left the export. No test
//! touches the network.

use gc::import::{self, Kind, Outcome};
use gc::phase0::embed::Template;
use rusqlite::{params, Connection};
use std::path::{Path, PathBuf};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gc-import-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A JEX archive with one item per note: title line, body, then the fields.
fn write_jex(path: &Path, notes: &[(&str, &str, &str)]) {
    let file = std::fs::File::create(path).unwrap();
    let mut builder = tar::Builder::new(file);
    for (id, title, body) in notes {
        let text = format!(
            "{title}\n{body}\n\nid: {id}\ntype_: 1\nmarkup_language: 1\n\
             created_time: 2026-01-01T00:00:00Z\nupdated_time: 2026-01-02T00:00:00Z\n"
        );
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(0);
        builder
            .append_data(&mut header, format!("{id}.md"), text.as_bytes())
            .unwrap();
    }
    builder.finish().unwrap();
}

/// Standard base64, so a test can write a picture into a note.
fn base64(bytes: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn write_vesper(path: &Path, articles: &[(i64, &str, &str)]) {
    let articles: Vec<serde_json::Value> = articles
        .iter()
        .map(|(id, title, content)| {
            serde_json::json!({
                "id": id,
                "feedId": 1,
                "guid": format!("g{id}"),
                "title": title,
                "link": format!("https://example.com/{id}"),
                "content": content,
                "snippet": "",
                "isoDate": "2026-01-01T00:00:00Z"
            })
        })
        .collect();
    let backup = serde_json::json!({ "version": 1, "feeds": [], "articles": articles });
    std::fs::write(path, serde_json::to_string(&backup).unwrap()).unwrap();
}

fn open(db: &Path) -> (Connection, Template) {
    let (conn, template) = gc::xposts::open(db).unwrap();
    conn.execute_batch(import::SOURCE_FILES_SCHEMA).unwrap();
    (conn, template)
}

/// The caps a test uses unless it sets its own: the documented defaults.
fn caps(max_images_per_note: usize, max_text_per_image: usize) -> gc::config::OcrConfig {
    gc::config::OcrConfig {
        max_image_bytes: gc::config::DEFAULT_MAX_IMAGE_BYTES,
        max_images_per_note,
        max_text_per_image,
        defaults: Vec::new(),
    }
}

/// A plain import: no force, no shrink allowance, no dry run.
fn run(conn: &mut Connection, kind: Kind, path: &Path, template: Template) -> Outcome {
    run_with(conn, kind, path, template, &caps(50, 20_000))
}

fn run_with(
    conn: &mut Connection,
    kind: Kind,
    path: &Path,
    template: Template,
    caps: &gc::config::OcrConfig,
) -> Outcome {
    import::import_file(conn, kind, path, template, false, false, false, None, caps).unwrap()
}

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn documents(conn: &Connection) -> i64 {
    count(conn, "select count(*) from documents")
}

fn jobs(conn: &Connection) -> i64 {
    count(conn, "select count(*) from jobs")
}

fn pending_jobs(conn: &Connection) -> i64 {
    count(conn, "select count(*) from jobs where status = 'pending'")
}

fn vectors(conn: &Connection) -> i64 {
    count(conn, "select count(*) from passage_vec")
}

/// What `gc jobs run` would do between two imports.
fn finish_jobs(conn: &Connection) {
    conn.execute("update jobs set status = 'done'", []).unwrap();
}

fn passage_ids(conn: &Connection, doc_key: &str) -> Vec<i64> {
    let mut stmt = conn
        .prepare("select id from passages where doc_key = ?1 order by ordinal")
        .unwrap();
    stmt.query_map(params![doc_key], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn body_of(conn: &Connection, doc_key: &str) -> String {
    conn.query_row(
        "select body from documents where doc_key = ?1",
        params![doc_key],
        |row| row.get(0),
    )
    .unwrap()
}

fn deleted_keys(outcome: &Outcome) -> Vec<String> {
    match outcome {
        Outcome::Imported { deleted, .. } => deleted.iter().map(|(key, _)| key.clone()).collect(),
        Outcome::Skipped { .. } => Vec::new(),
    }
}

const NOTES: &[(&str, &str, &str)] = &[
    ("n1", "First note", "The first body."),
    ("n2", "Second note", "The second body."),
    ("n3", "Third note", "The third body."),
];

#[test]
fn a_second_import_of_the_same_file_is_skipped() {
    let dir = temp_dir("skip");
    let jex = dir.join("export.jex");
    write_jex(&jex, NOTES);
    let (mut conn, template) = open(&dir.join("phase0.db"));

    let first = run(&mut conn, Kind::Joplin, &jex, template);
    assert_eq!(
        first,
        Outcome::Imported {
            scanned: 3,
            new: 3,
            changed: 0,
            unchanged: 0,
            deleted: Vec::new(),
            jobs: 3,
            queued: 0,
            dry_run: false,
            shrunk: None,
            caps: gc::notes::Tally::default(),
        }
    );
    assert_eq!(documents(&conn), 3);
    assert_eq!(jobs(&conn), 3);

    let second = run(&mut conn, Kind::Joplin, &jex, template);
    assert!(matches!(second, Outcome::Skipped { .. }), "{second:?}");
    assert_eq!(documents(&conn), 3);
    assert_eq!(jobs(&conn), 3, "a skipped file must queue nothing");
}

#[test]
fn one_changed_note_updates_only_that_note() {
    let dir = temp_dir("changed");
    let jex = dir.join("export.jex");
    write_jex(&jex, NOTES);
    let (mut conn, template) = open(&dir.join("phase0.db"));
    run(&mut conn, Kind::Joplin, &jex, template);
    finish_jobs(&conn);

    let before: Vec<Vec<i64>> = ["joplin:n1", "joplin:n2", "joplin:n3"]
        .iter()
        .map(|key| passage_ids(&conn, key))
        .collect();

    let edited = [
        ("n1", "First note", "The first body."),
        ("n2", "Second note", "The second body, now longer."),
        ("n3", "Third note", "The third body."),
    ];
    write_jex(&jex, &edited);
    let outcome = run(&mut conn, Kind::Joplin, &jex, template);
    assert_eq!(
        outcome,
        Outcome::Imported {
            scanned: 3,
            new: 0,
            changed: 1,
            unchanged: 2,
            deleted: Vec::new(),
            jobs: 1,
            queued: 0,
            dry_run: false,
            shrunk: None,
            caps: gc::notes::Tally::default(),
        }
    );
    assert_eq!(documents(&conn), 3);
    assert_eq!(jobs(&conn), 4, "one more job, for the changed note");
    assert_eq!(pending_jobs(&conn), 1);

    assert_eq!(body_of(&conn, "joplin:n2"), "The second body, now longer.");
    assert_eq!(
        passage_ids(&conn, "joplin:n1"),
        before[0],
        "an unchanged note keeps its passages"
    );
    assert_eq!(passage_ids(&conn, "joplin:n3"), before[2]);
    assert_ne!(
        passage_ids(&conn, "joplin:n2"),
        before[1],
        "the changed note gets new passages"
    );
}

#[test]
fn a_new_note_is_added() {
    let dir = temp_dir("new");
    let jex = dir.join("export.jex");
    write_jex(&jex, NOTES);
    let (mut conn, template) = open(&dir.join("phase0.db"));
    run(&mut conn, Kind::Joplin, &jex, template);
    finish_jobs(&conn);

    let mut grown = NOTES.to_vec();
    grown.push(("n4", "Fourth note", "A new body."));
    write_jex(&jex, &grown);
    let outcome = run(&mut conn, Kind::Joplin, &jex, template);
    assert_eq!(
        outcome,
        Outcome::Imported {
            scanned: 4,
            new: 1,
            changed: 0,
            unchanged: 3,
            deleted: Vec::new(),
            jobs: 1,
            queued: 0,
            dry_run: false,
            shrunk: None,
            caps: gc::notes::Tally::default(),
        }
    );
    assert_eq!(documents(&conn), 4);
    assert_eq!(body_of(&conn, "joplin:n4"), "A new body.");
    assert_eq!(jobs(&conn), 4);
    assert_eq!(pending_jobs(&conn), 1);
}

#[test]
fn force_imports_the_same_file_again() {
    let dir = temp_dir("force");
    let jex = dir.join("export.jex");
    write_jex(&jex, NOTES);
    let (mut conn, template) = open(&dir.join("phase0.db"));
    run(&mut conn, Kind::Joplin, &jex, template);
    assert!(matches!(
        run(&mut conn, Kind::Joplin, &jex, template),
        Outcome::Skipped { .. }
    ));

    let outcome = import::import_file(
        &mut conn,
        Kind::Joplin,
        &jex,
        template,
        true,
        false,
        false,
        None,
        &Default::default(),
    )
    .unwrap();
    assert_eq!(
        outcome,
        Outcome::Imported {
            scanned: 3,
            new: 0,
            changed: 0,
            unchanged: 3,
            deleted: Vec::new(),
            jobs: 0,
            queued: 0,
            dry_run: false,
            shrunk: None,
            caps: gc::notes::Tally::default(),
        },
        "--force reads the file but still writes nothing new"
    );
    assert_eq!(documents(&conn), 3);
}

#[test]
fn a_changed_vesper_article_queues_one_job() {
    let dir = temp_dir("vesper");
    let json = dir.join("backup.json");
    write_vesper(
        &json,
        &[
            (1, "Aurora", "<p>Solar wind and the magnetosphere.</p>"),
            (2, "Tides", "<p>The moon and the sea.</p>"),
        ],
    );
    let (mut conn, template) = open(&dir.join("phase0.db"));
    let first = run(&mut conn, Kind::Vesper, &json, template);
    assert_eq!(
        first,
        Outcome::Imported {
            scanned: 2,
            new: 2,
            changed: 0,
            unchanged: 0,
            deleted: Vec::new(),
            jobs: 2,
            queued: 0,
            dry_run: false,
            shrunk: None,
            caps: gc::notes::Tally::default(),
        }
    );
    assert_eq!(
        body_of(&conn, "vesper:1"),
        "Solar wind and the magnetosphere."
    );
    finish_jobs(&conn);

    write_vesper(
        &json,
        &[
            (
                1,
                "Aurora",
                "<p>Solar wind, the magnetosphere and the aurora.</p>",
            ),
            (2, "Tides", "<p>The moon and the sea.</p>"),
        ],
    );
    let second = run(&mut conn, Kind::Vesper, &json, template);
    assert_eq!(
        second,
        Outcome::Imported {
            scanned: 2,
            new: 0,
            changed: 1,
            unchanged: 1,
            deleted: Vec::new(),
            jobs: 1,
            queued: 0,
            dry_run: false,
            shrunk: None,
            caps: gc::notes::Tally::default(),
        }
    );
    assert_eq!(jobs(&conn), 3);
    assert_eq!(pending_jobs(&conn), 1);
    assert_eq!(
        body_of(&conn, "vesper:1"),
        "Solar wind, the magnetosphere and the aurora."
    );
}

#[test]
fn a_note_removed_from_the_export_is_deleted() {
    let dir = temp_dir("deleted");
    let jex = dir.join("export.jex");
    write_jex(&jex, NOTES);
    let (mut conn, template) = open(&dir.join("phase0.db"));
    run(&mut conn, Kind::Joplin, &jex, template);
    finish_jobs(&conn);

    // Stand in for the worker: give the second note's passages a vector.
    let blob = gc::vec::vector_blob(&vec![0.0f32; template.dim()]);
    let doomed = passage_ids(&conn, "joplin:n2");
    for id in &doomed {
        conn.execute(
            "insert into passage_vec (rowid, embedding) values (?1, ?2)",
            params![id, blob],
        )
        .unwrap();
    }
    assert_eq!(vectors(&conn) as usize, doomed.len());

    write_jex(&jex, &[NOTES[0], NOTES[2]]);
    let outcome = run(&mut conn, Kind::Joplin, &jex, template);
    assert_eq!(deleted_keys(&outcome), vec!["joplin:n2".to_string()]);
    assert_eq!(
        outcome,
        Outcome::Imported {
            scanned: 2,
            new: 0,
            changed: 0,
            unchanged: 2,
            deleted: vec![("joplin:n2".to_string(), "Second note".to_string())],
            jobs: 0,
            queued: 0,
            dry_run: false,
            shrunk: None,
            caps: gc::notes::Tally::default(),
        }
    );

    assert_eq!(documents(&conn), 2);
    assert_eq!(
        count(
            &conn,
            "select count(*) from documents where doc_key = 'joplin:n2'"
        ),
        0
    );
    assert!(passage_ids(&conn, "joplin:n2").is_empty());
    assert_eq!(
        count(
            &conn,
            "select count(*) from passages where doc_key = 'joplin:n2'"
        ),
        0
    );
    assert_eq!(
        count(
            &conn,
            "select count(*) from passages_fts where passages_fts match 'second'"
        ),
        0,
        "the passage FTS rows are gone"
    );
    assert_eq!(vectors(&conn), 0, "the deleted note's vectors are gone");
    assert_eq!(body_of(&conn, "joplin:n1"), "The first body.");
    assert_eq!(body_of(&conn, "joplin:n3"), "The third body.");
}

#[test]
fn a_truncated_export_deletes_nothing() {
    let dir = temp_dir("truncated");
    let jex = dir.join("export.jex");
    write_jex(&jex, NOTES);
    let (mut conn, template) = open(&dir.join("phase0.db"));
    run(&mut conn, Kind::Joplin, &jex, template);
    finish_jobs(&conn);

    write_jex(&jex, &[NOTES[0]]);
    let outcome = run(&mut conn, Kind::Joplin, &jex, template);
    assert_eq!(
        outcome,
        Outcome::Imported {
            scanned: 1,
            new: 0,
            changed: 0,
            unchanged: 1,
            deleted: Vec::new(),
            jobs: 0,
            queued: 0,
            dry_run: false,
            shrunk: Some((1, 3)),
            caps: gc::notes::Tally::default(),
        },
        "1 note against 3 stored is less than half, so nothing is deleted"
    );
    assert_eq!(documents(&conn), 3);
    assert_eq!(body_of(&conn, "joplin:n2"), "The second body.");
    assert_eq!(body_of(&conn, "joplin:n3"), "The third body.");
}

#[test]
fn allow_shrink_deletes_the_missing_notes() {
    let dir = temp_dir("shrink");
    let jex = dir.join("export.jex");
    write_jex(&jex, NOTES);
    let (mut conn, template) = open(&dir.join("phase0.db"));
    run(&mut conn, Kind::Joplin, &jex, template);
    finish_jobs(&conn);

    write_jex(&jex, &[NOTES[0]]);
    let outcome = import::import_file(
        &mut conn,
        Kind::Joplin,
        &jex,
        template,
        false,
        true,
        false,
        None,
        &Default::default(),
    )
    .unwrap();
    assert_eq!(
        deleted_keys(&outcome),
        vec!["joplin:n2".to_string(), "joplin:n3".to_string()]
    );
    assert_eq!(documents(&conn), 1);
    assert_eq!(body_of(&conn, "joplin:n1"), "The first body.");
}

#[test]
fn dry_run_lists_the_notes_and_writes_nothing() {
    let dir = temp_dir("dry");
    let jex = dir.join("export.jex");
    write_jex(&jex, NOTES);
    let (mut conn, template) = open(&dir.join("phase0.db"));
    run(&mut conn, Kind::Joplin, &jex, template);
    finish_jobs(&conn);

    let stored_digest: String = conn
        .query_row("select digest from source_files", [], |row| row.get(0))
        .unwrap();

    write_jex(&jex, &[NOTES[0], NOTES[2]]);
    let outcome = import::import_file(
        &mut conn,
        Kind::Joplin,
        &jex,
        template,
        false,
        false,
        true,
        None,
        &Default::default(),
    )
    .unwrap();
    assert_eq!(
        outcome,
        Outcome::Imported {
            scanned: 2,
            new: 0,
            changed: 0,
            unchanged: 2,
            deleted: vec![("joplin:n2".to_string(), "Second note".to_string())],
            jobs: 0,
            queued: 0,
            dry_run: true,
            shrunk: None,
            caps: gc::notes::Tally::default(),
        }
    );
    assert_eq!(documents(&conn), 3, "a dry run deletes nothing");
    let after_digest: String = conn
        .query_row("select digest from source_files", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        after_digest, stored_digest,
        "a dry run stores no fingerprint, so the next real run still sees the change"
    );

    // The real run then does the deletion.
    let real = run(&mut conn, Kind::Joplin, &jex, template);
    assert_eq!(deleted_keys(&real), vec!["joplin:n2".to_string()]);
    assert_eq!(documents(&conn), 2);
}

#[test]
fn a_deleted_note_pending_job_is_removed() {
    let dir = temp_dir("job");
    let jex = dir.join("export.jex");
    write_jex(&jex, NOTES);
    let (mut conn, template) = open(&dir.join("phase0.db"));
    run(&mut conn, Kind::Joplin, &jex, template);
    assert_eq!(pending_jobs(&conn), 3);

    write_jex(&jex, &[NOTES[0], NOTES[2]]);
    run(&mut conn, Kind::Joplin, &jex, template);
    assert_eq!(pending_jobs(&conn), 2, "the deleted note's job is gone");
    assert_eq!(
        count(
            &conn,
            "select count(*) from jobs where json_extract(payload, '$.doc_key') = 'joplin:n2'"
        ),
        0
    );
    assert_eq!(jobs(&conn), 2, "no job is queued for a deleted note");
}

#[test]
fn a_note_with_an_inline_image_keeps_no_image_bytes() {
    let dir = temp_dir("inline-image");
    let jex = dir.join("export.jex");
    let body = "Pasted screenshot\n\n\
                ![shot](data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAGAAAABgCAYAAADimHc4AAAA)\
                \n\nThe rest of the note.";
    write_jex(&jex, &[("img1", "Note with an image", body)]);
    let (mut conn, template) = open(&dir.join("phase0.db"));

    run(&mut conn, Kind::Joplin, &jex, template);

    let stored = body_of(&conn, "joplin:img1");
    assert!(!stored.contains("data:image"), "{stored}");
    assert!(!stored.contains("iVBORw0KGgo"), "{stored}");
    assert!(stored.contains("The rest of the note."), "{stored}");
    assert_eq!(
        count(
            &conn,
            "select count(*) from passages \
             where body like '%data:image%' or body like '%iVBORw0KGgo%'"
        ),
        0
    );
}

#[test]
fn a_note_of_only_links_and_images_makes_no_passages() {
    let dir = temp_dir("links-only");
    let jex = dir.join("export.jex");
    let body = "[Home](/home)\n\n[Explore](/explore)\n\n\
                ![](data:image/png;base64,AAAA)\n\n![](https://example.com/picture.png)";
    write_jex(&jex, &[("links", "Saved page menu", body)]);
    let (mut conn, template) = open(&dir.join("phase0.db"));

    run(&mut conn, Kind::Joplin, &jex, template);

    assert_eq!(body_of(&conn, "joplin:links"), "");
    assert_eq!(
        count(
            &conn,
            "select count(*) from passages where doc_key = 'joplin:links'"
        ),
        0
    );
    assert_eq!(pending_jobs(&conn), 0, "an empty body queues nothing");
}

#[cfg(target_os = "macos")]
#[test]
fn a_picture_in_a_note_gets_its_text_into_a_passage() {
    let dir = temp_dir("note-image");
    let jex = dir.join("export.jex");
    let png = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/folder/one-word.png"
    ))
    .unwrap();
    let body = format!(
        "Screenshot of the form\n\n![](data:image/png;base64,{})\n\nThe end of the note.",
        base64(&png)
    );
    write_jex(&jex, &[("shot", "A screenshot", &body)]);
    let (mut conn, template) = open(&dir.join("phase0.db"));

    run(&mut conn, Kind::Joplin, &jex, template);

    let stored = body_of(&conn, "joplin:shot");
    assert!(stored.contains("[image text]"), "{stored}");
    assert!(stored.to_uppercase().contains("HELLO"), "{stored}");
    assert!(stored.contains("The end of the note."), "{stored}");
    let in_passage = count(
        &conn,
        "select count(*) from passages where doc_key = 'joplin:shot' \
         and upper(body) like '%HELLO%'",
    );
    assert!(in_passage > 0, "the text must reach a passage");
    let version: (String, String, Option<i64>) = conn
        .query_row(
            "select extractor, quality, ocr_pages from content_versions where doc_key = ?1",
            params!["joplin:shot"],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(version, ("apple-vision".into(), "ocr".into(), Some(1)));
}

#[test]
fn an_attachment_the_archive_no_longer_has_does_not_fail_the_import() {
    let dir = temp_dir("missing-image");
    let jex = dir.join("export.jex");
    let body = "A picture that left the archive\n\n\
                ![cv](:/0123456789abcdef0123456789abcdef)\n\nThe note text stays.";
    write_jex(&jex, &[("gone", "A note with a lost picture", body)]);
    let (mut conn, template) = open(&dir.join("phase0.db"));

    run(&mut conn, Kind::Joplin, &jex, template);

    let stored = body_of(&conn, "joplin:gone");
    assert!(stored.contains("The note text stays."), "{stored}");
    assert!(
        stored.contains(":/0123456789abcdef0123456789abcdef"),
        "{stored}"
    );
    assert!(
        !stored.contains("[image text]"),
        "no text for a lost picture"
    );
    assert!(
        count(
            &conn,
            "select count(*) from passages where doc_key = 'joplin:gone'"
        ) > 0
    );
}

#[cfg(target_os = "macos")]
#[test]
fn a_note_with_more_pictures_than_the_cap_reports_the_skip() {
    let dir = temp_dir("image-cap");
    let jex = dir.join("export.jex");
    let png = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/folder/one-word.png"
    ))
    .unwrap();
    let picture = format!("![](data:image/png;base64,{})", base64(&png));
    let body = format!("Scrapbook\n\n{picture}\n\n{picture}\n\n{picture}\n\nEnd.");
    write_jex(&jex, &[("many", "A scrapbook", &body)]);
    let (mut conn, template) = open(&dir.join("phase0.db"));

    let outcome = run_with(&mut conn, Kind::Joplin, &jex, template, &caps(2, 20_000));

    match outcome {
        Outcome::Imported { caps: hit, .. } => {
            assert_eq!(hit.over_pictures, 1, "the third picture is over the cap");
            assert_eq!(hit.over_bytes, 0);
            assert_eq!(hit.text_cut, 0);
            // The three pictures are the same bytes, so the store already has
            // the third one's text, and that text is kept rather than lost.
            assert_eq!(hit.read, 3);
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
    let stored = body_of(&conn, "joplin:many");
    assert_eq!(stored.matches("[image text]").count(), 3, "{stored}");
}

#[cfg(target_os = "macos")]
#[test]
fn a_picture_text_longer_than_the_cap_keeps_the_cap_and_reports_it() {
    let dir = temp_dir("image-text-cap");
    let jex = dir.join("export.jex");
    let png = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/folder/one-word.png"
    ))
    .unwrap();
    let body = format!(
        "A long screenshot\n\n![](data:image/png;base64,{})\n\nEnd.",
        base64(&png)
    );
    write_jex(&jex, &[("long", "A long screenshot", &body)]);
    let (mut conn, template) = open(&dir.join("phase0.db"));

    let outcome = run_with(&mut conn, Kind::Joplin, &jex, template, &caps(50, 2));

    match outcome {
        Outcome::Imported { caps: hit, .. } => {
            assert_eq!(hit.text_cut, 1, "the text hit the cap");
            assert_eq!(hit.over_pictures, 0);
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
    let stored = body_of(&conn, "joplin:long");
    assert!(stored.contains("[image text] HE"), "{stored}");
    assert!(
        !stored.to_uppercase().contains("HELLO"),
        "the cap keeps only its worth: {stored}"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn the_ocr_rows_of_a_deleted_note_go_with_it() {
    let dir = temp_dir("ocr-rows-gone");
    let jex = dir.join("export.jex");
    let png = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/folder/one-word.png"
    ))
    .unwrap();
    let body = format!(
        "Screenshot\n\n![](data:image/png;base64,{})\n\nEnd.",
        base64(&png)
    );
    write_jex(&jex, &[("gone", "A note that goes", &body)]);
    let (mut conn, template) = open(&dir.join("phase0.db"));
    run(&mut conn, Kind::Joplin, &jex, template);

    let store = gc::ocr::store::open(&dir.join("images.db")).unwrap();
    assert_eq!(gc::ocr::store::count(&store).unwrap(), 1);
    drop(store);

    write_jex(&jex, &[("kept", "A note that stays", "Plain text.")]);
    run(&mut conn, Kind::Joplin, &jex, template);

    let store = gc::ocr::store::open(&dir.join("images.db")).unwrap();
    assert_eq!(
        gc::ocr::store::count(&store).unwrap(),
        0,
        "the deleted note's OCR rows are gone"
    );
}

#[test]
fn a_note_that_lost_its_picture_text_keeps_the_text_it_had() {
    let dir = temp_dir("kept-picture-text");
    let jex = dir.join("export.jex");
    let body = "Saved text.\n\n![cv](:/0123456789abcdef0123456789abcdef)\n\nEnd.";
    write_jex(&jex, &[("lost", "A CV", body)]);
    let (mut conn, template) = open(&dir.join("phase0.db"));
    // What an earlier import stored: the same note, with the picture's text.
    conn.execute(
        "insert into documents (doc_key, source, external_id, title, body, markup,
            text_bytes, chars, han_chars, is_empty, is_bookmark, source_url, parent_id,
            created, updated)
         VALUES ('joplin:lost', 'joplin-lite', 'lost', 'A CV', ?1, 'markdown', 1, 1, 0, 0, 0,
            NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z')",
        params![
            "Saved text.\n\n![cv](:/0123456789abcdef0123456789abcdef)\n\n\
                 [image text] 杜喜秀 简历\n\nEnd."
        ],
    )
    .unwrap();

    let outcome = run(&mut conn, Kind::Joplin, &jex, template);

    match outcome {
        Outcome::Imported { changed, .. } => assert_eq!(changed, 0, "the text stays"),
        other => panic!("unexpected outcome: {other:?}"),
    }
    let stored = body_of(&conn, "joplin:lost");
    assert!(stored.contains("[image text] 杜喜秀 简历"), "{stored}");
}

#[test]
fn a_plain_note_body_is_stored_as_written() {
    let dir = temp_dir("plain");
    let jex = dir.join("export.jex");
    let body = "Routine condition report\n\n\
                Address of premises 243 Example Road\n\nBathroom 23/08/2026";
    write_jex(&jex, &[("plain", "Condition report", body)]);
    let (mut conn, template) = open(&dir.join("phase0.db"));

    run(&mut conn, Kind::Joplin, &jex, template);

    assert_eq!(body_of(&conn, "joplin:plain"), body);
}
