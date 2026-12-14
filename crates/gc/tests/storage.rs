//! Proves the storage layer works before any feature code: bundled SQLite with
//! FTS5 (trigram), WAL, and sqlite-vec `vec0` virtual tables.

use rusqlite::{Connection, Result as SqlResult};
use std::path::{Path, PathBuf};

/// A throwaway directory holding one `corpus.db`.
struct TempDb {
    dir: PathBuf,
}

impl TempDb {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("gc-storage-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self { dir }
    }

    fn path(&self) -> PathBuf {
        self.dir.join("corpus.db")
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn open_wal(path: &Path) -> SqlResult<Connection> {
    let conn = Connection::open(path)?;
    let mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
    assert_eq!(mode.to_lowercase(), "wal", "WAL was not enabled");
    Ok(conn)
}

fn f32_blob(values: &[f32]) -> Vec<u8> {
    gc::vec::vector_blob(values)
}

fn unit_vector(dim: usize, spike_at: usize) -> Vec<f32> {
    let mut v = vec![0.0_f32; dim];
    v[spike_at] = 1.0;
    v
}

#[test]
fn fts5_trigram_finds_chinese_and_english() {
    let db = TempDb::new("fts");
    let conn = open_wal(&db.path()).expect("open db with WAL");

    println!("sqlite version: {}", rusqlite::version());

    conn.execute_batch(
        "CREATE VIRTUAL TABLE passages USING fts5(title, body, tokenize='trigram');
         INSERT INTO passages(title, body) VALUES
           ('极光笔记', '极光由太阳风中的带电粒子与地球磁场相互作用而形成。'),
           ('Aurora notes', 'An aurora forms when charged particles from the solar wind reach the magnetosphere.');",
    )
    .expect("create and fill trigram FTS5 table");

    let zh: String = conn
        .query_row(
            "SELECT title FROM passages WHERE passages MATCH '带电粒子' ORDER BY rank",
            [],
            |row| row.get(0),
        )
        .expect("Chinese trigram query should match");

    let en: String = conn
        .query_row(
            "SELECT title FROM passages WHERE passages MATCH 'magnetosphere' ORDER BY rank",
            [],
            |row| row.get(0),
        )
        .expect("English trigram query should match");

    let hits: i64 = conn
        .query_row("SELECT count(*) FROM passages", [], |row| row.get(0))
        .expect("count rows");

    println!("rows: {hits}");
    println!("chinese query '带电粒子' -> {zh}");
    println!("english query 'magnetosphere' -> {en}");

    assert_eq!(hits, 2);
    assert_eq!(zh, "极光笔记");
    assert_eq!(en, "Aurora notes");
}

#[test]
fn sqlite_vec_returns_nearest_neighbour() {
    gc::vec::load();

    let db = TempDb::new("vec");
    let conn = open_wal(&db.path()).expect("open db with WAL");

    let vec_version: String = conn
        .query_row("SELECT vec_version()", [], |row| row.get(0))
        .expect("vec_version() through the bundled build");

    println!("sqlite version: {}", rusqlite::version());
    println!("vec_version:    {vec_version}");

    const DIM: usize = 768;
    conn.execute_batch(&format!(
        "CREATE VIRTUAL TABLE vec_passages USING vec0(embedding float[{DIM}]);"
    ))
    .expect("create vec0 table");

    let rows = [
        unit_vector(DIM, 0),
        unit_vector(DIM, 1),
        unit_vector(DIM, 2),
    ];
    for (i, v) in rows.iter().enumerate() {
        conn.execute(
            "INSERT INTO vec_passages(rowid, embedding) VALUES (?1, ?2)",
            rusqlite::params![(i + 1) as i64, f32_blob(v)],
        )
        .expect("insert vector");
    }

    let (rowid, distance): (i64, f64) = conn
        .query_row(
            "SELECT rowid, distance FROM vec_passages WHERE embedding MATCH ?1 ORDER BY distance LIMIT 1",
            rusqlite::params![f32_blob(&rows[1])],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("nearest neighbour query");

    let stored: i64 = conn
        .query_row("SELECT count(*) FROM vec_passages", [], |row| row.get(0))
        .expect("count vectors");

    println!("vectors stored: {stored} at {DIM} dims");
    println!("nearest to vector 2 -> rowid {rowid}, distance {distance}");

    assert_eq!(stored, 3);
    assert_eq!(rowid, 2);
    assert!(distance < 1e-4, "distance {distance} should be near zero");
}
