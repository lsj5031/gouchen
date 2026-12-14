//! `gc bot`: a read-only search front end on Telegram.
//!
//! Long polling only. Any text from an allowed chat is a query, answered with
//! the stored passages and their provenance. There is no summary and no model
//! between the index and the reply.
//!
//! `telegram.api_url` moves every call to another Bot API server. A local one
//! (`--local`) answers `getFile` with a path on its own disk instead of an HTTP
//! link, so a file is read from disk, and waits for the size the server
//! promised before it is parsed.

use anyhow::{anyhow, bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};

pub mod cleanup;
pub mod page;

use crate::config::{self, Telegram};
use crate::inbox;
use crate::phase0::embed::Client;
use crate::phase0::search;

/// The public Bot API, used when the config sets no `api_url`.
const API: &str = crate::config::DEFAULT_API_URL;
/// How long a local file may take to reach the size `getFile` promised.
const LOCAL_FILE_WAIT: Duration = Duration::from_secs(30);
/// How often that size is checked.
const LOCAL_FILE_POLL: Duration = Duration::from_millis(200);
/// Telegram's cap for one message.
const MESSAGE_LIMIT: usize = 4096;
/// What we allow ourselves, leaving room for the cut marker.
const REPLY_LIMIT: usize = MESSAGE_LIMIT - 96;
const CUT_MARKER: &str = "… (passage cut)";
/// The most embed jobs the bot runs after one upload. `gc jobs run --once` is
/// still one job; this call drains what the upload added.
const EMBED_CAP: usize = 500;
/// The most skipped files a reply lists before it counts the rest.
const SKIPPED_SHOWN: usize = 10;

const HELP: &str = "I search your archive and reply with the stored passages.\n\
Send any text to search. /help shows this again.\n\
Send a file and I index it: pdf, docx, doc, rtf, epub, txt, md, html, csv, \
json, images, and zip, tar, tar.gz, tgz, 7z, rar archives.\n\
The passage is sent as it is stored, with no summary.";

/// What a message from Telegram means to us.
#[derive(Debug, PartialEq)]
pub enum Incoming {
    Query(String),
    Help,
    Ignore,
}

/// Any text is a query, except the two commands. A command may carry the bot's
/// name, as Telegram sends it in a group.
pub fn classify(text: &str) -> Incoming {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Incoming::Ignore;
    }
    let command = trimmed.split_whitespace().next().unwrap_or("");
    let command = command.split('@').next().unwrap_or("");
    match command {
        "/start" | "/help" => Incoming::Help,
        _ => Incoming::Query(trimmed.to_string()),
    }
}

pub fn is_allowed(chat_id: i64, allowed: &[i64]) -> bool {
    allowed.contains(&chat_id)
}

/// Telegram's HTML mode needs three characters escaped.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
    }
    out
}

/// Keep the token out of logs. reqwest puts the URL, and the token is in it.
pub fn scrub(message: &str, token: &str) -> String {
    if token.is_empty() {
        return message.to_string();
    }
    message.replace(token, "<token>")
}

fn now_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn flatten(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn take_chars(text: &str, max: usize) -> (String, bool) {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max {
        return (text.to_string(), false);
    }
    (chars[..max].iter().collect(), true)
}

#[derive(Debug, Clone)]
pub struct Hit {
    pub title: String,
    pub body: String,
    pub score: Option<f64>,
    /// The version remark: this is the newest of several, or an old one.
    pub note: Option<String>,
    /// This passage's place in its document.
    pub ordinal: i64,
    /// The hit and its neighbours, `(ordinal, body)` in document order.
    pub context: Vec<(i64, String)>,
}

fn score_label(score: Option<f64>) -> String {
    match score {
        Some(value) => format!("cos {value:.3}"),
        None => "no score".to_string(),
    }
}

/// The reply for one upload: what landed, what waits, what was skipped.
pub fn render_upload(report: &inbox::Report, embedded: bool, pending: i64) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "indexed <b>{}</b> file{}, {} passage{}.\n",
        report.indexed,
        if report.indexed == 1 { "" } else { "s" },
        report.passages,
        if report.passages == 1 { "" } else { "s" },
    ));
    // Only say the work is embedded when the queue agrees. A big upload used
    // to run one job and then claim the lot.
    if pending > 0 {
        out.push_str(&format!("已入队 {pending} 个向量任务。\n"));
    } else if embedded {
        out.push_str("embedded now.\n");
    } else {
        out.push_str("nothing to embed.\n");
    }
    if !report.skipped.is_empty() {
        out.push_str(&format!("skipped {}:\n", report.skipped.len()));
        // Ten names and a count. A cut in the middle of a list is worse than
        // no list at all, and a long list must not push the reply over the cap.
        for (name, reason) in report.skipped.iter().take(SKIPPED_SHOWN) {
            out.push_str(&format!("· <b>{}</b> — {}\n", escape(name), escape(reason)));
        }
        let more = report.skipped.len().saturating_sub(SKIPPED_SHOWN);
        if more > 0 {
            out.push_str(&format!("… and {more} more\n"));
        }
    }
    out.trim_end().to_string()
}

/// Telegram's reply, as far as we use it.
#[derive(Debug, Deserialize)]
struct Updates {
    ok: bool,
    #[serde(default)]
    result: Vec<Update>,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Update {
    update_id: i64,
    #[serde(default)]
    message: Option<Message>,
    #[serde(default)]
    callback_query: Option<CallbackQuery>,
}

/// A button press. The message it came from is the one to edit.
#[derive(Debug, Deserialize)]
struct CallbackQuery {
    id: String,
    #[serde(default)]
    data: Option<String>,
    #[serde(default)]
    message: Option<Message>,
}

#[derive(Debug, Deserialize)]
struct Message {
    #[serde(default)]
    message_id: i64,
    chat: Chat,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    document: Option<Document>,
    #[serde(default)]
    photo: Option<Vec<PhotoSize>>,
}

#[derive(Debug, Deserialize)]
struct Document {
    file_id: String,
    #[serde(default)]
    file_name: Option<String>,
    #[serde(default)]
    file_size: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct PhotoSize {
    file_id: String,
    #[serde(default)]
    file_size: Option<u64>,
    #[serde(default)]
    width: i64,
    #[serde(default)]
    height: i64,
}

/// A file this chat wants indexed.
#[derive(Debug, Clone, PartialEq)]
pub struct IncomingFile {
    pub file_id: String,
    pub name: String,
    pub size: Option<u64>,
}

/// The largest photo Telegram sent, as a `.jpg` upload.
fn largest_photo(sizes: &[PhotoSize]) -> Option<IncomingFile> {
    sizes
        .iter()
        .max_by_key(|size| size.width * size.height)
        .map(|size| IncomingFile {
            file_id: size.file_id.clone(),
            name: format!("photo-{}x{}.jpg", size.width, size.height),
            size: size.file_size,
        })
}

#[derive(Debug, Deserialize)]
struct Chat {
    id: i64,
}

struct Api {
    http: reqwest::blocking::Client,
    token: String,
    /// Where every method is called. The public API, or a local server.
    base: String,
    /// True when a local server holds the files it serves.
    local: bool,
    /// Ask `getFile` for the path of a file this bot uploads, so the copy the
    /// local server keeps can be removed with its message.
    keep_file_paths: bool,
    /// The messages this bot has just sent, for the cleanup table.
    sent: std::sync::Mutex<Vec<cleanup::Sent>>,
}

/// What `getFile` answered: a path, and the size to wait for.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileRef {
    path: String,
    size: Option<u64>,
}

impl Api {
    fn new(token: &str, base: &str) -> Result<Self> {
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(45))
            .build()
            .context("cannot build the HTTP client")?;
        let base = base.trim().trim_end_matches('/');
        // An empty base would make every URL relative, so the public API stands in.
        let base = if base.is_empty() { API } else { base };
        let local = base != API;
        Ok(Self {
            http,
            token: token.to_string(),
            base: base.to_string(),
            local,
            keep_file_paths: false,
            sent: std::sync::Mutex::new(Vec::new()),
        })
    }

    /// Every message sent since the last turn was recorded.
    fn take_sent(&self) -> Vec<cleanup::Sent> {
        std::mem::take(&mut *self.sent.lock().unwrap())
    }

    fn clear_sent(&self) {
        self.sent.lock().unwrap().clear();
    }

    /// Keep a sent message for the cleanup table. An id the API did not give
    /// is not a message, so it is not kept.
    fn note_sent(&self, chat_id: i64, message_id: i64, file_path: Option<String>) {
        if message_id <= 0 {
            return;
        }
        self.sent.lock().unwrap().push(cleanup::Sent {
            chat_id,
            message_id,
            file_path,
        });
    }

    /// Delete up to 100 messages in one chat, as the Bot API allows.
    fn delete_messages(&self, chat_id: i64, ids: &[i64]) -> Result<()> {
        if ids.is_empty() || ids.len() > cleanup::MAX_BATCH {
            bail!(
                "deleteMessages takes 1 to {} ids, not {}",
                cleanup::MAX_BATCH,
                ids.len()
            );
        }
        self.call(
            "deleteMessages",
            json!({ "chat_id": chat_id, "message_ids": ids }),
        )
        .map(|_| ())
    }

    /// One message, so a refused batch can keep each message's own reason.
    fn delete_message(&self, chat_id: i64, message_id: i64) -> Result<()> {
        self.call(
            "deleteMessage",
            json!({ "chat_id": chat_id, "message_id": message_id }),
        )
        .map(|_| ())
    }

    /// Any Bot API method goes to the configured base.
    fn url(&self, method: &str) -> String {
        format!("{}/bot{}/{method}", self.base, self.token)
    }

    /// The HTTP link for a file. The public API serves files this way; a local
    /// server that answers with a path does not use it.
    fn file_url(&self, file_path: &str) -> String {
        format!("{}/file/bot{}/{}", self.base, self.token, file_path)
    }

    fn get_updates(&self, offset: Option<i64>) -> Result<Vec<Update>> {
        // The URL carries the token, so it is never printed. No `query` builder
        // here: this build has reqwest without its default urlencoder.
        let mut url = format!("{}?timeout=30", self.url("getUpdates"));
        if let Some(offset) = offset {
            url.push_str(&format!("&offset={offset}"));
        }
        let response = self
            .http
            .get(url)
            .send()
            .map_err(|e| anyhow!("{}", scrub(&e.to_string(), &self.token)))?;
        let status = response.status();
        let body = response
            .text()
            .map_err(|e| anyhow!("{}", scrub(&e.to_string(), &self.token)))?;
        if !status.is_success() {
            bail!(
                "getUpdates failed with {status}: {}",
                scrub(&body, &self.token)
            );
        }
        let updates: Updates = serde_json::from_str(&body)
            .map_err(|e| anyhow!("getUpdates sent something that is not JSON: {e}"))?;
        if !updates.ok {
            bail!(
                "getUpdates refused: {}",
                updates.description.unwrap_or_default()
            );
        }
        Ok(updates.result)
    }

    /// `getFile`: where the bytes are, and how many there will be.
    fn get_file(&self, file_id: &str) -> Result<FileRef> {
        let url = format!("{}?file_id={}", self.url("getFile"), file_id);
        let response = self
            .http
            .get(url)
            .send()
            .map_err(|e| anyhow!("{}", scrub(&e.to_string(), &self.token)))?;
        let status = response.status();
        let body = response
            .text()
            .map_err(|e| anyhow!("{}", scrub(&e.to_string(), &self.token)))?;
        if !status.is_success() {
            bail!(
                "getFile failed with {status}: {}",
                scrub(&body, &self.token)
            );
        }
        let value: serde_json::Value = serde_json::from_str(&body)
            .map_err(|e| anyhow!("getFile sent something that is not JSON: {e}"))?;
        let result = value
            .get("result")
            .ok_or_else(|| anyhow!("getFile gave no result"))?;
        let path = result
            .get("file_path")
            .and_then(|path| path.as_str())
            .map(str::to_string)
            .ok_or_else(|| anyhow!("getFile gave no file_path"))?;
        Ok(FileRef {
            path,
            size: result.get("file_size").and_then(|size| size.as_u64()),
        })
    }

    /// The bytes of one file: from disk when the server named a path on this
    /// machine, otherwise over HTTP. `promised` is the size the message gave,
    /// used when `getFile` did not give one.
    fn fetch_file(&self, file_id: &str, promised: Option<u64>) -> Result<Vec<u8>> {
        let file = self.get_file(file_id)?;
        let expected = file.size.or(promised);
        if let Some(path) = local_path(&file.path) {
            return read_local_file(&path, expected, LOCAL_FILE_WAIT);
        }
        let bytes = self.download(&file.path)?;
        Ok(bytes)
    }

    /// The bytes of a file `getFile` named, over HTTP.
    fn download(&self, file_path: &str) -> Result<Vec<u8>> {
        let url = self.file_url(file_path);
        let response = self
            .http
            .get(url)
            .send()
            .map_err(|e| anyhow!("{}", scrub(&e.to_string(), &self.token)))?;
        let status = response.status();
        if !status.is_success() {
            bail!("the file download failed with {status}");
        }
        let bytes = response
            .bytes()
            .map_err(|e| anyhow!("{}", scrub(&e.to_string(), &self.token)))?;
        Ok(bytes.to_vec())
    }

    fn send(&self, chat_id: i64, text: &str) -> Result<()> {
        self.send_with(chat_id, text, None).map(|_| ())
    }

    /// A message, with the page keyboard when `markup` has one and always the
    /// one clean button. The id Telegram gave it comes back, so a caller can
    /// say what it sent.
    fn send_with(
        &self,
        chat_id: i64,
        text: &str,
        markup: Option<serde_json::Value>,
    ) -> Result<i64> {
        self.send_message(chat_id, text, Some(keyboard(markup)))
    }

    /// One part of a reply that goes as several messages: only the last part
    /// carries the button, so the chat does not fill with them.
    fn send_part(&self, chat_id: i64, text: &str, last: bool) -> Result<i64> {
        self.send_message(chat_id, text, last.then(|| keyboard(None)))
    }

    /// The `sendMessage` call itself, with the keyboard exactly as given.
    fn send_message(
        &self,
        chat_id: i64,
        text: &str,
        markup: Option<serde_json::Value>,
    ) -> Result<i64> {
        let mut body = json!({
            "chat_id": chat_id,
            "text": text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true,
        });
        if let Some(markup) = markup {
            body["reply_markup"] = markup;
        }
        let result = self.call("sendMessage", body)?;
        let id = message_id(&result);
        self.note_sent(chat_id, id, None);
        Ok(id)
    }

    /// A file: the whole text of a long document, or the file a hit came from.
    fn send_document(
        &self,
        chat_id: i64,
        filename: &str,
        content_type: &str,
        bytes: &[u8],
        caption: &str,
    ) -> Result<i64> {
        let boundary = format!("gc{}", now_millis());
        let mut body: Vec<u8> = Vec::new();
        for (name, value) in [
            ("chat_id", chat_id.to_string()),
            ("caption", take_chars(caption, 900).0),
            // A file reply carries the same one button as a text reply.
            ("reply_markup", keyboard(None).to_string()),
        ] {
            body.extend(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
                )
                .as_bytes(),
            );
        }
        body.extend(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"document\"; filename=\"{filename}\"\r\nContent-Type: {content_type}\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend(bytes);
        body.extend(format!("\r\n--{boundary}--\r\n").as_bytes());
        let response = self
            .http
            .post(self.url("sendDocument"))
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body)
            .send()
            .map_err(|e| anyhow!("{}", scrub(&e.to_string(), &self.token)))?;
        let status = response.status();
        let text = response.text().unwrap_or_default();
        if !status.is_success() {
            bail!(
                "sendDocument failed with {status}: {}",
                scrub(&text, &self.token)
            );
        }
        let value: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        let result = value.get("result").unwrap_or(&serde_json::Value::Null);
        let id = message_id(result);
        // A local server keeps the upload in its `--dir`. Ask for that file now,
        // so the copy can leave with its message.
        let mut file_path = None;
        if self.local && self.keep_file_paths {
            if let Some(file_id) = result
                .get("document")
                .and_then(|document| document.get("file_id"))
                .and_then(|id| id.as_str())
            {
                match self.get_file(file_id) {
                    Ok(found) => {
                        file_path = local_path(&found.path).map(|path| path.display().to_string())
                    }
                    Err(e) => say!(
                        warn,
                        "{}",
                        scrub(
                            &format!("the sent file was not recorded: {e:#}"),
                            &self.token
                        )
                    ),
                }
            }
        }
        self.note_sent(chat_id, id, file_path);
        Ok(id)
    }

    /// The same message, edited in place. No new message per page.
    fn edit_message(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
        markup: Option<serde_json::Value>,
    ) -> Result<()> {
        let mut body = json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "text": text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true,
        });
        // The page buttons, if this window has any, and always the clean one.
        body["reply_markup"] = keyboard(markup);
        self.call("editMessageText", body).map(|_| ())
    }

    /// Remove the slash-command menu Telegram holds for this bot. An empty
    /// body asks for the default scope; nothing of ours is set in its place.
    fn delete_my_commands(&self) -> Result<()> {
        self.call("deleteMyCommands", json!({})).map(|_| ())
    }

    /// Stops the spinner on the button. The text is a popup when `alert`.
    fn answer_callback(&self, callback_id: &str, text: &str, alert: bool) -> Result<()> {
        self.call(
            "answerCallbackQuery",
            json!({
                "callback_query_id": callback_id,
                "text": text,
                "show_alert": alert,
            }),
        )
        .map(|_| ())
    }

    /// One Bot API method, retried twice on a 429. "message is not modified"
    /// is not an error: the same button pressed twice edits nothing.
    fn call(&self, method: &str, body: serde_json::Value) -> Result<serde_json::Value> {
        for attempt in 0..3 {
            let response = self
                .http
                .post(self.url(method))
                .json(&body)
                .send()
                .map_err(|e| anyhow!("{}", scrub(&e.to_string(), &self.token)))?;
            let status = response.status();
            let header_delay = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok());
            let body_text = response.text().unwrap_or_default();
            if status.is_success() {
                let value: serde_json::Value = serde_json::from_str(&body_text).unwrap_or_default();
                return Ok(value.get("result").cloned().unwrap_or_default());
            }
            if body_text.contains("message is not modified") {
                return Ok(serde_json::Value::Null);
            }
            if status.as_u16() == 429 && attempt < 2 {
                let delay = header_delay
                    .or_else(|| retry_after_from(&body_text))
                    .unwrap_or(5)
                    .min(60);
                say!(warn, "rate limited by Telegram, waiting {delay} s");
                sleep(Duration::from_secs(delay));
                continue;
            }
            bail!(
                "{method} failed with {status}: {}",
                scrub(&body_text, &self.token)
            );
        }
        Ok(serde_json::Value::Null)
    }
}

/// The id Telegram gave a message, or 0 when the answer did not carry one.
fn message_id(result: &serde_json::Value) -> i64 {
    result
        .get("message_id")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0)
}

/// Telegram puts the wait in the JSON body as `parameters.retry_after`.
fn retry_after_from(body: &str) -> Option<u64> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    value
        .get("parameters")
        .and_then(|parameters| parameters.get("retry_after"))
        .and_then(|seconds| seconds.as_u64())
        .or_else(|| {
            value
                .get("description")
                .and_then(|text| text.as_str())
                .and_then(|text| text.rsplit("retry after ").next())
                .and_then(|seconds| seconds.trim().parse::<u64>().ok())
        })
}

/// A `file_path` that names a file on this machine, or `None` for an HTTP path
/// such as `documents/file_1.pdf`.
fn local_path(file_path: &str) -> Option<PathBuf> {
    let path = PathBuf::from(file_path);
    path.is_absolute().then_some(path)
}

/// Read a file the local server named, after the size it promised has arrived.
/// A local server writes the file and answers `getFile` before the copy is
/// finished, so a short read here is a half-written file, not a small one.
fn read_local_file(path: &Path, expected: Option<u64>, wait: Duration) -> Result<Vec<u8>> {
    let deadline = Instant::now() + wait;
    let mut last: Option<u64> = None;
    loop {
        let len = match std::fs::metadata(path) {
            Ok(metadata) => metadata.len(),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "the Bot API named {}, which this machine cannot read. Does the server \
                         run with --dir on this disk?",
                        path.display()
                    )
                })
            }
        };
        match expected {
            Some(size) if len == size => break,
            // No promised size: read it when it stops changing, so a file still
            // being written is not parsed in the middle.
            None if last == Some(len) => break,
            _ if Instant::now() >= deadline => match expected {
                Some(size) => bail!(
                    "{} holds {} of the {} bytes the Bot API promised after {} s, so it is \
                     still being written and was not indexed",
                    path.display(),
                    len,
                    size,
                    wait.as_secs()
                ),
                None => bail!(
                    "{} never stopped changing within {} s, so it was not indexed",
                    path.display(),
                    wait.as_secs()
                ),
            },
            _ => {}
        }
        last = Some(len);
        sleep(LOCAL_FILE_POLL);
    }
    std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))
}

/// The embedding server must answer before a query runs. No BM25-only fallback:
/// that would change the answer without saying so.
fn server_is_up(http: &reqwest::blocking::Client, base_url: &str) -> bool {
    let probe = |url: String| {
        http.get(url)
            .timeout(Duration::from_secs(3))
            .send()
            .map(|response| response.status().is_success())
            .unwrap_or(false)
    };
    probe(format!("{}/health", base_url.trim_end_matches('/')))
}

/// The hits of one query, up to `page::MAX_RESULTS`, and its filter.
fn top_page(conn: &Connection, client: &Client, query: &str) -> Result<page::Page> {
    page::collect(conn, client, query, search::Options::default(), 0)
}

/// What to say when nothing came back. A filter that matched nothing says so;
/// it never falls back to unrelated hits.
fn empty_reply(filter: Option<&page::FilterLine>) -> String {
    match filter {
        Some(filter) => format!("没有符合 {} 的文档。", filter.labels.join("、")),
        None => "No passage matches that.".to_string(),
    }
}

/// One button press: answer it, then edit the message it came from. Nothing
/// here sends a new message except the note for an expired query.
fn serve_page<F>(
    api: &Api,
    store: &mut page::Store,
    chat_id: i64,
    message_id: i64,
    callback_id: &str,
    data: &str,
    find: F,
) where
    F: Fn(&str, search::Options, usize) -> Result<page::Page>,
{
    let page::Callback::Page { id, offset } = page::parse(data) else {
        let _ = api.answer_callback(callback_id, "", false);
        return;
    };
    let Some(entry) = store.get(&id) else {
        let _ = api.answer_callback(callback_id, page::EXPIRED, true);
        if let Err(e) = api.send(chat_id, page::EXPIRED) {
            say!(
                error,
                "{}",
                scrub(&format!("reply failed: {e}"), &api.token)
            );
        }
        return;
    };
    // The spinner stops before the search, so a slow search does not leave it
    // turning.
    if let Err(e) = api.answer_callback(callback_id, "", false) {
        say!(
            error,
            "{}",
            scrub(&format!("answer failed: {e}"), &api.token)
        );
    }
    let (query, opts) = (entry.query.clone(), entry.opts);
    let found = match find(&query, opts, offset) {
        Ok(found) => found,
        Err(e) => {
            say!(
                error,
                "{}",
                scrub(&format!("page search failed: {e:#}"), &api.token)
            );
            let _ = api.send(chat_id, "search failed");
            return;
        }
    };
    // Every page is a new search, and the reranker can order it differently
    // from the first one. The rank in `d:<id>:<rank>` must point into the list
    // this page shows, so the stored mapping follows the page.
    store.refresh_docs(&id, &found.docs);
    if found.hits.is_empty() {
        let _ = api.send(chat_id, &empty_reply(found.filter.as_ref()));
        return;
    }
    let hits = found.hits;
    let w = page::window(offset, hits.len());
    let text = page::render(&hits[w.start..w.end], w, found.filter.as_ref());
    let markup = page::markup_with(&id, w, w.end - w.start);
    if let Err(e) = api.edit_message(chat_id, message_id, &text, markup) {
        say!(
            error,
            "{}",
            scrub(&format!("edit failed: {e:#}"), &api.token)
        );
    }
}

/// One `全文 N` press: send the file of hit N when it came from a file, else
/// the whole text. Only a press sends a document, never the bot on its own. A
/// text of one or two messages goes as those messages; anything longer goes as
/// one `.txt` file and nothing else.
#[allow(clippy::too_many_arguments)]
fn serve_document(
    api: &Api,
    store: &mut page::Store,
    conn: &Connection,
    shelf: &Shelf,
    chat_id: i64,
    callback_id: &str,
    data: &str,
) {
    let page::Callback::Doc { id, rank } = page::parse(data) else {
        let _ = api.answer_callback(callback_id, "", false);
        return;
    };
    let Some(entry) = store.get(&id) else {
        let _ = api.answer_callback(callback_id, page::EXPIRED, true);
        let _ = api.send(chat_id, page::EXPIRED);
        return;
    };
    if let Err(e) = api.answer_callback(callback_id, "", false) {
        say!(
            error,
            "{}",
            scrub(&format!("answer failed: {e}"), &api.token)
        );
    }
    // The key was stored with the page, so the press opens the document the
    // list showed, whatever a new search would order now. A rank past the end
    // of that stored list says so: it never opens a different document.
    let Some(key) = entry.docs.get(rank).cloned() else {
        let _ = api.send(chat_id, "这一条已经不在结果里了。");
        return;
    };
    let document = match search::document(conn, &key) {
        Ok(Some(document)) => document,
        Ok(None) => {
            let _ = api.send(chat_id, "找不到这份文档。");
            return;
        }
        Err(e) => {
            say!(
                error,
                "{}",
                scrub(&format!("document failed: {e:#}"), &api.token)
            );
            let _ = api.send(chat_id, "search failed");
            return;
        }
    };
    match delivery(conn, shelf, &document) {
        // The hit came from a file, so the press sends that file.
        Ok(Delivery::File { path, caption }) => {
            send_file(api, chat_id, &path, &caption, &document, shelf.cap)
        }
        Ok(Delivery::TooBig { bytes }) => {
            let line = format!(
                "文件太大：{:.1} MB，上限 {} MB。给你文字版：",
                bytes as f64 / 1_048_576.0,
                shelf.cap / 1_048_576
            );
            say_then_text(api, chat_id, &line, &document);
        }
        Ok(Delivery::Gone { path }) => {
            let line = format!("原文件不在了：{}。给你文字版：", escape(&path));
            say_then_text(api, chat_id, &line, &document);
        }
        // A web page, a note, an export: there is no file to send.
        Ok(Delivery::Text) => send_text(api, chat_id, &document),
        Err(e) => {
            // A row this run cannot place still has its text.
            say!(
                error,
                "{}",
                scrub(&format!("document places failed: {e:#}"), &api.token)
            );
            send_text(api, chat_id, &document);
        }
    }
}

/// The bot offers no slash commands, so it clears whatever menu an earlier bot
/// on this token left behind. A failure is one log line and never stops the
/// bot: a menu is not worth a dead front end.
fn clear_commands(api: &Api) {
    if let Err(e) = api.delete_my_commands() {
        say!(
            error,
            "{}",
            scrub(&format!("deleteMyCommands failed: {e:#}"), &api.token)
        );
    }
}

/// The one button every reply carries: clean this chat's recorded messages
/// now. A page keyboard keeps its rows; the button goes under them.
fn keyboard(markup: Option<serde_json::Value>) -> serde_json::Value {
    let button = json!({ "text": page::CLEAN_LABEL, "callback_data": page::CLEAN });
    match markup {
        Some(mut markup) => {
            match markup
                .get_mut("inline_keyboard")
                .and_then(|rows| rows.as_array_mut())
            {
                Some(rows) => rows.push(json!([button])),
                None => markup["inline_keyboard"] = json!([[button]]),
            }
            markup
        }
        None => json!({ "inline_keyboard": [[button]] }),
    }
}

/// One `🧹 清理消息` press: every recorded message of this chat goes now, in the
/// same batches the timer uses. The message that carried the button waits for a
/// second pass, so the popup is answered while it is still there. The answer is
/// a popup, so nothing new stays in the chat.
fn serve_clean(api: &Api, conn: &Connection, chat_id: i64, message_id: i64, callback_id: &str) {
    let now = crate::fetch::now_unix();
    let first = match cleanup::clean_now(conn, api, chat_id, now, Some(message_id)) {
        Ok(report) => report,
        Err(e) => {
            say!(
                error,
                "{}",
                scrub(&format!("cleanup press failed: {e:#}"), &api.token)
            );
            let _ = api.answer_callback(callback_id, "清理失败，请稍后再试。", true);
            return;
        }
    };
    if !first.quiet() {
        say!(info, "{}", first.line());
    }
    if let Err(e) = api.answer_callback(callback_id, &press_line(&first), true) {
        say!(
            error,
            "{}",
            scrub(&format!("cleanup answer failed: {e}"), &api.token)
        );
    }
    // Now the button's own message: it is a turn like any other.
    match cleanup::clean_now(conn, api, chat_id, now, None) {
        Ok(rest) if !rest.quiet() => say!(info, "{}", rest.line()),
        Ok(_) => {}
        Err(e) => say!(
            error,
            "{}",
            scrub(&format!("cleanup press failed: {e:#}"), &api.token)
        ),
    }
}

/// The popup line: how many went, and how many could not.
fn press_line(report: &cleanup::Report) -> String {
    if report.deleted + report.expired + report.waiting == 0 {
        return "已清理 0 条，没有可清理的消息。".to_string();
    }
    let mut line = format!("已清理 {} 条", report.deleted);
    let refused = report.expired - report.late;
    if report.late > 0 {
        line.push_str(&format!(
            "，{} 条超过 48 小时，Telegram 不允许删除",
            report.late
        ));
    }
    if refused > 0 {
        line.push_str(&format!("，{refused} 条无法删除"));
    }
    if report.waiting > 0 {
        line.push_str(&format!("，{} 条暂时无法删除", report.waiting));
    }
    line.push('。');
    line
}

/// Where the folders are on disk, and the largest file the Bot API takes. A
/// `全文` press sends the file itself when its row came from a folder.
#[derive(Debug, Clone)]
struct Shelf {
    /// `folder:<id>` and the root that folder was indexed from.
    roots: Vec<(String, PathBuf)>,
    /// The largest upload the Bot API takes, in bytes.
    cap: u64,
}

impl Shelf {
    /// The folders in the config, and the inbox under its own id.
    fn load(config_path: &Path, inbox_cfg: &config::InboxConfig, cap: u64) -> Result<Self> {
        let mut roots = Vec::new();
        for folder in config::load_folders(config_path)? {
            roots.push((crate::folder::source_of(&folder.id), folder.path));
        }
        let inbox_source = inbox::folder_source(inbox_cfg);
        roots.push((
            crate::folder::source_of(&inbox_source.id),
            inbox_source.path,
        ));
        Ok(Self { roots, cap })
    }

    /// The file one stored row names, when its source is a folder this run
    /// knows. A row that climbs out of its folder is not a file of it.
    fn file_of(&self, source: &str, external_id: &str) -> Option<PathBuf> {
        if external_id.is_empty()
            || external_id.starts_with('/')
            || external_id.split(['/', '\\']).any(|part| part == "..")
        {
            return None;
        }
        let (_, root) = self.roots.iter().find(|(id, _)| id == source)?;
        Some(root.join(external_id))
    }

    /// A shelf that knows no folders, for a test with no files.
    #[cfg(test)]
    fn empty() -> Self {
        Self {
            roots: Vec::new(),
            cap: 0,
        }
    }
}

/// What one press sends, decided before anything goes out.
#[derive(Debug, Clone, PartialEq)]
enum Delivery {
    /// A file that is on disk: the copy to send, and its caption.
    File { path: PathBuf, caption: String },
    /// The rows are there and every copy is gone: say so, then send the text.
    Gone { path: String },
    /// The file is bigger than the Bot API takes: the size, then the text.
    TooBig { bytes: u64 },
    /// No file behind the hit: a web page, a note, an export.
    Text,
}

/// The file behind a hit. Every copy of a merged document is checked, so one
/// copy on disk is enough; only when all of them are missing is it gone.
fn delivery(conn: &Connection, shelf: &Shelf, document: &search::Document) -> Result<Delivery> {
    if document.url.is_some() {
        return Ok(Delivery::Text);
    }
    let mut keys = crate::dedupe::locations(conn, &document.doc_key)?;
    if keys.is_empty() {
        keys.push(document.doc_key.clone());
    }
    let mut stmt = conn.prepare("SELECT source, external_id FROM documents WHERE doc_key = ?1")?;
    let mut own: Option<PathBuf> = None;
    let mut gone: Option<PathBuf> = None;
    for key in keys {
        let place: Option<(String, String)> = stmt
            .query_row(params![&key], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        let Some((source, external_id)) = place else {
            continue;
        };
        let Some(path) = shelf.file_of(&source, &external_id) else {
            continue;
        };
        if key == document.doc_key {
            own = Some(path.clone());
        }
        let size = match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() && std::fs::File::open(&path).is_ok() => meta.len(),
            _ => {
                if gone.is_none() {
                    gone = Some(path);
                }
                continue;
            }
        };
        if size > shelf.cap {
            return Ok(Delivery::TooBig { bytes: size });
        }
        let date = document_date(conn, &document.doc_key);
        return Ok(Delivery::File {
            caption: caption_of(document, &path, date.as_deref()),
            path,
        });
    }
    match gone.or(own) {
        Some(path) => Ok(Delivery::Gone {
            path: short_path(&path),
        }),
        None => Ok(Delivery::Text),
    }
}

/// The date of the document itself, from stage-1 metadata, when the index has
/// it. The stored date is when the row was written, not when the paper is.
fn document_date(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row(
        "SELECT doc_date FROM document_meta WHERE doc_key = ?1",
        params![key],
        |row| row.get::<_, Option<String>>(0),
    )
    .optional()
    .ok()
    .flatten()
    .flatten()
}

/// The caption of a file: its title, its date, and where it came from.
fn caption_of(document: &search::Document, path: &Path, date: Option<&str>) -> String {
    let date = match date {
        Some(date) => date,
        None => search::day_of(document.date.as_deref()),
    };
    format!(
        "{} · {}\n{}",
        flatten(&document.title),
        date,
        short_path(path)
    )
}

/// A path a reader can place: the home folder is `~`.
fn short_path(path: &Path) -> String {
    let text = path.display().to_string();
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && text.starts_with(&home) => {
            format!("~{}", &text[home.len()..])
        }
        _ => text,
    }
}

/// The type Telegram should send a file as. The bytes are never changed.
fn mime_of(name: &str) -> &'static str {
    let extension = name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "heic" => "image/heic",
        "tif" | "tiff" => "image/tiff",
        "webp" => "image/webp",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "csv" => "text/csv",
        "txt" | "md" | "markdown" | "rst" | "org" => "text/plain",
        "html" | "htm" => "text/html",
        "json" => "application/json",
        "epub" => "application/epub+zip",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

/// A file name that cannot break the multipart header.
fn safe_name(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|c| match c {
            '"' | '\r' | '\n' => '_',
            other => other,
        })
        .collect();
    let name = name.trim().to_string();
    if name.is_empty() {
        "document".to_string()
    } else {
        name
    }
}

/// Telegram refused the file because of its size, not for another reason.
fn too_big(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}").to_ascii_lowercase();
    ["413", "too large", "too big", "file is too big"]
        .iter()
        .any(|needle| text.contains(needle))
}

/// The text version: the whole document as one or two messages, or one `.txt`
/// when it is longer. This is the fallback for every hit with no file.
fn send_text(api: &Api, chat_id: i64, document: &search::Document) {
    let (header, body) = document_text(document);
    // The header rides on the first message, so it counts towards the cap: a
    // body just under the limit would otherwise send a third, near-empty part.
    let total = body.chars().count() + header.chars().count() + 2;
    if total > page::DOC_MESSAGES * page::DOC_LIMIT {
        let name = format!("{}.txt", file_slug(&document.title));
        let bytes = format!("{header}\n\n{body}");
        if let Err(e) = api.send_document(chat_id, &name, "text/plain", bytes.as_bytes(), &header) {
            say!(
                error,
                "{}",
                scrub(&format!("document send failed: {e:#}"), &api.token)
            );
            let _ = api.send(chat_id, "sending the file failed");
        }
        return;
    }
    if let Err(e) = send_parts(api, chat_id, &header, &body) {
        say!(
            error,
            "{}",
            scrub(&format!("document send failed: {e:#}"), &api.token)
        );
    }
}

/// One short line, then the text version. A press has two messages only when
/// the line has to say why no file came.
fn say_then_text(api: &Api, chat_id: i64, line: &str, document: &search::Document) {
    if let Err(e) = api.send(chat_id, line) {
        say!(
            error,
            "{}",
            scrub(&format!("reply failed: {e}"), &api.token)
        );
    }
    send_text(api, chat_id, document);
}

/// The file itself, unchanged: no text, no re-render, one message. A file that
/// vanished or cannot be read becomes the text, with the line that says so.
fn send_file(
    api: &Api,
    chat_id: i64,
    path: &Path,
    caption: &str,
    document: &search::Document,
    cap: u64,
) {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| format!("{}.bin", file_slug(&document.title)));
    let name = safe_name(&name);
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) => {
            say!(
                error,
                "{}",
                scrub(
                    &format!("cannot read {}: {e}", short_path(path)),
                    &api.token
                )
            );
            let line = format!("原文件不在了：{}。给你文字版：", escape(&short_path(path)));
            say_then_text(api, chat_id, &line, document);
            return;
        }
    };
    if bytes.len() as u64 > cap {
        let line = format!(
            "文件太大：{:.1} MB，上限 {} MB。给你文字版：",
            bytes.len() as f64 / 1_048_576.0,
            cap / 1_048_576
        );
        say_then_text(api, chat_id, &line, document);
        return;
    }
    if let Err(e) = api.send_document(chat_id, &name, mime_of(&name), &bytes, caption) {
        say!(
            error,
            "{}",
            scrub(&format!("file send failed: {e:#}"), &api.token)
        );
        if too_big(&e) {
            let line = format!(
                "文件太大：{:.1} MB。给你文字版：",
                bytes.len() as f64 / 1_048_576.0
            );
            say_then_text(api, chat_id, &line, document);
        } else {
            say_then_text(api, chat_id, "原文件发送失败。给你文字版：", document);
        }
    }
}

/// The whole document as messages, `page::DOC_LIMIT` characters each, the
/// header on the first. The ids Telegram gave come back; a failure stops the
/// run at that part, because the next one would be out of order.
fn send_parts(api: &Api, chat_id: i64, header: &str, body: &str) -> Result<Vec<i64>> {
    let mut text = format!("{header}\n\n{body}");
    let mut first = true;
    let mut ids = Vec::new();
    while !text.is_empty() {
        let (part, rest) = split_chars(&text, page::DOC_LIMIT);
        text = rest;
        let sent = if first {
            first = false;
            format!("<b>{}</b>\n\n{}", escape(header), escape(&part))
        } else {
            escape(&part)
        };
        // Only the last part carries the clean button.
        ids.push(api.send_part(chat_id, &sent, text.is_empty())?);
    }
    Ok(ids)
}

/// The first line a reader needs, and the body: title, source path, date.
fn document_text(document: &search::Document) -> (String, String) {
    let date = search::day_of(document.date.as_deref());
    let place = match &document.url {
        Some(url) => url.clone(),
        None => document.path.clone(),
    };
    let header = format!(
        "{} — {} · {}",
        flatten(&document.title),
        flatten(&document.source),
        date
    );
    let mut head = format!("{header}\n{place}");
    // A copy from another site has its own URL, so the header alone would not
    // say why a reader sees a different site. One line says it.
    if let Some(original) = &document.substitute_for {
        head.push_str(&format!("\n替代副本：原文 {original}"));
    }
    (head, document.body.trim().to_string())
}

/// A file name Telegram accepts: letters, digits, dash, dot.
fn file_slug(title: &str) -> String {
    let slug: String = title
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect();
    let slug: String = slug.trim_matches('-').to_string();
    let slug = take_chars(&slug, 60).0;
    if slug.is_empty() {
        "document".to_string()
    } else {
        slug
    }
}

/// Split off the first `max` characters, preferring a line end.
fn split_chars(text: &str, max: usize) -> (String, String) {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max {
        return (text.to_string(), String::new());
    }
    let mut end = max;
    if let Some(cut) = chars[..max].iter().rposition(|c| *c == '\n') {
        if cut > max / 2 {
            end = cut + 1;
        }
    }
    let head: String = chars[..end].iter().collect();
    let tail: String = chars[end..].iter().collect();
    (head, tail)
}

/// Take one file: download it, put it in the inbox, index it, embed if the
/// server is up. A down server is not an error: the jobs wait.
fn upload_file(
    api: &Api,
    telegram: &Telegram,
    http_health: &reqwest::blocking::Client,
    conn: &mut Connection,
    db: &Path,
    cfg: &config::InboxConfig,
    file: IncomingFile,
) -> Result<String> {
    if let Some(size) = file.size {
        if size > cfg.max_file_bytes {
            return Ok(format!(
                "<b>{}</b> is {:.1} MB. The cap is {} MB (`inbox.max_file_mb`), so I cannot read it.",
                escape(&file.name),
                size as f64 / 1_048_576.0,
                cfg.max_file_bytes / 1_048_576
            ));
        }
    }
    let bytes = api.fetch_file(&file.file_id, file.size)?;
    let template = crate::xposts::template_of(conn);
    let report = inbox::ingest(
        conn,
        cfg,
        template,
        vec![inbox::Upload {
            name: file.name,
            bytes,
        }],
    )?;
    let up = server_is_up(http_health, &telegram.embedding_url);
    if up && report.queued > 0 {
        // The queue this upload just filled, not one job of it. 500 is far
        // more than one upload can add and still bounds the wait on a big
        // queue that was already there.
        crate::jobs::drain(
            db,
            &telegram.embedding_url,
            &telegram.embedding_model,
            Some(EMBED_CAP),
            900,
        )?;
    }
    let status = crate::jobs::status_of(conn)?;
    Ok(render_upload(&report, up, status.pending))
}

/// One poll and everything it brings. Returns the next update offset.
#[allow(clippy::too_many_arguments)]
fn handle_updates(
    api: &Api,
    telegram: &Telegram,
    http_health: &reqwest::blocking::Client,
    conn: &mut Connection,
    client: &Client,
    store: &mut page::Store,
    shelf: &Shelf,
    db: &Path,
    inbox_cfg: &config::InboxConfig,
    delay: Option<u64>,
    updates: Vec<Update>,
    offset: Option<i64>,
) -> Option<i64> {
    let mut next = offset;
    for update in updates {
        next = Some(update.update_id + 1);
        // Every message this turn sends is kept for the cleanup table, and the
        // turn's two sides get the same wait.
        api.clear_sent();
        let mut incoming: Option<(i64, i64)> = None;
        'turn: {
            // A button press edits the message it came from. It is answered even
            // when the edit fails, so the spinner always stops.
            if let Some(callback) = update.callback_query {
                let chat_id = callback.message.as_ref().map(|message| message.chat.id);
                let message_id = callback.message.as_ref().map(|message| message.message_id);
                let data = callback.data.clone().unwrap_or_default();
                let callback_id = callback.id.clone();
                if !is_allowed(chat_id.unwrap_or_default(), &telegram.allowed_chat_ids) {
                    // A press from a chat that is not on the list is ignored: no
                    // answer, no delete, no message.
                    break 'turn;
                }
                let (Some(chat_id), Some(message_id)) = (chat_id, message_id) else {
                    let _ = api.answer_callback(&callback_id, "", false);
                    break 'turn;
                };
                let reader: &Connection = conn;
                match page::parse(&data) {
                    page::Callback::Clean => {
                        serve_clean(api, reader, chat_id, message_id, &callback_id)
                    }
                    page::Callback::Doc { .. } => {
                        serve_document(api, store, reader, shelf, chat_id, &callback_id, &data)
                    }
                    _ => serve_page(
                        api,
                        store,
                        chat_id,
                        message_id,
                        &callback_id,
                        &data,
                        |query, opts, offset| page::collect(reader, client, query, opts, offset),
                    ),
                }
                break 'turn;
            }

            let Some(message) = update.message else {
                break 'turn;
            };
            let chat_id = message.chat.id;
            let file = message
                .document
                .as_ref()
                .map(|document| IncomingFile {
                    file_id: document.file_id.clone(),
                    name: document
                        .file_name
                        .clone()
                        .unwrap_or_else(|| "file".to_string()),
                    size: document.file_size,
                })
                .or_else(|| message.photo.as_deref().and_then(largest_photo));
            let Some(text) = message
                .text
                .clone()
                .or_else(|| file.as_ref().map(|_| String::new()))
            else {
                break 'turn;
            };

            if !is_allowed(chat_id, &telegram.allowed_chat_ids) {
                // A single refusal, and nothing is run.
                if let Err(e) = api.send(
                    chat_id,
                    &format!("Not allowed. Chat id {chat_id} is not on the list."),
                ) {
                    say!(
                        error,
                        "{}",
                        scrub(&format!("refusal failed: {e}"), &telegram.token)
                    );
                }
                break 'turn;
            }

            // From here the message is a turn of the bot: it is deleted too.
            incoming = Some((chat_id, message.message_id));

            if let Some(file) = file {
                let reply = match upload_file(api, telegram, http_health, conn, db, inbox_cfg, file)
                {
                    Ok(reply) => reply,
                    Err(e) => {
                        say!(
                            error,
                            "{}",
                            scrub(&format!("upload failed: {e:#}"), &telegram.token)
                        );
                        "upload failed".to_string()
                    }
                };
                if let Err(e) = api.send(chat_id, &reply) {
                    say!(
                        error,
                        "{}",
                        scrub(&format!("reply failed: {e}"), &telegram.token)
                    );
                }
                break 'turn;
            }

            let mut markup: Option<serde_json::Value> = None;
            let reply = match classify(&text) {
                Incoming::Ignore => break 'turn,
                Incoming::Help => HELP.to_string(),
                Incoming::Query(query) => {
                    if !server_is_up(http_health, &telegram.embedding_url) {
                        "embedding server is down".to_string()
                    } else {
                        match top_page(conn, client, &query) {
                            Ok(found) if found.hits.is_empty() => {
                                empty_reply(found.filter.as_ref())
                            }
                            Ok(found) => {
                                // The id is what the buttons carry back; the query
                                // itself stays here.
                                let id = store.remember_page(
                                    &query,
                                    search::Options::default(),
                                    &found.docs,
                                );
                                let window = page::window(0, found.hits.len());
                                markup = page::markup_with(&id, window, window.end - window.start);
                                page::render(
                                    &found.hits[window.start..window.end],
                                    window,
                                    found.filter.as_ref(),
                                )
                            }
                            Err(e) => {
                                say!(
                                    error,
                                    "{}",
                                    scrub(&format!("search failed: {e:#}"), &telegram.token)
                                );
                                "search failed".to_string()
                            }
                        }
                    }
                }
            };

            if let Err(e) = api.send_with(chat_id, &reply, markup) {
                say!(
                    error,
                    "{}",
                    scrub(&format!("reply failed: {e}"), &telegram.token)
                );
            }
        }

        // The turn is delivered, so its ids start their wait now.
        if let Some(delay) = delay {
            let sent = api.take_sent();
            if let Err(e) =
                cleanup::record_turn(conn, incoming, &sent, delay, crate::fetch::now_unix())
            {
                say!(
                    error,
                    "{}",
                    scrub(&format!("cleanup record failed: {e:#}"), &telegram.token)
                );
            }
        } else {
            api.clear_sent();
        }
    }
    next
}

pub fn run(config_path: &Path, db: &Path) -> Result<()> {
    let telegram = config::load_telegram(config_path)?;
    let mut api = Api::new(&telegram.token, &telegram.api_url)?;
    // A local server keeps the files it serves, and only a message that will be
    // deleted needs its file named.
    api.keep_file_paths = telegram.is_local_api() && telegram.delete_after_secs.is_some();
    let client = Client::new(&telegram.embedding_url, &telegram.embedding_model)
        .context("cannot set up the embedding client")?;
    let http_health = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;
    // The folder scan writes passages and drops their vectors, so the vec
    // module must be registered before the connection opens.
    crate::vec::load();
    let inbox_cfg = config::load_inbox(config_path)?;
    // The folders on disk, so a press can send the file instead of its text.
    let shelf = Shelf::load(config_path, &inbox_cfg, inbox_cfg.max_file_bytes)?;
    let mut conn = Connection::open(db).with_context(|| format!("cannot open {}", db.display()))?;
    cleanup::ensure(&conn)?;
    let _ = conn.pragma_update(None, "mmap_size", 3_000_000_000_i64);
    search::ensure_indexes(&conn)?;

    // Keep the four logs an earlier version let grow without a bound.
    crate::logs::rotate_known();

    say!(info, "gc bot");
    say!(info, "config:            {}", config_path.display());
    say!(info, "database:          {}", db.display());
    say!(info, "inbox:             {}", inbox_cfg.path.display());
    say!(
        info,
        "allowed chats:     {}",
        telegram.allowed_chat_ids.len()
    );
    say!(
        info,
        "delete after:      {}",
        match telegram.delete_after_secs {
            Some(secs) => format!("{} s", secs),
            None => "off".to_string(),
        }
    );
    say!(
        info,
        "bot API:           {}{}",
        telegram.api_url,
        if telegram.is_local_api() {
            " (local: files are read from disk)"
        } else {
            ""
        }
    );
    say!(
        info,
        "file cap:          {} MB",
        inbox_cfg.max_file_bytes / 1_048_576
    );
    say!(info, "embedding server:  {}", telegram.embedding_url);
    say!(
        info,
        "folders on disk:   {} (a 全文 press sends the file)",
        shelf.roots.len()
    );
    // The chat has buttons, not commands. The menu lives on Telegram's side and
    // an earlier bot on this token may have left one, so it is cleared once.
    clear_commands(&api);
    // A process killed between the write and the folder scan leaves a file in
    // the inbox with no document, and the message that sent it is already gone.
    // The sweep is idempotent, so this costs nothing on a clean start.
    let template = crate::xposts::template_of(&conn);
    match inbox::sweep(&mut conn, &inbox_cfg, template) {
        Ok(counts) if counts.new + counts.changed > 0 => {
            say!(
                info,
                "inbox sweep: {} file(s) indexed, {} passage(s), {} vector job(s) queued",
                counts.new + counts.changed,
                counts.passages,
                counts.jobs
            );
            if counts.jobs > 0 && server_is_up(&http_health, &telegram.embedding_url) {
                if let Err(e) = crate::jobs::drain(
                    db,
                    &telegram.embedding_url,
                    &telegram.embedding_model,
                    Some(EMBED_CAP),
                    900,
                ) {
                    say!(
                        error,
                        "{}",
                        scrub(
                            &format!("embedding after the sweep: {e:#}"),
                            &telegram.token
                        )
                    );
                }
            }
        }
        Ok(counts) => {
            let skipped = counts.skipped_total();
            if skipped > 0 {
                say!(info, "inbox sweep: nothing new, {skipped} file(s) skipped");
            }
        }
        Err(e) => say!(
            error,
            "{}",
            scrub(&format!("inbox sweep failed: {e:#}"), &telegram.token)
        ),
    }
    // A restart must not lose track: what is due now is deleted before the
    // first poll, and what is not due waits for its own sweep.
    match cleanup::sweep(&conn, &api, crate::fetch::now_unix()) {
        Ok(report) if !report.quiet() => say!(info, "{}", report.line()),
        Ok(_) => {}
        Err(e) => say!(
            error,
            "{}",
            scrub(&format!("cleanup sweep failed: {e:#}"), &telegram.token)
        ),
    }
    say!(info, "polling getUpdates; Ctrl-C to stop");

    let mut store = page::Store::new();
    let mut offset: Option<i64> = None;
    loop {
        match api.get_updates(offset) {
            Ok(updates) => {
                offset = handle_updates(
                    &api,
                    &telegram,
                    &http_health,
                    &mut conn,
                    &client,
                    &mut store,
                    &shelf,
                    db,
                    &inbox_cfg,
                    telegram.delete_after_secs,
                    updates,
                    offset,
                );
                // The poll returned, so a due row is deleted now, not at the
                // end of the next long poll.
                match cleanup::sweep(&conn, &api, crate::fetch::now_unix()) {
                    Ok(report) if !report.quiet() => say!(info, "{}", report.line()),
                    Ok(_) => {}
                    Err(e) => say!(
                        error,
                        "{}",
                        scrub(&format!("cleanup sweep failed: {e:#}"), &telegram.token)
                    ),
                }
                // A bound on the logs that launchd keeps open.
                crate::logs::rotate_known();
            }
            Err(e) => {
                say!(
                    error,
                    "{}",
                    scrub(&format!("poll failed: {e:#}"), &telegram.token)
                );
                sleep(Duration::from_secs(3));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn any_text_is_a_query() {
        assert_eq!(
            classify("  安远木材厂 "),
            Incoming::Query("安远木材厂".to_string())
        );
        assert_eq!(
            classify("how much did the car repair cost"),
            Incoming::Query("how much did the car repair cost".to_string())
        );
    }

    #[test]
    fn start_and_help_are_commands() {
        assert_eq!(classify("/start"), Incoming::Help);
        assert_eq!(classify("/help"), Incoming::Help);
        assert_eq!(classify("/help@gouchen_bot"), Incoming::Help);
        assert_eq!(classify("  /start  "), Incoming::Help);
        assert_eq!(classify(""), Incoming::Ignore);
        assert_eq!(classify("   "), Incoming::Ignore);
    }

    #[test]
    fn the_allow_list_decides() {
        let allowed = [7, -100_200];
        assert!(is_allowed(7, &allowed));
        assert!(is_allowed(-100_200, &allowed));
        assert!(!is_allowed(8, &allowed));
        assert!(!is_allowed(7, &[]));
    }

    #[test]
    fn html_characters_are_escaped() {
        assert_eq!(escape("a < b && c > d"), "a &lt; b &amp;&amp; c &gt; d");
        assert_eq!(escape("plain"), "plain");
    }

    #[test]
    fn the_reply_holds_three_passages_with_titles_and_scores() {
        let hits = vec![
            Hit {
                title: "岳父岳母简历".into(),
                body: "1988.7.～1994.11.安远木材厂工作".into(),
                score: Some(0.799),
                note: None,
                ordinal: 0,
                context: Vec::new(),
            },
            Hit {
                title: "second".into(),
                body: "another passage".into(),
                score: Some(0.75),
                note: None,
                ordinal: 0,
                context: Vec::new(),
            },
            Hit {
                title: "third".into(),
                body: "one more".into(),
                score: None,
                note: None,
                ordinal: 0,
                context: Vec::new(),
            },
        ];
        let text = page::render(&hits, page::window(0, hits.len()), None);
        assert!(
            text.contains("1. <b>岳父岳母简历</b> — cos 0.799"),
            "{text}"
        );
        assert!(text.contains("1988.7.～1994.11.安远木材厂工作"), "{text}");
        assert!(text.contains("2. <b>second</b> — cos 0.750"), "{text}");
        assert!(text.contains("3. <b>third</b> — no score"), "{text}");
    }

    #[test]
    fn a_long_passage_is_cut_and_says_so() {
        let hits = vec![Hit {
            title: "long".into(),
            body: "木".repeat(9000),
            score: Some(0.5),
            note: None,
            ordinal: 0,
            context: Vec::new(),
        }];
        let text = page::render(&hits, page::window(0, hits.len()), None);
        assert!(
            text.chars().count() <= REPLY_LIMIT,
            "{}",
            text.chars().count()
        );
        assert!(text.ends_with('…'), "{text}");
    }

    #[test]
    fn a_passage_with_html_is_not_renderable_as_html() {
        let hits = vec![Hit {
            title: "t".into(),
            body: "if a < b && c > d".into(),
            score: Some(0.1),
            note: None,
            ordinal: 0,
            context: Vec::new(),
        }];
        let text = page::render(&hits, page::window(0, hits.len()), None);
        assert!(text.contains("if a &lt; b &amp;&amp; c &gt; d"), "{text}");
    }

    #[test]
    fn a_version_note_says_that_a_passage_is_old() {
        let hits = vec![Hit {
            title: "t".into(),
            body: "body".into(),
            score: Some(0.5),
            note: Some("old version 2024-01-01 · superseded by 2026-06-01".into()),
            ordinal: 0,
            context: Vec::new(),
        }];
        let text = page::render(&hits, page::window(0, hits.len()), None);
        assert!(
            text.contains("cos 0.500 · old version 2024-01-01 · superseded by 2026-06-01"),
            "{text}"
        );
    }

    #[test]
    fn the_token_never_appears_in_a_log_line() {
        let token = "123456:AAH-secret";
        let message = format!("error for url {API}/bot{token}/getUpdates");
        assert!(scrub(&message, token).contains("<token>"));
        assert!(!scrub(&message, token).contains("AAH-secret"));
    }

    #[test]
    fn the_largest_photo_is_the_upload() {
        let sizes = vec![
            PhotoSize {
                file_id: "small".into(),
                file_size: Some(100),
                width: 90,
                height: 90,
            },
            PhotoSize {
                file_id: "big".into(),
                file_size: Some(900),
                width: 1280,
                height: 960,
            },
        ];
        let file = largest_photo(&sizes).unwrap();
        assert_eq!(file.file_id, "big");
        assert_eq!(file.name, "photo-1280x960.jpg");
    }

    #[test]
    fn an_upload_reply_names_every_skipped_file() {
        let report = inbox::Report {
            files_written: 1,
            indexed: 1,
            passages: 3,
            queued: 3,
            skipped: vec![
                ("locked.zip".to_string(), inbox::ENCRYPTED.to_string()),
                ("a.txt".to_string(), inbox::DUPLICATE.to_string()),
            ],
        };
        let text = render_upload(&report, false, 3);
        assert!(text.contains("indexed <b>1</b> file, 3 passages"), "{text}");
        assert!(text.contains("已入队 3 个向量任务。"), "{text}");
        assert!(!text.contains("embedded now"), "{text}");
        assert!(text.contains("locked.zip</b> — encrypted"), "{text}");
        assert!(text.contains("a.txt</b> — duplicate"), "{text}");
    }

    #[test]
    fn an_upload_reply_lists_ten_skips_and_counts_the_rest() {
        let skipped: Vec<(String, String)> = (0..12)
            .map(|i| (format!("junk{i}.bin"), inbox::UNSUPPORTED.to_string()))
            .collect();
        let report = inbox::Report {
            files_written: 1,
            indexed: 1,
            passages: 2,
            queued: 0,
            skipped,
        };
        let text = render_upload(&report, true, 0);
        assert!(text.contains("skipped 12:"), "{text}");
        assert!(text.contains("junk9.bin"), "ten shown: {text}");
        assert!(
            !text.contains("junk10.bin"),
            "eleven is one too many: {text}"
        );
        assert!(text.contains("… and 2 more"), "{text}");
        assert!(
            text.chars().count() <= REPLY_LIMIT,
            "{}",
            text.chars().count()
        );
        assert!(text.contains("embedded now."), "{text}");
    }

    #[test]
    fn a_drained_upload_says_embedded_and_a_queued_one_never_does() {
        let report = inbox::Report {
            files_written: 1,
            indexed: 1,
            passages: 7,
            queued: 7,
            skipped: Vec::new(),
        };
        assert!(render_upload(&report, true, 0).contains("embedded now."));
        let queued = render_upload(&report, true, 68);
        assert!(queued.contains("已入队 68 个向量任务。"), "{queued}");
        assert!(!queued.contains("embedded now"), "{queued}");
    }

    #[test]
    fn a_rate_limit_wait_is_read_from_the_body() {
        let body = r#"{"ok":false,"error_code":429,"description":"Too Many Requests: retry after 12","parameters":{"retry_after":12}}"#;
        assert_eq!(retry_after_from(body), Some(12));
        let only_text = r#"{"ok":false,"description":"Too Many Requests: retry after 7"}"#;
        assert_eq!(retry_after_from(only_text), Some(7));
        assert_eq!(retry_after_from("{}"), None);
    }

    /// A tiny Bot API on loopback: `getFile` answers what the test says, every
    /// `/file/` request is a 404, every path and every sent body is kept, and a
    /// method named in `fail` answers 400.
    struct FakeApi {
        base: String,
        seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        posts: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
    }

    fn fake_api(get_file: Option<(String, u64)>) -> FakeApi {
        fake_api_with(get_file, None)
    }

    fn fake_api_with(get_file: Option<(String, u64)>, fail: Option<&'static str>) -> FakeApi {
        fake_api_built(get_file, fail, None)
    }

    /// A server that refuses both delete methods with this description, as
    /// Telegram does for a message it will not delete.
    fn fake_api_refusing_deletes(description: &'static str) -> FakeApi {
        fake_api_built(None, None, Some(description))
    }

    fn fake_api_built(
        get_file: Option<(String, u64)>,
        fail: Option<&'static str>,
        delete_error: Option<&'static str>,
    ) -> FakeApi {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let posts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        let bodies = posts.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                if reader.read_line(&mut request).is_err() {
                    continue;
                }
                let mut length = 0usize;
                loop {
                    let mut header = String::new();
                    match reader.read_line(&mut header) {
                        Ok(0) | Err(_) => break,
                        Ok(_) if header == "\r\n" => break,
                        Ok(_) => {
                            if let Some(value) = header
                                .split_once(':')
                                .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                                .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                            {
                                length = value;
                            }
                        }
                    }
                }
                let mut sent = vec![0u8; length];
                let _ = reader.read_exact(&mut sent);
                let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                log.lock().unwrap().push(path.clone());
                bodies
                    .lock()
                    .unwrap()
                    .push((path.clone(), String::from_utf8_lossy(&sent).to_string()));
                let (status, body) = if path.contains("getFile") {
                    match &get_file {
                        Some((file_path, size)) => (
                            200,
                            format!(
                                r#"{{"ok":true,"result":{{"file_id":"f","file_path":"{file_path}","file_size":{size}}}}}"#
                            ),
                        ),
                        None => (404, r#"{"ok":false}"#.to_string()),
                    }
                } else if path.starts_with("/file/") {
                    // A local server serves no HTTP file endpoint.
                    (404, "no file here".to_string())
                } else if path.contains("deleteMessage") && delete_error.is_some() {
                    (
                        400,
                        format!(
                            r#"{{"ok":false,"error_code":400,"description":"{}"}}"#,
                            delete_error.unwrap_or_default()
                        ),
                    )
                } else if fail.is_some_and(|method| path.contains(method)) {
                    (
                        400,
                        r#"{"ok":false,"description":"Bad Request"}"#.to_string(),
                    )
                } else if path.contains("deleteMyCommands") {
                    (200, r#"{"ok":true,"result":true}"#.to_string())
                } else if path.contains("getUpdates") {
                    (200, r#"{"ok":true,"result":[]}"#.to_string())
                } else if path.contains("sendDocument") {
                    // The id, and the file id a local server would name.
                    (
                        200,
                        r#"{"ok":true,"result":{"message_id":1,"document":{"file_id":"f"}}}"#
                            .to_string(),
                    )
                } else {
                    (200, r#"{"ok":true,"result":{"message_id":1}}"#.to_string())
                };
                let mut stream = stream;
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        FakeApi { base, seen, posts }
    }

    #[test]
    fn the_base_url_is_used_for_every_method() {
        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        api.send(7, "hello").unwrap();
        assert!(api.get_updates(None).unwrap().is_empty());
        let seen = fake.seen.lock().unwrap().clone();
        assert!(
            seen.contains(&"/bot1:abc/sendMessage".to_string()),
            "sendMessage went to the configured base: {seen:?}"
        );
        assert!(
            seen.iter()
                .any(|path| path.starts_with("/bot1:abc/getUpdates")),
            "getUpdates went to the configured base: {seen:?}"
        );
        for path in &seen {
            assert!(path.starts_with("/bot1:abc/"), "{path}");
        }
    }

    #[test]
    fn an_absolute_file_path_is_read_from_disk_and_never_downloaded() {
        let dir = std::env::temp_dir().join(format!("gc-bot-local-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("note.txt");
        let body = "text the local server already wrote";
        std::fs::write(&path, body).unwrap();

        let fake = fake_api(Some((path.display().to_string(), body.len() as u64)));
        let api = Api::new("1:abc", &fake.base).unwrap();
        let bytes = api.fetch_file("f", None).unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), body);
        let seen = fake.seen.lock().unwrap().clone();
        assert!(
            seen.iter().all(|path| !path.starts_with("/file/")),
            "a local path must not be downloaded: {seen:?}"
        );
        assert!(
            seen.iter().any(|path| path.contains("getFile")),
            "getFile was still asked: {seen:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_still_being_written_is_read_after_its_size_arrives() {
        let dir = std::env::temp_dir().join(format!("gc-bot-partial-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("half.txt");
        std::fs::write(&path, "abc").unwrap();
        let writer = path.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            std::fs::write(&writer, "abcdef").unwrap();
        });
        let bytes = read_local_file(&path, Some(6), Duration::from_secs(5)).unwrap();
        handle.join().unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), "abcdef");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_that_never_reaches_its_size_is_an_error() {
        let dir = std::env::temp_dir().join(format!("gc-bot-short-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("short.txt");
        std::fs::write(&path, "abc").unwrap();
        let error = read_local_file(&path, Some(10), Duration::from_millis(250))
            .expect_err("a short file must not be read");
        let text = format!("{error:#}");
        assert!(text.contains("of the 10 bytes"), "{text}");
        assert!(text.contains("still being written"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn hits(n: usize) -> Vec<Hit> {
        (0..n)
            .map(|i| Hit {
                ordinal: 0,
                context: Vec::new(),
                title: format!("hit {i}"),
                body: format!("body {i}"),
                score: Some(0.5),
                note: None,
            })
            .collect()
    }

    /// What the bot sent, as JSON, for one method.
    fn sent(fake: &FakeApi, method: &str) -> Vec<serde_json::Value> {
        fake.posts
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| path.contains(method))
            .map(|(_, body)| serde_json::from_str(body).unwrap())
            .collect()
    }

    /// A bot config with exactly one allowed chat.
    fn telegram_for(chat: i64) -> Telegram {
        Telegram {
            token: "1:abc".to_string(),
            allowed_chat_ids: vec![chat],
            embedding_url: "http://127.0.0.1:1".to_string(),
            embedding_model: "m".to_string(),
            api_url: "http://127.0.0.1:1".to_string(),
            delete_after_secs: Some(600),
        }
    }

    fn inbox_config() -> config::InboxConfig {
        config::InboxConfig {
            path: PathBuf::from("/tmp/inbox"),
            max_file_bytes: 2_097_152,
            max_files_per_archive: 20,
            max_archive_bytes: 20_971_520,
        }
    }

    /// One clean-button press, as Telegram sends it.
    fn clean_press(chat: i64, message_id: i64) -> Update {
        Update {
            update_id: 1,
            message: None,
            callback_query: Some(CallbackQuery {
                id: "cb-clean".to_string(),
                data: Some(page::CLEAN.to_string()),
                message: Some(Message {
                    message_id,
                    chat: Chat { id: chat },
                    text: None,
                    document: None,
                    photo: None,
                }),
            }),
        }
    }

    /// Run one press through the real update path. `allowed` is the only chat
    /// on the list; `chat` is where the press came from.
    fn press_clean(fake: &FakeApi, conn: &mut Connection, allowed: i64, chat: i64, message: i64) {
        let api = Api::new("1:abc", &fake.base).unwrap();
        let telegram = telegram_for(allowed);
        let client = Client::new(&telegram.embedding_url, &telegram.embedding_model).unwrap();
        let http = reqwest::blocking::Client::new();
        let mut store = page::Store::new();
        handle_updates(
            &api,
            &telegram,
            &http,
            conn,
            &client,
            &mut store,
            &Shelf::empty(),
            Path::new("/tmp/none.db"),
            &inbox_config(),
            telegram.delete_after_secs,
            vec![clean_press(chat, message)],
            None,
        );
    }

    /// Every `deleteMessages` call, as chat id and ids.
    fn deletes(fake: &FakeApi) -> Vec<(i64, Vec<i64>)> {
        fake.posts
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| path.contains("deleteMessages"))
            .map(|(_, body)| {
                let body: serde_json::Value = serde_json::from_str(body).unwrap();
                let ids = body["message_ids"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|id| id.as_i64())
                    .collect();
                (body["chat_id"].as_i64().unwrap(), ids)
            })
            .collect()
    }

    /// The popup text of the last `answerCallbackQuery` that carried one.
    fn answer_text(fake: &FakeApi) -> Option<String> {
        fake.posts
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| path.contains("answerCallbackQuery"))
            .filter_map(|(_, body)| serde_json::from_str::<serde_json::Value>(body).ok())
            .filter_map(|body| {
                body["text"]
                    .as_str()
                    .map(str::to_string)
                    .filter(|text| !text.is_empty())
            })
            .last()
    }

    fn state_of(conn: &Connection, chat: i64, message: i64) -> String {
        conn.query_row(
            "SELECT state FROM bot_messages WHERE chat_id = ?1 AND message_id = ?2",
            [chat, message],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn recorded() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        cleanup::ensure(&conn).unwrap();
        conn
    }

    fn note_sent(chat: i64, message: i64) -> cleanup::Sent {
        cleanup::Sent {
            chat_id: chat,
            message_id: message,
            file_path: None,
        }
    }

    #[test]
    fn a_press_cleans_this_chat_and_leaves_another_chat_alone() {
        let fake = fake_api(None);
        let mut conn = recorded();
        let now = crate::fetch::now_unix();
        // Chat 7: the user's message, the reply with the button, and one more.
        cleanup::record_turn(
            &conn,
            Some((7, 11)),
            &[note_sent(7, 12), note_sent(7, 13)],
            600,
            now,
        )
        .unwrap();
        // Chat 8 is not the one that presses.
        cleanup::record_turn(&conn, Some((8, 21)), &[note_sent(8, 22)], 600, now).unwrap();

        // The button rides on message 12, so that is where the press comes from.
        press_clean(&fake, &mut conn, 7, 7, 12);

        let calls = deletes(&fake);
        assert_eq!(
            calls.len(),
            2,
            "one batch, then the button's own message: {calls:?}"
        );
        assert_eq!(calls[0].0, 7);
        assert_eq!(calls[0].1, vec![11, 13]);
        assert_eq!(calls[1], (7, vec![12]));
        assert_eq!(answer_text(&fake).unwrap(), "已清理 2 条。");
        for id in [11, 12, 13] {
            assert_eq!(state_of(&conn, 7, id), "deleted", "chat 7 message {id}");
        }
        for id in [21, 22] {
            assert_eq!(state_of(&conn, 8, id), "pending", "chat 8 message {id}");
        }
        assert!(calls.iter().all(|(chat, _)| *chat == 7), "{calls:?}");

        // A second press finds every row already `deleted`, so it deletes
        // nothing again and says so.
        let before = deletes(&fake).len();
        press_clean(&fake, &mut conn, 7, 7, 12);
        assert_eq!(deletes(&fake).len(), before, "a deleted row is skipped");
        assert_eq!(
            answer_text(&fake).unwrap(),
            "已清理 0 条，没有可清理的消息。"
        );
    }

    #[test]
    fn a_press_with_nothing_waiting_says_zero() {
        let fake = fake_api(None);
        let mut conn = recorded();
        press_clean(&fake, &mut conn, 7, 7, 12);
        assert!(deletes(&fake).is_empty(), "nothing to delete");
        assert_eq!(
            answer_text(&fake).unwrap(),
            "已清理 0 条，没有可清理的消息。"
        );
    }

    #[test]
    fn a_press_counts_a_row_past_48_hours_as_not_deleted() {
        let fake = fake_api(None);
        let mut conn = recorded();
        let now = crate::fetch::now_unix();
        // Recorded 49 hours ago: no right can delete it now.
        cleanup::record_turn(&conn, Some((7, 11)), &[], 600, now - 49 * 3_600).unwrap();
        press_clean(&fake, &mut conn, 7, 7, 12);

        assert!(
            deletes(&fake).iter().all(|(_, ids)| !ids.contains(&11)),
            "a message past 48 hours is never sent"
        );
        assert_eq!(state_of(&conn, 7, 11), "expired");
        let reason: String = conn
            .query_row(
                "SELECT reason FROM bot_messages WHERE chat_id = 7 AND message_id = 11",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(reason.contains("48"), "{reason}");
        assert_eq!(
            answer_text(&fake).unwrap(),
            "已清理 0 条，1 条超过 48 小时，Telegram 不允许删除。"
        );
    }

    #[test]
    fn a_press_from_another_chat_does_nothing() {
        let fake = fake_api(None);
        let mut conn = recorded();
        let now = crate::fetch::now_unix();
        cleanup::record_turn(&conn, Some((8, 21)), &[], 600, now).unwrap();
        // The list holds chat 7 only; the press comes from chat 8.
        press_clean(&fake, &mut conn, 7, 8, 21);

        assert!(deletes(&fake).is_empty(), "no delete from another chat");
        assert!(answer_text(&fake).is_none(), "no answer, no message");
        assert_eq!(state_of(&conn, 8, 21), "pending");
    }

    #[test]
    fn the_clean_button_rides_on_the_last_part_of_a_split_reply() {
        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let body = "段".repeat(page::DOC_LIMIT + 200);
        send_parts(&api, 7, "head", &body).unwrap();

        let parts = sent(&fake, "sendMessage");
        assert_eq!(parts.len(), 2, "the long text goes as two messages");
        assert!(
            parts[0].get("reply_markup").is_none(),
            "the first part carries no button"
        );
        let rows = &parts[1]["reply_markup"]["inline_keyboard"];
        assert_eq!(rows.as_array().unwrap().len(), 1, "one row, one button");
        assert_eq!(rows[0][0]["text"], page::CLEAN_LABEL);
        assert_eq!(rows[0][0]["callback_data"], page::CLEAN);
    }

    #[test]
    fn every_reply_carries_the_one_clean_button() {
        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        api.send(7, "hello").unwrap();
        let parts = sent(&fake, "sendMessage");
        let rows = &parts[0]["reply_markup"]["inline_keyboard"];
        assert_eq!(
            rows.as_array().unwrap().len(),
            1,
            "one button, nothing else"
        );
        assert_eq!(rows[0][0]["text"], "🧹 清理消息");
    }

    #[test]
    fn the_command_menu_is_cleared_once_at_startup_with_the_default_scope() {
        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        clear_commands(&api);
        let bodies = sent(&fake, "deleteMyCommands");
        assert_eq!(bodies.len(), 1, "one call, once, at startup");
        assert!(
            bodies[0].get("scope").is_none(),
            "an empty body asks for the default scope: {}",
            bodies[0]
        );
    }

    #[test]
    fn a_failed_command_clear_is_logged_and_the_bot_still_polls() {
        let fake = fake_api_with(None, Some("deleteMyCommands"));
        let api = Api::new("1:abc", &fake.base).unwrap();
        // One log line, no panic, and the next poll still works.
        clear_commands(&api);
        assert!(
            api.get_updates(None).unwrap().is_empty(),
            "the bot keeps polling after the menu call fails"
        );
        assert_eq!(
            sent(&fake, "deleteMyCommands").len(),
            1,
            "it tried once and did not retry"
        );
    }

    #[test]
    fn a_button_press_edits_the_same_message_to_the_next_window() {
        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let mut store = page::Store::new();
        let id = store.remember("木材厂", search::Options::default());
        let all = hits(12);

        serve_page(
            &api,
            &mut store,
            7,
            9,
            "cb1",
            &format!("p:{id}:3"),
            |_, _, _| {
                Ok(page::Page {
                    hits: all.clone(),
                    filter: None,
                    docs: Vec::new(),
                })
            },
        );

        let edits = sent(&fake, "editMessageText");
        assert_eq!(edits.len(), 1, "one page, one edit, no new message");
        let body = &edits[0];
        assert_eq!(body["message_id"], 9);
        assert_eq!(body["chat_id"], 7);
        let text = body["text"].as_str().unwrap();
        assert!(text.starts_with("第 4–6 条，共 12 条"), "{text}");
        assert!(text.contains("4. <b>hit 3</b>"), "{text}");
        assert!(!text.contains("7. <b>hit 6</b>"), "{text}");
        // The first row opens the documents, the second pages.
        let rows = &body["reply_markup"]["inline_keyboard"];
        assert_eq!(rows[0][0]["text"], "全文 1");
        let row = &rows[1];
        assert_eq!(row[0]["text"], "◀ 上一页");
        assert_eq!(row[0]["callback_data"], format!("p:{id}:0"));
        assert_eq!(row[1]["text"], "下一页 ▶");
        assert_eq!(row[1]["callback_data"], format!("p:{id}:6"));
    }

    #[test]
    fn a_press_past_the_end_edits_to_the_last_page_and_says_so() {
        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let mut store = page::Store::new();
        let id = store.remember("rental", search::Options::default());
        let all = hits(12);

        serve_page(
            &api,
            &mut store,
            7,
            9,
            "cb1",
            &format!("p:{id}:42"),
            |_, _, _| {
                Ok(page::Page {
                    hits: all.clone(),
                    filter: None,
                    docs: Vec::new(),
                })
            },
        );

        let body = &sent(&fake, "editMessageText")[0];
        let text = body["text"].as_str().unwrap();
        assert!(
            text.starts_with("第 10–12 条，共 12 条 · 已回到最后一页"),
            "{text}"
        );
        let row = &body["reply_markup"]["inline_keyboard"][1];
        assert_eq!(row.as_array().unwrap().len(), 1, "no page after the last");
        assert_eq!(row[0]["text"], "◀ 上一页");
    }

    #[test]
    fn the_same_press_twice_is_the_same_edit() {
        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let mut store = page::Store::new();
        let id = store.remember("木材厂", search::Options::default());
        let all = hits(12);
        for callback in ["cb1", "cb2"] {
            serve_page(
                &api,
                &mut store,
                7,
                9,
                callback,
                &format!("p:{id}:3"),
                |_, _, _| {
                    Ok(page::Page {
                        hits: all.clone(),
                        filter: None,
                        docs: Vec::new(),
                    })
                },
            );
        }
        let edits = sent(&fake, "editMessageText");
        assert_eq!(edits.len(), 2);
        assert_eq!(edits[0], edits[1], "the same press must edit the same text");
        assert_eq!(sent(&fake, "answerCallbackQuery").len(), 2);
    }

    #[test]
    fn an_expired_button_says_so_and_edits_nothing() {
        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let mut store = page::Store::new();
        let id = store.remember("gone", search::Options::default());
        // A day later the id is gone from the store.
        store.age_out(&id);

        serve_page(
            &api,
            &mut store,
            7,
            9,
            "cb1",
            &format!("p:{id}:3"),
            |_, _, _| panic!("an expired id must not search"),
        );

        assert!(sent(&fake, "editMessageText").is_empty());
        let answers = sent(&fake, "answerCallbackQuery");
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0]["text"], page::EXPIRED);
        assert_eq!(answers[0]["show_alert"], true);
        let messages = sent(&fake, "sendMessage");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["text"], page::EXPIRED);
    }

    #[test]
    fn the_button_is_answered_even_when_the_edit_fails() {
        let fake = fake_api_with(None, Some("editMessageText"));
        let api = Api::new("1:abc", &fake.base).unwrap();
        let mut store = page::Store::new();
        let id = store.remember("木材厂", search::Options::default());
        let all = hits(12);

        serve_page(
            &api,
            &mut store,
            7,
            9,
            "cb1",
            &format!("p:{id}:3"),
            |_, _, _| {
                Ok(page::Page {
                    hits: all.clone(),
                    filter: None,
                    docs: Vec::new(),
                })
            },
        );

        // The edit is a 400 here, and the press is still answered.
        assert_eq!(sent(&fake, "editMessageText").len(), 1);
        assert_eq!(sent(&fake, "answerCallbackQuery").len(), 1);
        let answer = &sent(&fake, "answerCallbackQuery")[0];
        assert_eq!(answer["callback_query_id"], "cb1");
    }

    #[test]
    fn a_press_for_a_query_with_no_hits_sends_a_message_not_an_edit() {
        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let mut store = page::Store::new();
        let id = store.remember("木材厂", search::Options::default());
        serve_page(
            &api,
            &mut store,
            7,
            9,
            "cb1",
            &format!("p:{id}:0"),
            |_, _, _| Ok(page::Page::default()),
        );
        assert!(sent(&fake, "editMessageText").is_empty());
        assert_eq!(sent(&fake, "sendMessage").len(), 1);
    }

    #[test]
    fn the_first_reply_shows_three_hits_and_a_next_button() {
        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let all = hits(12);
        let w = page::window(0, all.len());
        let markup = page::markup_with("ab12cd", w, all[w.start..w.end].len());
        api.send_with(7, &page::render(&all[w.start..w.end], w, None), markup)
            .unwrap();
        let body = &sent(&fake, "sendMessage")[0];
        let text = body["text"].as_str().unwrap();
        assert!(text.starts_with("第 1–3 条，共 12 条"), "{text}");
        assert!(text.contains("3. <b>hit 2</b>"), "{text}");
        let rows = &body["reply_markup"]["inline_keyboard"];
        assert_eq!(rows[0].as_array().unwrap().len(), 3, "one 全文 per hit");
        assert_eq!(rows[1].as_array().unwrap().len(), 1, "next page only");
        assert_eq!(rows[1][0]["text"], "下一页 ▶");
    }

    /// A database with twelve small documents, so a `全文 N` press can really
    /// look one up.
    fn twelve(conn: &Connection) {
        conn.execute_batch(crate::phase0::DOCUMENTS_SCHEMA).unwrap();
        conn.execute_batch(
            "CREATE TABLE passages (id INTEGER PRIMARY KEY, doc_key TEXT, title TEXT,
                 body TEXT, ordinal INTEGER)",
        )
        .unwrap();
        for i in 0..12 {
            conn.execute(
                "INSERT INTO documents (doc_key, source, external_id, title, body, markup,
                     text_bytes, chars, han_chars, is_empty, is_bookmark, created)
                 VALUES (?1, 'folder', 'e', ?2, ?3, '', 0, 0, 0, 0, 0, '2026-01-01')",
                rusqlite::params![
                    format!("k{i}"),
                    format!("hit {i}"),
                    format!("document {i} body")
                ],
            )
            .unwrap();
        }
    }

    /// The whole path with the callback data the bot really sent: first page,
    /// press `下一页 ▶`, take `全文 1` from the message that came back, press it,
    /// and the document that arrives is hit 4 — the first hit on that page.
    #[test]
    fn the_first_button_on_page_two_opens_the_fourth_hit() {
        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let mut store = page::Store::new();
        let conn = Connection::open_in_memory().unwrap();
        twelve(&conn);
        let all = hits(12);
        let docs: Vec<String> = (0..12).map(|i| format!("k{i}")).collect();
        let id = store.remember_page("water bill", search::Options::default(), &docs);

        // The first page, as the bot sends it: `下一页 ▶` is `p:<id>:3`.
        let first = page::window(0, 12);
        api.send_with(
            7,
            &page::render(&all[0..3], first, None),
            page::markup_with(&id, first, 3),
        )
        .unwrap();
        let sent_first = sent(&fake, "sendMessage");
        let next = &sent_first[0]["reply_markup"]["inline_keyboard"][1][0];
        assert_eq!(next["text"], "下一页 ▶");
        let next_data = next["callback_data"].as_str().unwrap().to_string();

        // Press it: the message is edited to page 2, `第 4–6 条`.
        let (all2, docs2) = (all.clone(), docs.clone());
        serve_page(&api, &mut store, 7, 9, "cb1", &next_data, move |_, _, _| {
            Ok(page::Page {
                hits: all2.clone(),
                filter: None,
                docs: docs2.clone(),
            })
        });
        let edits = sent(&fake, "editMessageText");
        assert_eq!(edits.len(), 1);
        let text = edits[0]["text"].as_str().unwrap();
        assert!(text.starts_with("第 4–6 条，共 12 条"), "{text}");
        let button = &edits[0]["reply_markup"]["inline_keyboard"][0][0];
        assert_eq!(button["text"], "全文 1");
        let doc_data = button["callback_data"].as_str().unwrap().to_string();
        assert_eq!(doc_data, format!("d:{id}:3"), "page 2 starts at rank 3");

        // Press `全文 1` on page 2: the document of hit 4, never hit 1.
        serve_document(
            &api,
            &mut store,
            &conn,
            &Shelf::empty(),
            7,
            "cb2",
            &doc_data,
        );
        let sent_after = sent(&fake, "sendMessage");
        assert_eq!(sent_after.len(), 2, "one new message: the document");
        let whole = sent_after[1]["text"].as_str().unwrap();
        assert!(whole.contains("document 3 body"), "{whole}");
        assert!(!whole.contains("document 0 body"), "{whole}");
    }

    /// Every page is a new search, and the reranker can order it differently.
    /// The press opens the document the page showed, not the one that held the
    /// same rank in the first search.
    #[test]
    fn a_page_with_another_order_opens_the_document_it_shows() {
        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let mut store = page::Store::new();
        let conn = Connection::open_in_memory().unwrap();
        twelve(&conn);
        let all = hits(12);
        let docs: Vec<String> = (0..12).map(|i| format!("k{i}")).collect();
        let id = store.remember_page("water bill", search::Options::default(), &docs);

        let first = page::window(0, 12);
        api.send_with(
            7,
            &page::render(&all[0..3], first, None),
            page::markup_with(&id, first, 3),
        )
        .unwrap();
        let next_data = sent(&fake, "sendMessage")[0]["reply_markup"]["inline_keyboard"][1][0]
            ["callback_data"]
            .as_str()
            .unwrap()
            .to_string();

        // Page 2 comes back reversed: rank 3 is `k8`, not `k3`.
        let mut reversed = hits(12);
        reversed.reverse();
        let reversed_docs: Vec<String> = (0..12).rev().map(|i| format!("k{i}")).collect();
        let (h, d) = (reversed.clone(), reversed_docs.clone());
        serve_page(&api, &mut store, 7, 9, "cb1", &next_data, move |_, _, _| {
            Ok(page::Page {
                hits: h.clone(),
                filter: None,
                docs: d.clone(),
            })
        });
        let edits = sent(&fake, "editMessageText");
        assert_eq!(edits.len(), 1);
        let text = edits[0]["text"].as_str().unwrap();
        assert!(text.starts_with("第 4–6 条，共 12 条"), "{text}");
        assert!(text.contains("hit 8"), "the page shows hit 8 first: {text}");
        let doc_data = edits[0]["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(doc_data, format!("d:{id}:3"));

        serve_document(
            &api,
            &mut store,
            &conn,
            &Shelf::empty(),
            7,
            "cb2",
            &doc_data,
        );
        let sent_after = sent(&fake, "sendMessage");
        assert_eq!(sent_after.len(), 2);
        let whole = sent_after[1]["text"].as_str().unwrap();
        assert!(whole.contains("document 8 body"), "{whole}");
        assert!(!whole.contains("document 3 body"), "{whole}");
    }

    /// A later search with fewer hits leaves no button for a rank it no longer
    /// has: a press of an old button says the hit is gone and sends nothing.
    #[test]
    fn a_rank_the_new_page_no_longer_has_says_the_hit_is_gone() {
        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let mut store = page::Store::new();
        let conn = Connection::open_in_memory().unwrap();
        twelve(&conn);
        let all = hits(12);
        let docs: Vec<String> = (0..12).map(|i| format!("k{i}")).collect();
        let id = store.remember_page("water bill", search::Options::default(), &docs);

        let first = page::window(0, 12);
        api.send_with(
            7,
            &page::render(&all[0..3], first, None),
            page::markup_with(&id, first, 3),
        )
        .unwrap();
        let next_data = sent(&fake, "sendMessage")[0]["reply_markup"]["inline_keyboard"][1][0]
            ["callback_data"]
            .as_str()
            .unwrap()
            .to_string();

        // The new search found five hits, so its last page holds ranks 3 and 4.
        let short = hits(5);
        let short_docs: Vec<String> = (0..5).map(|i| format!("k{i}")).collect();
        let (h, d) = (short.clone(), short_docs.clone());
        serve_page(&api, &mut store, 7, 9, "cb1", &next_data, move |_, _, _| {
            Ok(page::Page {
                hits: h.clone(),
                filter: None,
                docs: d.clone(),
            })
        });
        let edits = sent(&fake, "editMessageText");
        assert_eq!(edits.len(), 1);
        let text = edits[0]["text"].as_str().unwrap();
        assert!(text.starts_with("第 4–5 条，共 5 条"), "{text}");

        // Rank 7 was a hit on the first page's list; the page now has none.
        serve_document(
            &api,
            &mut store,
            &conn,
            &Shelf::empty(),
            7,
            "cb2",
            &format!("d:{id}:7"),
        );
        let sent_after = sent(&fake, "sendMessage");
        assert_eq!(sent_after.len(), 2, "the first page, then no document");
        assert_eq!(sent_after[1]["text"], "这一条已经不在结果里了。");
    }

    /// A page reached with `◀ 上一页` opens its own hits too, and the last page
    /// has no empty button.
    #[test]
    fn a_page_reached_by_the_previous_button_opens_its_own_hit() {
        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let mut store = page::Store::new();
        let all = hits(7);
        let docs: Vec<String> = (0..7).map(|i| format!("k{i}")).collect();
        let id = store.remember_page("rates", search::Options::default(), &docs);

        // Last page is window(6, 7): one hit, rank 6.
        let last = page::window(6, 7);
        api.send_with(
            7,
            &page::render(&all[6..7], last, None),
            page::markup_with(&id, last, 1),
        )
        .unwrap();
        let sent_last = sent(&fake, "sendMessage");
        let rows = &sent_last[0]["reply_markup"]["inline_keyboard"];
        assert_eq!(rows[0].as_array().unwrap().len(), 1, "one hit, one button");
        assert_eq!(rows[0][0]["callback_data"], format!("d:{id}:6"));
        assert_eq!(rows[1][0]["text"], "◀ 上一页");
        let prev_data = rows[1][0]["callback_data"].as_str().unwrap().to_string();

        let (all2, docs2) = (all.clone(), docs.clone());
        serve_page(&api, &mut store, 7, 9, "cb1", &prev_data, move |_, _, _| {
            Ok(page::Page {
                hits: all2.clone(),
                filter: None,
                docs: docs2.clone(),
            })
        });
        let edits = sent(&fake, "editMessageText");
        let text = edits[0]["text"].as_str().unwrap();
        assert!(text.starts_with("第 4–6 条，共 7 条"), "{text}");
        let rows = &edits[0]["reply_markup"]["inline_keyboard"];
        assert_eq!(rows[0][0]["callback_data"], format!("d:{id}:3"));
        assert_eq!(rows[0][2]["callback_data"], format!("d:{id}:5"));
    }

    /// A rank past the end of the stored list says so: it never opens another
    /// document.
    #[test]
    fn a_rank_past_the_stored_list_says_so_instead_of_opening_a_document() {
        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let mut store = page::Store::new();
        let docs = vec!["k0".to_string(), "k1".to_string()];
        let id = store.remember_page("rental", search::Options::default(), &docs);
        let conn = Connection::open_in_memory().unwrap();
        twelve(&conn);
        serve_document(
            &api,
            &mut store,
            &conn,
            &Shelf::empty(),
            7,
            "cb1",
            &format!("d:{id}:9"),
        );
        let sent_after = sent(&fake, "sendMessage");
        assert_eq!(sent_after.len(), 1);
        assert_eq!(sent_after[0]["text"], "这一条已经不在结果里了。");
    }

    /// The button names a key that is no longer in the index: the reply says
    /// so, and no other document is sent.
    #[test]
    fn a_document_gone_from_the_index_says_so_instead_of_opening_another() {
        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let mut store = page::Store::new();
        // The key was in the list the user saw; the document is gone now.
        let docs = vec!["k0".to_string(), "deleted".to_string()];
        let id = store.remember_page("rental", search::Options::default(), &docs);
        let conn = Connection::open_in_memory().unwrap();
        twelve(&conn);
        serve_document(
            &api,
            &mut store,
            &conn,
            &Shelf::empty(),
            7,
            "cb1",
            &format!("d:{id}:1"),
        );
        let sent_after = sent(&fake, "sendMessage");
        assert_eq!(sent_after.len(), 1);
        assert_eq!(sent_after[0]["text"], "找不到这份文档。");
    }

    /// A press opens the document of its own message. The stored order decides
    /// which document that is, so a new search with another order changes
    /// nothing.
    #[test]
    fn an_old_message_opens_the_document_it_showed_not_another() {
        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let mut store = page::Store::new();
        // Two lists of the same documents, in opposite orders.
        let old = store.remember_page(
            "old query",
            search::Options::default(),
            &["k1".to_string(), "k0".to_string()],
        );
        let new = store.remember_page(
            "new query",
            search::Options::default(),
            &["k0".to_string(), "k1".to_string()],
        );
        assert_ne!(old, new, "two queries, two ids");
        let conn = Connection::open_in_memory().unwrap();
        twelve(&conn);

        serve_document(
            &api,
            &mut store,
            &conn,
            &Shelf::empty(),
            7,
            "cb1",
            &format!("d:{old}:1"),
        );
        let sent_after = sent(&fake, "sendMessage");
        assert_eq!(sent_after.len(), 1);
        assert!(sent_after[0]["text"]
            .as_str()
            .unwrap()
            .contains("document 0 body"));

        serve_document(
            &api,
            &mut store,
            &conn,
            &Shelf::empty(),
            7,
            "cb2",
            &format!("d:{new}:1"),
        );
        let sent_after = sent(&fake, "sendMessage");
        assert_eq!(sent_after.len(), 2);
        assert!(sent_after[1]["text"]
            .as_str()
            .unwrap()
            .contains("document 1 body"));
    }

    /// An expired query says so and sends no document.
    #[test]
    fn an_expired_document_press_says_it_expired_and_sends_nothing() {
        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let mut store = page::Store::new();
        let id = store.remember("rental", search::Options::default());
        store.age_out(&id);
        let conn = Connection::open_in_memory().unwrap();
        twelve(&conn);
        serve_document(
            &api,
            &mut store,
            &conn,
            &Shelf::empty(),
            7,
            "cb1",
            &format!("d:{id}:0"),
        );
        let sent_after = sent(&fake, "sendMessage");
        assert_eq!(sent_after.len(), 1);
        assert_eq!(sent_after[0]["text"], page::EXPIRED);
    }

    /// An index of one row per place, and no passages: a press needs the row.
    fn places(conn: &Connection) {
        conn.execute_batch(crate::phase0::DOCUMENTS_SCHEMA).unwrap();
        crate::dedupe::ensure_column(conn).unwrap();
        conn.execute_batch("CREATE TABLE passages (id INTEGER PRIMARY KEY, doc_key TEXT);")
            .unwrap();
    }

    /// One stored row. `content` is the copy key, so two rows can be one
    /// document, as `gc dedupe` makes them.
    fn row(conn: &Connection, key: &str, source: &str, external_id: &str, content: &str) {
        conn.execute(
            "INSERT INTO documents (doc_key, source, external_id, title, body, markup,
                 text_bytes, chars, han_chars, is_empty, is_bookmark, created, content_key)
             VALUES (?1, ?2, ?3, 'Water invoice', 'the body of the invoice', '', 0, 0, 0, 0, 0,
                 '2026-05-04T00:00:00Z', ?4)",
            params![key, source, external_id, content],
        )
        .unwrap();
    }

    /// The bodies of every `path` the fake API saw, in order.
    fn bodies(fake: &FakeApi, method: &str) -> Vec<String> {
        fake.posts
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| path.contains(method))
            .map(|(_, body)| body.clone())
            .collect()
    }

    /// A press on a file hit sends the file itself, and nothing else.
    #[test]
    fn a_press_on_a_file_hit_sends_the_file() {
        let dir = std::env::temp_dir().join(format!("gc-bot-pdf-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("House")).unwrap();
        let bytes = b"%PDF-1.4 the bytes of one invoice";
        std::fs::write(dir.join("House/invoice.pdf"), bytes).unwrap();

        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let mut store = page::Store::new();
        let docs = vec!["folder:inbox:House/invoice.pdf".to_string()];
        let id = store.remember_page("invoice", search::Options::default(), &docs);
        let conn = Connection::open_in_memory().unwrap();
        places(&conn);
        row(
            &conn,
            "folder:inbox:House/invoice.pdf",
            "folder:inbox",
            "House/invoice.pdf",
            "",
        );
        let shelf = Shelf {
            roots: vec![("folder:inbox".to_string(), dir.clone())],
            cap: 1 << 20,
        };

        serve_document(
            &api,
            &mut store,
            &conn,
            &shelf,
            7,
            "cb1",
            &format!("d:{id}:0"),
        );

        let files = bodies(&fake, "sendDocument");
        assert_eq!(files.len(), 1, "one press, one file");
        let upload = &files[0];
        assert!(upload.contains("filename=\"invoice.pdf\""), "{upload}");
        assert!(upload.contains("Content-Type: application/pdf"), "{upload}");
        assert!(
            upload.contains("the bytes of one invoice"),
            "the bytes are sent as they are: {upload}"
        );
        assert!(
            upload.contains("Water invoice · 2026-05-04"),
            "the caption has the title and the date: {upload}"
        );
        assert!(
            upload.contains("House/invoice.pdf"),
            "the caption has the path: {upload}"
        );
        assert!(sent(&fake, "sendMessage").is_empty(), "no text as well");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One copy in the other folder is enough: the press sends that copy.
    #[test]
    fn a_merged_document_sends_the_copy_that_is_still_there() {
        let one = std::env::temp_dir().join(format!("gc-bot-copy-a-{}", std::process::id()));
        let two = std::env::temp_dir().join(format!("gc-bot-copy-b-{}", std::process::id()));
        std::fs::create_dir_all(&one).unwrap();
        std::fs::create_dir_all(&two).unwrap();
        std::fs::write(two.join("bill.png"), b"\x89PNG the only copy left").unwrap();

        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let mut store = page::Store::new();
        let docs = vec!["folder:onedrive:bill.png".to_string()];
        let id = store.remember_page("bill", search::Options::default(), &docs);
        let conn = Connection::open_in_memory().unwrap();
        places(&conn);
        row(
            &conn,
            "folder:onedrive:bill.png",
            "folder:onedrive",
            "bill.png",
            "content:aa",
        );
        row(
            &conn,
            "folder:inbox:bill.png",
            "folder:inbox",
            "bill.png",
            "content:aa",
        );
        let shelf = Shelf {
            roots: vec![
                ("folder:onedrive".to_string(), one.clone()),
                ("folder:inbox".to_string(), two.clone()),
            ],
            cap: 1 << 20,
        };

        serve_document(
            &api,
            &mut store,
            &conn,
            &shelf,
            7,
            "cb1",
            &format!("d:{id}:0"),
        );

        let files = bodies(&fake, "sendDocument");
        assert_eq!(files.len(), 1, "the copy in the second folder is sent");
        assert!(files[0].contains("the only copy left"), "{}", files[0]);
        assert!(files[0].contains("Content-Type: image/png"), "{}", files[0]);
        assert!(
            files[0].contains("gc-bot-copy-b-"),
            "the caption names the copy that was sent: {}",
            files[0]
        );
        let _ = std::fs::remove_dir_all(&one);
        let _ = std::fs::remove_dir_all(&two);
    }

    /// Every copy gone: one short line, then the text. The line names a path.
    #[test]
    fn a_document_with_every_copy_gone_says_so_and_sends_the_text() {
        let dir = std::env::temp_dir().join(format!("gc-bot-gone-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let mut store = page::Store::new();
        let docs = vec!["folder:inbox:gone.pdf".to_string()];
        let id = store.remember_page("gone", search::Options::default(), &docs);
        let conn = Connection::open_in_memory().unwrap();
        places(&conn);
        row(
            &conn,
            "folder:inbox:gone.pdf",
            "folder:inbox",
            "gone.pdf",
            "content:bb",
        );
        row(
            &conn,
            "folder:onedrive:gone.pdf",
            "folder:onedrive",
            "gone.pdf",
            "content:bb",
        );
        let shelf = Shelf {
            roots: vec![
                ("folder:inbox".to_string(), dir.clone()),
                ("folder:onedrive".to_string(), dir.join("elsewhere")),
            ],
            cap: 1 << 20,
        };

        serve_document(
            &api,
            &mut store,
            &conn,
            &shelf,
            7,
            "cb1",
            &format!("d:{id}:0"),
        );

        assert!(bodies(&fake, "sendDocument").is_empty(), "no file is sent");
        let messages = sent(&fake, "sendMessage");
        assert_eq!(messages.len(), 2, "the line, then the text");
        let line = messages[0]["text"].as_str().unwrap();
        assert!(line.starts_with("原文件不在了："), "{line}");
        assert!(line.contains("gone.pdf"), "the line names the path: {line}");
        assert!(line.ends_with("给你文字版："), "{line}");
        assert!(messages[1]["text"]
            .as_str()
            .unwrap()
            .contains("the body of the invoice"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file over the cap: the size, then the text. The file is not chunked.
    #[test]
    fn a_file_over_the_cap_says_the_size_and_sends_the_text() {
        let dir = std::env::temp_dir().join(format!("gc-bot-big-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("big.pdf"), vec![b'x'; 3 * 1_048_576]).unwrap();

        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let mut store = page::Store::new();
        let docs = vec!["folder:inbox:big.pdf".to_string()];
        let id = store.remember_page("big", search::Options::default(), &docs);
        let conn = Connection::open_in_memory().unwrap();
        places(&conn);
        row(&conn, "folder:inbox:big.pdf", "folder:inbox", "big.pdf", "");
        let shelf = Shelf {
            roots: vec![("folder:inbox".to_string(), dir.clone())],
            cap: 2 * 1_048_576,
        };

        serve_document(
            &api,
            &mut store,
            &conn,
            &shelf,
            7,
            "cb1",
            &format!("d:{id}:0"),
        );

        assert!(bodies(&fake, "sendDocument").is_empty(), "no part of it");
        let messages = sent(&fake, "sendMessage");
        assert_eq!(messages.len(), 2);
        let line = messages[0]["text"].as_str().unwrap();
        assert!(line.starts_with("文件太大：3.0 MB"), "{line}");
        assert!(line.contains("上限 2 MB"), "{line}");
        assert!(line.ends_with("给你文字版："), "{line}");
    }

    /// A web page has no file, so the text goes exactly as it did before.
    #[test]
    fn a_web_page_hit_still_sends_the_text() {
        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let mut store = page::Store::new();
        let docs = vec!["url:abc".to_string()];
        let id = store.remember_page("page", search::Options::default(), &docs);
        let conn = Connection::open_in_memory().unwrap();
        places(&conn);
        row(&conn, "url:abc", "blog", "abc", "");
        conn.execute(
            "UPDATE documents SET source_url = 'https://example.com/a' WHERE doc_key = 'url:abc'",
            [],
        )
        .unwrap();

        serve_document(
            &api,
            &mut store,
            &conn,
            &Shelf::empty(),
            7,
            "cb1",
            &format!("d:{id}:0"),
        );

        assert!(bodies(&fake, "sendDocument").is_empty());
        let messages = sent(&fake, "sendMessage");
        assert_eq!(messages.len(), 1, "one message, no line");
        let text = messages[0]["text"].as_str().unwrap();
        assert!(text.contains("https://example.com/a"), "{text}");
        assert!(text.contains("the body of the invoice"), "{text}");
    }

    /// A copy from another site says so above its text, with the original's
    /// URL: the copy has its own URL, so nothing else explains the other site.
    #[test]
    fn a_substitute_copy_says_what_it_is_and_names_the_original() {
        let document = search::Document {
            doc_key: "web:abc".to_string(),
            title: "QuePaxa".to_string(),
            source: "web".to_string(),
            path: String::new(),
            date: Some("2026-12-13T00:00:00Z".to_string()),
            url: Some("https://bford.info/pub/os/quepaxa/quepaxa.pdf".to_string()),
            body: "the text".to_string(),
            passages: 1,
            substitute_for: Some("https://dl.acm.org/doi/10.1145/3600006.3613150".to_string()),
        };
        let (head, _) = document_text(&document);
        assert!(
            head.contains("https://bford.info/pub/os/quepaxa/quepaxa.pdf"),
            "{head}"
        );
        assert!(
            head.contains("替代副本：原文 https://dl.acm.org/doi/10.1145/3600006.3613150"),
            "{head}"
        );
    }

    /// The caption takes the document's own date when the index has one, and
    /// the row's date when it does not.
    #[test]
    fn the_caption_takes_the_document_date_first() {
        let document = search::Document {
            doc_key: "folder:inbox:a.pdf".to_string(),
            title: "Water invoice".to_string(),
            source: "folder:inbox".to_string(),
            path: "a.pdf".to_string(),
            date: Some("2026-05-04T00:00:00Z".to_string()),
            url: None,
            body: String::new(),
            passages: 0,
            substitute_for: None,
        };
        let path = Path::new("/tmp/a.pdf");
        assert_eq!(
            caption_of(&document, path, Some("2026-04-30")),
            "Water invoice · 2026-04-30\n/tmp/a.pdf"
        );
        assert_eq!(
            caption_of(&document, path, None),
            "Water invoice · 2026-05-04\n/tmp/a.pdf"
        );
    }

    #[test]
    fn a_file_name_and_its_type_come_from_the_extension() {
        assert_eq!(mime_of("a.PDF"), "application/pdf");
        assert_eq!(mime_of("scan.JPG"), "image/jpeg");
        assert_eq!(mime_of("no-extension"), "application/octet-stream");
        assert_eq!(safe_name("  "), "document");
        assert_eq!(safe_name("a\"b\nc.pdf"), "a_b_c.pdf");
    }

    /// What a press would send, on the real index, and nothing is sent:
    ///
    /// ```text
    /// GC_DOCUMENT_PLAN=1 cargo test -p gc --lib live_document_plan -- --ignored --nocapture
    /// ```
    #[test]
    #[ignore = "reads the real index and prints what a press would send"]
    fn live_document_plan() {
        if std::env::var("GC_DOCUMENT_PLAN").as_deref() != Ok("1") {
            return;
        }
        let home = std::env::var("HOME").expect("HOME");
        let config_path = PathBuf::from(&home).join(".local/share/corpus/sources.yaml");
        let inbox_cfg = config::load_inbox(&config_path).expect("cannot read the config");
        let shelf = Shelf::load(&config_path, &inbox_cfg, inbox_cfg.max_file_bytes)
            .expect("cannot read the folders");
        let db = PathBuf::from(&home).join(".local/share/corpus/phase0.db");
        let conn = Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("cannot open the index");

        let keys: Vec<String> = conn
            .prepare("SELECT doc_key FROM documents ORDER BY doc_key")
            .expect("query")
            .query_map([], |row| row.get(0))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("keys");
        let (mut pdf, mut image, mut page, mut gone) = (false, false, false, false);
        for key in keys {
            let Some(document) = search::document(&conn, &key).expect("document") else {
                continue;
            };
            let plan = delivery(&conn, &shelf, &document).expect("plan");
            let wanted = match &plan {
                Delivery::File { path, .. } => {
                    let name = path.to_string_lossy().to_ascii_lowercase();
                    if name.ends_with(".pdf") {
                        !std::mem::replace(&mut pdf, true)
                    } else if [".png", ".jpg", ".jpeg"]
                        .iter()
                        .any(|extension| name.ends_with(extension))
                    {
                        !std::mem::replace(&mut image, true)
                    } else {
                        false
                    }
                }
                Delivery::Text => document.url.is_some() && !std::mem::replace(&mut page, true),
                Delivery::Gone { .. } => !std::mem::replace(&mut gone, true),
                Delivery::TooBig { .. } => false,
            };
            if !wanted {
                continue;
            }
            say!(info, "\nkey:     {}", document.doc_key);
            say!(info, "source:  {}", document.source);
            match &plan {
                Delivery::File { path, caption } => {
                    say!(info, "sends:   the file {}", short_path(path));
                    say!(info, "caption: {}", caption.replace('\n', "\n         "));
                }
                Delivery::Text => say!(info, "sends:   the text of a web page"),
                Delivery::Gone { path } => {
                    say!(info, "sends:   the line, then the text");
                    say!(info, "line:    原文件不在了：{path}。给你文字版：");
                }
                Delivery::TooBig { bytes } => say!(info, "sends:   too big, {bytes} bytes"),
            }
        }
        assert!(pdf && image && page, "the index holds all three kinds");
    }

    /// The two paths no fake server can prove: a real `sendDocument`, and a
    /// short document sent as one message. The bot's own chat id refuses with
    /// `403 Forbidden: the bot can't send messages to the bot`, so the two
    /// probes go to the one chat the config allows, small and labelled. They
    /// run only when asked, and never as part of `cargo test`:
    ///
    /// ```text
    /// GC_TELEGRAM_LIVE=1 cargo test -p gc --lib live_send -- --ignored --nocapture
    /// ```
    #[test]
    #[ignore = "sends two small messages to the chat in the config"]
    fn live_send_path() {
        if std::env::var("GC_TELEGRAM_LIVE").as_deref() != Ok("1") {
            return;
        }
        let home = std::env::var("HOME").expect("HOME");
        let config_path = PathBuf::from(&home).join(".local/share/corpus/sources.yaml");
        let telegram = config::load_telegram(&config_path).expect("cannot read the config");
        let chat = *telegram
            .allowed_chat_ids
            .first()
            .expect("the config allows no chat");
        let api = Api::new(&telegram.token, &telegram.api_url).expect("cannot build the client");

        // One message: a document short enough that it cannot split.
        let header = "gc send test".to_string();
        let body = "这一条是发送路径的测试，可以删掉。".repeat(12);
        let ids = send_parts(&api, chat, &header, &body).expect("the short send failed");
        assert_eq!(ids.len(), 1, "a short document must be one message");
        say!(info, "one message: id {ids:?}");

        // One file: the `.txt` path, named with CJK so the multipart header is
        // proven on a name Telegram must keep as it is.
        let name = "gc-send-test-测试.txt";
        let bytes = format!("{header}\n\n{body}");
        let id = api
            .send_document(
                chat,
                name,
                "text/plain",
                bytes.as_bytes(),
                "gc send test: small file, safe to delete",
            )
            .expect("sendDocument failed");
        say!(info, "one file: {name}, {} bytes -> id {id}", bytes.len());
    }

    // ------------------------------------------------------ the cleanup table

    /// How many calls of one method the fake server saw, by its exact path.
    fn calls(fake: &FakeApi, method: &str) -> usize {
        let wanted = format!("/{method}");
        fake.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|path| path.ends_with(&wanted))
            .count()
    }

    fn row_state(conn: &Connection, chat_id: i64, message_id: i64) -> (String, Option<String>) {
        conn.query_row(
            "select state, reason from bot_messages where chat_id = ?1 and message_id = ?2",
            params![chat_id, message_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    }

    fn sent_row(chat_id: i64, message_id: i64) -> cleanup::Sent {
        cleanup::Sent {
            chat_id,
            message_id,
            file_path: None,
        }
    }

    #[test]
    fn a_turn_is_deleted_only_after_its_delay() {
        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        cleanup::ensure(&conn).unwrap();
        cleanup::record_turn(&conn, Some((7, 1)), &[sent_row(7, 2)], 600, 1_000).unwrap();

        let early = cleanup::sweep(&conn, &api, 1_599).unwrap();
        assert!(early.quiet(), "a row that is not due does nothing");
        assert_eq!(calls(&fake, "deleteMessages"), 0);

        let due = cleanup::sweep(&conn, &api, 1_600).unwrap();
        assert_eq!(due.deleted, 2);
        let bodies = sent(&fake, "deleteMessages");
        assert_eq!(bodies.len(), 1, "both sides of the turn, one call");
        assert_eq!(bodies[0]["chat_id"], 7);
        assert_eq!(bodies[0]["message_ids"], json!([1, 2]));
        assert_eq!(row_state(&conn, 7, 1).0, "deleted");
        assert_eq!(row_state(&conn, 7, 2).0, "deleted");
    }

    #[test]
    fn a_zero_delay_deletes_at_once() {
        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        cleanup::ensure(&conn).unwrap();
        cleanup::record_turn(&conn, Some((7, 1)), &[sent_row(7, 2)], 0, 1_000).unwrap();

        let report = cleanup::sweep(&conn, &api, 1_000).unwrap();
        assert_eq!(report.deleted, 2, "nothing waits when the delay is 0");
    }

    #[test]
    fn a_batch_over_100_is_split_into_two_calls() {
        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        cleanup::ensure(&conn).unwrap();
        let batch: Vec<cleanup::Sent> = (1..=150).map(|id| sent_row(7, id)).collect();
        cleanup::record_turn(&conn, None, &batch, 0, 1_000).unwrap();

        let report = cleanup::sweep(&conn, &api, 1_000).unwrap();
        assert_eq!(report.deleted, 150);
        let bodies = sent(&fake, "deleteMessages");
        assert_eq!(bodies.len(), 2, "100 ids at most in one call");
        assert_eq!(bodies[0]["message_ids"].as_array().unwrap().len(), 100);
        assert_eq!(bodies[1]["message_ids"].as_array().unwrap().len(), 50);
    }

    #[test]
    fn a_row_older_than_the_window_is_expired_once_and_never_retried() {
        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        cleanup::ensure(&conn).unwrap();
        cleanup::record_turn(&conn, Some((7, 1)), &[], 600, 1_000).unwrap();

        // The bot was off for three days, so the wait ended long ago.
        let late = cleanup::sweep(&conn, &api, 1_000 + 3 * 24 * 60 * 60).unwrap();
        assert_eq!(late.late, 1, "a row past 48 hours is a bug");
        assert_eq!(late.expired, 1);
        assert_eq!(calls(&fake, "deleteMessage"), 0, "it is not even tried");
        let (state, reason) = row_state(&conn, 7, 1);
        assert_eq!(state, "expired");
        assert!(reason.unwrap_or_default().contains("48"), "{state}");

        let again = cleanup::sweep(&conn, &api, 1_000 + 4 * 24 * 60 * 60).unwrap();
        assert!(again.quiet(), "an expired row is never retried");
        assert_eq!(calls(&fake, "deleteMessage"), 0);
    }

    #[test]
    fn a_refused_delete_is_expired_with_its_reason_and_not_retried() {
        let fake = fake_api_refusing_deletes("Bad Request: message to delete not found");
        let api = Api::new("1:abc", &fake.base).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        cleanup::ensure(&conn).unwrap();
        cleanup::record_turn(&conn, Some((7, 1)), &[], 0, 1_000).unwrap();

        let report = cleanup::sweep(&conn, &api, 1_000).unwrap();
        assert_eq!(report.expired, 1);
        assert_eq!(calls(&fake, "deleteMessages"), 1);
        assert_eq!(
            calls(&fake, "deleteMessage"),
            1,
            "the one row is asked alone"
        );
        let (state, reason) = row_state(&conn, 7, 1);
        assert_eq!(state, "expired");
        assert!(
            reason.as_deref().unwrap_or("").contains("not found"),
            "{reason:?}"
        );

        // The same row is not tried again on the next sweep.
        let again = cleanup::sweep(&conn, &api, 2_000).unwrap();
        assert!(again.quiet());
        assert_eq!(calls(&fake, "deleteMessages"), 1);
    }

    #[test]
    fn a_failed_delete_that_may_pass_waits_for_the_next_sweep() {
        let fake = fake_api_with(None, Some("deleteMessages"));
        let api = Api::new("1:abc", &fake.base).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        cleanup::ensure(&conn).unwrap();
        cleanup::record_turn(&conn, Some((7, 1)), &[], 0, 1_000).unwrap();

        // A 400 that is not one of the permanent refusals is retried.
        let report = cleanup::sweep(&conn, &api, 1_000).unwrap();
        assert_eq!(report.waiting, 1);
        assert_eq!(row_state(&conn, 7, 1).0, "pending");
    }

    #[test]
    fn a_file_goes_with_its_message_and_no_other_file_goes() {
        let dir = std::env::temp_dir().join(format!("gc-bot-clean-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let reply = dir.join("reply.txt");
        let other = dir.join("other.txt");
        std::fs::write(&reply, "the text of the reply").unwrap();
        std::fs::write(&other, "not a file of that message").unwrap();

        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        cleanup::ensure(&conn).unwrap();
        cleanup::record_turn(
            &conn,
            None,
            &[cleanup::Sent {
                chat_id: 7,
                message_id: 9,
                file_path: Some(reply.display().to_string()),
            }],
            0,
            1_000,
        )
        .unwrap();

        cleanup::sweep(&conn, &api, 1_000).unwrap();
        assert!(!reply.exists(), "the reply's own file goes with it");
        assert!(other.exists(), "another file in the same folder stays");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `.txt` reply names the file a local server keeps, so the sweep can
    /// remove that one copy later.
    #[test]
    fn a_sent_file_is_recorded_for_later_removal() {
        let dir = std::env::temp_dir().join(format!("gc-bot-kept-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("reply.txt");
        std::fs::write(&path, "the text of the reply").unwrap();

        let fake = fake_api(Some((path.display().to_string(), 23)));
        let mut api = Api::new("1:abc", &fake.base).unwrap();
        api.keep_file_paths = true;
        api.send_document(7, "reply.txt", "text/plain", b"the text", "cap")
            .unwrap();
        let sent = api.take_sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].chat_id, 7);
        assert_eq!(sent[0].file_path.as_deref(), Some(path.to_str().unwrap()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A whole turn through the poll path: `/help` records the user's message
    /// and the bot's reply. With the feature off, nothing is recorded.
    #[test]
    fn a_turn_is_recorded_and_the_off_switch_records_nothing() {
        let fake = fake_api(None);
        let api = Api::new("1:abc", &fake.base).unwrap();
        let client = Client::new("http://127.0.0.1:9", "m").unwrap();
        let http = reqwest::blocking::Client::new();
        let inbox = config::InboxConfig {
            path: std::env::temp_dir().join("gc-bot-cleanup-inbox"),
            max_file_bytes: 1 << 20,
            max_files_per_archive: 10,
            max_archive_bytes: 1 << 20,
        };
        let telegram = |delay| Telegram {
            token: "1:abc".to_string(),
            allowed_chat_ids: vec![7],
            embedding_url: "http://127.0.0.1:9".to_string(),
            embedding_model: "m".to_string(),
            api_url: fake.base.clone(),
            delete_after_secs: delay,
        };
        let update = || -> Update {
            serde_json::from_value(json!({
                "update_id": 5,
                "message": {"message_id": 11, "chat": {"id": 7}, "text": "/help"}
            }))
            .unwrap()
        };

        let mut conn = Connection::open_in_memory().unwrap();
        cleanup::ensure(&conn).unwrap();
        let mut store = page::Store::new();
        handle_updates(
            &api,
            &telegram(Some(600)),
            &http,
            &mut conn,
            &client,
            &mut store,
            &Shelf::empty(),
            &inbox.path,
            &inbox,
            Some(600),
            vec![update()],
            None,
        );
        let rows: Vec<(i64, String, String)> = conn
            .prepare("select message_id, direction, state from bot_messages order by message_id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                (1, "outgoing".to_string(), "pending".to_string()),
                (11, "incoming".to_string(), "pending".to_string()),
            ]
        );

        // The off switch: the same turn, and the table stays empty.
        let mut empty = Connection::open_in_memory().unwrap();
        cleanup::ensure(&empty).unwrap();
        handle_updates(
            &api,
            &telegram(None),
            &http,
            &mut empty,
            &client,
            &mut store,
            &Shelf::empty(),
            &inbox.path,
            &inbox,
            None,
            vec![update()],
            None,
        );
        let count: i64 = empty
            .query_row("select count(*) from bot_messages", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0, "off means nothing is recorded");
    }
}
