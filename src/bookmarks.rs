use std::collections::HashSet;
use std::path::{Path, PathBuf};

const FILE: &str = "bookmarks.json";
/// What a damaged pins file is renamed to; more of them get a number.
const SET_ASIDE: &str = "bookmarks.json.bad";

pub fn bookmarks_path() -> PathBuf {
    crate::cache_dir::state_dir().join(FILE)
}

/// Bring over the pins versions before 1.7.1 kept in the cache folder,
/// where any cleanup tool could take them. An error says why some may still
/// be there: until that's settled, "not pinned" can't be relied on.
pub fn move_from_cache() -> Result<(), String> {
    move_between(&crate::cache_dir::cache_dir(), &crate::cache_dir::state_dir())
}

fn move_between(from: &Path, to: &Path) -> Result<(), String> {
    if from == to {
        return Ok(());
    }
    let set_aside = set_aside_in(from).into_iter().try_for_each(|bad| {
        let moved = crate::trash::move_path(&bad, &free_name(to));
        moved.map_err(|e| format!("Can't move {}: {}", bad.display(), e))
    });
    let (old, new) = (from.join(FILE), to.join(FILE));
    // (Added to what's there, which an older sessy used since, or another
    // instance starting right now, may have written.)
    let pins = match parse_file(&old) {
        Ok(None) => return set_aside,
        Ok(Some(pins)) => pins,
        Err(Unreadable::Now(e)) => return Err(format!("Can't read your pins in {}: {}", old.display(), e)),
        Err(Unreadable::Damaged(e)) => {
            let kept = free_name(to);
            let moved = crate::trash::move_path(&old, &kept);
            let kept = if moved.is_ok() { kept } else { old };
            return Err(format!("Your pins file was damaged ({}); it's kept as {}", e, kept.display()));
        }
    };
    let failed = |e: String| format!("Can't move your pins from {}: {}", old.display(), e);
    link_to_same(&old, &new);
    update(&new, |set| set.extend(pins)).map_err(failed)?;
    match std::fs::remove_file(&old) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(failed(e.to_string())),
        _ => set_aside,
    }
}

/// Where `old` is a link (pins kept with someone's dotfiles) and `new`
/// isn't there yet, make `new` a link to the same file.
fn link_to_same(old: &Path, new: &Path) {
    #[cfg(unix)]
    if std::fs::symlink_metadata(old).is_ok_and(|m| m.file_type().is_symlink())
        && let Ok(target) = std::fs::canonicalize(old)
    {
        let _ = std::os::unix::fs::symlink(target, new);
    }
    #[cfg(not(unix))]
    let _ = (old, new);
}

/// The pins saved at `path` (none when there's no file), and what to tell
/// the person when they couldn't be read. A file that doesn't parse (or
/// isn't text) is set aside, not left to be overwritten by the next pin.
pub fn load(path: &Path) -> (HashSet<String>, Option<String>) {
    match parse_file(path) {
        Ok(pins) => (pins.unwrap_or_default(), None),
        Err(Unreadable::Damaged(e)) => {
            let kept = set_aside(path);
            let kept = kept.map(|p| format!("; it's kept as {}", p.display())).unwrap_or_default();
            (HashSet::new(), Some(format!("Your pins file was damaged ({}), so nothing is pinned now{}", e, kept)))
        }
        Err(Unreadable::Now(e)) => (HashSet::new(), Some(format!("Can't read your pins: {}", e))),
    }
}

enum Unreadable {
    /// It isn't a list of pins.
    Damaged(String),
    /// Permissions, I/O: it may be fine.
    Now(String),
}

/// `None` when there's no file.
fn parse_file(path: &Path) -> Result<Option<HashSet<String>>, Unreadable> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|e| Unreadable::Damaged(e.to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if std::fs::symlink_metadata(path).is_ok() {
                return Err(Unreadable::Now("it's a link to a file that isn't there".to_string()));
            }
            Ok(None)
        }
        Err(e) => Err(Unreadable::Now(e.to_string())),
    }
}

/// The damaged pins files set aside in `dir`.
fn set_aside_in(dir: &Path) -> Vec<PathBuf> {
    let files = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let named = files.filter(|f| f.file_name().to_string_lossy().starts_with(SET_ASIDE));
    let mut paths: Vec<PathBuf> = named.map(|f| f.path()).collect();
    paths.sort();
    paths
}

/// Rename a damaged pins file out of the way. Returns where it is now.
fn set_aside(path: &Path) -> Option<PathBuf> {
    let to = free_name(path.parent()?);
    std::fs::rename(path, &to).ok()?;
    Some(to)
}

/// A name in `dir` for a damaged pins file that no earlier one has.
fn free_name(dir: &Path) -> PathBuf {
    let first = dir.join(SET_ASIDE);
    if !first.exists() {
        return first;
    }
    (2..1000).map(|n| dir.join(format!("{}{}", SET_ASIDE, n))).find(|p| !p.exists()).unwrap_or(first)
}

/// The pins saved at `path`, or why they can't be relied on: for `--purge`,
/// which must not take a damaged or unreadable file for "nothing pinned",
/// nor one that was set aside with the pins it held.
pub fn load_strict(path: &Path) -> Result<HashSet<String>, String> {
    let pins = match parse_file(path) {
        Ok(pins) => pins.unwrap_or_default(),
        Err(Unreadable::Now(e)) => return Err(format!("can't read {}: {}", path.display(), e)),
        Err(Unreadable::Damaged(e)) => return Err(format!("{} is damaged ({}); start sessy once to set it aside", path.display(), e)),
    };
    let lost = path.parent().map(set_aside_in).unwrap_or_default();
    if lost.is_empty() {
        return Ok(pins);
    }
    let lost: Vec<String> = lost.iter().map(|p| p.display().to_string()).collect();
    Err(format!(
        "your pins file was damaged and set aside, so some pins may be missing. Pin again what you want to keep, then delete {}",
        lost.join(" and ")
    ))
}

/// Apply one change to the pins saved at `path`, re-read first so another
/// sessy's changes since are kept, and return them all. Written to a temp
/// file and renamed over, so a crash never leaves a half-written file. The
/// error says why the change isn't saved; the file is as it was then.
pub fn update(path: &Path, change: impl FnOnce(&mut HashSet<String>)) -> Result<HashSet<String>, String> {
    let mut set = match parse_file(path) {
        Ok(pins) => pins.unwrap_or_default(),
        Err(Unreadable::Now(e)) => return Err(e),
        Err(Unreadable::Damaged(_)) => {
            set_aside(path);
            HashSet::new()
        }
    };
    change(&mut set);
    let json = serde_json::to_string(&set).map_err(|e| e.to_string())?;
    crate::cache_dir::write_private(path, json.as_bytes()).map_err(|e| e.to_string())?;
    Ok(set)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn set(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    fn pin(path: &Path, id: &str) -> Result<HashSet<String>, String> {
        update(path, |set| {
            set.insert(id.to_string());
        })
    }

    #[test]
    fn test_bookmarks_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        pin(&path, "abc-123").unwrap();
        assert_eq!(pin(&path, "def-456"), Ok(set(&["abc-123", "def-456"])));
        assert_eq!(load(&path), (set(&["abc-123", "def-456"]), None));
    }

    #[test]
    fn test_another_instances_pins_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        pin(&path, "mine").unwrap();
        // Another sessy pins something meanwhile.
        fs::write(&path, r#"["mine","theirs"]"#).unwrap();
        let now = update(&path, |set| {
            set.remove("mine");
        });
        assert_eq!(now, Ok(set(&["theirs"])));
    }

    #[test]
    fn test_a_damaged_file_is_set_aside_and_said_so() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        fs::write(&path, r#"["a","b""#).unwrap();
        let (pins, notice) = load(&path);
        assert!(pins.is_empty());
        assert!(notice.unwrap().contains("damaged"));
        assert_eq!(fs::read_to_string(dir.path().join(SET_ASIDE)).unwrap(), r#"["a","b""#);
        // A second one doesn't replace the first.
        fs::write(&path, "{").unwrap();
        pin(&path, "new").unwrap();
        assert_eq!(fs::read_to_string(dir.path().join(SET_ASIDE)).unwrap(), r#"["a","b""#);
        assert_eq!(fs::read_to_string(dir.path().join("bookmarks.json.bad2")).unwrap(), "{");
    }

    #[test]
    fn test_a_file_that_isnt_text_is_set_aside_too() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let damaged = b"[\"pin-a\",\"pin-\xff\"]";
        fs::write(&path, damaged).unwrap();
        pin(&path, "new").unwrap();
        assert_eq!(fs::read(dir.path().join(SET_ASIDE)).unwrap(), damaged);
    }

    #[test]
    fn test_strict_loading_tells_no_pins_from_unreadable_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        assert_eq!(load_strict(&path), Ok(HashSet::new()));
        fs::write(&path, "").unwrap();
        assert!(load_strict(&path).is_err(), "an empty file isn't \"no pins\"");
        assert!(path.exists(), "and it's left where it is");
        fs::write(&path, r#"["a"]"#).unwrap();
        assert_eq!(load_strict(&path), Ok(set(&["a"])));
    }

    #[test]
    fn test_a_damaged_file_still_stops_a_purge_after_the_tui_ran() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        fs::write(&path, r#"["pinned-one""#).unwrap();
        assert!(load_strict(&path).is_err());
        load(&path);
        assert!(load_strict(&path).is_err(), "the pins it held are gone, not unpinned");
        pin(&path, "pinned-two").unwrap();
        assert!(load_strict(&path).is_err());
        fs::remove_file(dir.path().join(SET_ASIDE)).unwrap();
        assert_eq!(load_strict(&path), Ok(set(&["pinned-two"])));
    }

    #[test]
    fn test_pins_move_out_of_the_cache_folder() {
        let dir = tempfile::tempdir().unwrap();
        let (cache, state) = (dir.path().join("cache"), dir.path().join("state"));
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&state).unwrap();
        assert_eq!(move_between(&cache, &state), Ok(()));
        assert!(!state.join(FILE).exists(), "nothing to move");
        fs::write(cache.join(FILE), r#"["a"]"#).unwrap();
        fs::write(cache.join(SET_ASIDE), "[").unwrap();
        assert_eq!(move_between(&cache, &state), Ok(()));
        assert_eq!(load(&state.join(FILE)).0, set(&["a"]));
        assert!(state.join(SET_ASIDE).exists());
        assert_eq!(fs::read_dir(&cache).unwrap().count(), 0);
        // An older sessy pins something in its own place meanwhile.
        fs::write(cache.join(FILE), r#"["b"]"#).unwrap();
        assert_eq!(move_between(&cache, &state), Ok(()));
        assert_eq!(load(&state.join(FILE)).0, set(&["a", "b"]));
        assert!(!cache.join(FILE).exists());
        // The same folder (Windows): left alone.
        assert_eq!(move_between(&state, &state), Ok(()));
        assert_eq!(load(&state.join(FILE)).0, set(&["a", "b"]));
        // A damaged one is said to be, and stops a purge from there on.
        fs::write(cache.join(FILE), r#"["c""#).unwrap();
        assert!(move_between(&cache, &state).unwrap_err().contains("damaged"));
        assert_eq!(fs::read_to_string(state.join("bookmarks.json.bad2")).unwrap(), r#"["c""#);
        fs::remove_file(state.join(SET_ASIDE)).unwrap();
        assert!(load_strict(&state.join(FILE)).is_err(), "the other one is still there");
        assert_eq!(move_between(&cache, &state), Ok(()));
    }

    #[test]
    fn test_pins_that_cant_be_moved_are_said_to_be() {
        let dir = tempfile::tempdir().unwrap();
        let (cache, blocked) = (dir.path().join("cache"), dir.path().join("a-file"));
        fs::create_dir_all(&cache).unwrap();
        fs::write(&blocked, "").unwrap();
        fs::write(cache.join(FILE), r#"["a"]"#).unwrap();
        assert!(move_between(&cache, &blocked.join("sessy")).is_err());
        assert_eq!(load(&cache.join(FILE)).0, set(&["a"]), "still where they were");
    }

    #[test]
    fn test_two_first_starts_at_once_keep_the_pins() {
        for _ in 0..50 {
            let dir = tempfile::tempdir().unwrap();
            let (cache, state) = (dir.path().join("cache"), dir.path().join("state"));
            fs::create_dir_all(&cache).unwrap();
            fs::create_dir_all(&state).unwrap();
            fs::write(cache.join(FILE), r#"["a"]"#).unwrap();
            std::thread::scope(|s| {
                for _ in 0..3 {
                    s.spawn(|| move_between(&cache, &state));
                }
            });
            assert_eq!(load(&state.join(FILE)).0, set(&["a"]));
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_linked_pins_stay_linked_when_they_move() {
        let dir = tempfile::tempdir().unwrap();
        let (cache, state) = (dir.path().join("cache"), dir.path().join("local/state/sessy"));
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::write(dir.path().join("pins.json"), r#"["a"]"#).unwrap();
        std::os::unix::fs::symlink("../pins.json", cache.join(FILE)).unwrap();
        assert_eq!(move_between(&cache, &state), Ok(()));
        pin(&state.join(FILE), "b").unwrap();
        assert_eq!(load(&dir.path().join("pins.json")).0, set(&["a", "b"]));
        assert!(fs::symlink_metadata(cache.join(FILE)).is_err());
        // Its target gone (a disk that's away): not the same as no pins.
        fs::remove_file(dir.path().join("pins.json")).unwrap();
        assert!(load_strict(&state.join(FILE)).is_err() && load(&state.join(FILE)).1.is_some());
        assert!(pin(&state.join(FILE), "c").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn test_a_file_that_cant_be_read_isnt_overwritten() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        fs::write(&path, r#"["a","b"]"#).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o200)).unwrap();
        if fs::read(&path).is_ok() {
            return; // running as root: nothing is unreadable
        }
        assert!(pin(&path, "c").is_err());
        assert!(load(&path).1.is_some());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), r#"["a","b"]"#);
    }

    #[cfg(unix)]
    #[test]
    fn test_a_pin_that_cant_be_saved_is_an_error() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("sessy");
        fs::create_dir(&folder).unwrap();
        let path = folder.join(FILE);
        fs::write(&path, r#"["a"]"#).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o500)).unwrap();
        let result = pin(&path, "b");
        let root = fs::write(folder.join("x"), "").is_ok();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(root || result.is_err());
    }

    #[cfg(unix)]
    #[test]
    fn test_a_linked_pins_file_stays_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let (real, link) = (dir.path().join("dotfiles.json"), dir.path().join(FILE));
        fs::write(&real, r#"["a"]"#).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        pin(&link, "b").unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(load(&real).0, set(&["a", "b"]));
    }
}
