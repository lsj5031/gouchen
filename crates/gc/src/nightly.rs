//! `gc nightly`: the unattended run at 03:00, started by a launchd agent.
//!
//! The steps run in order, each as the `gc` binary itself, so every line the
//! command prints lands in the day's log: poll the feeds, import the exports,
//! index the folders, embed what was queued, release the blobs nothing points
//! at. The embedding server may be asleep at that hour, so the embed step is
//! skipped with one printed line and the jobs wait for the next run.
//!
//! One file per run holds the lock, so a second run (a hand-run command, or a
//! run that started late) stops at once and names the holder. A run that ends
//! early removes its lock; one that was killed leaves the file, and the next
//! run takes it over after the old process is gone.

use anyhow::{bail, Context, Result};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

/// Days of logs that stay. Older files go at the end of a run.
pub const KEEP_LOG_DAYS: i64 = 14;

/// Backups that stay in `~/.local/share/corpus/backups/`.
pub const KEEP_BACKUPS: usize = 3;

pub struct Options {
    pub config: PathBuf,
    pub db: PathBuf,
    pub embedding_url: String,
    pub model: String,
    pub dry_run: bool,
}

/// `~/Library/Logs/gouchen`
pub fn log_dir() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME is not set, so the log folder is unknown")?;
    Ok(PathBuf::from(home).join("Library/Logs/gouchen"))
}

/// Everything a run says, on the terminal and in the day's file.
struct Log {
    file: Option<std::fs::File>,
    /// Set when a write to the day log failed, so the warn line prints once.
    broken: bool,
}

impl Log {
    fn open(dir: &Path, today: &str) -> Result<Self> {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("cannot make the log folder {}", dir.display()))?;
        let path = dir.join(format!("{today}.log"));
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("cannot open the log {}", path.display()))?;
        Ok(Self {
            file: Some(file),
            broken: false,
        })
    }

    fn terminal() -> Self {
        Self {
            file: None,
            broken: false,
        }
    }

    /// One line of the run's own. The terminal gets the words, and the day's
    /// file gets the time and the level, so the file reads like the rest.
    fn line(&mut self, level: crate::logs::Level, text: &str) {
        crate::logs::emit(level, format_args!("{text}"));
        let line = crate::logs::line(level, text);
        self.write(&line);
        self.write("\n");
    }

    /// Text a step already printed, in whole stamped lines.
    fn block(&mut self, text: &str) {
        crate::logs::print_raw(text);
        self.write(text);
        self.write("\n");
    }

    fn write(&mut self, text: &str) {
        let Some(file) = &mut self.file else {
            return;
        };
        if file.write_all(text.as_bytes()).is_err() && !self.broken {
            // Once, not per line: a full disk must not turn one failure into a
            // loop of failures.
            self.broken = true;
            say!(
                warn,
                "the day log cannot be written; this run prints to the terminal only"
            );
        }
    }
}

/// One file per index, so two runs cannot touch the same index at once.
struct Lock {
    path: PathBuf,
}

impl Lock {
    fn take(db: &Path) -> Result<Self> {
        let path = db.with_file_name("nightly.lock");
        for attempt in 0..2 {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    let _ = writeln!(file, "pid {}", std::process::id());
                    let _ = writeln!(file, "started {}", now_local());
                    let _ = writeln!(file, "database {}", db.display());
                    return Ok(Self { path });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let holder = std::fs::read_to_string(&path).unwrap_or_default();
                    if attempt == 0 && !holder_alive(&holder) {
                        say!(
                            warn,
                            "lock {} was left by a run that is gone; taking it over",
                            path.display()
                        );
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                    bail!(
                        "another run holds the lock {}:\n{}\n\
                         Nothing was changed. Stop that run, or remove the file when its \
                         process is gone.",
                        path.display(),
                        holder.trim()
                    );
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("cannot take the lock {}", path.display()))
                }
            }
        }
        unreachable!("the second pass either takes the lock or stops");
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// True while the process named in the lock file is still there.
fn holder_alive(holder: &str) -> bool {
    let Some(pid) = holder
        .lines()
        .find_map(|line| line.strip_prefix("pid "))
        .and_then(|pid| pid.trim().parse::<u32>().ok())
    else {
        return false;
    };
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// The local date and the local weekday, from `date`, which knows the
/// timezone the Mac is set to.
fn today() -> Result<(String, u32)> {
    let output = Command::new("date")
        .arg("+%Y-%m-%d %u")
        .output()
        .context("cannot run `date` to read the local day")?;
    if !output.status.success() {
        bail!("`date` failed, so the local day is unknown");
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut parts = text.split_whitespace();
    let day = parts.next().unwrap_or_default().to_string();
    let weekday: u32 = parts.next().unwrap_or("0").parse().unwrap_or(0);
    if day.len() != 10 {
        bail!("`date` gave `{}`, which is not a day", text.trim());
    }
    Ok((day, weekday))
}

fn now_local() -> String {
    Command::new("date")
        .arg("+%Y-%m-%dT%H:%M:%S%z")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

/// The run also makes the weekly backup on a Sunday. launchd starts one job at
/// 03:00, and the backup follows inside that same run, so it never races the
/// nightly work.
pub fn is_backup_day(day: &str) -> bool {
    matches!(parse_day(day), Some(days) if weekday(days) == 0)
}

/// Days since 1970-01-01 for a `YYYY-MM-DD` name, or `None` for anything else.
pub fn parse_day(day: &str) -> Option<i64> {
    let mut parts = day.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let date: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&date) {
        return None;
    }
    Some(days_from_civil(year, month, date))
}

/// 0 is Sunday, 6 is Saturday.
fn weekday(days: i64) -> i64 {
    (days + 4).rem_euclid(7)
}

/// Howard Hinnant's `days_from_civil`: 1970-01-01 is day 0.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = (month + 9) % 12;
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Remove the day logs older than `keep_days`, counted from `today`. Names that
/// are not a day are left alone: the folder may hold other files.
pub fn prune_logs(dir: &Path, today: &str, keep_days: i64) -> Result<Vec<String>> {
    let Some(today) = parse_day(today) else {
        return Ok(Vec::new());
    };
    let mut removed = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(removed),
        Err(error) => return Err(error).with_context(|| format!("cannot read {}", dir.display())),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("log") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Some(day) = parse_day(stem) else {
            continue;
        };
        if today - day > keep_days {
            std::fs::remove_file(&path)
                .with_context(|| format!("cannot remove the old log {}", path.display()))?;
            removed.push(stem.to_string());
        }
    }
    removed.sort();
    Ok(removed)
}

/// Keep the newest `keep` dated folders under `root`, and remove the rest.
pub fn prune_backups(root: &Path, keep: usize) -> Result<Vec<String>> {
    let mut days: Vec<(i64, PathBuf, String)> = Vec::new();
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("cannot read {}", root.display())),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        let Some(day) = parse_day(&name) else {
            continue;
        };
        days.push((day, path, name));
    }
    days.sort();
    let mut removed = Vec::new();
    while days.len() > keep {
        let (_, path, name) = days.remove(0);
        std::fs::remove_dir_all(&path)
            .with_context(|| format!("cannot remove the old backup {}", path.display()))?;
        removed.push(name);
    }
    Ok(removed)
}

/// Does the embedding server answer its health route? A server that is asleep
/// is a normal night, not a failure.
pub fn embedding_up(url: &str) -> bool {
    let client = match reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()
    {
        Ok(client) => client,
        Err(_) => return false,
    };
    let health = format!("{}/health", url.trim_end_matches('/'));
    client
        .get(&health)
        .send()
        .map(|response| response.status().is_success())
        .unwrap_or(false)
}

/// What one step did, in one word for the summary line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Did {
    Ok,
    Skipped,
    Failed,
    NotRun,
}

impl Did {
    fn word(self) -> &'static str {
        match self {
            Did::Ok => "ok",
            Did::Skipped => "skipped",
            Did::Failed => "failed",
            Did::NotRun => "not run",
        }
    }
}

fn step_args(config: &Path, db: &Path, head: &[&str]) -> Vec<String> {
    let mut args: Vec<String> = head.iter().map(|arg| arg.to_string()).collect();
    args.push("--config".to_string());
    args.push(config.display().to_string());
    args.push("--db".to_string());
    args.push(db.display().to_string());
    args
}

/// Run one `gc` command, and put everything it printed in the log.
fn run_command(log: &mut Log, exe: &Path, args: &[String]) -> Result<bool> {
    log.line(
        crate::logs::Level::Info,
        &format!("$ gc {}", args.join(" ")),
    );
    let output = Command::new(exe)
        .args(args)
        .output()
        .with_context(|| format!("cannot start {}", exe.display()))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stdout.trim().is_empty() {
        log.block(stdout.trim_end());
    }
    if !stderr.trim().is_empty() {
        log.block(stderr.trim_end());
    }
    Ok(output.status.success())
}

/// `gc nightly`: the five steps, the weekly backup on a Sunday, the summary and
/// the log pruning.
pub fn run(options: &Options) -> Result<()> {
    let (today, _weekday) = today()?;
    let exe = std::env::current_exe().context("cannot find the gc binary that is running")?;
    let log_dir = log_dir()?;
    let mut log = if options.dry_run {
        Log::terminal()
    } else {
        Log::open(&log_dir, &today)?
    };

    // Its own stdout is `launchd.log`, and the model servers write two more
    // files in the same folder. All three are bounded before this run speaks.
    crate::logs::rotate_known();

    log.line(
        crate::logs::Level::Info,
        &format!("gouchen nightly {today}"),
    );
    log.line(
        crate::logs::Level::Info,
        &format!("config:    {}", options.config.display()),
    );
    log.line(
        crate::logs::Level::Info,
        &format!("database:  {}", options.db.display()),
    );
    log.line(
        crate::logs::Level::Info,
        &format!(
            "embedding: {} as `{}`",
            options.embedding_url, options.model
        ),
    );
    if options.dry_run {
        log.line(
            crate::logs::Level::Info,
            "dry run: nothing is written, no lock is taken, no log is kept",
        );
    }
    log.line(crate::logs::Level::Info, "");

    let _lock = if options.dry_run {
        None
    } else {
        Some(Lock::take(&options.db)?)
    };

    let started = Instant::now();
    let mut steps: Vec<(&'static str, Did)> = Vec::new();
    let mut stopped: Option<&'static str> = None;

    // 1. The feeds that are due.
    if options.dry_run {
        log.line(
            crate::logs::Level::Info,
            "$ gc rss poll (this command has no --dry-run, so it was not run)",
        );
        steps.push(("rss", Did::NotRun));
    } else {
        let ok = run_command(
            &mut log,
            &exe,
            &step_args(&options.config, &options.db, &["rss", "poll"]),
        )?;
        steps.push(("rss", if ok { Did::Ok } else { Did::Failed }));
        if !ok {
            stopped = Some("rss poll");
        }
    }

    // 2. The exports, and 3. the folders. Both stop the run themselves when
    // their shrink guard holds the deletions back.
    for (name, head) in [
        ("import", vec!["import"]),
        ("folder", vec!["folder", "index"]),
    ] {
        if stopped.is_some() {
            steps.push((name, Did::NotRun));
            continue;
        }
        let mut args = step_args(&options.config, &options.db, &head);
        if options.dry_run {
            args.push("--dry-run".to_string());
        }
        let ok = run_command(&mut log, &exe, &args)?;
        steps.push((name, if ok { Did::Ok } else { Did::Failed }));
        if !ok {
            stopped = Some(name);
        }
    }

    // 4. The queue. A server that is asleep is not a failure: the jobs keep
    // their place and the next run embeds them.
    if stopped.is_none() {
        if embedding_up(&options.embedding_url) {
            if options.dry_run {
                log.line(
                    crate::logs::Level::Info,
                    "$ gc jobs run (not run in a dry run)",
                );
                steps.push(("embed", Did::NotRun));
            } else {
                let mut args = step_args(&options.config, &options.db, &["jobs", "run"]);
                args.push("--base-url".to_string());
                args.push(options.embedding_url.clone());
                args.push("--model".to_string());
                args.push(options.model.clone());
                let ok = run_command(&mut log, &exe, &args)?;
                steps.push(("embed", if ok { Did::Ok } else { Did::Failed }));
                if !ok {
                    stopped = Some("jobs run");
                }
            }
        } else {
            log.line(
                crate::logs::Level::Warn,
                &format!(
                    "embedding server {} is not answering; embedding is skipped, and the queued \
                 jobs wait for the next run",
                    options.embedding_url
                ),
            );
            steps.push(("embed", Did::Skipped));
        }
    } else {
        steps.push(("embed", Did::NotRun));
    }

    // 5. The captures nothing claims.
    if stopped.is_none() {
        let mut args = vec!["blobs".to_string(), "gc".to_string()];
        args.push("--db".to_string());
        args.push(options.db.display().to_string());
        if options.dry_run {
            args.push("--dry-run".to_string());
        }
        let ok = run_command(&mut log, &exe, &args)?;
        steps.push(("blobs", if ok { Did::Ok } else { Did::Failed }));
        if !ok {
            stopped = Some("blobs gc");
        }
    } else {
        steps.push(("blobs", Did::NotRun));
    }

    // 6. On a Sunday, the backup follows the nightly work.
    let backup_day = is_backup_day(&today);
    if backup_day && stopped.is_none() {
        let root = options
            .db
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("backups");
        let to = root.join(&today);
        if options.dry_run {
            log.line(
                crate::logs::Level::Info,
                &format!(
                "$ gc backup --to {} (not run in a dry run; the three newest backups would stay)",
                to.display()
            ),
            );
            steps.push(("backup", Did::NotRun));
        } else {
            let mut args = vec!["backup".to_string()];
            args.push("--to".to_string());
            args.push(to.display().to_string());
            args.push("--db".to_string());
            args.push(options.db.display().to_string());
            let ok = run_command(&mut log, &exe, &args)?;
            if ok {
                match prune_backups(&root, KEEP_BACKUPS) {
                    Ok(removed) => {
                        for name in &removed {
                            log.line(
                                crate::logs::Level::Info,
                                &format!("backup: removed the old backup {name}"),
                            );
                        }
                        if removed.is_empty() {
                            log.line(
                                crate::logs::Level::Info,
                                &format!(
                                    "backup: kept the {} newest backups, nothing to remove",
                                    KEEP_BACKUPS
                                ),
                            );
                        }
                    }
                    Err(error) => log.line(
                        crate::logs::Level::Error,
                        &format!("backup: cannot prune: {error:#}"),
                    ),
                }
                steps.push(("backup", Did::Ok));
            } else {
                steps.push(("backup", Did::Failed));
                stopped = Some("backup");
            }
        }
    }

    let seconds = started.elapsed().as_secs_f64();
    let words: Vec<String> = steps
        .iter()
        .map(|(name, did)| format!("{name} {}", did.word()))
        .collect();
    let log_path = if options.dry_run {
        "none (dry run)".to_string()
    } else {
        log_dir.join(format!("{today}.log")).display().to_string()
    };
    let summary = format!(
        "summary {today}: {} | {:.1} s | log {log_path}",
        words.join(", "),
        seconds
    );
    // A run that stopped says so in the level too.
    let summary_level = if stopped.is_some() {
        crate::logs::Level::Error
    } else {
        crate::logs::Level::Info
    };
    log.line(summary_level, &summary);

    if !options.dry_run {
        match prune_logs(&log_dir, &today, KEEP_LOG_DAYS) {
            Ok(removed) if !removed.is_empty() => log.line(
                crate::logs::Level::Info,
                &format!(
                    "logs: removed {} day(s) older than {} days: {}",
                    removed.len(),
                    KEEP_LOG_DAYS,
                    removed.join(", ")
                ),
            ),
            Ok(_) => {}
            Err(error) => log.line(
                crate::logs::Level::Error,
                &format!("logs: cannot prune: {error:#}"),
            ),
        }
    }

    if let Some(name) = stopped {
        bail!(
            "nightly stopped at `{name}`. The index was not changed by that step beyond what \
             it printed. Read the log: {log_path}"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("gc-nightly-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sunday_is_the_backup_day_and_no_other_day_is() {
        assert!(is_backup_day("2026-12-13"), "2026-12-13 is a Sunday");
        assert!(!is_backup_day("2026-12-12"));
        assert!(!is_backup_day("2026-12-14"));
        assert!(!is_backup_day("not a day"));
    }

    #[test]
    fn day_names_round_trip_to_the_right_weekday() {
        assert_eq!(weekday(parse_day("1970-01-01").unwrap()), 4, "a Thursday");
        assert_eq!(weekday(parse_day("2026-12-13").unwrap()), 0, "a Sunday");
        assert!(parse_day("2026-13-01").is_none());
        assert!(parse_day("2026-12-01-01").is_none());
    }

    #[test]
    fn logs_older_than_a_fortnight_go_and_the_rest_stay() {
        let dir = temp_dir("logs");
        for name in [
            "2026-11-27.log",
            "2026-11-28.log",
            "2026-12-12.log",
            "notes.txt",
        ] {
            std::fs::write(dir.join(name), "x").unwrap();
        }
        let removed = prune_logs(&dir, "2026-12-12", KEEP_LOG_DAYS).unwrap();
        assert_eq!(removed, vec!["2026-11-27".to_string()]);
        assert!(!dir.join("2026-11-27.log").exists());
        assert!(dir.join("2026-11-28.log").exists(), "14 days still stays");
        assert!(dir.join("2026-12-12.log").exists());
        assert!(
            dir.join("notes.txt").exists(),
            "a file that is not a log stays"
        );
    }

    #[test]
    fn only_the_three_newest_backups_stay() {
        let root = temp_dir("backups");
        for name in ["2026-12-01", "2026-12-02", "2026-12-03", "2026-12-10"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        std::fs::create_dir_all(root.join("library")).unwrap();
        let removed = prune_backups(&root, KEEP_BACKUPS).unwrap();
        assert_eq!(removed, vec!["2026-12-01".to_string()]);
        assert!(!root.join("2026-12-01").exists());
        assert!(root.join("2026-12-02").exists());
        assert!(root.join("2026-12-10").exists());
        assert!(
            root.join("library").exists(),
            "a folder without a day stays"
        );
        assert!(prune_backups(&root, KEEP_BACKUPS).unwrap().is_empty());
    }

    #[test]
    fn a_closed_port_is_not_an_answering_server() {
        assert!(!embedding_up("http://127.0.0.1:1"));
    }

    #[test]
    fn a_lock_whose_process_is_gone_is_not_held() {
        assert!(!holder_alive("nothing here"));
        // The running test process is alive, so its own lock reads as held.
        assert!(holder_alive(&format!("pid {}\n", std::process::id())));
    }
}
