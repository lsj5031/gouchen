// `logs` comes first so the `say!` macro is in scope for every module below it.
#[macro_use]
pub mod logs;
pub mod bench;
pub mod blobs;
pub mod bookmarks;
pub mod bot;
pub mod config;
pub mod dedupe;
pub mod fetch;
pub mod folder;
pub mod import;
pub mod inbox;
pub mod jobs;
pub mod meta;
pub mod nightly;
pub mod notes;
pub mod ocr;
pub mod pdf;
pub mod phase0;
pub mod retrieval;
pub mod rss;
pub mod schedule;
pub mod textutil;
pub mod vec;
pub mod xposts;
