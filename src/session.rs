use crate::text_cache::Span;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default)]
pub struct SessionMeta {
    pub id: String,
    pub project: String,
    pub branch: String,
    pub name: String,
    pub title: String,
    pub last_message: String,
    pub duration_secs: u64,
    pub timestamp: i64,
    pub file_size: u64,
    pub file_path: PathBuf,
    pub cwd: String,
    pub message_count: u32,
    pub tickets: Vec<String>,
    pub name_lc: String,
    pub title_lc: String,
    pub project_lc: String,
    pub branch_lc: String,
    /// Last permission mode seen ("plan", "acceptEdits", "bypassPermissions", "default", or "").
    pub permission_mode: String,
    /// Claude Code version that produced the session.
    pub cc_version: String,
    /// Skills attributed during the session, sorted + deduped.
    pub skills: Vec<String>,
    /// Files Claude edited (union of tracked backups), sorted.
    pub changed_files: Vec<String>,
    /// `changed_files` newline-joined + lowercased, for substring search.
    pub changed_files_lc: String,
    /// Pull requests Claude Code linked to the session.
    pub prs: Vec<crate::parser::PrLink>,
    /// Latest "while you were away" recap, or empty.
    pub recap: String,
    /// Run without anyone at the keyboard (`claude -p`, the Agent SDK).
    pub headless: bool,
    /// Last used in Claude Desktop.
    pub desktop: bool,
    /// What it cost in US dollars at API prices, subagents included, as
    /// Claude Code counts it (0: not known, or nothing).
    pub cost: f64,
    /// When its transcript was last written to (Unix seconds). Claude Code
    /// deletes old ones by this.
    pub modified: i64,
    /// Where its search text is.
    pub text: Vec<Span>,
    pub subagents: Vec<SubagentText>,
}

/// A subagent's part of its session's search text.
#[derive(Debug, Clone, Default)]
pub struct SubagentText {
    /// Its transcript, under the session's `subagents` folder.
    pub name: String,
    /// What it was asked to do, as written and folded.
    pub description: String,
    pub description_lc: String,
    pub text: Vec<Span>,
}

impl SessionMeta {
    /// Headline shown for the session: its name, else its first message.
    pub fn display_name(&self) -> &str {
        if self.name.is_empty() {
            &self.title
        } else {
            &self.name
        }
    }

    /// What `claude --resume` takes for this session: its ID, or its
    /// transcript when another project folder has a session with the same ID
    /// (a folder copied after a repo moved), which Claude Code might open
    /// instead.
    pub fn resume_as(&self) -> String {
        if self.has_copy() {
            self.file_path.to_string_lossy().into_owned()
        } else {
            self.id.clone()
        }
    }

    /// Another project folder has a session with the same ID.
    pub fn has_copy(&self) -> bool {
        let own = self.file_path.parent();
        let copy = |project: std::fs::DirEntry| {
            let project = project.path();
            Some(project.as_path()) != own
                && self.file_path.file_name().is_some_and(|name| project.join(name).is_file())
        };
        let projects = own.and_then(Path::parent).and_then(|dir| std::fs::read_dir(dir).ok());
        projects.into_iter().flatten().flatten().any(copy)
    }
}

/// Name a session the way Claude Code's `/rename` does: append a
/// `custom-title` entry to its transcript. The file's modification time is
/// restored afterwards so renaming doesn't bump the session to the top of
/// date-sorted lists (sessy's and `claude --resume`'s).
pub fn write_custom_title(path: &Path, session_id: &str, title: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new().read(true).append(true).open(path)?;
    let needs_newline = wait_for_whole_line(&mut file)?;
    let meta = file.metadata()?;
    let mtime = meta.modified().ok();
    let entry = serde_json::json!({
        "type": "custom-title",
        "customTitle": title,
        "sessionId": session_id,
    });
    let mut line = String::new();
    if needs_newline {
        line.push('\n');
    }
    line.push_str(&entry.to_string());
    line.push('\n');
    if let Err(e) = file.write_all(line.as_bytes()) {
        take_back(path, meta.len(), line.as_bytes());
        return Err(e);
    }
    if let Some(t) = mtime {
        let _ = file.set_modified(t);
    }
    Ok(())
}

/// Remove the part of `line` that did get written after byte `at` (a full
/// disk), or the next entry would go on the same line. Not when anything
/// else is there: Claude Code may have written since.
fn take_back(path: &Path, at: u64, line: &[u8]) {
    use std::io::{Read, Seek, SeekFrom};
    // (Windows cuts a file only if it's open for more than appending.)
    let Ok(mut file) = std::fs::OpenOptions::new().read(true).write(true).open(path) else {
        return;
    };
    let mut added = Vec::new();
    let read = file.seek(SeekFrom::Start(at)).and_then(|_| {
        Read::by_ref(&mut file).take(line.len() as u64 + 1).read_to_end(&mut added)
    });
    if read.is_ok() && !added.is_empty() && line.starts_with(&added) {
        let _ = file.set_len(at);
    }
}

/// Claude Code writes a big entry in pieces: a line of ours must not land
/// between them. Gives it a moment to finish the last line, and an error if
/// it doesn't. Returns whether that line still needs its newline (one left
/// unfinished by a crash long ago, or whole without one).
fn wait_for_whole_line(file: &mut std::fs::File) -> std::io::Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
    use std::time::Duration;
    /// Not written to for this long: nobody is in the middle of a line.
    const SETTLED: Duration = Duration::from_secs(10);
    /// How far back the start of the last line is looked for.
    const MAX_LINE: u64 = 64 << 20;
    for wait in [10, 20, 40, 80, 150, 200, 0] {
        let meta = file.metadata()?;
        if meta.len() == 0 {
            return Ok(false);
        }
        file.seek(SeekFrom::Start(meta.len() - 1))?;
        let mut last = [0u8; 1];
        file.read_exact(&mut last)?;
        if last[0] == b'\n' {
            return Ok(false);
        }
        let age = meta.modified().ok().and_then(|t| t.elapsed().ok());
        if age.is_some_and(|age| age > SETTLED) {
            return Ok(true);
        }
        let from = meta.len().saturating_sub(MAX_LINE);
        file.seek(SeekFrom::Start(from))?;
        let mut end = Vec::new();
        Read::by_ref(file).take(meta.len() - from).read_to_end(&mut end)?;
        let line = memchr::memrchr(b'\n', &end).map_or(&end[..], |i| &end[i + 1..]);
        if crate::parser::is_whole_entry(line) {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(wait));
    }
    Err(std::io::Error::other("Claude Code is writing to it right now; try again in a moment"))
}

/// Extract a human-readable project name from a `cwd` path: the path under
/// the home directory, minus a conventional source-root folder (`~/code/foo`,
/// `~/projects/foo`, … → `foo`).
pub fn extract_project_name(cwd: &str, home_dir: &str) -> String {
    const SOURCE_ROOTS: &[&str] = &[
        "code", "src", "dev", "projects", "Projects", "repos", "git", "work", "workspace",
        "Developer", "Code",
    ];
    if home_dir.is_empty() {
        return cwd.to_string();
    }
    if cwd == home_dir {
        return "~".to_string();
    }
    // `C:\Users\me\code\shop` on Windows.
    let separator = if home_dir.contains('\\') { '\\' } else { '/' };
    let Some(rest) = cwd.strip_prefix(&format!("{}{}", home_dir, separator)) else {
        return cwd.to_string();
    };
    for root in SOURCE_ROOTS {
        if let Some(inner) = rest.strip_prefix(&format!("{}{}", root, separator))
            && !inner.is_empty()
        {
            return inner.to_string();
        }
    }
    rest.to_string()
}

/// What a session cost, for its row; `None` when there's nothing to say.
pub fn format_cost(dollars: f64) -> Option<String> {
    match dollars {
        d if d < 0.005 => None,
        d if d < 100.0 => Some(format!("${:.2}", d)),
        d => Some(format!("${:.0}", d)),
    }
}

/// Format file size into human-readable string: "1.2 KB", "34 MB"
pub fn format_file_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{} B", bytes)
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Categorize a session by file size into a label.
pub fn size_category(bytes: u64) -> &'static str {
    if bytes < 1024 * 1024 {
        "quick"
    } else if bytes < 10 * 1024 * 1024 {
        "medium"
    } else if bytes < 30 * 1024 * 1024 {
        "deep"
    } else {
        "massive"
    }
}

/// Format seconds into human-readable duration: "3d4h", "2h12m", "5m", "< 1m"
pub fn format_duration(secs: u64) -> String {
    if secs < 60 {
        return "< 1m".to_string();
    }
    let days = secs / 86400;
    let hours = (secs % 86400) / 3600;
    let minutes = (secs % 3600) / 60;
    if days > 0 {
        format!("{}d{}h", days, hours)
    } else if hours > 0 {
        format!("{}h{}m", hours, minutes)
    } else {
        format!("{}m", minutes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_project_name_from_cwd() {
        let home = "/Users/me";
        assert_eq!(extract_project_name("/Users/me/code/agile-turtles", home), "agile-turtles");
    }

    #[test]
    fn test_project_name_from_cwd_nested() {
        let home = "/Users/me";
        assert_eq!(extract_project_name("/Users/me/code/agile-turtles/side-income", home), "agile-turtles/side-income");
    }

    #[test]
    fn test_project_name_from_cwd_deep() {
        let home = "/Users/me";
        assert_eq!(extract_project_name("/Users/me/code/acme/web", home), "acme/web");
    }

    #[test]
    fn test_project_name_fallback() {
        let home = "/Users/me";
        assert_eq!(extract_project_name("/other/path/project", home), "/other/path/project");
    }

    #[test]
    fn test_format_duration_minutes() {
        assert_eq!(format_duration(300), "5m");
    }

    #[test]
    fn test_format_duration_hours_minutes() {
        assert_eq!(format_duration(7920), "2h12m");
    }

    #[test]
    fn test_format_duration_under_minute() {
        assert_eq!(format_duration(30), "< 1m");
    }

    #[test]
    fn test_format_duration_zero() {
        assert_eq!(format_duration(0), "< 1m");
    }

    #[test]
    fn test_format_duration_exact_hour() {
        assert_eq!(format_duration(3600), "1h0m");
    }

    #[test]
    fn test_write_custom_title_appends_entry_and_keeps_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        // No trailing newline: the entry must still land on its own line.
        std::fs::write(&path, r#"{"type":"user","message":{"content":"hi"}}"#).unwrap();
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        write_custom_title(&path, "abc", "Auth \"rework\"").unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2, "got {:?}", content);
        let entry: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(entry["type"], "custom-title");
        assert_eq!(entry["customTitle"], "Auth \"rework\"");
        assert_eq!(entry["sessionId"], "abc");
        let after = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(before, after, "rename must not bump the session's date");

        let scan = crate::parser::scan_session(&path).unwrap();
        assert_eq!(scan.tail.unwrap().rename, "Auth \"rework\"");
    }

    #[test]
    fn test_a_rename_doesnt_split_a_line_being_written() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let half = r#"{"type":"user","message":{"cont"#;
        std::fs::write(&path, half).unwrap();
        assert!(write_custom_title(&path, "abc", "New").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), half, "left as it was");
        // The rest comes while the rename waits.
        let writer = std::thread::spawn({
            let path = path.clone();
            move || {
                std::thread::sleep(std::time::Duration::from_millis(60));
                let mut claude = std::fs::OpenOptions::new().append(true).open(path).unwrap();
                claude.write_all(b"ent\":\"hi\"}}\n").unwrap();
            }
        });
        write_custom_title(&path, "abc", "New").unwrap();
        writer.join().unwrap();
        let scan = crate::parser::scan_session(&path).unwrap();
        assert_eq!((scan.head.title.as_str(), scan.tail.unwrap().rename.as_str()), ("hi", "New"));
        // What a crash left unfinished long ago doesn't stop it.
        std::fs::write(&path, half).unwrap();
        let file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60)).unwrap();
        write_custom_title(&path, "abc", "New").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 2);
    }

    #[test]
    fn test_only_our_own_half_line_is_taken_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let line = b"{\"type\":\"custom-title\"}\n";
        for (added, left) in [("{\"type\":\"cus", ""), ("", ""), ("{\"type\":\"user\"}\n", "{\"type\":\"user\"}\n")] {
            std::fs::write(&path, format!("one\n{}", added)).unwrap();
            take_back(&path, 4, line);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("one\n{}", left));
        }
    }

    #[test]
    fn test_format_cost() {
        let shown = |d| format_cost(d).unwrap_or_default();
        assert_eq!([shown(0.0), shown(0.004), shown(0.005), shown(12.345), shown(1234.5)], ["", "", "$0.01", "$12.35", "$1234"]);
    }

    #[test]
    fn test_a_copied_session_is_resumed_by_its_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let at = |project: &str, id: &str| {
            std::fs::create_dir_all(dir.path().join(project)).unwrap();
            let file_path = dir.path().join(project).join(format!("{}.jsonl", id));
            std::fs::write(&file_path, "{}\n").unwrap();
            SessionMeta { id: id.into(), file_path, ..Default::default() }
        };
        let (own, copy, single) = (at("-old", "a"), at("-new", "a"), at("-new", "b"));
        assert_eq!(own.resume_as(), own.file_path.to_string_lossy());
        assert_eq!(copy.resume_as(), copy.file_path.to_string_lossy());
        assert_eq!(single.resume_as(), "b");
    }

    #[test]
    fn test_project_name_on_windows() {
        let home = r"C:\Users\me";
        assert_eq!(extract_project_name(r"C:\Users\me\code\shop", home), "shop");
        assert_eq!(extract_project_name(r"C:\Users\me\notes\2026", home), r"notes\2026");
        assert_eq!(extract_project_name(r"C:\Users\me", home), "~");
        assert_eq!(extract_project_name(r"D:\work", home), r"D:\work");
    }

    #[test]
    fn test_format_duration_days() {
        // Resumed sessions span days; "312h8m" is unreadable.
        assert_eq!(format_duration(13 * 86400 + 5 * 3600 + 120), "13d5h");
    }

    #[test]
    fn test_project_name_other_source_roots() {
        let home = "/home/ann";
        assert_eq!(extract_project_name("/home/ann/projects/shop", home), "shop");
        assert_eq!(extract_project_name("/home/ann/notes", home), "notes");
        assert_eq!(extract_project_name("/home/ann/code", home), "code");
        assert_eq!(extract_project_name("/home/ann", home), "~");
    }

    #[test]
    fn test_session_meta_has_search_fields() {
        let m = SessionMeta {
            id: "x".into(),
            project: "P".into(),
            branch: "main".into(),
            name: String::new(),
            title: "Title".into(),
            last_message: String::new(),
            duration_secs: 0,
            timestamp: 0,
            file_size: 0,
            file_path: std::path::PathBuf::from("/tmp/x"),
            cwd: String::new(),
            message_count: 0,
            tickets: vec!["PROJ-1".into()],
            name_lc: String::new(),
            title_lc: "title".into(),
            project_lc: "p".into(),
            branch_lc: "main".into(),
            permission_mode: String::new(),
            cc_version: String::new(),
            skills: vec![],
            changed_files: vec![],
            changed_files_lc: String::new(),
            prs: vec![],
            recap: String::new(),
            ..Default::default()
        };
        assert_eq!(m.tickets[0], "PROJ-1");
        assert_eq!(m.title_lc, "title");
    }
}
