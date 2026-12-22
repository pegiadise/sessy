//! Sessions open in a running Claude Code right now. Every Claude Code
//! process with a conversation keeps `<config>/sessions/<pid>.json` holding
//! its `sessionId`, a `status` ("busy" while it works) and its `kind`
//! ("interactive", or "bg" for one running in the background).

use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveSession {
    pub pid: u32,
    /// Claude is working (vs. waiting for input).
    pub busy: bool,
    /// It runs in the background: resuming it opens it here (`claude
    /// attach`) instead of starting a second Claude Code on it.
    pub background: bool,
}

struct PidFile {
    pid: u32,
    session_id: String,
    busy: bool,
    background: bool,
    /// When Claude Code started (Unix milliseconds).
    started_at: Option<i64>,
    /// Its process's start as the system gives it (clock ticks since boot on
    /// Linux, a date on macOS).
    proc_start: Option<String>,
}

impl PidFile {
    /// Only the pid and session have to be there: a session that's open must
    /// not look closed because another field has changed its form.
    fn parse(text: &str) -> Option<Self> {
        let file: Value = serde_json::from_str(text).ok()?;
        let text = |key: &str| file.get(key).and_then(Value::as_str);
        Some(Self {
            pid: u32::try_from(file.get("pid")?.as_u64()?).ok()?,
            session_id: text("sessionId").filter(|id| !id.is_empty())?.to_string(),
            busy: text("status") == Some("busy"),
            background: text("kind") == Some("bg"),
            started_at: file.get("startedAt").and_then(|v| match v {
                Value::String(s) => crate::dates::parse_timestamp(s)?.checked_mul(1000),
                v => v.as_i64().or_else(|| v.as_f64().map(|ms| ms as i64)),
            }),
            proc_start: match file.get("procStart") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(v) => Some(v.to_string()),
            },
        })
    }
}

/// `~/.claude/sessions` (or under `$CLAUDE_CONFIG_DIR`).
pub fn sessions_dir() -> PathBuf {
    crate::index::claude_config_dir().join("sessions")
}

/// Live sessions by session ID. Files left behind by a process that has
/// since exited are ignored.
pub fn scan(dir: &Path) -> HashMap<String, LiveSession> {
    scan_with(dir, still_running)
}

/// Whether the process that wrote `file` is still there, and not another one
/// that has its pid by now.
fn still_running(file: &PidFile) -> bool {
    pid_alive(file.pid) && !started_later(file)
}

/// Whether the process with the file's pid started after Claude Code wrote
/// the file. (Not when that can't be told.)
fn started_later(file: &PidFile) -> bool {
    /// Clocks that differ a little (seconds) don't make it another process.
    const SLACK: i64 = 60;
    let (Some(process), Some(claude)) = (process_start(file.pid), file.started_at) else {
        return false;
    };
    // The date is worked out from today's clock on Linux, which may have been
    // set since; the system's own number for it settles that.
    process.date > claude / 1000 + SLACK && (process.raw.is_none() || process.raw != file.proc_start)
}

struct ProcessStart {
    /// Unix seconds.
    date: i64,
    /// Clock ticks since boot (Linux).
    raw: Option<String>,
}

fn scan_with(dir: &Path, alive: impl Fn(&PidFile) -> bool) -> HashMap<String, LiveSession> {
    let mut live = HashMap::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return live;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_file = std::fs::metadata(&path).is_ok_and(|m| m.is_file());
        if !is_file || path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Some(file) = PidFile::parse(&text).filter(|file| alive(file)) else {
            continue;
        };
        let session = LiveSession { pid: file.pid, busy: file.busy, background: file.background };
        // Should two have it open, the one at a terminal counts.
        let known = live.entry(file.session_id).or_insert(session);
        if known.background {
            *known = session;
        }
    }
    live
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // Signal 0 only checks that the process exists; EPERM means it exists
    // but belongs to someone else.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// When process `pid` started, if that can be told.
#[cfg(target_os = "macos")]
fn process_start(pid: u32) -> Option<ProcessStart> {
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    // SAFETY: the buffer is as big as the size passed, and all zeros is a
    // valid `proc_bsdinfo`.
    let info = unsafe {
        let read = libc::proc_pidinfo(
            libc::c_int::try_from(pid).ok()?,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        );
        if read != size {
            return None;
        }
        info.assume_init()
    };
    Some(ProcessStart { date: i64::try_from(info.pbi_start_tvsec).ok()?, raw: None })
}

#[cfg(target_os = "linux")]
fn process_start(pid: u32) -> Option<ProcessStart> {
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    // The command name (in parentheses) can hold anything; the start time is
    // the 20th field after it, in clock ticks since boot.
    let raw = stat.rsplit_once(')')?.1.split_whitespace().nth(19)?.to_string();
    let boot = std::fs::read_to_string("/proc/stat").ok()?;
    let boot: i64 = boot.lines().find_map(|l| l.strip_prefix("btime "))?.trim().parse().ok()?;
    // SAFETY: a plain query.
    let per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as i64;
    Some(ProcessStart { date: boot + raw.parse::<i64>().ok()? / per_second.max(1), raw: Some(raw) })
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn process_start(_pid: u32) -> Option<ProcessStart> {
    None
}

/// No cheap liveness check without extra dependencies: a pid file left by
/// a crashed process would mark its session open forever, so live
/// detection is off.
#[cfg(not(unix))]
fn pid_alive(_pid: u32) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_reads_live_pid_files_and_skips_dead_ones() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, body: &str| std::fs::write(dir.path().join(name), body).unwrap();
        write(
            "100.json",
            r#"{"pid":100,"sessionId":"aaa","cwd":"/x","status":"busy","kind":"interactive"}"#,
        );
        write(
            "200.json",
            r#"{"pid":200,"sessionId":"bbb","status":"idle"}"#,
        );
        write(
            "300.json",
            r#"{"pid":300,"sessionId":"ccc","status":"busy"}"#,
        );
        write("400.json", "not json");
        write("100.abcdef.key", "secret");

        let live = scan_with(dir.path(), |file| file.pid != 300);
        assert_eq!(live.len(), 2);
        assert_eq!(live["aaa"], LiveSession { pid: 100, busy: true, background: false });
        assert_eq!(live["bbb"], LiveSession { pid: 200, busy: false, background: false });
        assert!(!live.contains_key("ccc"), "its process is gone");
    }

    #[test]
    fn background_sessions_are_told_apart() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, body: &str| std::fs::write(dir.path().join(name), body).unwrap();
        write("1.json", r#"{"pid":1,"sessionId":"a","kind":"bg","status":"busy"}"#);
        write("2.json", r#"{"pid":2,"sessionId":"b","kind":"bg"}"#);
        write("3.json", r#"{"pid":3,"sessionId":"b","kind":"interactive"}"#);
        let live = scan_with(dir.path(), |_| true);
        assert_eq!(live["a"], LiveSession { pid: 1, busy: true, background: true });
        assert_eq!(live["b"], LiveSession { pid: 3, busy: false, background: false });
    }

    #[test]
    fn a_field_in_another_form_doesnt_make_it_look_closed() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, body: &str| std::fs::write(dir.path().join(name), body).unwrap();
        write("1.json", r#"{"pid":1,"sessionId":"a","status":null,"startedAt":null}"#);
        write("2.json", r#"{"pid":2,"sessionId":"b","status":{"now":"busy"},"procStart":7}"#);
        write("3.json", r#"{"pid":3,"sessionId":"c","startedAt":"2099-12-22T10:00:00Z"}"#);
        write("4.json", r#"{"pid":4,"sessionId":""}"#);
        write("5.json", r#"{"pid":-5,"sessionId":"e"}"#);
        let live = scan_with(dir.path(), |_| true);
        let mut open: Vec<&str> = live.keys().map(String::as_str).collect();
        open.sort();
        assert_eq!(open, ["a", "b", "c"]);
        let file = PidFile::parse(r#"{"pid":3,"sessionId":"c","startedAt":"2026-11-10T11:00:00Z"}"#);
        assert_eq!(file.unwrap().started_at, Some(1_794_308_400_000));
    }

    #[test]
    fn scan_of_a_missing_dir_is_empty() {
        assert!(scan(Path::new("/does/not/exist")).is_empty());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_pid_taken_over_by_another_process_is_not_claude() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let file = |started_at| PidFile {
            pid: std::process::id(),
            session_id: "a".into(),
            busy: false,
            background: false,
            started_at,
            proc_start: None,
        };
        assert!(still_running(&file(Some(now))));
        assert!(!still_running(&file(Some(now - 3_600_000))), "this process is younger than that");
        assert!(still_running(&file(None)), "can't tell: it's running");
        // Linux: the clock was set forward since, but it's the same process.
        let mut same = file(Some(now - 3_600_000));
        same.proc_start = process_start(same.pid).unwrap().raw;
        assert_eq!(still_running(&same), cfg!(target_os = "linux"));
    }

    #[cfg(unix)]
    #[test]
    fn own_process_is_alive() {
        assert!(pid_alive(std::process::id()));
        assert!(!pid_alive(0));
    }
}
