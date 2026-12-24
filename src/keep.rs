//! Pinned sessions outlive Claude Code's cleanup: each pinned transcript,
//! with its companion folder, has a second name here, `<state>/sessy/kept/
//! <project folder>/<id>.jsonl`. It's a hard link, the same file under two
//! names: it takes no space, is always up to date, and stays when Claude
//! Code deletes its own. The next start puts that back, if the dates show it
//! was the cleanup; else someone may have wanted it gone, and is asked. (To
//! another disk it's a copy, renewed when the original has changed.)

use crate::retention::Retention;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind::NotFound;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

#[derive(Debug, Clone)]
pub struct Keep {
    /// Where the kept ones are.
    root: PathBuf,
    projects: PathBuf,
    trash: PathBuf,
    /// Not where an organization says how long transcripts are kept.
    pub allowed: bool,
}

/// What a start found of the pinned sessions that are gone.
#[derive(Debug, Default, PartialEq)]
pub struct Gone {
    /// Deleted by the cleanup, and back now.
    pub back: usize,
    /// Deleted by the cleanup or by someone, or no longer pinned: the kept
    /// ones to ask about.
    pub unsure: Vec<PathBuf>,
    /// Moved to the trash, by an organization's rule.
    pub let_go: usize,
    /// Left as they are: an organization's settings may have a rule, and
    /// can't be read or leave it to a program.
    pub held: usize,
    /// Why some can't be put back.
    pub failed: Option<String>,
}

/// What came of an answer about a session that's gone.
#[derive(Debug, PartialEq)]
pub enum Settled {
    Back,
    LetGo,
    /// Another sessy was asked too, and got its answer first.
    Already,
}

impl Keep {
    /// For the current Claude folder.
    pub fn for_claude(retention: &Retention) -> Self {
        let state = crate::cache_dir::state_dir();
        let root = match crate::index::config_name() {
            None => state.join("kept"),
            Some(name) => state.join(format!("kept-{}", name)),
        };
        Self { allowed: !retention.managed, ..Self::new(root, crate::index::claude_projects_dir(), crate::trash::trash_dir()) }
    }

    pub fn new(root: PathBuf, projects: PathBuf, trash: PathBuf) -> Self {
        Self { root, projects, trash, allowed: true }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn kept(&self, transcript: &Path) -> Option<PathBuf> {
        let folder = transcript.parent()?.file_name()?;
        Some(self.root.join(folder).join(transcript.file_name()?))
    }

    /// Where the kept file `kept` belongs.
    fn original(&self, kept: &Path) -> Option<PathBuf> {
        Some(self.projects.join(kept.parent()?.file_name()?).join(kept.file_name()?))
    }

    /// Whether `transcript` is kept.
    pub fn has(&self, transcript: &Path) -> bool {
        self.allowed && self.kept(transcript).is_some_and(|kept| fs::symlink_metadata(kept).is_ok())
    }

    /// Keep `transcript` as it is now. True if it isn't the one that was kept
    /// until now, written on: that one is in the trash then.
    pub fn keep(&self, transcript: &Path) -> std::io::Result<bool> {
        let Some(kept) = self.kept(transcript).filter(|_| self.allowed) else {
            return Ok(false);
        };
        crate::cache_dir::create_private_dir(&self.root);
        // (By its date first: a copy isn't read again at each start.)
        let replaced = is_there(&kept)?
            && !same(&fs::symlink_metadata(&kept)?, &fs::symlink_metadata(transcript)?)
            && !goes_on(&kept, transcript)?;
        if replaced {
            let_go(&kept, &self.trash)?;
        }
        mirror(transcript, &kept, Existing::Replace)?;
        let companion = transcript.with_extension("");
        if companion.is_dir() {
            mirror(&companion, &kept.with_extension(""), Existing::Replace)?;
        }
        Ok(replaced)
    }

    /// Stop keeping `transcript`, which was deleted, and is in the trash as
    /// `trashed`.
    pub fn forget(&self, transcript: &Path, trashed: Option<&Path>) {
        match (self.kept(transcript), trashed) {
            (Some(kept), Some(trashed)) => self.drop_for(&kept, trashed),
            (Some(kept), None) => forget(&kept),
            _ => {}
        }
    }

    /// Stop keeping `kept`, as there's `other`; into the trash if there's
    /// something in it that `other` doesn't have.
    fn drop_for(&self, kept: &Path, other: &Path) {
        if goes_on(kept, other).unwrap_or(false) {
            forget(kept);
        } else if fs::symlink_metadata(kept).is_ok() {
            let _ = let_go(kept, &self.trash);
        } else if let Some(folder) = kept.parent() {
            let _ = fs::remove_dir(folder); // once it's empty
        }
    }

    /// The kept one, when it's all there is of `transcript`.
    pub fn last_one(&self, transcript: &Path) -> std::io::Result<Option<PathBuf>> {
        match self.kept(transcript) {
            Some(kept) if is_there(&kept)? && !is_there(transcript)? => Ok(Some(kept)),
            _ => Ok(None),
        }
    }

    /// Put `transcript` back if it was deleted while sessy was open. (Not
    /// against an organization's rule.)
    pub fn bring_back(&self, transcript: &Path) -> std::io::Result<()> {
        match self.last_one(transcript)? {
            Some(kept) if self.allowed => put_back(&kept, transcript),
            _ => Ok(()),
        }
    }

    /// Stop keeping `transcript`, which stays where it is. When the kept one
    /// is all there is, it's put back first; where that's not allowed it goes
    /// to the trash, and the answer is true.
    pub fn release(&self, transcript: &Path) -> std::io::Result<bool> {
        if !self.allowed && let Some(kept) = self.last_one(transcript)? {
            return let_go(&kept, &self.trash).map(|()| true);
        }
        self.bring_back(transcript)?;
        if let Some(kept) = self.kept(transcript) {
            self.drop_for(&kept, transcript);
        }
        Ok(false)
    }

    /// Whether some project folder has a session `id`.
    pub fn is_anywhere(&self, id: &str) -> bool {
        let name = format!("{}.jsonl", id);
        // (A folder can be a link to one.)
        let mut projects = fs::read_dir(&self.projects).into_iter().flatten().flatten();
        projects.any(|project| fs::symlink_metadata(project.path().join(&name)).is_ok())
    }

    /// Put back the pinned sessions Claude Code's cleanup has deleted, as if
    /// last used now, and let go of what's no longer to be kept. Nothing is
    /// done about what can't be told for certain. `pins` has to be all of
    /// them.
    pub fn start(&self, pins: &HashSet<String>, retention: &Retention) -> Gone {
        let mut gone = Gone::default();
        remove_leftovers(&self.root);
        // (Without it, on a disk that's away maybe, "gone" says nothing.)
        let Ok(projects) = fs::read_dir(&self.projects) else {
            return gone;
        };
        let projects: Vec<PathBuf> = projects.flatten().map(|p| p.path()).collect();
        for kept in subdirs(&self.root).iter().flat_map(|folder| files(folder)) {
            let (Some(name), Some(id)) = (kept.file_name(), kept.file_stem().and_then(OsStr::to_str)) else {
                continue;
            };
            let (Some(original), Ok(meta)) = (self.original(&kept), fs::symlink_metadata(&kept)) else {
                continue;
            };
            let pinned = pins.contains(id);
            // (Whatever the period: Claude Code has gone by it.)
            let ruled = retention.managed && retention.is_ruled(is_desktops(&kept));
            match is_there(&original) {
                Ok(true) => {
                    if !pinned || ruled {
                        self.drop_for(&kept, &original);
                    }
                    continue;
                }
                Ok(false) => {}
                // Not to be seen just now.
                Err(_) => continue,
            }
            // `/cd` moved it to another project, and it's to be kept from
            // there. (Not just any file with that ID: a copied project folder
            // has them too, and those go their own way.)
            let elsewhere = projects.iter().map(|project| project.join(name));
            if let Some(moved) = elsewhere.into_iter().find(|p| goes_on(&kept, p).unwrap_or(false)) {
                let unwanted = !pinned || ruled;
                if unwanted || (self.allowed && self.move_kept(&kept, &moved).is_ok()) {
                    forget(&kept);
                }
                continue;
            }
            if ruled {
                gone.let_go += usize::from(let_go(&kept, &self.trash).is_ok());
                continue;
            }
            if retention.managed {
                gone.held += 1;
                continue;
            }
            // `claude purge` takes the whole project folder. (There may be a
            // new one by now.)
            let has_folder = original.parent().is_some_and(|folder| is_older(folder, &meta));
            let age = age_when_deleted(&meta);
            let swept = retention
                .period(is_desktops(&kept))
                .zip(age)
                .is_some_and(|(days, age)| age >= Duration::from_secs((days as u64).saturating_mul(86400)));
            // (Not pinned: the file with the pins got lost, maybe.)
            if !(pinned && has_folder && swept) {
                gone.unsure.push(kept.clone());
                continue;
            }
            match put_back(&kept, &original) {
                Ok(()) => gone.back += 1,
                Err(e) => gone.failed = Some(e.to_string()),
            }
        }
        // Asked about in this order.
        let used = |kept: &PathBuf| fs::symlink_metadata(kept).and_then(|m| m.modified()).ok();
        gone.unsure.sort_by_cached_key(|kept| (std::cmp::Reverse(used(kept)), kept.clone()));
        gone
    }

    /// Keep `moved` instead of `kept`, which it was.
    fn move_kept(&self, kept: &Path, moved: &Path) -> std::io::Result<()> {
        self.keep(moved)?;
        let (from, to) = (kept.with_extension(""), self.kept(moved).map(|k| k.with_extension("")));
        match to {
            Some(to) if from.is_dir() => mirror(&from, &to, Existing::Leave),
            _ => Ok(()),
        }
    }

    /// The answer for one of `Gone::unsure`.
    pub fn settle(&self, kept: &Path, put_it_back: bool) -> std::io::Result<Settled> {
        let Some(original) = self.original(kept).filter(|_| is_there(kept).unwrap_or(true)) else {
            return Ok(Settled::Already);
        };
        if put_it_back {
            return put_back(kept, &original).map(|()| Settled::Back);
        }
        if is_there(&original)? {
            return Ok(Settled::Already);
        }
        let_go(kept, &self.trash).map(|()| Settled::LetGo)
    }
}

/// Whether there's something at `path`; an error when that can't be told.
fn is_there(path: &Path) -> std::io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether `other` is `kept`, or has all of it and went on from there.
fn goes_on(kept: &Path, other: &Path) -> std::io::Result<bool> {
    use std::io::{BufRead, BufReader};
    let (a, b) = (fs::symlink_metadata(kept)?, fs::symlink_metadata(other)?);
    if is_one_file(&a, &b) {
        return Ok(true);
    }
    if !b.is_file() || b.len() < a.len() {
        return Ok(false);
    }
    let mut a = BufReader::with_capacity(1 << 16, fs::File::open(kept)?);
    let mut b = BufReader::with_capacity(1 << 16, fs::File::open(other)?);
    loop {
        let (x, y) = (a.fill_buf()?, b.fill_buf()?);
        let n = x.len().min(y.len());
        if x.is_empty() || x[..n] != y[..n] || n == 0 {
            return Ok(x.is_empty());
        }
        a.consume(n);
        b.consume(n);
    }
}

/// How long the transcript hadn't been written to when its original was
/// deleted. Losing a name is the last thing that has happened to the file
/// then, which is when its inode last changed. (A copy's changed when it was
/// made, earlier: too short a time at most.)
fn age_when_deleted(kept: &fs::Metadata) -> Option<Duration> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let secs = kept.ctime().checked_sub(kept.mtime())?;
        u64::try_from(secs).ok().map(Duration::from_secs)
    }
    #[cfg(not(unix))]
    {
        let _ = kept;
        None
    }
}

/// Whether `folder` is there, and was when the original of `kept` was deleted.
fn is_older(folder: &Path, kept: &fs::Metadata) -> bool {
    let Ok(folder) = fs::metadata(folder) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let since = Duration::new(kept.ctime().max(0) as u64, kept.ctime_nsec().max(0) as u32);
        // (Not every disk knows when a folder was made.)
        folder.is_dir() && folder.created().map_or(true, |made| made <= SystemTime::UNIX_EPOCH + since)
    }
    #[cfg(not(unix))]
    {
        let _ = kept;
        folder.is_dir()
    }
}

/// Whether the session was last used in Claude Desktop, going by the end of
/// its transcript.
fn is_desktops(transcript: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    const KEY: &[u8] = b"\"entrypoint\":\"";
    const END: u64 = 4 << 20;
    let mut end = Vec::new();
    let read = fs::File::open(transcript).and_then(|mut file| {
        let len = file.metadata()?.len();
        file.seek(SeekFrom::Start(len.saturating_sub(END)))?;
        file.take(END).read_to_end(&mut end)
    });
    let Some(at) = read.ok().and_then(|_| memchr::memmem::rfind(&end, KEY)) else {
        return false;
    };
    let value = &end[at + KEY.len()..];
    let value = &value[..memchr::memchr(b'"', value).unwrap_or(0)];
    std::str::from_utf8(value).is_ok_and(crate::parser::is_desktop)
}

/// Make the kept one `original` again. Never over another file.
fn put_back(kept: &Path, original: &Path) -> std::io::Result<()> {
    if is_there(original)? {
        // Another sessy has put it back, or it's a new one.
        return match goes_on(kept, original)? {
            true => Ok(()),
            false => Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "there's another file in its place")),
        };
    }
    // The transcript last: until it's there, there's no session.
    let companion = kept.with_extension("");
    if companion.is_dir() {
        mirror(&companion, &original.with_extension(""), Existing::Leave)?;
    }
    mirror(kept, original, Existing::Leave)?;
    // Or the next cleanup would take it right away. Only now: had it failed
    // before this, the file would look just used, and deleted by someone.
    // (Where the two are one file, that's the date of both.)
    let _ = fs::OpenOptions::new().append(true).open(original).and_then(|f| f.set_modified(SystemTime::now()));
    Ok(())
}

fn let_go(kept: &Path, trash: &Path) -> std::io::Result<()> {
    let id = kept.file_stem().and_then(OsStr::to_str).unwrap_or_default();
    crate::trash::move_to_trash(kept, trash, id)?;
    if let Some(folder) = kept.parent() {
        let _ = fs::remove_dir(folder); // once it's empty
    }
    Ok(())
}

fn forget(kept: &Path) {
    let _ = fs::remove_file(kept);
    let companion = kept.with_extension("");
    if companion.is_dir() {
        let _ = fs::remove_dir_all(companion);
    }
    if let Some(folder) = kept.parent() {
        let _ = fs::remove_dir(folder); // once it's empty
    }
}

/// What to do about a file that's there already.
#[derive(Clone, Copy, PartialEq)]
enum Existing {
    Replace,
    Leave,
}

/// Make `to` the same file as `from`; of a folder, each file in it.
fn mirror(from: &Path, to: &Path, existing: Existing) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(from)?;
    if meta.is_dir() {
        fs::create_dir_all(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            if is_leftover(&entry.file_name()) {
                continue;
            }
            match mirror(&entry.path(), &to.join(entry.file_name()), existing) {
                // (Claude Code is at work in there.)
                Err(e) if e.kind() != NotFound => return Err(e),
                _ => {}
            }
        }
        return Ok(());
    }
    // A link may lead to a file that is somebody else's.
    if !meta.is_file() {
        return Ok(());
    }
    if let Ok(there) = fs::symlink_metadata(to)
        && (existing == Existing::Leave || same(&meta, &there))
    {
        return Ok(());
    }
    if let Some(folder) = to.parent() {
        fs::create_dir_all(folder)?;
    }
    if existing == Existing::Leave && fs::hard_link(from, to).is_ok() {
        return Ok(());
    }
    let mut name = std::ffi::OsString::from(".");
    name.push(to.file_name().unwrap_or_default());
    name.push(format!(".{}{}", std::process::id(), LEFTOVER));
    let tmp = to.with_file_name(name);
    let _ = fs::remove_file(&tmp);
    let made = fs::hard_link(from, &tmp).or_else(|_| crate::trash::copy_all(from, &tmp)).and_then(|()| {
        // (Another sessy may have been quicker.)
        if existing == Existing::Leave && fs::symlink_metadata(to).is_ok() {
            return Ok(());
        }
        fs::rename(&tmp, to)
    });
    // (Renaming one name of a file to another of its names does nothing.)
    let _ = fs::remove_file(&tmp);
    made
}

/// The end of a file's name while it's being copied.
const LEFTOVER: &str = ".sessy-tmp";

fn is_leftover(name: &OsStr) -> bool {
    name.to_str().is_some_and(|n| n.starts_with('.') && n.ends_with(LEFTOVER))
}

/// Remove what a copy that was cut short left in `dir`.
fn remove_leftovers(dir: &Path) {
    /// Another sessy may be at it right now.
    const HOUR: Duration = Duration::from_secs(3600);
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            remove_leftovers(&entry.path());
        } else if is_leftover(&entry.file_name()) {
            // (Its date is the original's: the file was made at another.)
            let made = entry.metadata().ok().and_then(|m| m.created().ok()).and_then(|t| t.elapsed().ok());
            if made.is_none_or(|age| age > HOUR) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

/// One file under two names. (Only known on Unix.)
fn is_one_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (a.dev(), a.ino()) == (b.dev(), b.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        false
    }
}

/// One file, or a copy that's up to date by its size and date.
fn same(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    if is_one_file(a, b) {
        return true;
    }
    let modified = |m: &fs::Metadata| m.modified().ok();
    // (Some disks keep dates to the second, or two.)
    let close = match (modified(a), modified(b)) {
        (Some(a), Some(b)) => a.duration_since(b).unwrap_or_else(|e| e.duration()) <= Duration::from_secs(2),
        _ => false,
    };
    a.len() == b.len() && close
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    entries.filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()).collect()
}

/// The transcripts in `dir`.
fn files(dir: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path());
    entries.filter(|p| p.extension() == Some(OsStr::new("jsonl")) && p.is_file()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 86400;

    struct Disk {
        dir: tempfile::TempDir,
        keep: Keep,
        transcript: PathBuf,
    }

    impl Disk {
        /// Session `a` in project `-p`, kept, `days` old.
        fn new(days: u64) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let keep = Keep::new(dir.path().join("kept"), dir.path().join("projects"), dir.path().join("trash"));
            let transcript = dir.path().join("projects/-p/a.jsonl");
            fs::create_dir_all(dir.path().join("projects/-p/a/subagents")).unwrap();
            fs::write(&transcript, "one\n").unwrap();
            fs::write(dir.path().join("projects/-p/a/subagents/x.jsonl"), "sub\n").unwrap();
            // What macOS leaves everywhere.
            fs::write(dir.path().join("projects/.DS_Store"), "").unwrap();
            let disk = Self { dir, keep, transcript };
            disk.keep.keep(&disk.transcript).unwrap();
            disk.used(days);
            disk
        }

        /// Last written to `days` ago.
        fn used(&self, days: u64) {
            let file = fs::OpenOptions::new().append(true).open(&self.transcript).unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(days * DAY)).unwrap();
        }

        fn delete(&self) {
            fs::remove_file(&self.transcript).unwrap();
            fs::remove_dir_all(self.transcript.with_extension("")).unwrap();
        }

        fn start(&self, pins: &[&str], retention: &Retention) -> Gone {
            let pins = pins.iter().map(|p| p.to_string()).collect();
            self.keep.start(&pins, retention)
        }

        fn trash(&self) -> PathBuf {
            self.dir.path().join("trash")
        }

        fn kept(&self) -> PathBuf {
            self.dir.path().join("kept/-p/a.jsonl")
        }

        fn in_trash(&self) -> usize {
            subdirs(&self.trash()).len()
        }
    }

    fn days(days: i64) -> Retention {
        Retention { days: Some(days), ..Default::default() }
    }

    #[cfg(unix)]
    #[test]
    fn what_the_cleanup_deleted_is_put_back() {
        let disk = Disk::new(31);
        assert_eq!(disk.start(&["a"], &days(30)), Gone::default(), "nothing's gone");
        disk.delete();
        assert_eq!(disk.start(&["a"], &days(30)), Gone { back: 1, ..Default::default() });
        assert_eq!(fs::read_to_string(&disk.transcript).unwrap(), "one\n");
        assert_eq!(fs::read_to_string(disk.transcript.with_extension("").join("subagents/x.jsonl")).unwrap(), "sub\n");
        let age = fs::metadata(&disk.transcript).unwrap().modified().unwrap().elapsed().unwrap();
        assert!(age < Duration::from_secs(60), "or it would go again");
        assert!(disk.kept().exists());
    }

    #[test]
    fn a_kept_one_follows_the_original() {
        use std::io::Write;
        let disk = Disk::new(0);
        fs::OpenOptions::new().append(true).open(&disk.transcript).unwrap().write_all(b"two\n").unwrap();
        assert_eq!(fs::read_to_string(disk.kept()).unwrap(), "one\ntwo\n", "one file");
        // Rewritten as another file.
        fs::remove_file(&disk.transcript).unwrap();
        fs::write(&disk.transcript, "new\n").unwrap();
        disk.keep.keep(&disk.transcript).unwrap();
        assert_eq!(fs::read_to_string(disk.kept()).unwrap(), "new\n");
        assert_eq!(fs::read_dir(disk.dir.path().join("kept/-p")).unwrap().count(), 2, "no temp file left");
    }

    #[test]
    fn what_someone_may_have_deleted_is_asked_about() {
        // Too young for the cleanup when it was deleted, or for the period
        // there is now; or how long it is can't be told, or Claude Desktop's.
        let unknown = Retention { days: None, ..Default::default() };
        for (age, retention, desktop) in
            [(3, days(30), false), (40, days(365), false), (40, unknown, false), (40, days(30), true)]
        {
            let disk = Disk::new(age);
            if desktop {
                fs::write(&disk.transcript, "{\"entrypoint\":\"cli\"}\n{\"entrypoint\":\"claude-desktop\"}\n").unwrap();
                disk.used(age);
            }
            disk.delete();
            for _ in 0..2 {
                let gone = disk.start(&["a"], &retention);
                assert_eq!(gone, Gone { unsure: vec![disk.kept()], ..Default::default() }, "until there's an answer");
            }
            assert!(!disk.transcript.exists() && disk.kept().exists());
            if age == 3 {
                disk.keep.settle(&disk.kept(), false).unwrap();
                assert!(!disk.transcript.exists() && !disk.kept().exists());
                assert_eq!(disk.in_trash(), 1);
            } else {
                disk.keep.settle(&disk.kept(), true).unwrap();
                assert!(disk.transcript.exists() && disk.kept().exists());
                assert_eq!(disk.start(&["a"], &retention), Gone::default());
            }
        }
    }

    #[test]
    fn an_organizations_rule_goes_before_a_pin() {
        let managed = |days: Option<i64>| Retention { managed: true, days, ruled: days.is_some(), ..Default::default() };
        let disk = Disk::new(31);
        disk.start(&["a"], &managed(Some(30)));
        assert!(!disk.kept().exists() && disk.transcript.exists());
        let disk = Disk::new(31);
        disk.delete();
        // Maybe one, not to be read just now: nothing is decided on that.
        let held = Gone { held: 1, ..Default::default() };
        let there = Disk::new(10);
        there.start(&["a"], &managed(None));
        assert!(there.kept().exists(), "a rule that can't be read once changes nothing");
        assert_eq!(disk.start(&["a"], &managed(None)), held);
        // A rule for Claude Desktop's sessions isn't one for this.
        assert_eq!(disk.start(&["a"], &Retention { desktop_ruled: true, ..managed(None) }), held);
        assert!(disk.kept().exists() && !disk.transcript.exists());
        assert_eq!(disk.start(&["a"], &managed(Some(30))), Gone { let_go: 1, ..Default::default() });
        assert!(!disk.kept().exists() && !disk.transcript.exists());
        // It's a rule too when it can't be told which of several counts.
        let disk = Disk::new(31);
        disk.delete();
        assert_eq!(disk.start(&["a"], &Retention { ruled: true, ..managed(None) }).let_go, 1);
        assert!(!disk.kept().exists() && !disk.transcript.exists());
        // And none is kept from then on.
        let disk = Disk::new(0);
        forget(&disk.kept());
        Keep { allowed: false, ..disk.keep.clone() }.keep(&disk.transcript).unwrap();
        assert!(!disk.kept().exists());
    }

    #[test]
    fn nothing_done_to_a_session_gets_around_the_rule() {
        let disk = Disk::new(31);
        disk.delete();
        let keep = Keep { allowed: false, ..disk.keep.clone() };
        keep.bring_back(&disk.transcript).unwrap();
        assert!(!disk.transcript.exists() && disk.kept().exists());
        assert!(keep.release(&disk.transcript).unwrap());
        assert!(!disk.transcript.exists() && !disk.kept().exists());
        assert_eq!(disk.in_trash(), 1);
        // With the original there, it's just no longer kept.
        let disk = Disk::new(0);
        let keep = Keep { allowed: false, ..disk.keep.clone() };
        assert!(!keep.release(&disk.transcript).unwrap());
        assert!(disk.transcript.exists() && !disk.kept().exists());
        assert_eq!(disk.in_trash(), 0);
    }

    #[test]
    fn unpinned_and_moved_ones_are_let_go() {
        let disk = Disk::new(31);
        disk.start(&[], &days(30));
        assert!(disk.transcript.exists() && !disk.kept().exists());
        assert_eq!(disk.in_trash(), 0);
        // `/cd` moved it.
        let disk = Disk::new(31);
        fs::create_dir(disk.dir.path().join("projects/-q")).unwrap();
        fs::rename(&disk.transcript, disk.dir.path().join("projects/-q/a.jsonl")).unwrap();
        assert_eq!(disk.start(&["a"], &days(30)), Gone::default());
        assert!(!disk.kept().exists() && !disk.transcript.exists());
        // It's kept from there, whatever this start goes on to do.
        assert!(disk.dir.path().join("kept/-q/a.jsonl").exists());
        assert!(disk.dir.path().join("kept/-q/a/subagents/x.jsonl").exists());
        // Went on there, with only a copy here.
        let disk = Disk::new(5);
        fs::remove_file(disk.kept()).unwrap();
        fs::copy(&disk.transcript, disk.kept()).unwrap();
        fs::remove_file(&disk.transcript).unwrap();
        fs::create_dir(disk.dir.path().join("projects/-q")).unwrap();
        fs::write(disk.dir.path().join("projects/-q/a.jsonl"), "one\nmore\n").unwrap();
        assert_eq!(disk.start(&["a"], &days(30)), Gone::default());
        assert_eq!(fs::read_to_string(disk.dir.path().join("kept/-q/a.jsonl")).unwrap(), "one\nmore\n");
        assert!(!disk.kept().exists());
    }

    #[cfg(unix)]
    #[test]
    fn another_session_with_the_same_id_isnt_the_moved_one() {
        let disk = Disk::new(31);
        fs::create_dir(disk.dir.path().join("projects/-copy")).unwrap();
        fs::write(disk.dir.path().join("projects/-copy/a.jsonl"), "went on here\n").unwrap();
        disk.delete();
        assert_eq!(disk.start(&["a"], &days(30)).back, 1);
        assert_eq!(fs::read_to_string(&disk.transcript).unwrap(), "one\n");
    }

    #[cfg(unix)]
    #[test]
    fn what_cant_be_seen_or_put_back_is_left_for_the_next_start() {
        use std::os::unix::fs::PermissionsExt;
        let disk = Disk::new(31);
        let folder = disk.transcript.parent().unwrap();
        let mode = |mode| fs::set_permissions(folder, fs::Permissions::from_mode(mode)).unwrap();
        mode(0o000);
        assert_eq!(disk.start(&[], &days(30)), Gone::default());
        mode(0o755);
        assert!(disk.kept().exists() && disk.transcript.exists());
        disk.delete();
        mode(0o555);
        let gone = disk.start(&["a"], &days(30));
        assert!(gone.back == 0 && gone.failed.is_some());
        mode(0o755);
        assert_eq!(disk.start(&["a"], &days(30)).back, 1, "still known as the cleanup's");
        // Without the projects folder.
        fs::rename(disk.dir.path().join("projects"), disk.dir.path().join("away")).unwrap();
        assert_eq!(disk.start(&[], &days(30)), Gone::default());
        assert!(disk.kept().exists());
    }

    #[test]
    fn unpinning_never_removes_the_only_copy() {
        let disk = Disk::new(31);
        disk.delete();
        assert!(!disk.keep.release(&disk.transcript).unwrap());
        assert!(disk.transcript.exists() && !disk.kept().exists());
        // Nor is another file there replaced.
        let disk = Disk::new(0);
        fs::remove_file(&disk.transcript).unwrap();
        fs::write(&disk.transcript, "new\n").unwrap();
        assert!(put_back(&disk.kept(), &disk.transcript).is_err());
        assert_eq!(fs::read_to_string(&disk.transcript).unwrap(), "new\n");
        // And what's only in the kept one goes to the trash.
        disk.keep.release(&disk.transcript).unwrap();
        assert_eq!((disk.kept().exists(), disk.in_trash()), (false, 1));
    }

    #[test]
    fn a_new_file_in_its_place_isnt_kept_over_the_old_one() {
        let disk = Disk::new(31);
        fs::remove_file(&disk.transcript).unwrap();
        fs::write(&disk.transcript, "four\n").unwrap();
        assert!(!goes_on(&disk.kept(), &disk.transcript).unwrap());
        assert_eq!(disk.start(&["a"], &days(30)), Gone::default());
        assert_eq!(fs::read_to_string(disk.kept()).unwrap(), "one\n");
        assert!(disk.keep.settle(&disk.kept(), true).is_err());
        assert!(disk.keep.keep(&disk.transcript).unwrap(), "said to be another");
        assert!(!disk.keep.keep(&disk.transcript).unwrap());
        assert_eq!(fs::read_to_string(disk.kept()).unwrap(), "four\n");
        let slot = &subdirs(&disk.trash())[0];
        assert_eq!(fs::read_to_string(slot.join("a.jsonl")).unwrap(), "one\n");
        assert!(slot.join("a/subagents/x.jsonl").exists());
        // Deleted in sessy, it's in the trash too if it had more.
        for (trashed, left) in [("one\ntwo\n", 0), ("on", 1)] {
            let disk = Disk::new(0);
            disk.delete();
            let file = disk.dir.path().join("trashed.jsonl");
            fs::write(&file, trashed).unwrap();
            disk.keep.forget(&disk.transcript, Some(&file));
            assert_eq!((disk.kept().exists(), disk.in_trash()), (false, left));
        }
    }

    #[test]
    fn two_answers_dont_undo_each_other() {
        let disk = Disk::new(3);
        disk.delete();
        assert_eq!(disk.keep.settle(&disk.kept(), true).unwrap(), Settled::Back);
        assert_eq!(disk.keep.settle(&disk.kept(), false).unwrap(), Settled::Already);
        assert_eq!(disk.keep.settle(&disk.kept(), true).unwrap(), Settled::Back);
        assert!(disk.transcript.exists() && disk.kept().exists());
        disk.delete();
        assert_eq!(disk.keep.settle(&disk.kept(), false).unwrap(), Settled::LetGo);
        assert_eq!(disk.keep.settle(&disk.kept(), true).unwrap(), Settled::Already);
        assert_eq!(disk.in_trash(), 1);
    }

    #[test]
    fn a_whole_folder_gone_or_a_lost_pin_is_asked_about() {
        let disk = Disk::new(40);
        fs::remove_dir_all(disk.transcript.parent().unwrap()).unwrap();
        assert_eq!(disk.start(&["a"], &days(30)).unsure, [disk.kept()], "`claude purge`, maybe");
        // And the project was used again since.
        std::thread::sleep(Duration::from_millis(30));
        fs::create_dir(disk.transcript.parent().unwrap()).unwrap();
        #[cfg(not(target_os = "linux"))] // (not every disk there can tell)
        assert_eq!(disk.start(&["a"], &days(30)).unsure, [disk.kept()]);
        assert_eq!(disk.keep.settle(&disk.kept(), true).unwrap(), Settled::Back);
        let disk = Disk::new(40);
        disk.delete();
        assert_eq!(disk.start(&[], &days(30)).unsure, [disk.kept()], "or `bookmarks.json` got lost");
        assert!(!disk.keep.is_anywhere("a"));
        #[cfg(unix)]
        {
            let real = disk.dir.path().join("elsewhere");
            fs::create_dir(&real).unwrap();
            fs::write(real.join("a.jsonl"), "").unwrap();
            std::os::unix::fs::symlink(&real, disk.dir.path().join("projects/-link")).unwrap();
            assert!(disk.keep.is_anywhere("a"), "in a linked folder");
        }
        assert!(disk.keep.has(&disk.transcript));
    }

    #[test]
    fn half_copies_are_cleared_away() {
        let disk = Disk::new(0);
        let half = disk.dir.path().join("kept/-p/.a.jsonl.1.sessy-tmp");
        fs::write(&half, "on").unwrap();
        disk.start(&["a"], &days(30));
        assert!(half.exists(), "another sessy may be writing it");
        assert!(is_leftover(half.file_name().unwrap()) && !is_leftover(OsStr::new("a.jsonl")));
    }
}
