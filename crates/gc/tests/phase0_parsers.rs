use gc::phase0::{jex, text, vesper};
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

#[test]
fn jex_keeps_notes_and_counts_every_skip() {
    let scan = jex::scan(&fixture("tiny.jex")).expect("scan fixture");

    assert!(scan.clean, "fixture archive should parse cleanly");
    assert_eq!(scan.notes.len(), 3, "three notes expected");

    assert_eq!(scan.skips.notebooks, 1);
    assert_eq!(scan.skips.tags, 1);
    assert_eq!(scan.skips.note_tags, 1);
    assert_eq!(scan.skips.resources, 1);
    assert_eq!(scan.skips.resource_files, 1);
    assert_eq!(scan.skips.directories, 2);
    assert_eq!(scan.skips.encrypted, 1);
    assert_eq!(scan.skips.conflict, 1);
    assert_eq!(scan.skips.malformed, 0);

    let zh = scan
        .notes
        .iter()
        .find(|n| n.id == "note-zh")
        .expect("note-zh");
    assert_eq!(zh.title, "第一个笔记", "first body line is the title");
    assert_eq!(zh.body, "极光由太阳风形成。");

    let html = scan
        .notes
        .iter()
        .find(|n| n.id == "note-html")
        .expect("note-html");
    assert_eq!(html.markup_language, 2);
    assert!(!html.body.contains('<'), "html note should lose its tags");
    assert!(html.body.contains("世界"));

    let bookmark = scan
        .notes
        .iter()
        .find(|n| n.id == "note-bookmark")
        .expect("note-bookmark");
    assert_eq!(
        bookmark.source_url.as_deref(),
        Some("https://example.com/a")
    );
    assert!(text::is_bookmark(&bookmark.body));
    assert_eq!(text::urls(&bookmark.body).len(), 2);
}

#[test]
fn vesper_fixture_repairs_lone_surrogates() {
    let (backup, repairs) = vesper::load(&fixture("tiny-vesper.json")).expect("load fixture");

    assert_eq!(backup.feeds.len(), 1);
    assert_eq!(backup.articles.len(), 2);
    assert_eq!(repairs, 1, "one truncated emoji escape should be repaired");
    assert!(backup.articles[0].title.starts_with("Aurora"));
    assert_eq!(backup.articles[0].read, 1);
    assert_eq!(backup.articles[1].starred, 1);
}

#[test]
fn text_helpers_agree_on_plain_prose() {
    let (han, chars) = text::counts("极光 aurora");
    assert_eq!((han, chars), (2, 8));
    assert!(!text::is_bookmark(
        "A sentence with https://example.com inside."
    ));
    assert!(text::is_bookmark("[label](https://example.com/x)"));
    assert_eq!(text::strip_html("<p>a <b>b</b></p>"), "a  b");
}
