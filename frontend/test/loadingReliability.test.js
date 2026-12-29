import test from "node:test";
import assert from "node:assert/strict";
import { register } from "node:module";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const frontendSrcDir = path.resolve(__dirname, "../src");

const aliasLoaderSource = `
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const SRC_ROOT = ${JSON.stringify(frontendSrcDir)};

function resolveWithExtension(candidate) {
  if (fs.existsSync(candidate) && fs.statSync(candidate).isFile()) return candidate;
  for (const ext of [".js", ".jsx", ".mjs", ".json"]) {
    const withExt = candidate + ext;
    if (fs.existsSync(withExt) && fs.statSync(withExt).isFile()) return withExt;
  }
  if (fs.existsSync(candidate) && fs.statSync(candidate).isDirectory()) {
    for (const indexFile of ["index.js", "index.jsx", "index.mjs"]) {
      const idx = path.join(candidate, indexFile);
      if (fs.existsSync(idx) && fs.statSync(idx).isFile()) return idx;
    }
  }
  return null;
}

export async function resolve(specifier, context, nextResolve) {
  if (specifier.startsWith("@/")) {
    const target = resolveWithExtension(path.join(SRC_ROOT, specifier.slice(2)));
    if (target) return { url: pathToFileURL(target).href, shortCircuit: true };
  }
  if ((specifier.startsWith("./") || specifier.startsWith("../")) && context.parentURL?.startsWith("file:")) {
    const parentDir = path.dirname(fileURLToPath(context.parentURL));
    if (parentDir.startsWith(SRC_ROOT)) {
      const target = resolveWithExtension(path.resolve(parentDir, specifier));
      if (target) return { url: pathToFileURL(target).href, shortCircuit: true };
    }
  }
  return nextResolve(specifier, context);
}
`;

register(`data:text/javascript,${encodeURIComponent(aliasLoaderSource)}`, pathToFileURL(__filenameFallback()));

function __filenameFallback() {
  return fileURLToPath(import.meta.url);
}

async function loadFreshCachedJson() {
  return import(`../src/shared/utils/cachedJson.js?v=${Math.random()}`);
}

async function loadBuildActiveModelCatalog() {
  const mod = await import("../src/shared/utils/activeModelCatalog.js");
  return mod.buildActiveModelCatalog;
}

test("cachedJson enforces bounded LRU cap (100 entries) and tracks fetchedAt", async () => {
  const { cachedJson, getCachedEntry } = await loadFreshCachedJson();
  const original = globalThis.fetch;
  let calls = 0;
  globalThis.fetch = async (url) => {
    calls += 1;
    return {
      ok: true,
      status: 200,
      json: async () => ({ url, calls }),
    };
  };
  try {
    for (let i = 0; i < 105; i += 1) {
      await cachedJson(`/api/models/item-${i}`);
    }
    assert.equal(getCachedEntry("/api/models/item-0"), null, "oldest entry should be evicted");
    assert.equal(getCachedEntry("/api/models/item-4"), null, "5th oldest entry should be evicted");
    const newest = getCachedEntry("/api/models/item-104");
    assert.ok(newest, "newest entry must remain cached");
    assert.equal(typeof newest.fetchedAt, "number");
    assert.ok(newest.fetchedAt > 0);
    assert.ok(getCachedEntry("/api/models/item-5"), "entry 5 should be retained at cap=100");
  } finally {
    globalThis.fetch = original;
  }
});

test("cachedJson LRU touch keeps hot entry from being evicted", async () => {
  const { cachedJson, getCachedEntry } = await loadFreshCachedJson();
  const original = globalThis.fetch;
  globalThis.fetch = async (url) => ({
    ok: true,
    status: 200,
    json: async () => ({ url }),
  });
  try {
    for (let i = 0; i < 100; i += 1) {
      await cachedJson(`/api/hot/${i}`);
    }
    // Touch key 0 so key 1 becomes oldest
    await cachedJson("/api/hot/0");
    await cachedJson("/api/hot/100");
    assert.ok(getCachedEntry("/api/hot/0"), "touched entry must remain cached");
    assert.equal(getCachedEntry("/api/hot/1"), null, "least-recently-used entry must be evicted");
  } finally {
    globalThis.fetch = original;
  }
});

test("buildActiveModelCatalog preserves >6000 models, duplicate bare IDs, and custom providerNodes", async () => {
  const buildActiveModelCatalog = await loadBuildActiveModelCatalog();
  const syncedModels = [];
  for (let i = 0; i < 6100; i += 1) {
    syncedModels.push({
      storageAlias: "openai",
      providerAlias: "openai",
      id: `bench-model-${i}`,
      fullModel: `openai/bench-model-${i}`,
      name: `Bench Model ${i}`,
      type: "llm",
    });
  }
  // Duplicate bare ID across distinct providers
  syncedModels.push({
    storageAlias: "openai",
    providerAlias: "openai",
    id: "gpt-4o",
    fullModel: "openai/gpt-4o",
    name: "GPT-4o (OpenAI)",
    type: "llm",
  });
  syncedModels.push({
    storageAlias: "openrouter",
    providerAlias: "openrouter",
    id: "gpt-4o",
    fullModel: "openrouter/gpt-4o",
    name: "GPT-4o (OpenRouter)",
    type: "llm",
  });
  // Custom node model
  const customNodeId = "openai-compatible-custom-node-1";
  syncedModels.push({
    storageAlias: customNodeId,
    providerAlias: "gw",
    id: "custom-model-x",
    fullModel: `gw/custom-model-x`,
    name: "Custom Model X",
    type: "llm",
  });

  const catalog = buildActiveModelCatalog({
    connections: [
      { id: "c1", provider: "openai", isActive: true, authType: "apikey" },
      { id: "c2", provider: "openrouter", isActive: true, authType: "apikey" },
      { id: "c3", provider: customNodeId, isActive: true, authType: "apikey" },
    ],
    providerNodes: [
      { id: customNodeId, name: "My Custom GW", prefix: "gw", type: "openai-compatible" },
    ],
    customModels: [],
    syncedModels,
    modelAliases: {},
    hiddenMap: {},
    disabledMap: {},
    blocksMap: {},
  });

  assert.ok(catalog.length > 6000, `expected >6000 entries, got ${catalog.length}`);
  const gpt4oEntries = catalog.filter((e) => e.id === "gpt-4o");
  assert.ok(gpt4oEntries.some((e) => e.fullModel === "openai/gpt-4o"));
  assert.ok(gpt4oEntries.some((e) => e.fullModel === "openrouter/gpt-4o"));

  const customEntry = catalog.find((e) => e.id === "custom-model-x");
  assert.ok(customEntry, "custom providerNode model must be present in catalog");
  assert.equal(customEntry.hasConnection, true);
  assert.ok(
    customEntry.providerName.includes("My Custom GW") || customEntry.providerAlias === "gw" || customEntry.providerKey === customNodeId,
    "custom providerNode metadata must be preserved"
  );
});

test("cachedJson surfaces HTTP 503/timeout cleanly and recovers on subsequent retry without poisoning cache", async () => {
  const { cachedJson, getCachedEntry } = await loadFreshCachedJson();
  const original = globalThis.fetch;
  let callCount = 0;
  globalThis.fetch = async (url, init) => {
    callCount += 1;
    if (callCount === 1) {
      return {
        ok: false,
        status: 503,
        json: async () => ({ error: "Database read error" }),
      };
    }
    if (callCount === 2) {
      return new Promise((_, reject) => {
        init.signal?.addEventListener("abort", () => {
          const e = new Error("Aborted");
          e.name = "AbortError";
          reject(e);
        });
      });
    }
    return {
      ok: true,
      status: 200,
      json: async () => ({ connections: [{ id: "c1" }], syncedModels: [{ id: "m1" }] }),
    };
  };
  try {
    const first = await cachedJson("/api/models/bootstrap");
    assert.equal(first.ok, false);
    assert.equal(first.status, 503);
    assert.equal(getCachedEntry("/api/models/bootstrap"), null);

    await assert.rejects(
      () => cachedJson("/api/models/bootstrap", { timeoutMs: 25 }),
      /timed out/i,
    );
    assert.equal(getCachedEntry("/api/models/bootstrap"), null);

    const third = await cachedJson("/api/models/bootstrap", { force: true, timeoutMs: 500 });
    assert.equal(third.ok, true);
    assert.equal(third.data.connections.length, 1);
    assert.equal(third.data.syncedModels.length, 1);
    assert.equal(callCount, 3);
  } finally {
    globalThis.fetch = original;
  }
});

