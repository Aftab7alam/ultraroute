/**
 * Lightweight JS syntax check across backend and open-sse ESM modules.
 * Catches syntax errors in plain .js files that tsc skips when allowJs is false.
 */
import fs from "node:fs";
import path from "node:path";
import { execFileSync } from "node:child_process";

const TARGET_DIRS = [
  "backend/src",
  "backend/open-sse",
];

const SKIP_PREFIXES = [
  path.join("backend", "src", "shared", "components"),
  path.join("backend", "src", "i18n"),
];

function collectJsFiles(dir, out = []) {
  if (!fs.existsSync(dir)) return out;
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    if (entry.name === "node_modules" || entry.name === "dist" || entry.name.startsWith(".")) continue;
    const full = path.join(dir, entry.name);
    if (SKIP_PREFIXES.some((prefix) => full === prefix || full.startsWith(prefix + path.sep))) continue;
    if (entry.isDirectory()) collectJsFiles(full, out);
    else if (/\.(?:js|mjs|cjs)$/.test(entry.name)) out.push(full);
  }
  return out;
}

const files = TARGET_DIRS.flatMap((dir) => collectJsFiles(dir));
let failed = 0;

for (const file of files) {
  try {
    execFileSync(process.execPath, ["--check", file], { stdio: "pipe" });
  } catch (err) {
    failed += 1;
    console.error(`Syntax error in ${file}:\n${err.stderr?.toString() || err.message}`);
  }
}

if (failed > 0) {
  console.error(`JS check failed: ${failed} of ${files.length} files had syntax errors.`);
  process.exit(1);
}

console.log(`JS check passed: ${files.length} files checked.`);
