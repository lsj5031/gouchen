use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use gc::{config, phase0, say};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "gc", version, about = "钩沉 gouchen: local personal corpus")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Read the config file and report what it points at.
    Status {
        /// Config file to read. Defaults to ~/.local/share/corpus/sources.yaml
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,
    },
    /// Run the unattended refresh: feeds, exports, folders, embedding, blobs.
    Nightly {
        /// Config file. Defaults to sources.yaml.
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,
        /// Database to write. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
        /// llama-server base URL. Loopback only.
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        embedding_url: String,
        /// Model id the server was started with.
        #[arg(long, default_value = "nemotron")]
        model: String,
        /// Print each step and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Install, remove or show the launchd agent that runs `gc nightly`.
    Schedule {
        #[command(subcommand)]
        command: Box<ScheduleCommand>,
    },
    /// Answer searches from a Telegram chat, and index the files sent there.
    Bot {
        /// Config file with the telegram section. Defaults to sources.yaml.
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,
        /// Database to read. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
    },
    /// Index the files already saved in the inbox that the index does not hold.
    Inbox {
        #[command(subcommand)]
        command: InboxCommand,
    },
    /// Stage 1: the metadata row of every document. Rules, no model.
    Meta {
        #[command(subcommand)]
        command: MetaCommand,
    },
    /// Copies of one file: give every body its cluster key, and say which
    /// groups the index holds. Nothing is deleted.
    Dedupe {
        /// Recompute every key, not only the missing ones.
        #[arg(long)]
        rebuild: bool,
        /// Database to write. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
    },
    /// Answer a search from the index: BM25, vectors and fusion.
    Query {
        /// Text to search for.
        text: String,
        /// Database to read. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
        /// llama-server base URL. Loopback only.
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        base_url: String,
        /// Model id the server was started with.
        #[arg(long, default_value = "nemotron")]
        model: String,
        /// Candidates from each list before fusion.
        #[arg(long, default_value_t = 100)]
        k: usize,
        /// Results to show per list.
        #[arg(long, default_value_t = 5)]
        top: usize,
        /// Show the older versions of a cluster too, marked as superseded.
        #[arg(long, visible_alias = "all-versions")]
        history: bool,
        /// Mild age decay on the fused score: 8/(8 + years), half at 8 years.
        #[arg(long)]
        recent: bool,
        /// Read the query vector from this file instead of calling the server.
        #[arg(long, value_name = "FILE")]
        vector: Option<PathBuf>,
        /// Write the query vector to this file, for a later --vector run.
        #[arg(long, value_name = "FILE")]
        save_vector: Option<PathBuf>,
        /// Print how long each part of the query took.
        #[arg(long)]
        timings: bool,
        /// Passages to show on each side of a hit.
        #[arg(long, default_value_t = 0)]
        context: usize,
        /// Reorder the candidates with the reranker on 127.0.0.1:8082.
        #[arg(long)]
        rerank: bool,
    },
    /// Print one document whole, with its title, source, path and date.
    Show {
        /// The document key, or its tail when exactly one key ends with it.
        key: String,
        /// Database to read. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
        /// Print only the first N characters of the body.
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
    },
    /// Fill each passage's parent: the section it belongs to.
    Parents {
        /// Database to write. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
    },
    /// Read text out of every linked image in a Joplin export and keep it.
    Ocr {
        /// Joplin JEX export to read.
        #[arg(long, value_name = "FILE")]
        jex: PathBuf,
        /// Image index to write. Defaults to ~/.local/share/corpus/images.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
        /// OCR backend. Defaults to what this build has (apple-vision on macOS).
        #[arg(long)]
        backend: Option<String>,
        /// Only the first N images, for a trial run.
        #[arg(long)]
        limit: Option<usize>,
        /// Read images that already have text again.
        #[arg(long)]
        force: bool,
    },
    /// Import an XPostSaver export listed in the config.
    Xposts {
        #[command(subcommand)]
        command: Box<XpostsCommand>,
    },
    /// Import the Joplin and Vesper exports, skipping files that did not change.
    Import {
        /// Config file with the sources list. Defaults to sources.yaml.
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,
        /// Database to write. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
        /// Import even when the file's fingerprint has not changed.
        #[arg(long)]
        force: bool,
        /// Delete notes that left the export even when the file holds less than
        /// half of what the index holds for that source.
        #[arg(long)]
        allow_shrink: bool,
        /// Print what would change and write nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Fetch one bookmarked page with the reader service and store it.
    Fetch {
        /// The URL to fetch.
        url: Option<String>,
        /// Fetch the first N unresolved bookmarks instead of one URL.
        #[arg(long, value_name = "N")]
        queue: Option<usize>,
        /// Read a stored page again; a wall now removes what was stored.
        #[arg(long)]
        refresh: bool,
        /// Config file with the reader section. Defaults to sources.yaml.
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,
        /// Database to write. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
    },
    /// The Joplin bookmark queue. Reads only, no network call.
    Bookmarks {
        #[command(subcommand)]
        command: Box<BookmarksCommand>,
    },
    /// Index the directories listed under `folders:` in the config.
    Folder {
        #[command(subcommand)]
        command: Box<FolderCommand>,
    },
    /// Raw captures: release the gzip blobs whose window has passed.
    Blobs {
        #[command(subcommand)]
        command: Box<BlobsCommand>,
    },
    /// Copy the index and its retained captures to a folder.
    Backup {
        /// Folder to write. It must not hold an index yet.
        #[arg(long, value_name = "DIR")]
        to: PathBuf,
        /// Database to read. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
    },
    /// Restore a backup and verify every capture against its hash.
    Restore {
        /// Folder written by `gc backup`.
        #[arg(long, value_name = "DIR")]
        from: PathBuf,
        /// Database to write. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
        /// Replace the database if it is already there.
        #[arg(long)]
        force: bool,
    },
    /// Work the embedding job queue.
    Jobs {
        #[command(subcommand)]
        command: Box<JobsCommand>,
    },
    /// Import an OPML subscription list, and poll the RSS feeds it names.
    Rss {
        #[command(subcommand)]
        command: Box<RssCommand>,
    },
    /// Measure the query path on a frozen question set.
    Bench {
        /// The question file. The set is the fixed objective for any tuning.
        #[arg(long, value_name = "FILE", default_value = "eval/questions.json")]
        questions: PathBuf,
        /// Candidates from each list, and the depth a hit is measured at.
        /// Repeat it for each k: `--k 5 --k 50`.
        #[arg(long, value_name = "N", default_values_t = [5usize], num_args = 1..)]
        k: Vec<usize>,
        /// Candidates each arm returns before fusion. Defaults to each `k`,
        /// which is what `gc query` asks for.
        #[arg(long, value_name = "N")]
        pool: Option<usize>,
        /// Weight of the vector arm in the fusion. 1.0 is even with BM25.
        #[arg(long, default_value_t = 0.8)]
        vector_weight: f64,
        /// What a document with no source_url keeps of its fused score.
        #[arg(long, default_value_t = 1.0)]
        no_url_weight: f64,

        /// How many times every question runs.
        #[arg(long, default_value_t = 3)]
        repeat: usize,
        /// Database to read. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
        /// llama-server base URL. Loopback only.
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        base_url: String,
        /// Model id the server was started with.
        #[arg(long, default_value = "nemotron")]
        model: String,
        /// Write the numbers as JSON, for a later comparison.
        #[arg(long, value_name = "FILE")]
        out: Option<PathBuf>,
        /// Reorder the candidates with the reranker on 127.0.0.1:8082.
        #[arg(long)]
        rerank: bool,
        /// Do not run the throwaway query that warms the model.
        #[arg(long)]
        no_warm: bool,
    },
    /// Throwaway Phase 0 index. Not the collector.
    Phase0 {
        #[command(subcommand)]
        command: Box<Phase0Command>,
    },
}

#[derive(Subcommand)]
enum MetaCommand {
    /// Fill document_meta for the documents that have no row. Safe to run
    /// again: a document that already has a row is skipped.
    Backfill {
        /// Rewrite every row, not only the missing ones.
        #[arg(long)]
        rebuild: bool,
        /// Database to write. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
    },
    /// One document's row, as the rules read it.
    Show {
        /// The document key, as `gc query` prints it.
        key: String,
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum InboxCommand {
    /// Index what is in the inbox, then embed it. Safe to run again: a file the
    /// index already holds is skipped.
    Run {
        /// Config file with the inbox section. Defaults to sources.yaml.
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,
        /// Database to write. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ScheduleCommand {
    /// Write the launchd plist and load it.
    Install {
        /// Print the plist and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Stop the launchd agent and remove its plist.
    Uninstall {
        /// Say what would be removed and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show the label, the plist path, and whether it is loaded.
    Show,
    /// The embedding server: a launchd agent that stays resident.
    Server {
        #[command(subcommand)]
        command: ServerCommand,
    },
    /// The reranker on port 8082: a launchd agent that stays resident.
    Rerank {
        #[command(subcommand)]
        command: RerankCommand,
    },
    /// The bot: a launchd agent that comes back after a crash or a login.
    Bot {
        #[command(subcommand)]
        command: BotAgentCommand,
    },
}

#[derive(Subcommand)]
enum BotAgentCommand {
    /// Write the bot's plist and load it. It starts now and at every login.
    Install {
        /// Print the plist and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Stop the bot's launchd agent and remove its plist.
    Uninstall {
        /// Say what would be removed and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show the label, the plist path, and whether it is loaded.
    Show,
}

#[derive(Subcommand)]
enum RerankCommand {
    /// Write the reranker's plist and load it. It starts now and at every login.
    Install {
        /// Print the plist and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Stop the reranker agent and remove its plist.
    Uninstall {
        /// Say what would be removed and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show the label, the plist path, and whether it is loaded.
    Show,
}

#[derive(Subcommand)]
enum ServerCommand {
    /// Write the server's plist and load it. It starts now and at every login.
    Install {
        /// Print the plist and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Stop the server agent and remove its plist.
    Uninstall {
        /// Say what would be removed and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show the label, the plist path, and whether it is loaded.
    Show,
}

#[derive(Subcommand)]
enum XpostsCommand {
    /// Read each `type: xpostsaver` source and index its posts.
    Import {
        /// Config file with the sources list. Defaults to sources.yaml.
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,
        /// Database to write. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
        /// Import even when the export digest has not changed.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum BookmarksCommand {
    /// List the bookmarks and whether their page is already indexed.
    List {
        /// Database to read. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
        /// Only the bookmarks whose page is not indexed yet.
        #[arg(long)]
        unresolved: bool,
        /// Most lines to print.
        #[arg(long, value_name = "N", default_value_t = 50)]
        limit: usize,
    },
}

#[derive(Subcommand)]
enum FolderCommand {
    /// Scan the folders and index what changed.
    Index {
        /// Only this folder id. Without it, every listed folder.
        #[arg(long, value_name = "SOURCE ID")]
        id: Option<String>,
        /// Read and report, write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Delete documents even when the folder holds less than half of them.
        #[arg(long)]
        allow_shrink: bool,
        /// Read every file again, even when its size and mtime match. Use it
        /// after the reader changed, so the text is rebuilt.
        #[arg(long)]
        refresh: bool,
        /// Keep Apple Vision as the only reader. This puts a page that the
        /// PP-OCRv6 pass replaced back on Vision text, without the model.
        #[arg(long)]
        vision_only: bool,
        /// Only this file, relative to the folder. Repeat it for more than one.
        #[arg(long, value_name = "RELATIVE PATH")]
        path: Vec<String>,
        /// Print where the scan spent its time.
        #[arg(long)]
        timings: bool,
        /// Config file with the folders list. Defaults to sources.yaml.
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,
        /// Database to write. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
    },
    /// Read one file the way the indexer does and print what came back. Reads only.
    Probe {
        /// The file to read: text, an image or a PDF.
        path: PathBuf,
    },
    /// Report what the index holds for each subfolder. Reads only.
    Stats {
        /// Only this folder id. Without it, every folder the index knows.
        #[arg(long, value_name = "SOURCE ID")]
        id: Option<String>,
        /// How many path parts name a subfolder.
        #[arg(long, value_name = "N", default_value_t = 2)]
        depth: usize,
        /// Config file with the folders list. Defaults to sources.yaml.
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,
        /// Database to read. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum BlobsCommand {
    /// Release the captures that no live document claims any more.
    Gc {
        /// List what would be released and change nothing.
        #[arg(long)]
        dry_run: bool,
        /// Database holding the captures. Defaults to phase0.db.
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum JobsCommand {
    /// Claim queued jobs and embed their passages, or fetch their pages.
    Run {
        /// Database to read and write. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
        /// Config file a fetch job needs. Defaults to sources.yaml.
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,
        /// llama-server base URL. Loopback only.
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        base_url: String,
        /// Model id the server was started with.
        #[arg(long, default_value = "nemotron")]
        model: String,
        /// Stop after this many jobs.
        #[arg(long, value_name = "N")]
        max_jobs: Option<usize>,
        /// Handle one job and stop.
        #[arg(long)]
        once: bool,
        /// Minutes a job may stay running before it is taken back.
        #[arg(long, default_value_t = 15)]
        stuck_after: i64,
    },
    /// Print the queue counts and the age of the oldest waiting job.
    Status {
        /// Database to read. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
    },
    /// Put failed jobs back in the queue.
    Retry {
        /// Database to write. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
        /// Requeue the jobs that ran out of attempts.
        #[arg(long)]
        failed: bool,
        /// Take back the jobs a dead worker left running.
        #[arg(long)]
        stuck: bool,
        /// Minutes a job may stay running before it is taken back.
        #[arg(long, default_value_t = 15)]
        stuck_after: i64,
    },
}

#[derive(Subcommand)]
enum RssCommand {
    /// Read an OPML export and merge its feeds into the config.
    Opml {
        /// OPML file to read.
        #[arg(value_name = "FILE")]
        file: PathBuf,
        /// Config file to update. Defaults to sources.yaml.
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,
        /// Write the feeds into the config. Without this, only report them.
        #[arg(long)]
        write: bool,
    },
    /// Remove feeds whose recorded failure will not clear, such as a 404.
    Prune {
        /// Config file with the sources list. Defaults to sources.yaml.
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,
        /// Database that holds `feed_state`. Defaults to phase0.db.
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
        /// Print the list and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Fetch the feeds that are due and index their entries.
    Poll {
        /// Config file with the sources list. Defaults to sources.yaml.
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,
        /// Database to write. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
        /// Entries to index per feed. A full feed is the default.
        #[arg(long, default_value_t = 200)]
        limit: usize,
        /// Tries per feed before it is recorded as failed.
        #[arg(long, default_value_t = 3)]
        attempts: u32,
        /// Poll feeds even when `next_poll_at` is in the future.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum Phase0Command {
    /// Build the flat documents table from a JEX export and a Vesper backup.
    Build {
        /// Joplin JEX export to read.
        #[arg(long, value_name = "FILE")]
        jex: PathBuf,
        /// Vesper backup JSON to read.
        #[arg(long, value_name = "FILE")]
        vesper: PathBuf,
        /// Output database. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        out: Option<PathBuf>,
    },
    /// Chunk the documents and store passage embeddings.
    Embed {
        /// Database to write. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
        /// llama-server base URL. Loopback only.
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        base_url: String,
        /// Model id the server was started with.
        #[arg(long, default_value = "nemotron")]
        model: String,
        /// Passages per embedding request.
        #[arg(long, default_value_t = 32)]
        batch: usize,
        /// Only the first N documents, for a trial run.
        #[arg(long)]
        limit: Option<usize>,
        /// Model whose prompts and dimensions this index uses.
        #[arg(long, default_value = "gemma")]
        template: String,
        /// Database that holds the documents table. Defaults to the target.
        #[arg(long, value_name = "FILE")]
        from: Option<PathBuf>,
    },
    /// Run the frozen questions and write the gate report.
    Report {
        /// Frozen question list.
        #[arg(long, value_name = "FILE")]
        questions: PathBuf,
        /// Markdown file to write.
        #[arg(long, value_name = "FILE")]
        out: PathBuf,
        /// Database to read. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
        /// llama-server base URL. Loopback only.
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        base_url: String,
        /// Model id the server was started with.
        #[arg(long, default_value = "nemotron")]
        model: String,
        /// Candidates from each list before fusion.
        #[arg(long, default_value_t = 50)]
        k: usize,
        /// Passages shown per list.
        #[arg(long, default_value_t = 3)]
        top: usize,
    },
    /// Known-item recall: rank an indexed passage for a query written about it.
    Recall {
        /// Tab-separated targets: number, doc_key, ordinal, kind, query.
        #[arg(long, value_name = "FILE")]
        targets: PathBuf,
        /// Markdown file to write.
        #[arg(long, value_name = "FILE")]
        out: PathBuf,
        /// Database to read. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
        /// llama-server base URL. Loopback only.
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        base_url: String,
        /// Model id the server was started with.
        #[arg(long, default_value = "nemotron")]
        model: String,
        /// Candidates from each list.
        #[arg(long, default_value_t = 50)]
        k: usize,
    },
    /// Compare fusion policies on the known-item set and on identifier lookups.
    Policies {
        /// Tab-separated known-item targets: number, doc_key, ordinal, kind, query.
        #[arg(long, value_name = "FILE")]
        targets: PathBuf,
        /// Tab-separated identifier lookups: query, doc_key.
        #[arg(long, value_name = "FILE")]
        identifiers: PathBuf,
        /// Markdown file to write.
        #[arg(long, value_name = "FILE")]
        out: PathBuf,
        /// Database to read. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
        /// llama-server base URL. Loopback only.
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        base_url: String,
        /// Model id the server was started with.
        #[arg(long, default_value = "nemotron")]
        model: String,
        /// Candidates from each list.
        #[arg(long, default_value_t = 50)]
        k: usize,
    },
    /// Rerank the top of two candidate lists with a cross-encoder.
    Rerank {
        /// Tab-separated known-item targets: number, doc_key, ordinal, kind, query.
        #[arg(long, value_name = "FILE")]
        targets: PathBuf,
        /// Tab-separated identifier lookups: query, doc_key.
        #[arg(long, value_name = "FILE")]
        identifiers: PathBuf,
        /// Markdown file to write.
        #[arg(long, value_name = "FILE")]
        out: PathBuf,
        /// Database to read. Defaults to ~/.local/share/corpus/phase0.db
        #[arg(long, value_name = "FILE")]
        db: Option<PathBuf>,
        /// Embedding server base URL. Loopback only.
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        base_url: String,
        /// Embedding model id the server was started with.
        #[arg(long, default_value = "nemotron")]
        model: String,
        /// Rerank server base URL. Loopback only.
        #[arg(long, default_value = "http://127.0.0.1:8081")]
        rerank_url: String,
        /// Rerank model id the server was started with.
        #[arg(long, default_value = "bge-reranker-v2-m3")]
        rerank_model: String,
        /// Rerank model file, for the size figure.
        #[arg(long, value_name = "FILE")]
        rerank_path: PathBuf,
        /// Candidates from each list.
        #[arg(long, default_value_t = 50)]
        k: usize,
        /// Query/passage pairs per rerank request.
        #[arg(long, default_value_t = 10)]
        batch: usize,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Status { config: path } => {
            let path = match path {
                Some(path) => path,
                None => config::default_path()?,
            };
            let cfg = config::load(&path)?;
            let ocr = config::load_ocr(&path)?;
            // `gc status` only reports: its lines are results, so no prefix.
            say!(info, "config:     {}", path.display());
            say!(info, "corpus_dir: {}", cfg.corpus_dir.display());
            say!(
                info,
                "ocr caps:   max_image_bytes {} ({} MB), max_images_per_note {}, \
                 max_text_per_image {}",
                ocr.max_image_bytes,
                ocr.max_image_bytes / (1024 * 1024),
                ocr.max_images_per_note,
                ocr.max_text_per_image
            );
            if let Some(note) = ocr.default_note() {
                say!(info, "            {note}");
            }
        }
        Command::Nightly {
            config: path,
            db,
            embedding_url,
            model,
            dry_run,
        } => {
            let config = match path {
                Some(path) => path,
                None => config::default_path()?,
            };
            let db = match db {
                Some(path) => path,
                None => phase0::default_path()?,
            };
            let options = gc::nightly::Options {
                config,
                db,
                embedding_url,
                model,
                dry_run,
            };
            gc::nightly::run(&options)?;
        }
        Command::Schedule { command } => match *command {
            ScheduleCommand::Install { dry_run } => {
                let exe =
                    std::env::current_exe().context("cannot find the gc binary that is running")?;
                gc::schedule::install(&exe, dry_run)?;
            }
            ScheduleCommand::Uninstall { dry_run } => gc::schedule::uninstall(dry_run)?,
            ScheduleCommand::Show => gc::schedule::show()?,
            ScheduleCommand::Server { command } => match command {
                ServerCommand::Install { dry_run } => gc::schedule::server_install(dry_run)?,
                ServerCommand::Uninstall { dry_run } => gc::schedule::server_uninstall(dry_run)?,
                ServerCommand::Show => gc::schedule::server_show()?,
            },
            ScheduleCommand::Rerank { command } => match command {
                RerankCommand::Install { dry_run } => gc::schedule::rerank_install(dry_run)?,
                RerankCommand::Uninstall { dry_run } => gc::schedule::rerank_uninstall(dry_run)?,
                RerankCommand::Show => gc::schedule::rerank_show()?,
            },
            ScheduleCommand::Bot { command } => match command {
                BotAgentCommand::Install { dry_run } => {
                    let exe = std::env::current_exe()
                        .context("cannot find the gc binary that is running")?;
                    gc::schedule::bot_install(&exe, dry_run)?;
                }
                BotAgentCommand::Uninstall { dry_run } => gc::schedule::bot_uninstall(dry_run)?,
                BotAgentCommand::Show => gc::schedule::bot_show()?,
            },
        },
        Command::Bot { config: path, db } => {
            let path = match path {
                Some(path) => path,
                None => config::default_path()?,
            };
            let db = match db {
                Some(path) => path,
                None => phase0::default_path()?,
            };
            gc::bot::run(&path, &db)?;
        }
        Command::Inbox { command } => match command {
            InboxCommand::Run { config, db } => {
                let config = match config {
                    Some(path) => path,
                    None => config::default_path()?,
                };
                let db = match db {
                    Some(path) => path,
                    None => phase0::default_path()?,
                };
                gc::inbox::run(&config, &db)?;
            }
        },
        Command::Dedupe { rebuild, db } => {
            let db = match db {
                Some(path) => path,
                None => phase0::default_path()?,
            };
            gc::dedupe::run(&db, rebuild)?;
        }
        Command::Meta { command } => match command {
            MetaCommand::Backfill { rebuild, db } => {
                let db = match db {
                    Some(path) => path,
                    None => phase0::default_path()?,
                };
                let stats = gc::meta::run(&db, rebuild)?;
                say!(info, "documents: {}", stats.documents);
                say!(
                    info,
                    "dates:     {} high, {} low, {} none",
                    stats.dates_high,
                    stats.dates_low,
                    stats.dates_none
                );
                say!(
                    info,
                    "sources:   {} filename, {} text, {} mtime",
                    stats.from_filename,
                    stats.from_text,
                    stats.from_mtime
                );
                say!(
                    info,
                    "kinds:     {} high, {} low ({} other)",
                    stats.kinds_high,
                    stats.kinds_low,
                    stats.kinds_other
                );
                say!(
                    info,
                    "language:  {} en, {} zh, {} mixed",
                    stats.en,
                    stats.zh,
                    stats.mixed
                );
                say!(
                    info,
                    "fields:    {} parties, {} amounts, {} refs",
                    stats.parties,
                    stats.amounts,
                    stats.refs
                );
                say!(info, "time:      {} ms", stats.millis);
            }
            MetaCommand::Show { key, db } => {
                let db = match db {
                    Some(path) => path,
                    None => phase0::default_path()?,
                };
                gc::meta::show(&db, &key)?;
            }
        },
        Command::Query {
            text,
            db,
            base_url,
            model,
            k,
            top,
            history,
            recent,
            vector,
            save_vector,
            timings,
            context,
            rerank,
        } => {
            let db = match db {
                Some(path) => path,
                None => phase0::default_path()?,
            };
            let opts = phase0::search::Options {
                history,
                recent,
                timings,
                context,
                rerank,
                ..Default::default()
            };
            let files = phase0::search::VectorFiles {
                read: vector.as_deref(),
                write: save_vector.as_deref(),
            };
            phase0::search::run(&db, &base_url, &model, &text, k, top, opts, files)?;
        }
        Command::Show { key, db, limit } => {
            let db = match db {
                Some(path) => path,
                None => phase0::default_path()?,
            };
            phase0::search::show(&db, &key, limit)?;
        }
        Command::Parents { db } => {
            let db = match db {
                Some(path) => path,
                None => phase0::default_path()?,
            };
            phase0::search::parents(&db)?;
        }
        Command::Bench {
            questions,
            k,
            pool,
            vector_weight,
            no_url_weight,
            repeat,
            db,
            base_url,
            model,
            out,
            rerank,
            no_warm,
        } => {
            let db = match db {
                Some(path) => path,
                None => phase0::default_path()?,
            };
            gc::bench::run(&gc::bench::Options {
                db: &db,
                base_url: &base_url,
                model: &model,
                questions: &questions,
                ks: &k,
                pool,
                vector_weight,
                no_url_weight,
                repeat,
                rerank,
                warm: !no_warm,
                out: out.as_deref(),
            })?;
        }
        Command::Ocr {
            jex,
            db,
            backend,
            limit,
            force,
        } => {
            let db = match db {
                Some(path) => path,
                None => gc::ocr::store::default_path()?,
            };
            gc::ocr::run::run(
                &jex,
                &db,
                &gc::ocr::run::Options {
                    backend: backend.as_deref(),
                    limit,
                    force,
                },
            )?;
        }
        Command::Xposts { command } => match *command {
            XpostsCommand::Import { config, db, force } => {
                let config = match config {
                    Some(path) => path,
                    None => gc::config::default_path()?,
                };
                let db = match db {
                    Some(path) => path,
                    None => phase0::default_path()?,
                };
                gc::xposts::run(&config, &db, force)?;
            }
        },
        Command::Import {
            config,
            db,
            force,
            allow_shrink,
            dry_run,
        } => {
            let config = match config {
                Some(path) => path,
                None => gc::config::default_path()?,
            };
            let db = match db {
                Some(path) => path,
                None => phase0::default_path()?,
            };
            gc::import::run(&config, &db, force, allow_shrink, dry_run)?;
        }
        Command::Fetch {
            url,
            queue,
            refresh,
            config,
            db,
        } => {
            let config = match config {
                Some(path) => path,
                None => config::default_path()?,
            };
            let db = match db {
                Some(path) => path,
                None => phase0::default_path()?,
            };
            gc::fetch::run(&config, &db, url.as_deref(), queue.unwrap_or(0), refresh)?;
        }
        Command::Bookmarks { command } => match *command {
            BookmarksCommand::List {
                db,
                unresolved,
                limit,
            } => {
                let db = match db {
                    Some(path) => path,
                    None => phase0::default_path()?,
                };
                gc::bookmarks::run(&db, unresolved, limit)?;
            }
        },
        Command::Folder { command } => match *command {
            FolderCommand::Index {
                id,
                dry_run,
                allow_shrink,
                refresh,
                vision_only,
                path,
                timings,
                config,
                db,
            } => {
                let config = match config {
                    Some(path) => path,
                    None => gc::config::default_path()?,
                };
                let db = match db {
                    Some(path) => path,
                    None => phase0::default_path()?,
                };
                let scan = gc::folder::Scan {
                    dry_run,
                    allow_shrink,
                    refresh,
                    han: !vision_only,
                    paths: path,
                    timings,
                };
                gc::folder::run(&config, &db, id.as_deref(), scan)?;
            }
            FolderCommand::Probe { path } => {
                gc::folder::probe(&path)?;
            }
            FolderCommand::Stats {
                id,
                depth,
                config,
                db,
            } => {
                let config = match config {
                    Some(path) => path,
                    None => gc::config::default_path()?,
                };
                let db = match db {
                    Some(path) => path,
                    None => phase0::default_path()?,
                };
                gc::folder::run_stats(&config, &db, id.as_deref(), depth)?;
            }
        },
        Command::Blobs { command } => match *command {
            BlobsCommand::Gc { dry_run, db } => {
                let db = match db {
                    Some(path) => path,
                    None => phase0::default_path()?,
                };
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                gc::blobs::run_gc(&db, dry_run, now)?;
            }
        },
        Command::Backup { to, db } => {
            let db = match db {
                Some(path) => path,
                None => phase0::default_path()?,
            };
            let (conn, _) = gc::xposts::open(&db)?;
            gc::blobs::backup(&conn, &db, &to)?;
        }
        Command::Restore { from, db, force } => {
            let db = match db {
                Some(path) => path,
                None => phase0::default_path()?,
            };
            gc::blobs::restore(&from, &db, force)?;
        }
        Command::Jobs { command } => match *command {
            JobsCommand::Run {
                db,
                config,
                base_url,
                model,
                max_jobs,
                once,
                stuck_after,
            } => {
                let db = match db {
                    Some(path) => path,
                    None => phase0::default_path()?,
                };
                let cap = if once { Some(1) } else { max_jobs };
                gc::jobs::run_with_config(
                    &db,
                    &base_url,
                    &model,
                    cap,
                    stuck_after * 60,
                    config.as_deref(),
                )?;
            }
            JobsCommand::Status { db } => {
                let db = match db {
                    Some(path) => path,
                    None => phase0::default_path()?,
                };
                gc::jobs::run_status(&db)?;
            }
            JobsCommand::Retry {
                db,
                failed,
                stuck,
                stuck_after,
            } => {
                let db = match db {
                    Some(path) => path,
                    None => phase0::default_path()?,
                };
                gc::jobs::run_retry(&db, failed, stuck, stuck_after * 60)?;
            }
        },
        Command::Rss { command } => match *command {
            RssCommand::Opml {
                file,
                config,
                write,
            } => {
                let config = match config {
                    Some(path) => path,
                    None => gc::config::default_path()?,
                };
                gc::rss::run_opml(&file, &config, write)?;
            }
            RssCommand::Prune {
                config,
                db,
                dry_run,
            } => {
                let config = match config {
                    Some(path) => path,
                    None => gc::config::default_path()?,
                };
                let db = match db {
                    Some(path) => path,
                    None => phase0::default_path()?,
                };
                gc::rss::run_prune(&config, &db, dry_run)?;
            }
            RssCommand::Poll {
                config,
                db,
                limit,
                attempts,
                force,
            } => {
                let config = match config {
                    Some(path) => path,
                    None => gc::config::default_path()?,
                };
                let db = match db {
                    Some(path) => path,
                    None => phase0::default_path()?,
                };
                gc::rss::run_poll(&config, &db, limit, attempts, force)?;
            }
        },
        Command::Phase0 { command } => match *command {
            Phase0Command::Build { jex, vesper, out } => {
                let out = match out {
                    Some(path) => path,
                    None => phase0::default_path()?,
                };
                phase0::build(&jex, &vesper, &out)?;
            }
            Phase0Command::Embed {
                db,
                base_url,
                model,
                batch,
                limit,
                template,
                from,
            } => {
                let db = match db {
                    Some(path) => path,
                    None => phase0::default_path()?,
                };
                phase0::embed::run(
                    &db,
                    &base_url,
                    &model,
                    &phase0::embed::Options {
                        batch,
                        limit,
                        template: phase0::embed::Template::parse(&template)?,
                        from,
                    },
                )?;
            }
            Phase0Command::Rerank {
                targets,
                identifiers,
                out,
                db,
                base_url,
                model,
                rerank_url,
                rerank_model,
                rerank_path,
                k,
                batch,
            } => {
                let db = match db {
                    Some(path) => path,
                    None => phase0::default_path()?,
                };
                let text = std::fs::read_to_string(&targets)
                    .with_context(|| format!("cannot read {}", targets.display()))?;
                let idents = std::fs::read_to_string(&identifiers)
                    .with_context(|| format!("cannot read {}", identifiers.display()))?;
                let parsed = phase0::search::parse_targets(&text);
                let idents = phase0::search::parse_identifiers(&idents);
                anyhow::ensure!(!parsed.is_empty() && !idents.is_empty(), "empty input");
                let settings = phase0::search::RerankSettings {
                    base_url,
                    model,
                    rerank_url,
                    rerank_model,
                    rerank_path,
                    k,
                    batch,
                };
                phase0::search::rerank(&db, &parsed, &idents, &settings, &out)?;
            }
            Phase0Command::Report {
                questions,
                out,
                db,
                base_url,
                model,
                k,
                top,
            } => {
                let db = match db {
                    Some(path) => path,
                    None => phase0::default_path()?,
                };
                let text = std::fs::read_to_string(&questions)
                    .with_context(|| format!("cannot read {}", questions.display()))?;
                let parsed = phase0::search::parse_questions(&text);
                anyhow::ensure!(
                    !parsed.is_empty(),
                    "no questions found in {}",
                    questions.display()
                );
                phase0::search::report(&db, &parsed, &base_url, &model, k, top, &out)?;
            }
            Phase0Command::Recall {
                targets,
                out,
                db,
                base_url,
                model,
                k,
            } => {
                let db = match db {
                    Some(path) => path,
                    None => phase0::default_path()?,
                };
                let text = std::fs::read_to_string(&targets)
                    .with_context(|| format!("cannot read {}", targets.display()))?;
                let parsed = phase0::search::parse_targets(&text);
                anyhow::ensure!(
                    !parsed.is_empty(),
                    "no targets found in {}",
                    targets.display()
                );
                phase0::search::recall(&db, &parsed, &base_url, &model, k, &out)?;
            }
            Phase0Command::Policies {
                targets,
                identifiers,
                out,
                db,
                base_url,
                model,
                k,
            } => {
                let db = match db {
                    Some(path) => path,
                    None => phase0::default_path()?,
                };
                let text = std::fs::read_to_string(&targets)
                    .with_context(|| format!("cannot read {}", targets.display()))?;
                let idents = std::fs::read_to_string(&identifiers)
                    .with_context(|| format!("cannot read {}", identifiers.display()))?;
                let parsed = phase0::search::parse_targets(&text);
                let idents = phase0::search::parse_identifiers(&idents);
                anyhow::ensure!(!parsed.is_empty() && !idents.is_empty(), "empty input");
                phase0::search::policies(&db, &parsed, &idents, &base_url, &model, k, &out)?;
            }
        },
    }
    Ok(())
}
