# 钩沉 (gouchen)

Search everything you saved — Joplin notes, Vesper archive, RSS articles, saved
posts, folders and web pages — from one command. Describe the passage you half
remember, in English or 中文, and get the original passage back with its title,
source and date.

[![Watch the gouchen promo](site/assets/video/gouchen-promo-poster.png)](site/assets/video/gouchen-promo.mp4)

A 35-second tour, recorded from real `gc` output on a small demo note
collection. Other formats: [MP4](site/assets/video/gouchen-promo.mp4) ·
[WebM](site/assets/video/gouchen-promo.webm) ·
[poster PNG](site/assets/video/gouchen-promo-poster.png).

There is a one-page overview at
[lsj5031.github.io/gouchen](https://lsj5031.github.io/gouchen/): the same
video, a sample search, the Telegram bot, and what stays on your Mac.

## First search

gouchen runs on macOS. You need:

- **macOS with the Xcode command line tools** — `xcode-select --install`.
- **Rust 1.95 or newer** — `curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh`.
- **llama.cpp**, which provides the local model server — `brew install llama.cpp`.
- **The embedding model**, `Nemotron-3.5-Embed-1B` in the Q8_0 GGUF format, from
  `mradermacher/Nemotron-3.5-Embed-1B-BF16-GGUF` on Hugging Face. Save it as
  `~/.cache/llama.cpp/models/Nemotron-3.5-Embed-1B-Q8_0.gguf`.

SQLite is built into the program, so you install nothing for it.

1. Build it:

   ```sh
   git clone https://github.com/lsj5031/gouchen.git
   cd gouchen
   cargo build --release --locked
   ```

2. Export your notes from Joplin with **File → Export All Notes (JEX)**, then
   point the config file at that export:

   ```sh
   mkdir -p ~/.local/share/corpus
   ```

   Put this in `~/.local/share/corpus/sources.yaml`, with your own path:

   ```yaml
   corpus_dir: ~/.local/share/corpus
   sources:
     - type: joplin-lite
       name: joplin
       path: <path-to-your-export.jex>
   ```

3. Start the model server in its own terminal and leave it running:

   ```sh
   llama-server --model ~/.cache/llama.cpp/models/Nemotron-3.5-Embed-1B-Q8_0.gguf --alias nemotron --embeddings --pooling mean --embd-normalize 2 --host 127.0.0.1 --port 8080
   ```

4. In a second terminal, read the export into your own copy:

   ```sh
   ./target/release/gc import
   ```

5. Prepare the imported notes for search:

   ```sh
   ./target/release/gc jobs run
   ```

6. Make your first search:

   ```sh
   ./target/release/gc query "the passage I half remember"
   ```

7. Read one hit whole, with its title, source, path and date:

   ```sh
   ./target/release/gc show <document-key>
   ```

Your notes stay on your Mac: the index lives in `~/.local/share/corpus/` and
the model server answers only on `127.0.0.1`.

## Commands you will use

| Command | What it does |
| --- | --- |
| `gc import` | Read the exports named in `sources.yaml` and pick up what changed. |
| `gc query "text"` | Search the notes and print the passages that match. |
| `gc show <key>` | Print one document whole, with where it came from. |
| `gc folder index` | Add the folders listed in the config. |
| `gc rss opml <file>` | Import your feed list from an OPML file. |
| `gc nightly` | Refresh feeds, exports, folders and search data. |
| `gc schedule server install` | Keep the model server running after a reboot (macOS). |

## Configuration and help

You edit one file: `~/.local/share/corpus/sources.yaml`. It holds `corpus_dir`
and one entry per source. Joplin and Vesper exports go under `sources:`, folders
under `folders:`, and the Telegram bot in its own `telegram:` section. See
[`docs/configuration.md`](docs/configuration.md) for one example of each.

Ask a question or report a problem in the
[issues](https://github.com/lsj5031/gouchen/issues).

## Licence

MIT. See [LICENSE](LICENSE).
