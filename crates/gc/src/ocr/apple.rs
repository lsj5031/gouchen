//! Apple Vision through a small Swift helper.
//!
//! The `apple-vision` crate builds here, but it cannot set the recognition
//! languages, and with its default of English only it read the Chinese CV
//! screenshots as bare digits. So this backend drives the same Vision request
//! from a helper binary that does set `recognitionLanguages`, and keeps the
//! helper alive between images: one process reads paths on stdin and writes
//! one JSON line per image.

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use super::{OcrBackend, OcrLine, OcrText};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub struct AppleVision {
    helper: Mutex<Helper>,
}

struct Helper {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
}

#[derive(Deserialize)]
struct Reply {
    ok: bool,
    #[serde(default)]
    lines: Vec<ReplyLine>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
struct ReplyLine {
    text: String,
    confidence: f32,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl AppleVision {
    pub fn new() -> Result<Self> {
        let path = env!("GC_VISION_OCR");
        let mut child = Command::new(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // The helper can name the image it could not read. Its own words are
            // read here and cleaned, never passed straight to our stderr.
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| {
                format!(
                    "cannot start the Apple Vision helper at {path}.\n\
                     It is built from crates/gc/src/ocr/vision.swift by `cargo build`."
                )
            })?;
        if let Some(stderr) = child.stderr.take() {
            // One reader for the life of the helper: a line at a time, cleaned
            // before it reaches our stderr. A quiet helper prints nothing.
            std::thread::spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(|line| line.ok()) {
                    if let Some(clean) = crate::logs::helper_line(line.as_bytes()) {
                        say!(error, "ocr helper: {clean}");
                    }
                }
            });
        }
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("the Apple Vision helper has no stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("the Apple Vision helper has no stdout"))?;
        Ok(Self {
            helper: Mutex::new(Helper {
                child,
                stdin,
                stdout: BufReader::new(stdout),
            }),
        })
    }
}

impl Drop for AppleVision {
    fn drop(&mut self) {
        if let Ok(mut helper) = self.helper.lock() {
            let _ = helper.stdin.write_all("\u{4}\n".as_bytes());
            let _ = helper.child.wait();
        }
    }
}

impl OcrBackend for AppleVision {
    fn name(&self) -> &'static str {
        "apple-vision"
    }

    fn recognize(&self, image: &[u8]) -> Result<OcrText> {
        let path = temp_path(image);
        std::fs::write(&path, image).with_context(|| format!("cannot write {}", path.display()))?;
        let result = self.recognize_path(&path);
        let _ = std::fs::remove_file(&path);
        result
    }
}

impl AppleVision {
    fn recognize_path(&self, path: &std::path::Path) -> Result<OcrText> {
        let mut helper = self
            .helper
            .lock()
            .map_err(|_| anyhow!("the Apple Vision helper stopped"))?;
        writeln!(helper.stdin, "{}", path.display()).context("cannot write to the helper")?;
        helper.stdin.flush().context("cannot flush the helper")?;

        let mut line = String::new();
        if helper
            .stdout
            .read_line(&mut line)
            .context("cannot read from the helper")?
            == 0
        {
            bail!(
                "the Apple Vision helper exited while reading {}",
                path.display()
            );
        }
        let reply: Reply = serde_json::from_str(line.trim())
            .with_context(|| format!("the helper returned a line that is not JSON: {line}"))?;
        if !reply.ok {
            bail!(
                "Apple Vision could not read {}: {}",
                path.display(),
                reply.error.unwrap_or_default()
            );
        }
        Ok(OcrText {
            lines: reply
                .lines
                .into_iter()
                .map(|line| OcrLine {
                    text: line.text,
                    confidence: line.confidence,
                    x: line.x,
                    y: line.y,
                    w: line.w,
                    h: line.h,
                })
                .collect(),
        })
    }
}

/// Vision reads files, not buffers, so the bytes get a short-lived file. The
/// suffix decides nothing for Vision (it sniffs the bytes), but it keeps the
/// temp name readable.
fn temp_path(image: &[u8]) -> std::path::PathBuf {
    let suffix = if image.starts_with(b"\x89PNG") {
        "png"
    } else if image.starts_with(b"\xff\xd8") {
        "jpg"
    } else if image.starts_with(b"GIF8") {
        "gif"
    } else if image.len() > 12 && &image[8..12] == b"WEBP" {
        "webp"
    } else {
        "img"
    };
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("gc-ocr-{}-{n}.{suffix}", std::process::id()))
}
