//! Reader for a Vesper backup JSON: `feeds`, `folders`, `articles`, `settings`.
//!
//! The file is not always valid JSON. Truncated snippets end mid-emoji, which
//! leaves a lone surrogate escape such as `\ud83c`. Those escapes are replaced
//! with U+FFFD before parsing, and the count is reported.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::Path;

#[derive(Debug, Deserialize)]
pub struct Backup {
    #[serde(default)]
    pub version: Option<u32>,
    #[serde(default)]
    pub timestamp: Option<i64>,
    #[serde(default)]
    pub feeds: Vec<Feed>,
    #[serde(default)]
    pub articles: Vec<Article>,
}

#[derive(Debug, Deserialize)]
pub struct Feed {
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Article {
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub feed_id: i64,
    #[serde(default)]
    pub guid: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub link: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub snippet: String,
    #[serde(default)]
    pub author: serde_json::Value,
    #[serde(default)]
    pub iso_date: Option<String>,
    #[serde(default)]
    pub read: i64,
    #[serde(default)]
    pub starred: i64,
    #[serde(default)]
    pub words: serde_json::Value,
}

fn hex4(chars: &[char]) -> Option<u32> {
    let mut value = 0;
    for c in chars {
        value = value * 16 + c.to_digit(16)?;
    }
    Some(value)
}

/// Replace half of an emoji pair (`\ud83c` with no `\udc00`..`\udfff` after it)
/// with `\ufffd`. Returns the new text and how many escapes changed.
pub fn sanitize_surrogates(input: &str) -> (String, usize) {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut repairs = 0;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let is_escape = c == '\\' && i + 1 < chars.len() && chars[i + 1] == 'u';
        if is_escape && i + 6 <= chars.len() {
            if let Some(value) = hex4(&chars[i + 2..i + 6]) {
                if (0xD800..=0xDBFF).contains(&value) {
                    let paired = i + 12 <= chars.len()
                        && chars[i + 6] == '\\'
                        && chars[i + 7] == 'u'
                        && hex4(&chars[i + 8..i + 12])
                            .is_some_and(|low| (0xDC00..=0xDFFF).contains(&low));
                    if !paired {
                        out.push_str("\\uFFFD");
                        repairs += 1;
                        i += 6;
                        continue;
                    }
                } else if (0xDC00..=0xDFFF).contains(&value) {
                    out.push_str("\\uFFFD");
                    repairs += 1;
                    i += 6;
                    continue;
                }
            }
        }
        out.push(c);
        i += 1;
    }
    (out, repairs)
}

pub fn load(path: &Path) -> Result<(Backup, usize)> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read Vesper backup {}", path.display()))?;
    let (fixed, repairs) = sanitize_surrogates(&raw);
    let backup: Backup = serde_json::from_str(&fixed)
        .with_context(|| format!("cannot parse Vesper backup {} as JSON", path.display()))?;
    Ok((backup, repairs))
}
