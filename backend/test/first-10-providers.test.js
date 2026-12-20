import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

// Isolate DB tests completely in a throwaway SQLite directory — never touch DATABASE_URL.
const tempDir = fs.mkdtempSync(path.join(os.tmpdir(), "ultraroute-first10-"));
delete process.env.DATABASE_URL;
process.env.DATA_DIR = tempDir;

const { PROVIDERS } = await import("../open-sse/config/providers.js");
const { PROVIDER_ID_TO_ALIAS } = await import("../open-sse/config/providerModels.js");
const { DefaultExecutor } = await import("../open-sse/executors/default.js");
const { getEmbeddingAdapter } = await import("../open-sse/handlers/embeddingProviders/index.js");
const { default: createOpenAIImageAdapter } = await import("../open-sse/handlers/imageProviders/openai.js");
const backendProviders = await import("../src/shared/constants/providers.js");
const frontendProviders = await import("../../frontend/src/shared/constants/providers.js");
const { normalizeDiscoveredModel, fetchConnectionModels } = await import("../src/lib/models/modelDiscovery.js");
const { persistDiscovered, getSyncedModels, createSyncJob } = await import("../src/lib/models/modelSync.js");
const { NEVER_DISABLE_CODES, classifyTestError } = await import("../src/lib/models/testBatch.js");
const { validateChatProbeResponse } = await import("../src/lib/models/kindProbes.js");
const db = await import("../src/lib/db/driver.js");
const { createProviderConnection, getProviderConnections, createProviderNode, getProviderNodes } = await import("../src/lib/localDb.js");

test.after(async () => {
  try { await db.closeDb?.(); } catch {}
  fs.rmSync(tempDir, { recursive: true, force: true });
});

const EXPECTED_PROVIDERS = [
  { id: "agnes", alias: "agnes", baseUrl: "https://apihub.agnes-ai.com/v1/chat/completions", modelsUrl: "https://apihub.agnes-ai.com/v1/models", publicModels: false },
  { id: "api-airforce", alias: "af", baseUrl: "https://api.airforce/v1/chat/completions", modelsUrl: "https://api.airforce/v1/models", publicModels: false },
  { id: "bai", alias: "bai", baseUrl: "https://api.b.ai/v1/chat/completions", modelsUrl: "https://api.b.ai/v1/models", publicModels: false },
  { id: "kenari", alias: "kenari", baseUrl: "https://kenari.id/v1/chat/completions", modelsUrl: "https://kenari.id/v1/models", publicModels: true },
  { id: "freemodel-dev", alias: "fmd", baseUrl: "https://api.freemodel.dev/v1/chat/completions", modelsUrl: "https://api.freemodel.dev/v1/models", publicModels: false },
  { id: "orcarouter", alias: "orcarouter", baseUrl: "https://api.orcarouter.ai/v1/chat/completions", modelsUrl: "https://api.orcarouter.ai/v1/models", publicModels: false },
  { id: "anyapi", alias: "anyapi", baseUrl: "https://api.anyapi.ai/v1/chat/completions", modelsUrl: "https://api.anyapi.ai/v1/models", publicModels: false },
  { id: "plugsky", alias: "plugsky", baseUrl: "https://api.plugsky.com/v1/chat/completions", modelsUrl: "https://api.plugsky.com/v1/models", publicModels: false },
  { id: "electronhub", alias: "electronhub", baseUrl: "https://api.electronhub.ai/v1/chat/completions", modelsUrl: "https://api.electronhub.ai/v1/models", publicModels: false },
  { id: "llm-kiwi", alias: "llmkiwi", baseUrl: "https://api.llm.kiwi/v1/chat/completions", modelsUrl: "https://api.llm.kiwi/v1/models", publicModels: false },
];

test("all 10 built-in providers are registered with unique aliases and backend/frontend parity", () => {
  // Existing Antigravity alias 'ag' must remain untouched (agnes must NOT collide).
  assert.equal(backendProviders.ALIAS_TO_ID.ag, "antigravity");
  assert.equal(frontendProviders.ALIAS_TO_ID.ag, "antigravity");

  const seenAliases = new Set();
  for (const spec of EXPECTED_PROVIDERS) {
    assert.ok(PROVIDERS[spec.id], `PROVIDERS missing ${spec.id}`);
    assert.equal(PROVIDERS[spec.id].format, "openai");
    assert.equal(PROVIDERS[spec.id].baseUrl, spec.baseUrl);
    assert.equal(PROVIDERS[spec.id].modelsUrl, spec.modelsUrl);
    assert.equal(Boolean(PROVIDERS[spec.id].publicModelsEndpoint), spec.publicModels);
    assert.equal(PROVIDERS[spec.id].unknownKindDefault, "unknown");
    assert.equal(PROVIDERS[spec.id].headers, undefined, `${spec.id} must not spoof headers`);
    assert.ok(PROVIDER_ID_TO_ALIAS[spec.id], `PROVIDER_ID_TO_ALIAS missing ${spec.id}`);

    const be = backendProviders.APIKEY_PROVIDERS[spec.id];
    const fe = frontendProviders.APIKEY_PROVIDERS[spec.id];
    assert.ok(be, `backend APIKEY_PROVIDERS missing ${spec.id}`);
    assert.ok(fe, `frontend APIKEY_PROVIDERS missing ${spec.id}`);
    assert.equal(be.alias, spec.alias);
    assert.equal(fe.alias, spec.alias);
    assert.equal(backendProviders.ALIAS_TO_ID[spec.alias], spec.id);
    assert.equal(frontendProviders.ALIAS_TO_ID[spec.alias], spec.id);
    assert.equal(be.website, fe.website);
    assert.deepEqual(be.serviceKinds, fe.serviceKinds);
    assert.ok(!seenAliases.has(spec.alias), `duplicate alias ${spec.alias}`);
    seenAliases.add(spec.alias);
  }
});

test("DefaultExecutor builds exact chat URLs (no doubled /chat/completions) and Bearer auth header", () => {
  for (const spec of EXPECTED_PROVIDERS) {
    const exec = new DefaultExecutor(spec.id);
    const url = exec.buildUrl("some-model", false);
    assert.equal(url, spec.baseUrl);
    assert.ok(!url.includes("/chat/completions/chat/completions"));
    const headers = exec.buildHeaders({ apiKey: "test-key-123" });
    assert.equal(headers.Authorization, "Bearer test-key-123");
    assert.equal(headers["Content-Type"], "application/json");
  }
});

test("verified multi-endpoint embedding and image adapters are registered with exact URLs", () => {
  for (const [id, url] of [
    ["api-airforce", "https://api.airforce/v1/embeddings"],
    ["plugsky", "https://api.plugsky.com/v1/embeddings"],
    ["electronhub", "https://api.electronhub.ai/v1/embeddings"],
  ]) {
    const adapter = getEmbeddingAdapter(id);
    assert.ok(adapter, `missing embedding adapter for ${id}`);
    assert.equal(adapter.buildUrl(), url);
    assert.equal(adapter.buildHeaders({ apiKey: "k" }).Authorization, "Bearer k");
  }
  const imageIndexSrc = fs.readFileSync(new URL("../open-sse/handlers/imageProviders/index.js", import.meta.url), "utf8");
  for (const [id, url] of [
    ["api-airforce", "https://api.airforce/v1/images/generations"],
    ["electronhub", "https://api.electronhub.ai/v1/images/generations"],
  ]) {
    assert.match(imageIndexSrc, new RegExp(`(?:"${id}"|${id})\\s*:\\s*createOpenAIAdapter\\("${id}"\\)`), `missing image index registration for ${id}`);
    const adapter = createOpenAIImageAdapter(id);
    assert.equal(adapter.buildUrl(), url);
    assert.equal(adapter.buildHeaders({ apiKey: "k" }).Authorization, "Bearer k");
  }
  // Providers without verified image/embedding endpoints must NOT falsely claim adapters.
  assert.equal(getEmbeddingAdapter("agnes"), null);
  assert.equal(createOpenAIImageAdapter("plugsky").buildUrl(), undefined);
});

test("normalizeDiscoveredModel preserves declared metadata, leaves unknown kinds unverified, and drops provider-ID-as-model", () => {
  // Provider ID itself must never be normalized as a model.
  assert.equal(normalizeDiscoveredModel({ id: "bai" }, { provider: "bai", connectionId: "c1" }), null);
  assert.equal(normalizeDiscoveredModel({ id: "agnes" }, { provider: "agnes", connectionId: "c1" }), null);

  // Unknown type with no provider metadata stays "unknown" (never forced to chat or guessed from name).
  const mystery = normalizeDiscoveredModel({ id: "flux-mystery-1" }, { provider: "api-airforce", connectionId: "c1" });
  assert.equal(mystery.type, "unknown");

  // Explicit media_type (api.airforce convention) is respected.
  const img = normalizeDiscoveredModel(
    { id: "model-x", media_type: "image", context_length: 4096, pricing: { input: 0.5, output: 1.5 } },
    { provider: "api-airforce", connectionId: "c1" }
  );
  assert.equal(img.type, "image");
  assert.equal(img.contextLength, 4096);
  assert.deepEqual(img.pricing, { input: 0.5, output: 1.5, cacheRead: null, cacheWrite: null, per: "1M", currency: "USD" });

  // Declared output modalities resolve cleanly.
  const chat = normalizeDiscoveredModel(
    { id: "vendor/chat-1", architecture: { input_modalities: ["text"], output_modalities: ["text"] }, max_output_tokens: 8192 },
    { provider: "orcarouter", connectionId: "c1" }
  );
  assert.equal(chat.type, "llm");
  assert.equal(chat.maxOutputTokens, 8192);
  assert.deepEqual(chat.modalities, { input: ["text"], output: ["text"] });
});

test("fetchConnectionModels handles success, empty, HTTP errors, and invalid JSON", async () => {
  const okRes = await fetchConnectionModels("conn-1", {
    fetchImpl: async () => new Response(JSON.stringify({
      provider: "kenari",
      models: [{ id: "kenari" }, { id: "real/model-a", context_length: 128000 }],
    }), { status: 200 }),
  });
  assert.equal(okRes.error, null);
  assert.equal(okRes.models.length, 1);
  assert.equal(okRes.models[0].id, "real/model-a");
  assert.equal(okRes.models[0].type, "unknown");

  const emptyRes = await fetchConnectionModels("conn-1", {
    fetchImpl: async () => new Response(JSON.stringify({ provider: "kenari", models: [] }), { status: 200 }),
  });
  assert.equal(emptyRes.models.length, 0);
  assert.equal(emptyRes.error, null);

  for (const status of [401, 403, 429, 500]) {
    const errRes = await fetchConnectionModels("conn-1", {
      fetchImpl: async () => new Response(JSON.stringify({ error: `HTTP ${status}` }), { status }),
    });
    assert.equal(errRes.status, status);
    assert.equal(errRes.models.length, 0);
    assert.ok(errRes.error);
  }

  const badJson = await fetchConnectionModels("conn-1", {
    fetchImpl: async () => new Response("<html>502</html>", { status: 200 }),
  });
  assert.equal(badJson.models.length, 0);
  assert.match(badJson.error, /invalid json/i);
});

test("error classification and chat probe validation guard against false passes and auto-disable", () => {
  for (const code of ["auth", "billing", "rate_limited", "network", "timeout", "probe_mismatch"]) {
    assert.ok(NEVER_DISABLE_CODES.has(code), `NEVER_DISABLE_CODES missing ${code}`);
  }
  assert.equal(classifyTestError({ status: 401, error: "Unauthorized" }), "auth");
  assert.equal(classifyTestError({ status: 402, error: "Payment required" }), "billing");
  assert.equal(classifyTestError({ status: 429, error: "Rate limit exceeded" }), "rate_limited");
  assert.equal(classifyTestError({ status: null, error: "fetch failed" }), "network");
  assert.equal(classifyTestError({ status: null, error: "Request timed out" }), "timeout");
  assert.equal(classifyTestError({ status: 400, error: "Unsupported parameter: max_tokens" }), "probe_mismatch");

  // Empty 200 chat completion must fail probe validation.
  assert.equal(validateChatProbeResponse({ choices: [{ message: { content: "" } }] }).ok, false);
  assert.equal(validateChatProbeResponse({ choices: [] }).ok, false);
  assert.equal(validateChatProbeResponse({ choices: [{ message: { content: "ok" } }] }).ok, true);
});

test("SQLite persistence: built-in and custom providers coexist, empty sync preserves existing models, and state survives reopen", async () => {
  const customNode = await createProviderNode({
    id: "openai-compatible-custom-1",
    type: "openai-compatible",
    name: "My Custom Gateway",
    prefix: "mcg",
    baseUrl: "https://custom.example.com/v1",
  });
  assert.equal(customNode.id, "openai-compatible-custom-1");

  const conn = await createProviderConnection({
    provider: "plugsky",
    authType: "apikey",
    name: "Plugsky Main",
    apiKey: "sk-live-test-only",
    isActive: true,
    testStatus: "unknown",
  });
  assert.equal(conn.provider, "plugsky");

  await persistDiscovered({
    storageAlias: "plugsky",
    discovered: [{ id: "plugsky-chat-1", name: "Plugsky Chat 1", provider: "plugsky", type: "unknown" }],
    manualIds: ["manual-model-1"],
  });

  // Sync job returning empty list MUST preserve existing synced models.
  const job = await createSyncJob({
    providerId: "plugsky",
    storageAlias: "plugsky",
    resolveConnections: async () => [conn],
    discoverFn: async () => ({ models: [], error: null, status: 200 }),
  });
  await new Promise((resolve) => job.emitter.once("done", resolve));
  const preserved = await getSyncedModels("plugsky");
  assert.ok(preserved["plugsky|plugsky-chat-1"], "existing synced model must be preserved on empty sync");
  assert.equal(preserved["plugsky|plugsky-chat-1"].stale, false);

  // Close & reopen SQLite DB and verify persistence of custom node, connection, and synced model.
  await db.closeDb?.();
  const nodesAfter = await getProviderNodes();
  assert.ok(nodesAfter.some((n) => n.id === "openai-compatible-custom-1"));
  const connsAfter = await getProviderConnections({ provider: "plugsky" });
  assert.equal(connsAfter.length, 1);
  assert.equal(connsAfter[0].name, "Plugsky Main");
  const syncedAfter = await getSyncedModels("plugsky");
  assert.equal(syncedAfter["plugsky|plugsky-chat-1"].type, "unknown");
});
