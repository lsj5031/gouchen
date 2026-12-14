//! `gc ocr`: read every raster image in a Joplin export once and keep the text.

use anyhow::Result;
use std::path::Path;
use std::time::Instant;

use super::{open as open_backend, scan, store};

pub struct Options<'a> {
    pub backend: Option<&'a str>,
    pub limit: Option<usize>,
    /// Re-read images that already have text.
    pub force: bool,
}

pub fn run(jex_path: &Path, db_path: &Path, options: &Options) -> Result<()> {
    // The backend opens first: on a system without one this stops here, before
    // any scanning, with the reason.
    let backend = open_backend(options.backend)?;

    let links = scan::links(jex_path)?;
    let conn = store::open(db_path)?;
    let already = store::done(&conn)?;

    say!(info, "ocr: {}", backend.name());
    say!(info, "images.db: {}", db_path.display());
    say!(info, "images linked from a note: {}", links.len());
    say!(info, "images that already have text: {}", already.len());
    say!(info,);

    let started = Instant::now();
    let mut done = 0usize;
    let mut empty = 0usize;
    let mut unlinked = 0usize;
    let mut failed = 0usize;
    let mut ocr_ms = 0.0f64;

    let plan = scan::Plan {
        links: &links,
        skip: &already,
        force: options.force,
        limit: options.limit,
    };

    let mut visit = |image: &scan::ImageRef, bytes: &[u8]| -> Result<()> {
        let t = Instant::now();
        match backend.recognize(bytes) {
            Ok(text) => {
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                ocr_ms += ms;
                if text.is_empty() {
                    empty += 1;
                }
                if image.doc_key.is_empty() {
                    unlinked += 1;
                }
                let record = store::Record::new(
                    &image.resource_id,
                    &image.doc_key,
                    &image.title,
                    image.ordinal,
                    backend.name(),
                    &text,
                    ms,
                );
                store::insert(&conn, &record)?;
            }
            Err(e) => {
                failed += 1;
                say!(
                    error,
                    "  failed {} ({}): {e}",
                    image.resource_id,
                    image.extension
                );
            }
        }
        done += 1;
        if done.is_multiple_of(100) {
            say!(
                info,
                "  {done} images, {:.0} ms each, {:.0} s elapsed",
                ocr_ms / done as f64,
                started.elapsed().as_secs_f64()
            );
        }
        Ok(())
    };

    let tally = scan::for_each_image(jex_path, &plan, &mut visit)?;
    let elapsed = started.elapsed().as_secs_f64();
    let stored = store::count(&conn)?;

    say!(info,);
    say!(info, "raster files in the archive: {}", tally.in_archive);
    say!(info, "images read:                 {done}");
    say!(info, "  of them not in any note:   {unlinked}");
    say!(info, "  of them with no text:      {empty}");
    say!(info, "images that failed:          {failed}");
    say!(info, "left for the next run:       {}", tally.left);
    say!(info, "time:                        {elapsed:.1} s");
    if done > 0 {
        say!(
            info,
            "ms per image:                {:.0}",
            elapsed * 1000.0 / done as f64
        );
    }
    say!(info, "rows in image_text:          {stored}");
    if done == 0 && tally.left == 0 {
        say!(info,);
        say!(
            info,
            "nothing to do: every image already has text. Use --force to read them again."
        );
    }
    Ok(())
}
