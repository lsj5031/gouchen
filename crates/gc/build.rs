//! Builds the two Swift helpers on macOS: the Apple Vision OCR reader and the
//! PDFKit page reader. The Rust side talks to each over a pipe, so it needs no
//! Objective-C.

use std::path::PathBuf;
use std::process::Command;

/// `(source, output name, env var the Rust side reads)`
const HELPERS: [(&str, &str, &str); 2] = [
    ("src/ocr/vision.swift", "gc-vision-ocr", "GC_VISION_OCR"),
    ("src/ocr/pdf.swift", "gc-pdfkit", "GC_PDFKIT"),
];

fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "macos" {
        // No Apple Vision or PDFKit here. `ocr::open` and `pdf::read` report the
        // missing route at run time; a build-time error would make the crate
        // unbuildable elsewhere.
        return;
    }

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR is set by cargo"));
    for (source, name, env_var) in HELPERS {
        println!("cargo:rerun-if-changed={source}");
        let helper = out_dir.join(name);
        let status = Command::new("swiftc")
            .args(["-O", source, "-o"])
            .arg(&helper)
            .status();

        match status {
            Ok(status) if status.success() => {
                println!("cargo:rustc-env={env_var}={}", helper.display());
            }
            Ok(status) => panic!("swiftc failed with {status} for {source}; Apple PDFKit and Vision need the Xcode SDK"),
            Err(e) => panic!("cannot run swiftc ({e}); install the Xcode command line tools"),
        }
    }
}
