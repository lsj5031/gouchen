# Configuration

gouchen reads one file, `~/.local/share/corpus/sources.yaml`. `corpus_dir` names
the folder that holds the index; each source is one entry.

## Sources

Joplin and Vesper exports (the apps' own export files):

```yaml
corpus_dir: ~/.local/share/corpus
sources:
  - type: joplin-lite
    name: joplin
    path: ~/Downloads/joplin-export.jex
  - type: vesper
    name: vesper
    path: ~/Downloads/vesper-backup.json
```

Folders, read in place and kept in sync:

```yaml
folders:
  - name: notes
    path: ~/Documents/notes
```

RSS feeds, imported from an OPML export:

```sh
gc rss opml ~/Downloads/feeds.opml
```

## The Telegram bot

Optional. Create a bot with @BotFather and put its token and your own chat id in
the `telegram:` section:

```yaml
telegram:
  token: "123456789:AAH…"
  allowed_chat_ids: [123456789]
```

`gc schedule bot install` keeps it running after a crash or a login (macOS).

## The model server

`gc query` needs an embedding server. Start llama.cpp once with the model the
README names, on `127.0.0.1:8080`, or let gouchen keep it resident:

```sh
gc schedule server install
```
