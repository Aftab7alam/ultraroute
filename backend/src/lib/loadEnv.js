import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const loaderDir = path.dirname(fileURLToPath(import.meta.url));
const backendDir = path.resolve(loaderDir, "../..");
const projectRoot = path.resolve(backendDir, "..");

function parseEnvFile(contents) {
  const values = new Map();
  for (const line of contents.split(/\r?\n/)) {
    const match = line.match(/^\s*(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*=\s*(.*?)\s*$/);
    if (!match) continue;

    let value = match[2].trim();
    const quote = value[0];
    if (quote === '"' || quote === "'") {
      const end = value.lastIndexOf(quote);
      if (end > 0 && (!value.slice(end + 1).trim() || value.slice(end + 1).trim().startsWith("#"))) {
        value = value.slice(1, end);
      }
    } else {
      value = value.replace(/\s+#.*$/, "").trim();
    }
    values.set(match[1], value);
  }
  return values;
}

export function loadEnvironment({
  backendPath = backendDir,
  rootPath = projectRoot,
  env = process.env,
  nativeLoader = process.loadEnvFile,
  log = console.log,
} = {}) {
  const loadedKeys = new Set();
  const files = [
    { path: path.join(backendPath, ".env"), label: "backend/.env" },
    { path: path.join(rootPath, ".env"), label: ".env" },
  ];

  for (const file of files) {
    if (!fs.existsSync(file.path)) continue;
    const contents = fs.readFileSync(file.path, "utf8");
    const values = parseEnvFile(contents);

    if (typeof nativeLoader === "function") {
      nativeLoader(file.path);
    } else {
      for (const [key, value] of values) {
        if (env[key] === undefined || env[key] === "") env[key] = value;
      }
    }

    for (const [key, value] of values) {
      if (loadedKeys.has(key)) continue;
      if (env[key] === undefined || env[key] === "") env[key] = value;
      loadedKeys.add(key);
    }
    log(`[env] Loaded ${file.label}`);
  }
}

loadEnvironment();
