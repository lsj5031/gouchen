//! Paging for a bot reply: one message, a window of five hits, two buttons.
//!
//! The query text is kept here, in memory, under a short id, so a button press
//! carries only `p:<id>:<offset>` and never the text. An id lives for a day,
//! and the oldest goes when the store is full.

use anyhow::Result;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::{escape, flatten, score_label, take_chars, Hit, CUT_MARKER, REPLY_LIMIT};
use crate::phase0::embed::Client;
use crate::phase0::search;

/// Hits in one reply. Three, not five: a hit is about 750 characters and so is
/// each neighbour, and 4096 / 5 leaves 819 — enough for the hit, never for one
/// neighbour. Three give each block about 1,280 characters: the hit whole, and
/// what is left of its neighbours.
pub const PAGE: usize = 3;
/// The most the bot will page through. This is N: a window on the results,
/// not the number of results the index holds.
pub const MAX_RESULTS: usize = 50;
/// Candidates each arm returns, as `gc query` does by default.
pub const POOL: usize = 100;
/// Passages shown on each side of a hit.
pub const CONTEXT: usize = 2;
/// What one hit's block should take of a reply. A block of about 600 characters
/// is three or four lines on a phone; the rest of the document is one tap away
/// with `全文 N`.
pub const BLOCK: usize = 600;
/// How far past the cut a figure may sit and still be kept.
const FIGURE_REACH: usize = 40;
/// The fewest characters worth showing of a neighbour. Below this the block
/// shows the hit alone.
const NEIGHBOUR_MIN: usize = 140;
/// The most messages one document may take. A longer document goes out as one
/// `.txt` file and nothing else: a press of `全文 N` must never fill a chat.
pub const DOC_MESSAGES: usize = 2;
/// One message of a document.
pub const DOC_LIMIT: usize = 3_900;
/// How long a stored query waits for a button press.
pub const TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// The most stored queries. The oldest goes first.
pub const MAX_IDS: usize = 200;
/// The plain message for a button whose query is gone.
pub const EXPIRED: &str = "这条查询已过期，请重新发送。";

/// The one button every reply carries: clean this chat's recorded messages now.
pub const CLEAN: &str = "c";
pub const CLEAN_LABEL: &str = "🧹 清理消息";

/// The part of the result list one reply shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    /// Rank of the first hit, from 0.
    pub start: usize,
    /// Rank after the last hit: the window is `start..end`.
    pub end: usize,
    /// `min(MAX_RESULTS, results after collapse)`.
    pub total: usize,
    /// The offset asked for was past the last page, and the window moved back.
    pub clamped: bool,
}

pub fn pages(total: usize) -> usize {
    total.div_ceil(PAGE)
}

/// The window for an offset. An offset past the end gives the last page, with
/// `clamped` set so the reply can say so.
pub fn window(offset: usize, total: usize) -> Window {
    if total == 0 {
        return Window {
            start: 0,
            end: 0,
            total: 0,
            clamped: false,
        };
    }
    let last = (pages(total) - 1) * PAGE;
    let start = offset.min(last);
    // Offsets are multiples of PAGE; an odd one still lands on a page edge.
    let start = start - start % PAGE;
    Window {
        start,
        end: (start + PAGE).min(total),
        total,
        clamped: offset > last,
    }
}

/// The window of the first reply.
pub fn first(total: usize) -> Window {
    window(0, total)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Button {
    pub text: String,
    pub data: String,
}

/// One row of buttons, or nothing when every hit fits in one page. A button
/// is there only when a page exists in that direction.
pub fn keyboard(id: &str, w: Window) -> Option<Vec<Vec<Button>>> {
    keyboard_with(id, w, 0)
}

/// The rows of buttons: one per shown hit, opening the whole document, then the
/// paging row when there is more than one page.
pub fn keyboard_with(id: &str, w: Window, shown: usize) -> Option<Vec<Vec<Button>>> {
    let mut rows = Vec::new();
    if shown > 0 {
        rows.push(
            (0..shown)
                .map(|index| Button {
                    text: format!("全文 {}", index + 1),
                    // The rank in the whole list, not the place on this page:
                    // `全文 1` on the second page opens hit 1 + PAGE, and a
                    // button from an old message still opens its own hit.
                    data: format!("d:{id}:{}", w.start + index),
                })
                .collect(),
        );
    }
    let paging = keyboard_paging(id, w);
    if let Some(paging) = paging {
        rows.push(paging);
    }
    if rows.is_empty() {
        None
    } else {
        Some(rows)
    }
}

fn keyboard_paging(id: &str, w: Window) -> Option<Vec<Button>> {
    if pages(w.total) <= 1 {
        return None;
    }
    let mut row = Vec::new();
    if w.start > 0 {
        row.push(Button {
            text: "◀ 上一页".to_string(),
            data: format!("p:{id}:{}", w.start - PAGE),
        });
    }
    if w.end < w.total {
        row.push(Button {
            text: "下一页 ▶".to_string(),
            data: format!("p:{id}:{}", w.end),
        });
    }
    if row.is_empty() {
        return None;
    }
    Some(row)
}

/// The same row, as Telegram's `reply_markup`. An empty keyboard takes the
/// buttons off a message.
pub fn markup(id: &str, w: Window) -> Option<Value> {
    markup_with(id, w, 0)
}

pub fn markup_with(id: &str, w: Window, shown: usize) -> Option<Value> {
    let rows = keyboard_with(id, w, shown)?;
    let rows: Vec<Value> = rows
        .iter()
        .map(|row| {
            Value::Array(
                row.iter()
                    .map(|button| json!({"text": button.text, "callback_data": button.data}))
                    .collect(),
            )
        })
        .collect();
    Some(json!({ "inline_keyboard": rows }))
}

/// What a callback carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Callback {
    Page {
        id: String,
        offset: usize,
    },
    /// Open the whole document of the hit at this rank in the list, from 0.
    Doc {
        id: String,
        rank: usize,
    },
    /// Clean this chat's recorded messages now.
    Clean,
    Unknown,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 16 && id.chars().all(|c| c.is_ascii_hexdigit())
}

/// `p:<id>:<offset>`, `d:<id>:<rank>` and the clean button. Anything else is
/// not ours.
pub fn parse(data: &str) -> Callback {
    if data == CLEAN {
        return Callback::Clean;
    }
    if let Some(rest) = data.strip_prefix("d:") {
        let Some((id, rank)) = rest.rsplit_once(':') else {
            return Callback::Unknown;
        };
        if !valid_id(id) {
            return Callback::Unknown;
        }
        let Ok(rank) = rank.parse::<usize>() else {
            return Callback::Unknown;
        };
        return Callback::Doc {
            id: id.to_string(),
            rank,
        };
    }
    let Some(rest) = data.strip_prefix("p:") else {
        return Callback::Unknown;
    };
    let Some((id, offset)) = rest.rsplit_once(':') else {
        return Callback::Unknown;
    };
    if !valid_id(id) {
        return Callback::Unknown;
    }
    let Ok(offset) = offset.parse::<usize>() else {
        return Callback::Unknown;
    };
    if offset % PAGE != 0 {
        return Callback::Unknown;
    }
    Callback::Page {
        id: id.to_string(),
        offset,
    }
}

/// A query that waits for a button, and when it stops waiting.
#[derive(Debug, Clone)]
pub struct Entry {
    pub query: String,
    pub opts: search::Options,
    /// The document key of each hit, in the order the list showed them, so
    /// `全文 N` opens that hit and not whatever a new search would return.
    pub docs: Vec<String>,
    pub expires: Instant,
}

/// The queries that buttons can still reach.
#[derive(Debug, Default)]
pub struct Store {
    entries: VecDeque<(String, Entry)>,
    counter: u64,
}

impl Store {
    pub fn new() -> Self {
        Self::default()
    }

    /// Keep a query and return its id.
    pub fn remember(&mut self, query: &str, opts: search::Options) -> String {
        self.remember_page(query, opts, &[])
    }

    /// Keep a query with the document key of each hit, and return its id. The
    /// id is random, not a counter, so a guess by another chat is not a way to
    /// read a query.
    pub fn remember_page(&mut self, query: &str, opts: search::Options, docs: &[String]) -> String {
        self.expire();
        let id = loop {
            let id = self.fresh_id();
            if !self.entries.iter().any(|(key, _)| *key == id) {
                break id;
            }
        };
        self.entries.push_back((
            id.clone(),
            Entry {
                query: query.to_string(),
                opts,
                docs: docs.to_vec(),
                expires: Instant::now() + TTL,
            },
        ));
        while self.entries.len() > MAX_IDS {
            self.entries.pop_front();
        }
        id
    }

    /// The query for an id, or `None` when it expired or never existed.
    pub fn get(&mut self, id: &str) -> Option<&Entry> {
        self.expire();
        self.entries
            .iter()
            .find(|(key, _)| key == id)
            .map(|(_, entry)| entry)
    }

    /// Replace the document key of each hit with the list of the page the user
    /// is looking at now. A page is a fresh search, so its order can differ
    /// from the first one; the mapping must follow the page, or `全文 N` opens
    /// a document that was never on screen.
    pub fn refresh_docs(&mut self, id: &str, docs: &[String]) {
        if let Some((_, entry)) = self.entries.iter_mut().find(|(key, _)| key == id) {
            entry.docs = docs.to_vec();
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Test hook: make an id look a day old.
    #[cfg(test)]
    pub fn age_out(&mut self, id: &str) {
        if let Some((_, entry)) = self.entries.iter_mut().find(|(key, _)| key == id) {
            entry.expires = Instant::now() - Duration::from_secs(1);
        }
    }

    fn expire(&mut self) {
        let now = Instant::now();
        self.entries.retain(|(_, entry)| entry.expires > now);
    }

    /// Six hex characters from the clock and a counter, mixed with splitmix64.
    fn fresh_id(&mut self) -> String {
        self.counter = self.counter.wrapping_add(1);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let mut x = nanos ^ self.counter.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        x ^= x >> 30;
        x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x ^= x >> 27;
        x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
        x ^= x >> 31;
        format!("{:06x}", x & 0xFF_FFFF)
    }
}

/// The filters a query ran, for the one short line in the reply.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FilterLine {
    pub labels: Vec<String>,
    pub documents: usize,
}

impl FilterLine {
    pub fn line(&self) -> String {
        format!("筛选：{}（{} 份）", self.labels.join("、"), self.documents)
    }
}

/// One query: its hits, and the filter it ran.
#[derive(Debug, Clone, Default)]
pub struct Page {
    pub hits: Vec<Hit>,
    pub filter: Option<FilterLine>,
    /// The document of each hit, so a button can open it without a new search.
    pub docs: Vec<String>,
}

/// The fused list for a query, up to `MAX_RESULTS`, with each cosine. The pool
/// grows when a page needs it, never below `POOL`.
pub fn collect(
    conn: &Connection,
    client: &Client,
    query: &str,
    opts: search::Options,
    offset: usize,
) -> Result<Page> {
    let pool = POOL.max(offset + PAGE);
    let opts = search::Options {
        context: CONTEXT,
        // Every reply uses the reranker; a server that is down or slow keeps
        // the fused order, so the reply is the same as before stage 3.
        rerank: true,
        ..opts
    };
    let result = search::search_with_options(conn, client, query, pool, MAX_RESULTS, opts)?;
    let filter = result.filter.first().map(|_| FilterLine {
        labels: result
            .filter
            .iter()
            .map(|filter| filter.label.clone())
            .collect(),
        documents: result.filter[0].documents,
    });
    let mut hits = Vec::new();
    let mut docs = Vec::new();
    for passage in &result.fused {
        let score = search::cosine_of(conn, &result.query_vector, passage.id)?;
        hits.push(Hit {
            title: passage.title.clone(),
            body: passage.body.clone(),
            score,
            note: passage.note.clone(),
            ordinal: passage.ordinal,
            context: result
                .context
                .get(&passage.id)
                .cloned()
                .unwrap_or_else(|| vec![(passage.ordinal, passage.body.clone())]),
        });
        docs.push(passage.doc_key.clone());
    }
    Ok(Page { hits, filter, docs })
}

/// The reply for one window: `第 a–b 条，共 N 条`, then the hits. Each hit gets
/// an equal share of what the message limit leaves, so five long passages still
/// fit, and a cut passage says it was cut.
pub fn render(hits: &[Hit], w: Window, filter: Option<&FilterLine>) -> String {
    if w.total == 0 {
        return "没有结果。".to_string();
    }
    let mut out = format!("第 {}–{} 条，共 {} 条", w.start + 1, w.end, w.total);
    if w.clamped {
        out.push_str(" · 已回到最后一页");
    }
    if let Some(filter) = filter {
        out.push_str(" · ");
        out.push_str(&filter.line());
    }
    out.push_str("\n\n");

    let heads: Vec<String> = hits
        .iter()
        .enumerate()
        .map(|(i, hit)| {
            let note = match &hit.note {
                Some(note) => format!(" · {}", escape(note)),
                None => String::new(),
            };
            format!(
                "{}. <b>{}</b> — {}{note}\n",
                w.start + i + 1,
                escape(&take_chars(&flatten(&hit.title), 120).0),
                score_label(hit.score)
            )
        })
        .collect();

    let overhead: usize = out.chars().count()
        + heads
            .iter()
            .map(|head| head.chars().count() + 2)
            .sum::<usize>();
    let equal = if heads.is_empty() {
        0
    } else {
        REPLY_LIMIT.saturating_sub(overhead) / heads.len()
    };
    // The default share is short enough to read on a phone, and never more
    // than an equal share of what the message leaves.
    let share = BLOCK.min(equal);
    let room = share.saturating_sub(CUT_MARKER.chars().count() + 1).max(40);

    for (head, hit) in heads.iter().zip(hits) {
        out.push_str(head);
        out.push_str(&escape(&block(hit, room)));
        out.push('\n');
        out.push('\n');
    }

    let mut out = out.trim_end().to_string();
    // The share keeps this from happening, but a very long title could still
    // pass the limit. Cut at a line end so no tag is left open.
    if out.chars().count() > REPLY_LIMIT {
        let keep = REPLY_LIMIT - CUT_MARKER.chars().count() - 1;
        let mut used = 0;
        let mut last_line = 0;
        for (i, ch) in out.char_indices() {
            used += 1;
            if used > keep {
                break;
            }
            if ch == '\n' {
                last_line = i;
            }
        }
        let mut cut = out[..last_line].to_string();
        cut.push('\n');
        cut.push_str(CUT_MARKER);
        out = cut;
    }
    out
}

/// The hit with as many neighbours as fit in `budget`, the hit marked `▸`.
///
/// The hit itself is never cut: if it alone is longer than the budget it comes
/// whole, over budget, and the reply's final trim is the only thing that can
/// shorten it. Neighbours go in nearest first, and when none fits whole the
/// block shows a fragment of the nearest one instead.
fn block(hit: &Hit, budget: usize) -> String {
    let whole = |keep: &[i64]| -> String {
        let mut context: Vec<(i64, String)> = hit
            .context
            .iter()
            .filter(|(ordinal, _)| keep.contains(ordinal))
            .cloned()
            .collect();
        if !context.iter().any(|(ordinal, _)| *ordinal == hit.ordinal) {
            context.push((hit.ordinal, hit.body.clone()));
        }
        context.sort_by_key(|(ordinal, _)| *ordinal);
        search::context_block(&context, hit.ordinal)
    };
    let mut keep = vec![hit.ordinal];
    let mut text = whole(&keep);
    if text.chars().count() > budget {
        // The hit is longer than a whole block. Cut it at a sentence end, and
        // keep a figure that sits just past the cut, so `Total due: $ 184.20`
        // is not lost to the last ten characters.
        return cut_at_sentence(&text, budget);
    }
    let mut kept_any = false;
    for ordinal in candidates(hit) {
        keep.push(ordinal);
        let next = whole(&keep);
        if next.chars().count() <= budget {
            text = next;
            kept_any = true;
        } else {
            keep.pop();
        }
    }
    if kept_any {
        return text;
    }
    let room = budget.saturating_sub(text.chars().count() + 4);
    if room < NEIGHBOUR_MIN {
        return text;
    }
    let nearest = |after: bool| -> Option<String> {
        let piece = hit
            .context
            .iter()
            .filter(|(ordinal, _)| {
                if after {
                    *ordinal > hit.ordinal
                } else {
                    *ordinal < hit.ordinal
                }
            })
            .min_by_key(|(ordinal, _)| if after { *ordinal } else { -*ordinal })
            .map(|(_, body)| body.split_whitespace().collect::<Vec<_>>().join(" "))?;
        Some(piece)
    };
    if let Some(piece) = nearest(true) {
        let (front, _) = take_chars(&piece, room);
        return format!("{text} {}…", front.trim_end());
    }
    if let Some(piece) = nearest(false) {
        let chars: Vec<char> = piece.chars().collect();
        let from = chars.len().saturating_sub(room);
        let tail: String = chars[from..].iter().collect();
        return format!("… {} {text}", tail.trim_start());
    }
    text
}

/// Cut `text` to about `budget` characters at a sentence end, keeping any
/// figure that sits within `FIGURE_REACH` characters past the cut.
pub fn cut_at_sentence(text: &str, budget: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= budget {
        return text.to_string();
    }
    let mut end = budget;
    for index in (budget / 2..budget).rev() {
        if matches!(chars[index], '。' | '！' | '？' | '.' | '!' | '?') {
            end = index + 1;
            break;
        }
    }
    // A figure just past the cut: keep it, and the word it belongs to.
    let reach = (end + FIGURE_REACH).min(chars.len());
    if let Some(figure) = (end..reach).find(|&index| chars[index].is_ascii_digit()) {
        let mut after = figure;
        while after < chars.len() && !chars[after].is_whitespace() {
            after += 1;
        }
        end = after;
    }
    let mut cut: String = chars[..end]
        .iter()
        .collect::<String>()
        .trim_end()
        .to_string();
    cut.push('…');
    cut
}

/// The neighbours to try, nearest first, one from each side in turn.
fn candidates(hit: &Hit) -> Vec<i64> {
    let mut before: Vec<i64> = hit
        .context
        .iter()
        .filter(|(ordinal, _)| *ordinal < hit.ordinal)
        .map(|(ordinal, _)| *ordinal)
        .collect();
    before.sort_unstable_by(|a, b| b.cmp(a));
    let mut after: Vec<i64> = hit
        .context
        .iter()
        .filter(|(ordinal, _)| *ordinal > hit.ordinal)
        .map(|(ordinal, _)| *ordinal)
        .collect();
    after.sort_unstable();
    let mut out = Vec::new();
    for index in 0..before.len().max(after.len()) {
        if let Some(ordinal) = after.get(index) {
            out.push(*ordinal);
        }
        if let Some(ordinal) = before.get(index) {
            out.push(*ordinal);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(title: &str, body: &str) -> Hit {
        Hit {
            title: title.to_string(),
            body: body.to_string(),
            score: Some(0.5),
            note: None,
            ordinal: 0,
            context: vec![(0, body.to_string())],
        }
    }

    #[test]
    fn a_window_is_three_hits_and_the_last_page_may_be_short() {
        assert_eq!(PAGE, 3);
        assert_eq!(pages(0), 0);
        assert_eq!(pages(3), 1);
        assert_eq!(pages(4), 2);
        assert_eq!(pages(12), 4);
        assert_eq!(
            window(0, 12),
            Window {
                start: 0,
                end: 3,
                total: 12,
                clamped: false
            }
        );
        assert_eq!(
            window(3, 12),
            Window {
                start: 3,
                end: 6,
                total: 12,
                clamped: false
            }
        );
        assert_eq!(
            window(9, 12),
            Window {
                start: 9,
                end: 12,
                total: 12,
                clamped: false
            }
        );
    }

    #[test]
    fn an_offset_past_the_end_comes_back_to_the_last_page() {
        let w = window(30, 12);
        assert_eq!((w.start, w.end), (9, 12));
        assert!(w.clamped);
        let w = window(5, 3);
        assert_eq!((w.start, w.end), (0, 3));
        assert!(w.clamped);
        // An offset that is not a page edge still lands on one.
        let w = window(7, 20);
        assert_eq!((w.start, w.end), (6, 9));
    }

    #[test]
    fn the_buttons_match_the_pages() {
        let only_next = keyboard("ab12cd", window(0, 12)).unwrap();
        assert_eq!(only_next.len(), 1);
        assert_eq!(only_next[0].len(), 1);
        assert_eq!(only_next[0][0].text, "下一页 ▶");
        assert_eq!(only_next[0][0].data, "p:ab12cd:3");

        let both = keyboard("ab12cd", window(3, 12)).unwrap();
        assert_eq!(both[0].len(), 2);
        assert_eq!(both[0][0].text, "◀ 上一页");
        assert_eq!(both[0][0].data, "p:ab12cd:0");
        assert_eq!(both[0][1].text, "下一页 ▶");
        assert_eq!(both[0][1].data, "p:ab12cd:6");

        let only_prev = keyboard("ab12cd", window(9, 12)).unwrap();
        assert_eq!(only_prev[0].len(), 1);
        assert_eq!(only_prev[0][0].text, "◀ 上一页");
        assert_eq!(only_prev[0][0].data, "p:ab12cd:6");

        // One page: no paging row at all.
        assert!(keyboard("ab12cd", window(0, 3)).is_none());
        assert!(keyboard("ab12cd", window(0, 0)).is_none());
        assert!(markup("ab12cd", window(0, 3)).is_none());
        assert!(markup("ab12cd", window(0, 4)).is_some());
    }

    #[test]
    fn every_hit_gets_a_button_that_opens_its_document() {
        let rows = keyboard_with("ab12cd", window(0, 4), 3).unwrap();
        assert_eq!(rows[0].len(), 3);
        assert_eq!(rows[0][0].text, "全文 1");
        assert_eq!(rows[0][0].data, "d:ab12cd:0");
        assert_eq!(rows[0][2].data, "d:ab12cd:2");
        // The paging row comes after the document row.
        assert_eq!(rows[1][0].text, "下一页 ▶");
        // No hits, no document row.
        assert!(keyboard_with("ab12cd", window(0, 12), 0).unwrap()[0][0].text == "下一页 ▶");
    }

    /// A button carries the rank in the whole list, so `全文 1` on the second
    /// page opens hit 4 (rank 3) and never hit 1.
    #[test]
    fn a_button_on_any_page_carries_the_rank_not_the_place() {
        // Second page of 12: `第 4–5 条`... ranks 3 and 4.
        let rows = keyboard_with("ab12cd", window(3, 12), 2).unwrap();
        assert_eq!(rows[0][0].text, "全文 1");
        assert_eq!(rows[0][0].data, "d:ab12cd:3");
        assert_eq!(rows[0][1].data, "d:ab12cd:4");
        // The last page: ranks 9 and 10 of 11.
        let rows = keyboard_with("ab12cd", window(9, 11), 2).unwrap();
        assert_eq!(rows[0][0].data, "d:ab12cd:9");
        assert_eq!(rows[0][1].data, "d:ab12cd:10");
        // Back on the first page the rank is the place.
        let rows = keyboard_with("ab12cd", window(0, 12), 3).unwrap();
        assert_eq!(rows[0][0].data, "d:ab12cd:0");
    }

    #[test]
    fn a_callback_stays_under_sixty_four_bytes() {
        let mut store = Store::new();
        let id = store.remember("a query", search::Options::default());
        for w in [window(0, 200), window(45, 200)] {
            for row in keyboard_with(&id, w, PAGE).unwrap() {
                for button in row {
                    assert!(button.data.len() <= 64, "{} bytes", button.data.len());
                }
            }
        }
        assert_eq!(id.len(), 6);
    }

    #[test]
    fn a_callback_is_read_back() {
        assert_eq!(
            parse("p:ab12cd:9"),
            Callback::Page {
                id: "ab12cd".to_string(),
                offset: 9
            }
        );
        assert_eq!(
            parse("d:ab12cd:2"),
            Callback::Doc {
                id: "ab12cd".to_string(),
                rank: 2
            }
        );
        assert_eq!(parse("p:ab12cd"), Callback::Unknown);
        assert_eq!(parse("d:ab12cd"), Callback::Unknown);
        assert_eq!(parse("x:ab12cd:10"), Callback::Unknown);
        assert_eq!(parse("p::10"), Callback::Unknown);
        assert_eq!(parse("p:ab12cd:7"), Callback::Unknown);
        assert_eq!(parse("p:ab12cd:ten"), Callback::Unknown);
        assert_eq!(parse("d:ab12cd:ten"), Callback::Unknown);
        assert_eq!(parse(""), Callback::Unknown);
    }

    #[test]
    fn a_stored_query_is_found_until_it_expires() {
        let mut store = Store::new();
        let id = store.remember("木材厂", search::Options::default());
        assert_eq!(store.get(&id).unwrap().query, "木材厂");
        assert!(store.get("ffffff").is_none());

        store.age_out(&id);
        assert!(store.get(&id).is_none(), "an expired id must not be found");
        assert!(store.is_empty());
    }

    #[test]
    fn the_oldest_query_goes_when_the_store_is_full() {
        let mut store = Store::new();
        let first = store.remember("oldest", search::Options::default());
        for i in 0..MAX_IDS {
            store.remember(&format!("query {i}"), search::Options::default());
        }
        assert_eq!(store.len(), MAX_IDS);
        assert!(store.get(&first).is_none());
    }

    #[test]
    fn the_header_counts_the_window_and_says_the_total() {
        let hits: Vec<Hit> = (0..3).map(|i| hit(&format!("t{i}"), "body")).collect();
        let text = render(&hits, window(0, 50), None);
        assert!(text.starts_with("第 1–3 条，共 50 条"), "{text}");
        let text = render(&hits, window(48, 50), None);
        assert!(text.starts_with("第 49–50 条，共 50 条"), "{text}");
        let text = render(&hits, window(0, 2), None);
        assert!(text.starts_with("第 1–2 条，共 2 条"), "{text}");
    }

    #[test]
    fn a_page_after_the_end_says_it_came_back() {
        let hits: Vec<Hit> = (0..2).map(|i| hit(&format!("t{i}"), "body")).collect();
        let text = render(&hits, window(40, 12), None);
        assert!(
            text.starts_with("第 10–12 条，共 12 条 · 已回到最后一页"),
            "{text}"
        );
    }

    #[test]
    fn three_full_passages_fit_under_the_limit() {
        // A real passage is at most 800 characters, and a page holds three.
        let hits: Vec<Hit> = (0..PAGE)
            .map(|i| hit(&format!("hit {i}"), &"木".repeat(800)))
            .collect();
        let text = render(&hits, window(0, 50), None);
        assert!(
            text.chars().count() <= REPLY_LIMIT,
            "{} chars",
            text.chars().count()
        );
        assert!(!text.contains(CUT_MARKER), "{text:.200}");
        for i in 1..=PAGE {
            let head = format!("{i}. <b>hit ");
            assert!(text.contains(&head), "{text:.200}");
        }
    }

    #[test]
    fn a_long_title_cannot_break_the_limit() {
        let hits: Vec<Hit> = (0..3)
            .map(|i| hit(&format!("{} {i}", "t".repeat(900)), &"b".repeat(900)))
            .collect();
        let text = render(&hits, window(0, 50), None);
        assert!(
            text.chars().count() <= REPLY_LIMIT,
            "{}",
            text.chars().count()
        );
    }

    /// A hit at ordinal 1 with a neighbour on each side.
    fn surrounded() -> Hit {
        Hit {
            title: "bill".to_string(),
            body: "the total is due".to_string(),
            score: Some(0.5),
            note: None,
            ordinal: 1,
            context: vec![
                (0, "account 4021876-03".to_string()),
                (1, "the total is due".to_string()),
                (2, "pay by 30 Nov".to_string()),
            ],
        }
    }

    #[test]
    fn the_block_marks_the_hit_and_keeps_it_whole() {
        let text = block(&surrounded(), 1_200);
        assert_eq!(text, "account 4021876-03 ▸the total is due pay by 30 Nov");
        // A budget under the hit's own length cuts it at a sentence end.
        let text = block(&surrounded(), 10);
        assert!(text.starts_with('▸'), "{text}");
        assert!(text.ends_with('…'), "{text}");
        assert!(text.chars().count() <= 11, "{text}");
    }

    #[test]
    fn the_block_stops_at_the_parent_edge() {
        let mut hit = surrounded();
        hit.context.retain(|(ordinal, _)| *ordinal >= 1);
        let text = block(&hit, 1_200);
        assert_eq!(text, "▸the total is due pay by 30 Nov");
    }

    #[test]
    fn the_block_adds_the_neighbours_that_fit() {
        let mut hit = surrounded();
        hit.context.insert(0, (0, "one two three four".to_string()));
        // Room for the hit and the next passage, not the far one.
        let text = block(&hit, 46);
        assert!(text.contains("▸the total is due"), "{text}");
        assert!(text.contains("pay by 30 Nov"), "{text}");
        assert!(!text.contains("one two three four"), "{text}");
        assert!(text.chars().count() <= 46, "{}", text.chars().count());
    }

    #[test]
    fn when_no_neighbour_fits_the_block_shows_a_fragment() {
        let mut hit = surrounded();
        hit.context = vec![
            (1, "the total is due".to_string()),
            (2, "a long tail passage ".repeat(15)),
        ];
        let text = block(&hit, 300);
        assert!(text.contains("▸the total is due"), "{text}");
        assert!(text.ends_with('…'), "{text}");
        assert!(text.chars().count() <= 300, "{}", text.chars().count());
    }

    #[test]
    fn a_hit_with_no_neighbours_is_the_hit() {
        let hit = hit("t", "lonely passage");
        assert_eq!(block(&hit, 1_200), "▸lonely passage");
    }
}
