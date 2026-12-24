//! The index: what the session list shows and where each session's search
//! text is, kept between runs so a start only reads what's new.
//!
//! The unit is the transcript file (a session's own, and each of its
//! subagents'), read on from where it stopped when it has only grown. The
//! cache folder holds `sessions.bin` (per file: how far it was read, what it
//! said, where its text is) and `search-<id>.bin`, the text itself
//! (`text_cache`), named in `sessions.bin` so the two can't be mismatched.
//!
//! `Indexer` brings it up to date in the background, handing the list over
//! as it fills; it saves as it goes, so an early quit loses little.

use crate::cache_dir::{cache_dir, write_private};
use crate::parser::{Digest, Scanner};
use crate::session::{SessionMeta, SubagentText};
use crate::subagents::SubagentFile;
use crate::text_cache::{push_span, Span, TextCache, TextWriter};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// Of `sessions.bin`. Bump it when `Cache` (or anything in it, `Scanner`
/// included) changes, or what a scan finds: the next start reads everything
/// again.
const VERSION: u32 = 3;
const MAGIC: &[u8; 8] = b"sessyidx";
const INDEX_FILE: &str = "sessions.bin";

/// Encode an absolute directory path the way Claude Code names project dirs:
/// every non-alphanumeric character becomes `-` (not just `/` — dots,
/// underscores, spaces, and unicode too, e.g. `/a/.worktrees/x` → `-a--worktrees-x`;
/// two for a character that takes two UTF-16 units, as most emoji do).
pub fn encode_project_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else {
            out.extend(std::iter::repeat_n('-', c.len_utf16()));
        }
    }
    out
}

/// Whether Claude Code keeps the sessions of directory `path` in the project
/// folder `folder`. A long name is cut, with a hash of the whole path after it.
pub fn is_project_folder(folder: &str, path: &str) -> bool {
    const MAX: usize = 200;
    let encoded = encode_project_path(path);
    match encoded.get(..MAX) {
        Some(start) if encoded.len() > MAX => {
            folder.strip_prefix(start).is_some_and(|hash| hash.starts_with('-'))
        }
        _ => folder == encoded,
    }
}

/// `~/.claude`, or `$CLAUDE_CONFIG_DIR` when Claude Code has been pointed at
/// another config directory.
pub fn claude_config_dir() -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("/"))
                .join(".claude")
        })
}

/// `~/.claude/projects` (under `$CLAUDE_CONFIG_DIR` when set).
pub fn claude_projects_dir() -> PathBuf {
    claude_config_dir().join("projects")
}

/// Whether a `.jsonl` file in a project dir is a resumable session. Old
/// Claude Code versions wrote subagent transcripts (`agent-<id>.jsonl`) next
/// to the sessions, and it sets a transcript that's in the way of another
/// aside as `<id>.orphaned-<when>-<random>.jsonl`; neither can be resumed.
fn is_session_file(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()) == Some("jsonl")
        && !path
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.starts_with("agent-") || s.contains(".orphaned-"))
}

/// Where the index of the current config directory is kept: the cache folder
/// itself for `~/.claude`, a folder of its own in there for any other, so
/// two of them don't throw each other's out.
fn index_dir() -> PathBuf {
    let base = cache_dir();
    remove_indexes_of_gone_folders(&base);
    let Some((name, config)) = other_config() else {
        return base;
    };
    let dir = base.join(format!("{}{}", OTHER_CONFIG, name));
    crate::cache_dir::create_private_dir(&dir);
    let _ = write_private(&dir.join(CONFIG_PATH), config.as_bytes());
    dir
}

/// A short name for the current config directory, and its path, when it's
/// not `~/.claude`.
pub fn other_config() -> Option<(String, String)> {
    let real = |path: PathBuf| fs::canonicalize(&path).unwrap_or(path);
    let config = real(claude_config_dir());
    if dirs::home_dir().is_none_or(|home| real(home.join(".claude")) == config) {
        return None;
    }
    let config = config.to_string_lossy().into_owned();
    Some((format!("{:016x}", fnv(config.as_bytes())), config))
}

/// A name for the current config directory where what's kept has to go back
/// to the right one: `None` for `~/.claude` itself, not for one that's a link
/// (to a profile's, say, and to another's tomorrow).
pub fn config_name() -> Option<String> {
    let config = claude_config_dir();
    let real = fs::canonicalize(&config).unwrap_or(config);
    let plain = dirs::home_dir().map(|home| fs::canonicalize(&home).unwrap_or(home).join(".claude"));
    (plain.as_ref() != Some(&real)).then(|| format!("{:016x}", fnv(real.to_string_lossy().as_bytes())))
}

/// Start of the name of another config directory's index folder, and the
/// file in there saying which directory that is.
const OTHER_CONFIG: &str = "config-";
const CONFIG_PATH: &str = "path";

/// What a config directory that's no longer there said goes with it.
fn remove_indexes_of_gone_folders(base: &Path) {
    for dir in fs::read_dir(base).into_iter().flatten().flatten() {
        if !dir.file_name().to_string_lossy().starts_with(OTHER_CONFIG) {
            continue;
        }
        let gone = fs::read_to_string(dir.path().join(CONFIG_PATH)).is_ok_and(|p| !Path::new(&p).exists());
        if gone {
            let _ = fs::remove_dir_all(dir.path());
        }
    }
}

/// How far one transcript file has been read.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Source {
    /// The file's size and modification time (nanoseconds) when it was last
    /// read; anything else now and it has changed.
    size: u64,
    mtime: i64,
    /// Read to its end then (not when stopped halfway).
    complete: bool,
    /// Bytes read, whole lines only, and a hash of the last of them, to tell
    /// a file that has grown from one that was rewritten.
    scanned: u64,
    check: u64,
    /// Its search text.
    text: Vec<Span>,
}

impl Source {
    /// Get ready for the file as it is now. Returns whether it has to be
    /// read, from `scanned`: 0 when what was read before is no use (its text
    /// goes to `dead`).
    fn needs_reading(&mut self, path: &Path, size: u64, mtime: i64, dead: &mut Vec<Span>) -> bool {
        if self.complete && self.size == size && self.mtime == mtime {
            return false;
        }
        let grown = self.scanned > 0
            && size >= self.scanned
            && File::open(path).ok().and_then(|mut f| tail_check(&mut f, self.scanned)) == Some(self.check);
        if !grown {
            dead.append(&mut self.text);
            *self = Source::default();
        }
        self.size = size;
        self.mtime = mtime;
        self.complete = false;
        true
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Subagent {
    name: String,
    /// Of the file its description comes from (see `SubagentFile::meta`).
    stamp: i64,
    description: String,
    source: Source,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Entry {
    path: PathBuf,
    own: Source,
    scanner: Scanner,
    subagents: Vec<Subagent>,
}

impl Entry {
    fn sources(&self) -> impl Iterator<Item = &Source> {
        std::iter::once(&self.own).chain(self.subagents.iter().map(|s| &s.source))
    }

    fn sources_mut(&mut self) -> impl Iterator<Item = &mut Source> {
        std::iter::once(&mut self.own).chain(self.subagents.iter_mut().map(|s| &mut s.source))
    }

    /// The session as the list has it; `None` when there's nothing to list
    /// (no prompt in it, not even a command).
    fn session(&self, home: &str) -> Option<SessionMeta> {
        let scan = self.scanner.result()?;
        let id = self.path.file_stem()?.to_str()?.to_string();
        let folder = self.path.parent().and_then(Path::file_name).and_then(|n| n.to_str());
        let cwd = self.scanner.directory(folder.unwrap_or_default()).to_string();
        let project = crate::session::extract_project_name(&cwd, home);
        let (last_message, last_timestamp, rename) = scan
            .tail
            .map(|t| (t.last_human_message, t.last_timestamp, t.rename))
            .unwrap_or_default();
        // When it was last active: its last timestamped entry. Claude Code
        // also appends bookkeeping (costs, the last prompt) later without
        // one, which moves the mtime weeks after the conversation ended.
        let timestamp = crate::dates::parse_timestamp(&last_timestamp)
            .unwrap_or(self.own.mtime / 1_000_000_000);
        // Headline priority: an explicit /rename wins, then Claude's AI
        // title, then the random word-slug, then nothing.
        let name = [rename, scan.ai_title, scan.head.slug]
            .into_iter()
            .find(|n| !n.is_empty())
            .unwrap_or_default();
        // A detached HEAD says nothing.
        let branch = if scan.head.branch == "HEAD" { String::new() } else { scan.head.branch };
        // Folded like the search text (`fold`: case and accents).
        use crate::fold::fold;
        Some(SessionMeta {
            id,
            name_lc: fold(&name),
            title_lc: fold(&scan.head.title),
            project_lc: fold(&project),
            branch_lc: fold(&branch),
            changed_files_lc: fold(&scan.changed_files.join("\n")),
            project,
            branch,
            name,
            title: scan.head.title,
            last_message,
            duration_secs: compute_duration(&scan.head.first_timestamp, &last_timestamp),
            timestamp,
            file_size: self.own.size,
            file_path: self.path.clone(),
            cwd,
            message_count: scan.message_count,
            tickets: scan.tickets,
            permission_mode: scan.permission_mode,
            cc_version: scan.cc_version,
            skills: scan.skills,
            changed_files: scan.changed_files,
            prs: scan.prs,
            recap: scan.recap,
            headless: scan.headless,
            desktop: scan.desktop,
            cost: scan.cost,
            modified: self.own.mtime.div_euclid(1_000_000_000),
            text: self.own.text.clone(),
            subagents: self
                .subagents
                .iter()
                .map(|s| SubagentText {
                    name: s.name.clone(),
                    description_lc: fold(&s.description),
                    description: s.description.clone(),
                    text: s.source.text.clone(),
                })
                .collect(),
        })
    }
}

/// What the list would say of the transcript at `path`, which isn't in it.
pub fn read_one(path: &Path) -> Option<SessionMeta> {
    use std::io::BufRead;
    let file = fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    let mut scanner = Scanner::default();
    for line in std::io::BufReader::new(file).split(b'\n') {
        if let Some(digest) = crate::parser::digest(&line.ok()?, &mut String::new()) {
            scanner.apply(digest);
        }
    }
    let since = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    let own = Source { mtime: i64::try_from(since.as_nanos()).ok()?, size: meta.len(), ..Default::default() };
    let home = dirs::home_dir().unwrap_or_default();
    Entry { path: path.to_path_buf(), own, scanner, ..Default::default() }.session(&home.to_string_lossy())
}

fn compute_duration(first: &str, last: &str) -> u64 {
    use crate::dates::parse_timestamp;
    match (parse_timestamp(first), parse_timestamp(last)) {
        (Some(a), Some(b)) if b >= a => (b - a) as u64,
        _ => 0,
    }
}

/// What `sessions.bin` holds.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Cache {
    /// Which `search-<id>.bin` the text is in, and how much of that file
    /// counts.
    text_id: u64,
    text_len: u64,
    entries: Vec<Entry>,
    /// Text of deleted and rewritten transcripts, still to be wiped.
    dead: Vec<Span>,
}

impl Cache {
    fn read(dir: &Path) -> Option<Self> {
        let bytes = fs::read(dir.join(INDEX_FILE)).ok()?;
        let rest = bytes.strip_prefix(MAGIC)?;
        let (version, rest) = rest.split_first_chunk::<4>()?;
        if u32::from_le_bytes(*version) != VERSION {
            return None;
        }
        postcard::from_bytes(rest).ok()
    }

    fn write(&self, dir: &Path) -> std::io::Result<()> {
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(&VERSION.to_le_bytes());
        let bytes = postcard::to_extend(self, bytes).map_err(std::io::Error::other)?;
        write_private(&dir.join(INDEX_FILE), &bytes)
    }

    fn sessions(&self) -> Vec<SessionMeta> {
        let home = dirs::home_dir()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        let mut sessions: Vec<SessionMeta> =
            self.entries.iter().filter_map(|e| e.session(&home)).collect();
        sessions.sort_by_key(|s| std::cmp::Reverse(s.timestamp));
        sessions
    }
}

fn text_path(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("search-{:016x}.bin", id))
}

/// A name for a new text file.
fn new_text_id() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    nanos ^ (u64::from(std::process::id()) << 40)
}

/// FNV-1a.
fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |h: u64, &b| (h ^ u64::from(b)).wrapping_mul(0x100000001b3))
}

/// Hash of the (up to) 4 KB before byte `at`.
fn tail_check(file: &mut File, at: u64) -> Option<u64> {
    let from = at.saturating_sub(4096);
    file.seek(SeekFrom::Start(from)).ok()?;
    let mut buf = Vec::with_capacity(4096);
    file.take(at - from).read_to_end(&mut buf).ok()?;
    (buf.len() as u64 == at - from).then(|| fnv(&buf))
}

/// How far the index is, for whoever shows it.
#[derive(Debug, Default)]
pub struct Progress {
    /// Another sessy is indexing; this one goes on when that's done.
    pub waiting: AtomicBool,
    /// Bytes to read, and read.
    pub total: AtomicU64,
    pub done: AtomicU64,
}

impl Progress {
    pub fn percent(&self) -> u64 {
        let total = self.total.load(Ordering::Relaxed).max(1);
        (self.done.load(Ordering::Relaxed) * 100 / total).min(100)
    }
}

/// The sessions known so far.
pub struct Update {
    /// Newest first.
    pub sessions: Vec<SessionMeta>,
    pub text: TextCache,
    /// Nothing more to come.
    pub finished: bool,
    /// Why the cache can't be written; what a conversation says can't be
    /// searched then.
    pub error: Option<String>,
}

/// Where the transcripts and the cache are.
#[derive(Debug, Clone)]
pub struct Index {
    projects: PathBuf,
    cache: PathBuf,
    /// Bytes of a file read at a time.
    batch: usize,
    /// How often what's read so far is saved.
    save_every: Duration,
}

impl Default for Index {
    fn default() -> Self {
        Self { projects: claude_projects_dir(), cache: index_dir(), batch: 8 << 20, save_every: Duration::from_secs(3) }
    }
}

impl Index {
    /// The sessions as of the last run.
    pub fn cached(&self) -> Option<Update> {
        // Another instance may move the text to a new file between reading
        // the one and opening the other.
        (0..3).find_map(|_| {
            let cache = Cache::read(&self.cache)?;
            let text = TextCache::open(&text_path(&self.cache, cache.text_id));
            (text.len() >= cache.text_len).then(|| Update {
                sessions: cache.sessions(),
                text,
                finished: false,
                error: None,
            })
        })
    }

    /// The cache folder holds an index only versions before 1.7 can read.
    pub fn is_from_an_older_version(&self) -> bool {
        self.cache.join("index.bin").exists() && !self.cache.join(INDEX_FILE).exists()
    }

    /// Bring the index up to date (from nothing, with `rebuild`), giving
    /// `publish` the sessions every so often, and at the end. Once `stop` is
    /// set it saves what it has and returns.
    pub fn refresh(
        &self,
        rebuild: bool,
        progress: &Progress,
        stop: &AtomicBool,
        publish: &mut dyn FnMut(Update),
    ) {
        let lock = lock_cache(&self.cache, progress);
        let files = self.files().or_else(|| self.projects_removed().then(Vec::new));
        let Some(files) = files else {
            // The projects folder can't be read: nothing to list, and nothing
            // to save either; an empty index would throw the cache away.
            publish(Update {
                sessions: Vec::new(),
                text: TextCache::default(),
                finished: true,
                error: None,
            });
            return;
        };
        let mut run = Run::start(self, rebuild, lock.as_ref().err());
        let jobs = run.plan(files);
        progress.total.store(jobs.iter().map(|j| j.bytes).sum(), Ordering::Relaxed);
        run.read(&jobs, progress, stop, publish);
        if stop.load(Ordering::Relaxed) {
            run.save();
            return;
        }
        run.tidy();
        publish(run.update(true));
    }

    /// The projects folder is gone from a Claude folder that's still there:
    /// every transcript was removed, and what they said goes from the cache
    /// too. (Not when it can't be reached: another disk, permissions.)
    fn projects_removed(&self) -> bool {
        fs::symlink_metadata(&self.projects).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            && self.projects.parent().is_some_and(Path::is_dir)
    }

    /// Every session's transcript, newest first, with its subagents'.
    /// `None` without a projects folder.
    fn files(&self) -> Option<Vec<Found>> {
        // Links to folders elsewhere count too, unless what they lead to is
        // listed already.
        let mut projects: Vec<(bool, PathBuf)> = fs::read_dir(&self.projects)
            .ok()?
            .flatten()
            .map(|p| (p.file_type().is_ok_and(|t| t.is_symlink()), p.path()))
            .filter(|(linked, path)| !linked || path.is_dir())
            .collect();
        projects.sort();
        let any_linked = projects.iter().any(|(linked, _)| *linked);
        let mut listed = std::collections::HashSet::new();
        let mut paths: Vec<PathBuf> = Vec::new();
        for (_, project) in projects {
            if any_linked && !fs::canonicalize(&project).is_ok_and(|real| listed.insert(real)) {
                continue;
            }
            if let Ok(files) = fs::read_dir(project) {
                // (The cache can't hold a path that isn't text.)
                paths.extend(
                    files
                        .flatten()
                        .map(|f| f.path())
                        .filter(|p| is_session_file(p) && p.to_str().is_some()),
                );
            }
        }
        let mut files: Vec<Found> = paths
            .into_par_iter()
            .filter_map(|path| {
                let meta = fs::metadata(&path).ok().filter(|m| m.is_file())?;
                Some(Found {
                    size: meta.len(),
                    mtime: crate::subagents::mtime_nanos(&meta),
                    subagents: crate::subagents::list(&path),
                    path,
                })
            })
            .collect();
        files.sort_by_key(|f| std::cmp::Reverse(f.mtime));
        Some(files)
    }
}

/// A session's files as they are on disk.
struct Found {
    path: PathBuf,
    size: u64,
    mtime: i64,
    subagents: Vec<SubagentFile>,
}

/// A transcript file with something new in it.
struct Job {
    /// Whose it is: the entry, and which of its subagents (`None`: its own).
    entry: usize,
    subagent: Option<usize>,
    path: PathBuf,
    /// Where to read on from, and the hash of what comes before that.
    from: u64,
    check: u64,
    /// How much there is to read.
    bytes: u64,
    /// Where the session's scan stopped (not needed for a subagent's file).
    scanner: Scanner,
}

/// What was read of a job's file since the last part.
struct Part {
    entry: usize,
    subagent: Option<usize>,
    text: String,
    /// `None` when nothing (more) could be read.
    read_to: Option<ReadTo>,
    /// Bytes this accounts for, for the progress shown.
    bytes: u64,
    complete: bool,
}

struct ReadTo {
    scanned: u64,
    check: u64,
    scanner: Scanner,
}

/// One go at bringing the cache up to date, holding its lock.
struct Run {
    dir: PathBuf,
    batch: usize,
    save_every: Duration,
    cache: Cache,
    /// `None` once writing failed: `error` says why, and nothing more is
    /// saved.
    writer: Option<TextWriter>,
    error: Option<String>,
    /// Differs from what's on disk.
    changed: bool,
}

impl Run {
    /// `no_lock`: why the cache isn't this instance's to write.
    fn start(index: &Index, rebuild: bool, no_lock: Option<&std::io::Error>) -> Self {
        let dir = index.cache.clone();
        let (batch, save_every) = (index.batch, index.save_every);
        if let Some(e) = no_lock {
            let cache = Cache::read(&dir).filter(|_| !rebuild).unwrap_or_default();
            return Self { dir, batch, save_every, cache, writer: None, error: Some(e.to_string()), changed: true };
        }
        let known = (!rebuild).then(|| Cache::read(&dir)).flatten().and_then(|cache| {
            let path = text_path(&dir, cache.text_id);
            let whole = fs::metadata(&path).is_ok_and(|m| m.len() >= cache.text_len);
            let writer = whole.then(|| TextWriter::open(&path, cache.text_len).ok()).flatten()?;
            Some((cache, writer))
        });
        let (cache, writer, error, changed) = match known {
            Some((cache, writer)) => (cache, Some(writer), None, false),
            None => {
                let text_id = new_text_id();
                let cache = Cache { text_id, ..Default::default() };
                match TextWriter::create(&text_path(&dir, text_id)) {
                    Ok(writer) => (cache, Some(writer), None, true),
                    Err(e) => (cache, None, Some(e.to_string()), true),
                }
            }
        };
        Self { dir, batch, save_every, cache, writer, error, changed }
    }

    /// Match the cache up with the files there are now. Returns what has to
    /// be read: the sessions' own transcripts first (the list needs those),
    /// newest first, then their subagents' (only searching does).
    fn plan(&mut self, files: Vec<Found>) -> Vec<Job> {
        let mut known: HashMap<PathBuf, Entry> = std::mem::take(&mut self.cache.entries)
            .into_iter()
            .map(|e| (e.path.clone(), e))
            .collect();
        let dead = &mut self.cache.dead;
        let mut own_jobs = Vec::new();
        let mut subagent_jobs = Vec::new();
        for (i, file) in files.into_iter().enumerate() {
            let mut entry = known.remove(&file.path).unwrap_or_default();
            entry.path = file.path;
            if entry.own.needs_reading(&entry.path, file.size, file.mtime, dead) {
                if entry.own.scanned == 0 {
                    entry.scanner = Scanner::default();
                }
                own_jobs.push(Job {
                    entry: i,
                    subagent: None,
                    path: entry.path.clone(),
                    from: entry.own.scanned,
                    check: entry.own.check,
                    bytes: file.size - entry.own.scanned,
                    scanner: entry.scanner.clone(),
                });
            }
            let mut subagents: HashMap<String, Subagent> = std::mem::take(&mut entry.subagents)
                .into_iter()
                .map(|s| (s.name.clone(), s))
                .collect();
            for (n, found) in file.subagents.into_iter().enumerate() {
                let mut subagent = subagents.remove(&found.name).unwrap_or_default();
                subagent.name = found.name;
                if subagent.stamp != found.meta {
                    subagent.stamp = found.meta;
                    subagent.description = crate::subagents::description(&found.path);
                    self.changed = true;
                }
                if subagent.source.needs_reading(&found.path, found.size, found.mtime, dead) {
                    subagent_jobs.push(Job {
                        entry: i,
                        subagent: Some(n),
                        path: found.path,
                        from: subagent.source.scanned,
                        check: subagent.source.check,
                        bytes: found.size - subagent.source.scanned,
                        scanner: Scanner::default(),
                    });
                }
                entry.subagents.push(subagent);
            }
            for gone in subagents.into_values() {
                dead.extend(gone.source.text);
                self.changed = true;
            }
            self.cache.entries.push(entry);
        }
        for gone in known.into_values() {
            dead.extend(gone.sources().flat_map(|s| s.text.iter().copied()));
            self.changed = true;
        }
        own_jobs.append(&mut subagent_jobs);
        own_jobs
    }

    /// Read `jobs`, several at once, putting what they say in the cache.
    fn read(
        &mut self,
        jobs: &[Job],
        progress: &Progress,
        stop: &AtomicBool,
        publish: &mut dyn FnMut(Update),
    ) {
        /// How often to show what's there.
        const PUBLISH: Duration = Duration::from_millis(500);
        if jobs.is_empty() {
            return;
        }
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
        // A big file's lines are shared out over a pool of their own, so a
        // search meanwhile doesn't queue behind them.
        let pool = jobs
            .iter()
            .any(|j| j.bytes as usize > SHARE_OUT)
            .then(|| rayon::ThreadPoolBuilder::new().num_threads(threads).build().ok())
            .flatten();
        let next = AtomicUsize::new(0);
        let batch = self.batch;
        std::thread::scope(|scope| {
            // Bounded: reading waits when writing can't keep up, instead of
            // filling the memory.
            let (tx, rx) = mpsc::sync_channel::<Part>(threads);
            for _ in 0..threads.min(jobs.len()) {
                let tx = tx.clone();
                let (next, pool) = (&next, pool.as_ref());
                scope.spawn(move || {
                    while let Some(job) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let mut send = |part| !stop.load(Ordering::Relaxed) && tx.send(part).is_ok();
                        let read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            read_job(job, batch, pool, &mut send)
                        }));
                        // A transcript that trips a parser bug keeps what was
                        // read of it, and isn't tried again until it grows.
                        if read.is_err() {
                            send(Part::nothing(job, true));
                        }
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                    }
                });
            }
            drop(tx);
            let mut published = Instant::now();
            let mut saved = Instant::now();
            for part in rx {
                progress.done.fetch_add(part.bytes, Ordering::Relaxed);
                self.take(part);
                if published.elapsed() >= PUBLISH {
                    publish(self.update(false));
                    published = Instant::now();
                }
                if saved.elapsed() >= self.save_every {
                    self.save();
                    saved = Instant::now();
                }
            }
        });
    }

    fn take(&mut self, part: Part) {
        self.changed = true;
        let span = match self.writer.as_mut().map(|w| w.append(part.text.as_bytes())) {
            Some(Ok(span)) => span,
            Some(Err(e)) => {
                self.error = Some(e.to_string());
                self.writer = None;
                Span::default()
            }
            None => Span::default(),
        };
        let Some(entry) = self.cache.entries.get_mut(part.entry) else {
            return;
        };
        let source = match part.subagent {
            None => &mut entry.own,
            Some(n) => match entry.subagents.get_mut(n) {
                Some(s) => &mut s.source,
                None => return,
            },
        };
        push_span(&mut source.text, span);
        source.complete = part.complete;
        if let Some(to) = part.read_to {
            source.scanned = to.scanned;
            source.check = to.check;
            if part.subagent.is_none() {
                entry.scanner = to.scanner;
            }
        }
    }

    fn update(&self, finished: bool) -> Update {
        let text = match &self.writer {
            Some(_) => TextCache::open(&text_path(&self.dir, self.cache.text_id)),
            None => TextCache::default(),
        };
        Update { sessions: self.cache.sessions(), text, finished, error: self.error.clone() }
    }

    /// Write the index to disk, the text it points to first. Returns whether
    /// what's on disk is current.
    fn save(&mut self) -> bool {
        let Some(writer) = &self.writer else {
            return false;
        };
        if !self.changed {
            return true;
        }
        self.cache.text_len = writer.end();
        match writer.sync().and_then(|()| self.cache.write(&self.dir)) {
            Ok(()) => {
                self.changed = false;
                true
            }
            Err(e) => {
                // The next start reads this again. (And cuts the text file
                // back to what was saved, so it can't be read from here.)
                self.error = Some(e.to_string());
                self.writer = None;
                false
            }
        }
    }

    /// Everything is read: get rid of the text of deleted and rewritten
    /// transcripts, save, and remove files no longer used.
    fn tidy(&mut self) {
        /// Stale text put up with, whatever the size of the rest.
        const SPARE: u64 = 1 << 20;
        let live: u64 =
            self.cache.entries.iter().flat_map(Entry::sources).flat_map(|s| &s.text).map(|s| s.len).sum();
        let end = self.writer.as_ref().map_or(0, TextWriter::end);
        let compacted = end.saturating_sub(live) > SPARE.max(live / 2) && self.compact().is_ok();
        if !compacted && !self.cache.dead.is_empty() {
            // Saved first: once the text is wiped, nothing may point to it.
            self.changed = true;
            if !self.save() {
                return;
            }
            let dead = std::mem::take(&mut self.cache.dead);
            let wiped = self
                .writer
                .as_mut()
                .is_some_and(|w| dead.iter().all(|&span| w.wipe(span).is_ok()));
            if !wiped {
                self.cache.dead = dead;
            }
            self.changed = true;
        }
        if self.save() {
            self.remove_unused_files();
        }
    }

    /// Copy the text in use to a new file, without the gaps.
    fn compact(&mut self) -> std::io::Result<()> {
        let old = TextCache::open(&text_path(&self.dir, self.cache.text_id));
        // Not readable just now: copying would lose all of it.
        if old.len() < self.writer.as_ref().map_or(0, TextWriter::end) {
            return Err(std::io::Error::other("the text can't be read"));
        }
        let text_id = new_text_id();
        let path = text_path(&self.dir, text_id);
        let copy = || -> std::io::Result<(TextWriter, Vec<Vec<Span>>)> {
            let mut writer = TextWriter::create(&path)?;
            let mut moved = Vec::new();
            for source in self.cache.entries.iter().flat_map(Entry::sources) {
                let mut spans = Vec::new();
                for &span in &source.text {
                    push_span(&mut spans, writer.append(old.slice(span))?);
                }
                moved.push(spans);
            }
            Ok((writer, moved))
        };
        match copy() {
            Ok((writer, moved)) => {
                let sources = self.cache.entries.iter_mut().flat_map(Entry::sources_mut);
                for (source, spans) in sources.zip(moved) {
                    source.text = spans;
                }
                self.cache.text_id = text_id;
                self.cache.dead.clear();
                self.writer = Some(writer);
                self.changed = true;
                Ok(())
            }
            Err(e) => {
                let _ = fs::remove_file(&path);
                Err(e)
            }
        }
    }

    /// Text files the index doesn't use, the cache of versions before 1.7,
    /// and temp files a killed instance left (over an hour old: a live one is
    /// seconds old).
    fn remove_unused_files(&self) {
        const BEFORE_1_7: &[&str] = &["index.bin", "resume.bin", "text.bin"];
        let in_use = text_path(&self.dir, self.cache.text_id);
        let Ok(files) = fs::read_dir(&self.dir) else {
            return;
        };
        for file in files.flatten() {
            let path = file.path();
            let name = file.file_name();
            let name = name.to_string_lossy();
            let unused = name.starts_with("search-") && name.ends_with(".bin") && path != in_use;
            let old = || {
                let age = file.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
                age.is_some_and(|age| age > Duration::from_secs(3600))
            };
            if unused || BEFORE_1_7.contains(&name.as_ref()) || (name.ends_with(".tmp") && old()) {
                // (Refused on Windows while another instance has it mapped;
                // the next start tries again.)
                let _ = fs::remove_file(path);
            }
        }
    }
}

impl Part {
    fn nothing(job: &Job, complete: bool) -> Self {
        Part {
            entry: job.entry,
            subagent: job.subagent,
            text: String::new(),
            read_to: None,
            bytes: 0,
            complete,
        }
    }
}

/// Batches from this size on are parsed by several threads.
const SHARE_OUT: usize = 1 << 20;

/// Read what's new in a job's file, `batch` bytes at a time, until its end
/// or until `send` says no.
fn read_job(job: &Job, batch: usize, pool: Option<&rayon::ThreadPool>, send: &mut dyn FnMut(Part) -> bool) {
    let mut scanner = job.scanner.clone();
    let mut scanned = job.from;
    // Read, but not a whole line yet.
    let mut buf: Vec<u8> = Vec::with_capacity(batch.min(job.bytes as usize) + 1);
    let Ok(mut file) = File::open(&job.path) else {
        send(Part::nothing(job, false));
        return;
    };
    // Still the file that was looked at? If it was rewritten since, the next
    // start notices the same way and reads it from the beginning.
    if scanned > 0 && tail_check(&mut file, scanned) != Some(job.check) {
        send(Part::nothing(job, false));
        return;
    }
    loop {
        let had = buf.len();
        let read = file
            .seek(SeekFrom::Start(scanned + had as u64))
            .and_then(|_| (&file).take(batch as u64).read_to_end(&mut buf));
        let Ok(read) = read else {
            send(Part::nothing(job, false));
            return;
        };
        let at_end = read < batch;
        let mut whole = memchr::memrchr(b'\n', &buf[had..]).map_or(0, |i| had + i + 1);
        // A last line without a newline is still being written, unless it's
        // whole JSON already: then the file just doesn't end in one.
        if at_end && whole < buf.len() && crate::parser::is_whole_entry(&buf[whole..]) {
            whole = buf.len();
        }
        if whole == 0 && !at_end {
            continue;
        }
        let lines: Vec<&[u8]> = buf[..whole].split(|&b| b == b'\n').filter(|l| !l.is_empty()).collect();
        let own = job.subagent.is_none();
        let parse = |lines: &[&[u8]]| -> (String, Vec<Digest>) {
            let mut text = String::new();
            let mut digests = Vec::new();
            for line in lines {
                if own {
                    digests.extend(crate::parser::digest(line, &mut text));
                } else {
                    crate::parser::subagent_text(line, &mut text);
                }
            }
            (text, digests)
        };
        let parsed = match pool {
            Some(pool) if whole >= SHARE_OUT => {
                let share = lines.len().div_ceil(pool.current_num_threads() * 4).max(1);
                pool.install(|| lines.par_chunks(share).map(parse).collect())
            }
            _ => vec![parse(&lines)],
        };
        // In one piece: many small writes are slow on a busy disk.
        let mut text = String::with_capacity(parsed.iter().map(|(t, _)| t.len()).sum());
        for (t, digests) in parsed {
            text.push_str(&t);
            for digest in digests {
                scanner.apply(digest);
            }
        }
        scanned += whole as u64;
        buf.drain(..whole);
        let Some(check) = tail_check(&mut file, scanned) else {
            // It was cut shorter meanwhile: the next start sees to it.
            send(Part::nothing(job, false));
            return;
        };
        let part = Part {
            entry: job.entry,
            subagent: job.subagent,
            text,
            read_to: Some(ReadTo { scanned, check, scanner: scanner.clone() }),
            bytes: whole as u64,
            complete: at_end,
        };
        if !send(part) || at_end {
            return;
        }
    }
}

/// Brings the index up to date on a thread of its own.
pub struct Indexer {
    updates: mpsc::Receiver<Update>,
    pub progress: Arc<Progress>,
    stop: Arc<AtomicBool>,
    running: bool,
}

impl Indexer {
    pub fn start(index: Index, rebuild: bool) -> Self {
        let (tx, updates) = mpsc::channel();
        let progress = Arc::new(Progress::default());
        let stop = Arc::new(AtomicBool::new(false));
        let (thread_progress, thread_stop) = (progress.clone(), stop.clone());
        // (Without a thread the channel closes, and the cached list stays.)
        let _ = std::thread::Builder::new().name("index".to_string()).spawn(move || {
            index.refresh(rebuild, &thread_progress, &thread_stop, &mut |update| {
                let _ = tx.send(update);
            });
        });
        Self { updates, progress, stop, running: true }
    }

    /// Whether more is to come.
    pub fn running(&self) -> bool {
        self.running
    }

    /// The newest update that has come in since the last look.
    pub fn poll(&mut self) -> Option<Update> {
        self.wait(Duration::ZERO)
    }

    /// Wait until it's done, but no longer than `limit`; the newest update
    /// by then.
    pub fn wait(&mut self, limit: Duration) -> Option<Update> {
        let deadline = Instant::now() + limit;
        let mut newest = None;
        while self.running {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.updates.recv_timeout(left) {
                Ok(update) => {
                    self.running = !update.finished;
                    newest = Some(update);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => self.running = false,
            }
        }
        newest
    }

    /// sessy is closing: have it save what it has read, waiting for that up
    /// to `limit`.
    pub fn stop(self, limit: Duration) {
        self.stop.store(true, Ordering::Relaxed);
        if self.progress.waiting.load(Ordering::Relaxed) {
            return;
        }
        let deadline = Instant::now() + limit;
        // The thread drops its end of the channel when it's done.
        while let Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) =
            self.updates.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            if Instant::now() >= deadline {
                break;
            }
        }
    }
}

/// Held while one sessy instance brings the cache up to date, so two never
/// write to it at once. Released when dropped.
struct CacheLock {
    _file: File,
}

/// The file system has no locks (some network ones): then instances simply
/// don't wait for each other.
#[cfg(unix)]
fn unsupported(e: &std::io::Error) -> bool {
    let codes = [libc::ENOTSUP, libc::EOPNOTSUPP, libc::ENOLCK, libc::ENOSYS, libc::EINVAL];
    e.raw_os_error().is_some_and(|code| codes.contains(&code))
}

/// Wait for the lock. An error when there can't be one, and then the cache
/// isn't written: it may be another instance's right now.
#[cfg(unix)]
fn lock_cache(dir: &Path, progress: &Progress) -> std::io::Result<CacheLock> {
    use std::os::unix::io::AsRawFd;
    let file = lock_file().open(dir.join("index.lock"))?;
    // SAFETY: flock on a descriptor that's open for as long as the lock.
    let flock = |how| match unsafe { libc::flock(file.as_raw_fd(), how) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    };
    let mut locked = flock(libc::LOCK_EX | libc::LOCK_NB);
    if locked.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock) {
        progress.waiting.store(true, Ordering::Relaxed);
        locked = flock(libc::LOCK_EX);
        while locked.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::Interrupted) {
            locked = flock(libc::LOCK_EX);
        }
        progress.waiting.store(false, Ordering::Relaxed);
    }
    match locked {
        Err(e) if !unsupported(&e) => Err(e),
        _ => Ok(CacheLock { _file: file }),
    }
}

/// Windows lets one instance at a time have the file open.
#[cfg(windows)]
fn lock_cache(dir: &Path, progress: &Progress) -> std::io::Result<CacheLock> {
    use std::os::windows::fs::OpenOptionsExt;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let file = loop {
        match lock_file().share_mode(0).open(dir.join("index.lock")) {
            Ok(file) => break Ok(CacheLock { _file: file }),
            Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => {
                progress.waiting.store(true, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => break Err(e),
        }
    };
    progress.waiting.store(false, Ordering::Relaxed);
    file
}

fn lock_file() -> fs::OpenOptions {
    let mut options = crate::cache_dir::private_file();
    options.create(true).truncate(false).write(true);
    options
}

pub fn parse_recent_filter(s: &str) -> Option<u64> {
    let s = s.trim();
    let unit = s.chars().last()?;
    let num_str = &s[..s.len() - unit.len_utf8()];
    let num: u64 = num_str.parse().ok()?;
    let unit_secs: u64 = match unit {
        'h' => 3600,
        'd' => 86400,
        'w' => 7 * 86400,
        'm' => 30 * 86400,
        _ => return None,
    };
    // Reject absurd windows instead of overflowing into a bogus cutoff.
    num.checked_mul(unit_secs).filter(|&secs| secs <= i64::MAX as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A projects folder with one project, and a cache folder.
    struct Place {
        _dir: tempfile::TempDir,
        index: Index,
        project: PathBuf,
    }

    impl Place {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let index = Index {
                projects: dir.path().join("projects"),
                cache: dir.path().join("cache"),
                batch: 8 << 20,
                save_every: Duration::from_secs(3),
            };
            let project = index.projects.join("-work-app");
            fs::create_dir_all(&project).unwrap();
            fs::create_dir_all(&index.cache).unwrap();
            Self { _dir: dir, index, project }
        }

        fn refresh(&self) -> Update {
            let mut last = None;
            self.index.refresh(false, &Progress::default(), &AtomicBool::new(false), &mut |u| last = Some(u));
            let last = last.unwrap();
            assert!(last.finished && last.error.is_none());
            last
        }

        fn transcript(&self, id: &str) -> PathBuf {
            self.project.join(format!("{}.jsonl", id))
        }

        fn write(&self, id: &str, body: &str) {
            fs::write(self.transcript(id), body).unwrap();
        }

        fn subagent(&self, session: &str, name: &str) -> PathBuf {
            let dir = self.project.join(session).join("subagents");
            fs::create_dir_all(&dir).unwrap();
            dir.join(name)
        }

        /// The cache folder's files whose names start with `prefix`.
        fn cached(&self, prefix: &str) -> Vec<PathBuf> {
            let files = fs::read_dir(&self.index.cache).unwrap().flatten().map(|f| f.path());
            files.filter(|p| p.file_name().unwrap().to_string_lossy().starts_with(prefix)).collect()
        }

        fn text_len(&self) -> u64 {
            fs::metadata(&self.cached("search-")[0]).unwrap().len()
        }
    }

    fn turn(text: &str) -> String {
        serde_json::json!({"type": "user", "timestamp": "2026-11-10T11:00:00Z", "cwd": "/work/app",
                           "message": {"content": text}})
        .to_string()
            + "\n"
    }

    fn reply(text: &str) -> String {
        serde_json::json!({"type": "assistant", "isSidechain": true,
                           "message": {"content": [{"type": "text", "text": text}]}})
        .to_string()
            + "\n"
    }

    fn append(path: &Path, text: &str) {
        let mut f = fs::OpenOptions::new().append(true).create(true).open(path).unwrap();
        f.write_all(text.as_bytes()).unwrap();
        let later = std::time::SystemTime::now() + Duration::from_secs(10);
        f.set_modified(later).unwrap();
    }

    fn session<'a>(u: &'a Update, id: &str) -> &'a SessionMeta {
        u.sessions.iter().find(|s| s.id == id).unwrap()
    }

    fn text(u: &Update, spans: &[Span]) -> String {
        String::from_utf8(u.text.slices(spans).concat()).unwrap()
    }

    fn own_text(u: &Update, id: &str) -> String {
        text(u, &session(u, id).text)
    }

    fn fixture(name: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name);
        fs::read_to_string(path).unwrap()
    }

    #[test]
    fn sessions_are_listed_with_what_their_transcripts_say() {
        let place = Place::new();
        place.write("simple", &fixture("simple_session.jsonl"));
        place.write("modern", &fixture("modern_session.jsonl"));
        place.write("empty", &fixture("empty_session.jsonl"));
        place.write("agent-a5c3", &turn("an old subagent"));
        fs::write(place.project.join("notes.txt"), "").unwrap();
        let u = place.refresh();
        assert_eq!(u.sessions.len(), 2, "not the empty one, nor what isn't a session");
        let s = session(&u, "simple");
        assert_eq!(s.title, "build a cool thing");
        assert_eq!(s.title_lc, "build a cool thing");
        assert_eq!(s.last_message, "looks good, ship it");
        assert_eq!(s.branch_lc, "main");
        assert!(s.duration_secs > 0);
        assert!(own_text(&u, "simple").contains("build a cool thing"));
        let s = session(&u, "modern");
        // No /rename and no slug: the AI title becomes the headline.
        assert_eq!(s.name, "Add JWT login endpoint");
        assert_eq!(s.message_count, 2);
        assert_eq!(s.permission_mode, "plan");
        assert_eq!(s.cc_version, "2.1.0");
        assert!(s.changed_files_lc.contains("src/auth.rs"));
        assert!(s.skills.contains(&"brainstorming".to_string()));
    }

    #[test]
    fn the_next_start_lists_the_same_from_the_cache_and_writes_nothing() {
        let place = Place::new();
        place.write("a", &turn("alpha words"));
        place.write("b", &turn("bravo words"));
        append(&place.subagent("a", "agent-x.jsonl"), &reply("Looked at charlie"));
        let first = place.refresh();
        let cached = place.index.cached().unwrap();
        assert_eq!(own_text(&cached, "a"), "alpha words\n");
        assert_eq!(text(&cached, &session(&cached, "a").subagents[0].text), "looked at charlie\n");
        assert_eq!(cached.sessions.len(), first.sessions.len());

        let index_file = place.index.cache.join(INDEX_FILE);
        let written = fs::metadata(&index_file).unwrap().modified().unwrap();
        let len = place.text_len();
        let again = place.refresh();
        assert_eq!(own_text(&again, "b"), "bravo words\n");
        assert_eq!(fs::metadata(&index_file).unwrap().modified().unwrap(), written);
        assert_eq!(place.text_len(), len);
    }

    #[test]
    fn only_what_is_new_is_read_and_written() {
        let place = Place::new();
        // Longer than the 4 KB the check for a rewritten file covers.
        let filler: String = (0..40).map(|i| turn(&format!("filler {} {}", i, "x".repeat(100)))).collect();
        place.write("a", &(turn("first ask") + &filler));
        let one = place.subagent("a", "agent-1.jsonl");
        let two = place.subagent("a", "agent-2.jsonl");
        fs::write(&one, reply("subagent one") + &reply(&"y".repeat(5000))).unwrap();
        fs::write(&two, reply("subagent two")).unwrap();
        place.refresh();
        let len = place.text_len();

        // The first prompt edited in place (same length): a whole read would
        // see it, carrying on doesn't. That's how this tells the two apart.
        let body = fs::read_to_string(place.transcript("a")).unwrap().replacen("first ask", "FIRST ASK", 1);
        place.write("a", &body);
        append(&place.transcript("a"), &turn("second ask"));
        append(&one, &reply("one more"));
        let u = place.refresh();
        let s = session(&u, "a");
        assert_eq!(s.title, "first ask", "carried on, not read again");
        assert_eq!(s.last_message, "second ask");
        assert_eq!(s.message_count, 42);
        let t = own_text(&u, "a");
        assert!(t.starts_with("first ask\n") && t.ends_with("second ask\n"), "old text, then the new");
        assert!(text(&u, &s.subagents[0].text).ends_with("yyy\none more\n"));
        assert_eq!(text(&u, &s.subagents[1].text), "subagent two\n");
        let new = "second ask\n".len() + "one more\n".len();
        assert_eq!(place.text_len(), len + new as u64, "only the new lines' text is added");
    }

    #[test]
    fn a_rewritten_transcript_is_read_again_and_its_old_text_wiped() {
        let place = Place::new();
        place.write("a", &(turn("the old secret") + &turn("and more")));
        place.write("b", &turn("bravo"));
        place.refresh();
        place.write("a", &(turn("a new start") + &turn("and more, longer than it was")));
        let u = place.refresh();
        assert_eq!(own_text(&u, "a"), "a new start\nand more, longer than it was\n");
        assert_eq!(session(&u, "a").message_count, 2);
        assert_eq!(own_text(&u, "b"), "bravo\n");
        let bytes = fs::read(&place.cached("search-")[0]).unwrap();
        assert!(memchr::memmem::find(&bytes, b"secret").is_none());
    }

    #[test]
    fn the_text_of_a_deleted_session_is_wiped() {
        let place = Place::new();
        place.write("a", &turn("the secret"));
        append(&place.subagent("a", "agent-x.jsonl"), &reply("another secret"));
        place.write("b", &turn("bravo"));
        place.refresh();
        fs::remove_file(place.transcript("a")).unwrap();
        fs::remove_dir_all(place.project.join("a")).unwrap();
        let u = place.refresh();
        assert_eq!(u.sessions.len(), 1);
        assert_eq!(own_text(&u, "b"), "bravo\n");
        for file in place.cached("") {
            let bytes = fs::read(&file).unwrap();
            assert!(memchr::memmem::find(&bytes, b"secret").is_none(), "{:?}", file);
        }
        assert!(Cache::read(&place.index.cache).unwrap().dead.is_empty());
    }

    #[test]
    fn mostly_stale_text_is_dropped_from_the_file() {
        let place = Place::new();
        place.write("a", &turn(&"long text ".repeat(300_000)));
        place.write("b", &(turn("bravo") + &turn("charlie")));
        place.refresh();
        let before = place.cached("search-");
        place.write("a", &turn("tiny"));
        let u = place.refresh();
        assert_eq!(own_text(&u, "a"), "tiny\n");
        assert_eq!(own_text(&u, "b"), "bravo\ncharlie\n");
        assert_eq!(place.text_len(), "tiny\nbravo\ncharlie\n".len() as u64);
        let after = place.cached("search-");
        assert_eq!(after.len(), 1, "the old file is gone");
        assert_ne!(before, after);
        assert_eq!(own_text(&place.index.cached().unwrap(), "b"), "bravo\ncharlie\n");
    }

    #[test]
    fn a_file_rewritten_while_it_waits_to_be_read_is_not_mixed_up() {
        let place = Place::new();
        place.write("a", &(turn("old start") + &turn("old end")));
        place.refresh();
        append(&place.transcript("a"), &turn("more"));
        let mut run = Run::start(&place.index, false, None);
        let jobs = run.plan(place.index.files().unwrap());
        assert!(jobs[0].from > 0, "to be read on");
        let new: String = (0..20).map(|i| turn(&format!("new {}", i))).collect();
        place.write("a", &new);
        run.read(&jobs, &Progress::default(), &AtomicBool::new(false), &mut |_| {});
        assert!(run.save());
        drop(run);
        let u = place.refresh();
        let all: String = (0..20).map(|i| format!("new {}\n", i)).collect();
        assert_eq!(own_text(&u, "a"), all);
        assert_eq!(session(&u, "a").message_count, 20);
    }

    #[test]
    fn an_unfinished_last_line_is_counted_once_it_is_whole() {
        let place = Place::new();
        let whole = turn("half written");
        let (head, tail) = whole.split_at(whole.len() - 10);
        place.write("a", &(turn("first") + head));
        assert_eq!(session(&place.refresh(), "a").message_count, 1);
        append(&place.transcript("a"), tail);
        let u = place.refresh();
        assert_eq!(session(&u, "a").message_count, 2);
        assert_eq!(own_text(&u, "a"), "first\nhalf written\n");

        // A file that just doesn't end in a newline is read to its end.
        place.write("b", turn("no newline").trim_end());
        assert_eq!(own_text(&place.refresh(), "b"), "no newline\n");
        append(&place.transcript("b"), &("\n".to_string() + &turn("next")));
        assert_eq!(own_text(&place.refresh(), "b"), "no newline\nnext\n");
    }

    #[test]
    fn a_file_read_in_small_batches_says_the_same() {
        let mut place = Place::new();
        for name in ["complex_session", "current_format_session", "session_with_tickets"] {
            place.write(name, &fixture(&format!("{}.jsonl", name)));
        }
        let whole = place.refresh();
        for file in place.cached("") {
            fs::remove_file(file).unwrap();
        }
        place.index.batch = 50;
        let pieces = place.refresh();
        for s in &whole.sessions {
            let other = session(&pieces, &s.id);
            assert_eq!(own_text(&whole, &s.id), own_text(&pieces, &s.id));
            assert_eq!(
                (&s.title, &s.last_message, s.message_count, &s.tickets, s.timestamp),
                (&other.title, &other.last_message, other.message_count, &other.tickets, other.timestamp)
            );
        }
    }

    #[test]
    fn big_batches_shared_out_over_threads_keep_their_order() {
        let place = Place::new();
        let turns: Vec<String> = (0..3000).map(|i| format!("turn {} {}", i, "z".repeat(500))).collect();
        place.write("a", &turns.iter().map(|t| turn(t)).collect::<String>());
        let u = place.refresh();
        assert_eq!(own_text(&u, "a"), turns.join("\n") + "\n");
        assert_eq!(session(&u, "a").title, one_line_start(&turns[0]));
        assert_eq!(session(&u, "a").message_count, 3000);
    }

    fn one_line_start(text: &str) -> String {
        crate::parser::one_line(text, 200)
    }

    #[test]
    fn stopping_early_saves_what_was_read_and_the_next_start_goes_on() {
        let mut place = Place::new();
        place.index.batch = 200;
        let body: String = (0..500).map(|i| turn(&format!("turn {}", i))).collect();
        place.write("a", &body);
        let stop = AtomicBool::new(false);
        let progress = Progress::default();
        let read = std::thread::scope(|scope| {
            let done = scope.spawn(|| {
                place.index.refresh(false, &progress, &stop, &mut |_| {});
            });
            while progress.done.load(Ordering::Relaxed) == 0 && !done.is_finished() {
                std::hint::spin_loop();
            }
            stop.store(true, Ordering::Relaxed);
            done.join().unwrap();
            progress.done.load(Ordering::Relaxed)
        });
        assert!(read > 0);
        let cache = Cache::read(&place.index.cache).unwrap();
        assert_eq!(cache.entries[0].own.scanned, read, "kept");
        let u = place.refresh();
        assert_eq!(session(&u, "a").message_count, 500);
        let all: String = (0..500).map(|i| format!("turn {}\n", i)).collect();
        assert_eq!(own_text(&u, "a"), all);
    }

    #[test]
    fn what_is_read_after_a_save_is_saved_too() {
        let mut place = Place::new();
        place.index.batch = 100;
        place.index.save_every = Duration::ZERO;
        place.write("a", &(turn("one") + &turn("two") + &turn("three")));
        place.write("b", &turn("bravo"));
        place.refresh();
        let cached = place.index.cached().unwrap();
        assert_eq!(own_text(&cached, "a"), "one\ntwo\nthree\n");
        assert_eq!(cached.sessions.len(), 2);
        let progress = Progress::default();
        place.index.refresh(false, &progress, &AtomicBool::new(false), &mut |_| {});
        assert_eq!(progress.total.load(Ordering::Relaxed), 0, "nothing left to read");
    }

    #[test]
    fn a_damaged_or_foreign_cache_is_rebuilt() {
        let place = Place::new();
        place.write("a", &turn("alpha"));
        place.refresh();
        let file = place.index.cache.join(INDEX_FILE);
        let good = fs::read(&file).unwrap();
        let mut other_version = good.clone();
        other_version[8] ^= 0xff;
        // A length that isn't there: must not be allocated.
        let mut huge = good[..12].to_vec();
        huge.extend_from_slice(&[1, 1, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f]);
        for bad in [&good[..good.len() / 2], b"", b"junk", &other_version, &huge] {
            fs::write(&file, bad).unwrap();
            assert!(place.index.cached().is_none());
            assert_eq!(own_text(&place.refresh(), "a"), "alpha\n");
            assert_eq!(place.cached("search-").len(), 1);
        }
        // The text it points to is gone.
        fs::remove_file(&place.cached("search-")[0]).unwrap();
        assert!(place.index.cached().is_none());
        assert_eq!(own_text(&place.refresh(), "a"), "alpha\n");
    }

    #[test]
    fn a_missing_projects_folder_leaves_the_cache_alone() {
        let place = Place::new();
        place.write("a", &turn("alpha"));
        place.refresh();
        // The whole Claude folder isn't there: say, on a disk that's away.
        let mut index = place.index.clone();
        index.projects = place._dir.path().join("disk/projects");
        let mut last = None;
        index.refresh(false, &Progress::default(), &AtomicBool::new(false), &mut |u| last = Some(u));
        assert!(last.unwrap().sessions.is_empty());
        assert_eq!(own_text(&place.index.cached().unwrap(), "a"), "alpha\n");
        // Only the projects are gone: they were removed, and what they said
        // isn't kept.
        fs::remove_dir_all(&place.index.projects).unwrap();
        assert!(place.refresh().sessions.is_empty());
        let cached: Vec<u8> = place.cached("").iter().flat_map(|f| fs::read(f).unwrap()).collect();
        assert!(!cached.windows(5).any(|w| w == b"alpha"));
    }

    #[cfg(unix)]
    #[test]
    fn linked_project_folders_are_read_once() {
        let place = Place::new();
        place.write("a", &turn("alpha"));
        let elsewhere = place._dir.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        fs::write(elsewhere.join("b.jsonl"), turn("beta")).unwrap();
        let link = |to: &Path, name: &str| std::os::unix::fs::symlink(to, place.index.projects.join(name)).unwrap();
        link(&elsewhere, "-linked");
        link(&elsewhere, "-linked-again");
        link(&place.project, "-a-link-to-one-here");
        link(Path::new("nowhere"), "-broken");
        let u = place.refresh();
        let mut ids: Vec<&str> = u.sessions.iter().map(|s| s.id.as_str()).collect();
        ids.sort();
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(session(&u, "a").file_path, place.transcript("a"), "where it really is");
    }

    #[test]
    fn transcripts_set_aside_arent_sessions() {
        let place = Place::new();
        place.write("a", &turn("alpha"));
        place.write("a.orphaned-1794308400000-1f2e3d", &turn("alpha before"));
        assert_eq!(place.refresh().sessions.len(), 1);
    }

    #[test]
    fn a_moved_session_is_listed_where_it_is_now() {
        let place = Place::new();
        let api = turn("alpha").replace("/work/app", "/work/api");
        let moved = "{\"type\":\"relocated\",\"relocatedCwd\":\"/work/app\"}\n";
        place.write("a", &(api + moved));
        assert_eq!(session(&place.refresh(), "a").cwd, "/work/app");
    }

    #[test]
    fn without_a_lock_the_cache_is_only_read() {
        let place = Place::new();
        place.write("a", &turn("alpha"));
        place.refresh();
        // Nothing can be opened there as a file.
        fs::remove_file(place.index.cache.join("index.lock")).unwrap();
        fs::create_dir(place.index.cache.join("index.lock")).unwrap();
        let before = fs::read(place.index.cache.join(INDEX_FILE)).unwrap();
        place.write("b", &turn("beta"));
        let mut last = None;
        place.index.refresh(false, &Progress::default(), &AtomicBool::new(false), &mut |u| last = Some(u));
        let u = last.unwrap();
        assert!(u.finished && u.error.is_some(), "and it says so");
        assert_eq!(u.sessions.len(), 2, "both are listed");
        assert_eq!(fs::read(place.index.cache.join(INDEX_FILE)).unwrap(), before);
    }

    #[test]
    fn compacting_doesnt_lose_text_it_cant_read() {
        let place = Place::new();
        place.write("a", &turn("alpha"));
        place.write("b", &turn("beta"));
        place.refresh();
        let mut run = Run::start(&place.index, false, None);
        fs::write(&place.cached("search-")[0], "").unwrap();
        assert!(run.compact().is_err());
    }

    #[test]
    fn indexes_of_config_folders_that_are_gone_go_too() {
        let dir = tempfile::tempdir().unwrap();
        let (kept, gone) = (dir.path().join("config-1"), dir.path().join("config-2"));
        let other = dir.path().join("trash");
        for folder in [&kept, &gone, &other] {
            fs::create_dir(folder).unwrap();
        }
        fs::write(kept.join(CONFIG_PATH), dir.path().to_str().unwrap()).unwrap();
        fs::write(gone.join(CONFIG_PATH), dir.path().join("no-longer").to_str().unwrap()).unwrap();
        remove_indexes_of_gone_folders(dir.path());
        assert!(kept.exists() && other.exists() && !gone.exists());
    }

    #[test]
    fn files_of_older_versions_go_once_the_new_index_is_saved() {
        let place = Place::new();
        place.write("a", &turn("alpha"));
        for old in ["index.bin", "resume.bin", "text.bin", "bookmarks.json"] {
            fs::write(place.index.cache.join(old), "[]").unwrap();
        }
        assert!(place.index.is_from_an_older_version());
        place.refresh();
        assert!(!place.index.is_from_an_older_version());
        assert!(place.cached("text").is_empty() && place.cached("resume").is_empty());
        assert_eq!(place.cached("bookmarks").len(), 1, "pins stay");
    }

    #[cfg(unix)]
    #[test]
    fn what_the_transcripts_say_is_readable_by_the_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let place = Place::new();
        place.write("a", &turn("alpha"));
        place.refresh();
        for file in place.cached("s") {
            assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600, "{:?}", file);
        }
    }

    #[test]
    fn listed_date_is_the_last_activity_not_the_mtime() {
        let place = Place::new();
        // Bookkeeping appended weeks later, with no timestamp.
        place.write("a", &(turn("hello") + "{\"type\":\"last-prompt\",\"lastPrompt\":\"thanks\"}\n"));
        let last = crate::dates::parse_timestamp("2026-11-10T11:00:00Z").unwrap();
        assert_eq!(session(&place.refresh(), "a").timestamp, last);
    }

    #[test]
    fn a_description_written_later_is_noticed() {
        let place = Place::new();
        place.write("a", &turn("audit the index"));
        let sub = place.subagent("a", "agent-x.jsonl");
        fs::write(&sub, reply("Found a flock race")).unwrap();
        assert_eq!(session(&place.refresh(), "a").subagents[0].description, "");
        fs::write(sub.with_extension("meta.json"), r#"{"description":"Check the Locks"}"#).unwrap();
        let u = place.refresh();
        let s = &session(&u, "a").subagents[0];
        assert_eq!((s.description.as_str(), s.description_lc.as_str()), ("Check the Locks", "check the locks"));
        assert_eq!(text(&u, &s.text), "found a flock race\n");
        assert_eq!(session(&u, "a").message_count, 1, "a subagent's turns aren't the person's");
        assert_eq!(session(&place.index.cached().unwrap(), "a").subagents[0].description, "Check the Locks");
    }

    #[test]
    fn a_second_instance_waits_for_the_first() {
        let place = Place::new();
        place.write("a", &turn("alpha"));
        let lock = lock_cache(&place.index.cache, &Progress::default());
        let mut second = Indexer::start(place.index.clone(), false);
        assert!(second.wait(Duration::from_millis(100)).is_none());
        assert!(second.progress.waiting.load(Ordering::Relaxed));
        drop(lock);
        let u = second.wait(Duration::from_secs(20)).unwrap();
        assert!(!second.running());
        assert_eq!(own_text(&u, "a"), "alpha\n");
    }

    #[test]
    fn encoded_project_paths() {
        assert_eq!(encode_project_path("/Users/me/code/foo"), "-Users-me-code-foo");
        // Claude Code replaces every non-alphanumeric char, not just `/`.
        assert_eq!(
            encode_project_path("/Users/me/code/acme/web/.worktrees/abc-6370"),
            "-Users-me-code-acme-web--worktrees-abc-6370"
        );
        assert_eq!(encode_project_path("/srv/my_app.v2"), "-srv-my-app-v2");
        assert_eq!(encode_project_path("/home/ρώτα με"), "-home--------");
        // An emoji is two of what JavaScript counts.
        assert_eq!(encode_project_path("/w/🐢x"), "-w---x");
        assert!(is_project_folder("-srv-my-app-v2", "/srv/my_app.v2"));
        assert!(!is_project_folder("-srv-my-app", "/srv/my_app.v2"));
        let long = format!("/srv/{}", "x".repeat(300));
        let cut = &encode_project_path(&long)[..200];
        assert!(is_project_folder(&format!("{}-k3j2h1", cut), &long));
        assert!(!is_project_folder(cut, "/srv/x"));
    }

    #[test]
    fn recent_windows() {
        assert_eq!(parse_recent_filter("7d"), Some(7 * 86400));
        assert_eq!(parse_recent_filter("1h"), Some(3600));
        assert_eq!(parse_recent_filter("2w"), Some(14 * 86400));
        assert_eq!(parse_recent_filter("1m"), Some(30 * 86400));
        for bad in ["garbage", "d", "99999999999999999999d", "999999999999999w"] {
            assert_eq!(parse_recent_filter(bad), None);
        }
    }
}
