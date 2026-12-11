// Catalog enrichment: precise matching, provenance source "catalog", fail-soft
// fetching, and a hard `MODEL_CATALOG_ENRICH=off` switch with zero outbound
// calls. fetch is injected — nothing here contacts the network.
import { after, before, describe, it } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), "9r-catalog-"));
process.env.DATA_DIR = dataDir;
delete process.env.DATABASE_URL;
delete process.env.MODEL_CATALOG_ENRICH;

const {
  CATALOG_SOURCES,
  normalizeCatalogKey,
  findCatalogMatch,
  enrichModelsWithCatalog,
} = await import("../src/lib/models/modelCatalog.js");
const { getModelMetadata, upsertModelMetadata, clearMetadataCache } = await import("../src/lib/models/modelMetadata.js");
const { makeKv } = await import("../src/lib/db/helpers/kvStore.js");
const { PROVIDER_MODELS } = await import("../open-sse/config/providerModels.js");

const keepAlive = setInterval(() => {}, 60_000);
const catalogKv = makeKv("modelCatalog");

const [alias, entries] = Object.entries(PROVIDER_MODELS)
  .find(([, models]) => Array.isArray(models) && models.some((entry) => entry?.id));
const modelId = entries.find((entry) => entry?.id).id;
const fullModel = `${alias}/${modelId}`;
const catalogKey = normalizeCatalogKey(modelId);

function response(body, { status = 200, etag = null } = {}) {
  return {
    ok: status >= 200 && status < 300,
    status,
    headers: { get: (name) => (String(name).toLowerCase() === "etag" ? etag : null) },
    text: async () => (typeof body === "string" ? body : JSON.stringify(body)),
  };
}

function openRouterBody() {
  return {
    data: [{
      id: `vendor/${catalogKey}`,
      top_provider: { context_length: 131072, max_completion_tokens: 8192 },
      pricing: { prompt: "0.000001", completion: "0.000002" },
      architecture: { input_modalities: ["text", "image"], output_modalities: ["text"] },
      supported_parameters: ["tools", "reasoning"],
    }],
  };
}

async function resetCatalogCache() {
  for (const source of CATALOG_SOURCES) await catalogKv.remove(source.id).catch(() => {});
  clearMetadataCache();
}

after(async () => {
  clearInterval(keepAlive);
  try { fs.rmSync(dataDir, { recursive: true, force: true, maxRetries: 2 }); } catch { /* DB handle still open on Windows */ }
});

describe("matching is exact or version-suffix only", () => {
  it("normalizes vendor prefixes and free/preview suffixes", () => {
    assert.equal(normalizeCatalogKey("openai/GPT-4o:free"), "gpt-4o");
    assert.equal(normalizeCatalogKey("meta-llama/llama-3.3-70b-preview"), "llama-3.3-70b");
    assert.equal(normalizeCatalogKey(""), "");
  });

  it("prefers exact matches and accepts version/date suffixes at 0.8", () => {
    const index = new Map([
      ["gpt-4", { id: "gpt-4", contextLength: 8192 }],
      ["gpt-4o", { id: "gpt-4o", contextLength: 128000 }],
      ["deepseek-chat-v3", { id: "deepseek-chat-v3", contextLength: 64000 }],
    ]);
    const exact = findCatalogMatch(index, "openai/gpt-4o");
    assert.equal(exact.confidence, 1);
    assert.equal(exact.entry.contextLength, 128000);

    const versioned = findCatalogMatch(index, "deepseek-chat");
    assert.equal(versioned.confidence, 0.8);
    assert.equal(versioned.entry.contextLength, 64000);
  });

  it("never fuzzy-matches distinct ids", () => {
    const index = new Map([["gpt-4o", { id: "gpt-4o" }]]);
    assert.equal(findCatalogMatch(index, "gpt-4"), null, "gpt-4 must not match gpt-4o");
    const other = new Map([["gpt-4-turbo", { id: "gpt-4-turbo" }]]);
    assert.equal(findCatalogMatch(other, "gpt-4o"), null);
    assert.equal(findCatalogMatch(new Map(), "x"), null);
  });
});

describe("enrichment", () => {
  it("MODEL_CATALOG_ENRICH=off performs zero outbound calls", async () => {
    await resetCatalogCache();
    process.env.MODEL_CATALOG_ENRICH = "off";
    let calls = 0;
    const result = await enrichModelsWithCatalog({
      force: true,
      fetchImpl: async () => { calls += 1; return response(openRouterBody()); },
    });
    assert.equal(calls, 0);
    assert.equal(result.enabled, false);
    assert.equal(result.enriched, 0);
    delete process.env.MODEL_CATALOG_ENRICH;
    assert.equal(await getModelMetadata(fullModel), null, "off must not write catalog values");
  });

  it("writes catalog values with source catalog and confidence", async () => {
    await resetCatalogCache();
    const result = await enrichModelsWithCatalog({
      force: true,
      fetchImpl: async (url) => (String(url).includes("openrouter")
        ? response(openRouterBody(), { etag: '"abc"' })
        : response({})),
    });
    assert.equal(result.enabled, true);
    assert.ok(result.enriched >= 1);
    assert.equal(result.sources.find((source) => source.id === "openrouter").entries, 1);

    const metadata = await getModelMetadata(fullModel);
    assert.ok(metadata, "metadata should be persisted");
    assert.equal(metadata.contextLength.value, 131072);
    assert.equal(metadata.contextLength.source, "catalog");
    assert.equal(metadata.maxOutputTokens.value, 8192);
    assert.equal(metadata.pricing.value.input, 1);
    assert.equal(metadata.pricing.value.output, 2);
    assert.deepEqual(metadata.modalities.value.input, ["text", "image"]);
    assert.equal(metadata.capabilities.tools.supported, true);
    assert.equal(metadata.capabilities.vision.supported, true);
  });

  it("never overwrites a provider value", async () => {
    await upsertModelMetadata(fullModel, { contextLength: 4096 }, "provider");
    const result = await enrichModelsWithCatalog({
      force: true,
      fetchImpl: async (url) => (String(url).includes("openrouter")
        ? response(openRouterBody())
        : response({})),
    });
    assert.equal(result.enabled, true);
    const metadata = await getModelMetadata(fullModel);
    assert.equal(metadata.contextLength.value, 4096);
    assert.equal(metadata.contextLength.source, "provider");
  });

  it("keeps the previous cache when the source fails", async () => {
    const result = await enrichModelsWithCatalog({
      force: true,
      fetchImpl: async () => { throw new Error("offline"); },
    });
    assert.equal(result.enabled, true);
    const source = result.sources.find((entry) => entry.id === "openrouter");
    assert.equal(source.cached, true);
    assert.equal(source.error, "offline");
    assert.equal(source.entries, 1, "cached entries survive a failed refresh");
  });

  it("keeps the previous cache on HTTP 500", async () => {
    const result = await enrichModelsWithCatalog({
      force: true,
      fetchImpl: async (url) => (String(url).includes("openrouter")
        ? response("upstream error", { status: 500 })
        : response({})),
    });
    const source = result.sources.find((entry) => entry.id === "openrouter");
    assert.equal(source.cached, true);
    assert.match(source.error, /HTTP 500/);
  });

  it("does not throw or write on malformed JSON", async () => {
    await resetCatalogCache();
    const before = await getModelMetadata(fullModel);
    let result;
    await assert.doesNotReject(async () => {
      result = await enrichModelsWithCatalog({
        force: true,
        fetchImpl: async (url) => (String(url).includes("openrouter")
          ? response("this is not json")
          : response({})),
      });
    });
    assert.equal(result.enabled, true);
    const source = result.sources.find((entry) => entry.id === "openrouter");
    assert.equal(source.error, "invalid JSON");
    const after = await getModelMetadata(fullModel);
    assert.deepEqual(after, before, "a malformed response writes nothing");
  });
});
