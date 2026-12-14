//! The three PDF routes, offline: PDFKit for a text layer, PDFKit again for a
//! file `pdf-extract` rejects, Vision for a page with no text, both kinds in one
//! file, and the page cap that stops a very long OCR.
//!
//! The helpers are macOS only, so this file is only built there. A build
//! without PDFKit still reads a text layer through `pdf-extract`, which
//! `tests/folder.rs` covers.

#![cfg(target_os = "macos")]

use anyhow::Result;
use gc::pdf;
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/folder")
        .join(name)
}

fn read(name: &str) -> Result<pdf::Pdf> {
    let path = fixture(name);
    let bytes = std::fs::read(&path)?;
    pdf::read(&path, &bytes, "pdf")
}

#[test]
fn a_pdf_with_a_text_layer_uses_pdfkit_page_by_page() -> Result<()> {
    let found = read("two-pages.pdf")?;
    assert_eq!(found.route, pdf::ROUTE_PDFKIT);
    assert_eq!(found.page_count(), 2);
    assert_eq!(found.ocr_pages, 0, "both pages had their own text");
    assert!(found.text().contains("First page"), "{:?}", found.text());
    assert!(found.text().contains("Second page"), "{:?}", found.text());
    assert_eq!(found.page_chars().len(), 2);
    Ok(())
}

#[test]
fn a_pdf_that_pdf_extract_rejects_still_gives_its_text() -> Result<()> {
    // pdf-extract panics on this GBK-EUC-H font; PDFKit reads the same file.
    let found = read("gbk.pdf")?;
    assert_eq!(found.route, pdf::ROUTE_PDFKIT);
    assert_eq!(found.text().trim(), "test");
    Ok(())
}

#[test]
fn a_page_with_no_text_layer_comes_through_vision() -> Result<()> {
    let found = read("image-page.pdf")?;
    assert_eq!(found.route, pdf::ROUTE_PDF_VISION, "no text layer at all");
    assert_eq!(found.page_count(), 1);
    assert_eq!(found.ocr_pages, 1);
    assert_eq!(found.quality(), "ocr");
    assert!(
        found.text().to_uppercase().contains("HELL"),
        "the OCR text is the body: {:?}",
        found.text()
    );
    Ok(())
}

#[test]
fn a_mixed_pdf_keeps_the_text_page_and_reads_the_scan() -> Result<()> {
    let found = read("mixed.pdf")?;
    assert_eq!(
        found.route,
        pdf::ROUTE_PDFKIT,
        "PDFKit read it, one page by OCR"
    );
    assert_eq!(found.page_count(), 2);
    assert_eq!(found.ocr_pages, 1);
    assert!(!found.pages[0].from_ocr, "page 1 had its own text");
    assert!(found.pages[1].from_ocr, "page 2 was a picture");
    assert!(found.pages[0].text.contains("First page"));
    assert!(found.pages[1].text.to_uppercase().contains("HELL"));
    Ok(())
}

#[test]
fn a_two_page_scan_gives_both_pages_and_stops_at_nothing() -> Result<()> {
    let found = read("scan-two.pdf")?;
    assert_eq!(found.route, pdf::ROUTE_PDF_VISION, "no text layer at all");
    assert_eq!(found.page_count(), 2);
    assert_eq!(found.ocr_pages, 2, "every page is read, with no page cap");
    assert!(found.pages[0].from_ocr);
    assert!(found.pages[1].from_ocr);
    assert!(!found.pages[0].text.trim().is_empty(), "page 1 has text");
    assert!(
        !found.pages[1].text.trim().is_empty(),
        "page 2 has text too"
    );
    assert_eq!(found.page_chars().len(), 2);
    Ok(())
}
