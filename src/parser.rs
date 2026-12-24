use crate::dates::{local_day, parse_timestamp, Date};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

fn ticket_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // ASCII word boundaries: Unicode `\b` sends every line with a
        // non-ASCII char to the slow engine (seconds on a big transcript).
        Regex::new(r"(?-u:\b)[A-Z][A-Z0-9]{1,9}-\d{1,7}(?-u:\b)|(?:^|[^A-Za-z0-9_])#\d{1,7}(?-u:\b)")
            .unwrap()
    })
}

fn extract_tickets(text: &str, found: &mut dyn FnMut(&str)) {
    for m in ticket_regex().find_iter(text) {
        let s = m.as_str();
        found(s.find('#').map_or(s, |pos| &s[pos..]));
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Role {
    User,
    Assistant,
}

/// Who produced a preview line. `Tool` lines are only emitted when tool
/// activity is requested; `Recap` is Claude Code's "while you were away"
/// summary, pinned to the top of the preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Speaker {
    User,
    Assistant,
    Tool,
    Recap,
    /// A date rule ("Tue Nov 10, 2026") where a multi-day session moves on
    /// to the next day. Not a message: never searched, counted or exported.
    Day,
}

impl Speaker {
    /// Render prefix shown before the message text.
    pub fn prefix(self) -> &'static str {
        match self {
            Speaker::User => "USER: ",
            Speaker::Assistant => "ASST: ",
            Speaker::Tool => "TOOL: ",
            Speaker::Recap => "RECAP ",
            Speaker::Day => "      ",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConversationMessage {
    pub role: Role,
    pub text: String,
    /// Taken back in Claude Code (see `Branches`).
    pub rewound: bool,
}

/// The entry on `line`. Claude Code cuts text by UTF-16 units, so a line can
/// hold half an emoji (`\ud83d` without its other half), which isn't valid
/// JSON text; the half becomes `\u{FFFD}` instead of the message being lost.
pub fn parse_entry(line: &[u8]) -> Option<Value> {
    serde_json::from_slice(line).ok().or_else(|| serde_json::from_slice(&mended(line)?).ok())
}

/// `line` with what isn't text in it replaced, `None` when nothing was.
fn mended(line: &[u8]) -> Option<Vec<u8>> {
    /// The UTF-16 unit an escape (`\uXXXX`) at the start of `s` stands for.
    fn unit(s: &[u8]) -> Option<u16> {
        let hex = s.strip_prefix(b"\\u")?.get(..4)?;
        u16::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()
    }
    let line = String::from_utf8_lossy(line);
    let mut changed = matches!(line, std::borrow::Cow::Owned(_));
    let line = line.as_bytes();
    let mut out = Vec::with_capacity(line.len());
    let mut at = 0;
    while at < line.len() {
        let next = memchr::memchr(b'\\', &line[at..]).map_or(line.len(), |i| at + i);
        out.extend_from_slice(&line[at..next]);
        at = next;
        let len = match (unit(&line[at..]), line.get(at + 6..).and_then(unit)) {
            (Some(0xD800..=0xDBFF), Some(0xDC00..=0xDFFF)) => 12,
            (Some(0xD800..=0xDFFF), _) => {
                out.extend_from_slice(b"\\ufffd");
                changed = true;
                at += 6;
                continue;
            }
            // Any other escape: it and what it escapes (`\\`, `\"`).
            _ => 2,
        };
        let to = (at + len).min(line.len());
        out.extend_from_slice(&line[at..to]);
        at = to;
    }
    changed.then_some(out)
}

/// A pull request Claude Code linked to the session (`type: "pr-link"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrLink {
    pub repo: String,
    pub number: u64,
    pub url: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HeadMeta {
    pub title: String,
    pub branch: String,
    pub slug: String,
    pub first_timestamp: String,
}

pub struct TailMeta {
    pub last_human_message: String,
    pub last_timestamp: String,
    pub rename: String,
}

fn flag(entry: &Value, key: &str) -> bool {
    entry.get(key).and_then(|v| v.as_bool()) == Some(true)
}

/// Text of a turn the person actually typed, or `None` for everything else
/// stored as `type:"user"`: tool results, injected/meta turns, compaction
/// summaries, messages from other sessions or background tasks, interrupt
/// markers, and command noise. Handles both content forms — a plain string,
/// and a block array (text + pasted images). A slash command typed with
/// arguments counts as a human turn ("/loop fix the tests"). A prompt typed
/// while Claude was busy is stored as a queued-command attachment instead,
/// and counts too.
pub fn human_text(entry: &Value) -> Option<String> {
    if let Some(prompt) = queued_prompt(entry) {
        return typed_text(prompt);
    }
    if entry.get("type").and_then(|t| t.as_str()) != Some("user")
        || flag(entry, "isMeta")
        || flag(entry, "isCompactSummary")
        || flag(entry, "isVisibleInTranscriptOnly")
        || entry.get("toolUseResult").is_some()
    {
        return None;
    }
    // Newer Claude Code tags every turn with its origin; only "human" is typed.
    if let Some(kind) = entry
        .get("origin")
        .and_then(|o| o.get("kind"))
        .and_then(|k| k.as_str())
        && kind != "human"
    {
        return None;
    }
    typed_text(entry.get("message")?.get("content")?)
}

/// The `prompt` of a queued-command attachment the person typed (Claude
/// Code stores prompts sent while it's busy this way, often never as a
/// `type:"user"` turn). Not task notifications or messages from other
/// sessions, which are queued the same way.
fn queued_prompt(entry: &Value) -> Option<&Value> {
    if entry.get("type").and_then(|t| t.as_str()) != Some("attachment") {
        return None;
    }
    let attachment = entry.get("attachment")?;
    if attachment.get("type").and_then(|t| t.as_str()) != Some("queued_command")
        || attachment.get("commandMode").and_then(|m| m.as_str()) != Some("prompt")
    {
        return None;
    }
    let origin = attachment
        .get("origin")
        .and_then(|o| o.get("kind"))
        .and_then(|k| k.as_str());
    if origin.is_some_and(|kind| kind != "human") {
        return None;
    }
    attachment.get("prompt")
}

/// What a person typed, from message content (a string, or text and image
/// blocks). Blocks the client injects (IDE context, reminders) are skipped,
/// so they don't become the title or hide the words after them.
fn typed_text(content: &Value) -> Option<String> {
    let text = match content {
        Value::String(s) => s.trim().to_string(),
        Value::Array(blocks) => {
            let mut parts: Vec<&str> = Vec::new();
            let mut noise: Option<&str> = None;
            let mut has_image = false;
            for block in blocks {
                match block.get("type").and_then(|t| t.as_str()) {
                    Some("text") => {
                        if let Some(t) = block.get("text").and_then(|t| t.as_str()) {
                            if is_command_noise(t) || is_injected_context(t) {
                                noise.get_or_insert(t);
                            } else {
                                parts.push(t);
                            }
                        }
                    }
                    Some("image") => has_image = true,
                    Some("tool_result") => return None,
                    _ => {}
                }
            }
            let joined = parts.join("\n").trim().to_string();
            match (joined.is_empty(), has_image, noise) {
                (false, _, _) => joined,
                (true, true, _) => "[Image]".to_string(),
                (true, false, Some(noise)) => return command_invocation(noise),
                (true, false, None) => return None,
            }
        }
        _ => return None,
    };
    if text.is_empty() || text.starts_with("[Request interrupted by user") {
        return None;
    }
    if is_command_noise(&text) {
        return command_invocation(&text);
    }
    Some(text)
}

/// A block the editor integration adds to a typed turn (`<ide_opened_file>`,
/// `<ide_selection>`, …).
fn is_injected_context(text: &str) -> bool {
    text.trim_start().starts_with("<ide_")
}

/// Prompts typed while Claude was busy are logged as queued-command
/// attachments, and one may come back as a `type:"user"` turn right after.
/// This counts it once. The same words later on ("continue") are a prompt of
/// their own: only what's queued since the last message is remembered.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct QueuedPrompts(Vec<String>);

impl QueuedPrompts {
    /// Whether `text` (queued, or an ordinary turn) is a prompt not seen
    /// before.
    fn is_new(&mut self, queued: bool, text: &str) -> bool {
        if queued {
            self.0.push(text.to_string());
            return true;
        }
        if let Some(i) = self.0.iter().position(|q| q == text) {
            self.0.remove(i);
            return false;
        }
        self.0.clear();
        true
    }

    /// Claude has said or done something since.
    fn answered(&mut self) {
        self.0.clear();
    }
}

/// Machine-generated content stored as `type:"user"` turns — slash-command
/// invocations, local command output, bash-mode I/O, background-task
/// notifications. These must not drive titles, "left off", message counts,
/// search text, or preview lines (slash commands with arguments excepted, see
/// `command_invocation`).
fn is_command_noise(text: &str) -> bool {
    const NOISE: &[&str] = &[
        "<command-name>",
        "<command-message>",
        "<local-command-stdout>",
        "<local-command-stderr>",
        "<local-command-caveat>",
        "<task-notification>",
        "<system-reminder>",
        "<bash-input>",
        "<bash-stdout>",
        "<bash-stderr>",
        "<user-memory-input>",
        "<user-prompt-submit-hook>",
    ];
    let t = text.trim_start();
    NOISE.iter().any(|p| t.starts_with(p))
}

/// Content between `<tag>` and the *following* `</tag>`. Returns `None` when
/// either tag is missing or the closing tag only appears before the opening
/// one (malformed/truncated content must not panic).
fn extract_tag<'a>(content: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    let start = content.find(&open)? + open.len();
    let end_rel = content[start..].find(&close)?;
    Some(&content[start..start + end_rel])
}

fn extract_command_args(content: &str) -> Option<&str> {
    extract_tag(content, "command-args")
}

/// "/name args" for a slash command typed with arguments — that's what the
/// person wrote. `None` for argument-less commands (/clear, /model, …).
fn command_invocation(content: &str) -> Option<String> {
    let args = extract_command_args(content)?.trim();
    if args.is_empty() {
        return None;
    }
    let name = extract_tag(content, "command-name")?.trim();
    if name.is_empty() {
        return None;
    }
    Some(format!("{} {}", name, args))
}

/// Fallback headline for sessions containing only command noise: the slash
/// command that was run, or a generic label.
fn command_noise_title(content: &str) -> String {
    match extract_tag(content, "command-name").map(str::trim) {
        Some(name) if !name.is_empty() => name.to_string(),
        _ => "(command output)".to_string(),
    }
}

/// Drop control characters (ANSI escapes in pasted logs, stray `\r`) that
/// would corrupt the terminal or shift columns. Tabs become spaces.
pub fn sanitize_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\t' => out.push_str("    "),
            // Skip CSI sequences whole (ESC [ … final byte) so no residue like
            // "[31m" is left behind.
            '\u{1b}' => {
                if chars.peek() == Some(&'[') {
                    chars.next();
                    for n in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&n) {
                            break;
                        }
                    }
                }
            }
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Collapse a message to a single display line for titles and "left off":
/// `<pasted_content …>` wrapper tags removed (their text kept), all whitespace
/// runs (including newlines) folded to one space, control characters dropped,
/// and capped at `max_chars` with an ellipsis.
pub fn one_line(text: &str, max_chars: usize) -> String {
    let mut stripped = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("<pasted_content") {
        stripped.push_str(&rest[..pos]);
        stripped.push(' ');
        rest = match rest[pos..].find('>') {
            Some(end) => &rest[pos + end + 1..],
            None => "",
        };
    }
    stripped.push_str(rest);
    let stripped = stripped.replace("</pasted_content>", " ");

    let stripped = sanitize_line(&stripped.replace(['\n', '\t'], " "));

    let mut out = String::with_capacity(stripped.len().min(max_chars * 4));
    let mut count = 0;
    for word in stripped.split_whitespace() {
        if count > 0 {
            out.push(' ');
            count += 1;
        }
        for c in word.chars() {
            if count >= max_chars {
                let kept = out.trim_end().len();
                out.truncate(kept);
                out.push('…');
                return out;
            }
            out.push(c);
            count += 1;
        }
    }
    out
}

fn push_search_text(out: &mut String, text: &str) {
    let trimmed = text.trim();
    if !trimmed.is_empty() {
        crate::fold::fold_into(trimmed, out);
        out.push('\n');
    }
}

/// The pieces of an entry's text the search text is made of, as written
/// (there each is trimmed, folded and ended with a newline): user messages
/// (string or block form), assistant text and thinking, tool-use string
/// inputs (commands, paths, …), and tool-result output. Command noise is
/// left out (a slash command's arguments are kept), as are images and JSON
/// structure.
///
/// Changing what it gives needs a new `index::VERSION`.
pub fn for_each_search_piece(entry: &Value, f: &mut dyn FnMut(&str)) {
    if let Some(prompt) = queued_prompt(entry) {
        if let Some(text) = typed_text(prompt) {
            f(&text);
        }
        return;
    }
    // Only the conversation: not the system prompt, tool listings and
    // CLAUDE.md that Claude Code also logs (`api-request-blob`), which would
    // make every session match words like "docx".
    if !matches!(
        entry.get("type").and_then(|t| t.as_str()),
        Some("user" | "assistant")
    ) {
        return;
    }
    let Some(content) = entry.get("message").and_then(|m| m.get("content")) else {
        return;
    };
    match content {
        Value::String(s) => {
            if !is_command_noise(s) {
                f(s);
            } else if let Some(cmd) = command_invocation(s) {
                f(&cmd);
            }
        }
        Value::Array(blocks) => {
            for block in blocks {
                match block.get("type").and_then(|t| t.as_str()) {
                    Some("text") => {
                        if let Some(t) = block.get("text").and_then(|t| t.as_str())
                            && !is_command_noise(t)
                        {
                            f(t);
                        }
                    }
                    Some("thinking") => {
                        if let Some(t) = block.get("thinking").and_then(|t| t.as_str()) {
                            f(t);
                        }
                    }
                    Some("tool_use") => {
                        if let Some(input) = block.get("input") {
                            for_each_string(input, f);
                        }
                    }
                    Some("tool_result") => match block.get("content") {
                        Some(Value::String(s)) => f(s),
                        Some(Value::Array(parts)) => {
                            for part in parts {
                                if let Some(t) = part.get("text").and_then(|t| t.as_str()) {
                                    f(t);
                                }
                            }
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

/// The strings in `value`, however deep (the edits of a MultiEdit, the
/// answers offered by a question).
fn for_each_string(value: &Value, f: &mut dyn FnMut(&str)) {
    match value {
        Value::String(s) => f(s),
        Value::Array(items) => items.iter().for_each(|v| for_each_string(v, f)),
        Value::Object(fields) => fields.values().for_each(|v| for_each_string(v, f)),
        _ => {}
    }
}

/// Claude Code's "while you were away" recap text, without the settings hint
/// it appends.
fn recap_text(entry: &Value) -> Option<String> {
    if entry.get("type").and_then(|t| t.as_str()) != Some("system")
        || entry.get("subtype").and_then(|s| s.as_str()) != Some("away_summary")
    {
        return None;
    }
    let content = entry.get("content").and_then(|c| c.as_str())?.trim();
    let content = content
        .strip_suffix("(disable recaps in /config)")
        .unwrap_or(content)
        .trim();
    if content.is_empty() {
        None
    } else {
        Some(content.to_string())
    }
}

pub struct ScanResult {
    pub head: HeadMeta,
    pub tail: Option<TailMeta>,
    pub tickets: Vec<String>,
    /// Claude-generated session title (`type: "ai-title"`), if present.
    pub ai_title: String,
    /// Last `permissionMode` seen (e.g. "plan", "acceptEdits", "bypassPermissions").
    pub permission_mode: String,
    /// Claude Code `version` field (first non-empty seen).
    pub cc_version: String,
    /// Distinct `attributionSkill` values, sorted.
    pub skills: Vec<String>,
    /// Sorted union of tracked file paths across file-history snapshots and deltas.
    pub changed_files: Vec<String>,
    /// Count of human messages outside sidechains.
    pub message_count: u32,
    /// Linked pull requests, in the order they were first linked.
    pub prs: Vec<PrLink>,
    /// Latest "while you were away" recap, if any.
    pub recap: String,
    /// All of it ran without anyone at the keyboard (`claude -p`, the SDK).
    pub headless: bool,
    /// Last used in Claude Desktop.
    pub desktop: bool,
    /// What it cost in US dollars, as Claude Code counts it.
    pub cost: f64,
}

/// The fields any entry can carry, read without building the rest of it:
/// most lines of a transcript are bookkeeping nobody searches (logged API
/// requests, hook output), and they're nearly half its bytes.
#[derive(Deserialize)]
struct Common {
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(rename = "gitBranch")]
    branch: Option<String>,
    timestamp: Option<String>,
    cwd: Option<String>,
    slug: Option<String>,
    version: Option<String>,
    entrypoint: Option<String>,
    #[serde(rename = "attributionSkill")]
    skill: Option<String>,
    /// Where `/cd` moved the session to.
    #[serde(rename = "relocatedCwd")]
    relocated: Option<String>,
}

impl Common {
    fn read(line: &[u8]) -> Option<Self> {
        // A field of another type, or one there twice, fails the quick way.
        serde_json::from_slice(line).ok().or_else(|| {
            let entry = parse_entry(line)?;
            let text = |key: &str| Some(entry.get(key)?.as_str()?.to_string());
            entry.is_object().then(|| Common {
                kind: text("type"),
                branch: text("gitBranch"),
                timestamp: text("timestamp"),
                cwd: text("cwd"),
                slug: text("slug"),
                version: text("version"),
                entrypoint: text("entrypoint"),
                skill: text("attributionSkill"),
                relocated: text("relocatedCwd"),
            })
        })
    }

    /// Whether the entry has more to read than these fields.
    fn has_more(&self, line: &[u8]) -> bool {
        match self.kind.as_deref() {
            Some(
                "user" | "assistant" | "system" | "ai-title" | "custom-title" | "permission-mode"
                | "file-history-snapshot" | "file-history-delta" | "pr-link" | "cost-state",
            ) => true,
            // Only the prompts typed while Claude was busy.
            Some("attachment") => memchr::memmem::find(line, b"queued_command").is_some(),
            _ => false,
        }
    }
}

/// What one transcript line adds to its session. Made from the line alone,
/// so lines can be read in parallel; `Scanner::apply` takes them in order.
pub struct Digest {
    common: Common,
    more: Option<Box<More>>,
}

#[derive(Default)]
struct More {
    tickets: Vec<String>,
    ai_title: Option<String>,
    custom_title: Option<String>,
    legacy_rename: Option<String>,
    permission_mode: Option<String>,
    changed_files: Vec<String>,
    pr: Option<PrLink>,
    recap: Option<String>,
    cost: Option<(i64, f64)>,
    /// What to call a session with nothing but command noise.
    noise_title: Option<String>,
    prompt: Option<Prompt>,
    /// Claude's own message (not a subagent's).
    reply: bool,
}

/// Something the person typed.
struct Prompt {
    text: String,
    /// Sent while Claude was busy (see `QueuedPrompts`).
    queued: bool,
}

/// Read one line of a transcript; its searchable text goes on the end of
/// `text`. `None` when it isn't an entry.
pub fn digest(line: &[u8], text: &mut String) -> Option<Digest> {
    let common = Common::read(line)?;
    if !common.has_more(line) {
        return Some(Digest { common, more: None });
    }
    let Some(entry) = parse_entry(line) else {
        return Some(Digest { common, more: None });
    };
    let string = |key: &str| entry.get(key).and_then(|v| v.as_str());
    let mut more = More::default();

    // Ticket IDs are read from the text as written, not the raw JSON line,
    // where "\nPROJ-1" reads as "nPROJ-1".
    for_each_search_piece(&entry, &mut |piece| {
        extract_tickets(piece, &mut |t| more.tickets.push(t.to_string()));
        push_search_text(text, piece);
    });

    match common.kind.as_deref() {
        Some("ai-title") => more.ai_title = string("aiTitle").map(|t| one_line(t, 200)),
        // `/rename` (and Claude Code's own naming) persists the title here.
        Some("custom-title") => more.custom_title = string("customTitle").map(|t| one_line(t, 200)),
        Some("permission-mode") => more.permission_mode = string("permissionMode").map(str::to_string),
        Some("file-history-snapshot") => {
            if let Some(backups) = entry
                .get("snapshot")
                .and_then(|s| s.get("trackedFileBackups"))
                .and_then(|b| b.as_object())
            {
                more.changed_files.extend(backups.keys().cloned());
            }
        }
        // Newer Claude Code records edits one file at a time.
        Some("file-history-delta") => {
            more.changed_files.extend(string("trackingPath").map(str::to_string));
        }
        Some("pr-link") => {
            more.pr = entry.get("prNumber").and_then(|n| n.as_u64()).map(|number| PrLink {
                repo: string("prRepository").unwrap_or("").to_string(),
                number,
                url: string("prUrl").unwrap_or("").to_string(),
            });
        }
        Some("cost-state") => {
            let total = entry.get("totalCostUSD").and_then(|c| c.as_f64()).filter(|c| c.is_finite() && *c >= 0.0);
            let since = entry.get("startTime").and_then(|t| t.as_i64()).unwrap_or(0);
            more.cost = total.map(|total| (since, total));
        }
        Some("system") => more.recap = recap_text(&entry).map(|r| one_line(&r, 1000)),
        Some("user") => {
            more.noise_title = entry
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_str())
                .filter(|c| is_command_noise(c))
                .map(command_noise_title);
        }
        _ => {}
    }
    // Pre-`custom-title` Claude Code only recorded /rename as a local
    // command. A bare `/rename` (auto-generated name) has empty args and
    // must not clear a name set earlier.
    if string("subtype") == Some("local_command") {
        more.legacy_rename = string("content")
            .filter(|c| c.contains("<command-name>/rename</command-name>"))
            .and_then(extract_command_args)
            .map(|args| one_line(args, 200))
            .filter(|args| !args.is_empty());
    }
    // Sidechain turns belong to subagents, not the person; the preview
    // skips them, so titles and counts must too.
    if !flag(&entry, "isSidechain") {
        more.reply = common.kind.as_deref() == Some("assistant");
        more.prompt = human_text(&entry).map(|text| Prompt {
            text,
            queued: queued_prompt(&entry).is_some(),
        });
    }
    Some(Digest { common, more: Some(Box::new(more)) })
}

/// The searchable text of one line of a subagent's transcript, on the end
/// of `text`.
pub fn subagent_text(line: &[u8], text: &mut String) {
    if !Common::read(line).is_some_and(|c| c.has_more(line)) {
        return;
    }
    if let Some(entry) = parse_entry(line) {
        for_each_search_piece(&entry, &mut |piece| push_search_text(text, piece));
    }
}

/// What the index knows about a session from its transcript's lines, taken
/// in order. Serializable, so a scan can carry on from where it stopped when
/// the transcript has only grown (`index` keeps it between runs).
///
/// Changing its fields, or what they mean, needs a new `index::VERSION`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Scanner {
    head: Option<HeadMeta>,
    working_head: HeadMeta,
    last_human_message: String,
    last_timestamp: String,
    custom_title: String,
    legacy_rename: String,
    fallback_title: String,
    tickets: BTreeSet<String>,
    ai_title: String,
    permission_mode: String,
    cc_version: String,
    skills: BTreeSet<String>,
    changed_files: BTreeSet<String>,
    message_count: u32,
    prs: Vec<PrLink>,
    recap: String,
    last_branch: String,
    /// The directories it was in, in order, and where `/cd` last moved it.
    cwds: Vec<String>,
    relocated: String,
    /// Prompts queued while Claude was busy, not yet seen again as a turn.
    queued: QueuedPrompts,
    /// Some of it ran headless (`claude -p`, the SDK).
    headless: bool,
    /// Some of it ran in a Claude Code someone was using.
    interactive: bool,
    /// The latest of it ran in Claude Desktop.
    desktop: bool,
    /// What it cost (its subagents included): since when it was counted,
    /// and the last total. Resuming goes on with a count; now and then a
    /// new one is started.
    costs: Vec<(i64, f64)>,
}

impl Scanner {
    pub fn apply(&mut self, digest: Digest) {
        let Digest { common, more } = digest;
        let fill = |slot: &mut String, value: Option<String>| {
            if slot.is_empty() {
                *slot = value.unwrap_or_default();
            }
        };
        if let Some(entrypoint) = &common.entrypoint {
            // "sdk-cli", "sdk-ts", "sdk-py"; "cli", "claude-desktop", ….
            if entrypoint.starts_with("sdk") {
                self.headless = true;
            } else {
                self.interactive = true;
            }
            self.desktop = is_desktop(entrypoint);
        }
        if let Some(branch) = common.branch
            && branch != self.last_branch
        {
            extract_tickets(&branch, &mut |t| {
                self.tickets.insert(t.to_string());
            });
            fill(&mut self.working_head.branch, Some(branch.clone()));
            self.last_branch = branch;
        }
        if let Some(skill) = common.skill.filter(|s| !s.is_empty()) {
            self.skills.insert(skill);
        }
        fill(&mut self.cc_version, common.version);
        fill(&mut self.working_head.slug, common.slug);
        if let Some(cwd) = common.cwd.filter(|c| !c.is_empty()) {
            /// Enough to find the one it's stored under; `cd` in a tool call
            /// adds one too.
            const MAX_CWDS: usize = 64;
            if self.cwds.last() != Some(&cwd) && self.cwds.len() < MAX_CWDS && !self.cwds.contains(&cwd) {
                self.cwds.push(cwd);
            }
        }
        if let Some(relocated) = common.relocated.filter(|c| !c.is_empty()) {
            self.relocated = relocated;
        }
        if let Some(ts) = common.timestamp {
            fill(&mut self.working_head.first_timestamp, Some(ts.clone()));
            self.last_timestamp = ts;
        }

        let Some(more) = more else {
            return;
        };
        self.tickets.extend(more.tickets);
        self.changed_files.extend(more.changed_files);
        let set = |slot: &mut String, value: Option<String>| {
            if let Some(value) = value {
                *slot = value;
            }
        };
        set(&mut self.ai_title, more.ai_title);
        set(&mut self.custom_title, more.custom_title);
        set(&mut self.legacy_rename, more.legacy_rename);
        set(&mut self.permission_mode, more.permission_mode);
        set(&mut self.recap, more.recap);
        // The first command-noise turn, so command-only sessions (someone
        // opened Claude and ran /exit) still get a listable title.
        fill(&mut self.fallback_title, more.noise_title);
        if let Some(pr) = more.pr {
            // `#123` finds the session through ticket search.
            self.tickets.insert(format!("#{}", pr.number));
            if !self.prs.iter().any(|p| p.number == pr.number && p.url == pr.url) {
                self.prs.push(pr);
            }
        }
        if let Some((since, total)) = more.cost {
            match self.costs.iter_mut().find(|(s, _)| *s == since) {
                Some((_, known)) => *known = total,
                None => self.costs.push((since, total)),
            }
        }
        if more.reply {
            self.queued.answered();
        }
        if let Some(prompt) = more.prompt.filter(|p| self.queued.is_new(p.queued, &p.text)) {
            let line = one_line(&prompt.text, 200);
            self.message_count += 1;
            if self.head.is_none() {
                self.head = Some(HeadMeta { title: line.clone(), ..self.working_head.clone() });
            }
            self.last_human_message = line;
        }
    }

    /// The directory of a session stored in the project folder `folder`: the
    /// one that folder is named after (`/cd` moves a session to another), or
    /// else where it was moved to or started.
    pub fn directory(&self, folder: &str) -> &str {
        let moved = Some(&self.relocated).filter(|c| !c.is_empty());
        let stored_under = |cwd: &&String| crate::index::is_project_folder(folder, cwd);
        moved
            .into_iter()
            .chain(&self.cwds)
            .find(stored_under)
            .or(moved)
            .or(self.cwds.first())
            .map_or("", String::as_str)
    }

    /// What the scan found so far, `None` when nothing listable (no prompt,
    /// not even a command).
    pub fn result(&self) -> Option<ScanResult> {
        let rename = if self.custom_title.is_empty() {
            self.legacy_rename.clone()
        } else {
            self.custom_title.clone()
        };
        let mut head = match &self.head {
            Some(h) => h.clone(),
            None if !self.fallback_title.is_empty() => HeadMeta {
                title: self.fallback_title.clone(),
                ..self.working_head.clone()
            },
            None => return None,
        };
        // The slug is first written after the first prompt, so the head taken
        // there rarely has it.
        if head.slug.is_empty() {
            head.slug = self.working_head.slug.clone();
        }
        let tail = if self.last_human_message.is_empty()
            && self.last_timestamp.is_empty()
            && rename.is_empty()
        {
            None
        } else {
            Some(TailMeta {
                last_human_message: self.last_human_message.clone(),
                last_timestamp: self.last_timestamp.clone(),
                rename,
            })
        };
        Some(ScanResult {
            head,
            tail,
            tickets: self.tickets.iter().cloned().collect(),
            ai_title: self.ai_title.clone(),
            permission_mode: self.permission_mode.clone(),
            cc_version: self.cc_version.clone(),
            skills: self.skills.iter().cloned().collect(),
            changed_files: self.changed_files.iter().cloned().collect(),
            message_count: self.message_count,
            prs: self.prs.clone(),
            recap: self.recap.clone(),
            headless: self.headless && !self.interactive,
            desktop: self.desktop,
            cost: self.costs.iter().map(|(_, total)| total).sum(),
        })
    }
}

/// Whether an `entrypoint` is Claude Desktop's or Cowork's, which Claude
/// Code's cleanup treats differently.
pub fn is_desktop(entrypoint: &str) -> bool {
    entrypoint.contains("desktop") || entrypoint.contains("cowork") || entrypoint == "local-agent"
}

/// Whether `line`, the last of a file and without a newline, is whole: a
/// file that just doesn't end in one, not a line still being written.
pub fn is_whole_entry(line: &[u8]) -> bool {
    serde_json::from_slice::<serde::de::IgnoredAny>(line).is_ok()
}

/// Scan a whole transcript at once (tests).
#[cfg(test)]
pub fn scan_session(path: &Path) -> Option<ScanResult> {
    let mut scanner = Scanner::default();
    for line in std::fs::read(path).ok()?.split(|&b| b == b'\n') {
        if let Some(d) = digest(line, &mut String::new()) {
            scanner.apply(d);
        }
    }
    scanner.result()
}

/// User + assistant text messages, with tool use filtered out. Used by
/// export. An error when the transcript can't be read.
pub fn extract_conversation(path: &Path) -> std::io::Result<Vec<ConversationMessage>> {
    File::open(path)?;
    let mut tail = ConversationTail::new(false);
    let lines = read_conversation(path, &mut tail).lines;
    let rewound = tail.rewound();
    let messages = lines.into_iter().enumerate().filter_map(|(i, (speaker, text))| {
        let role = match speaker {
            Speaker::User => Role::User,
            Speaker::Assistant => Role::Assistant,
            Speaker::Tool | Speaker::Recap | Speaker::Day => return None,
        };
        Some(ConversationMessage { role, text, rewound: rewound.iter().any(|r| r.contains(&i)) })
    });
    Ok(messages.collect())
}

/// Which entries of a transcript the conversation still has. Each entry
/// names the one it follows; going back to an earlier message in Claude Code
/// (Esc twice, `/rewind`, taking back a prompt just sent) and writing on
/// from there leaves what came after it in the file, on a branch that ends.
#[derive(Debug, Clone, Default)]
struct Branches {
    /// The entries so far, by a hash of their `uuid`.
    known: HashMap<u64, usize>,
    /// Per entry: the one it follows, and the prompt it answers (itself for
    /// a prompt).
    entries: Vec<(Option<usize>, Option<usize>)>,
    /// The last message: the end of the conversation.
    end: Option<usize>,
    /// The lines given out for an entry: first, how many, and its prompt.
    lines: Vec<(usize, usize, usize)>,
    /// The lines that are day rules.
    rules: Vec<usize>,
}

impl Branches {
    /// Take in the next entry. `None` when it has no place in the
    /// conversation of its own; `Some(false)` when it was there before
    /// (Claude Code sometimes writes one twice).
    fn add(&mut self, entry: &Value) -> Option<bool> {
        fn id(uuid: &str) -> u64 {
            use std::hash::{DefaultHasher, Hash, Hasher};
            let mut hasher = DefaultHasher::new();
            uuid.hash(&mut hasher);
            hasher.finish()
        }
        let string = |key: &str| entry.get(key).and_then(|v| v.as_str());
        let uuid = id(string("uuid")?);
        if self.known.contains_key(&uuid) {
            return Some(false);
        }
        // Compacting starts a new chain, which goes on from what's there, and
        // so does an entry whose parent isn't in the file. A prompt with no
        // parent is the conversation started over.
        let compacted = string("subtype") == Some("compact_boundary");
        let before = self.entries.len().checked_sub(1);
        let parent = match string("parentUuid").filter(|_| !compacted) {
            Some(parent) => self.known.get(&id(parent)).copied().or(before),
            None if entry.get("parentUuid").is_some_and(Value::is_null) && human_text(entry).is_some() => None,
            None => before,
        };
        let at = self.entries.len();
        self.entries.push((parent, parent.and_then(|p| self.entries[p].1)));
        self.known.insert(uuid, at);
        // (A prompt typed while Claude works is an attachment.)
        if matches!(string("type"), Some("user" | "assistant")) || human_text(entry).is_some() {
            self.end = Some(at);
        }
        Some(true)
    }

    /// The entry just added gave `count` lines from `first`, something the
    /// person typed among them or not.
    fn gave_lines(&mut self, first: usize, count: usize, typed: bool) {
        let Some(at) = self.entries.len().checked_sub(1) else {
            return;
        };
        if typed {
            self.entries[at].1 = Some(at);
        }
        if let Some(prompt) = self.entries[at].1 {
            self.lines.push((first, count, prompt));
        }
    }

    /// A day rule went in as line `at`, before what was there.
    fn rule_inserted(&mut self, at: usize) {
        let lines = self.lines.iter_mut().map(|(first, _, _)| first);
        for line in lines.chain(&mut self.rules).filter(|line| **line >= at) {
            *line += 1;
        }
        self.rules.push(at);
    }

    /// The lines of prompts the conversation no longer has, and of what was
    /// said to them.
    fn rewound(&self) -> Vec<Range<usize>> {
        let mut kept = vec![false; self.entries.len()];
        let mut at = self.end;
        // (Each follows an earlier one, so this ends.)
        while let Some(i) = at {
            kept[i] = true;
            at = self.entries[i].0;
        }
        let mut out: Vec<Range<usize>> = Vec::new();
        for &(first, count, _) in self.lines.iter().filter(|(_, _, prompt)| !kept[*prompt]) {
            match out.last_mut() {
                Some(last) if first <= last.end + usize::from(self.rules.contains(&last.end)) => {
                    last.end = first + count
                }
                _ => out.push(first..first + count),
            }
        }
        out
    }
}

/// Extract the conversation as `(speaker, text)` pairs. When `include_tools` is
/// true, assistant `tool_use` blocks are surfaced as `Speaker::Tool` lines with
/// a compact summary (e.g. "Edit src/auth.rs", "Bash cargo test").
pub fn extract_conversation_ext(path: &Path, include_tools: bool) -> Vec<(Speaker, String)> {
    let mut tail = ConversationTail::new(include_tools);
    read_conversation(path, &mut tail).lines
}

/// How far a conversation has been read, to read on when its transcript
/// grows (a session open in Claude Code), with what that needs to carry
/// on as one whole read would.
#[derive(Debug, Clone)]
pub struct ConversationTail {
    /// The transcript read (session IDs can repeat across project folders,
    /// so this, not the ID, says which file to read on).
    pub path: PathBuf,
    /// Bytes read: whole lines only.
    pub scanned: u64,
    /// The file's size when last read: past `scanned` when it ends in a
    /// line still being written, which isn't read again until it grows.
    pub seen: u64,
    pub include_tools: bool,
    queued: QueuedPrompts,
    /// Lines given out so far (day rules included).
    emitted: usize,
    /// The first dated message's day and line, where its day rule goes
    /// once a second day comes.
    first_day: Option<(Date, usize)>,
    last_day: Option<Date>,
    /// Day rules are in: more than one day so far.
    ruled: bool,
    /// (Shared: a tail is copied for each look at what's new.)
    branches: Arc<Branches>,
}

impl ConversationTail {
    pub fn new(include_tools: bool) -> Self {
        Self {
            path: PathBuf::new(),
            scanned: 0,
            seen: 0,
            include_tools,
            queued: QueuedPrompts::default(),
            emitted: 0,
            first_day: None,
            last_day: None,
            ruled: false,
            branches: Default::default(),
        }
    }

    /// Which of the lines given out so far were taken back in Claude Code:
    /// what's read later can change that.
    pub fn rewound(&self) -> Vec<Range<usize>> {
        self.branches.rewound()
    }
}

/// What reading on found.
pub struct MoreConversation {
    pub lines: Vec<(Speaker, String)>,
    /// The conversation came to span a second day just now: the first
    /// day's rule, to go in at this line of what was read before.
    pub first_rule: Option<(usize, String)>,
}

/// Read the conversation on from `tail` (as `(speaker, text)` lines, see
/// `extract_conversation_ext`), up to its last whole line, and move `tail`
/// past it. Sidechains are skipped; a day rule goes before the first
/// message of each day once there are two.
pub fn read_conversation(path: &Path, tail: &mut ConversationTail) -> MoreConversation {
    use std::io::{Seek, SeekFrom};
    let mut more = MoreConversation { lines: Vec::new(), first_rule: None };
    tail.path = path.to_path_buf();
    let Ok(mut file) = File::open(path) else {
        return more;
    };
    tail.seen = file.metadata().map_or(0, |m| m.len());
    if file.seek(SeekFrom::Start(tail.scanned)).is_err() {
        return more;
    }
    let start = tail.emitted;
    let mut branches = std::mem::take(&mut tail.branches);
    let tree = Arc::make_mut(&mut branches);
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut messages: Vec<(Speaker, String)> = Vec::new();
    loop {
        buf.clear();
        let n = match reader.read_until(b'\n', &mut buf) {
            Ok(n) if n > 0 => n,
            _ => break,
        };
        let entry = parse_entry(buf.trim_ascii_end());
        // A last line with no newline yet is still being written, unless it's
        // whole JSON already (a file that just doesn't end in a newline).
        if buf.last() != Some(&b'\n') && entry.is_none() {
            break;
        }
        tail.scanned += n as u64;
        let Some(entry) = entry else {
            continue;
        };
        if flag(&entry, "isSidechain") {
            continue;
        }
        let place = tree.add(&entry);
        if place == Some(false) {
            continue;
        }
        messages.clear();
        conversation_lines(&entry, tail, &mut messages);
        if messages.is_empty() {
            continue;
        }
        if let Some(day) = entry_day(&entry) {
            match tail.last_day {
                None => tail.first_day = Some((day, tail.emitted)),
                Some(prev) if prev != day => {
                    if !tail.ruled {
                        tail.ruled = true;
                        if let Some((first, at)) = tail.first_day {
                            let rule = (at, day_rule(first));
                            // In this read's lines, or in what came before.
                            if at >= start {
                                more.lines.insert(at - start, (Speaker::Day, rule.1));
                            } else {
                                more.first_rule = Some(rule);
                            }
                            tree.rule_inserted(at);
                            tail.emitted += 1;
                        }
                    }
                    more.lines.push((Speaker::Day, day_rule(day)));
                    tree.rule_inserted(tail.emitted);
                    tail.emitted += 1;
                }
                Some(_) => {}
            }
            tail.last_day = Some(day);
        }
        if place.is_some() {
            tree.gave_lines(tail.emitted, messages.len(), messages[0].0 == Speaker::User);
        }
        tail.emitted += messages.len();
        more.lines.append(&mut messages);
    }
    tail.branches = branches;
    tail.seen = tail.seen.max(tail.scanned);
    more
}

fn day_rule(day: Date) -> String {
    day.strftime("%a %b %-d, %Y").to_string()
}

/// The preview lines of one transcript entry.
fn conversation_lines(entry: &Value, tail: &mut ConversationTail, out: &mut Vec<(Speaker, String)>) {
    match entry.get("type").and_then(|t| t.as_str()).unwrap_or("") {
        "user" | "attachment" => {
            if let Some(text) = human_text(entry).filter(|t| tail.queued.is_new(queued_prompt(entry).is_some(), t)) {
                out.push((Speaker::User, text));
            }
        }
        "assistant" => {
            tail.queued.answered();
            let Some(content) = entry
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_array())
            else {
                return;
            };
            for block in content {
                match block.get("type").and_then(|t| t.as_str()) {
                    Some("text") => {
                        if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                            let trimmed = text.trim();
                            if !trimmed.is_empty() {
                                out.push((Speaker::Assistant, trimmed.to_string()));
                            }
                        }
                    }
                    Some("tool_use") if tail.include_tools => {
                        let name = block.get("name").and_then(|n| n.as_str()).unwrap_or("tool");
                        out.push((Speaker::Tool, summarize_tool_use(name, block.get("input"))));
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

/// Local day an entry was written, from its `timestamp`.
fn entry_day(entry: &Value) -> Option<Date> {
    local_day(parse_timestamp(entry.get("timestamp")?.as_str()?)?)
}

/// Build a one-line summary of a tool call: the tool name plus its most telling
/// argument (file path, command, pattern, …), truncated.
fn summarize_tool_use(name: &str, input: Option<&Value>) -> String {
    let detail = input
        .and_then(|inp| {
            [
                "file_path",
                "path",
                "command",
                "pattern",
                "query",
                "url",
                "skill",
                "description",
                "prompt",
            ]
            .iter()
            .find_map(|k| inp.get(*k).and_then(|v| v.as_str()))
        })
        .unwrap_or("");
    let detail = one_line(detail, 120);
    if detail.is_empty() {
        name.to_string()
    } else {
        format!("{} {}", name, detail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fixture_path(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    #[test]
    fn test_extract_conversation_filters_correctly() {
        let messages = extract_conversation(&fixture_path("simple_session.jsonl")).unwrap();
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(messages[0].text, "build a cool thing");
        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(messages[1].text, "Sure, let me help you build that.");
        assert_eq!(messages[2].role, Role::User);
        assert_eq!(messages[2].text, "looks good, ship it");
        assert_eq!(messages[3].role, Role::Assistant);
        assert_eq!(messages[3].text, "Done! Everything is deployed.");
    }

    #[test]
    fn test_reading_on_gives_what_one_whole_read_does() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let line = |ts: &str, text: &str| {
            serde_json::json!({"type": "user", "timestamp": ts, "message": {"content": text}})
                .to_string()
                + "\n"
        };
        let add = |text: &str| {
            std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(text.as_bytes()).unwrap();
        };
        std::fs::write(&path, line("2026-11-09T12:00:00Z", "first") + &line("2026-11-09T12:30:00Z", "same day")).unwrap();
        let mut tail = ConversationTail::new(false);
        let mut shown = read_conversation(&path, &mut tail).lines;
        assert_eq!(shown.len(), 2, "one day: no rules");

        // A line half written: nothing yet.
        let later = line("2026-11-11T12:00:00Z", "two days later");
        let (head, rest) = later.split_at(20);
        add(head);
        let before = tail.scanned;
        assert!(read_conversation(&path, &mut tail).lines.is_empty());
        assert_eq!(tail.scanned, before, "read again once whole");

        // Whole, on another day: its rule, and the first day's for before.
        add(rest);
        let more = read_conversation(&path, &mut tail);
        if let Some((at, rule)) = more.first_rule {
            shown.insert(at, (Speaker::Day, rule));
        }
        shown.extend(more.lines);
        assert_eq!(shown, extract_conversation_ext(&path, false));
        let speakers: Vec<Speaker> = shown.iter().map(|(s, _)| *s).collect();
        assert_eq!(speakers, [Speaker::Day, Speaker::User, Speaker::User, Speaker::Day, Speaker::User]);
    }

    #[test]
    fn test_multi_day_sessions_get_day_rules() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let line = |ts: &str, text: &str| {
            serde_json::json!({"type": "user", "timestamp": ts, "message": {"content": text}})
                .to_string()
        };
        // The days are the reader's.
        let at = |day, hour| {
            let at = crate::dates::at(2026, 11, day, hour, 0);
            jiff::Timestamp::from_second(at).unwrap().to_string()
        };
        let body = [
            line(&at(9, 1), "first"),
            line(&at(9, 23), "same day"),
            line(&at(11, 12), "two days later"),
        ]
        .join("\n");
        std::fs::write(&path, body).unwrap();
        let got = extract_conversation_ext(&path, false);
        let speakers: Vec<Speaker> = got.iter().map(|(s, _)| *s).collect();
        assert_eq!(
            speakers,
            vec![Speaker::Day, Speaker::User, Speaker::User, Speaker::Day, Speaker::User]
        );
        assert_eq!(got[0].1, "Mon Nov 9, 2026");
        assert_eq!(got[3].1, "Wed Nov 11, 2026");
        // Export leaves the rules out.
        assert_eq!(extract_conversation(&path).unwrap().len(), 3);

        // One day: no rules at all.
        std::fs::write(&path, line(&at(9, 12), "only")).unwrap();
        assert_eq!(extract_conversation_ext(&path, false).len(), 1);
    }

    #[test]
    fn test_extract_with_tools_includes_tool_lines() {
        let with = extract_conversation_ext(&fixture_path("complex_session.jsonl"), true);
        let without = extract_conversation_ext(&fixture_path("complex_session.jsonl"), false);
        assert!(
            with.iter().any(|(sp, _)| *sp == Speaker::Tool),
            "include_tools=true should surface a Tool line"
        );
        assert!(
            !without.iter().any(|(sp, _)| *sp == Speaker::Tool),
            "include_tools=false must not surface Tool lines"
        );
    }

    #[test]
    fn test_extract_conversation_skips_sidechain() {
        let messages = extract_conversation(&fixture_path("complex_session.jsonl")).unwrap();
        let texts: Vec<&str> = messages.iter().map(|m| m.text.as_str()).collect();
        assert!(!texts.contains(&"This is a sidechain message."));
    }

    #[test]
    fn test_extract_conversation_skips_meta_user() {
        let messages = extract_conversation(&fixture_path("complex_session.jsonl")).unwrap();
        let texts: Vec<&str> = messages.iter().map(|m| m.text.as_str()).collect();
        assert!(!texts.contains(&"skill loaded: auth-helper"));
        assert!(!texts.iter().any(|t| t.contains("local-command-caveat")));
    }

    #[test]
    fn test_extract_tickets_positive() {
        let mut out = std::collections::HashSet::new();
        extract_tickets("see PROJ-123 and ABC-78 please", &mut |t| { out.insert(t.to_string()); });
        assert!(out.contains("PROJ-123"));
        assert!(out.contains("ABC-78"));
    }

    #[test]
    fn test_extract_tickets_hash_form() {
        let mut out = std::collections::HashSet::new();
        extract_tickets("fixes #456 and refs #7", &mut |t| { out.insert(t.to_string()); });
        assert!(out.contains("#456"));
        assert!(out.contains("#7"));
    }

    #[test]
    fn test_extract_tickets_negative() {
        let mut out = std::collections::HashSet::new();
        extract_tickets("lowercase-99 and A-99 and proj-123", &mut |t| { out.insert(t.to_string()); });
        assert!(out.is_empty(), "got: {:?}", out);
    }

    #[test]
    fn test_extract_tickets_dedupes() {
        let mut out = std::collections::HashSet::new();
        extract_tickets("PROJ-1 PROJ-1 PROJ-1", &mut |t| { out.insert(t.to_string()); });
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn test_extract_tickets_word_boundaries() {
        let mut out = std::collections::HashSet::new();
        extract_tickets("xPROJ-1y and (PROJ-2)", &mut |t| { out.insert(t.to_string()); });
        assert!(!out.contains("PROJ-1"));
        assert!(out.contains("PROJ-2"));
    }

    #[test]
    fn test_scan_session_simple() {
        let result = scan_session(&fixture_path("simple_session.jsonl"));
        let result = result.expect("should scan");
        assert_eq!(result.head.title, "build a cool thing");
        assert_eq!(result.head.branch, "main");
        let tail = result.tail.expect("should have tail");
        assert_eq!(tail.last_human_message, "looks good, ship it");
        assert!(
            search_text(&fixture_path("simple_session.jsonl")).contains("build a cool thing"),
            "got: {:?}",
            search_text(&fixture_path("simple_session.jsonl"))
        );
        assert!(
            search_text(&fixture_path("simple_session.jsonl")).contains("looks good, ship it"),
            "got: {:?}",
            search_text(&fixture_path("simple_session.jsonl"))
        );
        assert!(
            search_text(&fixture_path("simple_session.jsonl")).chars().all(|c: char| !c.is_uppercase()),
            "should be lowercased"
        );
    }

    #[test]
    fn test_scan_session_empty_returns_none() {
        let result = scan_session(&fixture_path("empty_session.jsonl"));
        assert!(result.is_none());
    }

    #[test]
    fn test_scan_session_extracts_tickets() {
        let result = scan_session(&fixture_path("session_with_tickets.jsonl"));
        let result = result.expect("should scan");
        assert!(result.tickets.contains(&"PROJ-123".to_string()), "got {:?}", result.tickets);
        assert!(result.tickets.contains(&"ABC-78".to_string()), "got {:?}", result.tickets);
        assert!(result.tickets.contains(&"#456".to_string()), "got {:?}", result.tickets);
        // sorted + deduped
        let mut sorted = result.tickets.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted, result.tickets);
    }

    #[test]
    fn test_extract_command_args_well_formed() {
        assert_eq!(
            extract_command_args("<command-args>new name</command-args>"),
            Some("new name")
        );
    }

    #[test]
    fn test_extract_command_args_close_before_open_no_panic() {
        // A closing tag before the opening tag used to slice with start > end.
        let content = "<command-name>/rename</command-name></command-args>junk<command-args>";
        assert_eq!(extract_command_args(content), None);
    }

    #[test]
    fn test_extract_command_args_missing_close() {
        assert_eq!(extract_command_args("<command-args>truncated"), None);
    }

    #[test]
    fn test_scan_session_malformed_rename_line_no_panic() {
        use std::io::Write;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("bad.jsonl");
        let mut f = std::fs::File::create(&path).expect("create");
        // Valid human message so the scan yields a result…
        writeln!(
            f,
            r#"{{"type":"user","message":{{"content":"hello"}},"timestamp":"2026-01-01T00:00:00Z"}}"#
        )
        .unwrap();
        // …then a local_command whose </command-args> precedes <command-args>.
        writeln!(
            f,
            r#"{{"type":"user","subtype":"local_command","content":"<command-name>/rename</command-name></command-args>junk<command-args>","toolUseResult":{{}}}}"#
        )
        .unwrap();
        let result = scan_session(&path).expect("should still scan");
        assert_eq!(result.head.title, "hello");
        let tail = result.tail.expect("tail");
        assert_eq!(tail.rename, "", "malformed rename must be ignored");
    }

    fn search_text(path: &Path) -> String {
        let mut text = String::new();
        for line in std::fs::read(path).unwrap().split(|&b| b == b'\n') {
            digest(line, &mut text);
        }
        text
    }

    #[test]
    fn test_headless_means_nobody_was_ever_at_the_keyboard() {
        let dir = tempfile::tempdir().unwrap();
        let turn = |entrypoint: &str| serde_json::json!({"type": "user", "entrypoint": entrypoint,
                                                         "message": {"content": "hello"}});
        let headless = |lines: &[serde_json::Value]| scan_session(&transcript(&dir, lines)).unwrap().headless;
        assert!(headless(&[turn("sdk-cli")]));
        assert!(!headless(&[turn("cli")]));
        assert!(!headless(&[turn("sdk-ts"), turn("cli")]), "started by a script, resumed by hand");
        assert!(!headless(&[serde_json::json!({"type": "user", "message": {"content": "old format"}})]));
    }

    #[test]
    fn test_bookkeeping_lines_still_date_the_session() {
        // Read the quick way, and (a field of an odd type) the slow way.
        let dir = tempfile::tempdir().unwrap();
        for slug in [serde_json::json!("brave-otter"), serde_json::json!(7)] {
            let path = transcript(&dir, &[
                serde_json::json!({"type": "user", "timestamp": "2026-11-10T10:00:00Z", "message": {"content": "hi"}}),
                serde_json::json!({"type": "api-request", "timestamp": "2026-11-10T11:00:00Z", "slug": slug,
                                   "gitBranch": "fix/WEB-3", "body": {"content": "docx"}}),
            ]);
            let scan = scan_session(&path).unwrap();
            assert_eq!(scan.tail.unwrap().last_timestamp, "2026-11-10T11:00:00Z");
            assert_eq!(scan.tickets, ["WEB-3"]);
            assert_eq!(search_text(&path), "hi\n");
        }
    }

    fn transcript(dir: &tempfile::TempDir, lines: &[serde_json::Value]) -> std::path::PathBuf {
        use std::io::Write;
        let path = dir.path().join("s.jsonl");
        let mut f = std::fs::File::create(&path).unwrap();
        for line in lines {
            writeln!(f, "{}", line).unwrap();
        }
        path
    }

    fn queued(prompt: serde_json::Value, origin: &str, mode: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "attachment", "timestamp": "2026-11-10T10:05:00Z",
            "attachment": {"type": "queued_command", "prompt": prompt, "commandMode": mode,
                           "origin": {"kind": origin}}
        })
    }

    #[test]
    fn test_prompts_typed_while_claude_was_busy_count_and_show() {
        let dir = tempfile::tempdir().unwrap();
        let path = transcript(&dir, &[
            serde_json::json!({"type": "user", "timestamp": "2026-11-10T10:00:00Z",
                               "message": {"role": "user", "content": "fix the panic"}}),
            serde_json::json!({"type": "assistant", "timestamp": "2026-11-10T10:01:00Z",
                               "message": {"role": "assistant", "content": [{"type": "text", "text": "Looking."}]}}),
            queued(serde_json::json!("also check the Logger"), "human", "prompt"),
            queued(serde_json::json!([{"type": "text", "text": "and the tests"}]), "human", "prompt"),
            queued(serde_json::json!("<task-notification>done</task-notification>"), "task-notification", "task-notification"),
            queued(serde_json::json!("hi from another session"), "peer", "prompt"),
            // Delivered again as a turn later: still one prompt.
            serde_json::json!({"type": "user", "timestamp": "2026-11-10T10:06:00Z",
                               "message": {"role": "user", "content": "and the tests"}}),
        ]);
        let scan = scan_session(&path).unwrap();
        assert_eq!(scan.message_count, 3, "typed: the first turn and two queued prompts");
        assert_eq!(scan.tail.unwrap().last_human_message, "and the tests");
        assert!(search_text(&path).contains("also check the logger"));
        assert!(!search_text(&path).contains("another session"));

        let users: Vec<String> = extract_conversation_ext(&path, false)
            .into_iter()
            .filter(|(sp, _)| *sp == Speaker::User)
            .map(|(_, t)| t)
            .collect();
        assert_eq!(users, ["fix the panic", "also check the Logger", "and the tests"]);
    }

    #[test]
    fn test_logged_system_prompts_are_not_searched() {
        let dir = tempfile::tempdir().unwrap();
        let path = transcript(&dir, &[
            serde_json::json!({"type": "api-request-blob", "hash": "x",
                               "message": {"role": "system", "content": [{"type": "text", "text": "skills: docx, PROJ-77"}]}}),
            serde_json::json!({"type": "user", "message": {"role": "user", "content": "hello"}}),
        ]);
        let scan = scan_session(&path).unwrap();
        assert!(!search_text(&path).contains("docx"));
        assert!(scan.tickets.is_empty(), "nor its ticket-like words");
    }

    #[test]
    fn test_editor_context_blocks_do_not_become_the_title() {
        let dir = tempfile::tempdir().unwrap();
        let path = transcript(&dir, &[serde_json::json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "text", "text": "<ide_opened_file>The user opened src/main.rs</ide_opened_file>"},
            {"type": "text", "text": "<system-reminder>be brief</system-reminder>"},
            {"type": "text", "text": "fix the panic"},
        ]}})]);
        let scan = scan_session(&path).unwrap();
        assert_eq!(scan.head.title, "fix the panic");
        assert_eq!(scan.message_count, 1);
    }

    #[test]
    fn test_tickets_come_from_the_text_and_the_branch() {
        let dir = tempfile::tempdir().unwrap();
        let path = transcript(&dir, &[
            serde_json::json!({"type": "user", "gitBranch": "feat/WEB-9-login",
                               "message": {"role": "user", "content": "see:\nPROJ-123 and\n#42"}}),
        ]);
        let tickets = scan_session(&path).unwrap().tickets;
        assert_eq!(tickets, ["#42", "PROJ-123", "WEB-9"]);
    }

    #[test]
    fn test_slug_written_after_the_first_prompt_still_counts() {
        let dir = tempfile::tempdir().unwrap();
        let path = transcript(&dir, &[
            serde_json::json!({"type": "user", "message": {"role": "user", "content": "hello"}}),
            serde_json::json!({"type": "assistant", "slug": "brave-otter",
                               "message": {"role": "assistant", "content": [{"type": "text", "text": "hi"}]}}),
        ]);
        assert_eq!(scan_session(&path).unwrap().head.slug, "brave-otter");
    }

    #[test]
    fn test_scan_session_non_utf8_and_truncated_lines_no_panic() {
        use std::io::Write;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("garbage.jsonl");
        let mut f = std::fs::File::create(&path).expect("create");
        // Invalid UTF-8 bytes, truncated JSON, unknown types with odd shapes.
        f.write_all(&[0xff, 0xfe, 0x80, b'\n']).unwrap();
        f.write_all(b"{\"type\":\"user\",\"message\":{\"content\":\"tr\n").unwrap();
        f.write_all(b"{\"type\":\"future-thing\",\"message\":42}\n").unwrap();
        f.write_all(b"{\"type\":\"user\",\"message\":{\"content\":[\"array form\"]}}\n").unwrap();
        writeln!(
            f,
            r#"{{"type":"user","message":{{"content":"survivor"}},"timestamp":"2026-01-01T00:00:00Z"}}"#
        )
        .unwrap();
        let result = scan_session(&path).expect("should scan despite garbage");
        assert_eq!(result.head.title, "survivor");
        assert_eq!(result.message_count, 1);
    }

    #[test]
    fn test_command_noise_skipped_for_title_and_count() {
        use std::io::Write;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("noisy.jsonl");
        let mut f = std::fs::File::create(&path).expect("create");
        // Slash command + its output arrive before the real first message.
        writeln!(
            f,
            r#"{{"type":"user","message":{{"content":"<command-name>/model</command-name><command-args></command-args>"}},"timestamp":"2026-01-01T00:00:00Z"}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"user","message":{{"content":"<local-command-stdout>Set model to opus</local-command-stdout>"}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"user","message":{{"content":"fix the login bug"}},"timestamp":"2026-01-01T00:01:00Z"}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"user","message":{{"content":"<task-notification><task-id>x1</task-id>done</task-notification>"}},"timestamp":"2026-01-01T00:02:00Z"}}"#
        )
        .unwrap();
        let result = scan_session(&path).expect("should scan");
        assert_eq!(result.head.title, "fix the login bug");
        assert_eq!(result.message_count, 1, "noise turns must not count");
        let tail = result.tail.expect("tail");
        assert_eq!(
            tail.last_human_message, "fix the login bug",
            "task notification must not become the left-off line"
        );
        assert!(
            !search_text(&path).contains("command-name"),
            "noise must not enter the search text"
        );
    }

    #[test]
    fn test_command_only_session_gets_fallback_title() {
        use std::io::Write;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("cmd_only.jsonl");
        let mut f = std::fs::File::create(&path).expect("create");
        writeln!(
            f,
            r#"{{"type":"user","message":{{"content":"<command-name>/exit</command-name>"}},"timestamp":"2026-01-01T00:00:00Z"}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"user","message":{{"content":"<local-command-stdout>Bye!</local-command-stdout>"}}}}"#
        )
        .unwrap();
        let result = scan_session(&path).expect("command-only session must stay listable");
        assert_eq!(result.head.title, "/exit");
        assert_eq!(result.message_count, 0);
    }

    #[test]
    fn test_search_text_includes_assistant_text() {
        assert!(
            search_text(&fixture_path("complex_session.jsonl")).contains("i'll set up jwt auth."),
            "assistant text must be searchable, got: {:?}",
            search_text(&fixture_path("complex_session.jsonl"))
        );
    }

    #[test]
    fn test_search_text_includes_array_form_user_text() {
        assert!(
            search_text(&fixture_path("complex_session.jsonl")).contains("skill loaded: auth-helper"),
            "array-form user text must be searchable, got: {:?}",
            search_text(&fixture_path("complex_session.jsonl"))
        );
    }

    #[test]
    fn test_search_text_includes_tool_results_inputs_and_thinking() {
        use std::io::Write;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("deep.jsonl");
        let mut f = std::fs::File::create(&path).expect("create");
        writeln!(
            f,
            r#"{{"type":"user","message":{{"content":"start"}},"timestamp":"2026-01-01T00:00:00Z"}}"#
        )
        .unwrap();
        // Assistant turn: thinking + tool_use with string inputs.
        writeln!(
            f,
            r#"{{"type":"assistant","message":{{"content":[{{"type":"thinking","thinking":"maybe the flag is inverted"}},{{"type":"tool_use","id":"t1","name":"Bash","input":{{"command":"cargo build --release"}}}}]}}}}"#
        )
        .unwrap();
        // Tool result in string form…
        writeln!(
            f,
            r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"t1","content":"error[E0502]: cannot borrow"}}]}},"toolUseResult":{{}}}}"#
        )
        .unwrap();
        // …and in block-array form.
        writeln!(
            f,
            r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"t2","content":[{{"type":"text","text":"warning: unused variable `zeta`"}}]}}]}},"toolUseResult":{{}}}}"#
        )
        .unwrap();
        let result = scan_session(&path).expect("should scan");
        for needle in [
            "maybe the flag is inverted",
            "cargo build --release",
            "error[e0502]: cannot borrow",
            "warning: unused variable `zeta`",
        ] {
            assert!(
                search_text(&path).contains(needle),
                "search text must contain {:?}, got: {:?}",
                needle,
                search_text(&path)
            );
        }
        // Deep content must not affect the human message count.
        assert_eq!(result.message_count, 1);
    }

    /// A transcript of these entries.
    fn written(entries: &[Value]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, entries.iter().map(|e| format!("{}\n", e)).collect::<String>()).unwrap();
        (dir, path)
    }

    /// An entry `id` after `parent`: a prompt, or (`says`) Claude's answer.
    fn prompt(id: &str, parent: Option<&str>, text: &str) -> Value {
        serde_json::json!({"type": "user", "uuid": id, "parentUuid": parent, "message": {"content": text}})
    }

    fn says(id: &str, parent: &str, text: &str) -> Value {
        serde_json::json!({"type": "assistant", "uuid": id, "parentUuid": parent,
                           "message": {"content": [{"type": "text", "text": text}]}})
    }

    fn typed_ahead(text: &str) -> Value {
        serde_json::json!({"type": "attachment", "attachment": {
            "type": "queued_command", "commandMode": "prompt", "origin": {"kind": "human"}, "prompt": text}})
    }

    fn texts(path: &Path) -> Vec<String> {
        extract_conversation(path).unwrap().into_iter().map(|m| m.text).collect()
    }

    fn rewound(path: &Path) -> Vec<String> {
        let messages = extract_conversation(path).unwrap();
        messages.into_iter().filter(|m| m.rewound).map(|m| m.text).collect()
    }

    #[test]
    fn half_an_emoji_doesnt_lose_the_message() {
        let whole = prompt("a", None, "please keep CUT").to_string();
        for (cut, shown) in [
            (r"\ud83d", "please keep \u{fffd}"),
            (r"\udc22x", "please keep \u{fffd}x"),
            (r"\ud83d\ud83d\udc22", "please keep \u{fffd}🐢"),
            (r"\\ud83d \ud83d", "please keep \\ud83d \u{fffd}"),
        ] {
            let line = whole.replace("CUT", cut);
            let entry = parse_entry(line.as_bytes()).unwrap();
            assert_eq!(entry["message"]["content"], shown);
            let mut text = String::new();
            let digest = digest(line.as_bytes(), &mut text).unwrap();
            assert!(digest.more.is_some() && text.contains("please keep"));
        }
        let mut bytes = whole.into_bytes();
        let at = bytes.iter().position(|&b| b == b'C').unwrap();
        bytes[at] = 0xff;
        assert_eq!(parse_entry(&bytes).unwrap()["message"]["content"], "please keep \u{fffd}UT");
        assert!(parse_entry(br#"{"type":"user","mess"#).is_none(), "half a line isn't an entry");
        assert!(parse_entry(br#"{"a":"\ud83d"#).is_none());
    }

    #[test]
    fn a_prompt_typed_again_later_counts() {
        let again = [
            prompt("1", None, "start"),
            typed_ahead("continue"),
            says("2", "1", "did part one"),
            prompt("3", Some("2"), "continue"),
            says("4", "3", "did part two"),
        ];
        let (_dir, path) = written(&again);
        assert_eq!(texts(&path), ["start", "continue", "did part one", "continue", "did part two"]);
        assert_eq!(scan_session(&path).unwrap().message_count, 3);
        // The queued ones coming back right away are the same prompts.
        let back = [
            prompt("1", None, "start"),
            typed_ahead("a"),
            typed_ahead("b"),
            prompt("2", Some("1"), "a"),
            prompt("3", Some("2"), "b"),
        ];
        let (_dir, path) = written(&back);
        assert_eq!(texts(&path), ["start", "a", "b"]);
        assert_eq!(scan_session(&path).unwrap().message_count, 3);
    }

    #[test]
    fn the_words_in_nested_tool_input_are_searched() {
        let line = serde_json::json!({"type": "assistant", "message": {"content": [{
            "type": "tool_use", "name": "MultiEdit",
            "input": {"file_path": "a.rs", "edits": [{"old_string": "foo", "new_string": "needle_fn()"}]}}]}});
        let mut text = String::new();
        digest(line.to_string().as_bytes(), &mut text);
        assert!(text.contains("a.rs") && text.contains("needle_fn"), "{:?}", text);
    }

    #[test]
    fn a_moved_session_is_where_it_is_stored() {
        let entry = |cwd: &str| {
            let mut e = prompt("x", None, "hi");
            e["cwd"] = cwd.into();
            e
        };
        let directory = |entries: &[Value], folder: &str| {
            let mut scanner = Scanner::default();
            for e in entries {
                scanner.apply(digest(e.to_string().as_bytes(), &mut String::new()).unwrap());
            }
            scanner.directory(folder).to_string()
        };
        let moved = serde_json::json!({"type": "relocated", "relocatedCwd": "/work/api"});
        let went = [entry("/work/app"), entry("/work/app/src"), moved, entry("/work/api")];
        assert_eq!(directory(&went[..2], "-work-app"), "/work/app");
        assert_eq!(directory(&went, "-work-api"), "/work/api");
        assert_eq!(directory(&went, "-work-app"), "/work/app", "its folder says otherwise");
        assert_eq!(directory(&went, "-elsewhere"), "/work/api");
        // Moved before versions that say so: found by its folder's name.
        assert_eq!(directory(&[entry("/work/app"), entry("/work/api")], "-work-api"), "/work/api");
        assert_eq!(directory(&[entry("/work/app"), entry("/work/api")], "-elsewhere"), "/work/app");
        assert_eq!(directory(&[prompt("x", None, "hi")], "-work-app"), "");
    }

    #[test]
    fn what_was_rewound_is_told_apart() {
        // Back to before "wrong way", and on from there.
        let entries = [
            prompt("1", None, "start"),
            says("2", "1", "started"),
            prompt("3", Some("2"), "wrong way"),
            says("4", "3", "going wrong"),
            prompt("5", Some("2"), "right way"),
            says("6", "5", "going right"),
        ];
        let (_dir, path) = written(&entries);
        assert_eq!(rewound(&path), ["wrong way", "going wrong"]);
        assert_eq!(texts(&path).len(), 6, "still there");
        // Not gone back (yet): nothing is.
        let (_dir, path) = written(&entries[..4]);
        assert!(rewound(&path).is_empty());
        // The very first prompt, edited before it was answered.
        let first = [prompt("1", None, "strat"), prompt("2", None, "start"), says("3", "2", "started")];
        let (_dir, path) = written(&first);
        assert_eq!(rewound(&path), ["strat"]);
    }

    #[test]
    fn a_prompt_kept_between_two_rewound_ones_is_not_marked() {
        let on = |day: &str, mut entry: Value| {
            entry["timestamp"] = format!("2026-11-{}T12:00:00Z", day).into();
            entry
        };
        let entries = [
            on("09", prompt("1", None, "start")),
            on("09", prompt("2", Some("1"), "wrong")),
            on("09", prompt("3", Some("1"), "kept")),
            on("09", prompt("4", Some("3"), "wrong again")),
            // The same branch, days later.
            on("12", says("5", "4", "going wrong")),
            on("12", prompt("6", Some("3"), "right")),
        ];
        let (_dir, path) = written(&entries);
        assert_eq!(rewound(&path), ["wrong", "wrong again", "going wrong"]);
        let mut tail = ConversationTail::new(false);
        let lines = read_conversation(&path, &mut tail).lines;
        assert_eq!(lines.iter().filter(|(s, _)| *s == Speaker::Day).count(), 2);
        assert_eq!(tail.rewound(), [2..3, 4..7], "one part, the rule in it included");
    }

    #[test]
    fn a_sessions_cost_is_the_last_of_each_count() {
        let cost = |since: u64, total: Value| serde_json::json!({"type": "cost-state", "startTime": since, "totalCostUSD": total});
        let entries = [
            prompt("1", None, "start"),
            cost(1, 0.5.into()),
            cost(1, 2.25.into()),
            cost(1, "a lot".into()),
            // Counted from zero again.
            cost(2, 1.5.into()),
        ];
        let (_dir, path) = written(&entries);
        assert_eq!(scan_session(&path).unwrap().cost, 3.75);
    }

    #[test]
    fn a_prompt_typed_while_claude_works_is_not_rewound() {
        let mut ahead = typed_ahead("and then this");
        ahead["uuid"] = "3".into();
        ahead["parentUuid"] = "2".into();
        let (_dir, path) = written(&[prompt("1", None, "start"), says("2", "1", "started"), ahead]);
        assert_eq!(texts(&path).len(), 3);
        assert!(rewound(&path).is_empty());
    }

    #[test]
    fn compacting_and_gaps_dont_look_like_a_rewind() {
        let boundary = serde_json::json!({"type": "system", "subtype": "compact_boundary", "uuid": "4",
                                          "parentUuid": null, "logicalParentUuid": "2", "content": "Conversation compacted"});
        let entries = [
            prompt("1", None, "start"),
            says("2", "1", "started"),
            prompt("3", Some("2"), "/compact"),
            boundary,
            prompt("5", Some("4"), "go on"),
            says("6", "5", "going on"),
            // Its parent isn't in the file.
            says("7", "lost", "still going"),
            // Written twice.
            says("6", "5", "going on"),
            prompt("8", Some("7"), "thanks"),
        ];
        let (_dir, path) = written(&entries);
        assert!(rewound(&path).is_empty(), "{:?}", rewound(&path));
        assert_eq!(texts(&path).iter().filter(|t| *t == "going on").count(), 1);
        // Two tools at once: both results follow, on branches of their own.
        let tools = [
            prompt("1", None, "start"),
            says("2", "1", "one"),
            says("3", "2", "two"),
            says("4", "2", "three"),
        ];
        let (_dir, path) = written(&tools);
        assert!(rewound(&path).is_empty());
    }

    #[test]
    fn a_rewind_is_seen_as_the_transcript_grows() {
        use std::io::Write;
        let (_dir, path) = written(&[
            prompt("1", None, "start"),
            says("2", "1", "started"),
            prompt("3", Some("2"), "wrong way"),
        ]);
        let mut tail = ConversationTail::new(false);
        assert_eq!(read_conversation(&path, &mut tail).lines.len(), 3);
        assert!(tail.rewound().is_empty());
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file, "{}", prompt("4", Some("2"), "right way")).unwrap();
        assert_eq!(read_conversation(&path, &mut tail).lines.len(), 1);
        assert_eq!(tail.rewound(), Vec::from_iter(std::iter::once(2..3)));
    }

    #[test]
    fn test_extract_conversation_missing_file_is_an_error() {
        let messages = extract_conversation(Path::new("/does/not/exist.jsonl"));
        assert!(messages.is_err());
    }

    #[test]
    fn test_scan_current_format() {
        let r = scan_session(&fixture_path("current_format_session.jsonl")).expect("should scan");
        // A slash command typed with arguments is what the person wrote.
        assert_eq!(r.head.title, "/loop fix the flaky tests");
        // /loop, the image message, the pasted message. Not: the meta
        // expansion, the interrupt marker, the compaction summary, the task
        // notification, or the message from another session.
        assert_eq!(r.message_count, 3);
        let tail = r.tail.expect("tail");
        assert_eq!(
            tail.last_human_message, "FAILED spec/cart_spec.rb:12 this one too",
            "pasted_content tags stripped, newlines folded"
        );
        // Latest custom-title wins; a bare /rename afterwards doesn't clear it.
        assert_eq!(tail.rename, "auth-rework");
        assert_eq!(r.ai_title, "Fix flaky specs");
        assert!(r.changed_files.contains(&"spec/auth_spec.rb".to_string()));
        assert_eq!(
            r.prs,
            vec![PrLink {
                repo: "acme/shop".into(),
                number: 42,
                url: "https://github.com/acme/shop/pull/42".into(),
            }]
        );
        assert!(r.tickets.contains(&"#42".to_string()), "PR number is ticket-searchable");
        assert_eq!(
            r.recap,
            "Both flaky specs are fixed and PR #42 is open. Next: merge after CI."
        );
        assert!(search_text(&fixture_path("current_format_session.jsonl")).contains("/loop fix the flaky tests"));
    }

    #[test]
    fn test_extract_current_format_conversation() {
        let lines = extract_conversation_ext(&fixture_path("current_format_session.jsonl"), false);
        let users: Vec<&str> = lines
            .iter()
            .filter(|(sp, _)| *sp == Speaker::User)
            .map(|(_, t)| t.as_str())
            .collect();
        assert_eq!(users.len(), 3, "got {:?}", users);
        assert_eq!(users[0], "/loop fix the flaky tests");
        assert_eq!(users[1], "why is this red? [Image #1]");
        assert!(!users.iter().any(|u| u.contains("being continued")));
        assert!(!users.iter().any(|u| u.contains("another session")));
        // Multi-line assistant text keeps its line breaks for the preview.
        assert!(lines.iter().any(|(sp, t)| *sp == Speaker::Assistant && t.contains("\n\n1. `auth_spec`")));
    }

    #[test]
    fn test_image_only_message_is_a_turn() {
        let entry: Value = serde_json::from_str(
            r#"{"type":"user","message":{"content":[{"type":"image","source":{}}]}}"#,
        )
        .unwrap();
        assert_eq!(human_text(&entry).as_deref(), Some("[Image]"));
    }

    #[test]
    fn test_sanitize_strips_ansi_and_controls() {
        assert_eq!(sanitize_line("\u{1b}[31mred\u{1b}[0m\r"), "red");
        assert_eq!(sanitize_line("a\tb"), "a    b");
        assert_eq!(sanitize_line("bell\u{7}"), "bell");
    }

    #[test]
    fn test_one_line_cleanup() {
        assert_eq!(one_line("a\n\n  b\tc", 200), "a b c");
        assert_eq!(one_line("abc def", 4), "abc…");
        assert_eq!(one_line("x\u{1b}[31my\u{1b}[0m", 200), "xy");
        assert_eq!(one_line("<pasted_content id=\"1\">log</pasted_content> fix", 200), "log fix");
        assert_eq!(one_line("<pasted_content id=\"1\" truncated", 200), "");
    }

    #[test]
    fn test_scan_modern_extracts_metadata() {
        let result = scan_session(&fixture_path("modern_session.jsonl")).expect("should scan");
        assert_eq!(result.ai_title, "Add JWT login endpoint");
        assert_eq!(result.permission_mode, "plan");
        assert_eq!(result.cc_version, "2.1.0");
        assert!(
            result.skills.contains(&"brainstorming".to_string()),
            "skills: {:?}",
            result.skills
        );
        assert!(
            result.skills.contains(&"test-driven-development".to_string()),
            "skills: {:?}",
            result.skills
        );
        // sorted union of trackedFileBackups keys
        assert_eq!(
            result.changed_files,
            vec!["src/auth.rs".to_string(), "src/lib.rs".to_string()]
        );
        // two human messages: "add login endpoint" and "ship it"
        assert_eq!(result.message_count, 2);
    }
}
