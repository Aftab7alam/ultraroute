import { describe, it } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { KIND_PROBES } from "../src/lib/models/kindProbes.js";
import { resolveModelKindInfo } from "../src/lib/models/modelKind.js";
import {
  expandComboTargets,
  runComboTest,
  removeComboTargets,
  classifyComboTargetOutcome,
} from "../src/lib/models/comboTest.js";
import { handleComboChat, resetComboRuntime, resetComboRotation } from "../open-sse/services/combo.js";
import { USAGE_SUPPORTED_PROVIDERS as BACKEND_USAGE } from "../src/shared/constants/providers.js";
import { USAGE_SUPPORTED_PROVIDERS as FRONTEND_USAGE } from "../../frontend/src/shared/constants/providers.js";

describe("model kind provenance", () => {
  it("reports declared, provider-config, service-kind, inferred, and unknown honestly", () => {
    const declared = resolveModelKindInfo({ modelId: "custom", model: { type: "image" } });
    assert.deepEqual(declared, { kind: "image", source: "declared", verified: true, isFallback: false });

    const config = resolveModelKindInfo({ modelId: "v1", provider: { ttsConfig: { models: ["v1"] } } });
    assert.deepEqual(config, { kind: "tts", source: "provider-config", verified: true, isFallback: false });

    const singleService = resolveModelKindInfo({ modelId: "x", provider: { serviceKinds: ["video"] } });
    assert.deepEqual(singleService, { kind: "video", source: "provider-service-kind", verified: true, isFallback: false });

    const inferred = resolveModelKindInfo({ modelId: "flux-1.1-pro" });
    assert.deepEqual(inferred, { kind: "image", source: "inferred", verified: false, isFallback: false });

    const unknown = resolveModelKindInfo({ modelId: "totally-mystery-model-xyz" });
    assert.deepEqual(unknown, { kind: "chat", source: "unknown", verified: false, isFallback: true });
  });
});

describe("hardened kind probe validators", () => {
  it("image probe rejects empty 200, async job ids, chat responses, and HTML", () => {
    assert.equal(KIND_PROBES.image.validate({ parsed: {} }).ok, false);
    assert.equal(KIND_PROBES.image.validate({ parsed: { id: "job_123", status: "pending" } }).ok, false);
    assert.match(KIND_PROBES.image.validate({ parsed: { id: "job_123" } }).error, /async job id/i);
    assert.equal(KIND_PROBES.image.validate({ parsed: { choices: [{ message: { content: "hi" } }] } }).ok, false);
    assert.equal(KIND_PROBES.image.validate({ parsed: null, rawText: "<html>err</html>", contentType: "text/html" }).ok, false);
    assert.equal(KIND_PROBES.image.validate({ parsed: { data: [{ url: "https://example.com/a.png" }] } }).ok, true);
    assert.equal(KIND_PROBES.image.validate({ parsed: { data: [{ b64_json: "AAAA" }] } }).ok, true);
  });

  it("video probe rejects failed status, errors, and HTML while accepting valid handles", () => {
    assert.equal(KIND_PROBES.video.validate({ parsed: { id: "v1", status: "failed" } }).ok, false);
    assert.equal(KIND_PROBES.video.validate({ parsed: { error: { message: "bad" } } }).ok, false);
    assert.equal(KIND_PROBES.video.validate({ parsed: {} }).ok, false);
    assert.equal(KIND_PROBES.video.validate({ parsed: { id: "v1", status: "queued" } }).ok, true);
    assert.equal(KIND_PROBES.video.validate({ parsed: { url: "https://example.com/v.mp4" } }).ok, true);
  });

  it("tts probe rejects JSON error messages and plain text while accepting real audio or audio URL", () => {
    assert.equal(KIND_PROBES.tts.validate({ bytes: 42, parsed: { message: "invalid model" }, contentType: "application/json" }).ok, false);
    assert.equal(KIND_PROBES.tts.validate({ bytes: 2, parsed: {}, contentType: "application/json" }).ok, false);
    assert.equal(KIND_PROBES.tts.validate({ bytes: 0, parsed: null, contentType: "audio/mpeg" }).ok, false);
    assert.equal(KIND_PROBES.tts.validate({ bytes: 12, parsed: null, rawText: "not audio", contentType: "text/plain" }).ok, false);
    assert.equal(KIND_PROBES.tts.validate({ bytes: 120, parsed: null, contentType: "audio/mpeg" }).ok, true);
    assert.equal(KIND_PROBES.tts.validate({ bytes: 40, parsed: { audio_url: "https://example.com/a.mp3" }, contentType: "application/json" }).ok, true);
  });

  it("stt probe requires transcript shape and accepts empty text for tone audio", () => {
    assert.equal(KIND_PROBES.stt.validate({ parsed: {}, contentType: "application/json" }).ok, false);
    assert.equal(KIND_PROBES.stt.validate({ parsed: { error: "bad audio" }, contentType: "application/json" }).ok, false);
    assert.equal(KIND_PROBES.stt.validate({ parsed: null, rawText: "<!doctype html>", contentType: "text/html" }).ok, false);
    assert.equal(KIND_PROBES.stt.validate({ parsed: { text: "" }, contentType: "application/json" }).ok, true);
    assert.equal(KIND_PROBES.stt.validate({ parsed: { text: "hello" }, contentType: "application/json" }).ok, true);
  });

  it("embedding probe rejects empty vectors and search probe rejects HTML/errors", () => {
    assert.equal(KIND_PROBES.embedding.validate({ parsed: { data: [{ embedding: [] }] } }).ok, false);
    assert.equal(KIND_PROBES.embedding.validate({ parsed: { data: [{ embedding: [0.1, 0.2] }] } }).ok, true);
    assert.equal(KIND_PROBES.search.validate({ parsed: { error: "boom" } }).ok, false);
    assert.equal(KIND_PROBES.search.validate({ parsed: { results: [] } }).ok, true);
    assert.equal(KIND_PROBES.search.validate({ parsed: { answer: "42" } }).ok, true);
  });
});

describe("combo routing strategy bugfix", () => {
  it("iterates orderedModels instead of raw readyModels", async () => {
    resetComboRuntime();
    resetComboRotation();
    const seen = [];
    const log = { info() {}, warn() {} };
    const res = await handleComboChat({
      body: { messages: [] },
      models: ["p/slow", "p/fast"],
      comboName: "speed-test",
      comboStrategy: "fastest",
      routingData: {
        testResults: {
          "p/slow": { status: "working", latencyMs: 900 },
          "p/fast": { status: "working", latencyMs: 50 },
        },
        pricing: {},
      },
      log,
      handleSingleModel: async (_body, model) => {
        seen.push(model);
        return new Response(JSON.stringify({ ok: true }), { status: 200 });
      },
    });
    assert.equal(res.status, 200);
    assert.deepEqual(seen, ["p/fast"]);
  });
});

describe("combo testing and safe target removal", () => {
  it("probes every target directly without fallback masking and reuses duplicate probes", async () => {
    const combo = {
      id: "c1",
      name: "main",
      models: ["p/ok-1", "p/dead-model", "p/ok-1"],
      strategy: "priority",
      updatedAt: "2026-01-01T00:00:00.000Z",
    };
    const calls = [];
    let saved = null;

    const record = await runComboTest(combo.id, {}, {
      getComboById: async () => combo,
      getCombos: async () => [combo],
      saveResult: async (_id, data) => { saved = data; },
      pingModelByKind: async (model) => {
        calls.push(model);
        if (model === "p/dead-model") {
          return { ok: false, status: 404, error: "model not found Bearer sk-secret1234567890", latencyMs: 12 };
        }
        return { ok: true, status: 200, latencyMs: 25, connectionName: "acct-1" };
      },
    });

    assert.equal(calls.filter((m) => m === "p/ok-1").length, 1);
    assert.equal(calls.filter((m) => m === "p/dead-model").length, 1);
    assert.equal(record.summary.total, 3);
    assert.equal(record.summary.working, 2);
    assert.equal(record.summary.failed, 1);
    assert.equal(record.results[2].reusedProbe, true);
    assert.equal(record.results[1].eligibleForAutoSelect, true);
    assert.doesNotMatch(record.results[1].error, /sk-secret/);
    assert.ok(saved);
  });

  it("requires explicit paid confirmation before probing image/video targets", async () => {
    const combo = {
      id: "c-media",
      name: "media",
      models: ["p/flux-1.1-pro"],
      strategy: "priority",
      updatedAt: "2026-01-01T00:00:00.000Z",
    };
    let pingCount = 0;
    const gate = await runComboTest(combo.id, { confirmPaidProbes: false }, {
      getComboById: async () => combo,
      getCombos: async () => [combo],
      pingModelByKind: async () => { pingCount += 1; return { ok: true }; },
      saveResult: async () => {},
    });
    assert.equal(gate.requiresPaidConfirmation, true);
    assert.deepEqual(gate.paidTargets, ["p/flux-1.1-pro"]);
    assert.equal(pingCount, 0);
  });

  it("never marks auth/billing/rate_limited/network/timeout/probe_mismatch/unknown as auto-selectable", () => {
    const target = { entryIndex: 0, model: "p/m", kind: "chat", isNested: false, cycleDetected: false };
    const cases = [
      { status: 401, error: "unauthorized" },
      { status: 402, error: "insufficient credits" },
      { status: 429, error: "rate limit" },
      { status: null, error: "request timed out" },
      { status: null, error: "fetch failed" },
      { status: 400, error: "unsupported parameter size" },
      { status: null, error: "weird unknown issue" },
    ];
    for (const outcome of cases) {
      const res = classifyComboTargetOutcome(target, { ok: false, ...outcome });
      assert.equal(res.eligibleForAutoSelect, false, `Should not auto-select for ${JSON.stringify(outcome)}`);
    }
  });

  it("detects nested combo cycles safely", () => {
    const a = { id: "a", name: "combo-a", models: ["combo-b"] };
    const b = { id: "b", name: "combo-b", models: ["combo-a"] };
    const expanded = expandComboTargets(a, [a, b]);
    assert.equal(expanded.length, 1);
    assert.equal(expanded[0].cycleDetected, true);
  });

  it("enforces revision check (409) and returns undoSnapshot on safe removal", async () => {
    let combo = {
      id: "c2",
      name: "fallback",
      models: ["p/a", "p/b", "p/a"],
      strategy: "round-robin",
      stepCount: 2,
      kind: null,
      updatedAt: "2026-01-01T00:00:00.000Z",
    };
    let rotationResetFor = null;
    const deps = {
      getComboById: async () => combo,
      updateCombo: async (_id, data) => {
        combo = { ...combo, ...data, updatedAt: "2026-01-01T00:01:00.000Z" };
        return combo;
      },
      resetComboRotation: (name) => { rotationResetFor = name; },
      getRawTestResult: async () => null,
      saveResult: async () => {},
    };

    await assert.rejects(
      () => removeComboTargets("c2", { expectedUpdatedAt: "stale-ts", targetIndices: [1] }, deps),
      (err) => err.statusCode === 409
    );

    const out = await removeComboTargets("c2", { expectedUpdatedAt: combo.updatedAt, targetIndices: [1] }, deps);
    assert.deepEqual(out.combo.models, ["p/a", "p/a"]);
    assert.equal(out.combo.strategy, "round-robin");
    assert.equal(out.combo.stepCount, 2);
    assert.equal(rotationResetFor, "fallback");
    assert.deepEqual(out.undoSnapshot.models, ["p/a", "p/b", "p/a"]);
    assert.equal(out.warning, null);

    const empty = await removeComboTargets("c2", { expectedUpdatedAt: out.combo.updatedAt, targetIndices: [0, 1] }, deps);
    assert.deepEqual(empty.combo.models, []);
    assert.match(empty.warning, /no models left/i);
  });
});

describe("config consistency and probe wiring", () => {
  it("keeps backend and frontend USAGE_SUPPORTED_PROVIDERS in sync", () => {
    assert.deepEqual([...BACKEND_USAGE].sort(), [...FRONTEND_USAGE].sort());
  });

  it("threads isProbe into both direct and combo chat handlers", () => {
    const src = fs.readFileSync(path.resolve("backend/src/sse/handlers/chat.js"), "utf8");
    const matches = src.match(/isProbe/g) || [];
    assert.ok(matches.length >= 8, `Expected isProbe threaded across chat.js, got ${matches.length}`);
  });

  it("aligns default port to 3000 across vite, Dockerfile, compose, and CLI", () => {
    assert.match(fs.readFileSync("frontend/vite.config.ts", "utf8"), /3000/);
    assert.match(fs.readFileSync("Dockerfile", "utf8"), /ENV PORT=3000/);
    assert.match(fs.readFileSync("docker-compose.yml", "utf8"), /PORT:-3000/);
    assert.match(fs.readFileSync("backend/bin/cli.cjs", "utf8"), /DEFAULT_PORT = Number\(process\.env\.PORT\) \|\| 3000/);
  });

  it("keeps Ultraroute brand and preserves LICENSE copyright notices", () => {
    assert.match(fs.readFileSync("metadata.json", "utf8"), /"Ultraroute"/);
    assert.match(fs.readFileSync("frontend/index.html", "utf8"), /<title>Ultraroute<\/title>/);
    const license = fs.readFileSync("LICENSE", "utf8");
    assert.match(license, /ahwanulm/);
    assert.match(license, /codestorm/);
  });
});
