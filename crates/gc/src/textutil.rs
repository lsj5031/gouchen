//! The tool that reads `.doc` and `.rtf`: `textutil`, from macOS.
//!
//! macOS ships `textutil`, which converts Word 97 `.doc`, `.rtf` and other
//! formats to plain text: `textutil -convert txt -stdout <file>`. It does that
//! with no crate and no Python in this tree, and it is the answer for both
//! formats: a correct `.rtf` reader would need control words, font tables, the
//! `\'hh` bytes of a code page and the `\uNNNN?` fallbacks, which is the work
//! `textutil` already does on this platform.
//!
//! A `.rtf` written by this repository's own tools is the easy case; the files
//! on disk here come from Word, WPS and a phone, and a small decoder that is
//! wrong on one of them would index a document without its text and say
//! nothing. So the tool is used for both, and a machine without the tool reports
//! a skip with a reason.
//!
//! The tool is looked for once per process. `GC_TEXTUTIL` names another copy,
//! and a path that is not a file means the tool is not there: a test uses that
//! to prove the skip.

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

/// Where macOS keeps it.
pub const DEFAULT: &str = "/usr/bin/textutil";
/// `content_versions.extractor` for a `.doc` or `.rtf` read this way.
pub const EXTRACTOR: &str = "textutil";
/// `content_versions.extractor_version` for the same.
pub const VERSION: &str = "macos-1";

/// The tool, checked once. `None` means this machine has no tool, and the file
/// is a skip with a reason, never an empty document.
pub fn path() -> Option<&'static Path> {
    static TOOL: OnceLock<Option<PathBuf>> = OnceLock::new();
    TOOL.get_or_init(|| {
        let wanted = std::env::var_os("GC_TEXTUTIL")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT));
        wanted.is_file().then_some(wanted)
    })
    .as_deref()
}

/// Is a reader for `.doc` and `.rtf` on this machine?
pub fn available() -> bool {
    path().is_some()
}

/// The plain text of one `.doc` or `.rtf` file on disk.
pub fn to_text(file: &Path) -> Result<String> {
    let Some(tool) = path() else {
        bail!("textutil is not on this machine ({DEFAULT})");
    };
    let out = Command::new(tool)
        .arg("-convert")
        .arg("txt")
        .arg("-stdout")
        .arg(file)
        .output()
        .with_context(|| format!("cannot run {}", tool.display()))?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        bail!(
            "{}: textutil failed: {}",
            file.display(),
            why.trim().lines().next().unwrap_or("no reason given")
        );
    }
    let text = String::from_utf8(out.stdout)
        .with_context(|| format!("{}: textutil wrote text that is not UTF-8", file.display()))?;
    Ok(one_line_ending(&text))
}

/// The text of the same file held in memory, as an upload or an archive member
/// is. The bytes go to a temporary file, because the tool reads a file, and the
/// file is removed whatever the tool says.
pub fn to_text_of(bytes: &[u8], name: &str) -> Result<String> {
    let ext = Path::new(name)
        .extension()
        .map(|ext| ext.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let stamp = format!("{:x}", Sha256::digest(bytes));
    let temp = std::env::temp_dir().join(format!(
        "gc-textutil-{}-{}.{ext}",
        std::process::id(),
        &stamp[..16]
    ));
    std::fs::write(&temp, bytes).with_context(|| format!("cannot write {}", temp.display()))?;
    let out = to_text(&temp);
    let _ = std::fs::remove_file(&temp);
    out
}

/// One line ending throughout: the tool keeps the carriage returns a Word file
/// carries. `\u{feff}` is a byte order mark and is not text.
fn one_line_ending(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\u{feff}', "")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_carriage_return_becomes_a_newline() {
        assert_eq!(one_line_ending("a\r\nb\rc"), "a\nb\nc");
    }

    /// A real `.rtf` from this tree: the escapes, the font table and the `\uNNNN?`
    /// fallbacks must not reach the text.
    #[test]
    fn an_rtf_gives_its_text_without_control_words() {
        if !available() {
            say!(
                warn,
                "no textutil here: the rtf read is not measured on this machine"
            );
            return;
        }
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/office/note.rtf");
        let text = to_text(&fixture).unwrap();
        assert!(text.contains("Metro Water Bill"), "{text}");
        assert!(text.contains("水费单"), "{text}");
        assert!(!text.contains("\\fonttbl"), "{text}");
        assert!(!text.contains("\\par"), "{text}");
        assert!(!text.contains("\\u"), "{text}");
    }
}
