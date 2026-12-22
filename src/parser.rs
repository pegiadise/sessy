use crate::dates::{local_day, parse_timestamp, Date};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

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
    pub cwd: String,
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
/// attachments; a few also come back as a `type:"user"` turn later. This
/// counts each prompt once.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct QueuedPrompts(std::collections::HashSet<String>);

impl QueuedPrompts {
    /// Whether `text` (queued, or an ordinary turn) is a prompt not seen
    /// before.
    fn is_new(&mut self, queued: bool, text: &str) -> bool {
        if queued {
            self.0.insert(text.to_string());
            true
        } else {
            !self.0.remove(text)
        }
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
                        if let Some(input) = block.get("input").and_then(|i| i.as_object()) {
                            for value in input.values() {
                                if let Some(s) = value.as_str() {
                                    f(s);
                                }
                            }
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
}

impl Common {
    fn read(line: &[u8]) -> Option<Self> {
        // A field of another type, or one there twice, fails the quick way.
        serde_json::from_slice(line).ok().or_else(|| {
            let entry: Value = serde_json::from_slice(line).ok()?;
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
            })
        })
    }

    /// Whether the entry has more to read than these fields.
    fn has_more(&self, line: &[u8]) -> bool {
        match self.kind.as_deref() {
            Some(
                "user" | "assistant" | "system" | "ai-title" | "custom-title" | "permission-mode"
                | "file-history-snapshot" | "file-history-delta" | "pr-link",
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
    /// What to call a session with nothing but command noise.
    noise_title: Option<String>,
    prompt: Option<Prompt>,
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
    let entry: Value = serde_json::from_slice(line).ok()?;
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
    if let Ok(entry) = serde_json::from_slice::<Value>(line) {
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
    /// Prompts queued while Claude was busy, not yet seen again as a turn.
    queued: QueuedPrompts,
    /// Some of it ran headless (`claude -p`, the SDK).
    headless: bool,
    /// Some of it ran in a Claude Code someone was using.
    interactive: bool,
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
        fill(&mut self.working_head.cwd, common.cwd);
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
        if let Some(prompt) = more.prompt.filter(|p| self.queued.is_new(p.queued, &p.text)) {
            let line = one_line(&prompt.text, 200);
            self.message_count += 1;
            if self.head.is_none() {
                self.head = Some(HeadMeta { title: line.clone(), ..self.working_head.clone() });
            }
            self.last_human_message = line;
        }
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
        })
    }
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

/// User + assistant text messages, with tool use filtered out. Used by export.
pub fn extract_conversation(path: &Path) -> Vec<ConversationMessage> {
    extract_conversation_ext(path, false)
        .into_iter()
        .filter_map(|(speaker, text)| {
            let role = match speaker {
                Speaker::User => Role::User,
                Speaker::Assistant => Role::Assistant,
                Speaker::Tool | Speaker::Recap | Speaker::Day => return None,
            };
            Some(ConversationMessage { role, text })
        })
        .collect()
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
        }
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
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut messages: Vec<(Speaker, String)> = Vec::new();
    loop {
        buf.clear();
        let n = match reader.read_until(b'\n', &mut buf) {
            Ok(n) if n > 0 => n,
            _ => break,
        };
        let entry = std::str::from_utf8(&buf)
            .ok()
            .and_then(|line| serde_json::from_str::<Value>(line.trim_end()).ok());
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
                            tail.emitted += 1;
                        }
                    }
                    more.lines.push((Speaker::Day, day_rule(day)));
                    tail.emitted += 1;
                }
                Some(_) => {}
            }
            tail.last_day = Some(day);
        }
        tail.emitted += messages.len();
        more.lines.append(&mut messages);
    }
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
        let messages = extract_conversation(&fixture_path("simple_session.jsonl"));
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
        // Midday UTC keeps the local day the same in any timezone.
        let body = [
            line("2026-11-09T12:00:00Z", "first"),
            line("2026-11-09T12:30:00Z", "same day"),
            line("2026-11-11T12:00:00Z", "two days later"),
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
        assert_eq!(extract_conversation(&path).len(), 3);

        // One day: no rules at all.
        std::fs::write(&path, line("2026-11-09T12:00:00Z", "only")).unwrap();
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
        let messages = extract_conversation(&fixture_path("complex_session.jsonl"));
        let texts: Vec<&str> = messages.iter().map(|m| m.text.as_str()).collect();
        assert!(!texts.contains(&"This is a sidechain message."));
    }

    #[test]
    fn test_extract_conversation_skips_meta_user() {
        let messages = extract_conversation(&fixture_path("complex_session.jsonl"));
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

    #[test]
    fn test_extract_conversation_missing_file_returns_empty() {
        let messages = extract_conversation(Path::new("/does/not/exist.jsonl"));
        assert!(messages.is_empty());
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
