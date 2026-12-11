// Readiness precedence, secret masking and probe curl generation.
import { after, describe, it } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), "9r-compat-"));
process.env.DATA_DIR = dataDir;
delete process.env.DATABASE_URL;

const {
  buildReadiness,
  maskSecret,
  probeCurl,
  activeLocks,
} = await import("../src/lib/models/compatibility.js");

const keepAlive = setInterval(() => {}, 60_000);

after(() => {
  clearInterval(keepAlive);
  try { fs.rmSync(dataDir, { recursive: true, force: true, maxRetries: 2 }); } catch { /* DB handle still open on Windows */ }
});

const provider = { id: "prov", name: "Prov", noAuth: false, notice: null };
const noAuthBlocked = {
  id: "opencode",
  name: "OpenCode Free",
  noAuth: true,
  notice: { text: "Anonymous use is blocked upstream.", apiKeyUrl: "https://example.test/key" },
};

function readiness(patch) {
  return buildReadiness({
    hidden: false,
    blocked: false,
    disabled: false,
    connections: [{ id: "c1", isActive: true }],
    modelId: "model-1",
    provider,
    providerId: "prov",
    ...patch,
  });
}

describe("readiness precedence", () => {
  it("blocked wins over everything", () => {
    const result = readiness({ blocked: true, disabled: true, hidden: true });
    assert.equal(result.status, "blocked");
    assert.match(result.reason, /blocked/i);
  });

  it("disabled wins over connection problems", () => {
    const result = readiness({ disabled: true, connections: [] });
    assert.equal(result.status, "disabled");
  });

  it("an auth failure is needs_connection, never a model verdict", () => {
    const result = readiness({
      connections: [{ id: "c1", testStatus: "unavailable", lastErrorStatus: 401, lastError: "invalid api key" }],
    });
    assert.equal(result.status, "needs_connection");
    assert.match(result.reason, /authentication/i);
    assert.equal(result.checks.find((check) => check.name === "Connection usable").ok, false);
  });

  it("a billing failure names credit or plan", () => {
    const result = readiness({
      connections: [{ id: "c1", testStatus: "unavailable", lastErrorStatus: 402, lastError: "insufficient credit" }],
    });
    assert.equal(result.status, "needs_connection");
    assert.match(result.reason, /credit|plan/i);
  });

  it("an active model lock is cooldown", () => {
    const until = new Date(Date.now() + 60_000).toISOString();
    const result = readiness({ connections: [{ id: "c1", "modelLock_model-1": until }] });
    assert.equal(result.status, "cooldown");
    assert.match(result.reason, /cooling down/i);
    assert.equal(result.checks.find((check) => check.name === "No active cooldown").ok, false);
  });

  it("a noAuth provider whose anonymous tier is blocked needs a key", () => {
    const result = readiness({ provider: noAuthBlocked, providerId: "opencode", connections: [] });
    assert.equal(result.status, "needs_key");
    assert.match(result.reason, /free API key/i);
  });

  it("a credentialed provider with no connection needs a connection", () => {
    const result = readiness({ provider, providerId: "prov", connections: [] });
    assert.equal(result.status, "needs_connection");
    assert.match(result.reason, /No connection is configured/i);
  });

  it("hidden is reported after connectivity is satisfied", () => {
    const result = readiness({ hidden: true });
    assert.equal(result.status, "hidden");
  });

  it("ready is the final fallthrough", () => {
    const result = readiness({});
    assert.equal(result.status, "ready");
    assert.ok(result.checks.every((check) => check.ok));
  });
});

describe("lock detection", () => {
  it("ignores expired locks and unrelated models", () => {
    const future = new Date(Date.now() + 60_000).toISOString();
    const past = new Date(Date.now() - 60_000).toISOString();
    const locks = activeLocks({
      "modelLock_model-1": future,
      "modelLock_other": future,
      "modelLock_model-2": past,
      "modelLock___all": future,
    }, "model-1");
    assert.deepEqual(locks.map((lock) => lock.model).sort(), ["__all", "model-1"]);
  });
});

describe("secret masking", () => {
  it("never returns a secret in full", () => {
    assert.equal(maskSecret(null), null);
    assert.equal(maskSecret(""), null);
    assert.equal(maskSecret("short-key"), "••••••••", "short values are fully masked");
    const secret = "sk-proj-abcdefghijklmnop";
    const masked = maskSecret(secret);
    assert.equal(masked, "sk-pro…mnop");
    assert.ok(masked.length < secret.length);
    assert.ok(!masked.includes("abcdefghij"));
  });
});

describe("probe curl", () => {
  it("derives the origin from the request host and masks the key", () => {
    const secret = "sk-live-1234567890abcdef";
    const curl = probeCurl("http://127.0.0.1:4477/", "llm", "prov/model-1", secret);
    assert.ok(curl.includes("http://127.0.0.1:4477/api/v1/chat/completions"));
    assert.ok(curl.includes("Bearer sk-liv…cdef"));
    assert.ok(!curl.includes(secret), "the full key must never appear");
    assert.ok(!curl.includes("20128"));
    assert.ok(!curl.includes("3001"));
    assert.ok(curl.includes('"max_tokens":32'));
    assert.ok(curl.includes('"temperature":0'));
  });

  it("falls back to an environment placeholder when no key exists", () => {
    const curl = probeCurl("https://router.example", "image", "prov/flux", null);
    assert.ok(curl.includes("Bearer $NINE_ROUTER_API_KEY"));
    assert.ok(curl.includes("/api/v1/images/generations"));
    assert.ok(curl.includes('"response_format":"url"'));
  });

  it("uses the right route per kind", () => {
    assert.ok(probeCurl("http://h:1", "tts", "p/m", null).includes("/api/v1/audio/speech"));
    assert.ok(probeCurl("http://h:1", "stt", "p/m", null).includes("/api/v1/audio/transcriptions"));
    assert.ok(probeCurl("http://h:1", "embedding", "p/m", null).includes("/api/v1/embeddings"));
    assert.ok(probeCurl("http://h:1", "video", "p/m", null).includes("/api/v1/video/generations"));
    assert.ok(probeCurl("http://h:1", "search", "p/m", null).includes("/api/v1/search"));
  });
});
