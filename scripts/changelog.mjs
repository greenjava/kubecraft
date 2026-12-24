#!/usr/bin/env node
// Assemble release notes from changelog.d fragments and archive them into CHANGELOG.md.
//
// Usage:
//   node scripts/changelog.mjs notes <tag>
//   node scripts/changelog.mjs archive <version> <YYYY-MM-DD>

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

function fragments() {
  if (!existsSync(FRAGMENT_DIR)) return [];
  const entries = readdirSync(FRAGMENT_DIR).sort();
  const result = [];
  for (const file of entries) {
    const match = /^(.+)\.([a-z]+)\.md$/.exec(file);
    if (!match) continue;
    const category = match[2];
    if (!CATEGORIES.includes(category)) fail(`unknown category in ${file}`);
    const lines = readFileSync(join(FRAGMENT_DIR, file), "utf8")
      .split(/\r?\n/)
      .map((line) => line.trim())
      .filter(Boolean)
      .map((line) => line.replace(/^[-*]\s+/, ""));
    if (lines.length === 0) fail(`${file} is empty`);
    result.push({ file, category, lines });
  }
  return result;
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

function archive(version, date) {
  if (!/^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(version)) fail(`invalid version ${version}`);
  if (!/^\d{4}-\d{2}-\d{2}$/.test(date)) fail(`invalid date ${date}; expected YYYY-MM-DD`);
  const items = fragments();
  if (items.length === 0) fail("no changelog fragments to archive");
  const changelogPath = join(ROOT, "CHANGELOG.md");
  if (!existsSync(changelogPath)) fail("CHANGELOG.md not found");
  const changelog = readFileSync(changelogPath, "utf8");
  const section = [`## [${version}] - ${date}`, "", ...renderFragmentSections(items)].join("\n").trimEnd() + "\n\n";
  const marker = "## [Unreleased]\n";
  const markerIndex = changelog.indexOf(marker);
  if (markerIndex === -1) fail("CHANGELOG.md is missing the ## [Unreleased] section");
  const rest = changelog.slice(markerIndex + marker.length);
  const nextRelease = rest.search(/\n## \[/);
  const insertAt = nextRelease === -1 ? changelog.length : markerIndex + marker.length + nextRelease + 1;
  const before = changelog.slice(0, insertAt).replace(/\s*$/, "\n\n");
  const after = changelog.slice(insertAt).replace(/^\s*/, "");
  writeFileSync(changelogPath, before + section + after, "utf8");
  for (const item of items) rmSync(join(FRAGMENT_DIR, item.file));
  console.log(`Archived ${items.length} fragment(s) as ${version} (${date}).`);
}

const [command, ...args] = process.argv.slice(2);
if (command === "notes") {
  if (args.length !== 1) fail("usage: node scripts/changelog.mjs notes <tag>");
  process.stdout.write(notes(args[0]));
} else if (command === "archive") {
  if (args.length !== 2) fail("usage: node scripts/changelog.mjs archive <version> <YYYY-MM-DD>");
  archive(args[0], args[1]);
} else {
  fail("usage: node scripts/changelog.mjs <notes|archive> ...");
}
