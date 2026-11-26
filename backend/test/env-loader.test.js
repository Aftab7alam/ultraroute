import { describe, it } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { loadEnvironment } from "../src/lib/loadEnv.js";

describe("environment file loading", () => {
  it("loads backend then root values without replacing shell values", () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "9router-env-"));
    const backend = path.join(root, "backend");
    fs.mkdirSync(backend);
    const shellKey = "ROUTER_ENV_TEST_SHELL";
    const backendKey = "INITIAL_PASSWORD";
    const rootKey = "ROUTER_ENV_TEST_ROOT";
    const prior = Object.fromEntries([shellKey, backendKey, rootKey].map((key) => [key, process.env[key]]));
    const logs = [];

    try {
      process.env[shellKey] = "from-shell";
      process.env[backendKey] = "";
      delete process.env[rootKey];
      fs.writeFileSync(path.join(backend, ".env"), `${shellKey}=from-backend\n${backendKey} = " test password "\n`);
      fs.writeFileSync(path.join(root, ".env"), `${backendKey}=from-root\n${rootKey}=' root value '\n`);

      loadEnvironment({
        backendPath: backend,
        rootPath: root,
        log: (message) => logs.push(message),
      });

      assert.equal(process.env[shellKey], "from-shell");
      assert.equal(process.env[backendKey], " test password ");
      assert.equal(process.env[rootKey], " root value ");
      assert.deepEqual(logs, ["[env] Loaded backend/.env", "[env] Loaded .env"]);
    } finally {
      for (const [key, value] of Object.entries(prior)) {
        if (value === undefined) delete process.env[key];
        else process.env[key] = value;
      }
      fs.rmSync(root, { recursive: true, force: true });
    }
  });

  it("loads files with the lightweight parser when the native loader is unavailable", () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "9router-env-fallback-"));
    const backend = path.join(root, "backend");
    fs.mkdirSync(backend);
    const key = "ROUTER_ENV_TEST_FALLBACK";
    const prior = process.env[key];
    try {
      delete process.env[key];
      fs.writeFileSync(path.join(backend, ".env"), `export ${key} = "fallback value" # comment\n`);
      loadEnvironment({
        backendPath: backend,
        rootPath: root,
        nativeLoader: null,
        log: () => {},
      });
      assert.equal(process.env[key], "fallback value");
    } finally {
      if (prior === undefined) delete process.env[key];
      else process.env[key] = prior;
      fs.rmSync(root, { recursive: true, force: true });
    }
  });
});
