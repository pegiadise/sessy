# sessy

A two-pane TUI for browsing, searching, and resuming [Claude Code](https://claude.ai/claude-code) sessions.

Claude Code stores thousands of session files as JSONL — `sessy` gives you instant search, conversation preview, and one-key resume instead of guessing from timestamps.

## Install

With Rust 1.88 or later:

```
cargo install sessy --locked
```

`cargo binstall sessy` takes the finished binary instead of building it. The binaries for macOS, Linux and Windows are on the [releases page](https://github.com/pegiadise/sessy/releases) too.

Shell completions, for zsh, bash, fish, PowerShell or Elvish:

```
sessy --completions zsh > ~/.zfunc/_sessy   # any folder in $fpath
```

## Usage

```
sessy              # Browse sessions for the current project
sessy --all        # Browse all sessions across all projects
sessy --project X  # Only projects whose name contains X (searches all projects)
sessy --recent 7d  # Only show last 7 days (supports: 1h, 7d, 2w, 1m)
sessy --print      # Pick a session and print its ID to stdout
sessy --json       # List the sessions as JSON (combines with --all / --project / --recent)
sessy --mouse      # Mouse support (also config `mouse = true`)
sessy --rebuild-index  # Read every session again, ignoring the cache
sessy --purge      # Delete all sessions < 15 KB (subagents included) and
                   # older than 2 days, headless runs too (pinned and open
                   # ones are kept; lists the projects it affects and asks
                   # first; combines with --project / --recent)
```

"The current project" is the enclosing git checkout (or the launch directory outside a repo) and everything below it, so launching from `repo/src` still finds sessions started at `repo/`, and a worktree under `repo/.worktrees/` counts too.

Scripting: `id=$(sessy --print) && claude --resume "$id"` — `--print` exits 1 when you quit without picking.

`--json` prints an array with one session a line, newest first, headless ones included. What this month's sessions cost, by project:

```
sessy --json --all --recent 1m |
  jq 'group_by(.project) | map({project: .[0].project, usd: (map(.cost_usd // 0) | add)})'
```

Sessions are read from `~/.claude/projects/` (or `$CLAUDE_CONFIG_DIR/projects`).

## Keybindings

Press `?` in the app for the full list.

### Session list

| Key | Action |
|-----|--------|
| `j` / `k` or `↑` / `↓` | Navigate sessions (wraps around; also `Ctrl+N` / `Ctrl+P`) |
| `g` / `G` or `Home` / `End` | Jump to first / last |
| `PgUp` / `PgDn` | Page (also `Ctrl+U` / `Ctrl+D`) |
| `Enter` | Resume (with normal permissions; see `enter` in [Config](#config)) |
| `l` | Resume with normal permissions, whatever `enter` says |
| `L` | Resume with `--dangerously-skip-permissions` |
| `F` | Resume as a fork (`--fork-session`: a new session ID, the original stays as it was; permissions follow `Enter`) |
| `c` | Copy a ready-to-run `cd <dir> && claude --resume <id>` command (stays open) |
| `p` | Print session ID to stdout and exit |
| `/` | Search (title, name, project, branch, changed files, tickets/PR numbers, the whole conversation: what you typed, Claude's replies and thinking, tool input and output, and what its subagents did). Case and accents don't matter: `οδος` finds `Οδός`, `cafe` finds `Café`. Exact matches (the whole query as whole words; a `/` doesn't end a word, so part of a longer URL or path is partial) come first with the match highlighted; partial matches follow below a divider |
| `⌘V` / `Ctrl+V` | Search for the pasted text right away (replaces the current query) |
| `s` | Cycle sort: date → size → duration → messages → cost (while searching: relevance → date → …) |
| `1` `2` `3` `4` | Filter by size: quick / medium / deep / massive (`0` clears) |
| `a` | Toggle scope: current project ↔ all projects |
| `H` | Show / hide [headless runs](#headless-runs) |
| `b` | Pin / unpin (pinned sessions sort to the top, and [outlive Claude Code's cleanup](#old-sessions)) |
| `r` | Rename — writes the same entry as Claude Code's `/rename`, so `claude --resume` shows it too |
| `o` | Open the pull request linked to the session |
| `e` | Export session as markdown |
| `d` | Delete session (confirm with `y`) |
| `u` | Undo the last delete |
| `v` | Toggle compact rows (one line per session) |
| `z` | Zoom: show one pane at a time, full width (`Tab` switches) |
| `t` | Toggle timeline heatmap view |
| `f` | Show files changed in the selected session |
| `T` | Toggle tool-use activity in the preview |
| `Tab` / `→` | Focus the preview pane |
| `Esc` | Clear the search (then the size filter); with neither, quit |
| `Ctrl+Z` | Back to the shell; `fg` returns |
| `q` / `Ctrl+C` | Quit |

### Search input

Type to filter; `↑` / `↓` move through the results without leaving the input, `Enter` moves focus to the list, `Esc` clears. Pasting works as one edit; `Ctrl+V` reads the system clipboard when the terminal doesn't paste on its own (pbpaste / wl-paste / xclip / xsel, or the Windows clipboard). Terminals that type a paste out as keystrokes (Windows Terminal's `Ctrl+V`) are recognised too, so the pasted text is searched for rather than run as list keys.

| Key | Action |
|-----|--------|
| `←`/`→`, `⌥←`/`⌥→`, `Home`/`End`/`⌘←`/`⌘→` | Move the cursor (char / word / line) |
| `⌫`, `⌥⌫`, `⌘⌫` | Delete char / word / to line start (also `Ctrl+W`, `Ctrl+U`, `Ctrl+K` to line end) |

### Search filters

Filters narrow the list and combine with search words: `auth bug project:web is:open after:7d`. They're coloured in the search box; anything else (including unknown `key:value` text like a URL or `on:click`) is searched for as text.

| Filter | Keeps sessions |
|--------|----------------|
| `project:web` | whose project name contains `web` |
| `branch:feat` | whose branch contains `feat` |
| `file:auth.rs` | that changed a file whose path contains `auth.rs` |
| `is:open` | open in a running Claude Code right now |
| `is:pinned` / `is:pr` | pinned / with a linked pull request |
| `is:headless` | run by a script, not a person (see [Headless runs](#headless-runs)) |
| `is:expiring` | that Claude Code deletes within 7 days (see [Old sessions](#old-sessions)) |
| `after:7d` (or `since:`) | active in the last 7 days (`h`, `d`, `w`, `m`), or since a date: `after:2026-10-01`, `after:today` |
| `before:2w` | last active before then (same forms) |
| `on:yesterday` | last active that day (`today`, `yesterday`, `2026-11-10`) |

With only filters (no words), the list keeps its date/size/… sort.

### Preview pane

| Key | Action |
|-----|--------|
| `j` / `k` or `↑` / `↓` | Scroll |
| `PgUp` / `PgDn` / `Space` | Page (also `Ctrl+U` / `Ctrl+D`) |
| `g` / `G` | Top / end of the conversation |
| `[` / `]` | Previous / next message you wrote |
| `/` | Search within the conversation; `Enter` keeps the matches, `n` / `N` jump between them |
| `n` / `N` | While a session search is active: next / previous hit of its words |
| `Enter` / `l` / `L` / `F` / `p` | Resume, fork or print, as in the list (while a find is active, `Enter` goes to the next hit instead) |
| `T` / `f` | Tool activity / changed files |
| `Tab` / `←` / `Esc` | Back to the list (`Esc` first clears an active search) |

## Session List

Each session shows three lines:

```
▸★● today 14:32   my-app  feat/auth  Add JWT login endpoint
    1h45m  4.2 MB [medium] · 42 msgs · $3.18 · PR #128  "add login endpoint with JWT"
    └ left off: "looks good, ship it"
```

- **Line 1**: Selection, pin and live indicators, when it was last active (`today 14:32`, a weekday for the past week, then the date), project, branch, session name
- **Line 2**: Duration, file size with color-coded category, message count, cost, linked PR, first message, and how soon Claude Code deletes it when that's within a week
- **Line 3**: Last message you sent — where you left off. While searching, it shows where the search matched instead: `└ match: …the text around it…`, as it was written, with the words marked. When the words are far apart in the conversation, each gets its own piece (`… · …`); a hit only in a changed file's path shows `└ file:` and the path, and one in a subagent's work says which: `└ subagent "Review the auth PR": …`

`●` marks a session that's open in a running Claude Code right now (yellow while Claude is working; macOS and Linux). Resuming one asks first: two Claude Code processes on one session interleave their turns. `F` (fork) never asks. One running in the background is opened as it runs.

Press `v` for compact rows (one line per session, about four times as many on screen), or set `density = "compact"`.

Terminals narrower than 100 columns show one pane at a time, full width; `Tab` switches between the list and the preview. `z` does the same at any width.

The session name prefers an explicit `/rename` value, falling back to Claude Code's AI-generated title or the session slug. Messages count what you typed, including prompts sent while Claude was still working: slash commands with arguments and messages with pasted images count; tool results, compaction summaries, background-task notifications and messages from other sessions don't. Renaming a session that's open in Claude Code may not last (Claude Code can write its own name back); `/rename` there does.

The cost is what Claude Code itself counted for the session and its subagents, at API prices. With a subscription it's a measure of use, not something you pay. Sessions from versions of Claude Code that didn't record it have none.

### Old sessions

Claude Code deletes a transcript once it hasn't been written to for 30 days (`cleanupPeriodDays` in its settings). It does so without a word. sessy marks the ones with less than a week left (`deleted in 3 d`), says once a day how many there are, and `is:expiring` lists them.

A pinned session is kept: sessy holds on to its transcript under a second name in its state folder (`kept/`), a hard link that takes no extra space, and puts it back at the next start after Claude Code's cleanup has deleted it. When it may have been you, sessy asks first, one session at a time: `y` puts it back, `n` moves it to the trash for 7 days, `a` puts all back, any other key asks again next time. That's when the session was too young for the cleanup, its project's whole folder is gone (`claude purge`), or it's no longer pinned; on Windows it always asks. One you delete in sessy is gone from there too. Where an organization's settings say how long transcripts are kept, sessy keeps none.

The days left go by your own and your organization's settings. A project's settings can say otherwise, and sessy doesn't read those.

### Headless runs

Sessions nobody sat at (`claude -p`, the Agent SDK) are left out of the list, so scripts don't bury your own work. The list's title says how many there are; `H` shows them, `is:headless` lists only them, and `headless = "show"` in the config always shows them. A pinned one stays in the list, and so does one you've since resumed in a terminal.

### Size Categories

| Tag | Size | Color |
|-----|------|-------|
| `[quick]` | < 1 MB | Green |
| `[medium]` | 1 – 10 MB | Yellow |
| `[deep]` | 10 – 30 MB | Magenta |
| `[massive]` | > 30 MB | Red |

## Timeline

Press `t` to see a GitHub-style contribution heatmap of your Claude Code activity over the past weeks. Shows total sessions, active days, and peak day. The arrows (or `h` `j` `k` `l`) move between days — left/right by week, up/down by day — with the selected day's session count below; `Enter` lists that day's sessions (an `on:` filter, keeping the rest of your search). The counts follow the scope and size filter, like the list.

## Preview Pane

Scrollable conversation showing `USER:` and `ASST:` messages with their paragraphs and code intact. Claude Code's latest "while you were away" recap, when there is one, is pinned at the top. Sessions that span several days get a `── Tue Nov 10, 2026 ──` rule where each day starts. What you took back in Claude Code (Esc twice, `/rewind`) is dimmed and marked off. Sidechain (subagent) entries are filtered out. Loaded in the background with a 10-entry cache. The pane title shows the session's permission mode (`plan` / `accept` / `yolo`), skills it used, and linked PRs; the scroll position is on the right.

- Press `T` to fold tool-use activity into the preview (`TOOL:` lines summarising each Edit/Bash/etc. call).
- Press `f` to list the files the session changed.
- While a session search is active, the preview marks its words and opens at the first message that has them all (past the recap); `n`/`N` walk the hits. When the hits are only in text the preview doesn't show (tool output, thinking), the pane says so.
- Press `[` / `]` to jump between the messages you wrote.
- A session that's being worked on in Claude Code grows in the preview as it goes: at the bottom it follows along, scrolled up it stays where you are.
- Press `/` while in the preview pane to search within the conversation. Matching messages are highlighted; `Enter` commits the search so `n`/`N` jump between matches, `Esc` clears it.

## Export

Press `e` to export the selected session as `<name>-<id>.md` in the current directory, readable only by you. Includes a metadata header (session ID, project, branch, PRs, duration, size) followed by the conversation.

## Config

Optional config at `~/.config/sessy/config.toml` (or `$XDG_CONFIG_HOME/sessy/config.toml`; the platform config dir, e.g. `~/Library/Application Support/sessy/` on macOS, also works). All keys are optional:

```toml
scope = "current"          # "current" (this project) or "all" (every project)
sort = "date"              # date | size | duration | messages | cost
show_tool_activity = false # start with tool-use lines shown in the preview
enter = "safe"             # "safe" (normal permissions) or "yolo" (--dangerously-skip-permissions)
headless = "hide"          # "hide" or "show" sessions run by scripts (claude -p, the Agent SDK)
density = "comfortable"    # "comfortable" (three lines per session) or "compact" (one)
mouse = false              # wheel scrolls, click selects, double-click resumes
```

Mouse support is off by default because capturing the mouse stops the terminal's own text selection (most terminals still select with `Shift` or `Option` held). With it on, the wheel moves through the list or scrolls the pane under the pointer, a click selects a session, focuses a pane or picks a timeline day, and a double-click resumes (asking first for a session that's open elsewhere).

A missing file means defaults. A value of the wrong type (`mouse = "yes"`) is named in the status bar at startup and only that key falls back to its default; a file that isn't valid TOML, or can't be read, falls back to defaults, and the error is shown. Keys and values sessy doesn't know are named there too. `--all` and `--project` override `scope`. Launched in a directory with no sessions of its own, sessy shows all projects.

## Delete and undo

`d` then `y` deletes a session; `u` brings it back while sessy is still open. Deleted sessions are kept in sessy's state folder (`trash/`) for 7 days before they're removed for good. When the trash can't take one (a full disk), nothing is deleted until you confirm deleting it for good. `--purge` deletes permanently.

What else Claude Code holds of the session goes with it, and comes back with it: subagent transcripts, the snapshots of edited files, task lists, attachments, the debug log. The prompts you typed also stay in Claude Code's `history.jsonl`; `claude purge` clears those for a whole project.

## Performance

Measured on an Apple silicon Mac with 990 sessions and 2,300 subagent transcripts, 10 GB in all:

- **Every start** lists the sessions of the last run in about 0.1 s. What's new since is read in the background, and the list fills in as it comes (its title shows how far that is)
- **A day's work** (866 MB of new transcripts) takes 0.7 s to read in the background
- **First run** (or after an upgrade that changes the index): the first sessions show within a second or two, newest first; all 10 GB take about 10 s. Quit before that and the next start goes on from there
- A transcript that has only grown is read on from where it was left, each subagent's on its own, and big ones are read by several threads
- The preview renders only the rows on screen, so huge sessions stay smooth

## How It Works

Reads JSONL session files from `~/.claude/projects/`. A single-pass scanner extracts per-session metadata (title, branch, slug, cwd, custom and AI titles, permission mode, skills, changed files, linked PRs, recap, tickets, message count, the "left off" message) and the conversation text used for search (user and assistant messages, thinking, tool inputs and outputs, and what subagents did; not the system prompt and tool listings Claude Code also logs).

Both are cached in `~/.cache/sessy/` (`~/Library/Caches/sessy/` on macOS): the metadata in `sessions.bin`, along with how far each transcript was read, and the text in `search-<id>.bin`, which is memory-mapped. Only you can read these files. When a transcript is deleted, by sessy or by Claude Code's own cleanup, its text is wiped from the cache at the next start.

Full conversations are only parsed when you open a preview. The search text is folded (lowercased, accents dropped); a match line looks its piece up in the transcript, in the background, to show it as written. "Last active" is the session's last timestamped entry, not the file's modification time (Claude Code appends bookkeeping long after a conversation ends).

Pins (`bookmarks.json`), the pinned sessions (`kept/`) and deleted ones (`trash/`) are kept in the state folder, which cleanup tools leave alone: `~/.local/state/sessy/` on Linux, `~/Library/Application Support/sessy/` on macOS, `%LOCALAPPDATA%\sessy\` on Windows.

Live sessions come from the files Claude Code keeps for each running process in `~/.claude/sessions/`.

## License

MIT

---

Found a security problem? See [SECURITY.md](SECURITY.md).

Built by [agile turtles](https://agileturtles.gr) — see [more tools](https://agileturtles.gr/en/products).
