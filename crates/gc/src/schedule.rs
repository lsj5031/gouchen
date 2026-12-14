//! `gc schedule`: the launchd user agents of this project.
//!
//! `gc schedule install` is the nightly run: a `StartCalendarInterval` job at
//! 03:00, which macOS catches up after a wake, so a night the Mac slept is not
//! lost. `gc schedule server install` is the embedding server: it starts at
//! login and launchd starts it again if it dies, because every query and every
//! embedding job needs it. Both plists are written to `~/Library/LaunchAgents`
//! and loaded with `launchctl bootstrap`.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The launchd label. One agent, one nightly run.
pub const LABEL: &str = "com.gouchen.nightly";

/// 03:00 local time. launchd catches up after a wake by itself.
pub const HOUR: u32 = 3;
pub const MINUTE: u32 = 0;

/// The embedding server's label, binary and model: the command
/// the embeddings notes records, so the agent runs exactly what was tested.
pub const SERVER_LABEL: &str = "com.gouchen.llama-server";
pub const LLAMA_SERVER: &str = "/opt/homebrew/bin/llama-server";
pub const SERVER_MODEL: &str = ".cache/llama.cpp/models/Nemotron-3.5-Embed-1B-Q8_0.gguf";
/// The reranker's label, model and port: llama.cpp rerank mode, which the
/// embedding server cannot do because one server loads one model.
pub const RERANK_LABEL: &str = "com.gouchen.llama-rerank";
pub const RERANK_MODEL: &str = ".cache/llama.cpp/models/bge-reranker-v2-m3-Q8_0.gguf";
/// The bot's label. `RunAtLoad` and `KeepAlive`: a bot that is down is a chat
/// nobody answers, and a file sent to it is a file nobody indexes.
pub const BOT_LABEL: &str = "com.gouchen.bot";
/// Where the bot's Bot API credential lives. The plist never holds a copy.
pub const BOT_CONFIG: &str = ".local/share/corpus/sources.yaml";
fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is not set, so the LaunchAgents folder is unknown")
}

/// The plist the agent runs. The binary path is the one that installed it.
pub fn plist(exe: &Path, home: &Path) -> String {
    let exe = escape(&exe.display().to_string());
    let launchd_log = escape(
        &home
            .join("Library/Logs/gouchen/launchd.log")
            .display()
            .to_string(),
    );
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!--
  com.gouchen.nightly: `gc nightly` at 03:00 local time.
  StartCalendarInterval, not StartInterval: a run missed while the Mac slept
  starts at the next wake. Do not replace it with a timer.
  Write this file with `gc schedule install`, which fills in the binary path.
-->
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>nightly</string>
    </array>
    <key>WorkingDirectory</key>
    <string>{working}</string>
    <key>StartCalendarInterval</key>
    <dict>
        <key>Hour</key>
        <integer>{HOUR}</integer>
        <key>Minute</key>
        <integer>{MINUTE}</integer>
    </dict>
    <key>RunAtLoad</key>
    <false/>
    <key>ProcessType</key>
    <string>Background</string>
    <key>LowPriorityIO</key>
    <true/>
    <key>StandardOutPath</key>
    <string>{launchd_log}</string>
    <key>StandardErrorPath</key>
    <string>{launchd_log}</string>
</dict>
</plist>
"#,
        working = escape(&home.display().to_string()),
    )
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// `~/Library/LaunchAgents/com.gouchen.nightly.plist`
pub fn plist_path() -> Result<PathBuf> {
    Ok(home()?
        .join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist")))
}

fn uid() -> Result<String> {
    let output = Command::new("id")
        .arg("-u")
        .output()
        .context("cannot run `id -u` to find the login session")?;
    if !output.status.success() {
        bail!("`id -u` failed, so the login session is unknown");
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn loaded() -> bool {
    let Ok(uid) = uid() else {
        return false;
    };
    Command::new("launchctl")
        .args(["print", &format!("gui/{uid}/{LABEL}")])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// `gc schedule install`: write the plist and load it.
pub fn install(exe: &Path, dry_run: bool) -> Result<()> {
    let home = home()?;
    let path = plist_path()?;
    let text = plist(exe, &home);
    say!(info, "label:   {LABEL}");
    say!(info, "plist:   {}", path.display());
    say!(info, "binary:  {}", exe.display());
    say!(
        info,
        "schedule: every day at {HOUR:02}:{MINUTE:02} local time, and at the next wake"
    );
    if dry_run {
        say!(info,);
        say!(info, "{text}");
        say!(
            info,
            "dry run: the plist was not written and nothing was loaded"
        );
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot make {}", parent.display()))?;
    }
    std::fs::write(&path, &text).with_context(|| format!("cannot write {}", path.display()))?;

    let uid = uid()?;
    // Loading a label twice fails, so a loaded agent is taken out first.
    if loaded() {
        let _ = Command::new("launchctl")
            .args(["bootout", &format!("gui/{uid}/{LABEL}")])
            .status();
    }
    let status = Command::new("launchctl")
        .args([
            "bootstrap",
            &format!("gui/{uid}"),
            &path.display().to_string(),
        ])
        .status()
        .context("cannot run `launchctl bootstrap`")?;
    if !status.success() {
        bail!(
            "`launchctl bootstrap` failed, so the agent is not loaded. The plist is at {}. \
             Load it by hand with: launchctl bootstrap gui/{} {}",
            path.display(),
            uid,
            path.display()
        );
    }
    say!(info, "loaded:  gui/{uid}/{LABEL}");
    say!(
        info,
        "next run: {HOUR:02}:{MINUTE:02} local, or the next wake if the Mac is asleep. \
         The log is {}",
        crate::nightly::log_dir()?.display()
    );
    Ok(())
}

/// `gc schedule uninstall`: stop the agent and remove the plist.
pub fn uninstall(dry_run: bool) -> Result<()> {
    let path = plist_path()?;
    let uid = uid()?;
    if dry_run {
        say!(
            info,
            "would stop gui/{uid}/{LABEL} and remove {}",
            path.display()
        );
        return Ok(());
    }
    let status = Command::new("launchctl")
        .args(["bootout", &format!("gui/{uid}/{LABEL}")])
        .status()
        .context("cannot run `launchctl bootout`")?;
    if !status.success() {
        say!(info, "gui/{uid}/{LABEL} was not loaded");
    }
    match std::fs::remove_file(&path) {
        Ok(()) => say!(info, "removed {}", path.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            say!(info, "{} was already gone", path.display())
        }
        Err(error) => {
            return Err(error).with_context(|| format!("cannot remove {}", path.display()))
        }
    }
    Ok(())
}

/// `gc schedule show`: what is installed, and what it will run.
pub fn show() -> Result<()> {
    let path = plist_path()?;
    let here = path.is_file();
    say!(info, "label:     {LABEL}");
    say!(info, "plist:     {}", path.display());
    say!(info, "installed: {}", if here { "yes" } else { "no" });
    say!(info, "loaded:    {}", if loaded() { "yes" } else { "no" });
    say!(
        info,
        "schedule:  every day at {HOUR:02}:{MINUTE:02} local time, and at the next wake"
    );
    say!(info, "runs:      gc nightly");
    say!(info, "log:       {}", crate::nightly::log_dir()?.display());
    if !here {
        say!(info,);
        say!(info, "Install it with: gc schedule install");
    }
    Ok(())
}

/// The arguments the server agent runs, in the order the embeddings notes
/// gives them. The plist is built from this list, so the agent and the doc
/// cannot drift apart.
pub fn server_args(home: &Path) -> Vec<String> {
    let model = home.join(SERVER_MODEL).display().to_string();
    [
        "--model",
        &model,
        "--alias",
        "nemotron",
        "--embeddings",
        "--pooling",
        "mean",
        "--embd-normalize",
        "2",
        "--n-gpu-layers",
        "99",
        "--flash-attn",
        "on",
        "--ctx-size",
        "4096",
        "--batch-size",
        "2048",
        "--ubatch-size",
        "2048",
        "--host",
        "127.0.0.1",
        "--port",
        "8080",
    ]
    .iter()
    .map(|arg| arg.to_string())
    .collect()
}

/// The plist of the embedding server: `RunAtLoad` and `KeepAlive`, so it is up
/// after a login and comes back if it dies.
pub fn server_plist(home: &Path) -> String {
    let log = escape(
        &home
            .join("Library/Logs/gouchen/llama-server.log")
            .display()
            .to_string(),
    );
    let exe = escape(LLAMA_SERVER);
    let mut arguments = format!("        <string>{exe}</string>\n");
    for arg in server_args(home) {
        arguments.push_str(&format!("        <string>{}</string>\n", escape(&arg)));
    }
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!--
  com.gouchen.llama-server: the embedding server on 127.0.0.1:8080.
  The command is the one the embeddings notes record. RunAtLoad and KeepAlive are
  both true: every query, every embedding job and the bot need this server, so
  it is resident, and launchd starts it again if it dies.
  Write this file with `gc schedule server install`.
-->
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{SERVER_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
{arguments}    </array>
    <key>WorkingDirectory</key>
    <string>{working}</string>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ThrottleInterval</key>
    <integer>10</integer>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#,
        working = escape(&home.display().to_string()),
    )
}

/// `~/Library/LaunchAgents/com.gouchen.llama-server.plist`
pub fn server_plist_path() -> Result<PathBuf> {
    Ok(home()?
        .join("Library/LaunchAgents")
        .join(format!("{SERVER_LABEL}.plist")))
}

fn server_loaded() -> bool {
    let Ok(uid) = uid() else {
        return false;
    };
    Command::new("launchctl")
        .args(["print", &format!("gui/{uid}/{SERVER_LABEL}")])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// `gc schedule server install`: write the plist and load it.
pub fn server_install(dry_run: bool) -> Result<()> {
    let home = home()?;
    let path = server_plist_path()?;
    let text = server_plist(&home);
    let binary = Path::new(LLAMA_SERVER);
    say!(info, "label:   {SERVER_LABEL}");
    say!(info, "plist:   {}", path.display());
    say!(info, "binary:  {LLAMA_SERVER}");
    say!(info, "model:   {}", home.join(SERVER_MODEL).display());
    say!(info, "listen:  127.0.0.1:8080, RunAtLoad and KeepAlive");
    if !binary.is_file() {
        bail!(
            "{LLAMA_SERVER} is not there. Install it with `brew install llama.cpp`, \
             then run this again."
        );
    }
    if dry_run {
        say!(info,);
        say!(info, "{text}");
        say!(
            info,
            "dry run: the plist was not written and nothing was loaded"
        );
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot make {}", parent.display()))?;
    }
    std::fs::write(&path, &text).with_context(|| format!("cannot write {}", path.display()))?;

    let uid = uid()?;
    if server_loaded() {
        let _ = Command::new("launchctl")
            .args(["bootout", &format!("gui/{uid}/{SERVER_LABEL}")])
            .status();
    }
    let status = Command::new("launchctl")
        .args([
            "bootstrap",
            &format!("gui/{uid}"),
            &path.display().to_string(),
        ])
        .status()
        .context("cannot run `launchctl bootstrap`")?;
    if !status.success() {
        bail!(
            "`launchctl bootstrap` failed, so the server agent is not loaded. The plist is at \
             {}. Load it by hand with: launchctl bootstrap gui/{} {}",
            path.display(),
            uid,
            path.display()
        );
    }
    say!(info, "loaded:  gui/{uid}/{SERVER_LABEL}");
    say!(
        info,
        "log:     {}",
        home.join("Library/Logs/gouchen/llama-server.log").display()
    );
    say!(info, "check:   curl -s http://127.0.0.1:8080/health");
    Ok(())
}

/// `gc schedule server uninstall`: stop the agent and remove the plist.
pub fn server_uninstall(dry_run: bool) -> Result<()> {
    let path = server_plist_path()?;
    let uid = uid()?;
    if dry_run {
        say!(
            info,
            "would stop gui/{uid}/{SERVER_LABEL} and remove {}",
            path.display()
        );
        return Ok(());
    }
    let status = Command::new("launchctl")
        .args(["bootout", &format!("gui/{uid}/{SERVER_LABEL}")])
        .status()
        .context("cannot run `launchctl bootout`")?;
    if !status.success() {
        say!(info, "gui/{uid}/{SERVER_LABEL} was not loaded");
    }
    match std::fs::remove_file(&path) {
        Ok(()) => say!(info, "removed {}", path.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            say!(info, "{} was already gone", path.display())
        }
        Err(error) => {
            return Err(error).with_context(|| format!("cannot remove {}", path.display()));
        }
    }
    Ok(())
}

/// `gc schedule server show`: what is installed, and what it runs.
pub fn server_show() -> Result<()> {
    let path = server_plist_path()?;
    let here = path.is_file();
    say!(info, "label:     {SERVER_LABEL}");
    say!(info, "plist:     {}", path.display());
    say!(info, "installed: {}", if here { "yes" } else { "no" });
    say!(
        info,
        "loaded:    {}",
        if server_loaded() { "yes" } else { "no" }
    );
    say!(info, "binary:    {LLAMA_SERVER}");
    say!(info, "model:     {}", home()?.join(SERVER_MODEL).display());
    say!(info, "listen:    127.0.0.1:8080, RunAtLoad and KeepAlive");
    if !here {
        say!(info,);
        say!(info, "Install it with: gc schedule server install");
    }
    Ok(())
}

/// The arguments the rerank agent runs. `--reranking` turns on `POST /rerank`;
/// the rest is the same shape as the embedding server's command.
pub fn rerank_args(home: &Path) -> Vec<String> {
    let model = home.join(RERANK_MODEL).display().to_string();
    [
        "--model",
        &model,
        "--alias",
        "bge-reranker",
        "--reranking",
        "--n-gpu-layers",
        "99",
        "--flash-attn",
        "on",
        "--ctx-size",
        "4096",
        "--batch-size",
        "2048",
        "--ubatch-size",
        "2048",
        "--host",
        "127.0.0.1",
        "--port",
        "8082",
    ]
    .iter()
    .map(|arg| arg.to_string())
    .collect()
}

/// The plist of the reranker: `RunAtLoad` and `KeepAlive`, like the embedding
/// server, because every reply asks it to reorder the candidates.
pub fn rerank_plist(home: &Path) -> String {
    let log = escape(
        &home
            .join("Library/Logs/gouchen/llama-rerank.log")
            .display()
            .to_string(),
    );
    let exe = escape(LLAMA_SERVER);
    let mut arguments = format!("        <string>{exe}</string>\n");
    for arg in rerank_args(home) {
        arguments.push_str(&format!("        <string>{}</string>\n", escape(&arg)));
    }
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!--
  com.gouchen.llama-rerank: the reranker on 127.0.0.1:8082.
  bge-reranker-v2-m3 in llama.cpp rerank mode. RunAtLoad and KeepAlive are both
  true: every reply reorders its candidates here, and a server that is down is
  a fallback, not a failure, but it should not stay down.
  Write this file with `gc schedule rerank install`.
-->
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{RERANK_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
{arguments}    </array>
    <key>WorkingDirectory</key>
    <string>{working}</string>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ThrottleInterval</key>
    <integer>10</integer>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#,
        working = escape(&home.display().to_string()),
    )
}

/// `~/Library/LaunchAgents/com.gouchen.llama-rerank.plist`
pub fn rerank_plist_path() -> Result<PathBuf> {
    Ok(home()?
        .join("Library/LaunchAgents")
        .join(format!("{RERANK_LABEL}.plist")))
}

fn rerank_loaded() -> bool {
    let Ok(uid) = uid() else {
        return false;
    };
    Command::new("launchctl")
        .args(["print", &format!("gui/{uid}/{RERANK_LABEL}")])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// `gc schedule rerank install`: write the plist and load it.
pub fn rerank_install(dry_run: bool) -> Result<()> {
    let home = home()?;
    let path = rerank_plist_path()?;
    let text = rerank_plist(&home);
    let binary = Path::new(LLAMA_SERVER);
    let model = home.join(RERANK_MODEL);
    say!(info, "label:   {RERANK_LABEL}");
    say!(info, "plist:   {}", path.display());
    say!(info, "binary:  {LLAMA_SERVER}");
    say!(info, "model:   {}", model.display());
    say!(info, "listen:  127.0.0.1:8082, RunAtLoad and KeepAlive");
    if !binary.is_file() {
        bail!("{LLAMA_SERVER} is not there. Install it with `brew install llama.cpp`, then run this again.");
    }
    if !model.is_file() {
        bail!(
            "{} is not there. Download it with:\n\
             curl -L -o {} https://huggingface.co/gpustack/bge-reranker-v2-m3-GGUF/resolve/main/bge-reranker-v2-m3-Q8_0.gguf",
            model.display(),
            model.display()
        );
    }
    if dry_run {
        say!(info,);
        say!(info, "{text}");
        say!(
            info,
            "dry run: the plist was not written and nothing was loaded"
        );
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot make {}", parent.display()))?;
    }
    std::fs::write(&path, &text).with_context(|| format!("cannot write {}", path.display()))?;

    let uid = uid()?;
    if rerank_loaded() {
        let _ = Command::new("launchctl")
            .args(["bootout", &format!("gui/{uid}/{RERANK_LABEL}")])
            .status();
    }
    let status = Command::new("launchctl")
        .args([
            "bootstrap",
            &format!("gui/{uid}"),
            &path.display().to_string(),
        ])
        .status()
        .context("cannot run `launchctl bootstrap`")?;
    if !status.success() {
        bail!(
            "`launchctl bootstrap` failed, so the rerank agent is not loaded. The plist is at \
             {}. Load it by hand with: launchctl bootstrap gui/{} {}",
            path.display(),
            uid,
            path.display()
        );
    }
    say!(info, "loaded:  gui/{uid}/{RERANK_LABEL}");
    say!(
        info,
        "log:     {}",
        home.join("Library/Logs/gouchen/llama-rerank.log").display()
    );
    say!(info, "check:   curl -s -X POST http://127.0.0.1:8082/rerank -d '{{\"query\":\"q\",\"documents\":[\"a\"]}}'");
    Ok(())
}

/// `gc schedule rerank uninstall`: stop the agent and remove the plist.
pub fn rerank_uninstall(dry_run: bool) -> Result<()> {
    let path = rerank_plist_path()?;
    let uid = uid()?;
    if dry_run {
        say!(
            info,
            "would stop gui/{uid}/{RERANK_LABEL} and remove {}",
            path.display()
        );
        return Ok(());
    }
    let status = Command::new("launchctl")
        .args(["bootout", &format!("gui/{uid}/{RERANK_LABEL}")])
        .status()
        .context("cannot run `launchctl bootout`")?;
    if !status.success() {
        say!(info, "gui/{uid}/{RERANK_LABEL} was not loaded");
    }
    match std::fs::remove_file(&path) {
        Ok(()) => say!(info, "removed {}", path.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            say!(info, "{} was already gone", path.display())
        }
        Err(error) => {
            return Err(error).with_context(|| format!("cannot remove {}", path.display()));
        }
    }
    Ok(())
}

/// `gc schedule rerank show`: what is installed, and what it runs.
pub fn rerank_show() -> Result<()> {
    let path = rerank_plist_path()?;
    let here = path.is_file();
    say!(info, "label:     {RERANK_LABEL}");
    say!(info, "plist:     {}", path.display());
    say!(info, "installed: {}", if here { "yes" } else { "no" });
    say!(
        info,
        "loaded:    {}",
        if rerank_loaded() { "yes" } else { "no" }
    );
    say!(info, "binary:    {LLAMA_SERVER}");
    say!(info, "model:     {}", home()?.join(RERANK_MODEL).display());
    say!(info, "listen:    127.0.0.1:8082, RunAtLoad and KeepAlive");
    if !here {
        say!(info,);
        say!(info, "Install it with: gc schedule rerank install");
    }
    Ok(())
}

/// The plist of the bot: `RunAtLoad` and `KeepAlive`, because launchd is what
/// keeps it alive now. **No secret goes in this file.** `gc bot` reads the Bot
/// API credential from `~/.local/share/corpus/sources.yaml`, mode 600, at every
/// start; the plist names neither the file nor the value.
pub fn bot_plist(exe: &Path, home: &Path) -> String {
    let exe = escape(&exe.display().to_string());
    let log = escape(
        &home
            .join("Library/Logs/gouchen/bot.log")
            .display()
            .to_string(),
    );
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!--
  com.gouchen.bot: `gc bot`, the Telegram front end.
  RunAtLoad and KeepAlive are both true. A bot started from a terminal dies with
  that terminal, and on 2026-12-12 that lost an 8 MB upload mid-ingest. launchd
  starts it at login and starts it again if it exits.
  The Bot API credential is read at every start from the config file in the home
  folder, mode 600. It is deliberately not in this plist: a plist in
  ~/Library/LaunchAgents is readable by anything running as this user, and a
  copy here would be a second place to leak it from.
  Write this file with `gc schedule bot install`, which fills in the binary path.
-->
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{BOT_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>bot</string>
    </array>
    <key>WorkingDirectory</key>
    <string>{working}</string>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ThrottleInterval</key>
    <integer>10</integer>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#,
        working = escape(&home.display().to_string()),
    )
}

/// `~/Library/LaunchAgents/com.gouchen.bot.plist`
pub fn bot_plist_path() -> Result<PathBuf> {
    Ok(home()?
        .join("Library/LaunchAgents")
        .join(format!("{BOT_LABEL}.plist")))
}

/// `launchctl bootstrap`, tried twice. Unloading and loading the same label in
/// one command fails with `Bootstrap failed: 5: Input/output error` while
/// launchd is still finishing the unload, and the second attempt lands after
/// it. Measured on com.gouchen.bot, 2026-12-12.
fn bootstrap(uid: &str, path: &Path) -> bool {
    for attempt in 0..2 {
        let status = Command::new("launchctl")
            .args([
                "bootstrap",
                &format!("gui/{uid}"),
                &path.display().to_string(),
            ])
            .status();
        if matches!(status, Ok(status) if status.success()) {
            return true;
        }
        if attempt == 0 {
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
    }
    false
}

fn bot_loaded() -> bool {
    let Ok(uid) = uid() else {
        return false;
    };
    Command::new("launchctl")
        .args(["print", &format!("gui/{uid}/{BOT_LABEL}")])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// The config's mode, when it exists. A credential file that other users can
/// read is worth one line of warning, not a failure: the bot still works.
pub fn config_mode(config: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(config).ok()?;
    Some(meta.permissions().mode() & 0o777)
}

/// `gc schedule bot install`: write the plist and load it.
pub fn bot_install(exe: &Path, dry_run: bool) -> Result<()> {
    let home = home()?;
    let path = bot_plist_path()?;
    let text = bot_plist(exe, &home);
    let config = home.join(BOT_CONFIG);
    say!(info, "label:    {BOT_LABEL}");
    say!(info, "plist:    {}", path.display());
    say!(info, "runs:     {} bot", exe.display());
    say!(
        info,
        "credential: read from {} at every start; not in the plist",
        config.display()
    );
    match config_mode(&config) {
        Some(mode) if mode & 0o077 != 0 => say!(
            warn,
            "warning:  {} is mode {mode:o}, so other users can read the credential.\n\
             \x20         Run: chmod 600 {}",
            config.display(),
            config.display()
        ),
        Some(mode) => say!(info, "mode:     {mode:o}"),
        None => say!(warn, "warning:  {} is not there", config.display()),
    }
    if !config.is_file() {
        bail!(
            "{} is not there, so the bot would start without a credential. Write it \
             first; `gc status` says what it needs.",
            config.display()
        );
    }
    if dry_run {
        say!(info,);
        say!(info, "{text}");
        say!(
            info,
            "dry run: the plist was not written and nothing was loaded"
        );
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot make {}", parent.display()))?;
    }
    std::fs::write(&path, &text).with_context(|| format!("cannot write {}", path.display()))?;

    let uid = uid()?;
    if bot_loaded() {
        let _ = Command::new("launchctl")
            .args(["bootout", &format!("gui/{uid}/{BOT_LABEL}")])
            .status();
    }
    if !bootstrap(&uid, &path) {
        bail!(
            "`launchctl bootstrap` failed twice, so the bot agent is not loaded. The plist is \
             at {}. Load it by hand with: launchctl bootstrap gui/{} {}",
            path.display(),
            uid,
            path.display()
        );
    }
    say!(info, "loaded:   gui/{uid}/{BOT_LABEL}");
    say!(
        info,
        "log:      {}",
        home.join("Library/Logs/gouchen/bot.log").display()
    );
    say!(info, "check:    launchctl print gui/{uid}/{BOT_LABEL}");
    Ok(())
}

/// `gc schedule bot uninstall`: stop the agent and remove the plist.
pub fn bot_uninstall(dry_run: bool) -> Result<()> {
    let path = bot_plist_path()?;
    let uid = uid()?;
    if dry_run {
        say!(
            info,
            "would stop gui/{uid}/{BOT_LABEL} and remove {}",
            path.display()
        );
        return Ok(());
    }
    let status = Command::new("launchctl")
        .args(["bootout", &format!("gui/{uid}/{BOT_LABEL}")])
        .status()
        .context("cannot run `launchctl bootout`")?;
    if !status.success() {
        say!(info, "gui/{uid}/{BOT_LABEL} was not loaded");
    }
    match std::fs::remove_file(&path) {
        Ok(()) => say!(info, "removed {}", path.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            say!(info, "{} was already gone", path.display())
        }
        Err(error) => {
            return Err(error).with_context(|| format!("cannot remove {}", path.display()));
        }
    }
    Ok(())
}

/// `gc schedule bot show`: what is installed, and what it runs.
pub fn bot_show() -> Result<()> {
    let path = bot_plist_path()?;
    let here = path.is_file();
    let config = home()?.join(BOT_CONFIG);
    say!(info, "label:      {BOT_LABEL}");
    say!(info, "plist:      {}", path.display());
    say!(info, "installed:  {}", if here { "yes" } else { "no" });
    say!(
        info,
        "loaded:     {}",
        if bot_loaded() { "yes" } else { "no" }
    );
    say!(
        info,
        "credential: {} mode {:o}, read at every start",
        config.display(),
        config_mode(&config).unwrap_or(0)
    );
    say!(info, "secret in the plist: no");
    if !here {
        say!(info,);
        say!(info, "Install it with: gc schedule bot install");
    }
    Ok(())
}

#[cfg(test)]
mod bot_tests {
    use super::*;

    #[test]
    fn the_bot_plist_stays_up_and_keeps_no_secret() {
        let text = bot_plist(Path::new("/Users/leo/bin/gc"), Path::new("/Users/leo"));
        assert!(text.contains("<string>com.gouchen.bot</string>"));
        assert!(text.contains("<string>/Users/leo/bin/gc</string>"));
        assert!(text.contains("<string>bot</string>"));
        assert!(text.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(text.contains("<key>KeepAlive</key>\n    <true/>"));
        assert!(text.contains("/Users/leo/Library/Logs/gouchen/bot.log"));
        // Nothing secret, and no way to pass one in.
        assert!(!text.contains("<key>EnvironmentVariables</key>"));
        assert!(!text.contains("sources.yaml"));
        assert!(!text.contains("--token"));
        assert!(!text.contains("bot1234:"));
    }

    #[test]
    fn every_agent_has_its_own_label() {
        let labels = [LABEL, SERVER_LABEL, RERANK_LABEL, BOT_LABEL];
        for (i, label) in labels.iter().enumerate() {
            for other in &labels[i + 1..] {
                assert_ne!(label, other);
            }
        }
        assert!(BOT_LABEL.starts_with("com.gouchen."));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plist_starts_the_nightly_run_at_three() {
        let text = plist(Path::new("/Users/leo/bin/gc"), Path::new("/Users/leo"));
        assert!(text.contains("<string>com.gouchen.nightly</string>"));
        assert!(text.contains("<string>/Users/leo/bin/gc</string>"));
        assert!(text.contains("<string>nightly</string>"));
        assert!(text.contains("<key>StartCalendarInterval</key>"));
        assert!(text.contains("<key>Hour</key>"));
        assert!(text.contains("<integer>3</integer>"));
        assert!(text.contains("<key>Minute</key>"));
        assert!(text.contains("<integer>0</integer>"));
        assert!(text.contains("<key>RunAtLoad</key>"));
        assert!(!text.contains("<key>StartInterval</key>"), "no timer");
        assert!(text.contains("/Users/leo/Library/Logs/gouchen/launchd.log"));
    }

    #[test]
    fn a_plist_path_with_an_ampersand_stays_valid_xml() {
        let text = plist(Path::new("/Users/a&b/gc"), Path::new("/Users/a&b"));
        assert!(text.contains("/Users/a&amp;b/gc"));
        assert!(!text.contains("/Users/a&b/gc"));
    }
}

#[cfg(test)]
mod server_tests {
    use super::*;

    #[test]
    fn the_server_plist_runs_the_documented_command() {
        let text = server_plist(Path::new("/Users/leo"));
        assert!(text.contains("<string>com.gouchen.llama-server</string>"));
        assert!(text.contains("<string>/opt/homebrew/bin/llama-server</string>"));
        assert!(text.contains("/Users/leo/.cache/llama.cpp/models/Nemotron-3.5-Embed-1B-Q8_0.gguf"));
        assert!(text.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(text.contains("<key>KeepAlive</key>\n    <true/>"));
        assert!(text.contains("/Users/leo/Library/Logs/gouchen/llama-server.log"));
        assert!(text.contains("<string>--embeddings</string>"));
        assert!(text.contains("<string>--alias</string>\n        <string>nemotron</string>"));
        assert!(text.contains("<string>--ctx-size</string>\n        <string>4096</string>"));
        assert!(text.contains("<string>--host</string>\n        <string>127.0.0.1</string>"));
        assert!(text.contains("<string>--port</string>\n        <string>8080</string>"));
    }

    #[test]
    fn the_server_arguments_match_the_doc() {
        let args = server_args(Path::new("/Users/leo"));
        assert_eq!(args[0], "--model");
        assert!(args[1].ends_with("Nemotron-3.5-Embed-1B-Q8_0.gguf"));
        assert!(args.contains(&"--embeddings".to_string()));
        assert!(args.contains(&"nemotron".to_string()));
        assert_eq!(
            &args[args.len() - 4..],
            ["--host", "127.0.0.1", "--port", "8080"]
        );
    }
}

#[cfg(test)]
mod rerank_tests {
    use super::*;

    #[test]
    fn the_rerank_plist_turns_reranking_on() {
        let text = rerank_plist(Path::new("/Users/leo"));
        assert!(text.contains("<string>com.gouchen.llama-rerank</string>"));
        assert!(text.contains("bge-reranker-v2-m3-Q8_0.gguf"));
        assert!(text.contains("<string>--reranking</string>"));
        assert!(text.contains("<string>--port</string>\n        <string>8082</string>"));
        assert!(text.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(text.contains("/Users/leo/Library/Logs/gouchen/llama-rerank.log"));
        assert!(
            !text.contains("--embeddings"),
            "a rerank server embeds nothing"
        );
    }

    #[test]
    fn the_two_agents_use_different_labels_and_ports() {
        assert_ne!(SERVER_LABEL, RERANK_LABEL);
        let server = server_args(Path::new("/Users/leo"));
        let rerank = rerank_args(Path::new("/Users/leo"));
        assert_eq!(&server[server.len() - 1..], ["8080"]);
        assert_eq!(&rerank[rerank.len() - 1..], ["8082"]);
    }
}
