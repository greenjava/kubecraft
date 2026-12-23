# Changelog fragments

Add one file per notable change, named `<name>.<category>.md`, where category is one of
`added`, `changed`, `deprecated`, `removed`, `fixed` or `security`. Do not edit
`CHANGELOG.md` directly.

Example: `changelog.d/pod-browser.added.md`

```markdown
- List pods cluster-wide from the selected kubeconfig context.
```

The release process archives fragments into dated sections of `CHANGELOG.md`.
