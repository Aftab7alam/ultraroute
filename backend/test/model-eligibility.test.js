// Automated tests: shared model eligibility rules + test-batch pure helpers.
// Run: npm test   (node --test, no extra dependencies)
import { describe, it } from "node:test";
import assert from "node:assert/strict";

import {
  splitFullModel,
  isModelBlocked,
  isModelHidden,
  getTestStatus,
  isWorkingModel,
  matchesStatusFilter,
  classifyModelCategory as classifyFrontendCategory,
  isSelectable,
} from "../../frontend/src/shared/utils/modelEligibility.js";

import {
  classifyModelCategory as classifyBackendCategory,
  partitionComboModels,
} from "../src/lib/models/eligibility.js";

import {
  DEFAULT_CONCURRENCY,
  normalizeModels,
  clampConcurrency,
  sanitizeErrorMessage,
  classifyTestError,
} from "../src/lib/models/testBatch.js";

describe("modelEligibility", () => {
  it("splits on first slash (doubled ids keep remainder)", () => {
    assert.deepEqual(splitFullModel("nvidia/nvidia/ising-x"), { alias: "nvidia", id: "nvidia/ising-x" });
    assert.deepEqual(splitFullModel("oc/big-pickle"), { alias: "oc", id: "big-pickle" });
    assert.deepEqual(splitFullModel("bare"), { alias: "", id: "bare" });
  });

  it("matches blocks/hidden by provider id or alias", () => {
    const blocks = { nvidia: ["a/b"] };
    assert.equal(isModelBlocked("nvidia", "nvidia", "a/b", blocks), true);
    assert.equal(isModelBlocked("other", "nvidia", "a/b", blocks), true);
    assert.equal(isModelBlocked("nvidia", "nvidia", "zzz", blocks), false);
    assert.equal(isModelBlocked("nvidia", "nvidia", "a/b", {}), false);
    assert.equal(isModelHidden("oc", "oc", "m", { oc: ["m"] }), true);
  });

  it("working = passed AND visible AND enabled", () => {
    const ok = { "nvidia/a": "ok" };
    assert.equal(isWorkingModel("nvidia/a", ok, {}, {}), true);
    assert.equal(isWorkingModel("nvidia/a", ok, { nvidia: ["a"] }, {}), false);
    assert.equal(isWorkingModel("nvidia/a", ok, {}, { nvidia: ["a"] }), false);
    assert.equal(isWorkingModel("nvidia/a", { "nvidia/a": "error" }, {}, {}), false);
    assert.equal(isWorkingModel("nvidia/a", {}, {}, {}), false);
  });

  it("status filter matrix", () => {
    assert.equal(matchesStatusFilter({ testStatus: "ok", hidden: false, blocked: false }, "working"), true);
    assert.equal(matchesStatusFilter({ testStatus: "ok", hidden: true, blocked: false }, "working"), false);
    assert.equal(matchesStatusFilter({ testStatus: "error", hidden: true, blocked: true }, "error"), false);
    assert.equal(matchesStatusFilter({ testStatus: "ok", hidden: true, disabled: false }, "hidden"), true);
    assert.equal(matchesStatusFilter({ testStatus: "ok", hidden: true, disabled: true }, "hidden"), false);
    assert.equal(matchesStatusFilter({ testStatus: "ok", hidden: false, disabled: true }, "all"), false);
    assert.equal(matchesStatusFilter({ testStatus: "untested", hidden: true, blocked: true }, "disabled"), true);
    assert.equal(matchesStatusFilter({ testStatus: "untested", hidden: false, blocked: false }, "all"), true);
    assert.equal(isSelectable({ hidden: false, disabled: true, blocked: false }), false);
  });

  it("keeps backend and frontend category classifiers in sync", () => {
    const cases = [
      [{ id: "en-US-AriaNeural", type: "llm" }, { id: "google-tts", name: "Google TTS", serviceKinds: ["tts"] }, "chat"],
      [{ id: "en-US-AriaNeural" }, { id: "google-tts", name: "Google TTS", serviceKinds: ["tts"] }, "tts"],
      [{ id: "nova-3" }, { id: "deepgram", serviceKinds: ["stt", "tts"], sttConfig: { models: [{ id: "nova-3" }] } }, "stt"],
      [{ id: "whisper-large-v3" }, {}, "stt"],
      [{ id: "flux-2-pro" }, {}, "image"],
      [{ id: "bge-small-en-v1.5" }, {}, "embedding"],
      [{ id: "sora-2" }, {}, "video"],
      [{ id: "sonar-pro" }, {}, "search"],
      [{ id: "endpoint" }, { serviceKinds: ["webSearch"] }, "search"],
      [{ id: "gpt-4.1" }, {}, "chat"],
    ];
    for (const [model, provider, expected] of cases) {
      assert.equal(classifyFrontendCategory(model, provider), expected);
      assert.equal(classifyBackendCategory(model, provider), expected);
    }
  });

  it("excludes disabled and blocked models from combo execution candidates", () => {
    const { eligible, blocked } = partitionComboModels(
      ["oc/available", "oc/disabled", "oc/blocked"],
      { oc: ["blocked"] },
      { oc: ["disabled"] }
    );
    assert.deepEqual(eligible, ["oc/available"]);
    assert.deepEqual(blocked, ["oc/disabled", "oc/blocked"]);

    const providerCombo = partitionComboModels(
      ["brave"],
      {},
      { brave: ["search"] },
      (provider) => `${provider}/search`
    );
    assert.deepEqual(providerCombo.eligible, []);
    assert.deepEqual(providerCombo.blocked, ["brave"]);
  });
});

describe("testBatch helpers", () => {
  it("normalizeModels dedupes, trims, defaults kind", () => {
    const out = normalizeModels(["oc/a", "oc/a ", { model: " nvidia/b ", kind: "image" }, 42, null]);
    assert.deepEqual(out, [
      { model: "oc/a", kind: "llm" },
      { model: "nvidia/b", kind: "image" },
    ]);
  });

  it("clampConcurrency respects 1..10 bounds", () => {
    assert.equal(clampConcurrency(0), 1);
    assert.equal(clampConcurrency(4), 4);
    assert.equal(clampConcurrency(99), 10);
    assert.equal(clampConcurrency("x"), DEFAULT_CONCURRENCY);
  });

  it("sanitizeErrorMessage redacts secrets", () => {
    const msg = sanitizeErrorMessage("fail sk-abcdef123456 with Bearer tokengoeshere123");
    assert.ok(!msg.includes("sk-abcdef123456"));
    assert.ok(!msg.includes("tokengoeshere123"));
  });

  it("classifyTestError categorizes", () => {
    assert.equal(classifyTestError({ status: 401, error: "x" }), "auth");
    assert.equal(classifyTestError({ status: 429, error: "slow down" }), "rate_limited");
    assert.equal(classifyTestError({ status: 404, error: "no such model" }), "deprecated");
    assert.equal(classifyTestError({ status: 404, error: "route not found" }), "not_found");
    assert.equal(classifyTestError({ status: 404, error: "No active credentials for provider: x" }), "not_configured");
    assert.equal(classifyTestError({ status: null, error: "timed out" }), "timeout");
    assert.equal(classifyTestError({ status: 500, error: "boom" }), "provider");
  });
});
