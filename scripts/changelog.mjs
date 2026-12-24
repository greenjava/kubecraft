#!/usr/bin/env node
// Assemble release notes from changelog.d fragments and archive them into CHANGELOG.md.
//
// Usage:
//   node scripts/changelog.mjs notes <tag>
//   node scripts/changelog.mjs archive <version> <YYYY-MM-DD> [ref]
//
// `notes` prints the entries currently in changelog.d (the release workflow runs it on the
// tagged commit). `archive` reads the fragments as they were at the release tag/ref (default
// `v<version>`), inserts a dated CHANGELOG section, and deletes only fragments whose current
// content still matches the tag; fragments added or edited after the tag stay for the next
// release.

import { execFileSync } from "node:child_process";
import { existsSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const ROOT = process.cwd();
const FRAGMENT_DIR = join(ROOT, "changelog.d");
const CATEGORIES = ["added", "changed", "deprecated", "removed", "fixed", "security"];
const TITLES = {
  added: "Added",
  changed: "Changed",
  deprecated: "Deprecated",
  removed: "Removed",
  fixed: "Fixed",
  security: "Security",
};

function fail(message) {
  console.error(`changelog: ${message}`);
  process.exit(1);
}

function normalize(text) {
  return text.replace(/\r\n/g, "\n");
}

function parseFragment(file, source) {
  const match = /^(.+)\.([a-z]+)\.md$/.exec(file);
  if (!match || !CATEGORIES.includes(match[2])) fail(`invalid changelog fragment name ${file}`);
  const lines = normalize(source)
    .split("\n")
    .map((line) => line.trim())
    .filter(Boolean)
    .map((line) => line.replace(/^[-*]\s+/, ""));
  if (lines.length === 0) fail(`${file} is empty`);
  return { file, category: match[2], lines };
}

function fragments() {
  if (!existsSync(FRAGMENT_DIR)) return [];
  return readdirSync(FRAGMENT_DIR)
    .filter((file) => /^.+\.(added|changed|deprecated|removed|fixed|security)\.md$/.test(file))
    .sort()
    .map((file) => parseFragment(file, readFileSync(join(FRAGMENT_DIR, file), "utf8")));
}

function fragmentsAtRef(ref) {
  let listing;
  try {
    listing = execFileSync("git", ["ls-tree", "-r", "--name-only", ref, "--", "changelog.d"], {
      cwd: ROOT,
      encoding: "utf8",
    });
  } catch {
    fail(`cannot read changelog.d at ${ref}; fetch/create the release tag or pass the ref`);
  }
  const items = [];
  let preserved = 0;
  for (const path of normalize(listing).split("\n").filter(Boolean)) {
    const relative = path.replace(/^changelog\.d\//, "");
    if (!/^.+\.(added|changed|deprecated|removed|fixed|security)\.md$/.test(relative)) continue;
    const tagSource = normalize(
      execFileSync("git", ["show", `${ref}:${path}`], { cwd: ROOT, encoding: "utf8" }),
    );
    const item = parseFragment(relative, tagSource);
    const currentPath = join(FRAGMENT_DIR, relative);
    const currentExists = existsSync(currentPath);
    const currentSource = currentExists ? normalize(readFileSync(currentPath, "utf8")) : "";
    const unchangedSinceTag = currentExists && currentSource.trim() === tagSource.trim();
    if (currentExists && !unchangedSinceTag) preserved += 1;
    items.push({ ...item, deleteCurrent: unchangedSinceTag });
  }
  return { items, preserved };
}

function renderFragmentSections(items) {
  const output = [];
  for (const category of CATEGORIES) {
    const lines = items.filter((item) => item.category === category).flatMap((item) => item.lines);
    if (lines.length === 0) continue;
    output.push(`### ${TITLES[category]}`, "", ...lines.map((line) => `- ${line}`), "");
  }
  return output;
}

function notes(tag) {
  const normalized = tag.startsWith("v") ? tag : `v${tag}`;
  const items = fragments();
  const lines = [`## Kubecraft ${normalized}`, "", ...renderFragmentSections(items)];
  if (items.length === 0) lines.push("_No changelog entries._", "");
  return lines.join("\n").trimEnd() + "\n";
}

function archive(version, date, ref) {
  if (!/^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(version)) fail(`invalid version ${version}`);
  if (!/^\d{4}-\d{2}-\d{2}$/.test(date)) fail(`invalid date ${date}; expected YYYY-MM-DD`);
  const reference = ref || `v${version}`;
  const { items, preserved } = fragmentsAtRef(reference);
  if (items.length === 0) fail(`no changelog fragments at ${reference}`);
  const changelogPath = join(ROOT, "CHANGELOG.md");
  if (!existsSync(changelogPath)) fail("CHANGELOG.md not found");
  const changelog = normalize(readFileSync(changelogPath, "utf8"));
  const section =
    [`## [${version}] - ${date}`, "", ...renderFragmentSections(items)].join("\n").trimEnd() + "\n\n";
  const marker = "## [Unreleased]\n";
  const markerIndex = changelog.indexOf(marker);
  if (markerIndex === -1) fail("CHANGELOG.md is missing the ## [Unreleased] section");
  const rest = changelog.slice(markerIndex + marker.length);
  const nextRelease = rest.search(/\n## \[/);
  const insertAt = nextRelease === -1 ? changelog.length : markerIndex + marker.length + nextRelease + 1;
  const before = changelog.slice(0, insertAt).replace(/\s*$/, "\n\n");
  const after = changelog.slice(insertAt).replace(/^\s*/, "");
  writeFileSync(changelogPath, before + section + after, "utf8");
  let deleted = 0;
  for (const item of items) {
    if (item.deleteCurrent) {
      rmSync(join(FRAGMENT_DIR, item.file));
      deleted += 1;
    }
  }
  const kept = items.length - deleted;
  console.log(
    `Archived ${items.length} fragment(s) from ${reference} as ${version} (${date}); deleted ${deleted}` +
      (kept > 0 || preserved > 0
        ? `, preserved ${kept + preserved} newer/edited fragment(s) for the next release.`
        : "."),
  );
}

const [command, ...args] = process.argv.slice(2);
if (command === "notes") {
  if (args.length !== 1) fail("usage: node scripts/changelog.mjs notes <tag>");
  process.stdout.write(notes(args[0]));
} else if (command === "archive") {
  if (args.length < 2 || args.length > 3) {
    fail("usage: node scripts/changelog.mjs archive <version> <YYYY-MM-DD> [ref]");
  }
  archive(args[0], args[1], args[2]);
} else {
  fail("usage: node scripts/changelog.mjs <notes|archive> ...");
}
