use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// Contents of `sources.yaml`. Only `corpus_dir` is required today.
#[derive(Debug, Deserialize)]
struct RawConfig {
    corpus_dir: Option<PathBuf>,
}

#[derive(Debug)]
pub struct Config {
    pub corpus_dir: PathBuf,
}

/// `~/.local/share/corpus/sources.yaml`
pub fn default_path() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or_else(|| {
        anyhow!("HOME is not set, so the default config path is unknown. Pass --config <FILE>.")
    })?;
    Ok(PathBuf::from(home).join(".local/share/corpus/sources.yaml"))
}

pub fn load(path: &Path) -> Result<Config> {
    let text = std::fs::read_to_string(path).with_context(|| {
        format!(
            "cannot read config file {}\nExpected a sources.yaml with a corpus_dir key.",
            path.display()
        )
    })?;

    let raw: RawConfig = serde_yaml::from_str(&text)
        .with_context(|| format!("cannot parse config file {} as YAML", path.display()))?;

    let corpus_dir = raw.corpus_dir.ok_or_else(|| {
        anyhow!(
            "config file {} has no `corpus_dir` key.\nAdd one, for example:\n\n    corpus_dir: ~/.local/share/corpus\n",
            path.display()
        )
    })?;

    Ok(Config {
        corpus_dir: expand_tilde(corpus_dir),
    })
}

/// Where the bot looks for the embedding server unless the config says otherwise.
pub const DEFAULT_EMBEDDING_URL: &str = "http://127.0.0.1:8080";
pub const DEFAULT_EMBEDDING_MODEL: &str = "nemotron";

/// The public Bot API. `telegram.api_url` replaces it, for every call.
pub const DEFAULT_API_URL: &str = "https://api.telegram.org";
/// The public API's own cap for a bot download.
pub const PUBLIC_API_MAX_FILE_MB: u64 = 20;
/// What a self-hosted Bot API server (`--local`) may serve.
pub const LOCAL_API_MAX_FILE_MB: u64 = 2048;

/// The `telegram` section of `sources.yaml`.
#[derive(Debug, Clone)]
pub struct Telegram {
    pub token: String,
    pub allowed_chat_ids: Vec<i64>,
    pub embedding_url: String,
    pub embedding_model: String,
    /// Where every Bot API call goes.
    pub api_url: String,
    /// How long the bot waits before it deletes a turn from the chat. `None`
    /// is `off`: nothing is recorded and nothing is deleted.
    pub delete_after_secs: Option<u64>,
}

impl Telegram {
    /// True when a self-hosted Bot API server answers, not the public one.
    pub fn is_local_api(&self) -> bool {
        self.api_url != DEFAULT_API_URL
    }
}

#[derive(Debug, Deserialize)]
struct RawTelegram {
    token: Option<String>,
    allowed_chat_ids: Option<Vec<i64>>,
    embedding_url: Option<String>,
    embedding_model: Option<String>,
    api_url: Option<String>,
    delete_after_secs: Option<RawDeleteAfter>,
}

/// `delete_after_secs` is a number of seconds, or the word `off`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawDeleteAfter {
    Seconds(u64),
    Word(String),
}

/// The default wait before the bot deletes a turn: ten minutes.
pub const DEFAULT_DELETE_AFTER_SECS: u64 = 600;

#[derive(Debug, Deserialize)]
struct RawFile {
    telegram: Option<RawTelegram>,
    reader: Option<RawReader>,
    fetch: Option<RawFetch>,
    ocr: Option<RawOcr>,
    folders: Option<Vec<RawFolder>>,
    inbox: Option<RawInbox>,
}

/// The `inbox` section: where a file sent to the bot lands, and the caps on it.
/// Every cap has a default, so a config without this section still works.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxConfig {
    pub path: PathBuf,
    /// Largest single file, measured before it is written.
    pub max_file_bytes: u64,
    /// Most files one archive may bring.
    pub max_files_per_archive: usize,
    /// Most bytes one archive may unpack in total.
    pub max_archive_bytes: u64,
}

/// Telegram's own `getFile` limit, so a bigger cap would only fail later.
pub const DEFAULT_INBOX_MAX_FILE_MB: u64 = 20;
pub const DEFAULT_INBOX_MAX_FILES_PER_ARCHIVE: usize = 200;
pub const DEFAULT_INBOX_MAX_ARCHIVE_MB: u64 = 500;

#[derive(Debug, Deserialize)]
struct RawInbox {
    path: Option<String>,
    max_file_mb: Option<u64>,
    max_files_per_archive: Option<usize>,
    max_archive_mb: Option<u64>,
}

/// Read the `inbox` section. The folder defaults to `<corpus_dir>/inbox`.
pub fn load_inbox(path: &Path) -> Result<InboxConfig> {
    let corpus_dir = load(path)?.corpus_dir;
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read config file {}", path.display()))?;
    let raw: RawFile = serde_yaml::from_str(&text)
        .with_context(|| format!("cannot parse config file {} as YAML", path.display()))?;
    // The cap a bot may ask for is the cap of the API it talks to.
    let api_url = api_url_from(
        raw.telegram
            .as_ref()
            .and_then(|telegram| telegram.api_url.as_deref()),
        path,
    )?;
    let local_api = api_url != DEFAULT_API_URL;
    let raw = raw.inbox.unwrap_or(RawInbox {
        path: None,
        max_file_mb: None,
        max_files_per_archive: None,
        max_archive_mb: None,
    });
    let dir = raw
        .path
        .as_deref()
        .map(str::trim)
        .filter(|dir| !dir.is_empty())
        .map(|dir| expand_tilde(PathBuf::from(dir)))
        .unwrap_or_else(|| corpus_dir.join("inbox"));
    let default_file_mb = if local_api {
        LOCAL_API_MAX_FILE_MB
    } else {
        PUBLIC_API_MAX_FILE_MB
    };
    let max_file_mb = raw.max_file_mb.unwrap_or(default_file_mb);
    if !local_api && max_file_mb > PUBLIC_API_MAX_FILE_MB {
        bail!(
            "`inbox.max_file_mb` is {max_file_mb} in {}, but the public Bot API \
             (telegram.api_url {DEFAULT_API_URL}) serves {PUBLIC_API_MAX_FILE_MB} MB per file.\n\
             Lower it, or set `telegram.api_url` to a local Bot API server.",
            path.display()
        );
    }
    let max_archive_mb = raw.max_archive_mb.unwrap_or(DEFAULT_INBOX_MAX_ARCHIVE_MB);
    if max_file_mb == 0 || max_archive_mb == 0 {
        bail!(
            "the `inbox` section of {} has a zero cap.\n\
             Give `max_file_mb` and `max_archive_mb` a positive number.",
            path.display()
        );
    }
    Ok(InboxConfig {
        path: dir,
        max_file_bytes: max_file_mb * 1024 * 1024,
        max_files_per_archive: raw
            .max_files_per_archive
            .unwrap_or(DEFAULT_INBOX_MAX_FILES_PER_ARCHIVE)
            .max(1),
        max_archive_bytes: max_archive_mb * 1024 * 1024,
    })
}

/// One entry of the top-level `folders` list.
#[derive(Debug, Deserialize)]
struct RawFolder {
    id: Option<String>,
    path: Option<String>,
    images: Option<bool>,
    exclude: Option<Vec<String>>,
    include: Option<Vec<String>>,
}

/// A directory the folder source indexes. `id` is the stable source id, so the
/// folder can move without losing the identity of what is in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderSource {
    pub id: String,
    pub path: PathBuf,
    /// `images: false` passes images over like an unknown extension: no OCR,
    /// no skip reason, and any image document stored earlier is deleted.
    pub images: bool,
    /// Glob patterns relative to the folder. A path that matches is dropped
    /// before anything is read.
    pub exclude: Vec<String>,
    /// When this is not empty, the folder is a whitelist: only these paths are
    /// read. An entry is a path (`tax`), a path inside the folder
    /// (`Documents/Scanned Documents`) or a glob on one name
    /// (`1Password Emergency Kit *.pdf`). A folder that is on the way to an
    /// entry is walked down, never read.
    pub include: Vec<String>,
}

/// Check one `include` entry. It must stay inside the folder: a path that
/// climbs out would read a different part of the disk than the one named.
fn check_include(id: &str, config: &Path, entry: &str) -> Result<()> {
    if entry.starts_with('/') || entry.starts_with('~') || entry.split('/').any(|part| part == "..")
    {
        bail!(
            "folder `{id}` in {} has the `include` entry `{entry}`.\n\
             Write a path relative to the folder, with no `..`, for example `tax/2026`.",
            config.display()
        );
    }
    Ok(())
}

/// Check an `exclude` pattern the way the scan will read it.
fn check_exclude(id: &str, path: &Path, pattern: &str) -> Result<()> {
    let rule = if pattern.starts_with('!') {
        pattern.to_string()
    } else {
        format!("!{pattern}")
    };
    ignore::overrides::OverrideBuilder::new(Path::new("."))
        .add(&rule)
        .map_err(|error| {
            anyhow!(
                "folder `{id}` in {} has the `exclude` pattern `{pattern}`: {error}\n\
                 Write a glob relative to the folder, for example `photos/**`.",
                path.display()
            )
        })?;
    Ok(())
}

/// Read the `folders` list. Nothing is indexed that is not listed here, and a
/// bad entry is a clear error rather than a skip.
pub fn load_folders(path: &Path) -> Result<Vec<FolderSource>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read config file {}", path.display()))?;
    let raw: RawFile = serde_yaml::from_str(&text)
        .with_context(|| format!("cannot parse config file {} as YAML", path.display()))?;
    let Some(folders) = raw.folders else {
        return Ok(Vec::new());
    };

    let mut found: Vec<FolderSource> = Vec::new();
    for (index, folder) in folders.iter().enumerate() {
        let id = folder.id.as_deref().map(str::trim).unwrap_or("");
        if id.is_empty() {
            bail!(
                "folders[{index}] in {} has no `id`.\n\
                 Give it a short name, for example `notes`.",
                path.display()
            );
        }
        if !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            bail!(
                "folders[{index}] in {} has the id `{id}`.\n\
                 Use letters, digits, `-` and `_` only: the id is part of every doc_key.",
                path.display()
            );
        }
        if found.iter().any(|known| known.id == id) {
            bail!(
                "two folders in {} use the id `{id}`. Give each folder its own id.",
                path.display()
            );
        }
        let Some(dir) = folder
            .path
            .as_deref()
            .map(str::trim)
            .filter(|dir| !dir.is_empty())
        else {
            bail!(
                "folder `{id}` in {} has no `path`.\nGive it the directory to index.",
                path.display()
            );
        };
        let mut exclude: Vec<String> = Vec::new();
        for pattern in folder.exclude.iter().flatten() {
            let pattern = pattern.trim();
            if pattern.is_empty() {
                bail!(
                    "folder `{id}` in {} has an empty `exclude` pattern.\nDelete it or write a glob.",
                    path.display()
                );
            }
            check_exclude(id, path, pattern)?;
            exclude.push(pattern.to_string());
        }
        let mut include: Vec<String> = Vec::new();
        for entry in folder.include.iter().flatten() {
            let entry = entry.trim().trim_end_matches('/');
            if entry.is_empty() {
                bail!(
                    "folder `{id}` in {} has an empty `include` entry.\nDelete it or write a path.",
                    path.display()
                );
            }
            check_include(id, path, entry)?;
            include.push(entry.to_string());
        }
        found.push(FolderSource {
            id: id.to_string(),
            path: expand_tilde(PathBuf::from(dir)),
            images: folder.images.unwrap_or(true),
            exclude,
            include,
        });
    }
    Ok(found)
}

/// The `fetch` section of `sources.yaml`: whether an import queues page
/// fetches by itself.
pub const DEFAULT_AUTO_QUEUE: bool = false;
pub const DEFAULT_MAX_PER_IMPORT: usize = 20;
/// The last resort is off until it is asked for: a walled page keeps its stub.
pub const DEFAULT_FALLBACK_BY_SEARCH: bool = false;
/// Most search results tried for one walled page.
pub const DEFAULT_SEARCH_MAX_RESULTS: usize = 5;
/// The most the search may try, whatever the config says.
pub const MAX_SEARCH_RESULTS: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchConfig {
    /// Off by default: you pick what gets fetched.
    pub auto_queue: bool,
    /// Most fetch jobs one import may add.
    pub max_per_import: usize,
    /// On: a page the readers could not take is searched for by its title, and
    /// the first honest copy is stored as its own document.
    pub fallback_by_search: bool,
    /// Most search results tried for one walled page.
    pub search_max_results: usize,
}

#[derive(Debug, Deserialize)]
struct RawFetch {
    auto_queue: Option<bool>,
    max_per_import: Option<usize>,
    fallback_by_search: Option<String>,
    search_max_results: Option<usize>,
}

/// Read the `fetch` section. A config without it keeps the fetches manual.
pub fn load_fetch(path: &Path) -> Result<FetchConfig> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read config file {}", path.display()))?;
    let raw: RawFile = serde_yaml::from_str(&text)
        .with_context(|| format!("cannot parse config file {} as YAML", path.display()))?;
    let raw = raw.fetch.unwrap_or(RawFetch {
        auto_queue: None,
        max_per_import: None,
        fallback_by_search: None,
        search_max_results: None,
    });
    // `on` and `off` only: a typo in a switch that changes what is stored must
    // stop the run, not pick a side.
    let fallback_by_search = match raw
        .fallback_by_search
        .as_deref()
        .map(str::trim)
        .map(str::to_lowercase)
        .as_deref()
    {
        None => DEFAULT_FALLBACK_BY_SEARCH,
        Some("on") => true,
        Some("off") => false,
        Some(other) => bail!(
            "`fetch.fallback_by_search` is `{other}` in {}.\nUse `on` or `off`.",
            path.display()
        ),
    };
    Ok(FetchConfig {
        auto_queue: raw.auto_queue.unwrap_or(DEFAULT_AUTO_QUEUE),
        max_per_import: raw.max_per_import.unwrap_or(DEFAULT_MAX_PER_IMPORT).max(1),
        fallback_by_search,
        search_max_results: raw
            .search_max_results
            .unwrap_or(DEFAULT_SEARCH_MAX_RESULTS)
            .clamp(1, MAX_SEARCH_RESULTS),
    })
}

/// Defaults for the pictures pasted into a note. They are loose on purpose:
/// the index is meant to hold what you saved, and a cap that fires is a note
/// with less text in it.
pub const DEFAULT_MAX_IMAGE_BYTES: usize = 25 * 1024 * 1024;
pub const DEFAULT_MAX_IMAGES_PER_NOTE: usize = 50;
pub const DEFAULT_MAX_TEXT_PER_IMAGE: usize = 20_000;

/// The `ocr` section of `sources.yaml`: what a note may spend on its pictures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrConfig {
    /// Largest picture read, in bytes.
    pub max_image_bytes: usize,
    /// Pictures read in one note. The others keep their marker and no text.
    pub max_images_per_note: usize,
    /// Characters kept from one picture.
    pub max_text_per_image: usize,
    /// Keys the config left out, so the run can say which default it used.
    pub defaults: Vec<&'static str>,
}

impl Default for OcrConfig {
    fn default() -> Self {
        Self {
            max_image_bytes: DEFAULT_MAX_IMAGE_BYTES,
            max_images_per_note: DEFAULT_MAX_IMAGES_PER_NOTE,
            max_text_per_image: DEFAULT_MAX_TEXT_PER_IMAGE,
            defaults: Vec::new(),
        }
    }
}

impl OcrConfig {
    /// One line naming the defaults in force, or `None` when the config sets
    /// every cap.
    pub fn default_note(&self) -> Option<String> {
        match self.defaults.as_slice() {
            [] => None,
            [one] => Some(format!(
                "ocr.{one} is not in the config, so its default is in use"
            )),
            keys => Some(format!(
                "{} are not in the config, so their defaults are in use",
                keys.iter()
                    .map(|key| format!("ocr.{key}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawOcr {
    max_image_bytes: Option<usize>,
    max_images_per_note: Option<usize>,
    max_text_per_image: Option<usize>,
}

/// Read the `ocr` section. A missing key keeps its default and is named in
/// `defaults`; a cap is a limit, not a credential, so it never stops the run.
pub fn load_ocr(path: &Path) -> Result<OcrConfig> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read config file {}", path.display()))?;
    let raw: RawFile = serde_yaml::from_str(&text)
        .with_context(|| format!("cannot parse config file {} as YAML", path.display()))?;
    let raw = raw.ocr.unwrap_or(RawOcr {
        max_image_bytes: None,
        max_images_per_note: None,
        max_text_per_image: None,
    });

    let mut defaults = Vec::new();
    let max_image_bytes = match raw.max_image_bytes {
        Some(value) => value,
        None => {
            defaults.push("max_image_bytes");
            DEFAULT_MAX_IMAGE_BYTES
        }
    };
    let max_images_per_note = match raw.max_images_per_note {
        Some(value) => value,
        None => {
            defaults.push("max_images_per_note");
            DEFAULT_MAX_IMAGES_PER_NOTE
        }
    };
    let max_text_per_image = match raw.max_text_per_image {
        Some(value) => value,
        None => {
            defaults.push("max_text_per_image");
            DEFAULT_MAX_TEXT_PER_IMAGE
        }
    };

    Ok(OcrConfig {
        // A cap of zero would read nothing at all, which is never what a typo
        // means. One is the smallest cap that still reads something.
        max_image_bytes: max_image_bytes.max(1),
        max_images_per_note: max_images_per_note.max(1),
        max_text_per_image: max_text_per_image.max(1),
        defaults,
    })
}

/// Defaults for the reader services that fetch a page. TinyFish is the first
/// reader: it renders the page in a browser. Jina Reader takes what TinyFish
/// could not. Neither of them is our own client: the corpus never asks a site
/// for a page.
pub const DEFAULT_READER_PROVIDER: &str = "tinyfish";
pub const DEFAULT_TINYFISH_PER_MINUTE: u32 = 5;
pub const DEFAULT_JINA_PER_MINUTE: u32 = 20;
pub const DEFAULT_MAX_URLS: usize = 10;
pub const DEFAULT_TINYFISH_BASE: &str = "https://api.fetch.tinyfish.ai";
pub const DEFAULT_JINA_BASE: &str = "https://r.jina.ai";
/// The TinyFish CLI keeps its key here, 0600, after `tinyfish connect`.
pub const TINYFISH_CLI_CONFIG: &str = ".tinyfish/config.json";

/// The `reader` section of `sources.yaml`. TinyFish is the primary provider and
/// Jina the fallback, for a page TinyFish could not take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reader {
    pub provider: String,
    pub per_minute: u32,
    pub max_urls_per_call: usize,
    /// The key of the primary provider, when it needs one.
    pub key: Option<String>,
    pub base_url: String,
    pub fallback: bool,
    pub fallback_per_minute: u32,
    pub fallback_key: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawReader {
    provider: Option<String>,
    per_minute: Option<u32>,
    max_urls_per_call: Option<usize>,
    api_key: Option<String>,
    base_url: Option<String>,
    fallback: Option<String>,
    jina: Option<RawJina>,
    tinyfish: Option<RawTinyFish>,
}

#[derive(Debug, Deserialize)]
struct RawJina {
    api_key: Option<String>,
    per_minute: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct RawTinyFish {
    api_key: Option<String>,
    per_minute: Option<u32>,
}

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// The TinyFish key from the CLI's own config file, if it is there.
pub fn tinyfish_cli_key(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    non_empty(value.get("api_key")?.as_str().map(str::to_string))
}

/// The key discovery chain: the config file, then the environment, then the
/// CLI's config. The key is never printed.
pub fn tinyfish_key(
    config_key: Option<String>,
    env_key: Option<String>,
    cli: &Path,
) -> Option<String> {
    non_empty(config_key)
        .or_else(|| non_empty(env_key))
        .or_else(|| tinyfish_cli_key(cli))
}

/// Where the CLI config lives for the current user.
pub fn tinyfish_cli_path() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(TINYFISH_CLI_CONFIG))
}

/// Read the `reader` section. Every value has a default, so a config without
/// the section still works.
pub fn load_reader(path: &Path) -> Result<Reader> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read config file {}", path.display()))?;
    let raw: RawFile = serde_yaml::from_str(&text)
        .with_context(|| format!("cannot parse config file {} as YAML", path.display()))?;
    let raw = raw.reader.unwrap_or(RawReader {
        provider: None,
        per_minute: None,
        max_urls_per_call: None,
        api_key: None,
        base_url: None,
        fallback: None,
        jina: None,
        tinyfish: None,
    });

    let provider = raw
        .provider
        .as_deref()
        .map(|value| value.trim().to_lowercase())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_READER_PROVIDER.to_string());
    if !matches!(provider.as_str(), "tinyfish" | "jina") {
        bail!(
            "reader provider `{provider}` is not built. Use `tinyfish` (the browser-rendering \
             reader, tried first) or `jina` (the plain reader behind it); a third provider is \
             one more implementation of the reader trait."
        );
    }
    let per_minute = raw.per_minute.unwrap_or(match provider.as_str() {
        "jina" => DEFAULT_JINA_PER_MINUTE,
        _ => DEFAULT_TINYFISH_PER_MINUTE,
    });
    if per_minute == 0 {
        bail!("`reader.per_minute` must be at least 1, or no request can ever go out.");
    }
    let max_urls_per_call = raw
        .max_urls_per_call
        .unwrap_or(DEFAULT_MAX_URLS)
        .clamp(1, 10);
    let fallback = raw
        .fallback
        .as_deref()
        .map(|value| value.trim().to_lowercase())
        .map(|value| value != "none" && !value.is_empty())
        .unwrap_or(true);

    // The TinyFish key comes from its own section, the environment, or the
    // CLI's config. It is needed when TinyFish is the provider or the fallback.
    let cli = tinyfish_cli_path().unwrap_or_else(|| PathBuf::from(TINYFISH_CLI_CONFIG));
    let tinyfish = tinyfish_key(
        raw.tinyfish.as_ref().and_then(|raw| raw.api_key.clone()),
        std::env::var("TINYFISH_API_KEY").ok(),
        &cli,
    );
    // Whatever the order, `reader.api_key` is Jina's key; `reader.jina.api_key`
    // still wins so an existing config keeps working.
    let jina = non_empty(
        raw.jina
            .as_ref()
            .and_then(|raw| raw.api_key.clone())
            .or_else(|| raw.api_key.clone()),
    );
    let needs_tinyfish = provider == "tinyfish" || fallback;
    if needs_tinyfish && tinyfish.is_none() {
        bail!(
            "no TinyFish key found. Give one in any of these places:\n\
             1. `reader.tinyfish.api_key` in {} (and keep the file private)\n\
             2. the TINYFISH_API_KEY environment variable\n\
             3. `tinyfish connect` in the TinyFish CLI, which writes {}\n\
             Set `reader.fallback: none` if Jina alone is enough.\n\
             No request was made.",
            path.display(),
            cli.display()
        );
    }
    let jina_per_minute = raw
        .jina
        .as_ref()
        .and_then(|raw| raw.per_minute)
        .unwrap_or(DEFAULT_JINA_PER_MINUTE)
        .max(1);
    let tinyfish_per_minute = raw
        .tinyfish
        .as_ref()
        .and_then(|raw| raw.per_minute)
        .unwrap_or(DEFAULT_TINYFISH_PER_MINUTE)
        .max(1);
    let (key, fallback_key) = if provider == "tinyfish" {
        (tinyfish.clone(), jina)
    } else {
        (jina, tinyfish)
    };

    let default_base = if provider == "jina" {
        DEFAULT_JINA_BASE
    } else {
        DEFAULT_TINYFISH_BASE
    };
    let base_url = raw
        .base_url
        .map(|value| value.trim().trim_end_matches('/').to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default_base.to_string());

    let fallback_per_minute = if provider == "tinyfish" {
        jina_per_minute
    } else {
        tinyfish_per_minute
    };

    Ok(Reader {
        provider,
        per_minute,
        max_urls_per_call,
        key,
        base_url,
        fallback,
        fallback_per_minute,
        fallback_key,
    })
}

/// The Bot API base, defaulted and checked. Unset means the public API. A set
/// value is used as it is: nothing is guessed from its shape. Plain `http` is
/// allowed only on loopback, because the token travels in the URL path.
fn api_url_from(value: Option<&str>, path: &Path) -> Result<String> {
    let Some(value) = value else {
        return Ok(DEFAULT_API_URL.to_string());
    };
    let value = value.trim().trim_end_matches('/');
    if value.is_empty() {
        return Ok(DEFAULT_API_URL.to_string());
    }
    let url = reqwest::Url::parse(value).map_err(|error| {
        anyhow::anyhow!(
            "`telegram.api_url` is not a URL in {}: {value}\n\
             Give the base with its scheme, for example http://127.0.0.1:8081 ({error}).",
            path.display()
        )
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!(
            "`telegram.api_url` in {} is {value}, which is not http or https.\n\
             A Bot API server answers http or https; use https://api.telegram.org for the public one.",
            path.display()
        );
    }
    let Some(host) = url.host_str() else {
        bail!(
            "`telegram.api_url` in {} is {value}, which has no host.\n\
             Give the base, for example http://127.0.0.1:8081.",
            path.display()
        );
    };
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .map(|address| address.is_loopback())
            .unwrap_or(false);
    if url.scheme() == "http" && !loopback {
        bail!(
            "`telegram.api_url` in {} is {value}, which is plain http on {host}.\n\
             The token travels in the URL, so http is allowed on this machine only. \
             Use https, or http://127.0.0.1:<port> for a local server.",
            path.display()
        );
    }
    Ok(value.to_string())
}

/// Read and validate the `telegram` section. Every required setting is checked
/// here, and the error names the one that is missing. The token is never read
/// from the environment.
pub fn load_telegram(path: &Path) -> Result<Telegram> {
    let text = std::fs::read_to_string(path).with_context(|| {
        format!(
            "cannot read config file {}\nExpected a sources.yaml with a `telegram` section.",
            path.display()
        )
    })?;
    let raw: RawFile = serde_yaml::from_str(&text)
        .with_context(|| format!("cannot parse config file {} as YAML", path.display()))?;

    let Some(telegram) = raw.telegram else {
        bail!(
            "config file {} has no `telegram` section.\nAdd one:\n\n    \
             telegram:\n      token: \"123:abc\"\n      allowed_chat_ids: [123456789]\n",
            path.display()
        );
    };

    // Read before any field moves out of the section.
    let api_url = api_url_from(telegram.api_url.as_deref(), path)?;

    let token = telegram.token.unwrap_or_default().trim().to_string();
    if token.is_empty() {
        bail!(
            "`telegram.token` is missing or empty in {}.\n\
             Put the token from BotFather there. It is not read from the environment.",
            path.display()
        );
    }

    let Some(allowed) = telegram.allowed_chat_ids else {
        bail!(
            "`telegram.allowed_chat_ids` is missing in {}.\n\
             List the chat ids that may query the archive, for example [123456789].",
            path.display()
        );
    };
    if allowed.is_empty() {
        bail!(
            "`telegram.allowed_chat_ids` is empty in {}.\n\
             A bot with no allowed chat answers nothing, so it will not start.",
            path.display()
        );
    }

    let embedding_url = telegram
        .embedding_url
        .map(|url| url.trim().to_string())
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| DEFAULT_EMBEDDING_URL.to_string());
    let embedding_model = telegram
        .embedding_model
        .map(|model| model.trim().to_string())
        .filter(|model| !model.is_empty())
        .unwrap_or_else(|| DEFAULT_EMBEDDING_MODEL.to_string());
    let delete_after_secs = match telegram.delete_after_secs {
        None => Some(DEFAULT_DELETE_AFTER_SECS),
        Some(RawDeleteAfter::Seconds(secs)) => Some(secs),
        Some(RawDeleteAfter::Word(word)) if word.trim().eq_ignore_ascii_case("off") => None,
        Some(RawDeleteAfter::Word(word)) => bail!(
            "`telegram.delete_after_secs` is `{}` in {}.\n\
             Give a number of seconds, or `off` to keep every message. The \
             default is {DEFAULT_DELETE_AFTER_SECS}.",
            word.trim(),
            path.display()
        ),
    };
    Ok(Telegram {
        token,
        allowed_chat_ids: allowed,
        embedding_url,
        embedding_model,
        api_url,
        delete_after_secs,
    })
}

/// One `type: xpostsaver` entry in the `sources` list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XpostSource {
    /// Names the cursor, so each export keeps its own place.
    pub name: String,
    pub path: PathBuf,
}

pub const XPOSTSAVER: &str = "xpostsaver";

#[derive(Debug, Deserialize)]
struct RawSource {
    #[serde(rename = "type")]
    kind: Option<String>,
    name: Option<String>,
    path: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawSources {
    #[serde(default)]
    sources: Option<Vec<RawSource>>,
}

/// Read the `sources` list and return its `type: xpostsaver` entries.
///
/// There are no defaults and no PATH guessing: each entry names its export file.
/// A missing `type`, a missing `path` or a duplicate name is a clear error.
pub fn load_xpostsaver(path: &Path) -> Result<Vec<XpostSource>> {
    let text = std::fs::read_to_string(path).with_context(|| {
        format!(
            "cannot read config file {}\nExpected a sources.yaml with a `sources` list.",
            path.display()
        )
    })?;
    let raw: RawSources = serde_yaml::from_str(&text)
        .with_context(|| format!("cannot parse config file {} as YAML", path.display()))?;

    let Some(sources) = raw.sources else {
        bail!(
            "config file {} has no `sources` list.\nAdd one:\n\n    \
             sources:\n      - type: xpostsaver\n        name: xposts\n        \
             path: ~/Downloads/x-saved-posts-2026-12-10.jsonl\n",
            path.display()
        );
    };

    let mut found: Vec<XpostSource> = Vec::new();
    let mut kinds: Vec<String> = Vec::new();
    for (index, source) in sources.iter().enumerate() {
        let kind = source.kind.as_deref().map(str::trim).unwrap_or("");
        if kind.is_empty() {
            bail!(
                "sources[{index}] in {} has no `type`.\n\
                 Add `type: xpostsaver` for an XPostSaver export.",
                path.display()
            );
        }
        if !kinds.iter().any(|known| known == kind) {
            kinds.push(kind.to_string());
        }
        if kind != XPOSTSAVER {
            continue;
        }

        let name = source
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(XPOSTSAVER)
            .to_string();
        let Some(file) = source
            .path
            .as_deref()
            .map(str::trim)
            .filter(|file| !file.is_empty())
        else {
            bail!(
                "sources[{index}] (`type: xpostsaver`, name `{name}`) in {} has no `path`.\n\
                 Give it the export file, for example:\n\n    \
                 path: ~/Downloads/x-saved-posts-2026-12-10.jsonl",
                path.display()
            );
        };
        if found.iter().any(|known| known.name == name) {
            bail!(
                "two sources in {} are both named `{name}`.\n\
                 Give each XPostSaver export its own `name`, so each keeps its own cursor.",
                path.display()
            );
        }
        found.push(XpostSource {
            name,
            path: expand_tilde(PathBuf::from(file)),
        });
    }

    if found.is_empty() {
        let kinds = if kinds.is_empty() {
            "none".to_string()
        } else {
            kinds.join(", ")
        };
        bail!(
            "config file {} has no source with `type: xpostsaver`.\nFound: {kinds}.\n\
             Add one:\n\n    sources:\n      - type: xpostsaver\n        name: xposts\n        \
             path: ~/Downloads/x-saved-posts-2026-12-10.jsonl\n",
            path.display()
        );
    }

    Ok(found)
}

/// One export-based source: a Joplin JEX archive or a Vesper backup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportSource {
    /// `joplin-lite` or `vesper`.
    pub kind: String,
    pub name: String,
    pub path: PathBuf,
}

pub const JOPLIN: &str = "joplin-lite";
pub const VESPER: &str = "vesper";

/// Read the `type: joplin-lite` and `type: vesper` entries. Each names its file;
/// there are no defaults and no PATH guessing.
pub fn load_exports(path: &Path) -> Result<Vec<ExportSource>> {
    let text = std::fs::read_to_string(path).with_context(|| {
        format!(
            "cannot read config file {}\nExpected a sources.yaml with a `sources` list.",
            path.display()
        )
    })?;
    let raw: RawSources = serde_yaml::from_str(&text)
        .with_context(|| format!("cannot parse config file {} as YAML", path.display()))?;
    let Some(sources) = raw.sources else {
        bail!("config file {} has no `sources` list.", path.display());
    };

    let mut found: Vec<ExportSource> = Vec::new();
    for (index, source) in sources.iter().enumerate() {
        let kind = source.kind.as_deref().map(str::trim).unwrap_or("");
        if kind != JOPLIN && kind != VESPER {
            continue;
        }
        let name = source
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(kind)
            .to_string();
        // One file per kind: a second one would be read as the whole kind, and
        // every note of the first file would look stale and be deleted.
        if let Some(first) = found.iter().find(|source| source.kind == kind) {
            bail!(
                "two sources in {} are both `type: {kind}`: `{}` and `{name}`.\n\
                 Only one export of a kind is imported, because the second file would \
                 mark the first file's notes as gone. Keep one of them.",
                path.display(),
                first.name
            );
        }
        let Some(file) = source
            .path
            .as_deref()
            .map(str::trim)
            .filter(|file| !file.is_empty())
        else {
            bail!(
                "sources[{index}] (`type: {kind}`, name `{name}`) in {} has no `path`.\n\
                 Give it the export file.",
                path.display()
            );
        };
        found.push(ExportSource {
            kind: kind.to_string(),
            name,
            path: expand_tilde(PathBuf::from(file)),
        });
    }
    Ok(found)
}

/// YAML paths are plain strings, so a leading `~/` is not expanded by the shell.
fn expand_tilde(path: PathBuf) -> PathBuf {
    let Some(rest) = path.to_str().and_then(|p| p.strip_prefix("~/")) else {
        return path;
    };
    match std::env::var_os("HOME") {
        Some(home) => PathBuf::from(home).join(rest),
        None => path,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_corpus_dir_is_a_clear_error() {
        let dir = std::env::temp_dir().join(format!("gc-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sources.yaml");
        std::fs::write(&path, "sources: []\n").unwrap();

        let message = load(&path).unwrap_err().to_string();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            message.contains("corpus_dir"),
            "unexpected message: {message}"
        );
    }

    #[test]
    fn two_exports_of_one_kind_are_refused() {
        let dir = std::env::temp_dir().join(format!("gc-config-kind-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sources.yaml");
        std::fs::write(
            &path,
            "corpus_dir: /tmp/c\nsources:\n  - type: joplin-lite\n    name: a\n    path: /tmp/a.jex\n  \
             - type: joplin-lite\n    name: b\n    path: /tmp/b.jex\n",
        )
        .unwrap();

        let message = load_exports(&path).unwrap_err().to_string();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            message.contains("both `type: joplin-lite`")
                && message.contains("`a`")
                && message.contains("`b`"),
            "{message}"
        );
    }

    #[test]
    fn the_ocr_section_sets_the_caps_and_names_the_defaults() {
        let dir = std::env::temp_dir().join(format!("gc-config-ocr-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sources.yaml");

        std::fs::write(
            &path,
            "corpus_dir: /tmp/c\nocr:\n  max_images_per_note: 3\n",
        )
        .unwrap();
        let ocr = load_ocr(&path).unwrap();
        assert_eq!(ocr.max_images_per_note, 3);
        assert_eq!(ocr.max_image_bytes, DEFAULT_MAX_IMAGE_BYTES);
        assert_eq!(ocr.max_text_per_image, DEFAULT_MAX_TEXT_PER_IMAGE);
        assert_eq!(ocr.defaults, vec!["max_image_bytes", "max_text_per_image"]);
        let note = ocr.default_note().unwrap();
        assert!(
            note.contains("max_image_bytes") && note.contains("default"),
            "{note}"
        );

        std::fs::write(
            &path,
            "corpus_dir: /tmp/c\nocr:\n  max_image_bytes: 1\n  max_images_per_note: 2\n  \
             max_text_per_image: 3\n",
        )
        .unwrap();
        let ocr = load_ocr(&path).unwrap();
        assert_eq!(
            (
                ocr.max_image_bytes,
                ocr.max_images_per_note,
                ocr.max_text_per_image
            ),
            (1, 2, 3)
        );
        assert!(ocr.defaults.is_empty());
        assert!(ocr.default_note().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
