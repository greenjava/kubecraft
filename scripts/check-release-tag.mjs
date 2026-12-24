#!/usr/bin/env node
// Verify a release tag matches the workspace package version.
// Usage: node scripts/check-release-tag.mjs <tag>

import { readFileSync } from "node:fs";
import { join } from "node:path";

const tag = process.argv[2];
if (!tag) {
  console.error("usage: node scripts/check-release-tag.mjs <tag>");
  process.exit(1);
}
if (!/^v\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(tag)) {
  console.error(`release tag ${tag} must look like vMAJOR.MINOR.PATCH or vMAJOR.MINOR.PATCH-PRERELEASE`);
  process.exit(1);
}
const cargo = readFileSync(join(process.cwd(), "Cargo.toml"), "utf8");
const match = /^\[workspace\.package\]\r?\n(?:[^\[\r\n][^\r\n]*\r?\n)*?version\s*=\s*"([^"]+)"/m.exec(cargo);
if (!match) {
  console.error("could not read [workspace.package] version from Cargo.toml");
  process.exit(1);
}
const expected = `v${match[1]}`;
if (tag !== expected) {
  console.error(`release tag ${tag} does not match workspace version ${match[1]} (expected ${expected})`);
  process.exit(1);
}
console.log(expected.slice(1));
