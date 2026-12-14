//! Text from images. One backend today: Apple Vision on macOS.
//!
//! The archive keeps its pictures in many formats and the OCR text has to be
//! searchable next to the picture, so the trait takes bytes and returns text
//! with one box per line. A second backend (an ONNX one, say) can be added
//! without touching the command.

use anyhow::{bail, Result};

pub mod han;
pub mod scan;
pub mod store;

#[cfg(target_os = "macos")]
mod apple;

pub mod run;

/// One recognised line, in image coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct OcrLine {
    pub text: String,
    pub confidence: f32,
    /// Box in 0..=1 image coordinates, origin at the bottom left (Vision's convention).
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct OcrText {
    pub lines: Vec<OcrLine>,
}

impl OcrText {
    /// Lines in reading order, one per line.
    pub fn text(&self) -> String {
        self.lines
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn is_empty(&self) -> bool {
        self.lines.iter().all(|line| line.text.trim().is_empty())
    }
}

/// Reads text out of one encoded image.
pub trait OcrBackend: Send + Sync {
    fn name(&self) -> &'static str;
    /// `image` is the file's bytes, in any format the backend accepts.
    fn recognize(&self, image: &[u8]) -> Result<OcrText>;
}

/// Backends this build can offer.
pub fn available() -> &'static [&'static str] {
    #[cfg(target_os = "macos")]
    {
        &["apple-vision"]
    }
    #[cfg(not(target_os = "macos"))]
    {
        &[]
    }
}

/// Open the named backend. `None` means the default for this platform.
///
/// There is no fallback: a request for a missing backend, or a build with no
/// backend at all, is an error with the reason in it.
pub fn open(name: Option<&str>) -> Result<Box<dyn OcrBackend>> {
    let Some(name) = name else {
        return match available().first() {
            Some(default) => open(Some(default)),
            None => bail!(
                "no OCR backend is built into this version of gouchen.\n\
                 Apple Vision needs macOS. On another system add an OCR backend and set\n\
                 `ocr_backend` in sources.yaml. There is no silent fallback."
            ),
        };
    };

    match name {
        "apple-vision" => {
            #[cfg(target_os = "macos")]
            {
                Ok(Box::new(apple::AppleVision::new()?))
            }
            #[cfg(not(target_os = "macos"))]
            {
                bail!(
                    "OCR backend `apple-vision` needs macOS, and this build has no others.\n\
                     Set `ocr_backend` in sources.yaml to a backend this build has, or run on macOS.\n\
                     There is no silent fallback."
                )
            }
        }
        other => bail!(
            "unknown OCR backend `{other}`. This build has: {}.\n\
             Set `ocr_backend` in sources.yaml.",
            if available().is_empty() {
                "none".to_string()
            } else {
                available().join(", ")
            }
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_backend_names_the_alternatives() {
        let message = match open(Some("tesseract")) {
            Ok(_) => panic!("an unknown backend must not open"),
            Err(e) => e.to_string(),
        };
        assert!(message.contains("tesseract"), "{message}");
        assert!(
            message.contains("apple-vision") || message.contains("none"),
            "{message}"
        );
    }

    #[test]
    fn empty_text_is_reported() {
        let text = OcrText::default();
        assert!(text.is_empty());
        assert_eq!(text.text(), "");
    }
}
