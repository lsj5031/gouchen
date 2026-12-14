//! The bookmark rule and the bookmark queue: which notes are bookmarks, which
//! links they record, and which of those links already point at an indexed
//! page. No test touches the network.

use gc::bookmarks;
use gc::import::{self, Kind};
use gc::phase0::embed::Template;
use rusqlite::{params, Connection};
use std::path::{Path, PathBuf};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gc-bookmarks-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// One note: id, title, body, the saved `source_url` if any.
struct Note<'a> {
    id: &'a str,
    title: &'a str,
    body: &'a str,
    source_url: Option<&'a str>,
}

fn write_jex(path: &Path, notes: &[Note<'_>]) {
    let file = std::fs::File::create(path).unwrap();
    let mut builder = tar::Builder::new(file);
    for note in notes {
        let mut text = format!(
            "{}\n{}\n\nid: {}\ntype_: 1\nmarkup_language: 1\n\
             created_time: 2026-01-01T00:00:00Z\nupdated_time: 2026-01-02T00:00:00Z\n",
            note.title, note.body, note.id
        );
        if let Some(url) = note.source_url {
            text.push_str(&format!("source_url: {url}\n"));
        }
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(0);
        builder
            .append_data(&mut header, format!("{}.md", note.id), text.as_bytes())
            .unwrap();
    }
    builder.finish().unwrap();
}

fn open(dir: &Path) -> (Connection, Template) {
    let (conn, template) = gc::xposts::open(&dir.join("phase0.db")).unwrap();
    conn.execute_batch(import::SOURCE_FILES_SCHEMA).unwrap();
    (conn, template)
}

fn reimport(conn: &mut Connection, jex: &Path, template: Template) {
    import::import_file(
        conn,
        Kind::Joplin,
        jex,
        template,
        true,
        false,
        false,
        None,
        &Default::default(),
    )
    .unwrap();
}

fn is_bookmark(conn: &Connection, doc_key: &str) -> i64 {
    conn.query_row(
        "select is_bookmark from documents where doc_key = ?1",
        params![doc_key],
        |row| row.get(0),
    )
    .unwrap()
}

fn links(conn: &Connection, doc_key: &str) -> Vec<(String, Option<String>, String)> {
    let mut stmt = conn
        .prepare("select url, label, host from item_links where doc_key = ?1 order by url")
        .unwrap();
    stmt.query_map(params![doc_key], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

/// An article the RSS source already indexed.
fn insert_article(conn: &Connection, doc_key: &str, url: &str, body: &str) {
    conn.execute(
        "insert into documents (doc_key, source, external_id, title, body, markup,
            text_bytes, chars, han_chars, is_empty, is_bookmark, source_url,
            parent_id, created, updated)
         values (?1, 'rss', ?1, 'An indexed article', ?2, 'html-stripped',
            ?3, ?3, 0, 0, 0, ?4, null, null, null)",
        params![doc_key, body, body.len() as i64, url],
    )
    .unwrap();
}

#[test]
fn a_link_only_note_is_a_bookmark() {
    let dir = temp_dir("link");
    let jex = dir.join("export.jex");
    write_jex(
        &jex,
        &[Note {
            id: "n1",
            title: "Saved page",
            body: "[Aurora notes](https://example.com/aurora)",
            source_url: None,
        }],
    );
    let (mut conn, template) = open(&dir);
    reimport(&mut conn, &jex, template);

    assert_eq!(is_bookmark(&conn, "joplin:n1"), 1);
    assert_eq!(
        links(&conn, "joplin:n1"),
        vec![(
            "https://example.com/aurora".to_string(),
            Some("Aurora notes".to_string()),
            "example.com".to_string()
        )]
    );
}

#[test]
fn a_prose_note_keeps_its_link_but_is_not_a_bookmark() {
    let dir = temp_dir("prose");
    let jex = dir.join("export.jex");
    write_jex(
        &jex,
        &[Note {
            id: "n1",
            title: "Reading list",
            body: "I read [this](https://example.com/aurora) yesterday and liked it.",
            source_url: None,
        }],
    );
    let (mut conn, template) = open(&dir);
    reimport(&mut conn, &jex, template);

    assert_eq!(
        is_bookmark(&conn, "joplin:n1"),
        0,
        "prose with a link in it is a citation, not a bookmark"
    );
    assert_eq!(
        links(&conn, "joplin:n1")
            .into_iter()
            .map(|(url, _, _)| url)
            .collect::<Vec<_>>(),
        vec!["https://example.com/aurora".to_string()],
        "the destination is still recorded, so a later step can queue it"
    );
}

#[test]
fn an_empty_body_with_a_saved_url_is_a_bookmark() {
    let dir = temp_dir("saved");
    let jex = dir.join("export.jex");
    write_jex(
        &jex,
        &[Note {
            id: "n1",
            title: "Clipped",
            body: "",
            source_url: Some("https://example.com/clipped"),
        }],
    );
    let (mut conn, template) = open(&dir);
    reimport(&mut conn, &jex, template);

    assert_eq!(is_bookmark(&conn, "joplin:n1"), 1);
    assert_eq!(
        links(&conn, "joplin:n1"),
        vec![(
            "https://example.com/clipped".to_string(),
            None,
            "example.com".to_string()
        )]
    );
}

#[test]
fn html_and_bare_links_are_recorded() {
    let dir = temp_dir("shapes");
    let jex = dir.join("export.jex");
    write_jex(
        &jex,
        &[Note {
            id: "n1",
            title: "Two links",
            body: "<a href=\"https://example.com/a\">Label A</a>\n- https://example.com/b",
            source_url: None,
        }],
    );
    let (mut conn, template) = open(&dir);
    reimport(&mut conn, &jex, template);

    assert_eq!(is_bookmark(&conn, "joplin:n1"), 1);
    assert_eq!(
        links(&conn, "joplin:n1"),
        vec![
            (
                "https://example.com/a".to_string(),
                Some("Label A".to_string()),
                "example.com".to_string()
            ),
            (
                "https://example.com/b".to_string(),
                None,
                "example.com".to_string()
            ),
        ]
    );
}

#[test]
fn a_bookmark_resolves_to_an_indexed_article() {
    let dir = temp_dir("resolve");
    let jex = dir.join("export.jex");
    write_jex(
        &jex,
        &[
            Note {
                id: "n1",
                title: "Saved aurora",
                body: "[Aurora](https://example.com/aurora#top)",
                source_url: None,
            },
            Note {
                id: "n2",
                title: "Saved unknown",
                body: "[Unknown](https://example.com/unknown)",
                source_url: None,
            },
        ],
    );
    let (mut conn, template) = open(&dir);
    insert_article(
        &conn,
        "rss:aurora",
        "https://example.com/aurora/",
        "Solar wind and the magnetosphere.",
    );
    reimport(&mut conn, &jex, template);

    let entries = bookmarks::entries(&conn, false, 50).unwrap();
    let aurora = entries
        .iter()
        .find(|entry| entry.note_title == "Saved aurora")
        .unwrap();
    assert_eq!(aurora.url, "https://example.com/aurora#top");
    assert_eq!(aurora.host, "example.com");
    assert_eq!(aurora.label.as_deref(), Some("Aurora"));
    assert_eq!(
        aurora.resolved.as_deref(),
        Some("rss:aurora"),
        "a trailing slash and a fragment do not stop the match"
    );
    let unknown = entries
        .iter()
        .find(|entry| entry.note_title == "Saved unknown")
        .unwrap();
    assert_eq!(unknown.resolved, None);

    let counts = bookmarks::counts(&conn).unwrap();
    assert_eq!(counts.bookmarks, 2);
    assert_eq!(counts.resolved, 1);
    assert_eq!(counts.unresolved, 1);
}

#[test]
fn unresolved_only_hides_resolved_bookmarks() {
    let dir = temp_dir("unresolved");
    let jex = dir.join("export.jex");
    write_jex(
        &jex,
        &[
            Note {
                id: "n1",
                title: "Saved aurora",
                body: "https://example.com/aurora",
                source_url: None,
            },
            Note {
                id: "n2",
                title: "Saved unknown",
                body: "https://example.com/unknown",
                source_url: None,
            },
        ],
    );
    let (mut conn, template) = open(&dir);
    insert_article(&conn, "rss:aurora", "https://example.com/aurora", "Text.");
    reimport(&mut conn, &jex, template);

    let all = bookmarks::entries(&conn, false, 50).unwrap();
    assert_eq!(all.len(), 2);
    let unresolved = bookmarks::entries(&conn, true, 50).unwrap();
    assert_eq!(unresolved.len(), 1);
    assert_eq!(unresolved[0].note_title, "Saved unknown");
    assert_eq!(
        bookmarks::entries(&conn, false, 1).unwrap().len(),
        1,
        "the limit caps the list"
    );
}

#[test]
fn a_citation_does_not_merge_the_note_into_the_article() {
    let dir = temp_dir("cluster");
    let jex = dir.join("export.jex");
    write_jex(
        &jex,
        &[Note {
            id: "n1",
            title: "Saved aurora",
            body: "[Aurora](https://example.com/aurora)",
            source_url: None,
        }],
    );
    let (mut conn, template) = open(&dir);
    insert_article(&conn, "rss:aurora", "https://example.com/aurora", "Text.");
    reimport(&mut conn, &jex, template);

    // The cluster key is the trimmed source URL; a note with no URL is its own
    // cluster, so the citation never puts the note and the article together.
    let note_url: Option<String> = conn
        .query_row(
            "select source_url from documents where doc_key = 'joplin:n1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        note_url, None,
        "the bookmark link stays in item_links; it does not become the note's source_url"
    );
    let article_cluster: String = conn
        .query_row(
            "select rtrim(trim(source_url), '/') from documents where doc_key = 'rss:aurora'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(article_cluster, "https://example.com/aurora");
    assert_eq!(
        conn.query_row(
            "select count(*) from documents where doc_key = 'joplin:n1'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1,
        "the note stays searchable as its own document"
    );
}

#[test]
fn a_removed_note_loses_its_links() {
    let dir = temp_dir("gone");
    let jex = dir.join("export.jex");
    write_jex(
        &jex,
        &[
            Note {
                id: "n1",
                title: "Saved aurora",
                body: "https://example.com/aurora",
                source_url: None,
            },
            Note {
                id: "n2",
                title: "Saved unknown",
                body: "https://example.com/unknown",
                source_url: None,
            },
        ],
    );
    let (mut conn, template) = open(&dir);
    import::import_file(
        &mut conn,
        Kind::Joplin,
        &jex,
        template,
        false,
        false,
        false,
        None,
        &Default::default(),
    )
    .unwrap();
    assert_eq!(links(&conn, "joplin:n2").len(), 1);

    write_jex(
        &jex,
        &[Note {
            id: "n1",
            title: "Saved aurora",
            body: "https://example.com/aurora",
            source_url: None,
        }],
    );
    import::import_file(
        &mut conn,
        Kind::Joplin,
        &jex,
        template,
        false,
        false,
        false,
        None,
        &Default::default(),
    )
    .unwrap();
    assert_eq!(
        conn.query_row(
            "select count(*) from item_links where doc_key = 'joplin:n2'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(bookmarks::counts(&conn).unwrap().bookmarks, 1);
}

#[test]
fn a_read_refreshes_the_bookmark_flag_of_an_unchanged_note() {
    let dir = temp_dir("refresh");
    let jex = dir.join("export.jex");
    write_jex(
        &jex,
        &[Note {
            id: "n1",
            title: "Saved aurora",
            body: "https://example.com/aurora",
            source_url: None,
        }],
    );
    let (mut conn, template) = open(&dir);
    reimport(&mut conn, &jex, template);
    assert_eq!(is_bookmark(&conn, "joplin:n1"), 1);

    // An index built before the rule, or a note that was edited by hand.
    conn.execute("update documents set is_bookmark = 0", [])
        .unwrap();
    conn.execute("delete from item_links", []).unwrap();

    reimport(&mut conn, &jex, template);
    assert_eq!(is_bookmark(&conn, "joplin:n1"), 1);
    assert_eq!(links(&conn, "joplin:n1").len(), 1);
}
