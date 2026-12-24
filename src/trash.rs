//! Deleted sessions are moved here instead of being removed, so a delete can
//! be undone. Each delete gets its own `<unix-secs>-<session-id>/` folder
//! holding the transcript, its companion directory, and under `traces/` what
//! else Claude Code had of the session; folders older than `KEEP_DAYS` are
//! pruned at startup.

use std::fs;
use std::path::{Path, PathBuf};

pub const KEEP_DAYS: u64 = 7;

/// `trash` in sessy's state folder.
pub fn trash_dir() -> PathBuf {
    crate::cache_dir::state_dir().join("trash")
}

/// Where versions before 1.7.1 put deleted sessions. Those stay there until
/// they're pruned.
fn trash_dir_before_1_7_1() -> PathBuf {
    crate::cache_dir::cache_dir().join("trash")
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// The directory Claude Code keeps next to a transcript (`<id>/`: subagent
/// transcripts, tool results).
fn companion_dir(transcript: &Path) -> PathBuf {
    transcript.with_extension("")
}

/// A new, empty folder under `root` for one delete. Never reuses an
/// existing one: two deletes of the same ID within a second get their own.
fn new_slot(root: &Path, session_id: &str) -> std::io::Result<PathBuf> {
    fs::create_dir_all(root)?;
    let base = format!("{}-{}", now_secs(), session_id);
    for n in 0..100 {
        let slot = if n == 0 {
            root.join(&base)
        } else {
            root.join(format!("{}-{}", base, n))
        };
        match fs::create_dir(&slot) {
            Ok(()) => return Ok(slot),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "no free trash folder",
    ))
}

/// Move a file or folder. To another disk it's copied, and only removed here
/// once the copy is complete.
pub fn move_path(from: &Path, to: &Path) -> std::io::Result<()> {
    match fs::rename(from, to) {
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => copy_and_remove(from, to),
        done => done,
    }
}

fn copy_and_remove(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COPIES: AtomicU64 = AtomicU64::new(0);
    let is_dir = fs::symlink_metadata(from)?.is_dir();
    let remove = |path: &Path| match if is_dir { fs::remove_dir_all(path) } else { fs::remove_file(path) } {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        done => done,
    };
    // Under a name of its own until it's complete: what's cleaned up after a
    // failure is never someone else's copy.
    let name = to.file_name().unwrap_or_default().to_string_lossy();
    let n = COPIES.fetch_add(1, Ordering::Relaxed);
    let copy = to.with_file_name(format!(".{}.{}-{}.tmp", name, std::process::id(), n));
    if let Err(e) = copy_all(from, &copy).and_then(|()| fs::rename(&copy, to)) {
        let _ = remove(&copy);
        return Err(e);
    }
    // Should that fail there are two, of a folder maybe one and a half:
    // better than none.
    remove(from)
}

/// Copy a file or folder, dates included: sessions without timestamps are
/// listed by them, and Claude Code's cleanup goes by them.
pub fn copy_all(from: &Path, to: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(from)?;
    if meta.is_dir() {
        fs::create_dir(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            copy_all(&entry.path(), &to.join(entry.file_name()))?;
        }
        return Ok(());
    }
    #[cfg(unix)]
    if meta.file_type().is_symlink() {
        return std::os::unix::fs::symlink(fs::read_link(from)?, to);
    }
    fs::copy(from, to)?;
    // (Windows wants it open for writing, which a read-only file can't be.)
    let copy = if cfg!(windows) { fs::OpenOptions::new().append(true).open(to) } else { fs::File::open(to) };
    match copy {
        Ok(copy) => {
            if let Ok(modified) = meta.modified() {
                let _ = copy.set_modified(modified);
            }
            copy.sync_all()
        }
        Err(_) => Ok(()),
    }
}

/// Put `kept` back at `to`; of a folder that's there (again), what it lacks.
/// Nothing there is replaced.
fn put_back(kept: &Path, to: &Path) {
    let is_dir = |path: &Path| fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
    if fs::symlink_metadata(to).is_err() {
        let _ = move_path(kept, to);
    } else if is_dir(kept) && is_dir(to) {
        for entry in fs::read_dir(kept).into_iter().flatten().flatten() {
            put_back(&entry.path(), &to.join(entry.file_name()));
        }
        let _ = fs::remove_dir(kept); // once it's empty
    }
}

/// Move `transcript` (and its companion directory) into a fresh folder under
/// `root`. Returns that folder. Nothing is removed on failure.
pub fn move_to_trash(
    transcript: &Path,
    root: &Path,
    session_id: &str,
) -> std::io::Result<PathBuf> {
    let slot = new_slot(root, session_id)?;
    let name = transcript.file_name().unwrap_or_default();
    if let Err(e) = move_path(transcript, &slot.join(name)) {
        let _ = fs::remove_dir(&slot);
        return Err(e);
    }
    let companion = companion_dir(transcript);
    if companion.is_dir()
        && let Some(dir_name) = companion.file_name()
    {
        // If it won't move, it stays where it is (orphaned but intact)
        // rather than being deleted for good.
        let _ = move_path(&companion, &slot.join(dir_name));
    }
    Ok(slot)
}

/// Put a trashed transcript (and companion directory) back at `transcript`.
pub fn restore(slot: &Path, transcript: &Path) -> std::io::Result<()> {
    let name = transcript.file_name().unwrap_or_default();
    if transcript.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "a session with that ID exists again",
        ));
    }
    if let Some(parent) = transcript.parent() {
        fs::create_dir_all(parent)?;
    }
    move_path(&slot.join(name), transcript)?;
    let companion = companion_dir(transcript);
    if let Some(dir_name) = companion.file_name() {
        let kept = slot.join(dir_name);
        if kept.is_dir() {
            put_back(&kept, &companion);
        }
    }
    // Only removes the folder when everything went back; anything left in
    // it waits for the prune.
    let _ = fs::remove_dir(slot);
    Ok(())
}

/// Where Claude Code keeps more of a session, under its ID: snapshots of the
/// files it edited, task lists, attachments, a debug log. (The prompts in
/// `history.jsonl` stay: Claude Code writes to that all the time.)
const TRACES: &[&str] =
    &["file-history", "tasks", "uploads", "image-cache", "dev-mods", "session-env", "debug"];
const IN_SLOT: &str = "traces";

/// The files and folders of session `id` in Claude Code's folder `claude`,
/// each with its place below that.
fn traces(claude: &Path, id: &str) -> Vec<(PathBuf, PathBuf)> {
    // The ID is a file's name: nothing that leads elsewhere.
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Vec::new();
    }
    let place = |top: &&str| {
        let name = if **top == *"debug" { format!("{}.txt", id) } else { id.to_string() };
        Path::new(top).join(name)
    };
    let places = TRACES.iter().map(place).map(|place| (claude.join(&place), place));
    places.filter(|(path, _)| fs::symlink_metadata(path).is_ok()).collect()
}

/// Move what else there is of session `id` into the trash folder `slot`, or
/// remove it for good. What won't go stays where it is.
pub fn remove_traces(claude: &Path, id: &str, slot: Option<&Path>) {
    for (path, place) in traces(claude, id) {
        let Some(slot) = slot else {
            let is_dir = fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir());
            let _ = if is_dir { fs::remove_dir_all(&path) } else { fs::remove_file(&path) };
            continue;
        };
        let to = slot.join(IN_SLOT).join(place);
        if to.parent().is_some_and(|dir| fs::create_dir_all(dir).is_ok()) {
            let _ = move_path(&path, &to);
        }
    }
}

/// Put back what `remove_traces` moved to `slot`.
pub fn restore_traces(slot: &Path, claude: &Path) {
    let kept = slot.join(IN_SLOT);
    for top in TRACES {
        let (from, to) = (kept.join(top), claude.join(top));
        for entry in fs::read_dir(&from).into_iter().flatten().flatten() {
            if fs::create_dir_all(&to).is_ok() {
                put_back(&entry.path(), &to.join(entry.file_name()));
            }
        }
        let _ = fs::remove_dir(&from);
    }
    // Once they're empty.
    let _ = fs::remove_dir(&kept);
    let _ = fs::remove_dir(slot);
}

/// Remove what was deleted over `KEEP_DAYS` ago.
pub fn prune() {
    let cutoff = now_secs().saturating_sub(KEEP_DAYS * 86400);
    prune_older_than(&trash_dir(), cutoff);
    let before = trash_dir_before_1_7_1();
    if before != trash_dir() {
        prune_older_than(&before, cutoff);
        let _ = fs::remove_dir(before); // once it's empty
    }
}

fn prune_older_than(root: &Path, cutoff: u64) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(secs) = name
            .to_str()
            .and_then(|n| n.split('-').next())
            .and_then(|n| n.parse::<u64>().ok())
        else {
            continue;
        };
        if secs < cutoff {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trash_and_restore_round_trip_with_companion_dir() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("projects/-p");
        fs::create_dir_all(project.join("abc/subagents")).unwrap();
        let transcript = project.join("abc.jsonl");
        fs::write(&transcript, "{}\n").unwrap();
        fs::write(project.join("abc/subagents/x.jsonl"), "{}\n").unwrap();
        let root = dir.path().join("trash");

        let slot = move_to_trash(&transcript, &root, "abc").unwrap();
        assert!(!transcript.exists());
        assert!(!project.join("abc").exists());
        assert!(slot.join("abc.jsonl").is_file());
        assert!(slot.join("abc/subagents/x.jsonl").is_file());

        restore(&slot, &transcript).unwrap();
        assert_eq!(fs::read_to_string(&transcript).unwrap(), "{}\n");
        assert!(project.join("abc/subagents/x.jsonl").is_file());
        assert!(!slot.exists(), "the trash folder is cleaned up");
    }

    #[test]
    fn moving_to_another_disk_keeps_everything() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("abc");
        fs::create_dir_all(from.join("subagents")).unwrap();
        fs::write(from.join("subagents/x.jsonl"), "{}\n").unwrap();
        let then = std::time::SystemTime::now() - std::time::Duration::from_secs(86_400);
        let file = fs::OpenOptions::new().append(true).open(from.join("subagents/x.jsonl")).unwrap();
        file.set_modified(then).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("nowhere", from.join("link")).unwrap();

        let to = dir.path().join("copy");
        copy_and_remove(&from, &to).unwrap();
        assert!(!from.exists());
        let moved = to.join("subagents/x.jsonl");
        assert_eq!(fs::read_to_string(&moved).unwrap(), "{}\n");
        let modified = fs::metadata(&moved).unwrap().modified().unwrap();
        assert!(modified.duration_since(then).unwrap_or_default().as_secs() < 2, "its date too");
        #[cfg(unix)]
        assert_eq!(fs::read_link(to.join("link")).unwrap(), Path::new("nowhere"));

        // A folder that's there again gets back what it lacks.
        fs::create_dir_all(from.join("subagents")).unwrap();
        fs::write(from.join("subagents/new.jsonl"), "new\n").unwrap();
        fs::write(from.join("notes"), "here\n").unwrap();
        fs::write(to.join("notes"), "kept\n").unwrap();
        put_back(&to, &from);
        assert_eq!(fs::read_to_string(from.join("subagents/x.jsonl")).unwrap(), "{}\n");
        assert_eq!(fs::read_to_string(from.join("subagents/new.jsonl")).unwrap(), "new\n");
        assert_eq!(fs::read_to_string(from.join("notes")).unwrap(), "here\n", "never replaced");
        assert_eq!(fs::read_to_string(to.join("notes")).unwrap(), "kept\n");

        // Read-only files go too.
        let read_only = dir.path().join("r.jsonl");
        fs::write(&read_only, "one\n").unwrap();
        let mut permissions = fs::metadata(&read_only).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&read_only, permissions).unwrap();
        #[cfg(unix)]
        {
            copy_and_remove(&read_only, &dir.path().join("r2.jsonl")).unwrap();
            assert!(!read_only.exists());
        }

        // When it can't be copied, what was there stays.
        let (file, taken) = (dir.path().join("a.jsonl"), dir.path().join("no/such/folder"));
        fs::write(&file, "one\n").unwrap();
        assert!(copy_and_remove(&file, &taken).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "one\n");
    }

    #[test]
    fn two_moving_the_same_file_at_once_dont_lose_it() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..100 {
            let (from, to) = (dir.path().join(format!("{}.a", i)), dir.path().join(format!("{}.b", i)));
            fs::write(&from, "one\n").unwrap();
            std::thread::scope(|s| {
                for _ in 0..2 {
                    s.spawn(|| copy_and_remove(&from, &to));
                }
            });
            assert_eq!(fs::read_to_string(&to).unwrap(), "one\n");
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 100, "and leave nothing behind");
    }

    #[test]
    fn restore_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("abc.jsonl");
        fs::write(&transcript, "old\n").unwrap();
        let slot = move_to_trash(&transcript, &dir.path().join("trash"), "abc").unwrap();
        fs::write(&transcript, "new\n").unwrap();
        assert!(restore(&slot, &transcript).is_err());
        assert_eq!(fs::read_to_string(&transcript).unwrap(), "new\n");
    }

    #[test]
    fn same_id_deleted_twice_in_a_second_keeps_both() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("trash");
        let a = dir.path().join("p1/abc.jsonl");
        let b = dir.path().join("p2/abc.jsonl");
        for (path, body) in [(&a, "one\n"), (&b, "two\n")] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
        let slot_a = move_to_trash(&a, &root, "abc").unwrap();
        let slot_b = move_to_trash(&b, &root, "abc").unwrap();
        assert_ne!(slot_a, slot_b);
        restore(&slot_a, &a).unwrap();
        restore(&slot_b, &b).unwrap();
        assert_eq!(fs::read_to_string(&a).unwrap(), "one\n");
        assert_eq!(fs::read_to_string(&b).unwrap(), "two\n");
    }

    #[test]
    fn restore_puts_a_companion_back_without_replacing_anything() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("abc.jsonl");
        fs::write(&transcript, "{}\n").unwrap();
        fs::create_dir_all(dir.path().join("abc")).unwrap();
        fs::write(dir.path().join("abc/old.txt"), "old").unwrap();
        let slot = move_to_trash(&transcript, &dir.path().join("trash"), "abc").unwrap();
        fs::write(slot.join("abc/both.txt"), "before").unwrap();
        // Something recreated the companion dir meanwhile.
        fs::create_dir_all(dir.path().join("abc")).unwrap();
        fs::write(dir.path().join("abc/both.txt"), "since").unwrap();
        restore(&slot, &transcript).unwrap();
        let read = |path: &Path| fs::read_to_string(path).unwrap();
        assert_eq!(read(&dir.path().join("abc/old.txt")), "old");
        assert_eq!(read(&dir.path().join("abc/both.txt")), "since");
        assert_eq!(read(&slot.join("abc/both.txt")), "before", "left in the trash, not deleted");
    }

    #[test]
    fn everything_of_a_session_goes_and_comes_back() {
        let dir = tempfile::tempdir().unwrap();
        let (claude, trash) = (dir.path().join("claude"), dir.path().join("trash"));
        let files = ["file-history/abc/1@v1", "tasks/abc/1.json", "debug/abc.txt", "file-history/other/1@v1"];
        for file in files {
            fs::create_dir_all(claude.join(file).parent().unwrap()).unwrap();
            fs::write(claude.join(file), file).unwrap();
        }
        let transcript = claude.join("projects/-p/abc.jsonl");
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        let there = || files.map(|file| claude.join(file).exists());

        fs::write(&transcript, "{}\n").unwrap();
        let slot = move_to_trash(&transcript, &trash, "abc").unwrap();
        remove_traces(&claude, "abc", Some(&slot));
        assert_eq!(there(), [false, false, false, true]);
        restore(&slot, &transcript).unwrap();
        restore_traces(&slot, &claude);
        assert_eq!(there(), [true; 4]);
        assert!(!slot.exists(), "nothing left in the trash");

        for id in ["", ".", "..", "../file-history", "a/b"] {
            remove_traces(&claude, id, None);
        }
        assert_eq!(there(), [true; 4], "names that lead elsewhere are left alone");
        remove_traces(&claude, "abc", None);
        assert_eq!(there(), [false, false, false, true]);
    }

    #[test]
    fn prune_drops_only_old_folders() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["100-old", "5000-new", "notes"] {
            fs::create_dir_all(dir.path().join(name)).unwrap();
        }
        prune_older_than(dir.path(), 1000);
        assert!(!dir.path().join("100-old").exists());
        assert!(dir.path().join("5000-new").exists());
        assert!(
            dir.path().join("notes").exists(),
            "unrecognised folders are left alone"
        );
    }
}
