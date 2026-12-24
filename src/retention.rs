//! When Claude Code deletes a transcript: `cleanupPeriodDays` (30 unless
//! set) after it was last written to. It does so without a word, at the
//! start of some later session.

use crate::session::SessionMeta;
use serde_json::Value;
use std::path::{Path, PathBuf};

const DAY: i64 = 86400;
/// Sessions with less time left than this are marked in the list.
pub const SOON_DAYS: i64 = 7;
pub const DEFAULT_DAYS: i64 = 30;

#[derive(Debug, Clone, PartialEq)]
pub struct Retention {
    /// `None`: can't be told, and then Claude Code deletes nothing either.
    pub days: Option<i64>,
    /// The limit for sessions of Claude Desktop, which are otherwise kept.
    pub desktop_days: Option<i64>,
    /// An organization's settings say how long, or may: not for sessy to get
    /// around.
    pub managed: bool,
    /// They do for certain: for every session, or for Claude Desktop's.
    pub ruled: bool,
    pub desktop_ruled: bool,
}

impl Default for Retention {
    fn default() -> Self {
        Self { days: Some(DEFAULT_DAYS), desktop_days: None, managed: false, ruled: false, desktop_ruled: false }
    }
}

impl Retention {
    pub fn load() -> Self {
        let config = crate::index::claude_config_dir();
        let mut managed = managed_sources();
        managed.push(vec![from_file(&config.join("remote-settings.json"))]);
        Self::read(&config.join("settings.json"), &managed)
    }

    /// `managed`: an organization's settings, by the way they came; those of
    /// one way add up. (A project's own settings can set the period too; the
    /// sweep then goes by where the next session happens to start, which
    /// nobody can foresee.)
    fn read(user: &Path, managed: &[Vec<Source>]) -> Self {
        let days = |settings: &Value, key: &str| settings.get(key).and_then(Value::as_i64).filter(|d| *d >= 1);
        let ways: Vec<Vec<&Source>> = managed
            .iter()
            .map(|way| way.iter().filter(|source| !source.is_empty()).collect::<Vec<_>>())
            .filter(|way| !way.is_empty())
            .collect();
        let rules: Vec<&Source> = ways.iter().flatten().filter(|source| source.may_rule()).copied().collect();
        if !rules.is_empty() {
            let says = |key: &str| rules.iter().any(|source| source.says(key));
            // What such a program says takes the place of the rest.
            let helper = says(HELPER);
            // Which of several counts is a science of its own.
            let days = match (&ways[..], &rules[..]) {
                ([_], [Source::Text(bytes)]) if !helper => {
                    serde_json::from_slice(bytes).ok().and_then(|settings| days(&settings, KEY))
                }
                _ => None,
            };
            return Self {
                days,
                desktop_days: days,
                managed: true,
                ruled: !helper && says(KEY),
                desktop_ruled: !helper && says(DESKTOP_KEY),
            };
        }
        let settings: Value = match std::fs::read(user) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(settings) => settings,
                Err(_) => return Self { days: None, ..Self::default() },
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(_) => return Self { days: None, ..Self::default() },
        };
        let own = match settings.get(KEY) {
            None => Some(DEFAULT_DAYS),
            Some(_) => days(&settings, KEY),
        };
        // It's deleted once it's older than both.
        let desktop = days(&settings, DESKTOP_KEY);
        let desktop_days = own.zip(desktop).map(|(own, desktop)| own.max(desktop));
        Self { days: own, desktop_days, ..Self::default() }
    }

    /// Whether an organization says how long such a session is kept. (How
    /// long exactly can still be unknown.)
    pub fn is_ruled(&self, desktop: bool) -> bool {
        self.ruled || (desktop && self.desktop_ruled)
    }

    /// How many days Claude Code keeps a session, if it deletes any.
    pub fn period(&self, desktop: bool) -> Option<i64> {
        if desktop { self.desktop_days } else { self.days }
    }

    /// Whole days until Claude Code may delete `session`, 0 when it's due.
    pub fn days_left(&self, session: &SessionMeta, now: i64) -> Option<i64> {
        let days = self.period(session.desktop)?;
        let due = session.modified.checked_add(days.checked_mul(DAY)?)?;
        Some((due - now).max(0) / DAY)
    }

    /// `days_left` when that's soon.
    pub fn ends_soon(&self, session: &SessionMeta, now: i64) -> Option<i64> {
        self.days_left(session, now).filter(|left| *left < SOON_DAYS)
    }
}

const KEY: &str = "cleanupPeriodDays";
const DESKTOP_KEY: &str = "desktopSessionCleanupPeriodDays";
/// A program an organization has say what its settings are.
const HELPER: &str = "policyHelper";

/// A place an organization can put its settings.
enum Source {
    Absent,
    Unreadable,
    Text(Vec<u8>),
}

impl Source {
    fn is_empty(&self) -> bool {
        match self {
            Source::Absent => true,
            Source::Unreadable => false,
            Source::Text(bytes) => bytes.trim_ascii() == b"{}",
        }
    }

    /// Whether it says how long transcripts are kept, or may: one that can't
    /// be read, and one that leaves it to a program (`policyHelper`).
    fn may_rule(&self) -> bool {
        match self {
            Source::Absent => false,
            Source::Unreadable => true,
            Source::Text(_) => {
                !self.is_whole() || self.says(KEY) || self.says(DESKTOP_KEY) || self.says(HELPER)
            }
        }
    }

    /// Not half written, or something else altogether. (Not every kind of
    /// file it can be in is JSON.)
    fn is_whole(&self) -> bool {
        let Source::Text(bytes) = self else {
            return false;
        };
        bytes.starts_with(b"bplist")
            || bytes.starts_with(b"<?xml")
            || serde_json::from_slice::<Value>(bytes).is_ok_and(|v| v.is_object())
    }

    /// Whether `key` is in there for certain.
    fn says(&self, key: &str) -> bool {
        matches!(self, Source::Text(bytes) if memchr::memmem::find(bytes, key.as_bytes()).is_some()) && self.is_whole()
    }
}

fn from_file(path: &Path) -> Source {
    match std::fs::read(path) {
        Ok(bytes) => Source::Text(bytes),
        // (A link that leads nowhere is there.)
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && std::fs::symlink_metadata(path).is_err() => {
            Source::Absent
        }
        Err(_) => Source::Unreadable,
    }
}

/// `managed-settings.json` and what's in `managed-settings.d`.
fn from_folder(dir: &Path) -> Vec<Source> {
    let mut sources = vec![from_file(&dir.join("managed-settings.json"))];
    match std::fs::read_dir(dir.join("managed-settings.d")) {
        Ok(entries) => {
            let paths = entries.flatten().map(|e| e.path());
            sources.extend(paths.filter(|p| p.extension().is_some_and(|x| x == "json")).map(|p| from_file(&p)));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => sources.push(Source::Unreadable),
    }
    sources
}

/// Where an organization's settings are on this system.
#[cfg(target_os = "macos")]
fn managed_sources() -> Vec<Vec<Source>> {
    let mut profile = Vec::new();
    let profiles = Path::new("/Library/Managed Preferences");
    const PROFILE: &str = "com.anthropic.claudecode.plist";
    profile.push(from_file(&profiles.join(PROFILE)));
    if let Some(user) = dirs::home_dir().as_deref().and_then(Path::file_name) {
        profile.push(from_file(&profiles.join(user).join(PROFILE)));
    }
    vec![from_folder(Path::new("/Library/Application Support/ClaudeCode")), profile]
}

#[cfg(windows)]
fn managed_sources() -> Vec<Vec<Source>> {
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    let mut sources = vec![from_folder(Path::new(r"C:\Program Files\ClaudeCode"))];
    for root in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
        let key = winreg::RegKey::predef(root).open_subkey(r"SOFTWARE\Policies\ClaudeCode");
        sources.push(vec![match key.and_then(|key| key.get_value::<String, _>("Settings")) {
            Ok(text) => Source::Text(text.into_bytes()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Source::Absent,
            Err(_) => Source::Unreadable,
        }]);
    }
    sources
}

#[cfg(not(any(target_os = "macos", windows)))]
fn managed_sources() -> Vec<Vec<Source>> {
    // WSL can take over the settings of the Windows it runs in.
    vec![from_folder(Path::new("/etc/claude-code")), from_folder(Path::new("/mnt/c/Program Files/ClaudeCode"))]
}

fn said_file() -> PathBuf {
    crate::cache_dir::cache_dir().join("cleanup-note")
}

fn today() -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    crate::dates::local_day(now.as_secs() as i64).map(|d| d.to_string()).unwrap_or_default()
}

/// The note about sessions that end soon was shown today.
pub fn said_today() -> bool {
    std::fs::read_to_string(said_file()).is_ok_and(|day| day == today())
}

pub fn say_no_more_today() {
    let _ = crate::cache_dir::write_private(&said_file(), today().as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_period_comes_from_the_settings() {
        let dir = tempfile::tempdir().unwrap();
        let (user, managed) = (dir.path().join("settings.json"), dir.path().join("managed-settings.json"));
        let read = || Retention::read(&user, &[from_folder(dir.path())]);
        assert_eq!(read(), Retention::default());
        for (text, days) in [
            ("{}", Some(30)),
            (r#"{"cleanupPeriodDays": 60}"#, Some(60)),
            // Claude Code deletes nothing until these are fixed.
            (r#"{"cleanupPeriodDays": "60"}"#, None),
            (r#"{"cleanupPeriodDays": 60"#, None),
        ] {
            std::fs::write(&user, text).unwrap();
            assert_eq!((read().days, read().managed), (days, false), "{}", text);
        }
        std::fs::write(&managed, r#"{"model": "opus"}"#).unwrap();
        assert!(!read().managed);
        std::fs::write(&managed, r#"{"cleanupPeriodDays": 7}"#).unwrap();
        assert_eq!((read().days, read().managed), (Some(7), true));
        for text in ["bplist00 cleanupPeriodDays", r#"{"cleanupPeriodDays": "7"}"#, r#"{"model": "#, r#"{"policyHelper": {}}"#, r#"{"desktopSessionCleanupPeriodDays": 9}"#] {
            std::fs::write(&managed, text).unwrap();
            assert_eq!((read().days, read().managed), (None, true), "{}", text);
            let whole = text.contains("eanupPeriodDays");
            let desktops = text.contains("desktop");
            assert_eq!((read().is_ruled(false), read().is_ruled(true)), (whole && !desktops, whole), "{}", text);
        }
        std::fs::write(&managed, r#"{"policyHelper": {}, "cleanupPeriodDays": 7}"#).unwrap();
        assert_eq!((read().days, read().managed, read().is_ruled(true)), (None, true, false), "the program says");
        std::fs::write(&managed, "bplist00 model").unwrap();
        assert!(!read().managed);
        // Each team's own file.
        let more = dir.path().join("managed-settings.d");
        std::fs::create_dir(&more).unwrap();
        std::fs::write(more.join("10-legal.json"), r#"{"cleanupPeriodDays": 14}"#).unwrap();
        std::fs::write(more.join("20-security.json"), r#"{"cleanupPeriodDays": 5}"#).unwrap();
        assert_eq!((read().days, read().managed), (None, true), "one of them, whichever");
        assert!(read().is_ruled(false), "but there is a rule");
        std::fs::remove_file(more.join("20-security.json")).unwrap();
        assert_eq!((read().days, read().managed), (Some(14), true));
        // What came another way may count instead.
        let other = [from_folder(dir.path()), vec![Source::Text(br#"{"model": "opus"}"#.to_vec())]];
        assert_eq!((Retention::read(&user, &other).days, Retention::read(&user, &other).managed), (None, true));
        let nothing = [from_folder(dir.path()), vec![Source::Text(b"{}".to_vec())], vec![Source::Absent]];
        assert_eq!(Retention::read(&user, &nothing).days, Some(14));
        std::fs::remove_dir_all(&more).unwrap();
        // There, but not to be read.
        std::fs::write(&more, "").unwrap();
        #[cfg(unix)]
        {
            assert_eq!((read().days, read().managed), (None, true));
            assert!(!read().is_ruled(true), "there may be no rule");
            std::fs::write(&managed, r#"{"cleanupPeriodDays": 7}"#).unwrap();
            assert!(read().is_ruled(false), "by the one that can be read");
            std::fs::remove_file(&more).unwrap();
            std::fs::remove_file(&managed).unwrap();
            assert!(!read().managed);
            std::os::unix::fs::symlink("nowhere", &managed).unwrap();
            assert!(read().managed && !read().is_ruled(true));
        }
    }

    #[test]
    fn days_left_count_from_the_last_write() {
        let now = 1_000 * DAY;
        let at = |days_ago: i64, desktop| SessionMeta { modified: now - days_ago * DAY, desktop, ..Default::default() };
        let r = Retention::default();
        assert_eq!(r.days_left(&at(0, false), now), Some(30));
        assert_eq!(r.ends_soon(&at(23, false), now), None);
        assert_eq!(r.ends_soon(&at(24, false), now), Some(6));
        assert_eq!(r.ends_soon(&at(40, false), now), Some(0));
        assert_eq!(r.ends_soon(&at(40, true), now), None, "Claude Desktop's are kept");
        let huge = Retention { days: Some(i64::MAX), ..Default::default() };
        assert_eq!(huge.days_left(&at(1, false), now), None);
    }
}
