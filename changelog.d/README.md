# Changelog entries

Add one markdown fragment per notable change as `changelog.d/<name>.<category>.md`.
`<name>` is any short unique slug; `<category>` is one of `added`, `changed`, `deprecated`,
`removed`, `fixed` or `security` (lower case, as in [Keep a Changelog](https://keepachangelog.com/en/1.1.0/)).

Write the entry in plain language that says what users or contributors will notice. Do not
include the leading `- `; the release script adds it. Skip entries for changes with no
notable user effect (formatting, test-only edits, internal refactors).

Example: `changelog.d/pod-logs-viewer.added.md`

```markdown
- Open pod logs from the details drawer in the bottom dock and refresh them without leaving the cluster view.
```

At release time the GitHub Release workflow reads these files with
`node scripts/changelog.mjs notes <tag>`. After publication, archive them into
`CHANGELOG.md` with `node scripts/changelog.mjs archive <version> <YYYY-MM-DD>` in a
follow-up PR; the archived fragment files are deleted and `README.md` stays. Do not edit
`CHANGELOG.md` directly in feature PRs to avoid conflicts.
