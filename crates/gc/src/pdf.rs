//! Text out of a PDF, page by page, on three routes.
//!
//! 1. **PDFKit** through the Swift helper. Each page's text layer is taken as
//!    it is; a page with no text (a scan inside an otherwise digital file, or a
//!    whole scanned document) is rendered at about 200 DPI and read by Apple
//!    Vision.
//! 2. **`pdf-extract`**, the portable fallback. It is what a build without
//!    PDFKit has, and it also reads a file PDFKit refuses.
//! 3. **Vision on every page.** The helper renders the pages and OCRs them,
//!    ignoring the text layer, which is the last chance for a file that both
//!    text readers failed.
//!
//! Only when all three give no text does the file become a `pdf-unreadable`
//! skip. The route, the page count and the number of pages that came from OCR
//! are kept in the version row, so a page can be found again and its quality is
//! known.
//!
//! Nothing here limits how many pages one PDF may have. A long scan only takes
//! longer, and a local run costs nothing extra.

use anyhow::{anyhow, bail, Result};
use serde::Deserialize;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use crate::ocr::han::{Trial, Turn};

/// The route names that go in `content_versions.extractor`.
pub const ROUTE_PDFKIT: &str = "pdfkit";
pub const ROUTE_PDF_EXTRACT: &str = "pdf-extract";
pub const ROUTE_PDF_VISION: &str = "pdf-vision";
/// The version of a page that came from OCR. It changed from 1 to 2 when the
/// render went from 200 to 300 DPI, so a page read before and after the change
/// cannot be mistaken for the same read. A text layer keeps
/// [`crate::folder::PDF_VERSION`]. Version 3 is a Han page that PP-OCRv6 medium
/// read again and replaced: see [`PDF_HAN_VERSION`].
pub const PDF_OCR_VERSION: &str = "2";
/// The version of a page whose OCR text came from PP-OCRv6 medium instead of
/// Vision: a Han page the second reader read whole. A page it could not read
/// keeps [`PDF_OCR_VERSION`], and so does a page it never saw.
pub const PDF_HAN_VERSION: &str = "3";

/// Which reader produced a page's text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PageEngine {
    /// The page's own text layer, taken as it is.
    #[default]
    Text,
    /// Apple Vision read the rendered page.
    Vision,
    /// PP-OCRv6 medium read the rendered page and its text replaced Vision's.
    Han,
    /// The page holds Han text, the second reader was tried, and it did not
    /// give usable text. The page keeps what Vision read.
    FellBack,
}

impl PageEngine {
    pub fn name(self) -> &'static str {
        match self {
            PageEngine::Text => "text",
            PageEngine::Vision => "vision",
            PageEngine::Han => "ppocr-v6",
            PageEngine::FellBack => "vision-fallback",
        }
    }
}

/// One page of a PDF.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Page {
    pub text: String,
    /// This page had no text layer, so Vision read it.
    pub from_ocr: bool,
    /// Which reader this page's text came from.
    pub engine: PageEngine,
    /// How far the page was turned before the second reader read it. `None` for
    /// every page that was read right way up, which is almost all of them.
    pub rotation: Turn,
    /// What Vision read, kept only when the second reader replaced it. It is
    /// what `gc folder index --refresh --vision-only` puts back, and it is the
    /// audit trail for a replaced page.
    pub vision_text: Option<String>,
}

/// What one PDF gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pdf {
    pub route: &'static str,
    /// One entry per page, empty when the page gave nothing.
    pub pages: Vec<Page>,
    /// How many pages Vision read.
    pub ocr_pages: usize,
}

impl Pdf {
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// The whole text, one page after another.
    pub fn text(&self) -> String {
        let parts: Vec<&str> = self
            .pages
            .iter()
            .map(|page| page.text.trim())
            .filter(|text| !text.is_empty())
            .collect();
        parts.join("\n\n")
    }

    /// Characters of each page, in order.
    pub fn page_chars(&self) -> Vec<usize> {
        self.pages
            .iter()
            .map(|page| page.text.chars().count())
            .collect()
    }

    /// What read this file: the Chinese reader when any page came from it, the
    /// OCR render when any page came from Vision, else the text layer reader.
    pub fn extractor_version(&self) -> &'static str {
        if self.pages.iter().any(|page| page.engine == PageEngine::Han) {
            PDF_HAN_VERSION
        } else if self.ocr_pages > 0 {
            PDF_OCR_VERSION
        } else {
            crate::folder::PDF_VERSION
        }
    }

    /// How many pages the second reader replaced, and how many it fell back on.
    pub fn han_pages(&self) -> (usize, usize) {
        let replaced = self
            .pages
            .iter()
            .filter(|page| page.engine == PageEngine::Han)
            .count();
        let fell_back = self
            .pages
            .iter()
            .filter(|page| page.engine == PageEngine::FellBack)
            .count();
        (replaced, fell_back)
    }

    /// How many pages the second reader had to turn before it could read them.
    pub fn turned_pages(&self) -> usize {
        self.pages
            .iter()
            .filter(|page| page.rotation != Turn::None)
            .count()
    }

    /// The text is soft: it came from Vision, not from a text layer.
    pub fn quality(&self) -> &'static str {
        if self.route == ROUTE_PDF_VISION {
            "ocr"
        } else {
            "text"
        }
    }
}

#[derive(Deserialize)]
struct HelperReply {
    ok: bool,
    #[serde(default)]
    page_count: usize,
    #[serde(default)]
    pages: Vec<HelperPage>,
    #[serde(default)]
    ocr_pages: usize,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
struct HelperPage {
    #[serde(default)]
    text: String,
    #[serde(default)]
    ocr: bool,
}

/// Read one PDF with Apple Vision only. `bytes` is the file as it was read for
/// its digest, so the fallback route does not open the file again.
pub fn read(path: &Path, bytes: &[u8], key: &str) -> Result<Pdf> {
    read_with_han(path, bytes, false, key)
}

/// Read one PDF. `bytes` is the file as it was read for its digest, so the
/// fallback route does not open the file again.
///
/// With `han`, a page whose Vision text holds a Han character is read again by
/// PP-OCRv6 medium, and its text is used only when it holds at least nine tenths
/// of the Han characters Vision found. `reader` is opened once per run and
/// reused: the models cost about 140 MB of memory and one load.
pub fn read_with_han(path: &Path, bytes: &[u8], han: bool, key: &str) -> Result<Pdf> {
    let mut why: Vec<String> = Vec::new();

    // 1. PDFKit page by page, with Vision for a page that has no text.
    match ask_helper("text", path, key) {
        Ok(reply) if reply.ok => {
            let mut pdf = from_helper(reply);
            if han {
                second_pass(&mut pdf, path, key);
            }
            if !pdf.text().trim().is_empty() {
                return Ok(pdf);
            }
            why.push("PDFKit found no text".to_string());
        }
        Ok(reply) => why.push(format!(
            "PDFKit: {}",
            reply.error.unwrap_or_else(|| "no reply".to_string())
        )),
        Err(error) => why.push(format!("PDFKit: {error}")),
    }

    // 2. The portable reader.
    match pdf_extract_by_pages(bytes) {
        Ok(pages) if pages.iter().any(|page| !page.trim().is_empty()) => {
            return Ok(Pdf {
                route: ROUTE_PDF_EXTRACT,
                pages: pages
                    .into_iter()
                    .map(|text| Page {
                        text,
                        from_ocr: false,
                        engine: PageEngine::Text,
                        rotation: Turn::None,
                        vision_text: None,
                    })
                    .collect(),
                ocr_pages: 0,
            });
        }
        Ok(_) => why.push("pdf-extract found no text".to_string()),
        Err(error) => why.push(format!("pdf-extract: {error}")),
    }

    // 3. Render every page and OCR it, text layer or not.
    match ask_helper("ocr", path, key) {
        Ok(reply) if reply.ok => {
            let mut pdf = from_helper(reply);
            pdf.route = ROUTE_PDF_VISION;
            if han {
                second_pass(&mut pdf, path, key);
            }
            if !pdf.text().trim().is_empty() {
                return Ok(pdf);
            }
            why.push("Vision found no text on any page".to_string());
        }
        Ok(reply) => why.push(format!(
            "Vision: {}",
            reply.error.unwrap_or_else(|| "no reply".to_string())
        )),
        Err(error) => why.push(format!("Vision: {error}")),
    }

    bail!("pdf-unreadable: {}", why.join("; "))
}

/// Re-read the Han pages of a PDF with PP-OCRv6 medium.
///
/// A page is replaced only when the second reader holds at least nine tenths of
/// the Han characters Vision found. On anything less the page keeps Vision's
/// text and is marked [`PageEngine::FellBack`], so a page is never left empty
/// and a sideways page's scraps never win. Nothing here can fail the file: a
/// model that will not load, a page that will not render, an hour of silence --
/// the Vision text stays and the reason is printed.
fn second_pass(pdf: &mut Pdf, path: &Path, key: &str) {
    if !pdf
        .pages
        .iter()
        .any(|page| page.from_ocr && crate::ocr::han::has_han(&page.text))
    {
        return;
    }
    let reader = match crate::ocr::han::open_once() {
        Ok(reader) => reader,
        Err(error) => {
            say!(
                warn,
                "  {key}: the Han pass is not available, Vision text kept: {error}"
            );
            for page in pdf.pages.iter_mut() {
                if page.from_ocr && crate::ocr::han::has_han(&page.text) {
                    page.engine = PageEngine::FellBack;
                }
            }
            return;
        }
    };
    for index in 0..pdf.pages.len() {
        if !pdf.pages[index].from_ocr || !crate::ocr::han::has_han(&pdf.pages[index].text) {
            continue;
        }
        let rendered = render_page(path, index, key);
        let outcome = rendered.and_then(|png| {
            let picture = crate::ocr::han::decode(&png)?;
            match reader.trial(&picture, &pdf.pages[index].text)? {
                Trial::Taken(read) => Ok(read),
                Trial::TooFewHan { vision_han } => Err(anyhow!(
                    "the page holds {vision_han} Han characters, too few to turn"
                )),
                Trial::Rejected {
                    best,
                    best_han,
                    vision_han,
                } => Err(anyhow!(
                    "the best of four turns ({} degrees, {best_han} Han characters) did not \
                     hold nine tenths of Vision's {vision_han}",
                    best.degrees()
                )),
            }
        });
        match outcome {
            Ok(read) => {
                let vision = std::mem::replace(&mut pdf.pages[index].text, read.text);
                pdf.pages[index].vision_text = Some(vision);
                pdf.pages[index].engine = PageEngine::Han;
                pdf.pages[index].rotation = read.turn;
            }
            Err(error) => {
                pdf.pages[index].engine = PageEngine::FellBack;
                say!(
                    warn,
                    "  {key} page {}: Vision text kept: {error}",
                    index + 1
                );
            }
        }
    }
}

/// Render one page to a PNG through the PDFKit helper, for the second reader.
/// The file lives in the temporary folder and is removed at once.
fn render_page(path: &Path, index: usize, key: &str) -> Result<Vec<u8>> {
    let out = std::env::temp_dir().join(format!(
        "gc-han-{}-{index}-{:?}.png",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let payload = format!("{}\t{index}\t{}", path.display(), out.display());
    let reply = ask_helper_raw("page", &payload, key)?;
    if !reply.ok {
        let _ = std::fs::remove_file(&out);
        bail!(
            "the page could not be rendered: {}",
            reply.error.unwrap_or_else(|| "no reason given".to_string())
        );
    }
    let png = std::fs::read(&out);
    let _ = std::fs::remove_file(&out);
    png.map_err(|error| anyhow!("the rendered page could not be read back: {error}"))
}

/// The per-page record: which reader made each page's text, how far the page had
/// to be turned for it, and what Vision read when the second reader replaced it.
/// Read by `gc folder probe` and by a `--refresh --vision-only` run that wants
/// the old text back.
pub const PAGES_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS pdf_pages (
    doc_key TEXT NOT NULL,
    page    INTEGER NOT NULL,
    engine  TEXT NOT NULL,
    chars   INTEGER NOT NULL,
    rotation INTEGER NOT NULL DEFAULT 0,
    vision_text TEXT,
    PRIMARY KEY (doc_key, page)
);
";

/// Add the `rotation` column to a `pdf_pages` table made before the second
/// reader could turn a page.
fn add_rotation_column(conn: &rusqlite::Connection) -> Result<()> {
    let mut statement = conn.prepare("PRAGMA table_info(pdf_pages)")?;
    let names: Vec<String> = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<_, _>>()?;
    drop(statement);
    if !names.iter().any(|name| name == "rotation") {
        conn.execute_batch("ALTER TABLE pdf_pages ADD COLUMN rotation INTEGER NOT NULL DEFAULT 0")?;
    }
    Ok(())
}

/// Keep the per-page record of one PDF. `vision_text` is kept only for a page
/// the second reader replaced, so a page can always be put back on Vision.
pub fn record_pages(conn: &rusqlite::Connection, doc_key: &str, pdf: &Pdf) -> Result<()> {
    conn.execute_batch(PAGES_SCHEMA)?;
    add_rotation_column(conn)?;
    conn.execute(
        "DELETE FROM pdf_pages WHERE doc_key = ?1",
        rusqlite::params![doc_key],
    )?;
    let mut insert = conn.prepare(
        "INSERT INTO pdf_pages (doc_key, page, engine, chars, rotation, vision_text)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    for (index, page) in pdf.pages.iter().enumerate() {
        insert.execute(rusqlite::params![
            doc_key,
            index as i64,
            page.engine.name(),
            page.text.chars().count() as i64,
            page.rotation.degrees() as i64,
            page.vision_text,
        ])?;
    }
    Ok(())
}

fn from_helper(reply: HelperReply) -> Pdf {
    let pages: Vec<Page> = reply
        .pages
        .into_iter()
        .map(|page| Page {
            text: page.text,
            from_ocr: page.ocr,
            engine: if page.ocr {
                PageEngine::Vision
            } else {
                PageEngine::Text
            },
            rotation: Turn::None,
            vision_text: None,
        })
        .collect();
    let page_count = if reply.page_count > 0 {
        reply.page_count
    } else {
        pages.len()
    };
    let route = if page_count > 0 && reply.ocr_pages >= page_count {
        ROUTE_PDF_VISION
    } else {
        ROUTE_PDFKIT
    };
    Pdf {
        route,
        pages,
        ocr_pages: reply.ocr_pages,
    }
}

/// `pdf-extract` panics on a font encoding it does not know, so one bad file
/// must not end the scan.
fn pdf_extract_by_pages(bytes: &[u8]) -> Result<Vec<String>> {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        pdf_extract::extract_text_from_mem_by_pages(bytes)
    }));
    std::panic::set_hook(previous);
    match result {
        Ok(Ok(pages)) => Ok(pages),
        Ok(Err(error)) => Err(anyhow!("{error}")),
        Err(payload) => {
            let reason = payload
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| payload.downcast_ref::<&str>().copied())
                .unwrap_or("the extractor gave up");
            Err(anyhow!("the extractor panicked: {reason}"))
        }
    }
}

/// Ask the Swift helper to read one PDF. It is started per request: a scan
/// opens a handful of PDFs, and a short life keeps no file handle on a folder
/// that may be a cloud folder.
#[cfg(target_os = "macos")]
fn ask_helper(mode: &str, path: &Path, key: &str) -> Result<HelperReply> {
    ask_helper_raw(mode, &path.display().to_string(), key)
}

/// The same request, with whatever payload the mode takes: a path for `text`
/// and `ocr`, `<path>\t<page>\t<out.png>` for `page`.
#[cfg(target_os = "macos")]
fn ask_helper_raw(mode: &str, payload: &str, key: &str) -> Result<HelperReply> {
    let helper = env!("GC_PDFKIT");
    let mut child = Command::new(helper)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // A helper's own words can name the file it could not open. They are
        // read here and cleaned, never passed straight to our stderr.
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| anyhow!("cannot start the PDFKit helper at {helper}: {error}"))?;
    let stderr = child.stderr.take().map(|mut stderr| {
        std::thread::spawn(move || {
            let mut raw = Vec::new();
            let _ = stderr.read_to_end(&mut raw);
            raw
        })
    });
    {
        let stdin = child
            .stdin
            .as_mut()
            .ok_or_else(|| anyhow!("the PDFKit helper has no stdin"))?;
        writeln!(stdin, "{mode}\t{payload}")?;
        stdin.flush()?;
    }
    // Closing stdin lets the helper finish its loop and exit.
    drop(child.stdin.take());
    let mut line = String::new();
    {
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("the PDFKit helper has no stdout"))?;
        BufReader::new(stdout).read_line(&mut line)?;
    }
    let _ = child.wait();
    if let Some(handle) = stderr {
        if let Ok(raw) = handle.join() {
            if let Some(clean) = crate::logs::helper_line(&raw) {
                say!(error, "pdf helper {key}: {clean}");
            }
        }
    }
    let line = line.trim();
    if line.is_empty() {
        return Err(anyhow!("the PDFKit helper said nothing"));
    }
    serde_json::from_str(line).map_err(|error| {
        anyhow!("the PDFKit helper returned a line that is not JSON ({error}): {line}")
    })
}

#[cfg(not(target_os = "macos"))]
fn ask_helper(_mode: &str, _path: &Path, _key: &str) -> Result<HelperReply> {
    bail!("PDFKit is not built on this platform")
}

#[cfg(not(target_os = "macos"))]
fn ask_helper_raw(_mode: &str, _payload: &str, _key: &str) -> Result<HelperReply> {
    bail!("PDFKit is not built on this platform")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page that came from OCR records the render that read it; a text layer
    /// keeps the old reader version.
    /// A page the second reader replaced says so; a page it fell back on keeps
    /// the Vision version, and so does a file it never touched.
    #[test]
    fn a_han_page_records_the_second_reader() {
        let mut pdf = Pdf {
            route: ROUTE_PDFKIT,
            pages: vec![Page {
                from_ocr: true,
                engine: PageEngine::Vision,
                ..Page::default()
            }],
            ocr_pages: 1,
        };
        assert_eq!(pdf.extractor_version(), PDF_OCR_VERSION);
        pdf.pages[0].engine = PageEngine::Han;
        assert_eq!(pdf.extractor_version(), PDF_HAN_VERSION);
        assert_eq!(pdf.han_pages(), (1, 0));
        pdf.pages[0].engine = PageEngine::FellBack;
        assert_eq!(pdf.extractor_version(), PDF_OCR_VERSION);
        assert_eq!(pdf.han_pages(), (0, 1));
    }

    #[test]
    fn a_turned_page_keeps_the_turn_that_read_it() {
        let mut pdf = Pdf {
            route: ROUTE_PDFKIT,
            pages: vec![Page::default(), Page::default()],
            ocr_pages: 0,
        };
        assert_eq!(pdf.turned_pages(), 0);
        assert_eq!(pdf.pages[0].rotation, Turn::None);
        pdf.pages[0].rotation = Turn::Cw180;
        assert_eq!(pdf.turned_pages(), 1);
        assert_eq!(pdf.pages[0].rotation.degrees(), 180);
    }

    #[test]
    fn an_ocr_page_records_the_render_that_read_it() {
        let mut pdf = Pdf {
            route: ROUTE_PDFKIT,
            pages: vec![Page::default()],
            ocr_pages: 0,
        };
        assert_eq!(pdf.extractor_version(), crate::folder::PDF_VERSION);
        pdf.ocr_pages = 1;
        assert_eq!(pdf.extractor_version(), PDF_OCR_VERSION);
        assert_ne!(pdf.extractor_version(), crate::folder::PDF_VERSION);
    }
}
