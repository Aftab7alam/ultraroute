import test from "node:test";
import assert from "node:assert/strict";

import {
  getComboTargetHealth,
  getRotatedModels,
  handleComboChat,
  orderComboModels,
  resetComboRotation,
  resetComboRuntime,
} from "../open-sse/services/combo.js";
import {
  normalizeComboStrategy,
  validateComboFields,
  validateComboGraph,
} from "../src/lib/models/comboValidation.js";

const quietLog = { info() {}, warn() {} };

test("combo strategies order by priority, test latency, and price", () => {
  const targets = ["a/model", "b/model", "c/model"];
  assert.deepEqual(orderComboModels(targets, "priority"), targets);
  assert.deepEqual(orderComboModels(targets, "fastest", {
    testResults: {
      "a/model": { status: "passed", latencyMs: 90 },
      "b/model": { status: "passed", latencyMs: 20 },
      "c/model": { status: "passed", latencyMs: 50 },
    },
  }), ["b/model", "c/model", "a/model"]);
  assert.deepEqual(orderComboModels(targets, "free-first", {
    pricing: { a: { model: { input: 1, output: 1 } }, b: { model: { input: 0, output: 0 } } },
  }), ["b/model", "a/model", "c/model"]);
  const statuses = {
    "a/model": { status: "failed" },
    "b/model": { status: "passed", latencyMs: 20 },
    "c/model": { status: "passed", latencyMs: 50 },
  };
  assert.deepEqual(orderComboModels(targets, "fill-first", { testResults: statuses }), ["b/model", "c/model", "a/model"]);
  assert.deepEqual(orderComboModels(targets, "lkgp", { testResults: statuses }), ["b/model", "c/model", "a/model"]);
  assert.deepEqual(orderComboModels(targets, "random", { random: () => 0 }), ["b/model", "c/model", "a/model"]);
  assert.equal(normalizeComboStrategy("round-robin"), "round-robin");
});

test("least-used strategy prioritizes a target with fewer prior attempts", async () => {
  resetComboRuntime();
  await handleComboChat({
    body: {},
    models: ["a/model"],
    handleSingleModel: async () => new Response("ok", { status: 200 }),
    log: quietLog,
    comboName: "usage-test",
    comboStrategy: "priority",
  });
  const targets = ["a/model", "b/model"];
  assert.deepEqual(orderComboModels(targets, "least-used", { comboName: "usage-test" }), ["b/model", "a/model"]);
  assert.deepEqual(orderComboModels(targets, "least-used", { comboName: "other-combo" }), targets);
  assert.deepEqual(orderComboModels(targets, "lkgp", { comboName: "usage-test" }), ["a/model", "b/model"]);
  resetComboRuntime();
});

test("round robin rotates after the configured step count", () => {
  resetComboRotation();
  const models = ["a/model", "b/model"];
  assert.deepEqual(getRotatedModels(models, "step-test", "round-robin", 2), models);
  assert.deepEqual(getRotatedModels(models, "step-test", "round-robin", 2), models);
  assert.deepEqual(getRotatedModels(models, "step-test", "round-robin", 2), ["b/model", "a/model"]);
  resetComboRotation();
});

test("combo target cooldown skips retries and successful responses identify the winner", async () => {
  resetComboRuntime();
  const attempts = [];
  const handler = async (_body, model) => {
    attempts.push(model);
    if (model === "a/model") return new Response("busy", { status: 503 });
    return new Response("ok", { status: 200 });
  };
  const first = await handleComboChat({
    body: {},
    models: ["a/model", "b/model"],
    handleSingleModel: handler,
    log: quietLog,
    comboName: "test-combo",
    comboStrategy: "priority",
  });
  assert.equal(first.status, 200);
  assert.equal(first.headers.get("X-Routed-Model"), "b/model");
  assert.equal(first.headers.get("X-Combo-Target"), "test-combo");

  attempts.length = 0;
  const second = await handleComboChat({
    body: {},
    models: ["a/model", "b/model"],
    handleSingleModel: handler,
    log: quietLog,
    comboName: "test-combo",
    comboStrategy: "priority",
  });
  assert.equal(second.status, 200);
  assert.deepEqual(attempts, ["b/model"]);
  const cooldown = getComboTargetHealth([{ name: "test-combo", models: ["a/model"] }]).targets["a/model"];
  assert.equal(cooldown.status, "cooldown");
  assert.ok(cooldown.cooldownMs > 0 && cooldown.cooldownMs <= 30_000);
  resetComboRuntime();
});

test("combo field and graph validation reject invalid, circular, and disabled nested targets", () => {
  assert.equal(validateComboFields({ models: ["a/model"], strategy: "round-robin", stepCount: 2 }), null);
  assert.match(validateComboFields({ models: ["a/model"], strategy: "unsupported" }), /Strategy/);
  assert.match(validateComboFields({ models: ["a/model", 1] }), /array of non-empty strings/);
  assert.equal(normalizeComboStrategy("fallback"), "priority");
  assert.match(validateComboGraph({
    combos: [{ id: "a", name: "alpha", models: ["beta"] }, { id: "b", name: "beta", models: ["alpha"] }],
    proposed: { id: "a", name: "alpha", models: ["beta"] },
  }), /cycle/i);
  assert.match(validateComboGraph({
    combos: [{ id: "nested", name: "nested", models: ["private/model"] }],
    proposed: { name: "outer", models: ["nested"] },
    disabled: { private: ["model"] },
  }), /disabled/i);
  assert.match(validateComboGraph({
    proposed: { name: "blocked", models: ["provider/model"] },
    blocked: { provider: ["model"] },
  }), /blocked/i);
});

test("combo target health merges persisted model-test status and latency", () => {
  assert.deepEqual(
    getComboTargetHealth([{ name: "health", models: ["provider/ok", "provider/new", "provider/bad"] }], {
      "provider/ok": { status: "passed", latencyMs: 42 },
      "provider/bad": { status: "failed", latencyMs: 80 },
    }),
    {
      targets: {
        "provider/ok": { status: "working", latencyMs: 42, cooldownMs: 0 },
        "provider/new": { status: "untested", latencyMs: null, cooldownMs: 0 },
        "provider/bad": { status: "error", latencyMs: 80, cooldownMs: 0 },
      },
    }
  );
});
