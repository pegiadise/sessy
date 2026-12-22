//! sessy's folders, and writing files there: the cache, which can be made
//! again, and the state folder for what can't (pins, deleted sessions). Both
//! hold what the transcripts say, so like them they're readable only by
//! their owner.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

/// `<cache>/sessy`, created when missing.
pub fn cache_dir() -> PathBuf {
    let dir = dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("sessy");
    create_private_dir(&dir);
    dir
}

/// `~/.local/state/sessy` on Linux, `~/Library/Application Support/sessy` on
/// macOS, `%LOCALAPPDATA%\sessy` on Windows; created when missing. Unlike the
/// cache folder, cleanup tools leave it alone.
pub fn state_dir() -> PathBuf {
    let Some(base) = dirs::state_dir().or_else(dirs::data_local_dir) else {
        return cache_dir();
    };
    let dir = base.join("sessy");
    create_private_dir(&dir);
    dir
}

/// Create `dir` for its owner only; one made by an earlier version, open to
/// others, is closed to them.
pub fn create_private_dir(dir: &Path) {
    let _ = fs::create_dir_all(dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(dir).is_ok_and(|m| m.permissions().mode() & 0o077 != 0) {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
    }
}

/// Open options that create files only their owner can read.
pub fn private_file() -> OpenOptions {
    #[allow(unused_mut)]
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

/// Write `path` in one step: a temp file, on disk before it's renamed, so a
/// crash or another instance never leaves half a file. Where `path` is a
/// link (pins kept with someone's dotfiles), the file it points to is written.
pub fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let linked = fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
    let target = if linked { fs::canonicalize(path).ok() } else { None };
    let path = target.as_deref().unwrap_or(path);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.tmp", std::process::id()));
    let tmp = path.with_file_name(name);
    let written = private_file()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp)
        .and_then(|mut f: File| {
            f.write_all(bytes)?;
            f.sync_all()
        })
        .and_then(|()| fs::rename(&tmp, path));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn the_folder_and_its_files_are_the_owners_only() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("sessy");
        fs::create_dir(&cache).unwrap();
        fs::set_permissions(&cache, fs::Permissions::from_mode(0o755)).unwrap();
        create_private_dir(&cache);
        assert_eq!(mode(&cache), 0o700, "an older version's folder is closed too");
        let file = cache.join("x.bin");
        write_private(&file, b"one").unwrap();
        write_private(&file, b"two").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"two");
        assert_eq!(mode(&file), 0o600);
        assert_eq!(fs::read_dir(&cache).unwrap().count(), 1, "no temp file left");
    }
}
