use sessy::{app, bookmarks, config, index, keep, live, preview, retention, screen, session, trash, ui};
use app::{App, AppAction, Focus, Scope, ViewMode};
use clap::{CommandFactory, Parser};
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(name = "sessy", version, about = "TUI session manager for Claude Code")]
struct Cli {
    /// Only sessions whose project name contains this (case-insensitive);
    /// searches across all projects
    #[arg(long)]
    project: Option<String>,

    /// Print the selected session ID to stdout instead of resuming it
    #[arg(long)]
    print: bool,

    /// Only show sessions from a recent time window (e.g. 1h, 7d, 2w, 1m)
    #[arg(long)]
    recent: Option<String>,

    /// Show sessions from all projects (default: the current project)
    #[arg(long, short)]
    all: bool,

    /// Read every session again, ignoring the cache
    #[arg(long)]
    rebuild_index: bool,

    /// Delete all sessions smaller than 15 KB and older than 2 days
    #[arg(long)]
    purge: bool,

    /// List the sessions as JSON, newest first, instead of opening sessy;
    /// `--all`, `--project` and `--recent` choose which
    #[arg(long, conflicts_with_all = ["print", "purge"])]
    json: bool,

    /// Print the completions script for a shell
    #[arg(long, value_name = "SHELL", exclusive = true)]
    completions: Option<clap_complete::Shell>,

    /// Mouse support: wheel scrolling, click to select, double-click to
    /// resume (also config `mouse = true`)
    #[arg(long)]
    mouse: bool,
}

fn main() -> io::Result<()> {
    let cli = Cli::parse();
    if let Some(shell) = cli.completions {
        let mut script = Vec::new();
        clap_complete::generate(shell, &mut Cli::command(), "sessy", &mut script);
        return write_out(&script);
    }

    // Validate flags before the (potentially slow) index build.
    let recent_secs = match cli.recent.as_deref() {
        Some(recent) => match index::parse_recent_filter(recent) {
            Some(secs) => Some(secs),
            None => {
                eprintln!(
                    "sessy: invalid --recent value '{}' (expected a number followed by h, d, w, or m — e.g. 1h, 7d, 2w, 1m)",
                    recent
                );
                std::process::exit(2);
            }
        },
        None => None,
    };

    let since = recent_secs.map(|secs| unix_now().saturating_sub(secs as i64));
    let project = cli.project.as_ref().map(|p| p.to_lowercase());
    let wanted = |s: &session::SessionMeta| {
        project.as_ref().is_none_or(|p| s.project.to_lowercase().contains(p))
            && since.is_none_or(|t| s.timestamp >= t)
    };

    let pins_moved = bookmarks::move_from_cache();
    let index = index::Index::default();
    // Purge: delete tiny old sessions. Runs after the CLI filters so
    // `--project X --purge` only touches that project's sessions.
    if cli.purge {
        if let Err(e) = pins_moved {
            eprintln!("sessy: not purging, as pinned sessions could be deleted: {}", e);
            std::process::exit(1);
        }
        let mut sessions = read_index(&index, cli.rebuild_index);
        sessions.retain(&wanted);
        return run_purge(&sessions, &index);
    }

    let pins_file = bookmarks::bookmarks_path();
    let (pins, pins_problem) = bookmarks::load(&pins_file);
    // Pinned sessions Claude Code has deleted come back before the index
    // looks. Only when it's certain what is pinned: a damaged file that was
    // set aside, now or at an earlier start, may name more.
    let retention = retention::Retention::load();
    let keep = keep::Keep::for_claude(&retention);
    let pins_sure = bookmarks::load_strict(&pins_file);
    let pins_known = pins_moved.is_ok() && pins_sure.is_ok();
    let pins_problem = pins_problem.or(pins_sure.err().map(|e| format!("Pinned sessions aren't put back: {}", e)));
    let gone = if pins_known { keep.start(&pins, &retention) } else { Default::default() };
    let mut told = Vec::new();
    let count = |n: usize| if n == 1 { "a pinned session".to_string() } else { format!("{} pinned sessions", n) };
    if gone.back > 0 {
        told.push(format!("Claude Code had deleted {}: put back", count(gone.back)));
    }
    if let Some(e) = &gone.failed {
        told.push(format!("A pinned session Claude Code has deleted can't be put back: {}", e));
    }
    if gone.let_go > 0 {
        told.push(format!(
            "Claude Code had deleted {}. Your organization's settings say how long they're kept, so sessy's own went to its trash for {} days",
            count(gone.let_go),
            trash::KEEP_DAYS
        ));
    }

    if gone.held > 0 {
        told.push(format!(
            "Claude Code had deleted {}: not put back, as your organization's settings may have a rule for it and sessy can't tell. Kept in {}",
            count(gone.held),
            keep.root().display()
        ));
    }

    if cli.json {
        let asked = (!gone.unsure.is_empty())
            .then(|| format!("{} deleted, not by sessy: start it to say what to do", count(gone.unsure.len())));
        let problems = pins_moved.err().into_iter().chain(pins_problem).chain(told).chain(asked);
        problems.for_each(|p| eprintln!("sessy: {}", p));
        let mut sessions = read_index(&index, cli.rebuild_index);
        sessions.retain(&wanted);
        let mut app = App::new(sessions, false, pins, Default::default());
        app.keep = Some(keep);
        app.scope_root = std::env::current_dir().ok().map(|cwd| project_root(&cwd));
        if cli.all || cli.project.is_some() {
            app.scope = Scope::All;
        }
        app.live = live::scan(&live::sessions_dir());
        return write_out(json_list(&app, &retention).as_bytes());
    }

    // List what the last run knew right away; what's new since is read in
    // the background and the list follows (`follow_index`). Most starts are
    // done with that before anyone would notice, so give them the chance.
    let upgraded = index.is_from_an_older_version();
    let cached = if cli.rebuild_index { None } else { index.cached() };
    let had_cache = cached.is_some();
    let mut indexer = index::Indexer::start(index.clone(), cli.rebuild_index);
    let first = indexer.wait(Duration::from_millis(100)).or(cached);
    let (mut sessions, tc, index_error) =
        first.map(|u| (u.sessions, u.text, u.error)).unwrap_or_default();
    sessions.retain(&wanted);

    // Run TUI
    let (cfg, cfg_warning) = config::load();
    let mut app = App::new(sessions, cli.print, pins, tc);
    app.bookmarks_file = Some(pins_file);
    app.trash_dir = Some(trash::trash_dir());
    app.keep = Some(keep);
    app.ask_about(gone.unsure);
    app.retention = Some(retention);
    app.claude_dir = Some(index::claude_config_dir());
    trash::prune();
    app.live_dir = Some(live::sessions_dir());
    app.enable_as_written();
    app.refresh_live();
    app.density = cfg.density();
    app.mouse = cli.mouse || cfg.mouse;
    app.scope_root = std::env::current_dir().ok().map(|cwd| project_root(&cwd));
    // `--project` names the project explicitly; restricting it further to
    // the launch directory would usually leave nothing.
    app.scope = if cli.all || cli.project.is_some() || cfg.scope_is_all() {
        Scope::All
    } else {
        Scope::Current
    };
    let flag = |name: &str, value: &Option<String>| value.as_ref().map(|v| format!("{} {}", name, v));
    let only = [flag("--project", &cli.project), flag("--recent", &cli.recent)];
    app.only = only.into_iter().flatten().collect::<Vec<_>>().join(" ");
    app.sort_mode = cfg.sort_mode();
    app.show_tools = cfg.show_tool_activity;
    app.enter_yolo = cfg.enter_is_yolo();
    app.show_headless = cfg.shows_headless();
    app.indexing = indexer.running().then(|| indexer.progress.percent());
    app.rebuild_view(); // apply scope filter + bookmark floating on initial load
    // (Without a cache, what's there so far says little.)
    if had_cache || !indexer.running() {
        app.widen_scope_if_empty();
    }
    let warnings: Vec<String> = pins_moved
        .err()
        .into_iter()
        .chain(pins_problem)
        .chain(index_error.map(|e| index_error_status(&e)))
        .chain(cfg_warning)
        .chain(told)
        .collect();
    if !warnings.is_empty() {
        app.notice = Some(warnings.join(" · "));
    } else if upgraded && !cfg.enter_is_set {
        app.set_status(
            "New: Enter resumes with normal permissions, L skips them (config: enter = \"yolo\")".to_string(),
        );
    }
    if !indexer.running() {
        index_is_read(&mut app);
    }
    let mut feed = IndexFeed { index, indexer, waiting: None, since: Instant::now(), wanted: &wanted };

    discard_type_ahead();

    // In --print mode stdout is typically captured by a command substitution
    // (`claude --resume $(sessy --print)`), so the TUI must render on stderr,
    // keeping stdout clean for the selected session ID.
    let screen = screen::Screen { on_stderr: cli.print, mouse: app.mouse };
    let signals = screen::Signals::watch();
    let mut terminal = match screen.open() {
        Ok(terminal) => terminal,
        Err(e) => {
            eprintln!("sessy: {}", e);
            std::process::exit(1);
        }
    };
    let result = run_event_loop(&mut terminal, &mut app, &mut feed, &screen, &signals);
    screen.leave();
    // Closed while still reading: keep what's read for next time.
    if feed.indexer.running() {
        feed.indexer.stop(Duration::from_millis(500));
    }
    if let Some(done) = app.finish_keeping(Duration::from_secs(2)) {
        eprintln!("sessy: {}", done);
    }
    if let Some(signal) = signals.end() {
        screen::Signals::die(signal);
    }
    result?;

    // Handle post-TUI actions
    let code = handle_post_tui_action(&app);
    std::process::exit(code);
}

/// Print `bytes`; whoever reads them may stop early (`| head`).
fn write_out(bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut out = io::stdout().lock();
    match out.write_all(bytes).and_then(|()| out.flush()) {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        done => done,
    }
}

/// The sessions in scope as a JSON array, one a line. Fields are only ever
/// added: scripts read this.
fn json_list(app: &App, retention: &retention::Retention) -> String {
    let now = unix_now();
    let date = |secs: i64| jiff::Timestamp::from_second(secs).ok().map(|t| t.to_string());
    let some = |s: &str| (!s.is_empty()).then(|| s.to_string());
    let rows: Vec<String> = app
        .sessions
        .iter()
        .filter(|s| app.in_scope(s))
        .map(|s| {
            let live = app.live.get(&s.id);
            let pinned = app.bookmarks.contains(&s.id);
            let kept = app.is_kept(s);
            serde_json::json!({
                "id": s.id,
                "project": some(&s.project),
                "cwd": some(&s.cwd),
                "branch": some(&s.branch),
                "name": some(&s.name),
                "first_message": some(&s.title),
                "last_message": some(&s.last_message),
                "last_active": date(s.timestamp),
                "duration_secs": s.duration_secs,
                "messages": s.message_count,
                "size": s.file_size,
                "cost_usd": (s.cost > 0.0).then_some(s.cost),
                "pinned": pinned,
                "headless": s.headless,
                "open": live.is_some(),
                "busy": live.is_some_and(|l| l.busy),
                "deleted_in_days": retention.days_left(s, now).filter(|_| !kept),
                "tickets": s.tickets,
                "pull_requests": s.prs.iter().map(|pr| &pr.url).collect::<Vec<_>>(),
                "changed_files": s.changed_files,
                "claude_version": some(&s.cc_version),
                "transcript": s.file_path,
            })
            .to_string()
        })
        .collect();
    if rows.is_empty() { "[]\n".to_string() } else { format!("[\n{}\n]\n", rows.join(",\n")) }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// What the background index finds, on its way to the list.
struct IndexFeed<'a> {
    index: index::Index,
    indexer: index::Indexer,
    /// Came in while the list couldn't change.
    waiting: Option<index::Update>,
    since: Instant,
    /// The command line's `--project` and `--recent`.
    wanted: &'a dyn Fn(&session::SessionMeta) -> bool,
}

impl IndexFeed<'_> {
    /// Bring the list up to date with the index. Returns whether to redraw.
    fn follow(&mut self, app: &mut App) -> bool {
        let mut dirty = false;
        if app.reread && !self.indexer.running() {
            app.reread = false;
            self.indexer = index::Indexer::start(self.index.clone(), false);
        }
        if let Some(update) = self.indexer.poll() {
            if update.error.is_some() {
                // The text shown until now was never saved, so another
                // instance may write over it, open prompt here or not.
                app.text_cache = Default::default();
            }
            self.waiting = Some(update);
        }
        let (kept_all, note) = app.kept_all();
        dirty |= kept_all;
        if let Some(note) = note {
            app.notice = Some(app.notice.take().map_or(note.clone(), |notice| format!("{}. {}", notice, note)));
        }
        if app.announce && !app.is_keeping() {
            app.announce = false;
            let quiet = app.status_message.is_none() && app.notice.is_none();
            if quiet && !retention::said_today() && app.announce_ending() {
                retention::say_no_more_today();
                dirty = true;
            }
        }
        let indexing = self.indexer.running().then(|| self.indexer.progress.percent());
        if indexing != app.indexing {
            app.indexing = indexing;
            dirty = true;
        }
        // Not under an open prompt, nor while a search is about to run.
        if app.view_frozen() || app.search_dirty {
            return dirty;
        }
        let Some(mut update) = self.waiting.take() else {
            return dirty;
        };
        // By now someone is reading: the selection stays where it is.
        app.touched |= self.since.elapsed() > Duration::from_secs(1);
        update.sessions.retain(self.wanted);
        app.replace_sessions(update.sessions, update.text);
        app.undo_widening();
        if update.finished {
            app.widen_scope_if_empty();
            index_is_read(app);
        }
        if let Some(e) = update.error {
            app.set_status(index_error_status(&e));
        }
        preview::request_preview(app);
        true
    }
}

/// The list is complete: keep the pinned ones, and once a day say how many
/// Claude Code is about to delete.
fn index_is_read(app: &mut App) {
    app.keep_pinned();
    app.announce = true;
}

fn index_error_status(e: &str) -> String {
    format!("Can't write the search index, so only titles are searched: {}", e)
}

/// Bring the index up to date and wait for it, with a progress line on
/// stderr when it takes more than a moment.
fn read_index(index: &index::Index, rebuild: bool) -> Vec<session::SessionMeta> {
    use std::io::{IsTerminal, Write};
    use std::sync::atomic::Ordering;

    let mut indexer = index::Indexer::start(index.clone(), rebuild);
    let mut sessions = Vec::new();
    let mut shown = false;
    loop {
        if let Some(update) = indexer.wait(Duration::from_millis(500)) {
            sessions = update.sessions;
            if let Some(e) = update.error {
                eprintln!("sessy: can't write the search index: {}", e);
            }
        }
        if !indexer.running() {
            break;
        }
        if io::stderr().is_terminal() {
            let progress = &indexer.progress;
            if progress.waiting.load(Ordering::Relaxed) {
                eprint!("\r\x1b[2Ksessy: waiting for another sessy to finish reading");
            } else {
                eprint!("\r\x1b[2Ksessy: reading sessions ({}%)", progress.percent());
            }
            let _ = io::stderr().flush();
            shown = true;
        }
    }
    if shown {
        eprint!("\r\x1b[2K");
        let _ = io::stderr().flush();
    }
    sessions
}

/// The directory `Scope::Current` covers: the enclosing git checkout, so
/// launching from `repo/src` still finds sessions started at `repo/`.
/// Outside a repo (or when the nearest `.git` is the home directory itself,
/// e.g. a dotfiles repo) it's the launch directory.
fn project_root(cwd: &Path) -> PathBuf {
    let home = dirs::home_dir();
    for dir in cwd.ancestors() {
        if home.as_deref() == Some(dir) {
            break;
        }
        if dir.join(".git").exists() {
            return dir.to_path_buf();
        }
    }
    cwd.to_path_buf()
}

/// Drop keys typed before the TUI is up (say, while the index builds):
/// otherwise a search typed early arrives as list commands, and the `r` of
/// "release" opens a rename, an `l` resumes a session.
fn discard_type_ahead() {
    #[cfg(unix)]
    if let Ok(tty) = std::fs::File::open("/dev/tty") {
        use std::os::fd::AsRawFd;
        // SAFETY: a plain ioctl on a descriptor we own for this call.
        unsafe {
            libc::tcflush(tty.as_raw_fd(), libc::TCIFLUSH);
        }
    }
}

/// `--purge` deletes sessions smaller than this, subagents and tool output
/// included.
const PURGE_SIZE: u64 = 15 * 1024;

/// A session `--purge` may delete: under `PURGE_SIZE` with its companion
/// folder (subagent transcripts, tool output), last active over two days
/// ago, and neither pinned (an explicit "keep this") nor open in a running
/// Claude Code.
fn purgeable(
    s: &session::SessionMeta,
    pins: &std::collections::HashSet<String>,
    open: &std::collections::HashMap<String, live::LiveSession>,
    now: i64,
) -> bool {
    s.file_size < PURGE_SIZE
        && s.timestamp < now - 2 * 86400
        && !pins.contains(&s.id)
        && !open.contains_key(&s.id)
        && s.file_size + dir_size(&s.file_path.with_extension("")) < PURGE_SIZE
}

/// Bytes in the files under `dir` (0 when there's none); links not followed.
fn dir_size(dir: &std::path::Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter_map(|e| Some((e.path(), std::fs::symlink_metadata(e.path()).ok()?)))
        .map(|(path, meta)| if meta.is_dir() { dir_size(&path) } else { meta.len() })
        .sum()
}

/// The pins, for `--purge`: exits rather than take a pins file it can't
/// read for "nothing pinned".
fn purge_pins() -> std::collections::HashSet<String> {
    bookmarks::load_strict(&bookmarks::bookmarks_path()).unwrap_or_else(|e| {
        eprintln!(
            "sessy: not purging, as pinned sessions could be deleted: {}",
            e
        );
        std::process::exit(1);
    })
}

/// Text from a transcript, for printing: a directory can be named anything,
/// escape codes for the terminal included.
fn printable(s: &str) -> String {
    sessy::parser::sanitize_line(s)
}

fn run_purge(sessions: &[session::SessionMeta], index: &index::Index) -> io::Result<()> {
    let now = unix_now();
    let pins = purge_pins();
    let open = live::scan(&live::sessions_dir());
    let to_purge: Vec<&session::SessionMeta> = sessions
        .iter()
        .filter(|s| purgeable(s, &pins, &open, now))
        .collect();

    if to_purge.is_empty() {
        println!("Nothing to purge.");
        return Ok(());
    }

    // Which projects they're in, most first, so a purge run from inside one
    // repo doesn't surprise anyone.
    let mut per_project: Vec<(&str, usize)> = Vec::new();
    for s in &to_purge {
        match per_project.iter_mut().find(|(p, _)| *p == s.project) {
            Some((_, n)) => *n += 1,
            None => per_project.push((&s.project, 1)),
        }
    }
    per_project.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let projects: Vec<String> = per_project
        .iter()
        .map(|(p, n)| format!("{} in {}", n, if p.is_empty() { "(no project)".into() } else { printable(p) }))
        .collect();
    if cfg!(windows) {
        println!("Close Claude Code first: on Windows sessy can't tell which sessions are open.");
    }
    // The list hides these, so say they're among them.
    let headless = match to_purge.iter().filter(|s| s.headless).count() {
        0 => String::new(),
        n => format!("; {} of them headless runs (claude -p, SDK)", n),
    };
    println!(
        "Found {} sessions < 15 KB and older than 2 days ({}{}). Delete all permanently? [y/N]",
        to_purge.len(),
        projects.join(", "),
        headless
    );
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    if answer.trim().eq_ignore_ascii_case("y") {
        // The question may have waited a while: sessions opened, pinned or
        // written to since are kept.
        let pins = purge_pins();
        let open = live::scan(&live::sessions_dir());
        let mut deleted = 0;
        let mut kept = 0;
        for s in &to_purge {
            let unchanged = std::fs::metadata(&s.file_path).is_ok_and(|m| m.len() == s.file_size);
            if !unchanged || !purgeable(s, &pins, &open, now) {
                kept += 1;
                continue;
            }
            if std::fs::remove_file(&s.file_path).is_ok() {
                let companion = s.file_path.with_extension("");
                if companion.is_dir() {
                    std::fs::remove_dir_all(&companion).ok();
                }
                if !s.has_copy() {
                    trash::remove_traces(&index::claude_config_dir(), &s.id, None);
                }
                deleted += 1;
            }
        }
        // What they said goes from the search index too.
        read_index(index, false);
        if kept > 0 {
            println!("Purged {} sessions; kept {} opened, pinned or written to meanwhile.", deleted, kept);
        } else {
            println!("Purged {} sessions.", deleted);
        }
    } else {
        println!("Aborted.");
    }
    Ok(())
}

/// Run the action chosen in the TUI. Returns the process exit code: claude's
/// own when resuming, 1 when `--print` ends without a selection (so
/// `id=$(sessy --print) && claude --resume "$id"` stops cleanly).
fn handle_post_tui_action(app: &App) -> i32 {
    let resolve = |idx: usize| app.sessions.get(idx);

    match app.action {
        AppAction::Launch(idx) | AppAction::LaunchDangerously(idx) | AppAction::Fork(idx) => {
            let Some(session) = resolve(idx) else {
                return 1;
            };
            // (Pinned, and deleted by Claude Code while sessy was open.)
            if let Some(keep) = &app.keep {
                let _ = keep.bring_back(&session.file_path);
            }
            if !session.cwd.is_empty() {
                let cwd_path = Path::new(&session.cwd);
                if cwd_path.is_dir() {
                    std::env::set_current_dir(cwd_path).ok();
                } else {
                    eprintln!(
                        "sessy: {} no longer exists; resuming from the current directory",
                        printable(&session.cwd)
                    );
                }
            }
            let mut cmd = std::process::Command::new("claude");
            cmd.arg("--resume").arg(session.resume_as());
            let yolo = match app.action {
                AppAction::LaunchDangerously(_) => true,
                // A fork follows what Enter does.
                AppAction::Fork(_) => {
                    cmd.arg("--fork-session");
                    app.enter_yolo
                }
                _ => false,
            };
            if yolo {
                cmd.arg("--dangerously-skip-permissions");
            }
            // Become claude: nothing of sessy's (its caches, threads) stays
            // in memory while the session runs, and claude's exit status,
            // a signal's included, is what the shell sees.
            #[cfg(unix)]
            let error = {
                use std::os::unix::process::CommandExt;
                cmd.exec()
            };
            #[cfg(not(unix))]
            let error = match cmd.status() {
                Ok(status) => return status.code().unwrap_or(1),
                Err(e) => e,
            };
            eprintln!(
                "sessy: couldn't run `claude` ({}). Is Claude Code installed and on your PATH?",
                error
            );
            127
        }
        AppAction::Print(idx) => match resolve(idx) {
            Some(session) => {
                println!("{}", session.id);
                0
            }
            None => 1,
        },
        _ if app.print_mode => 1,
        _ => 0,
    }
}

fn run_event_loop(
    terminal: &mut screen::Terminal,
    app: &mut App,
    feed: &mut IndexFeed,
    screen: &screen::Screen,
    signals: &screen::Signals,
) -> io::Result<()> {
    preview::request_preview(app);

    let mut dirty = true;
    let mut last_draw = Instant::now();
    let mut last_live_scan = Instant::now();
    let mut last_follow = Instant::now();
    loop {
        if signals.end().is_some() {
            break;
        }
        if std::mem::take(&mut app.suspend) {
            signals.stop_soon();
        }
        dirty |= signals.stop_if_asked(screen, terminal)?;
        dirty |= feed.follow(app);
        // Sessions opening and closing elsewhere; a handful of tiny files.
        if last_live_scan.elapsed() >= Duration::from_secs(2) {
            last_live_scan = Instant::now();
            if app.refresh_live() {
                app.live_stale = true;
                dirty = true;
            }
        }
        // The session shown, if it's in use elsewhere, as it grows.
        if last_follow.elapsed() >= Duration::from_secs(1) {
            last_follow = Instant::now();
            preview::follow_growth(app);
        }
        // `is:open` follows, once no prompt is aimed at the selection.
        if app.live_stale && !app.view_frozen() {
            app.live_changed();
            preview::request_preview(app);
            dirty = true;
        }

        // Redraw on change, plus a tick while something changes on its own
        // (the loading indicator, a status message expiring) and a slow one
        // otherwise (dates): a redraw re-wraps the messages on screen, which
        // costs real CPU for a huge one.
        let animating = app.preview_loading
            || app.status_message.as_ref().is_some_and(|(_, when)| when.elapsed() < Duration::from_secs(4));
        let tick = Duration::from_millis(if animating { 250 } else { 5000 });
        if dirty || last_draw.elapsed() >= tick {
            terminal.draw(|frame| ui::draw(frame, app))?;
            last_draw = Instant::now();
            dirty = false;
        }

        if event::poll(Duration::from_millis(50))? {
            // Drain everything already queued (fast typing, key repeat) before
            // searching and redrawing once.
            let mut burst = Vec::new();
            loop {
                burst.push(event::read()?);
                if burst.len() >= 4096 || !event::poll(Duration::ZERO)? {
                    break;
                }
            }
            dirty |= handle_burst(app, burst);
            if app.search_dirty {
                app.apply_search();
                preview::request_preview(app);
            }
        }

        if preview::check_preview_updates(app) {
            dirty = true;
        }
        if app.apply_as_written() {
            dirty = true;
        }

        if app.action != AppAction::None {
            break;
        }
    }

    Ok(())
}

/// Handle a burst of events read at once. Returns whether to redraw.
fn handle_burst(app: &mut App, burst: Vec<Event>) -> bool {
    let mut dirty = false;
    app.touched |= burst.iter().any(|e| matches!(e, Event::Key(_) | Event::Paste(_) | Event::Mouse(_)));
    let mut events = burst.into_iter().peekable();
    while let Some(event) = events.next() {
        // In the list or preview, text the terminal typed out (see
        // `coalesce_typed_pastes`) arrives as a paste. In an input, keys are
        // text anyway and stay keys: fast typing works as typed.
        let run = if matches!(app.focus, Focus::List | Focus::Preview) && starts_typed_run(&event) {
            let mut run = vec![event];
            while let Some(next) = events.next_if(|e| typed_char(e).is_some() || is_release(e)) {
                run.push(next);
            }
            coalesce_typed_pastes(run)
        } else {
            vec![event]
        };
        for event in run {
            // Pointer motion arrives at mouse speed and changes nothing.
            let moved = matches!(
                &event,
                Event::Mouse(m) if matches!(m.kind, MouseEventKind::Moved)
            );
            match event {
                Event::Key(key) if key.kind != KeyEventKind::Release => handle_key(app, key),
                Event::Paste(text) => handle_paste(app, &text),
                Event::Mouse(m) if app.mouse => handle_mouse(app, m),
                _ => {}
            }
            dirty |= !moved;
            if app.action != AppAction::None {
                return dirty;
            }
        }
    }
    dirty
}

/// A plain key press that's text: a char, Enter (`\n`) or Tab (`\t`).
fn typed_char(e: &Event) -> Option<char> {
    match e {
        Event::Key(k)
            if k.kind != KeyEventKind::Release
                && !k.modifiers.intersects(
                    KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                ) =>
        {
            match k.code {
                KeyCode::Char(c) => Some(c),
                KeyCode::Enter => Some('\n'),
                KeyCode::Tab => Some('\t'),
                _ => None,
            }
        }
        _ => None,
    }
}

fn is_release(e: &Event) -> bool {
    matches!(e, Event::Key(k) if k.kind == KeyEventKind::Release)
}

/// A key that can start typed-out text: a char other than `/` (which
/// opens the search).
fn starts_typed_run(e: &Event) -> bool {
    typed_char(e).is_some_and(|c| !matches!(c, '\n' | '\t' | '/'))
}

/// Text that arrives as keystrokes, all at once: a paste from a terminal
/// that types it out (Windows Terminal's Ctrl+V, no bracketed paste). Read
/// as keys, its letters run list commands: "nobody" pins (`b`) and deletes
/// (`d`, `y`), "ok⏎" resumes. A run of at least `MIN` plain chars in one
/// burst becomes one paste (Enters and Tabs inside it are text), and so does
/// a shorter one that ends in Enter. Not: a key held down (one char
/// repeated), movement keys queued while the UI was busy, a leading `/`
/// (opening the search). A trailing Enter stays a key, landing in the
/// search box the paste opens.
fn coalesce_typed_pastes(events: Vec<Event>) -> Vec<Event> {
    const MIN: usize = 4;
    let typed = typed_char;
    let release = is_release;
    let mut out = Vec::with_capacity(events.len());
    let mut events = events.into_iter().peekable();
    while let Some(event) = events.next() {
        if !starts_typed_run(&event) {
            out.push(event);
            continue;
        }
        let Some(first) = typed(&event) else {
            out.push(event);
            continue;
        };
        let mut run = vec![event];
        let mut text = String::from(first);
        while let Some(next) = events.next_if(|e| release(e) || typed(e).is_some()) {
            if let Some(c) = typed(&next) {
                text.push(c);
                run.push(next);
            }
        }
        // A trailing Enter is a key (say, a query typed fast, then Enter).
        let enter = if text.ends_with('\n') {
            text.pop();
            run.pop()
        } else {
            None
        };
        let chars: Vec<char> = text.chars().collect();
        let held_down = chars.iter().all(|&c| c == chars[0]);
        let moving = chars.iter().all(|&c| "jkgGnN[] \t".contains(latin_key(c)));
        let long_enough = chars.len() >= MIN || (enter.is_some() && chars.len() >= 2);
        if long_enough && !held_down && !moving {
            out.push(Event::Paste(text));
        } else {
            out.extend(run);
        }
        out.extend(enter);
    }
    out
}

/// The key that's in the same place on a US keyboard, for the letters of a
/// Greek or Russian one: commands are bound to keys, and `δ` is on `d`.
fn latin_key(c: char) -> char {
    const LAYOUTS: [(&str, &str); 2] = [
        ("ςερτυθιοπασδφγηξκλζχψωβνμ", "wertyuiopasdfghjklzxcvbnm"),
        ("йцукенгшщзхъфывапролдячсмить", "qwertyuiop[]asdfghjklzxcvbnm"),
    ];
    let lower = c.to_lowercase().next().unwrap_or(c);
    if lower.is_ascii() {
        return c;
    }
    let at = |(theirs, latin): &(&str, &str)| latin.chars().nth(theirs.chars().position(|t| t == lower)?);
    match LAYOUTS.iter().find_map(at) {
        Some(latin) if c != lower => latin.to_ascii_uppercase(),
        Some(latin) => latin,
        None => c,
    }
}

/// `key` as a command: what a Greek or Russian layout types is taken for the
/// key it's on. Text for an input stays as typed.
fn command_key(app: &App, mut key: KeyEvent) -> KeyEvent {
    let asking = app.asking() || app.show_help;
    let typing = !asking && matches!(app.focus, Focus::Search | Focus::PreviewSearch | Focus::Rename);
    if let KeyCode::Char(c) = key.code
        && (!typing || has_command_modifier(&key))
    {
        key.code = KeyCode::Char(latin_key(c));
    }
    key
}

/// `y`, and not Ctrl+Y or Alt+Y: the answer to a prompt.
fn is_yes(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('y' | 'Y')) && !has_command_modifier(key)
}

fn handle_key(app: &mut App, key: KeyEvent) {
    let key = command_key(app, key);
    // It's been read by now, unless a prompt was in its place.
    if !app.asking() {
        app.notice = None;
    }
    // Ctrl+C quits from anywhere, as in every other terminal program.
    if key.code == KeyCode::Char('z') && key.modifiers == KeyModifiers::CONTROL {
        // (A shell waiting for `$(sessy --print)` would wait forever.)
        app.suspend = !app.print_mode;
        return;
    }
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        app.action = AppAction::Quit;
        return;
    }

    // Delete confirmation: only an explicit `y`, once the prompt is on
    // screen, deletes.
    if app.confirm_delete {
        if is_yes(&key) {
            app.confirm_delete_prompt();
            preview::request_preview(app);
        } else {
            app.confirm_delete = false;
            app.prompt_target = None;
        }
        return;
    }

    // Resuming a session that's open elsewhere: only `y` goes ahead.
    if app.confirm_resume.is_some() {
        if is_yes(&key) {
            app.confirm_resume_prompt();
        } else {
            app.confirm_resume = None;
        }
        return;
    }

    // Pinned sessions that are gone: put back, let go, or ask another time.
    if !app.ask_gone.is_empty() {
        use app::GoneAnswer::{LetGo, PutAllBack, PutBack};
        app.settle_gone(match key.code {
            _ if has_command_modifier(&key) => None,
            KeyCode::Char('y' | 'Y') => Some(PutBack),
            KeyCode::Char('a' | 'A') if app.ask_gone.len() > 1 => Some(PutAllBack),
            KeyCode::Char('n' | 'N') => Some(LetGo),
            _ => None,
        });
        return;
    }

    // The help overlay scrolls with the movement keys; anything else closes it.
    if app.show_help {
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => app.help_scroll += 1,
            KeyCode::Up | KeyCode::Char('k') => app.help_scroll = app.help_scroll.saturating_sub(1),
            KeyCode::PageDown | KeyCode::Char(' ') => app.help_scroll += 10,
            KeyCode::PageUp => app.help_scroll = app.help_scroll.saturating_sub(10),
            _ => app.show_help = false,
        }
        return;
    }

    // Terminals that don't paste on Ctrl+V (most Linux ones, Windows consoles
    // with the binding off) send the key through; read the clipboard instead.
    if is_paste_key(&key) {
        match sessy::clipboard::paste() {
            Ok(text) if !text.trim().is_empty() => handle_paste(app, &text),
            Ok(_) => app.set_status("Clipboard is empty".to_string()),
            Err(e) => app.set_status(format!("Paste failed: {}", e)),
        }
        return;
    }

    // Typed a query and left the input within one burst of keys: the view
    // must be current before any list action reads the selection.
    if app.search_dirty && app.focus != Focus::Search {
        app.apply_search();
        preview::request_preview(app);
    }

    match app.focus {
        Focus::Search => handle_search_key(app, key),
        Focus::PreviewSearch => handle_preview_search_key(app, key),
        Focus::Rename => handle_rename_key(app, key),
        Focus::Preview => handle_preview_key(app, key),
        Focus::List => handle_list_key(app, key),
    }
}

fn contains(area: ratatui::layout::Rect, column: u16, row: u16) -> bool {
    area.contains(ratatui::layout::Position::new(column, row))
}

/// Mouse (when enabled): the wheel moves through the list or scrolls the
/// pane under the pointer; a click selects a session, focuses a pane or
/// picks a timeline day; a double-click resumes (or lists the day).
fn handle_mouse(app: &mut App, m: MouseEvent) {
    let (x, y) = (m.column, m.row);
    let down = matches!(m.kind, MouseEventKind::Down(MouseButton::Left));
    let wheel = match m.kind {
        MouseEventKind::ScrollDown => Some(true),
        MouseEventKind::ScrollUp => Some(false),
        _ => None,
    };
    if !down && wheel.is_none() {
        return;
    }

    // Open prompts: a click cancels, like any key but `y`.
    if app.asking() {
        if down {
            app.confirm_delete = false;
            app.confirm_resume = None;
            app.settle_gone(None);
        }
        return;
    }
    if app.show_help {
        match wheel {
            Some(true) => app.help_scroll += 3,
            Some(false) => app.help_scroll = app.help_scroll.saturating_sub(3),
            None => app.show_help = false,
        }
        return;
    }
    if matches!(app.focus, Focus::Rename | Focus::PreviewSearch) {
        return;
    }
    if app.search_dirty {
        app.apply_search();
        preview::request_preview(app);
        // The list just changed under the pointer: the last frame's rows no
        // longer say which session is where.
        if down {
            return;
        }
    }

    if let Some(forward) = wheel {
        if contains(app.preview_area, x, y) {
            if forward {
                app.scroll_preview_down();
            } else {
                app.scroll_preview_up();
            }
        } else if app.view_mode == ViewMode::Timeline {
            app.timeline_move(if forward { 1 } else { -1 });
        } else if contains(app.list_area, x, y) {
            // No wrap-around: momentum scrolling stops at the ends.
            app.scroll_list(forward);
            preview::request_preview(app);
        }
        return;
    }

    // A left click.
    if contains(app.search_area, x, y) {
        app.view_mode = ViewMode::Normal;
        app.focus = Focus::Search;
        return;
    }
    if contains(app.preview_area, x, y) {
        app.focus = Focus::Preview;
        return;
    }
    if let Some(&(_, _, day)) = app
        .timeline_cells
        .iter()
        .find(|&&(cx, cy, _)| cy == y && (cx == x || cx + 1 == x))
    {
        let again = app.timeline_day == Some(day)
            && app.last_click.is_some_and(|(t, _)| t.elapsed() < DOUBLE_CLICK);
        app.timeline_day = Some(day);
        app.last_click = Some((Instant::now(), usize::MAX));
        if again {
            app.last_click = None;
            app.pick_timeline_day();
            preview::request_preview(app);
        }
        return;
    }
    if let Some(&(_, real)) = app.list_rows.iter().find(|&&(ry, _)| ry == y) {
        if !contains(app.list_area, x, y) {
            return;
        }
        // The session drawn there, wherever it is now: a key in the same
        // burst may have reordered the list (a pin, a sort).
        let Some(visual) = app.filtered_indices.iter().position(|&r| r == real) else {
            return;
        };
        app.focus = Focus::List;
        let again = app
            .last_click
            .is_some_and(|(t, r)| r == real && t.elapsed() < DOUBLE_CLICK);
        if visual != app.selected {
            app.selected = visual;
            app.preview_scroll = 0;
            preview::request_preview(app);
        }
        if again {
            app.last_click = None;
            pick_selected(app, KeyCode::Enter);
        } else {
            app.last_click = Some((Instant::now(), real));
        }
    } else if contains(app.list_area, x, y) {
        app.focus = Focus::List;
    }
}

const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// Ctrl+V, or ⌘V when the terminal forwards it as a key.
fn is_paste_key(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V'))
        && key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER)
        && !key.modifiers.contains(KeyModifiers::ALT)
}

fn handle_paste(app: &mut App, text: &str) {
    // An open prompt takes the paste as its next input, like any key: it
    // isn't `y`, so a pending delete is cancelled.
    if app.asking() || app.show_help {
        app.settle_gone(None);
        app.confirm_delete = false;
        app.show_help = false;
        app.confirm_resume = None;
        return;
    }
    match app.focus {
        Focus::Search => {
            app.search_query.insert_str(text);
            app.search_dirty = true;
        }
        Focus::PreviewSearch => {
            app.preview_search_query.insert_str(text);
            app.update_preview_search();
        }
        Focus::Rename => app.rename_input.insert_str(text),
        // Outside an input, pasting searches for the pasted text right away.
        Focus::List | Focus::Preview => {
            let text = text.trim();
            if text.is_empty() {
                return;
            }
            app.view_mode = ViewMode::Normal;
            app.focus = Focus::Search;
            app.search_query.clear();
            app.search_query.insert_str(text);
            app.search_dirty = true;
        }
    }
}

fn handle_search_key(app: &mut App, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    // Navigation moves through the results (like fzf) without leaving the input.
    let nav = match key.code {
        KeyCode::Up => Some(App::move_up as fn(&mut App)),
        KeyCode::Down => Some(App::move_down as fn(&mut App)),
        KeyCode::Char('p') if ctrl => Some(App::move_up as fn(&mut App)),
        KeyCode::Char('n') if ctrl => Some(App::move_down as fn(&mut App)),
        KeyCode::PageUp => Some(App::page_up as fn(&mut App)),
        KeyCode::PageDown => Some(App::page_down as fn(&mut App)),
        _ => None,
    };
    if let Some(nav) = nav {
        if app.search_dirty {
            app.apply_search();
        }
        nav(app);
        preview::request_preview(app);
        return;
    }

    match key.code {
        KeyCode::Esc => {
            app.handle_esc();
            preview::request_preview(app);
        }
        KeyCode::Enter => {
            app.focus = Focus::List;
        }
        KeyCode::Tab => {
            app.focus = Focus::Preview;
        }
        _ => {
            if handle_text_input_key(&mut app.search_query, key) {
                app.search_dirty = true;
            }
        }
    }
}

fn handle_preview_search_key(app: &mut App, key: KeyEvent) {
    match key.code {
        // Esc cancels; Enter commits the search so n/N can walk the matches.
        KeyCode::Esc => {
            app.exit_preview_search();
        }
        KeyCode::Enter => {
            app.commit_preview_search();
        }
        _ => {
            if handle_text_input_key(&mut app.preview_search_query, key) {
                app.update_preview_search();
            }
        }
    }
}

fn handle_rename_key(app: &mut App, key: KeyEvent) {
    match key.code {
        KeyCode::Esc => app.cancel_rename(),
        KeyCode::Enter => app.commit_rename(),
        _ => {
            handle_text_input_key(&mut app.rename_input, key);
        }
    }
}

/// Shared line editing for the text inputs: cursor movement (arrows, word
/// jumps, Home/End and their macOS/readline synonyms) and edits at the cursor.
/// Returns true only when the text actually changed — cursor moves and no-op
/// edits (Backspace on an empty query) must not re-run the search, which
/// would reset the selection.
fn handle_text_input_key(input: &mut sessy::input::TextInput, key: KeyEvent) -> bool {
    let before = input.text().to_string();
    edit_text_input(input, key);
    input.text() != before
}

fn edit_text_input(input: &mut sessy::input::TextInput, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let cmd = key.modifiers.contains(KeyModifiers::SUPER);

    match key.code {
        KeyCode::Backspace if alt || ctrl => input.delete_word_backwards(),
        KeyCode::Backspace if cmd => input.delete_to_start(),
        KeyCode::Backspace => input.backspace(),
        KeyCode::Delete => input.delete_forward(),
        KeyCode::Char('h') if ctrl => input.backspace(),
        KeyCode::Char('w') if ctrl => input.delete_word_backwards(),
        KeyCode::Char('u') if ctrl => input.delete_to_start(),
        KeyCode::Char('k') if ctrl => input.delete_to_end(),
        KeyCode::Left if alt || ctrl => input.move_word_left(),
        KeyCode::Right if alt || ctrl => input.move_word_right(),
        KeyCode::Char('b') if alt => input.move_word_left(),
        KeyCode::Char('f') if alt => input.move_word_right(),
        KeyCode::Left if cmd => input.move_home(),
        KeyCode::Right if cmd => input.move_end(),
        KeyCode::Left => input.move_left(),
        KeyCode::Right => input.move_right(),
        KeyCode::Home => input.move_home(),
        KeyCode::End => input.move_end(),
        KeyCode::Char('a') if ctrl => input.move_home(),
        KeyCode::Char('e') if ctrl => input.move_end(),
        KeyCode::Char(c) if !ctrl && !alt && !cmd => input.insert(c),
        // AltGr arrives as Ctrl+Alt on Windows: `@`, `\`, `{`, `€` on
        // European layouts. (Ctrl+Alt+letter has no binding of its own.)
        KeyCode::Char(c) if ctrl && alt && !c.is_ascii_alphabetic() => input.insert(c),
        _ => {}
    }
}

/// Modifier combos other than Shift. Keys are bound on their bare letter; a
/// stray Ctrl+D must not reach the `d` (delete) binding. AltGr, which
/// Windows reports as Ctrl+Alt, types a char that isn't a letter (`[`, `]`
/// on European layouts): that's the char.
fn has_command_modifier(key: &KeyEvent) -> bool {
    let altgr = matches!(key.code, KeyCode::Char(c) if !c.is_ascii_alphabetic())
        && key.modifiers.contains(KeyModifiers::CONTROL | KeyModifiers::ALT);
    !altgr && key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
}

fn handle_preview_key(app: &mut App, key: KeyEvent) {
    if has_command_modifier(&key) {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('d') | KeyCode::Char('f') => app.scroll_preview_page_down(),
                KeyCode::Char('u') | KeyCode::Char('b') => app.scroll_preview_page_up(),
                KeyCode::Char('n') => app.scroll_preview_down(),
                KeyCode::Char('p') => app.scroll_preview_up(),
                _ => {}
            }
        }
        return;
    }
    match key.code {
        // Tab/← always return to the list; Esc first clears an active search.
        KeyCode::Tab | KeyCode::BackTab | KeyCode::Left => app.focus = Focus::List,
        KeyCode::Esc => app.handle_esc(),
        KeyCode::Up | KeyCode::Char('k') => app.scroll_preview_up(),
        KeyCode::Down | KeyCode::Char('j') => app.scroll_preview_down(),
        KeyCode::PageUp => app.scroll_preview_page_up(),
        KeyCode::PageDown | KeyCode::Char(' ') => app.scroll_preview_page_down(),
        KeyCode::Home | KeyCode::Char('g') => app.scroll_preview_top(),
        KeyCode::End | KeyCode::Char('G') => app.scroll_preview_bottom(),
        KeyCode::Char('/') => app.start_preview_search(),
        KeyCode::Char('n') => app.next_preview_match(),
        KeyCode::Char('N') => app.prev_preview_match(),
        KeyCode::Char(']') => app.jump_to_prompt(true),
        KeyCode::Char('[') => app.jump_to_prompt(false),
        KeyCode::Char('z') => app.toggle_zoom(),
        // Right after committing a find, Enter means "next hit" (as in a
        // browser's find bar), never an accidental resume.
        KeyCode::Enter if app.preview_search_active() => app.next_preview_match(),
        // Otherwise picking from the preview works like picking from the list.
        KeyCode::Enter | KeyCode::Char('l' | 'L' | 'p' | 'F') => pick_selected(app, key.code),
        KeyCode::Char('T') => {
            app.toggle_tools();
            preview::request_preview(app);
        }
        KeyCode::Char('f') => app.toggle_files(),
        KeyCode::Char('?') => app.open_help(),
        KeyCode::Char('q') => {
            app.action = AppAction::Quit;
        }
        _ => {}
    }
}

/// The "pick this session" keys, from the list or the preview: Enter
/// resumes as configured, `l` with normal permissions, `L` without any,
/// `F` as a fork, `p` prints the ID. In --print mode every one of them prints: launching
/// claude inside `$(sessy --print)` would capture its output.
fn pick_selected(app: &mut App, code: KeyCode) {
    let Some(&idx) = app.filtered_indices.get(app.selected) else {
        return;
    };
    let action = match code {
        _ if app.print_mode => AppAction::Print(idx),
        KeyCode::Enter if app.enter_yolo => AppAction::LaunchDangerously(idx),
        KeyCode::Char('L') => AppAction::LaunchDangerously(idx),
        KeyCode::Enter | KeyCode::Char('l') => AppAction::Launch(idx),
        KeyCode::Char('F') => AppAction::Fork(idx),
        KeyCode::Char('p') => AppAction::Print(idx),
        _ => return,
    };
    app.request_resume(action);
}

fn handle_list_key(app: &mut App, key: KeyEvent) {
    if has_command_modifier(&key) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && app.view_mode == ViewMode::Normal {
            match key.code {
                KeyCode::Char('n') => app.move_down(),
                KeyCode::Char('p') => app.move_up(),
                KeyCode::Char('d') | KeyCode::Char('f') => app.page_down(),
                KeyCode::Char('u') | KeyCode::Char('b') => app.page_up(),
                _ => return,
            }
            preview::request_preview(app);
        }
        return;
    }

    // Timeline: the arrows pick a day (columns are weeks, rows weekdays),
    // Enter lists its sessions.
    if app.view_mode == ViewMode::Timeline {
        match key.code {
            KeyCode::Left | KeyCode::Char('h') => app.timeline_move(-7),
            KeyCode::Right | KeyCode::Char('l') => app.timeline_move(7),
            KeyCode::Up | KeyCode::Char('k') => app.timeline_move(-1),
            KeyCode::Down | KeyCode::Char('j') => app.timeline_move(1),
            KeyCode::Enter => {
                app.pick_timeline_day();
                preview::request_preview(app);
            }
            KeyCode::Char('t') | KeyCode::Esc => app.handle_esc(),
            KeyCode::Char('?') => app.open_help(),
            KeyCode::Char('q') => {
                app.action = AppAction::Quit;
            }
            _ => {}
        }
        return;
    }

    let has_selection = app.selected_session().is_some();
    match key.code {
        KeyCode::Esc => {
            app.handle_esc();
            preview::request_preview(app);
        }
        KeyCode::Char('q') => {
            app.action = AppAction::Quit;
        }
        KeyCode::Char('/') => {
            app.focus = Focus::Search;
        }
        KeyCode::Char('a') => {
            app.toggle_scope();
            preview::request_preview(app);
        }
        KeyCode::Char('?') => app.open_help(),
        KeyCode::Tab | KeyCode::BackTab | KeyCode::Right => {
            app.focus = Focus::Preview;
        }
        KeyCode::Up | KeyCode::Char('k') => {
            app.move_up();
            preview::request_preview(app);
        }
        KeyCode::Down | KeyCode::Char('j') => {
            app.move_down();
            preview::request_preview(app);
        }
        KeyCode::PageUp => {
            app.page_up();
            preview::request_preview(app);
        }
        KeyCode::PageDown => {
            app.page_down();
            preview::request_preview(app);
        }
        KeyCode::Char('g') | KeyCode::Home => {
            app.move_to_top();
            preview::request_preview(app);
        }
        KeyCode::Char('G') | KeyCode::End => {
            app.move_to_bottom();
            preview::request_preview(app);
        }
        KeyCode::Enter | KeyCode::Char('l' | 'L' | 'p' | 'F') if has_selection => {
            pick_selected(app, key.code)
        }
        KeyCode::Char('u') => {
            app.undo_delete();
            preview::request_preview(app);
        }
        KeyCode::Char('H') => {
            app.toggle_headless();
            preview::request_preview(app);
        }
        KeyCode::Char('v') => app.toggle_density(),
        KeyCode::Char('z') => app.toggle_zoom(),
        KeyCode::Char('c') => app.copy_selected(),
        KeyCode::Char('o') => app.open_pr(),
        KeyCode::Char('r') => app.start_rename(),
        KeyCode::Char('s') => {
            app.cycle_sort();
            preview::request_preview(app);
        }
        KeyCode::Char('e') => {
            app.export_selected();
        }
        KeyCode::Char('b') => {
            app.toggle_bookmark();
            // Under `is:pinned`, unpinning drops the row and moves the selection.
            preview::request_preview(app);
        }
        KeyCode::Char('t') => {
            app.toggle_timeline();
        }
        KeyCode::Char('T') => {
            app.toggle_tools();
            preview::request_preview(app);
        }
        KeyCode::Char('f') => {
            app.toggle_files();
        }
        KeyCode::Char('d') if has_selection => {
            app.open_delete_prompt();
        }
        KeyCode::Char(c @ '1'..='4') => {
            let category = match c {
                '1' => "quick",
                '2' => "medium",
                '3' => "deep",
                _ => "massive",
            };
            app.toggle_size_filter(category);
            preview::request_preview(app);
        }
        KeyCode::Char('0') => {
            app.clear_size_filter();
            preview::request_preview(app);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn test_app() -> App {
        let cache = sessy::text_cache::TextCache::default();
        App::new(vec![], false, HashSet::new(), cache)
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn app_with(ids: &[&str]) -> App {
        let sessions = ids
            .iter()
            .enumerate()
            .map(|(i, id)| session::SessionMeta {
                id: id.to_string(),
                project: "p".into(),
                branch: String::new(),
                name: format!("session {}", id),
                title: String::new(),
                last_message: String::new(),
                duration_secs: 0,
                timestamp: 100 - i as i64,
                file_size: 0,
                file_path: PathBuf::from(format!("/does/not/exist/{}.jsonl", id)),
                cwd: String::new(),
                message_count: 0,
                tickets: vec![],
                name_lc: format!("session {}", id),
                title_lc: String::new(),
                project_lc: "p".into(),
                branch_lc: String::new(),
                permission_mode: String::new(),
                cc_version: String::new(),
                skills: vec![],
                changed_files: vec![],
                changed_files_lc: String::new(),
                prs: vec![],
                recap: String::new(),
                ..Default::default()
            })
            .collect();
        let cache = sessy::text_cache::TextCache::default();
        let mut app = App::new(sessions, false, HashSet::new(), cache);
        app.rebuild_view();
        app
    }

    #[test]
    fn purge_counts_a_session_s_subagents_and_never_takes_pins_or_open_ones() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = app_with(&["a"]).sessions.remove(0);
        s.file_path = dir.path().join("a.jsonl");
        std::fs::write(&s.file_path, "x".repeat(1300)).unwrap();
        s.file_size = 1300;
        s.timestamp = 0; // long ago
        let none = std::collections::HashMap::new();
        assert!(purgeable(&s, &HashSet::new(), &none, 1_000_000));
        assert!(!purgeable(&s, &HashSet::from(["a".to_string()]), &none, 1_000_000), "pinned");
        let open = live::LiveSession { pid: 1, busy: false, background: false };
        let open = std::collections::HashMap::from([("a".to_string(), open)]);
        assert!(!purgeable(&s, &HashSet::new(), &open, 1_000_000), "open in Claude Code");
        assert!(!purgeable(&s, &HashSet::new(), &none, 2 * 86400 - 1), "active in the last two days");
        // Its subagents did 2 MB of work: not a tiny session.
        let sub = dir.path().join("a/subagents");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("agent-1.jsonl"), vec![b'x'; 2 << 20]).unwrap();
        assert_eq!(dir_size(&dir.path().join("a")), 2 << 20);
        assert!(!purgeable(&s, &HashSet::new(), &none, 1_000_000));
    }

    fn press(app: &mut App, code: KeyCode) {
        handle_key(app, key(code, KeyModifiers::NONE));
    }

    #[test]
    fn ctrl_c_quits_from_the_search_input() {
        let mut app = app_with(&["a"]);
        app.focus = Focus::Search;
        handle_key(&mut app, key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(app.action, AppAction::Quit);
        assert_eq!(app.search_query.text(), "");
    }

    #[test]
    fn ctrl_letters_do_not_trigger_list_actions() {
        let mut app = app_with(&["a", "b"]);
        // Ctrl+D is a page-down habit, not "delete"; Ctrl+L must not launch.
        handle_key(&mut app, key(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert!(!app.confirm_delete);
        assert_eq!(app.selected, 1, "Ctrl+D pages down");
        handle_key(&mut app, key(KeyCode::Char('l'), KeyModifiers::CONTROL));
        assert_eq!(app.action, AppAction::None);
        handle_key(&mut app, key(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert_eq!(app.selected, 0, "Ctrl+P moves up");
    }

    #[test]
    fn delete_needs_an_explicit_y() {
        let mut app = app_with(&["a"]);
        press(&mut app, KeyCode::Char('d'));
        assert!(app.confirm_delete);
        // A second `d` (double tap) cancels instead of deleting.
        press(&mut app, KeyCode::Char('d'));
        assert!(!app.confirm_delete);
        assert_eq!(app.sessions.len(), 1);
    }

    #[test]
    fn arrows_in_search_move_through_fresh_results() {
        let mut app = app_with(&["a", "b", "c"]);
        press(&mut app, KeyCode::Char('/'));
        for c in "session".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        assert!(app.search_dirty, "typing defers the search to the event loop");
        press(&mut app, KeyCode::Down);
        assert!(!app.search_dirty, "navigation runs the pending search first");
        assert_eq!(app.focus, Focus::Search, "focus stays in the input");
        assert_eq!(app.selected, 1);
    }

    #[test]
    fn list_keys_in_the_same_burst_see_the_typed_query() {
        let mut app = app_with(&["a", "b", "c"]);
        press(&mut app, KeyCode::Char('/'));
        press(&mut app, KeyCode::Char('c'));
        press(&mut app, KeyCode::Enter); // back to the list, search still pending
        press(&mut app, KeyCode::Char('p'));
        assert_eq!(app.action, AppAction::Print(2), "the session's index, not its row");
        assert_eq!(app.selected_session().map(|s| s.id.as_str()), Some("c"));
    }

    #[test]
    fn print_mode_makes_every_pick_key_print() {
        let mut app = app_with(&["a"]);
        app.print_mode = true;
        press(&mut app, KeyCode::Char('l'));
        assert_eq!(app.action, AppAction::Print(0));
    }

    #[test]
    fn enter_follows_the_configured_action() {
        let mut app = app_with(&["a"]);
        app.enter_yolo = false;
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.action, AppAction::Launch(0));
    }

    #[test]
    fn resuming_an_open_session_needs_a_y() {
        let mut app = app_with(&["a", "b"]);
        app.live.insert("a".into(), sessy::live::LiveSession { pid: 7, busy: false, background: false });
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.action, AppAction::None);
        assert!(app.confirm_resume.is_some());
        press(&mut app, KeyCode::Char('n'));
        assert!(app.confirm_resume.is_none(), "any other key cancels");
        assert_eq!(app.action, AppAction::None);

        press(&mut app, KeyCode::Enter);
        app.prompt_seen = true; // drawn
        press(&mut app, KeyCode::Char('y'));
        assert_eq!(app.action, AppAction::LaunchDangerously(0));
    }

    fn typed(s: &str) -> Vec<Event> {
        s.chars()
            .flat_map(|c| {
                let code = if c == '\n' { KeyCode::Enter } else { KeyCode::Char(c) };
                let press = key(code, KeyModifiers::NONE);
                let mut release = press;
                release.kind = KeyEventKind::Release; // Windows reports both
                [Event::Key(press), Event::Key(release)]
            })
            .collect()
    }

    #[test]
    fn text_typed_out_by_the_terminal_arrives_as_one_paste() {
        let events = coalesce_typed_pastes(typed("nobody"));
        assert!(matches!(events.as_slice(), [Event::Paste(t)] if t == "nobody"));
        // Lines of a pasted block: one paste; the final Enter stays a key.
        let events = coalesce_typed_pastes(typed("beta\nlogin\n"));
        assert!(matches!(&events[0], Event::Paste(t) if t == "beta\nlogin"));
        assert!(matches!(&events[1], Event::Key(k) if k.code == KeyCode::Enter));
        // Keys, not text.
        for keys in ["jjjjjj", "jjkkjjk", "dy"] {
            let events = coalesce_typed_pastes(typed(keys));
            assert!(
                events.iter().all(|e| matches!(e, Event::Key(_))),
                "{:?} must stay keys",
                keys
            );
        }
        let events = coalesce_typed_pastes(typed("/deploy"));
        assert!(matches!(&events[0], Event::Key(k) if k.code == KeyCode::Char('/')), "/ opens the search");
        assert!(events.iter().any(|e| matches!(e, Event::Paste(t) if t == "deploy")));
    }

    /// Keys a busy UI queued, as macOS and Linux send them (no releases).
    fn queued(s: &str) -> Vec<Event> {
        typed(s).into_iter().filter(|e| !is_release(e)).collect()
    }

    #[test]
    fn a_short_pasted_line_searches_instead_of_resuming() {
        for pasted in ["ok\n", "fix\tbar\n", "lol\n"] {
            let mut app = app_with(&["a", "b"]);
            app.enter_yolo = true;
            handle_burst(&mut app, typed(pasted));
            assert_eq!(app.action, AppAction::None, "{:?} resumed", pasted);
            let text = pasted.trim_end().replace('\t', " ");
            assert_eq!(app.search_query.text(), text);
        }
        // Moving down and resuming, queued while the UI was busy: keys.
        let mut app = app_with(&["a", "b", "c"]);
        app.enter_yolo = true;
        handle_burst(&mut app, queued("jj\n"));
        assert_eq!(app.action, AppAction::LaunchDangerously(2));
    }

    #[test]
    fn fast_typing_in_an_input_is_kept_as_typed() {
        let mut app = app_with(&["a", "b"]);
        app.focus = Focus::Search;
        handle_burst(&mut app, queued("ploy "));
        handle_burst(&mut app, queued("caddy"));
        assert_eq!(app.search_query.text(), "ploy caddy", "the space between bursts stays");
        // Enter leaves the search; what follows moves in the list.
        let mut app = app_with(&["a", "b"]);
        app.focus = Focus::Search;
        handle_burst(&mut app, queued("session\njj"));
        assert_eq!(app.search_query.text(), "session");
        assert_eq!(app.focus, Focus::List);
    }

    #[test]
    fn a_pasted_word_in_the_list_searches_instead_of_running_commands() {
        let mut app = app_with(&["a", "b"]);
        for event in coalesce_typed_pastes(typed("nobody")) {
            match event {
                Event::Key(k) if k.kind != KeyEventKind::Release => handle_key(&mut app, k),
                Event::Paste(t) => handle_paste(&mut app, &t),
                _ => {}
            }
        }
        assert_eq!(app.sessions.len(), 2, "nothing deleted");
        assert!(app.bookmarks.is_empty(), "nothing pinned");
        assert_eq!(app.search_query.text(), "nobody");
    }

    #[test]
    fn a_y_typed_before_the_prompt_shows_does_not_confirm() {
        // "study" pasted as keystrokes: the `d` opens the prompt and the `y`
        // arrives in the same burst, before it's drawn.
        let mut app = app_with(&["a", "b"]);
        press(&mut app, KeyCode::Char('d'));
        press(&mut app, KeyCode::Char('y'));
        assert_eq!(app.sessions.len(), 2, "nothing deleted");
        assert!(!app.confirm_delete);

        app.live.insert("a".into(), sessy::live::LiveSession { pid: 7, busy: false, background: false });
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('y'));
        assert_eq!(app.action, AppAction::None, "nothing resumed");
    }

    #[test]
    fn only_a_plain_y_confirms() {
        let mut app = app_with(&["a", "b"]);
        for modifiers in [KeyModifiers::CONTROL, KeyModifiers::ALT, KeyModifiers::SUPER] {
            press(&mut app, KeyCode::Char('d'));
            app.prompt_seen = true;
            handle_key(&mut app, key(KeyCode::Char('y'), modifiers));
            assert_eq!((app.sessions.len(), app.confirm_delete), (2, false), "{:?}", modifiers);
        }
    }

    #[test]
    fn a_background_session_is_opened_not_started_twice() {
        let mut app = app_with(&["a"]);
        app.live.insert("a".into(), sessy::live::LiveSession { pid: 7, busy: true, background: true });
        press(&mut app, KeyCode::Char('l'));
        assert_eq!(app.action, AppAction::Launch(0), "no question: `claude --resume` attaches");
        app.action = AppAction::None;
        press(&mut app, KeyCode::Char('L'));
        assert_eq!(app.action, AppAction::None, "its permissions can't be changed on the way");
        app.prompt_seen = true;
        press(&mut app, KeyCode::Char('y'));
        assert_eq!(app.action, AppAction::Launch(0));
    }

    #[test]
    fn commands_work_on_greek_and_russian_layouts() {
        for (typed, key) in [('δ', 'd'), ('Δ', 'D'), ('ς', 'w'), ('Λ', 'L'), ('я', 'z'), ('Д', 'L'), ('х', '['), ('d', 'd'), ('é', 'é'), (';', ';')] {
            assert_eq!(latin_key(typed), key, "{}", typed);
        }
        let mut app = app_with(&["a", "b", "c"]);
        press(&mut app, KeyCode::Char('ξ'));
        assert_eq!(app.selected, 1, "j");
        press(&mut app, KeyCode::Char('δ'));
        assert!(app.confirm_delete);
        app.prompt_seen = true;
        press(&mut app, KeyCode::Char('υ'));
        assert!(app.active_status().is_some_and(|s| s.starts_with("Delete failed")), "y: there's no such file");
        // Text stays text.
        press(&mut app, KeyCode::Char('/'));
        press(&mut app, KeyCode::Char('δ'));
        assert_eq!(app.search_query.text(), "δ");
        handle_key(&mut app, key(KeyCode::Char('ψ'), KeyModifiers::CONTROL));
        assert_eq!(app.action, AppAction::Quit, "Ctrl+C");
    }

    #[test]
    fn a_notice_goes_with_the_first_key() {
        let mut app = app_with(&["a", "b"]);
        app.notice = Some("Your pins file was damaged".into());
        press(&mut app, KeyCode::Down);
        assert_eq!((app.notice.as_ref(), app.selected), (None, 1), "and the key does its thing");
    }

    #[test]
    fn unpinning_under_is_pinned_stays_in_place() {
        let mut app = app_with(&["a", "b", "c", "d"]);
        for id in ["a", "b", "c", "d"] {
            app.bookmarks.insert(id.into());
        }
        app.search_query = "is:pinned".into();
        app.apply_search();
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        let next = app.sessions[app.filtered_indices[3]].id.clone();
        press(&mut app, KeyCode::Char('b'));
        assert_eq!(app.filtered_indices.len(), 3);
        assert_eq!(app.selected_session().map(|s| s.id.clone()), Some(next), "the row that moved up");
    }

    #[test]
    fn prompts_stay_on_their_session_while_the_list_changes() {
        // `is:open` lists a, b, c; the prompt is for b, which then closes.
        let mut app = app_with(&["a", "b", "c"]);
        for id in ["a", "b", "c"] {
            app.live.insert(id.into(), sessy::live::LiveSession { pid: 7, busy: false, background: false });
        }
        app.search_query = "is:open".into();
        app.apply_search();
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        assert!(app.confirm_resume.is_some());
        app.live.remove("b");
        app.live_changed();
        assert_eq!(app.filtered_indices.len(), 3, "the list holds still under the prompt");
        app.prompt_seen = true;
        press(&mut app, KeyCode::Char('y'));
        assert_eq!(app.action, AppAction::LaunchDangerously(1), "b, as the prompt said");
        assert!(app.live_stale, "is:open catches up afterwards");

        // Delete: the list moving under the prompt cancels it.
        let mut app = app_with(&["a", "b", "c"]);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char('d'));
        app.prompt_seen = true;
        app.selected = 2; // what a reshuffle would do
        press(&mut app, KeyCode::Char('y'));
        assert_eq!(app.sessions.len(), 3, "c is not deleted in b's place");
        assert!(app.active_status().is_some_and(|m| m.contains("nothing deleted")));
    }

    #[test]
    fn rename_writes_to_the_session_it_was_opened_for() {
        let mut app = app_with(&["a", "b"]);
        press(&mut app, KeyCode::Char('r'));
        assert_eq!(app.prompt_target.as_ref(), Some(&app.sessions[0].file_path));
        app.sessions.remove(0); // a is gone (deleted elsewhere); b is now row 0
        app.rebuild_view();
        press(&mut app, KeyCode::Char('x'));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.sessions[0].name, "session b", "b keeps its name");
        assert!(app.active_status().is_some_and(|m| m.contains("nothing renamed")));
    }

    #[test]
    fn f_forks_and_preview_enter_resumes() {
        let mut app = app_with(&["a"]);
        press(&mut app, KeyCode::Char('F'));
        assert_eq!(app.action, AppAction::Fork(0));

        let mut app = app_with(&["a"]);
        app.focus = Focus::Preview;
        app.enter_yolo = false;
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.action, AppAction::Launch(0));

        let mut app = app_with(&["a"]);
        app.print_mode = true;
        press(&mut app, KeyCode::Char('F'));
        assert_eq!(app.action, AppAction::Print(0), "--print only ever prints");
    }

    #[test]
    fn enter_after_committing_a_find_goes_to_the_next_hit() {
        let mut app = app_with(&["a"]);
        app.focus = Focus::Preview;
        app.preview_lines = vec![
            ("hit".into(), "hit".into(), sessy::parser::Speaker::User),
            ("hit".into(), "hit".into(), sessy::parser::Speaker::User),
        ].into();
        press(&mut app, KeyCode::Char('/'));
        for c in "hit".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        press(&mut app, KeyCode::Enter); // commit
        press(&mut app, KeyCode::Enter); // next hit, not a resume
        assert_eq!(app.action, AppAction::None);
        assert_eq!(app.preview_search_current, 1);
    }

    fn drawn(ids: &[&str]) -> App {
        drawn_at(ids, 30)
    }

    fn drawn_at(ids: &[&str], height: u16) -> App {
        let mut app = app_with(ids);
        app.mouse = true;
        draw(&mut app, height);
        app
    }

    fn draw(app: &mut App, height: u16) {
        let backend = ratatui::backend::TestBackend::new(140, height);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|f| ui::draw(f, app)).unwrap();
    }

    fn mouse(app: &mut App, kind: MouseEventKind, x: u16, y: u16) {
        handle_mouse(
            app,
            MouseEvent {
                kind,
                column: x,
                row: y,
                modifiers: KeyModifiers::NONE,
            },
        );
    }

    fn click(app: &mut App, x: u16, y: u16) {
        mouse(app, MouseEventKind::Down(MouseButton::Left), x, y);
    }

    #[test]
    fn clicking_a_row_selects_it_and_a_double_click_resumes() {
        let mut app = drawn(&["a", "b", "c"]);
        // The second session's rows (4 per session, below the list border).
        let row_of = |app: &App, visual: usize| {
            app.list_rows.iter().find(|&&(_, v)| v == visual).unwrap().0
        };
        let y = row_of(&app, 1);
        click(&mut app, 10, y + 1);
        assert_eq!(app.selected, 1, "any row of a session selects it");
        assert_eq!(app.action, AppAction::None);
        click(&mut app, 10, y);
        assert_eq!(app.action, AppAction::LaunchDangerously(1), "double-click = Enter");
    }

    #[test]
    fn double_click_on_an_open_session_asks_first() {
        let mut app = drawn(&["a"]);
        app.live.insert("a".into(), sessy::live::LiveSession { pid: 1, busy: false, background: false });
        let y = app.list_rows[0].0;
        click(&mut app, 10, y);
        click(&mut app, 10, y);
        assert_eq!(app.action, AppAction::None);
        assert!(app.confirm_resume.is_some());
        click(&mut app, 10, y);
        assert!(app.confirm_resume.is_none(), "a click cancels the prompt");
    }

    #[test]
    fn wheel_moves_the_list_or_scrolls_the_preview_under_the_pointer() {
        let mut app = drawn(&["a", "b", "c"]);
        let list_y = app.list_rows[0].0;
        mouse(&mut app, MouseEventKind::ScrollDown, 10, list_y);
        assert_eq!(app.selected, 1);
        mouse(&mut app, MouseEventKind::ScrollUp, 10, list_y);
        assert_eq!(app.selected, 0);

        app.preview_total_rows = 100;
        let p = app.preview_area;
        mouse(&mut app, MouseEventKind::ScrollDown, p.x + 5, p.y + 5);
        assert_eq!(app.preview_scroll, 3);
        assert_eq!(app.selected, 0, "the list didn't move");
        click(&mut app, p.x + 5, p.y + 5);
        assert_eq!(app.focus, Focus::Preview);
        let s = app.search_area;
        click(&mut app, s.x + 3, s.y + 1);
        assert_eq!(app.focus, Focus::Search);
    }

    #[test]
    fn the_wheel_stops_at_the_ends_of_the_list() {
        let mut app = drawn(&["a", "b"]);
        let y = app.list_rows[0].0;
        for _ in 0..5 {
            mouse(&mut app, MouseEventKind::ScrollDown, 10, y);
        }
        assert_eq!(app.selected, 1, "no wrap to the top");
        for _ in 0..5 {
            mouse(&mut app, MouseEventKind::ScrollUp, 10, y);
        }
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn a_double_click_after_a_reordering_key_resumes_the_session_drawn_there() {
        let mut app = drawn(&["a", "b", "c"]);
        app.enter_yolo = false;
        let b_row = app.list_rows.iter().find(|&&(_, real)| real == 1).unwrap().0;
        app.selected = 2;
        press(&mut app, KeyCode::Char('b')); // pins c: it floats to the top
        assert_eq!(app.filtered_indices[0], 2);
        click(&mut app, 10, b_row);
        click(&mut app, 10, b_row);
        assert_eq!(app.action, AppAction::Launch(1), "b, as drawn");
    }

    #[test]
    fn two_clicks_with_a_new_list_between_them_are_not_a_double_click() {
        let mut app = drawn(&["b", "c"]);
        let y = app.list_rows.iter().find(|&&(_, v)| v == 1).unwrap().0;
        click(&mut app, 10, y); // c
        let mut newer = app.sessions[0].clone();
        (newer.id, newer.file_path) = ("a".into(), "/tmp/a.jsonl".into());
        let all = std::iter::once(newer).chain(app.sessions.clone()).collect();
        app.replace_sessions(all, Default::default());
        click(&mut app, 10, y);
        assert_eq!(app.action, AppAction::None, "nothing is drawn there yet");
        draw(&mut app, 30);
        click(&mut app, 10, y); // now b
        assert_eq!(app.action, AppAction::None);
        assert_eq!(app.sessions[app.filtered_indices[app.selected]].id, "b");
    }

    #[test]
    fn a_click_right_after_typing_is_dropped() {
        let mut app = drawn(&["a", "b", "c"]);
        let y = app.list_rows.iter().find(|&&(_, v)| v == 2).unwrap().0;
        app.search_query = "session c".into();
        app.search_dirty = true;
        click(&mut app, 10, y);
        assert!(!app.search_dirty);
        assert_eq!(app.selected, 0, "row 2 of the old list isn't a row any more");
    }

    #[test]
    fn rows_below_the_list_are_not_clickable() {
        // 27 rows leave a list 21 rows tall: five sessions and the first
        // line of a sixth, whose other lines fall off the bottom.
        let app = drawn_at(&["a", "b", "c", "d", "e", "f", "g", "h"], 27);
        let border = app.list_area.y + app.list_area.height - 1;
        assert!(app.list_rows.iter().any(|&(_, v)| v == 5), "the cut-off session's top row");
        assert!(app.list_rows.iter().all(|&(y, _)| y < border));
    }

    #[test]
    fn help_scrolls_with_movement_keys() {
        let mut app = app_with(&["a"]);
        press(&mut app, KeyCode::Char('?'));
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Down);
        assert!(app.show_help, "movement keys keep it open");
        assert_eq!(app.help_scroll, 2);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.help_scroll, 1);
        press(&mut app, KeyCode::Char('x'));
        assert!(!app.show_help);
        press(&mut app, KeyCode::Char('?'));
        assert_eq!(app.help_scroll, 0, "reopens at the top");
    }

    #[test]
    fn density_and_zoom_toggle_from_the_list() {
        let mut app = app_with(&["a"]);
        press(&mut app, KeyCode::Char('v'));
        assert_eq!(app.density, app::Density::Compact);
        press(&mut app, KeyCode::Char('v'));
        assert_eq!(app.density, app::Density::Comfortable);
        press(&mut app, KeyCode::Char('z'));
        assert!(app.zoom);
    }

    #[test]
    fn help_opens_from_preview_and_any_key_closes_it() {
        let mut app = app_with(&["a"]);
        app.focus = Focus::Preview;
        press(&mut app, KeyCode::Char('?'));
        assert!(app.show_help);
        press(&mut app, KeyCode::Char('q'));
        assert!(!app.show_help);
        assert_eq!(app.action, AppAction::None, "the closing key is swallowed");
    }

    #[test]
    fn paste_into_search_is_one_edit() {
        let mut app = app_with(&["a"]);
        app.focus = Focus::Search;
        handle_paste(&mut app, "PROJ-123\n");
        assert_eq!(app.search_query.text(), "PROJ-123");
        assert!(app.search_dirty);
    }

    #[test]
    fn paste_in_the_list_starts_a_fresh_search() {
        let mut app = app_with(&["a", "b"]);
        app.search_query = "old".into();
        handle_paste(&mut app, "  PROJ-123\n");
        assert_eq!(app.focus, Focus::Search);
        assert_eq!(app.search_query.text(), "PROJ-123", "replaces the query, trimmed");
        assert!(app.search_dirty, "the event loop searches right after the paste");
    }

    #[test]
    fn paste_in_the_preview_or_timeline_searches_sessions() {
        let mut app = app_with(&["a"]);
        app.focus = Focus::Preview;
        handle_paste(&mut app, "b");
        assert_eq!(app.focus, Focus::Search);
        assert_eq!(app.search_query.text(), "b");

        let mut app = app_with(&["a"]);
        app.view_mode = ViewMode::Timeline;
        handle_paste(&mut app, "b");
        assert_eq!(app.view_mode, ViewMode::Normal, "results need the list view");
        assert_eq!(app.search_query.text(), "b");
    }

    #[test]
    fn blank_paste_in_the_list_keeps_the_current_search() {
        let mut app = app_with(&["a"]);
        app.search_query = "keep".into();
        handle_paste(&mut app, " \n");
        assert_eq!(app.focus, Focus::List);
        assert_eq!(app.search_query.text(), "keep");
        assert!(!app.search_dirty);
    }

    #[test]
    fn paste_cancels_a_pending_delete() {
        let mut app = app_with(&["a"]);
        press(&mut app, KeyCode::Char('d'));
        handle_paste(&mut app, "yes");
        assert!(!app.confirm_delete);
        assert_eq!(app.focus, Focus::List, "the prompt swallows the paste");
        // The next `y` is a plain key again, not a delete confirmation.
        press(&mut app, KeyCode::Char('y'));
        assert_eq!(app.sessions.len(), 1);
    }

    #[test]
    fn ctrl_v_and_cmd_v_are_paste_keys() {
        assert!(is_paste_key(&key(KeyCode::Char('v'), KeyModifiers::CONTROL)));
        assert!(is_paste_key(&key(KeyCode::Char('v'), KeyModifiers::SUPER)));
        assert!(is_paste_key(&key(
            KeyCode::Char('V'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT
        )));
        assert!(!is_paste_key(&key(KeyCode::Char('v'), KeyModifiers::NONE)));
        assert!(!is_paste_key(&key(KeyCode::Char('v'), KeyModifiers::ALT)));
        assert!(!is_paste_key(&key(
            KeyCode::Char('v'),
            KeyModifiers::CONTROL | KeyModifiers::ALT
        )));
    }

    #[test]
    fn project_root_is_the_enclosing_git_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("src/deep")).unwrap();
        assert_eq!(project_root(&repo.join("src/deep")), repo);
        let loose = dir.path().join("loose");
        std::fs::create_dir_all(&loose).unwrap();
        assert_eq!(project_root(&loose), loose);
    }

    #[test]
    fn cmd_backspace_clears_search_query() {
        let mut app = test_app();
        app.focus = Focus::Search;
        app.search_query = "hello world".into();
        handle_search_key(&mut app, key(KeyCode::Backspace, KeyModifiers::SUPER));
        assert_eq!(app.search_query.text(), "");
    }

    #[test]
    fn alt_backspace_deletes_word_in_search_query() {
        let mut app = test_app();
        app.focus = Focus::Search;
        app.search_query = "hello world".into();
        handle_search_key(&mut app, key(KeyCode::Backspace, KeyModifiers::ALT));
        assert_eq!(app.search_query.text(), "hello ");
    }

    #[test]
    fn shifted_chars_still_type_into_search_query() {
        let mut app = test_app();
        app.focus = Focus::Search;
        handle_search_key(&mut app, key(KeyCode::Char('A'), KeyModifiers::SHIFT));
        assert_eq!(app.search_query.text(), "A");
    }

    #[test]
    fn arrows_move_cursor_and_edit_mid_string() {
        let mut app = test_app();
        app.focus = Focus::Search;
        app.search_query = "helo world".into();
        // ⌘← to start, then → →, then insert the missing 'l'.
        handle_search_key(&mut app, key(KeyCode::Left, KeyModifiers::SUPER));
        handle_search_key(&mut app, key(KeyCode::Right, KeyModifiers::NONE));
        handle_search_key(&mut app, key(KeyCode::Right, KeyModifiers::NONE));
        handle_search_key(&mut app, key(KeyCode::Char('l'), KeyModifiers::NONE));
        assert_eq!(app.search_query.text(), "hello world");
    }

    #[test]
    fn alt_arrows_jump_words_and_backspace_deletes_before_cursor() {
        let mut app = test_app();
        app.focus = Focus::Search;
        app.search_query = "hello brave world".into();
        // ⌥← twice → cursor at start of "brave"; ⌥⌫ deletes "hello ".
        handle_search_key(&mut app, key(KeyCode::Left, KeyModifiers::ALT));
        handle_search_key(&mut app, key(KeyCode::Left, KeyModifiers::ALT));
        handle_search_key(&mut app, key(KeyCode::Backspace, KeyModifiers::ALT));
        assert_eq!(app.search_query.text(), "brave world");
    }

    #[test]
    fn cmd_backspace_deletes_to_start_keeping_tail() {
        let mut app = test_app();
        app.focus = Focus::Search;
        app.search_query = "hello world".into();
        handle_search_key(&mut app, key(KeyCode::Left, KeyModifiers::ALT));
        handle_search_key(&mut app, key(KeyCode::Backspace, KeyModifiers::SUPER));
        assert_eq!(app.search_query.text(), "world");
    }

    #[test]
    fn cursor_moves_do_not_reset_selection() {
        // Cursor-only keys must not rebuild the view (which resets selection).
        let mut app = test_app();
        app.focus = Focus::Search;
        app.search_query = "abc".into();
        app.selected = 3;
        handle_search_key(&mut app, key(KeyCode::Left, KeyModifiers::NONE));
        handle_search_key(&mut app, key(KeyCode::Home, KeyModifiers::NONE));
        assert_eq!(app.selected, 3);
    }

    #[test]
    fn noop_edits_do_not_reset_the_selection() {
        let mut app = app_with(&["a", "b", "c"]);
        press(&mut app, KeyCode::Char('/'));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        // Stray Backspace / Delete on an empty query changes nothing.
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Delete);
        assert!(!app.search_dirty);
        assert_eq!(app.selected, 2);
    }

    #[test]
    fn cmd_backspace_clears_preview_search_query() {
        let mut app = test_app();
        app.focus = Focus::PreviewSearch;
        app.preview_search_query = "hello world".into();
        handle_preview_search_key(&mut app, key(KeyCode::Backspace, KeyModifiers::SUPER));
        assert_eq!(app.preview_search_query.text(), "");
    }

    #[test]
    fn alt_backspace_deletes_word_in_preview_search_query() {
        let mut app = test_app();
        app.focus = Focus::PreviewSearch;
        app.preview_search_query = "hello world".into();
        handle_preview_search_key(&mut app, key(KeyCode::Backspace, KeyModifiers::ALT));
        assert_eq!(app.preview_search_query.text(), "hello ");
    }
}
