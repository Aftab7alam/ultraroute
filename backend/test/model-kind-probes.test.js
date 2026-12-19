// Phase 1 regression coverage: kind probes, per-kind timeouts, per-kind result
// persistence, and the `not_applicable` outcome.
//
// Runs against a throwaway DATA_DIR with DATABASE_URL removed; fetch is mocked,
// so no provider is contacted and nothing is written to the configured database.
import { after, describe, it } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), "9r-kind-probes-"));
process.env.DATA_DIR = dataDir;
delete process.env.DATABASE_URL;

const { pingModelByKind } = await import("../src/routes/models/test/ping.js");
const {
  getKindTimeoutMs, PROBE_CHAT_MAX_TOKENS, PROBE_CHAT_RETRY_MAX_TOKENS, PROBE_CHAT_PROMPT,
  PROBE_CHAT_RETRY_PROMPT, PROBE_ATTR_HEADERS, resolveProbeTimeoutMs, pickProbeVoice,
} = await import("../src/lib/models/kindProbes.js");
const {
  saveModelTestResult, getModelTestResults, getLeanModelTestResults, clearModelTestResults,
} = await import("../src/lib/models/modelTestRepo.js");
const { classifyTestError, createTestJob, isRetriableCode } = await import("../src/lib/models/testBatch.js");
const { makeKv } = await import("../src/lib/db/helpers/kvStore.js");

const legacyStore = makeKv("modelTestResults");

// better-sqlite3's adapter closes the database on "beforeExit"; hold a ref'd
// handle so the suite's unref'd timers cannot drain the loop mid-test.
const keepAlive = setInterval(() => {}, 60_000);

const realFetch = globalThis.fetch;
let fetchHandler = null;

globalThis.fetch = async (url, init) => {
  if (!fetchHandler) throw new Error(`unexpected fetch: ${url}`);
  return fetchHandler(String(url), init);
};

after(() => {
  globalThis.fetch = realFetch;
  clearInterval(keepAlive);
  try {
    fs.rmSync(dataDir, { recursive: true, force: true });
  } catch {
    // SQLite may still hold the file on Windows; the OS cleans the temp dir.
  }
});

function jsonResponse(body, status = 200) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });
}

function captureFetch(handler) {
  const calls = [];
  fetchHandler = (url, init) => {
    calls.push({ url, init });
    return handler(url, init);
  };
  return calls;
}

function onceDone(job) {
  return new Promise((resolve) => job.emitter.once("done", resolve));
}

describe("kind probe registry", () => {
  it("resolves per-kind default timeouts and clamps explicit values", () => {
    assert.equal(getKindTimeoutMs("llm"), 15000);
    assert.equal(getKindTimeoutMs("chat"), 15000); // alias of llm
    assert.equal(getKindTimeoutMs("image"), 15000);
    assert.equal(getKindTimeoutMs("embedding"), 15000);
    assert.equal(getKindTimeoutMs("tts"), 30000);
    assert.equal(getKindTimeoutMs("stt"), 30000);
    assert.equal(getKindTimeoutMs("search"), 20000);
    assert.equal(getKindTimeoutMs("webSearch"), 20000); // alias of search
    assert.equal(getKindTimeoutMs("video"), 120000);
    assert.equal(getKindTimeoutMs("nonsense"), 15000);

    assert.equal(resolveProbeTimeoutMs("video", 100), 5000);
    assert.equal(resolveProbeTimeoutMs("llm", 999999), 120000);
    assert.equal(resolveProbeTimeoutMs("video"), 120000);
    assert.equal(resolveProbeTimeoutMs("stt", 20000), 20000);
  });
});

describe("pingModelByKind probes", () => {
  it("passes llm on non-empty choices and posts the cheap chat payload", async () => {
    const calls = captureFetch(() => jsonResponse({ choices: [{ message: { content: "hi" } }] }));
    const result = await pingModelByKind("openai/gpt-x", "llm", "http://127.0.0.1:9", 5000);

    assert.equal(result.ok, true);
    assert.equal(result.status, 200);
    assert.equal(calls.length, 1);
    assert.match(calls[0].url, /\/api\/v1\/chat\/completions$/);
    const body = JSON.parse(calls[0].init.body);
    assert.equal(body.model, "openai/gpt-x");
    assert.equal(body.max_tokens, PROBE_CHAT_MAX_TOKENS);
    assert.equal(PROBE_CHAT_MAX_TOKENS, 32, "reasoning models need headroom beyond 16 tokens");
    assert.equal(body.messages[0].content, PROBE_CHAT_PROMPT);
    assert.equal(body.temperature, 0);
    assert.equal(body.stream, false);
  });

  it("softens the prompt on a retry attempt", async () => {
    const calls = captureFetch(() => jsonResponse({ choices: [{ message: { content: "ok" } }] }));
    const result = await pingModelByKind("openai/gpt-x", "llm", "http://127.0.0.1:9", 5000, 1);
    assert.equal(result.ok, true);
    assert.equal(result.attempt, 1);
    const body = JSON.parse(calls[0].init.body);
    assert.equal(body.messages[0].content, PROBE_CHAT_RETRY_PROMPT);
    assert.equal(body.max_tokens, PROBE_CHAT_RETRY_MAX_TOKENS);
    assert.equal(PROBE_CHAT_RETRY_MAX_TOKENS, 256);
  });

  it("reads attribution headers from the gateway response", async () => {
    captureFetch(() => new Response(JSON.stringify({ choices: [{ message: { content: "ok" } }] }), {
      status: 200,
      headers: {
        "content-type": "application/json",
        [PROBE_ATTR_HEADERS.connectionId]: "conn-1",
        [PROBE_ATTR_HEADERS.connectionName]: "Main account",
        [PROBE_ATTR_HEADERS.upstreamModel]: "openai/gpt-x-2025",
      },
    }));
    const result = await pingModelByKind("openai/gpt-x", "llm", "http://127.0.0.1:9", 5000);
    assert.equal(result.ok, true);
    assert.equal(result.connectionId, "conn-1");
    assert.equal(result.connectionName, "Main account");
    assert.equal(result.upstreamModel, "openai/gpt-x-2025");
  });

  it("fails llm on a body with no choices (no false pass)", async () => {
    captureFetch(() => jsonResponse({ ok: true }));
    const result = await pingModelByKind("openai/gpt-x", "llm", "http://127.0.0.1:9", 5000);
    assert.equal(result.ok, false);
    assert.match(result.error, /no completion choices/);
  });

  it("tests image generation and rejects an empty data array", async () => {
    captureFetch(() => jsonResponse({ data: [{ url: "https://example.test/x.png" }] }));
    let result = await pingModelByKind("openai/dall-e", "image", "http://127.0.0.1:9", 5000);
    assert.equal(result.ok, true);

    fetchHandler = () => jsonResponse({ data: [] });
    result = await pingModelByKind("openai/dall-e", "image", "http://127.0.0.1:9", 5000);
    assert.equal(result.ok, false);
    assert.match(result.error, /no image URL or base64 data/);
  });

  it("passes an empty choices array as a failure but accepts a length finish", async () => {
    fetchHandler = () => jsonResponse({ choices: [] });
    let result = await pingModelByKind("openai/gpt-x", "llm", "http://127.0.0.1:9", 5000);
    assert.equal(result.ok, false, "200 without choices is not a pass");

    fetchHandler = () => jsonResponse({ choices: [{ message: { content: "" }, finish_reason: "length" }] });
    result = await pingModelByKind("openai/gpt-x", "llm", "http://127.0.0.1:9", 5000);
    assert.equal(result.ok, true);
    assert.match(result.verdictNote, /finish_reason: length/);
  });

  it("accepts reasoning_content and sends reasoning_effort only when declared", async () => {
    let body = { choices: [{ message: { content: "", reasoning_content: "thinking..." } }] };
    const calls = captureFetch(() => jsonResponse(body));
    let result = await pingModelByKind("openai/o3", "llm", "http://127.0.0.1:9", 5000, 0, { reasoningDeclared: true });
    assert.equal(result.ok, true);
    assert.match(result.verdictNote, /reasoning/);
    assert.equal(JSON.parse(calls[0].init.body).reasoning_effort, "low");

    body = { choices: [{ message: { content: "ok" } }] };
    await pingModelByKind("openai/gpt-x", "llm", "http://127.0.0.1:9", 5000);
    assert.equal(JSON.parse(calls[1].init.body).reasoning_effort, undefined);
  });

  it("falls back to max_completion_tokens without temperature on 400 parameter mismatch", async () => {
    let callCount = 0;
    const bodies = [];
    captureFetch((_url, init) => {
      callCount += 1;
      bodies.push(JSON.parse(init.body));
      if (callCount === 1) {
        return jsonResponse({ error: { message: "Unsupported value: 'temperature' does not support 0 with this model" } }, 400);
      }
      return jsonResponse({ choices: [{ message: { content: "ok" } }] });
    });

    const result = await pingModelByKind("openai/o4-mini", "llm", "http://127.0.0.1:9", 5000);
    assert.equal(result.ok, true);
    assert.equal(result.requestVariant, 1);
    assert.equal(bodies.length, 2);
    assert.equal(bodies[0].temperature, 0);
    assert.equal(bodies[0].max_tokens, PROBE_CHAT_MAX_TOKENS);
    assert.equal(bodies[1].temperature, undefined);
    assert.equal(bodies[1].max_tokens, undefined);
    assert.equal(bodies[1].max_completion_tokens, PROBE_CHAT_MAX_TOKENS);
  });

  it("tests embedding and requires an embedding array", async () => {
    captureFetch(() => jsonResponse({ data: [{ embedding: [0.1, 0.2] }] }));
    let result = await pingModelByKind("openai/text-embedding-3-small", "embedding", "http://127.0.0.1:9", 5000);
    assert.equal(result.ok, true);

    fetchHandler = () => jsonResponse({ data: [{ embedding: "nope" }] });
    result = await pingModelByKind("openai/text-embedding-3-small", "embedding", "http://127.0.0.1:9", 5000);
    assert.equal(result.ok, false);
    assert.match(result.error, /no embedding data/);
  });

  it("tests tts and requires non-empty audio bytes", async () => {
    captureFetch(() => new Response(new Uint8Array([1, 2, 3]), { status: 200 }));
    let result = await pingModelByKind("openai/tts-1", "tts", "http://127.0.0.1:9", 5000);
    assert.equal(result.ok, true);

    fetchHandler = () => new Response(new Uint8Array(0), { status: 200 });
    result = await pingModelByKind("openai/tts-1", "tts", "http://127.0.0.1:9", 5000);
    assert.equal(result.ok, false);
    assert.match(result.error, /no audio data/);
  });

  it("treats an empty transcription as a pass and sends multipart", async () => {
    let postedForm = null;
    let postedHeaders = null;
    captureFetch((url, init) => {
      postedForm = init.body;
      postedHeaders = init.headers;
      return jsonResponse({ text: "" });
    });

    const result = await pingModelByKind("openai/whisper-1", "stt", "http://127.0.0.1:9", 5000);
    assert.equal(result.ok, true);
    assert.ok(postedForm instanceof FormData);
    assert.equal(postedForm.get("model"), "openai/whisper-1");
    assert.ok(postedForm.get("file"));
    assert.equal(
      Object.keys(postedHeaders).some((key) => key.toLowerCase() === "content-type"),
      false,
      "multipart requests must not set a JSON content-type",
    );
  });

  it("tests video with a job handle and does not poll", async () => {
    const calls = captureFetch(() => jsonResponse({ id: "job-123", status: "queued" }));
    const result = await pingModelByKind("openai/sora", "video", "http://127.0.0.1:9", 5000);

    assert.equal(result.ok, true);
    assert.equal(calls.length, 1, "a video probe must not poll for completion");
    assert.match(calls[0].url, /\/api\/v1\/video\/generations$/);
    const body = JSON.parse(calls[0].init.body);
    assert.equal(body.prompt, "a red dot");
    assert.equal(body.size, "512x512");
    assert.equal(body.duration, undefined, "duration is sent only when the provider declares it");
  });

  it("fails video without a job id, url or status", async () => {
    captureFetch(() => jsonResponse({}));
    const result = await pingModelByKind("openai/sora", "video", "http://127.0.0.1:9", 5000);
    assert.equal(result.ok, false);
    assert.match(result.error, /no video job/);
  });

  it("tests search with the provider alias and accepts an empty results array", async () => {
    const calls = captureFetch(() => jsonResponse({ results: [] }));
    const result = await pingModelByKind("searxng/search", "search", "http://127.0.0.1:9", 5000);

    assert.equal(result.ok, true);
    assert.match(calls[0].url, /\/api\/v1\/search$/);
    const body = JSON.parse(calls[0].init.body);
    assert.equal(body.model, "searxng");
    assert.equal(body.query, "test");
    assert.equal(body.max_results, 3);
  });

  it("fails search without a results array", async () => {
    captureFetch(() => jsonResponse({ data: [] }));
    const result = await pingModelByKind("searxng/search", "search", "http://127.0.0.1:9", 5000);
    assert.equal(result.ok, false);
    assert.match(result.error, /no search results/);
  });

  it("surfaces HTTP errors with status and detail", async () => {
    captureFetch(() => jsonResponse({ error: { message: "invalid api key" } }, 401));
    const result = await pingModelByKind("openai/gpt-x", "llm", "http://127.0.0.1:9", 5000);
    assert.equal(result.ok, false);
    assert.equal(result.status, 401);
    assert.match(result.error, /HTTP 401/);
    assert.match(result.error, /invalid api key/);
  });

  it("returns a failed result instead of throwing on network errors", async () => {
    captureFetch(() => { throw new Error("fetch failed"); });
    const result = await pingModelByKind("openai/gpt-x", "llm", "http://127.0.0.1:9", 5000);
    assert.equal(result.ok, false);
    assert.match(result.error, /fetch failed/);
  });

  it("reports unknown kinds without making a request", async () => {
    let called = false;
    fetchHandler = () => { called = true; return jsonResponse({}); };
    const result = await pingModelByKind("openai/gpt-x", "hologram", "http://127.0.0.1:9", 5000);
    assert.equal(result.ok, false);
    assert.equal(result.errorCode, "not_applicable");
    assert.match(result.error, /probe unsupported/);
    assert.equal(called, false);
  });
});

describe("not_applicable batch outcome", () => {
  it("never retries and never counts a kind refusal as failed", async () => {
    let calls = 0;
    const job = await createTestJob({
      models: [{ model: "prov/model", kind: "tts" }],
      concurrency: 1,
      pingFn: async () => {
        calls += 1;
        return { ok: false, latencyMs: 1, status: 400, error: "Provider does not support TTS" };
      },
      persistFn: async () => {},
    });

    const snapshot = await onceDone(job);
    assert.equal(calls, 1, "not_applicable must not be retried");
    assert.equal(snapshot.status, "done");
    assert.equal(snapshot.summary.notApplicable, 1);
    assert.equal(snapshot.summary.failed, 0);
    assert.equal(snapshot.results[0].status, "not_applicable");
    assert.equal(snapshot.report.notApplicableCount, 1);
  });
});

describe("error classification", () => {
  it("treats missing provider credentials as not_configured, not a model failure", () => {
    assert.equal(classifyTestError({ status: 404, error: "HTTP 404: No active credentials for provider: openai" }), "not_configured");
    assert.equal(classifyTestError({ status: null, error: "No credentials for provider: x" }), "not_configured");
    assert.equal(classifyTestError({ status: null, error: "Provider is not configured" }), "not_configured");
  });

  it("marks a 404 that names the model as deprecated, not a generic failure", () => {
    assert.equal(classifyTestError({ status: 404, error: 'HTTP 404: The model "gpt-x" does not exist' }), "deprecated");
    assert.equal(classifyTestError({ status: 404, error: "HTTP 404: model not found" }), "deprecated");
    assert.equal(classifyTestError({ status: 404, error: "HTTP 404: no such route" }), "not_found");
  });

  it("retries transient/ambiguous verdicts only", () => {
    for (const code of ["timeout", "network", "provider", "unknown"]) {
      assert.equal(isRetriableCode(code), true, `${code} should retry`);
    }
    for (const code of ["auth", "billing", "probe_mismatch", "rate_limited", "not_found", "deprecated", "not_applicable", "not_configured"]) {
      assert.equal(isRetriableCode(code), false, `${code} must not retry`);
    }
  });
});

describe("batch retry and attribution", () => {
  it("retries an ambiguous failure once with the attempt index, then records attribution", async () => {
    const attempts = [];
    const persisted = [];
    let calls = 0;
    const job = await createTestJob({
      models: [{ model: "prov/model", kind: "llm" }],
      concurrency: 1,
      pingFn: async (model, kind, ms, attempt) => {
        attempts.push(attempt);
        calls += 1;
        if (calls === 1) return { ok: false, latencyMs: 12, status: 502, error: "HTTP 502: bad gateway" };
        return {
          ok: true,
          latencyMs: 8,
          status: 200,
          connectionId: "conn-9",
          connectionName: "Work key",
          upstreamModel: "prov/upstream-model",
        };
      },
      persistFn: async (model, result) => { persisted.push(result); },
    });

    const snapshot = await onceDone(job);
    assert.deepEqual(attempts, [0, 1], "one retry, attempt index forwarded");
    assert.equal(snapshot.summary.passed, 1);
    assert.equal(snapshot.summary.failed, 0);
    const record = snapshot.results[0];
    assert.equal(record.status, "passed");
    assert.equal(record.attemptCount, 2);
    assert.equal(record.connectionId, "conn-9");
    assert.equal(record.connectionName, "Work key");
    assert.equal(record.upstreamModel, "prov/upstream-model");
    assert.equal(record.providerAlias, "prov");
    assert.equal(persisted[0].connectionName, "Work key");
  });

  it("does not retry auth or quota failures", async () => {
    let calls = 0;
    const job = await createTestJob({
      // Different providers so the auth dead-provider short-circuit (which is
      // the correct behavior) cannot hide the quota retry assertion.
      models: [{ model: "prov/a", kind: "llm" }, { model: "quotaprov/b", kind: "llm" }],
      concurrency: 1,
      pingFn: async (model) => {
        calls += 1;
        return model.endsWith("/a")
          ? { ok: false, latencyMs: 5, status: 401, error: "HTTP 401: invalid api key" }
          : { ok: false, latencyMs: 5, status: 429, error: "HTTP 429: rate limit" };
      },
      persistFn: async () => {},
    });

    const snapshot = await onceDone(job);
    assert.equal(calls, 2, "auth and quota failures are final on the first attempt");
    assert.equal(snapshot.summary.failed, 2);
    assert.deepEqual(snapshot.results.map((r) => r.errorCode).sort(), ["auth", "rate_limited"]);
  });

  it("classifies no-credentials as not_configured and never counts it as failed", async () => {
    const job = await createTestJob({
      models: [{ model: "prov/noauth", kind: "llm" }],
      concurrency: 1,
      pingFn: async () => ({
        ok: false,
        latencyMs: 2,
        status: 404,
        error: "HTTP 404: No active credentials for provider: prov",
      }),
      persistFn: async () => {},
    });

    const snapshot = await onceDone(job);
    assert.equal(snapshot.results[0].status, "not_configured");
    assert.equal(snapshot.summary.notConfigured, 1);
    assert.equal(snapshot.summary.failed, 0, "a missing connection is not a model failure");
    assert.equal(snapshot.report.notConfiguredCount, 1);
    assert.deepEqual(snapshot.report.failedModels, []);
  });

  it("reports deprecated models separately and as failures", async () => {
    const job = await createTestJob({
      models: [{ model: "prov/old", kind: "llm" }],
      concurrency: 1,
      pingFn: async () => ({ ok: false, latencyMs: 3, status: 404, error: 'HTTP 404: model "prov/old" not found' }),
      persistFn: async () => {},
    });

    const snapshot = await onceDone(job);
    assert.equal(snapshot.results[0].status, "deprecated");
    assert.equal(snapshot.summary.deprecated, 1);
    assert.equal(snapshot.summary.failed, 1);
    assert.equal(snapshot.report.deprecatedCount, 1);
    assert.deepEqual(snapshot.report.deprecatedModels, ["prov/old"]);
    assert.deepEqual(snapshot.report.failedModels, ["prov/old"]);
  });
});

describe("per-kind test result persistence", () => {
  it("stores separate rows per kind and merges a bare row (llm wins)", async () => {
    await saveModelTestResult("prov/m", { kind: "stt", status: "passed", latencyMs: 5 });
    await saveModelTestResult("prov/m", { kind: "llm", status: "failed", errorCode: "provider" });

    const results = await getModelTestResults("prov");
    assert.equal(results["prov/m::stt"].status, "passed");
    assert.equal(results["prov/m::llm"].status, "failed");
    assert.equal(results["prov/m"].status, "failed", "the llm result wins the merged bare row");
  });

  it("persists attribution fields alongside the verdict", async () => {
    await saveModelTestResult("prov/attributed", {
      kind: "llm",
      status: "failed",
      errorCode: "provider",
      errorMessage: "HTTP 502: bad gateway",
      statusCode: 502,
      connectionId: "conn-7",
      connectionName: "Backup key",
      upstreamModel: "prov/attributed-v2",
      attemptCount: 2,
    });
    const results = await getModelTestResults("prov");
    const row = results["prov/attributed::llm"];
    assert.equal(row.connectionId, "conn-7");
    assert.equal(row.connectionName, "Backup key");
    assert.equal(row.upstreamModel, "prov/attributed-v2");
    assert.equal(row.providerAlias, "prov");
    assert.equal(row.attemptCount, 2);
    assert.equal(row.statusCode, 502);
  });

  it("normalizes the chat alias onto the llm key", async () => {
    await saveModelTestResult("prov/alias", { kind: "chat", status: "passed" });
    const results = await getModelTestResults("prov");
    assert.equal(results["prov/alias::llm"].status, "passed");
  });

  it("reads a legacy bare row as an llm result and lets a new row win", async () => {
    await legacyStore.set("prov/legacy", {
      status: "passed",
      latencyMs: 3,
      testedAt: "2025-01-01T00:00:00.000Z",
    });

    let results = await getModelTestResults("prov");
    assert.equal(results["prov/legacy"].status, "passed");

    await saveModelTestResult("prov/legacy", { kind: "llm", status: "failed" });
    results = await getModelTestResults("prov");
    assert.equal(results["prov/legacy"].status, "failed");
  });

  it("returns lean deduplicated results without metadataSources", async () => {
    await saveModelTestResult("prov/lean", {
      kind: "llm",
      status: "passed",
      latencyMs: 12,
      metadataSources: { kind: { source: "probe" } },
    });
    const lean = await getLeanModelTestResults();
    assert.ok(lean["prov/lean"], "bare key is present");
    assert.equal(lean["prov/lean::llm"], undefined, "no duplicate ::llm key in lean bootstrap map");
    assert.equal(lean["prov/lean"].status, "passed");
    assert.equal(lean["prov/lean"].metadataSources, undefined);
  });

  it("clears legacy and per-kind rows for a provider", async () => {
    await clearModelTestResults("prov");
    const results = await getModelTestResults("prov");
    assert.deepEqual(Object.keys(results), []);
  });
});
