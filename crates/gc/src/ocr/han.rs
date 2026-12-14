//! A second reader for text that carries Han characters: PP-OCRv6 medium, in
//! process, on ONNX Runtime.
//!
//! Why a second reader: Apple Vision reads Latin well and Chinese labels badly
//! (measured 2026-12-12: `签发机关` as `然发机关`, `持照人签名` as `特照大签名`,
//! `国家码` as `国家钙`; a larger render does not help). PP-OCRv6 medium reads four
//! of those six labels right on the same picture.
//!
//! This is not a replacement. Vision stays the first reader, and this one only
//! looks at a page whose Vision text already holds a Han character, because the
//! Latin corpus must keep Vision's speed.
//!
//! The models are the ones LiteParse's `oar-ocr` feature runs, fetched once into
//! `~/.oar` and checked against a pinned sha256 (`oar-ocr`'s own registry). They
//! are separate files under their own licence: PaddleOCR's PP-OCRv6 models,
//! Apache-2.0. `oar-ocr` is Apache-2.0; ONNX Runtime is MIT.

use anyhow::{anyhow, Context, Result};
use image::RgbImage;
use oar_ocr::oarocr::{OAROCRBuilder, OAROCR};

/// The three model files, by the names `oar-ocr`'s registry knows. A bare name
/// means "download it once, verify it, cache it".
pub const DET_MODEL: &str = "pp-ocrv6_medium_det.onnx";
pub const REC_MODEL: &str = "pp-ocrv6_medium_rec.onnx";
pub const DICT: &str = "ppocrv6_dict.txt";

/// Does this text hold at least one Han character? That is the whole rule for
/// when the second reader runs.
pub fn has_han(text: &str) -> bool {
    text.chars().any(is_han)
}

fn is_han(c: char) -> bool {
    matches!(c as u32, 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF)
}

/// How many Han characters a text holds. The fallback guard compares this.
pub fn han_count(text: &str) -> usize {
    text.chars().filter(|c| is_han(*c)).count()
}

/// How far a picture is turned before the second reader sees it.
///
/// The two passport data pages and the certified copy are phone photos taken
/// upside down: a quarter turn at a time, and no other angle. A picture at a
/// slant is not fixed by this; see the OCR notes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Turn {
    /// As it is.
    #[default]
    None,
    /// A quarter turn clockwise.
    Cw90,
    /// Half a turn.
    Cw180,
    /// Three quarter turns clockwise.
    Cw270,
}

impl Turn {
    /// The turns tried, in this order. The picture as it is comes first, so a
    /// page that reads right way up never pays for the other three.
    pub const TRIAL: [Turn; 4] = [Turn::None, Turn::Cw90, Turn::Cw180, Turn::Cw270];

    /// The turn in degrees, which is what the per-page record keeps.
    pub fn degrees(self) -> u16 {
        match self {
            Turn::None => 0,
            Turn::Cw90 => 90,
            Turn::Cw180 => 180,
            Turn::Cw270 => 270,
        }
    }
}

/// One read of one picture, and the turn that gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Read {
    pub text: String,
    pub turn: Turn,
}

/// How many Han characters Vision must find before a turn is worth trying.
///
/// Below this, the few Han characters on the page are noise: a receipt or an
/// engineering plan that holds one or two glyphs out of a smudge. Measured
/// 2026-12-12: turning such a page picked a scrambled quarter turn on
/// `Scan10082019230957.pdf` because it held the same two characters, and threw
/// away `EIGHTHIRTY COFFEE` and `GST# 102-785-246`. Turning also costs three
/// more reads, and those noise pages are most of a corpus of plans.
pub const MIN_HAN_TO_TURN: usize = 10;

/// Is Vision's text Han-heavy enough for a turn to be a real question?
pub fn worth_turning(vision: &str) -> bool {
    han_count(vision) >= MIN_HAN_TO_TURN
}

/// What a second read over the four turns gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trial {
    /// Text that may replace Vision's, and the turn it came from.
    Taken(Read),
    /// The page did not read, and it holds too few Han characters for a turn to
    /// mean anything. The caller keeps Vision's text and tries no turn.
    TooFewHan { vision_han: usize },
    /// No turn gave usable text. `best` is the turn with the most Han
    /// characters, kept for the log; the caller keeps Vision's text.
    Rejected {
        best: Turn,
        best_han: usize,
        vision_han: usize,
    },
}

/// How good one read is against what Vision read: the Han characters the two
/// share, then the Han characters the read holds. A sideways page read right
/// way up shares most of Vision's characters and holds more of its own; a
/// scrambled read shares few and holds few.
pub fn score(vision: &str, candidate: &str) -> (usize, usize) {
    let mut left: std::collections::HashMap<char, usize> = std::collections::HashMap::new();
    for c in vision.chars().filter(|c| is_han(*c)) {
        *left.entry(c).or_default() += 1;
    }
    let mut shared = 0;
    for c in candidate.chars().filter(|c| is_han(*c)) {
        if let Some(count) = left.get_mut(&c) {
            if *count > 0 {
                *count -= 1;
                shared += 1;
            }
        }
    }
    (shared, han_count(candidate))
}

/// Decode a picture (PNG, JPEG, TIFF, WebP, BMP, GIF) into pixels. One decode
/// serves the four turns.
pub fn decode(image: &[u8]) -> Result<RgbImage> {
    let decoded = image::load_from_memory(image)
        .context("the second reader cannot decode this picture")?
        .to_rgb8();
    let (width, height) = decoded.dimensions();
    if width == 0 || height == 0 {
        return Err(anyhow!("the picture has no pixels"));
    }
    Ok(decoded)
}

fn turned(image: &RgbImage, turn: Turn) -> RgbImage {
    match turn {
        Turn::None => image.clone(),
        Turn::Cw90 => image::imageops::rotate90(image),
        Turn::Cw180 => image::imageops::rotate180(image),
        Turn::Cw270 => image::imageops::rotate270(image),
    }
}

/// Is the second reader's text usable next to what Vision read?
///
/// It must hold Han characters, and it must not lose more than a tenth of them
/// against Vision. A rotated or partly unreadable page comes back as a few
/// scraps (measured: 61 Han against Vision's 128 on the sideways passport
/// copy), and those scraps must not replace the page.
pub fn usable(vision: &str, second: &str) -> bool {
    let second_han = han_count(second);
    if second_han == 0 {
        return false;
    }
    let vision_han = han_count(vision);
    second_han * 10 >= vision_han * 9
}

/// The PP-OCRv6 medium reader. It is opened once per process and shared: the
/// models are about 140 MB in memory, and loading them is the only cost that
/// repeats. A run that never sees a Han page never loads anything.
pub struct HanReader {
    engine: OAROCR,
}

static OPENED: std::sync::OnceLock<Result<HanReader, String>> = std::sync::OnceLock::new();

/// The one reader of this process. A load that failed is remembered as a
/// failure, so a corpus of Han pages does not retry the models page by page.
pub fn open_once() -> Result<&'static HanReader> {
    match OPENED.get_or_init(|| HanReader::open().map_err(|error| format!("{error:#}"))) {
        Ok(reader) => Ok(reader),
        Err(reason) => Err(anyhow!("{reason}")),
    }
}

impl HanReader {
    /// Load the models. The first call on a machine downloads them into
    /// `~/.oar` (about 140 MB) and checks every file against its sha256.
    pub fn open() -> Result<Self> {
        let engine = OAROCRBuilder::new(DET_MODEL, REC_MODEL, DICT)
            // One page, one region at a time: 16 GB has to hold the process,
            // the corpus and the bot at once. Measured peak 1.5 GB.
            .image_batch_size(1)
            .region_batch_size(1)
            .build()
            .with_context(|| {
                format!(
                    "cannot load the PP-OCRv6 medium models ({DET_MODEL}, {REC_MODEL}, {DICT}). \
                     The first run downloads them into ~/.oar; if that is blocked, the page \
                     keeps the Vision text."
                )
            })?;
        Ok(Self { engine })
    }

    /// Read one picture (PNG, JPEG, TIFF, WebP, BMP, GIF) and return its lines
    /// in reading order.
    pub fn read(&self, image: &[u8]) -> Result<String> {
        self.read_turned(&decode(image)?, Turn::None)
    }

    /// Read one picture at one turn.
    pub fn read_turned(&self, image: &RgbImage, turn: Turn) -> Result<String> {
        let results = self
            .engine
            .predict(vec![turned(image, turn)])
            .map_err(|error| anyhow!("PP-OCRv6 failed: {error}"))?;
        let mut lines: Vec<String> = Vec::new();
        for result in results {
            for region in result.text_regions {
                if let Some(text) = region.text {
                    let text = text.trim().to_string();
                    if !text.is_empty() {
                        lines.push(text);
                    }
                }
            }
        }
        Ok(lines.join("\n"))
    }

    /// Read one picture, turning it only when it does not read right way up.
    ///
    /// The first read is the picture as it is, and it is enough unless its text
    /// fails the guard against `vision`. Then the three quarter turns are tried
    /// and the best is picked by [`score`]; the guard applies to that best read
    /// too, so a turned page is never worse than the page is today.
    pub fn trial(&self, image: &RgbImage, vision: &str) -> Result<Trial> {
        let mut best: Option<(Read, (usize, usize))> = None;
        for turn in Turn::TRIAL {
            let text = self.read_turned(image, turn)?;
            if turn == Turn::None && usable(vision, &text) {
                return Ok(Trial::Taken(Read { text, turn }));
            }
            if turn == Turn::None && !worth_turning(vision) {
                return Ok(Trial::TooFewHan {
                    vision_han: han_count(vision),
                });
            }
            let score = score(vision, &text);
            if best.as_ref().is_none_or(|(_, top)| score > *top) {
                best = Some((Read { text, turn }, score));
            }
        }
        let Some((read, _)) = best else {
            return Err(anyhow!("no turn of the page was read"));
        };
        if usable(vision, &read.text) {
            Ok(Trial::Taken(read))
        } else {
            Ok(Trial::Rejected {
                best: read.turn,
                best_han: han_count(&read.text),
                vision_han: han_count(vision),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latin_text_is_never_sent_to_the_second_reader() {
        assert!(!has_han("Summerland Primary School, Room 17"));
        assert!(!has_han(""));
        assert!(has_han("安嵐卓遠有限公司"));
        assert!(has_han("INLAND REVENUE DEPARTMENT 税務局"));
    }

    #[test]
    fn scraps_do_not_replace_a_page() {
        // Measured on the sideways certified copy: Vision 128 Han, PP-OCR 61.
        assert!(!usable(
            "安嵐卓遠有限公司 劉仕俊 税務局 收信 取解件 持後 恒富智信",
            "对年 品房 全换房都"
        ));
        // A page the second reader reads whole is taken.
        assert!(usable(
            "然发机关 特照大签名 妹名 神别 国家钙 冬发苷期",
            "签发机关 持照人签名 姓名 性别 国家码 签发日期"
        ));
        // Nothing back is never usable.
        assert!(!usable("安嵐卓遠有限公司", ""));
    }

    #[test]
    fn han_count_ignores_latin() {
        assert_eq!(han_count("ABC 123 安嵐"), 2);
        assert_eq!(han_count("nothing here"), 0);
    }

    #[test]
    fn a_page_with_a_smudge_of_han_is_not_turned() {
        // Measured: a receipt with two Han characters out of noise.
        assert!(!worth_turning("EIGHTHIRTY COFFEE GST# 102-785-246 常"));
        // The passport data page and the certified copy.
        assert!(worth_turning(&"安".repeat(MIN_HAN_TO_TURN)));
    }

    #[test]
    fn a_turn_is_a_quarter_of_the_page() {
        let degrees: Vec<u16> = Turn::TRIAL.iter().map(|turn| turn.degrees()).collect();
        assert_eq!(degrees, vec![0, 90, 180, 270]);
        assert_eq!(Turn::default(), Turn::None);
    }

    #[test]
    fn a_turned_read_is_scored_by_the_han_it_shares() {
        // Measured shape of the upside-down passport page: Vision read the
        // digits and the wrong labels; the page turned right way up reads both.
        let vision = "然发机关 特照大签名 妹名 神别 国家钙 冬发苷期 05 AUG 2011";
        let upright = "签发机关 持照人签名 姓名 性别 国家码 签发日期 05 AUG 2011";
        let scrambled = "对年 品房 全换房都";
        assert_eq!(score(vision, upright), (12, 20));
        assert_eq!(score(vision, scrambled).0, 0);
        assert!(score(vision, upright) > score(vision, scrambled));
    }
}
