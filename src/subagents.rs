//! Subagent transcripts (`<session id>/subagents/agent-<id>.jsonl`, or a
//! folder deeper for a workflow's, next to an `agent-<id>.meta.json` holding
//! the task's description) are searched as part of their session.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

#[derive(Debug, Clone, PartialEq)]
pub struct SubagentFile {
    /// Its path under the session's `subagents` folder.
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
    /// Nanoseconds since the epoch: a subagent often starts within the same
    /// second as the turn that launched it.
    pub mtime: i64,
    /// Its `.meta.json` (the description): size and mtime hashed, 0 when
    /// there's none. Can be written after the transcript.
    pub meta: i64,
}

pub fn mtime_nanos(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as i64)
}

/// `<id>/subagents` next to the transcript `<id>.jsonl`.
pub fn dir(transcript: &Path) -> PathBuf {
    transcript.with_extension("").join("subagents")
}

/// The session's subagent transcripts, by name.
pub fn list(transcript: &Path) -> Vec<SubagentFile> {
    /// Folders below `subagents` looked into (`workflows/<run>/`).
    const DEPTH: usize = 3;
    let mut files = Vec::new();
    collect(&dir(transcript), "", DEPTH, &mut files);
    files.sort_by(|a, b| a.name.cmp(&b.name));
    files
}

fn collect(dir: &Path, prefix: &str, depth: usize, out: &mut Vec<SubagentFile>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let path = e.path();
        // A name that isn't text can't be kept in the index.
        let Some(name) = e.file_name().to_str().map(|n| format!("{}{}", prefix, n)) else {
            continue;
        };
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            if depth > 0 {
                collect(&path, &format!("{}/", name), depth - 1, out);
            }
            continue;
        }
        if path.extension().and_then(|x| x.to_str()) != Some("jsonl") {
            continue;
        }
        // (Opening a pipe would wait forever.)
        let Some(meta) = fs::metadata(&path).ok().filter(|m| m.is_file()) else {
            continue;
        };
        let description = fs::metadata(path.with_extension("meta.json"))
            .ok()
            .filter(|m| m.is_file())
            .map_or(0, |m| (m.len() as i64).wrapping_mul(0x100000001b3) ^ mtime_nanos(&m));
        out.push(SubagentFile {
            name,
            path,
            size: meta.len(),
            mtime: mtime_nanos(&meta),
            meta: description,
        });
    }
}

/// What the subagent was asked to do (its `.meta.json` `description`), on
/// one line; empty when there's none.
pub fn description(transcript: &Path) -> String {
    let meta = transcript.with_extension("meta.json");
    if !fs::metadata(&meta).is_ok_and(|m| m.is_file()) {
        return String::new();
    }
    fs::read_to_string(meta)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("description")?.as_str().map(str::to_string))
        .map(|d| crate::parser::one_line(&d, 200))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_s_subagents_are_found_by_name_workflows_included() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("s1.jsonl");
        assert!(list(&transcript).is_empty());
        let sub = dir.path().join("s1/subagents");
        let run = sub.join("workflows/wf_1");
        fs::create_dir_all(&run).unwrap();
        fs::write(sub.join("agent-b.jsonl"), "{}\n").unwrap();
        fs::write(sub.join("agent-a.jsonl"), "{}\n").unwrap();
        fs::write(sub.join("agent-a.meta.json"), r#"{"description":"Check  the\nLocks"}"#).unwrap();
        fs::write(run.join("agent-c.jsonl"), "{}\n").unwrap();
        let files = list(&transcript);
        let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["agent-a.jsonl", "agent-b.jsonl", "workflows/wf_1/agent-c.jsonl"]);
        assert_eq!(files[2].path, run.join("agent-c.jsonl"));
        assert_eq!(description(&files[0].path), "Check the Locks");
        assert_eq!(description(&files[1].path), "");
        assert!(files[0].meta != 0 && files[1].meta == 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_pipe_among_them_isnt_opened() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("s1/subagents");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("agent-a.jsonl"), "{}\n").unwrap();
        for name in ["agent-b.jsonl", "agent-a.meta.json"] {
            let path = std::ffi::CString::new(sub.join(name).to_str().unwrap()).unwrap();
            // SAFETY: a valid path.
            assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        }
        let files = list(&dir.path().join("s1.jsonl"));
        assert_eq!(files.len(), 1);
        assert_eq!((files[0].meta, description(&files[0].path)), (0, String::new()));
    }

    #[test]
    fn a_description_written_later_changes_its_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("s1/subagents");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("agent-a.jsonl"), "{}\n").unwrap();
        let before = list(&dir.path().join("s1.jsonl"));
        fs::write(sub.join("agent-a.meta.json"), r#"{"description":"Check"}"#).unwrap();
        let after = list(&dir.path().join("s1.jsonl"));
        assert_ne!(before[0].meta, after[0].meta);
    }
}
