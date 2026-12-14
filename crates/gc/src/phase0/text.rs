//! Small text helpers for the throwaway Phase 0 index.

/// Han characters in the main CJK blocks.
pub fn is_han(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x2FA1F
    )
}

/// Returns (Han characters, characters that are not whitespace).
pub fn counts(text: &str) -> (usize, usize) {
    let mut han = 0;
    let mut chars = 0;
    for c in text.chars() {
        if c.is_whitespace() {
            continue;
        }
        chars += 1;
        if is_han(c) {
            han += 1;
        }
    }
    (han, chars)
}

/// Crude HTML to text: drop tags, decode the common entities.
pub fn strip_html(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'");

    let mut tidy = String::with_capacity(decoded.len());
    let mut blank_lines = 0;
    for line in decoded.lines() {
        let line = line.trim_end();
        if line.trim().is_empty() {
            blank_lines += 1;
            if blank_lines > 1 {
                continue;
            }
        } else {
            blank_lines = 0;
        }
        tidy.push_str(line);
        tidy.push('\n');
    }
    tidy.trim().to_string()
}

fn is_url(s: &str) -> bool {
    let s = s.trim();
    (s.starts_with("http://") || s.starts_with("https://")) && !s.chars().any(char::is_whitespace)
}

/// URLs in the text: `http(s)://` runs, so Markdown, HTML and bare links all land.
pub fn urls(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 8 < bytes.len() {
        let start = bytes[i..].starts_with(b"http://") || bytes[i..].starts_with(b"https://");
        if !start {
            i += 1;
            continue;
        }
        let mut end = i;
        while end < bytes.len() {
            let c = bytes[end] as char;
            if c.is_whitespace() || matches!(c, ')' | ']' | '"' | '\'' | '>' | '<' | '。' | '）')
            {
                break;
            }
            end += 1;
        }
        if let Some(url) = text.get(i..end) {
            found.push(url.to_string());
        }
        i = end.max(i + 1);
    }
    found
}

fn strip_list_marker(line: &str) -> &str {
    let t = line.trim_start();
    let t = t.trim_start_matches(['-', '*', '+', '>', ' ']);
    let digits = t.trim_start_matches(|c: char| c.is_ascii_digit());
    let t = if digits.len() != t.len() {
        digits.trim_start_matches(['.', ')', ' '])
    } else {
        t
    };
    t.trim()
}

fn line_is_link(line: &str) -> bool {
    if let Some(rest) = line.strip_prefix('[') {
        if let Some((_label, after)) = rest.split_once("](") {
            if let Some((url, tail)) = after.split_once(')') {
                if is_url(url) && tail.trim().is_empty() {
                    return true;
                }
            }
        }
    }
    let lower = line.to_ascii_lowercase();
    if lower.starts_with("<a ") && lower.ends_with("</a>") {
        return true;
    }
    is_url(line.trim_end_matches([',', '.', ';', '。']))
}

/// One link destination, with the label it was saved under when the text had
/// one. A bare URL has no label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub url: String,
    pub label: Option<String>,
}

fn markdown_link(line: &str) -> Option<Link> {
    let rest = line.strip_prefix('[')?;
    let (label, after) = rest.split_once("](")?;
    let (url, tail) = after.split_once(')')?;
    if !is_url(url) || !tail.trim().is_empty() {
        return None;
    }
    Some(Link {
        url: url.trim().to_string(),
        label: Some(label.trim().to_string()).filter(|l| !l.is_empty()),
    })
}

fn html_link(line: &str) -> Option<Link> {
    let lower = line.to_ascii_lowercase();
    let start = lower.find("<a ")?;
    let href_at = lower[start..].find("href=")? + start;
    let rest = line.get(href_at + 5..)?;
    let quote = rest.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let rest = rest.strip_prefix(quote)?;
    let end = rest.find(quote)?;
    let url = &rest[..end];
    if !is_url(url) {
        return None;
    }
    let label = rest[end..]
        .split_once('>')
        .map(|(_, after)| after.split("</a>").next().unwrap_or("").trim().to_string())
        .filter(|label| !label.is_empty());
    Some(Link {
        url: url.trim().to_string(),
        label,
    })
}

/// Every link destination in the text: Markdown links, HTML anchors and bare
/// URLs. One entry per URL; the first label wins. Labels are kept only when the
/// link is the whole line, which is the bookmark shape.
pub fn links(text: &str) -> Vec<Link> {
    let mut out: Vec<Link> = Vec::new();
    fn push(out: &mut Vec<Link>, link: Link) {
        if link.url.is_empty() {
            return;
        }
        if let Some(existing) = out.iter_mut().find(|seen| seen.url == link.url) {
            if existing.label.is_none() {
                existing.label = link.label;
            }
            return;
        }
        out.push(link);
    }
    for line in text.lines() {
        let line = strip_list_marker(line);
        if let Some(link) = markdown_link(line) {
            push(&mut out, link);
            continue;
        }
        if let Some(link) = html_link(line) {
            push(&mut out, link);
            continue;
        }
        for url in urls(line) {
            push(&mut out, Link { url, label: None });
        }
    }
    out
}

/// The bookmark rule of the plan: a body that is only links, or an empty body
/// with a saved `source_url`. Prose with a link in it is not a bookmark.
pub fn is_bookmark_note(body: &str, source_url: Option<&str>) -> bool {
    if body.trim().is_empty() {
        return matches!(source_url, Some(url) if !url.trim().is_empty());
    }
    is_bookmark(body)
}

/// The same shape a cluster key uses: no spaces, no fragment, no trailing
/// slash, and a lower-case scheme and host.
pub fn canonical_url(url: &str) -> String {
    let trimmed = url.trim();
    let no_fragment = match trimmed.find('#') {
        Some(i) => &trimmed[..i],
        None => trimmed,
    };
    let no_slash = no_fragment.trim_end_matches('/');
    match no_slash.split_once("://") {
        Some((scheme, rest)) => {
            let (host, path) = match rest.find('/') {
                Some(i) => (&rest[..i], &rest[i..]),
                None => (rest, ""),
            };
            format!(
                "{}://{}{}",
                scheme.to_ascii_lowercase(),
                host.to_ascii_lowercase(),
                path.trim_end_matches('/')
            )
        }
        None => no_slash.to_string(),
    }
}

/// Query keys that only track a visit. They never decide which page it is.
const TRACKING_KEYS: &[&str] = &["fbclid", "gclid", "ref", "ref_src"];

/// The URL used to decide that two links name the same page: `canonical_url`
/// with the tracking parameters removed. A real query parameter still counts.
/// A document's own `source_url` is stored as it came in; this is for matching.
pub fn match_url(url: &str) -> String {
    let canonical = canonical_url(url);
    let Some((base, query)) = canonical.split_once('?') else {
        return canonical;
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| {
            let key = pair.split('=').next().unwrap_or("").to_ascii_lowercase();
            !(key.starts_with("utm_") || TRACKING_KEYS.contains(&key.as_str()))
        })
        .collect();
    if kept.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{}", kept.join("&"))
    }
}

/// The hostname to show beside a bookmark: no scheme, no `www.`, no path.
pub fn host_of(url: &str) -> String {
    let trimmed = url.trim();
    let rest = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let host = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .rsplit('@')
        .next()
        .unwrap_or("")
        .trim_start_matches("www.");
    host.to_string()
}

/// A `data:` URI is the page's own image bytes written into the text. Nothing
/// reads them: no reader OCRs them, and they are not an attachment. Drop each
/// one before the body is measured, chunked or searched.
fn strip_data_uris(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("data:") {
        out.push_str(&rest[..at]);
        let after = &rest[at + 5..];
        let header = after.find(',').map(|comma| &after[..comma]);
        let uri = header.is_some_and(|header| {
            !header.is_empty()
                && header.len() <= 120
                && header.starts_with(|c: char| c.is_ascii_alphanumeric())
                && header.contains('/')
                && header.chars().all(|c| {
                    c.is_ascii_alphanumeric()
                        || matches!(c, '/' | '+' | '-' | '.' | ';' | '=' | '_')
                })
        });
        match (uri, header) {
            (true, Some(header)) => {
                let start = at + 5 + header.len() + 1;
                let payload = &rest[start..];
                let end = start
                    + payload
                        .find(|c: char| {
                            !(c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | '-' | '_'))
                        })
                        .unwrap_or(payload.len());
                out.push(' ');
                rest = &rest[end..];
            }
            _ => {
                out.push_str("data:");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// `![](...)` is what an image leaves behind: no description, and after a
/// `data:` URI is gone, no destination either. Drop the whole marker.
fn strip_empty_images(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("![](") {
        out.push_str(&rest[..at]);
        match rest[at + 4..].find(')') {
            Some(end) => {
                out.push(' ');
                rest = &rest[at + 4 + end + 1..];
            }
            None => {
                out.push_str("![](");
                rest = &rest[at + 4..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// A destination a menu line can point at. A clipper writes relative links as
/// well as absolute ones: `/home`, `/i/chat` and `#` are chrome too.
fn is_link_target(target: &str) -> bool {
    let target = target.trim();
    target.starts_with("http://")
        || target.starts_with("https://")
        || target.starts_with('/')
        || target.starts_with('#')
        || target.starts_with("mailto:")
}

/// A line that holds only links and the marks between them. `line_is_link`
/// covers the absolute cases; this adds the relative links a page menu uses.
fn line_is_furniture(line: &str) -> bool {
    let line = strip_list_marker(line);
    if line_is_link(line) {
        return true;
    }
    let mut rest = line;
    let mut links = 0;
    loop {
        rest = rest.trim_start_matches(|c: char| {
            c.is_whitespace() || matches!(c, '·' | '|' | ',' | ';' | '-' | '–' | '—' | '•')
        });
        if rest.is_empty() {
            return links > 0;
        }
        let opened = rest.strip_prefix('[').or_else(|| rest.strip_prefix("!["));
        if let Some(inner) = opened {
            let link = inner
                .split_once("](")
                .and_then(|(_label, after)| after.split_once(')'))
                .filter(|(target, _)| is_link_target(target));
            match link {
                Some((_, after)) => {
                    rest = after;
                    links += 1;
                    continue;
                }
                None => return false,
            }
        }
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        if !is_link_target(&rest[..end]) {
            return false;
        }
        rest = &rest[end..];
        links += 1;
    }
}

/// A line that holds only a link is page furniture: a menu, a footer, the list
/// of related posts. Prose, and a line with any other text, stays as it is.
fn drop_link_lines(text: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    let mut blank = false;
    for line in text.lines() {
        let trimmed = strip_list_marker(line);
        if trimmed.is_empty() {
            if !blank && !kept.is_empty() {
                kept.push("");
                blank = true;
            }
            continue;
        }
        if line_is_furniture(trimmed) {
            continue;
        }
        kept.push(line.trim_end());
        blank = false;
    }
    while kept.last().is_some_and(|line| line.is_empty()) {
        kept.pop();
    }
    kept.join("\n")
}

/// The body a source stores: no inline image bytes, no image marker with an
/// empty description, and no line that is only a link. A body of nothing else
/// becomes empty, and then it makes no passages.
pub fn clean_body(text: &str) -> String {
    drop_link_lines(&strip_empty_images(&strip_data_uris(text)))
}

/// True when every non-empty line is only a link (Markdown, HTML anchor, or bare
/// URL), with optional list markers. That is the bookmark shape in the plan.
pub fn is_bookmark(body: &str) -> bool {
    let mut seen = false;
    for line in body.lines() {
        let line = strip_list_marker(line);
        if line.is_empty() {
            continue;
        }
        if !line_is_link(line) {
            return false;
        }
        seen = true;
    }
    seen
}
