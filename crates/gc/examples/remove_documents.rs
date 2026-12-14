//! One-off: remove the documents of one source, or the part of a folder source
//! that its whitelist no longer keeps.
//!
//! The selection is printed first, folder by folder. The run refuses if the
//! selection holds a document of a source that must stay (`joplin-lite`,
//! `xpostsaver`, `web`), a Hacker News document, or a document inside the
//! `include` list of the folder it comes from. A whole source can only go with
//! `--source`; a folder source needs `--path` or `--outside-include`. Run
//! without `--apply` to print only. `--vacuum` rewrites the file after the
//! delete, which is what gives the disk space back.
//!
//! The delete follows the steps `import::write` uses for a note that left an
//! export: `passages_fts` delete, vector, passage, pending job, version row,
//! links, then the document. One transaction.

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

/// Hacker News keeps its documents.
const KEEP_PARENT: &str = "7198d80d0366";
/// Sources that never leave the index whole.
const KEEP_SOURCES: [&str; 4] = ["joplin-lite", "folder:onedrive", "xpostsaver", "web"];

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let apply = args.iter().any(|a| a == "--apply");
    let vacuum = args.iter().any(|a| a == "--vacuum");
    let check = args.iter().any(|a| a == "--check");

    let db = gc::phase0::default_path()?;
    let config = gc::config::default_path()?;
    let feeds = gc::rss::load_rss(&config)?;
    let keep: BTreeSet<String> = feeds.iter().map(|feed| feed.id.clone()).collect();
    let names = match args.iter().position(|arg| arg == "--names") {
        Some(at) => match args.get(at + 1) {
            Some(path) => feed_names(Path::new(path))?,
            None => bail!("--names needs a sources.yaml path"),
        },
        None => HashMap::new(),
    };

    let (mut conn, _) = gc::xposts::open(&db)?;
    println!("gc remove-documents");
    println!("database: {}", db.display());
    println!("config:   {}", config.display());
    println!("keep:     feeds still in the config: {}", keep.len());
    println!();

    if check {
        return check_vectors(&conn);
    }

    let source = match args.iter().position(|arg| arg == "--source") {
        Some(at) => match args.get(at + 1) {
            Some(name) => name.clone(),
            None => bail!("--source needs a source name, such as `folder:onedrive`"),
        },
        None => bail!(
            "--source is required. Use `--source vesper` to remove one source, \
             or `--source folder:onedrive --outside-include` to keep only the \
             paths the folder whitelists."
        ),
    };
    let paths = values(&args, "--path");
    let outside_include = args.iter().any(|arg| arg == "--outside-include");
    let scoped = !paths.is_empty() || outside_include;
    if KEEP_SOURCES.contains(&source.as_str()) && !scoped {
        bail!(
            "`{source}` is a source the index keeps; refusing.\n\
             Narrow it with `--path <folder>` or `--outside-include`."
        );
    }
    println!("source:   {source}");
    for path in &paths {
        println!("path:     {path}");
    }
    if outside_include {
        println!("scope:    everything the folder's `include` list does not keep");
    }

    let folders = gc::config::load_folders(&config)?;
    let folder = folders
        .iter()
        .find(|folder| gc::folder::source_of(&folder.id) == source);
    if outside_include && folder.is_none() {
        bail!("`{source}` is not a folder source in {}", config.display());
    }
    let include = folder
        .map(|folder| folder.include.clone())
        .unwrap_or_default();
    // A path that is itself kept would be subtracted from the selection, which
    // hides a typo. Refuse it and say which entry holds it.
    for path in &paths {
        if !include.is_empty() && gc::folder::include_covers(&include, path) {
            bail!("`{path}` is inside the folder's `include` list; refusing");
        }
    }

    let total: i64 = conn.query_row("SELECT count(*) FROM documents", [], |row| row.get(0))?;
    let prefix = format!("{source}:");
    let rss_only = source == "rss";

    // The selection, with the reason each document is in it.
    let mut selected: Vec<(String, String)> = Vec::new();
    let mut kept_back = 0usize;
    {
        let mut stmt =
            conn.prepare("SELECT doc_key, coalesce(parent_id, '') FROM documents WHERE source = ?1 ORDER BY doc_key")?;
        let mut rows = stmt.query(params![source])?;
        while let Some(row) = rows.next()? {
            let doc_key: String = row.get(0)?;
            let parent: String = row.get(1)?;
            // Hacker News documents stay, unless one is named by `--path`: an
            // explicit path is a person naming the one document they mean.
            if rss_only && parent == KEEP_PARENT && paths.is_empty() {
                continue;
            }
            let rel = doc_key
                .strip_prefix(&prefix)
                .unwrap_or(&doc_key)
                .to_string();
            if !paths.is_empty()
                && !paths
                    .iter()
                    .any(|path| rel == *path || rel.starts_with(&format!("{path}/")))
            {
                continue;
            }
            if outside_include && !include.is_empty() && gc::folder::include_covers(&include, &rel)
            {
                kept_back += 1;
                continue;
            }
            selected.push((doc_key, rel));
        }
    }

    // Per-folder plan: the first path component of each document.
    let mut plan: BTreeMap<String, (usize, i64)> = BTreeMap::new();
    let mut passages_by_doc: HashMap<String, i64> = HashMap::new();
    let mut vectors_by_doc: HashMap<String, i64> = HashMap::new();
    let mut jobs_by_doc: HashMap<String, i64> = HashMap::new();
    {
        let mut passages = conn.prepare("SELECT count(*) FROM passages WHERE doc_key = ?1")?;
        let mut vectors = conn.prepare(
            "SELECT count(*) FROM passage_vec WHERE rowid IN
                 (SELECT id FROM passages WHERE doc_key = ?1)",
        )?;
        let mut jobs = conn.prepare(
            "SELECT count(*) FROM jobs WHERE status = 'pending'
               AND json_extract(payload, '$.doc_key') = ?1",
        )?;
        for (doc_key, rel) in &selected {
            let p: i64 = passages.query_row(params![doc_key], |row| row.get(0))?;
            let v: i64 = vectors.query_row(params![doc_key], |row| row.get(0))?;
            let j: i64 = jobs.query_row(params![doc_key], |row| row.get(0))?;
            passages_by_doc.insert(doc_key.clone(), p);
            vectors_by_doc.insert(doc_key.clone(), v);
            jobs_by_doc.insert(doc_key.clone(), j);
            let top = rel.split('/').next().unwrap_or(rel).to_string();
            let entry = plan.entry(top).or_insert((0, 0));
            entry.0 += 1;
            entry.1 += p;
        }
    }

    let count = selected.len() as i64;
    let passages: i64 = passages_by_doc.values().sum();
    let vectors: i64 = vectors_by_doc.values().sum();
    let pending_jobs: i64 = jobs_by_doc.values().sum();

    println!("will delete: {count} documents, {passages} passages, {vectors} vectors, {pending_jobs} pending jobs");
    println!(
        "of all documents: {:.1}%",
        100.0 * count as f64 / total.max(1) as f64
    );
    if kept_back > 0 {
        println!("kept back:   {kept_back} documents inside the folder's `include` list");
    }
    println!();

    if rss_only {
        println!("per feed:");
        let mut stmt = conn.prepare(
            "SELECT parent_id, count(*) FROM documents
             WHERE source = 'rss' AND coalesce(parent_id, '') <> ?1
             GROUP BY parent_id ORDER BY 2 DESC, 1",
        )?;
        let rows = stmt.query_map(params![KEEP_PARENT], |row| {
            Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (parent, n) = row?;
            let name = parent.as_deref().unwrap_or("(no feed id)");
            let label = names.get(name).map(String::as_str).unwrap_or(name);
            println!("  {n:>6}  {label} ({name})");
        }
    } else {
        let mut rows: Vec<(&String, &(usize, i64))> = plan.iter().collect();
        rows.sort_by(|a, b| b.1 .1.cmp(&a.1 .1).then(a.0.cmp(b.0)));
        println!("per folder (documents, passages):");
        for (name, (docs, pass)) in rows {
            println!("  {docs:>6} docs {pass:>7} passages  {name}");
        }
    }
    println!();
    if !selected.is_empty() {
        println!("first documents:");
        for (doc_key, _) in selected.iter().take(5) {
            println!("  {doc_key}");
        }
        println!();
    }

    // Guards. Each one counts the selection again, so a wrong path shows here.
    if folder.is_some() && !include.is_empty() {
        let kept: Vec<&String> = selected
            .iter()
            .filter(|(_, rel)| gc::folder::include_covers(&include, rel))
            .map(|(doc_key, _)| doc_key)
            .collect();
        if let Some(first) = kept.first() {
            bail!(
                "the selection holds {} documents inside the folder's `include` list, \
                 such as `{first}`; refusing",
                kept.len()
            );
        }
    }
    let keeps_hn: i64 = conn.query_row(
        "SELECT count(*) FROM documents WHERE parent_id = ?1 AND doc_key IN
             (SELECT doc_key FROM documents WHERE source = ?2)",
        params![KEEP_PARENT, source],
        |row| row.get(0),
    )?;
    if keeps_hn > 0 && !rss_only && paths.is_empty() {
        bail!("the selection holds {keeps_hn} Hacker News documents; refusing");
    }
    if rss_only && count * 5 > total {
        bail!("the selection is {count} of {total} documents, more than 20%; refusing");
    }
    if count == 0 {
        println!("nothing to delete");
        return Ok(());
    }
    if !apply {
        println!("dry run: nothing deleted. Add --apply to delete.");
        return Ok(());
    }

    println!("deleting…");
    let tx = conn.transaction()?;
    let mut fts = tx.prepare(
        "INSERT INTO passages_fts(passages_fts, rowid, title, body)
         SELECT 'delete', id, title, body FROM passages WHERE doc_key = ?1",
    )?;
    let mut vecs = tx.prepare(
        "DELETE FROM passage_vec WHERE rowid IN (SELECT id FROM passages WHERE doc_key = ?1)",
    )?;
    let mut pass = tx.prepare("DELETE FROM passages WHERE doc_key = ?1")?;
    let mut jobs = tx.prepare(
        "DELETE FROM jobs WHERE status = 'pending' AND json_extract(payload, '$.doc_key') = ?1",
    )?;
    let mut versions = tx.prepare("DELETE FROM content_versions WHERE doc_key = ?1")?;
    let mut links = tx.prepare("DELETE FROM item_links WHERE doc_key = ?1")?;
    let mut docs = tx.prepare("DELETE FROM documents WHERE doc_key = ?1")?;
    for (doc_key, _) in &selected {
        fts.execute(params![doc_key])?;
        vecs.execute(params![doc_key])?;
        pass.execute(params![doc_key])?;
        jobs.execute(params![doc_key])?;
        versions.execute(params![doc_key])?;
        links.execute(params![doc_key])?;
        docs.execute(params![doc_key])?;
    }
    drop((fts, vecs, pass, jobs, versions, links, docs));
    tx.commit()?;
    println!("deleted {count} documents");

    let feeds_gone = drop_feed_state(&conn, &keep)?;
    if feeds_gone > 0 {
        println!("feed_state rows dropped: {feeds_gone} (the feed is no longer in the config)");
    }

    let left: i64 = conn.query_row("SELECT count(*) FROM documents", [], |row| row.get(0))?;
    println!("documents left: {left}");

    conn.execute_batch("INSERT INTO passages_fts(passages_fts) VALUES('integrity-check')")?;
    println!("passages_fts integrity-check: ok");

    let orphans: i64 = conn.query_row(
        "SELECT count(*) FROM passages WHERE doc_key NOT IN (SELECT doc_key FROM documents)",
        [],
        |row| row.get(0),
    )?;
    println!("passages without a document: {orphans}");

    if vacuum {
        println!("vacuuming…");
        conn.execute("VACUUM", [])?;
        println!("vacuum: done");
    }
    Ok(())
}

/// Every value of one repeated flag, in order.
fn values(args: &[String], flag: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (index, arg) in args.iter().enumerate() {
        if arg != flag {
            continue;
        }
        if let Some(value) = args.get(index + 1) {
            if !value.starts_with("--") {
                out.push(value.clone());
            }
        }
    }
    out
}

/// Passages with no vector, by source, with a few names.
fn check_vectors(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT p.source, count(*) FROM passages p
         WHERE p.id NOT IN (SELECT rowid FROM passage_vec)
         GROUP BY p.source ORDER BY 2 DESC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    let mut total = 0;
    for row in rows {
        let (source, n) = row?;
        total += n;
        println!("  {n:>6}  {source}");
    }
    println!("passages without a vector: {total}");
    let mut sample = conn.prepare(
        "SELECT p.doc_key, p.ordinal, d.title FROM passages p
         JOIN documents d ON d.doc_key = p.doc_key
         WHERE p.id NOT IN (SELECT rowid FROM passage_vec) LIMIT 10",
    )?;
    let rows = sample.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (doc_key, ordinal, title) = row?;
        println!("    {doc_key} passage {ordinal} · {title}");
    }
    Ok(())
}

/// feed id to feed name, from a `sources.yaml`.
fn feed_names(path: &Path) -> Result<HashMap<String, String>> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let value: serde_yaml::Value = serde_yaml::from_str(&text)
        .with_context(|| format!("cannot parse {} as YAML", path.display()))?;
    let mut names = HashMap::new();
    let entries = value
        .get("sources")
        .and_then(|sources| sources.as_sequence())
        .cloned()
        .unwrap_or_default();
    for entry in entries {
        let id = entry.get("id").and_then(|id| id.as_str());
        let name = entry.get("name").and_then(|name| name.as_str());
        if let (Some(id), Some(name)) = (id, name) {
            names.insert(id.to_string(), name.to_string());
        }
    }
    Ok(names)
}

/// Drop the `feed_state` rows of feeds that left `sources.yaml`.
fn drop_feed_state(conn: &Connection, keep: &BTreeSet<String>) -> Result<usize> {
    let rows: Vec<String> = {
        let mut stmt = conn.prepare("SELECT feed_id FROM feed_state")?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        rows.collect::<Result<_, _>>()?
    };
    let mut gone = 0;
    for id in rows {
        if keep.contains(&id) {
            continue;
        }
        conn.execute("DELETE FROM feed_state WHERE feed_id = ?1", params![id])
            .with_context(|| format!("cannot drop feed_state {id}"))?;
        gone += 1;
    }
    Ok(gone)
}
