// Metadata provenance: every value carries { value, source, fetchedAt } and a
// weaker source can never overwrite a stronger one. Unknown stays null.
import { after, describe, it } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), "9r-metadata-"));
process.env.DATA_DIR = dataDir;
delete process.env.DATABASE_URL;

const {
  mergeMetadata,
  getModelMetadata,
  upsertModelMetadata,
  bulkGetMetadata,
  getMetadataSources,
  metadataValue,
  clearMetadataCache,
  CAPABILITY_NAMES,
  METADATA_FIELDS,
} = await import("../src/lib/models/modelMetadata.js");
const { getModelInfo, MODEL_INFO } = await import("../open-sse/config/models.js");
const { PROVIDER_MODELS } = await import("../open-sse/config/providerModels.js");

const keepAlive = setInterval(() => {}, 60_000);

after(() => {
  clearInterval(keepAlive);
  try { fs.rmSync(dataDir, { recursive: true, force: true, maxRetries: 2 }); } catch { /* DB handle still open on Windows */ }
});

describe("mergeMetadata precedence", () => {
  it("keeps the stronger source and lets an equal source refresh", () => {
    const fetchedAt = "2026-01-01T00:00:00.000Z";
    let record = mergeMetadata(null, { contextLength: 64000 }, "static");
    record.contextLength.fetchedAt = fetchedAt;

    record = mergeMetadata(record, { contextLength: 128000 }, "catalog");
    assert.equal(record.contextLength.value, 64000, "catalog cannot overwrite static");
    assert.equal(record.contextLength.source, "static");

    record = mergeMetadata(record, { contextLength: 200000 }, "provider");
    assert.equal(record.contextLength.value, 200000);
    assert.equal(record.contextLength.source, "provider");

    record = mergeMetadata(record, { contextLength: 200000 }, "provider");
    assert.equal(record.contextLength.value, 200000);
    assert.equal(record.contextLength.source, "provider");
    assert.notEqual(record.contextLength.fetchedAt, fetchedAt, "equal source refreshes the timestamp");
  });

  it("probe evidence outranks every declared source", () => {
    let record = mergeMetadata(null, { contextLength: 1000, kind: "chat" }, "provider");
    record = mergeMetadata(record, { contextLength: 4096, kind: "image" }, "probe");
    assert.equal(record.contextLength.source, "probe");
    assert.equal(record.contextLength.value, 4096);
    assert.equal(record.kind.value, "image");
  });

  it("merges capabilities per name and records probe evidence notes", () => {
    let record = mergeMetadata(null, { capabilities: { tools: true, vision: false } }, "catalog", { confidence: 0.8 });
    assert.equal(record.capabilities.tools.supported, true);
    assert.equal(record.capabilities.vision.supported, false);
    assert.equal(record.capabilities.tools.source, "catalog");

    record = mergeMetadata(record, {
      capabilities: { tools: { supported: true, note: "Called 1 tool(s)" } },
    }, "probe");

    assert.equal(record.capabilities.tools.source, "probe");
    assert.equal(record.capabilities.tools.note, "Called 1 tool(s)");
    assert.equal(record.capabilities.vision.source, "catalog", "unrelated capabilities keep their source");

    record = mergeMetadata(record, { capabilities: { tools: false } }, "catalog");
    assert.equal(record.capabilities.tools.supported, true, "catalog cannot downgrade a probe result");
  });

  it("rejects an unknown source instead of silently dropping provenance", () => {
    assert.throws(() => mergeMetadata(null, { contextLength: 5 }, "made-up"), /Unknown metadata source/);
  });

  it("never stores an empty field", () => {
    const record = mergeMetadata(null, { contextLength: null, pricing: undefined }, "provider");
    assert.equal(record.contextLength, null);
    assert.equal(record.pricing, null);
    assert.deepEqual(getMetadataSources(record), {});
  });
});

describe("metadata store", () => {
  it("persists, bulk-reads and exposes compact sources", async () => {
    clearMetadataCache();
    await upsertModelMetadata("prov/model-a", {
      contextLength: 65536,
      pricing: { input: 0, output: 0, per: "1M", currency: "USD" },
      capabilities: { reasoning: { supported: true, note: "Returned reasoning content" } },
    }, "probe");

    const one = await getModelMetadata("prov/model-a");
    assert.equal(metadataValue(one, "contextLength"), 65536);
    assert.equal(one.contextLength.source, "probe");
    assert.equal(one.capabilities.reasoning.note, "Returned reasoning content");

    const many = await bulkGetMetadata(["prov/model-a", "prov/missing"]);
    assert.equal(many["prov/model-a"].contextLength.value, 65536);
    assert.equal(many["prov/missing"], null);

    assert.deepEqual(getMetadataSources(one), {
      contextLength: "probe",
      pricing: "probe",
      "capabilities.reasoning": "probe",
    });
  });

  it("includes every documented field and capability", () => {
    assert.deepEqual([...METADATA_FIELDS].sort(), [
      "capabilities", "contextLength", "kind", "maxOutputTokens", "modalities", "params", "pricing",
    ].sort());
    assert.deepEqual([...CAPABILITY_NAMES], ["tools", "vision", "jsonSchema", "reasoning", "streaming"]);
  });
});

describe("open-sse model info is honest", () => {
  it("returns null context for an unknown model instead of a 200k default", () => {
    assert.deepEqual(getModelInfo("definitely/not-a-model"), { type: ["chat"], contextWindow: null });
    assert.equal(getModelInfo("definitely/not-a-model").contextWindow, null);
  });

  it("never seeds a context window", () => {
    for (const [id, info] of Object.entries(MODEL_INFO)) {
      if ("contextWindow" in info) {
        assert.equal(info.contextWindow, null, `${id} must not seed a context window`);
      }
    }
  });

  it("seeds type/params only from repository provider data", () => {
    const imageEntry = Object.values(PROVIDER_MODELS)
      .flat()
      .find((entry) => entry?.type === "image" && entry?.id);
    if (imageEntry) {
      assert.deepEqual(getModelInfo(imageEntry.id).type, ["image"]);
    }
  });
});
