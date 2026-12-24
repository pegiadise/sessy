# Security

Please report a vulnerability privately: [open a report](https://github.com/pegiadise/sessy/security/advisories/new) (the repository's Security tab, "Report a vulnerability"), not a public issue. You'll get an answer within a week. Leave out what your own transcripts say; a made-up one that shows the problem is enough.

Fixes go into the latest version only.

## What sessy touches

- It reads Claude Code's transcripts (`~/.claude/projects`, or under `$CLAUDE_CONFIG_DIR`), which can hold anything that was on screen, secrets included. It makes no network connections and sends nothing anywhere.
- What it keeps of them is readable only by you: the search index in the cache folder, and pins, deleted sessions (7 days) and pinned sessions in the state folder. Deleting a session for good, or `--purge`, removes its text from the index too.
- What a transcript says is shown with its control characters taken out, so it can't send commands to your terminal.
- It starts `claude` to resume a session, and the system's own tools for the clipboard and for opening links.

## Checking a download

Each binary on the releases page comes with a signed statement that it was built from this repository by GitHub Actions:

```
gh attestation verify sessy-aarch64-apple-darwin.tar.gz --repo pegiadise/sessy
```
