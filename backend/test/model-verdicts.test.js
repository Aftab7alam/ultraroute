// Honest verdict classification and the dead-provider short-circuit.
import { after, describe, it } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), "9r-verdicts-"));
process.env.DATA_DIR = dataDir;
delete process.env.DATABASE_URL;

const {
  classifyTestError,
  createTestJob,
  isRetriableCode,
  NEVER_DISABLE_CODES,
} = await import("../src/lib/models/testBatch.js");

const keepAlive = setInterval(() => {}, 60_000);

function onceDone(job) {
  return new Promise((resolve) => job.emitter.once("done", resolve));
}

after(() => {
  clearInterval(keepAlive);
  try { fs.rmSync(dataDir, { recursive: true, force: true, maxRetries: 2 }); } catch { /* DB handle still open on Windows */ }
});

describe("ordered classification (first match wins)", () => {
  const table = [
    ["timeout", { status: null, error: "request timed out after 15s" }],
    ["network", { status: null, error: "fetch failed: ECONNREFUSED" }],
    ["auth", { status: 401, error: "invalid api key" }],
    ["billing", { status: 402, error: "insufficient credit on this account" }],
    ["not_configured", { status: null, error: "No active credentials for provider: prov" }],
    ["rate_limited", { status: 429, error: "too many requests" }],
    ["deprecated", { status: 404, error: 'The model "prov/old" does not exist' }],
    ["not_found", { status: 404, error: "no such route" }],
    ["probe_mismatch", { status: 400, error: "unsupported parameter: voice" }],
    ["not_applicable", { status: 400, error: "provider does not support this model kind" }],
    ["provider", { status: 500, error: "upstream failed unexpectedly" }],
    ["unknown", { status: null, error: "something odd happened" }],
  ];

  for (const [expected, input] of table) {
    it(`${input.status ?? "no status"} / ${input.error} -> ${expected}`, () => {
      assert.equal(classifyTestError(input), expected);
    });
  }

  it("classifies all twelve rows", () => {
    assert.equal(new Set(table.map(([code]) => code)).size, 12);
  });
});

describe("connection-level facts are never retried and never disable", () => {
  it("auth, billing, not_configured, not_applicable and probe_mismatch are final", () => {
    for (const code of ["auth", "billing", "not_configured", "not_applicable", "probe_mismatch", "rate_limited", "deprecated", "not_found"]) {
      assert.equal(isRetriableCode(code), false, `${code} must not be retried`);
    }
    for (const code of ["timeout", "network", "provider", "unknown"]) {
      assert.equal(isRetriableCode(code), true, `${code} may be retried once`);
    }
  });

  it("never disables a model for a provider or probe problem", () => {
    for (const code of ["auth", "billing", "timeout", "rate_limited", "network", "not_configured", "not_applicable", "probe_mismatch"]) {
      assert.equal(NEVER_DISABLE_CODES.has(code), true, `${code} must never disable a model`);
    }
  });
});

describe("dead-provider short-circuit", () => {
  it("skips remaining models after one auth failure without more fetches", async () => {
    let calls = 0;
    const seen = [];
    const job = await createTestJob({
      models: [
        { model: "deadprov/m1", kind: "llm" },
        { model: "deadprov/m2", kind: "llm" },
        { model: "deadprov/m3", kind: "llm" },
        { model: "deadprov/m4", kind: "llm" },
      ],
      concurrency: 1,
      pingFn: async (model) => {
        calls += 1;
        seen.push(model);
        if (calls === 1) {
          return { ok: false, latencyMs: 3, status: 401, error: "HTTP 401: invalid api key" };
        }
        return { ok: true, latencyMs: 3, status: 200 };
      },
      persistFn: async () => {},
    });

    const snapshot = await onceDone(job);
    assert.equal(calls, 1, "no further provider call after a dead-connection verdict");
    assert.deepEqual(seen, ["deadprov/m1"]);
    assert.equal(snapshot.summary.total, 4);
    assert.equal(snapshot.report.skippedByReason.deadProvider, 3);
    const skipped = snapshot.results.filter((result) => result.skipReason === "deadProvider");
    assert.equal(skipped.length, 3);
    for (const result of skipped) {
      assert.equal(result.status, "not_configured", "a skip is reported as a skip, not a pass or fail");
      assert.equal(result.errorCode, "not_configured");
      assert.equal(result.attemptCount, 0, "a skipped row was never sent to the provider");
    }
    assert.equal(snapshot.results.find((result) => result.modelId === "deadprov/m1").errorCode, "auth");
  });

  it("does not skip another provider after a billing failure", async () => {
    let calls = 0;
    const job = await createTestJob({
      models: [
        { model: "billingprov/m1", kind: "llm" },
        { model: "healthyprov/m1", kind: "llm" },
      ],
      concurrency: 1,
      pingFn: async (model) => {
        calls += 1;
        if (model.startsWith("billingprov/")) {
          return { ok: false, latencyMs: 3, status: 402, error: "insufficient credit" };
        }
        return { ok: true, latencyMs: 3, status: 200 };
      },
      persistFn: async () => {},
    });
    const snapshot = await onceDone(job);
    assert.equal(calls, 2);
    assert.equal(snapshot.summary.passed, 1);
    const healthy = snapshot.results.find((result) => result.modelId === "healthyprov/m1");
    assert.equal(healthy.status, "passed");
  });

  it("does not skip free models on the same provider after a 402 or 403 billing failure", async () => {
    let calls = 0;
    const job = await createTestJob({
      models: [
        { model: "openrouter/paid-a", kind: "llm" },
        { model: "openrouter/paid-b", kind: "llm" },
        { model: "openrouter/free-c", kind: "llm" },
      ],
      concurrency: 1,
      pingFn: async (model) => {
        calls += 1;
        if (model.endsWith("/paid-a")) {
          return { ok: false, latencyMs: 3, status: 402, error: "HTTP 402: Insufficient credits" };
        }
        if (model.endsWith("/paid-b")) {
          return { ok: false, latencyMs: 3, status: 403, error: "HTTP 403: paid_models_require_credits" };
        }
        return { ok: true, latencyMs: 3, status: 200 };
      },
      persistFn: async () => {},
    });

    const snapshot = await onceDone(job);
    assert.equal(calls, 3, "every model on the provider is attempted despite billing errors on paid models");
    assert.equal(snapshot.summary.passed, 1);
    assert.equal(snapshot.summary.notConfigured, 2);
    assert.equal(snapshot.summary.failed, 0);
    assert.equal(snapshot.report.skippedByReason.deadProvider || 0, 0);
    assert.equal(snapshot.results.find((r) => r.modelId === "openrouter/paid-a").errorCode, "billing");
    assert.equal(snapshot.results.find((r) => r.modelId === "openrouter/paid-b").errorCode, "billing");
    assert.equal(snapshot.results.find((r) => r.modelId === "openrouter/free-c").status, "passed");
  });

  it("classifies 403 paid_models_require_credits as billing and per-model 403 as provider", () => {
    assert.equal(classifyTestError({ status: 403, error: "HTTP 403: paid_models_require_credits" }), "billing");
    assert.equal(classifyTestError({ status: 403, error: "HTTP 403: model is disabled for this key" }), "provider");
  });
});
