//! What a log line may hold, and how a log file stays small.
//!
//! A line may carry ids, counts, durations, status codes, a doc_key, a hash,
//! our own reason text and app paths. It may never carry document text, a note
//! or file name, a title, a query, a full URL, a token, or a path inside your
//! home or cloud folders. the log rule states the rule; this module keeps the
//! one place that prints a line, the one place that writes a helper's own
//! words, and the one place that cuts a log file.
//!
//! The stream decides the prefix. A line that goes to a terminal prints as it
//! is, because a person reads it now. A line that goes to a file — `bot.log`,
//! the nightly `YYYY-MM-DD.log`, or stdout or stderr redirected to a file —
//! starts with `2026-12-14 03:00:12 info  `: the local time to the second, then
//! the level, because it is read later. `say!(info, ..)` prints to stdout,
//! `say!(warn, ..)` and `say!(error, ..)` print to stderr.
//!
//! Rotation is a cut in place, never a rename. The launchd jobs write their
//! `StandardOutPath` from a descriptor that launchd opened once and that stays
//! open for the life of the process: it is the same inode, and launchd opens it
//! for append. Renaming the file would move the name and leave that descriptor
//! on the old one, so the new file would stay empty while the disk kept
//! growing. Cutting the file to zero keeps the descriptor writing at the new
//! end; `.1` holds what was there, so the newest lines survive.

use anyhow::{Context, Result};
use std::fs::{self, File, OpenOptions};
use std::io::{IsTerminal, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Rotate a log once it passes this.
pub const LIMIT_BYTES: u64 = 5 * 1024 * 1024;
/// Old copies kept: `.1` is the newest.
pub const KEEP: usize = 3;
/// The most of one helper line that is printed.
const HELPER_LINE_MAX: usize = 200;

/// The three levels a log line can carry. `error` reports a failure, `warn`
/// something expected but wrong (a skip, a retry, a missing export), and
/// `info` everything else.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Level {
    Error,
    Warn,
    Info,
}

impl Level {
    /// The word in the prefix. Five columns keep the text lined up: `error` is
    /// five letters, so `info` and `warn` get two spaces after them.
    pub fn word(self) -> &'static str {
        match self {
            Level::Error => "error",
            Level::Warn => "warn",
            Level::Info => "info",
        }
    }
}

/// `2026-12-14 03:00:12 info  `: the local time to the second, then the level.
pub fn stamp(level: Level) -> String {
    stamp_at(jiff::tz::TimeZone::system(), jiff::Timestamp::now(), level)
}

/// The same prefix for a fixed zone and instant, so a test can pin the text.
pub fn stamp_at(zone: jiff::tz::TimeZone, at: jiff::Timestamp, level: Level) -> String {
    let local = at.to_zoned_datetime(zone);
    format!(
        "{} {:<5} ",
        local.strftime("%Y-%m-%d %H:%M:%S"),
        level.word()
    )
}

/// One whole line, prefix and body: what the day log writes.
pub fn line(level: Level, body: &str) -> String {
    format!("{}{body}", stamp(level))
}

/// Print one line. `info` goes to stdout, `warn` and `error` to stderr. This is
/// the only place in the crate that prints a line, and the only place that
/// decides the prefix: the stream it writes to decides.
pub fn emit(level: Level, args: std::fmt::Arguments) {
    let body = format!("{args}");
    match level {
        Level::Info => {
            let mut out = std::io::stdout();
            let terminal = out.is_terminal();
            let _ = write_to(&mut out, level, terminal, &body);
        }
        Level::Warn | Level::Error => {
            let mut out = std::io::stderr();
            let terminal = out.is_terminal();
            let _ = write_to(&mut out, level, terminal, &body);
        }
    }
}

/// The bytes of one line. `terminal` says where it goes: a terminal gets the
/// body as it is, a file gets the time and the level in front. The flag is a
/// parameter so a test can pin both outcomes without a real terminal. A closed
/// pipe is not a failure, so the caller drops the error.
pub fn write_to<W: std::io::Write>(
    out: &mut W,
    level: Level,
    terminal: bool,
    body: &str,
) -> std::io::Result<()> {
    if terminal {
        writeln!(out, "{body}")
    } else {
        writeln!(out, "{}{body}", stamp(level))
    }
}

/// Print text that is already stamped, such as the output of a nightly step.
pub fn print_raw(text: &str) {
    println!("{text}");
}

/// `say!(info, "...")` prints one line. The three levels are `info`, `warn` and
/// `error`; `info` goes to stdout, the other two to stderr. A terminal shows
/// the line as it is, a file gets `2026-12-14 03:00:12 info  ` in front.
#[macro_export]
macro_rules! say {
    // A blank line is a separator: the prefix, and nothing after it.
    (info,) => {
        $crate::logs::emit($crate::logs::Level::Info, format_args!(""))
    };
    (warn,) => {
        $crate::logs::emit($crate::logs::Level::Warn, format_args!(""))
    };
    (error,) => {
        $crate::logs::emit($crate::logs::Level::Error, format_args!(""))
    };
    (info, $($arg:tt)*) => {
        $crate::logs::emit($crate::logs::Level::Info, format_args!($($arg)*))
    };
    (warn, $($arg:tt)*) => {
        $crate::logs::emit($crate::logs::Level::Warn, format_args!($($arg)*))
    };
    (error, $($arg:tt)*) => {
        $crate::logs::emit($crate::logs::Level::Error, format_args!($($arg)*))
    };
}

/// Rotate the four logs an earlier version left to grow without a bound.
pub fn rotate_known() {
    let Ok(dir) = crate::nightly::log_dir() else {
        return;
    };
    for name in [
        "bot.log",
        "launchd.log",
        "llama-server.log",
        "llama-rerank.log",
    ] {
        if let Err(error) = rotate(&dir.join(name)) {
            // The name, never the path: the test rule holds here too.
            say!(error, "cannot rotate {name}: {error}");
        }
    }
}

pub fn rotate(path: &Path) -> Result<bool> {
    rotate_with(path, LIMIT_BYTES, KEEP)
}

/// Cut one file when it is larger than `limit`, keeping the newest `limit`
/// bytes in `.1` and shifting the older copies down to `.keep`.
pub fn rotate_with(path: &Path, limit: u64, keep: usize) -> Result<bool> {
    let size = match fs::metadata(path) {
        Ok(meta) => meta.len(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error).with_context(|| format!("cannot size {}", path.display()));
        }
    };
    if size <= limit {
        return Ok(false);
    }

    // The newest `limit` bytes are kept. A line cut in half at the front is
    // dropped with the older bytes, so `.1` starts on a whole line.
    let mut file = File::open(path).with_context(|| format!("cannot read {}", path.display()))?;
    file.seek(SeekFrom::Start(size - limit))?;
    let mut tail = Vec::with_capacity(limit as usize);
    file.take(limit).read_to_end(&mut tail)?;
    if let Some(newline) = tail.iter().position(|byte| *byte == b'\n') {
        tail.drain(..=newline);
    }

    let _ = fs::remove_file(part(path, keep));
    for step in (1..keep).rev() {
        let from = part(path, step);
        if from.exists() {
            fs::rename(&from, part(path, step + 1))?;
        }
    }
    fs::write(part(path, 1), &tail)
        .with_context(|| format!("cannot write {}", part(path, 1).display()))?;

    // The cut itself. The writing process keeps its descriptor, and launchd
    // opened it for append, so the next line lands at the new end.
    OpenOptions::new()
        .write(true)
        .open(path)
        .with_context(|| format!("cannot cut {}", path.display()))?
        .set_len(0)?;
    Ok(true)
}

fn part(path: &Path, step: usize) -> PathBuf {
    PathBuf::from(format!("{}.{step}", path.display()))
}

/// What one helper's own stderr may say: its first non-empty line, with every
/// path, URL and quoted file name removed, cut to 200 characters. A helper that
/// printed nothing gives `None`, so a clean run stays silent.
pub fn helper_line(raw: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(raw);
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?
        .to_string();
    let line = without_quoted(&line);
    let mut words: Vec<&str> = Vec::new();
    for word in line.split_whitespace() {
        if word.contains('/') || word.starts_with('~') || looks_like_file(word) {
            words.push("<path>");
        } else {
            words.push(word);
        }
    }
    let line = words.join(" ");
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    Some(line.chars().take(HELPER_LINE_MAX).collect())
}

/// Everything between quotes becomes one marker: a helper often names the file
/// it could not open in quotes.
fn without_quoted(line: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    for ch in line.chars() {
        match ch {
            '"' | '“' | '”' => {
                inside = !inside;
                if !inside {
                    out.push_str(" <path> ");
                }
            }
            _ if inside => {}
            _ => out.push(ch),
        }
    }
    out
}

/// A bare name with a file extension a helper may print without quotes.
fn looks_like_file(word: &str) -> bool {
    let word = word.trim_matches(|c: char| c == ',' || c == ';' || c == ':' || c == ')');
    let Some((stem, extension)) = word.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && matches!(
            extension.to_ascii_lowercase().as_str(),
            "pdf"
                | "png"
                | "jpg"
                | "jpeg"
                | "tif"
                | "tiff"
                | "heic"
                | "bmp"
                | "webp"
                | "txt"
                | "md"
                | "doc"
                | "docx"
                | "rtf"
                | "epub"
                | "zip"
                | "json"
                | "csv"
                | "swift"
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("gc-logs-{}-{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("test.log")
    }

    #[test]
    fn a_rotation_bounds_the_file_and_keeps_the_newest_lines() {
        let path = temp("bound");
        let mut text = String::new();
        for number in 0..40 {
            text.push_str(&format!("line {number:03}\n"));
        }
        fs::write(&path, &text).unwrap();

        assert!(rotate_with(&path, 100, 3).unwrap(), "over the limit");

        let live = fs::read_to_string(&path).unwrap();
        assert_eq!(live.len(), 0, "the live file is cut in place, not renamed");
        let kept = fs::read_to_string(part(&path, 1)).unwrap();
        assert!(
            kept.len() <= 100,
            "the kept part is bounded: {}",
            kept.len()
        );
        assert!(kept.contains("line 039"), "the newest line stays: {kept}");
        assert!(!kept.contains("line 000"), "the oldest line goes");
        assert!(kept.starts_with("line "), "it starts on a whole line");

        // A file under the limit is left alone.
        assert!(!rotate_with(&path, 100, 3).unwrap());

        // Three rotations keep three old copies and no more.
        for _ in 0..4 {
            fs::write(&path, &text).unwrap();
            rotate_with(&path, 100, 3).unwrap();
        }
        for step in 1..=3 {
            assert!(part(&path, step).exists(), ".{step} is kept");
        }
        assert!(!part(&path, 4).exists(), "a fourth copy is not made");
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_writer_that_holds_the_file_open_keeps_writing_after_a_rotation() {
        let path = temp("append");
        let mut writer = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        writer.write_all(&b"older line\n".repeat(40)).unwrap();
        writer.flush().unwrap();

        rotate_with(&path, 100, 3).unwrap();
        writer.write_all(b"after the cut\n").unwrap();
        writer.flush().unwrap();
        drop(writer);

        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(
            text, "after the cut\n",
            "an append descriptor writes at the new end, with no hole"
        );
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    /// 2026-12-14 03:00:12 UTC, the example in the log rule.
    const EXAMPLE: i64 = 1_797_217_212;

    #[test]
    fn a_fixed_instant_gives_the_same_prefix_at_every_level() {
        let at = jiff::Timestamp::from_second(EXAMPLE).unwrap();
        let zone = jiff::tz::TimeZone::UTC;
        assert_eq!(
            stamp_at(zone, at, Level::Info),
            "2026-12-14 03:00:12 info  ",
            "the time, then the level, padded so the text lines up"
        );
    }

    #[test]
    fn each_level_puts_its_own_word_in_the_prefix() {
        let at = jiff::Timestamp::from_second(EXAMPLE).unwrap();
        let zone = jiff::tz::TimeZone::UTC;
        assert_eq!(
            format!(
                "{}cannot read the file",
                stamp_at(zone.clone(), at, Level::Error)
            ),
            "2026-12-14 03:00:12 error cannot read the file"
        );
        assert_eq!(
            format!(
                "{}the export is missing",
                stamp_at(zone.clone(), at, Level::Warn)
            ),
            "2026-12-14 03:00:12 warn  the export is missing"
        );
        assert_eq!(
            format!(
                "{}gouchen nightly 2026-12-14",
                stamp_at(zone, at, Level::Info)
            ),
            "2026-12-14 03:00:12 info  gouchen nightly 2026-12-14"
        );
    }

    #[test]
    fn a_line_is_the_prefix_and_the_body() {
        assert_eq!(Level::Error.word(), "error");
        assert_eq!(Level::Warn.word(), "warn");
        assert_eq!(Level::Info.word(), "info");
        let at = jiff::Timestamp::from_second(EXAMPLE).unwrap();
        let both = format!(
            "{}{}",
            stamp_at(jiff::tz::TimeZone::UTC, at, Level::Info),
            "done"
        );
        assert!(both.ends_with(" info  done"), "{both}");
    }

    #[test]
    fn the_same_line_is_plain_on_a_terminal_and_prefixed_in_a_file() {
        let body = "0.812  note 2026-01-02  kept text";

        let mut terminal = Vec::new();
        write_to(&mut terminal, Level::Info, true, body).unwrap();
        assert_eq!(
            String::from_utf8(terminal).unwrap(),
            format!("{body}\n"),
            "a person reads the terminal, so no time and no level"
        );

        let mut file = Vec::new();
        write_to(&mut file, Level::Info, false, body).unwrap();
        let file = String::from_utf8(file).unwrap();
        assert!(file.ends_with(&format!("{body}\n")), "{file}");
        let prefix = &file[..file.len() - body.len() - 1];
        assert!(
            prefix.ends_with(" info  "),
            "a file keeps the level: {file}"
        );
        assert_eq!(prefix.len(), 26, "a file keeps the time: {file}");

        // A separator on a terminal is one empty line, and a file keeps its
        // prefix, so no line is a prefix with nothing after it.
        let mut blank = Vec::new();
        write_to(&mut blank, Level::Info, true, "").unwrap();
        assert_eq!(String::from_utf8(blank).unwrap(), "\n");
    }

    #[test]
    fn a_helper_line_keeps_its_reason_and_loses_every_path() {
        let raw = b"/Users/example/Library/CloudStorage/OneDrive/x/y/report 2024.pdf: \
                      PDFKit cannot open \"/Users/example/x.pdf\": no such file\nsecond line\n";
        let line = helper_line(raw).unwrap();
        assert!(!line.contains('/'), "{line}");
        assert!(!line.contains("Users"), "{line}");
        assert!(!line.contains("OneDrive"), "{line}");
        assert!(!line.contains(".pdf"), "{line}");
        assert!(!line.contains("second line"), "first line only: {line}");
        assert!(line.contains("PDFKit cannot open"), "{line}");

        assert!(helper_line(b"").is_none(), "a quiet helper says nothing");
        assert!(helper_line(b"\n\n").is_none());
    }

    #[test]
    fn a_helper_line_is_capped() {
        let raw = format!("{}\n", "word ".repeat(400));
        let line = helper_line(raw.as_bytes()).unwrap();
        assert!(line.chars().count() <= HELPER_LINE_MAX, "{}", line.len());
    }
}
