// Capability probe payloads and evaluation. Only a real answer becomes
// evidence: an inconclusive response stays null, not "unsupported".
import { after, describe, it } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), "9r-capabilities-"));
process.env.DATA_DIR = dataDir;
delete process.env.DATABASE_URL;

const {
  buildCapabilityRequest,
  evaluateCapabilityResponse,
  probeModelCapabilities,
  MAX_CAPABILITY_MODELS,
} = await import("../src/lib/models/capabilityProbes.js");
const { getModelMetadata, upsertModelMetadata, clearMetadataCache } = await import("../src/lib/models/modelMetadata.js");

const keepAlive = setInterval(() => {}, 60_000);

after(() => {
  clearInterval(keepAlive);
  try { fs.rmSync(dataDir, { recursive: true, force: true, maxRetries: 2 }); } catch { /* DB handle still open on Windows */ }
});

const ok = (parsed, extra = {}) => ({ ok: true, status: 200, parsed, rawText: JSON.stringify(parsed), model: "prov/chat", ...extra });

describe("capability request shapes", () => {
  it("builds a payload per capability and rejects unknown names", () => {
    assert.equal(buildCapabilityRequest("nope", "prov/chat"), null);
    const tools = buildCapabilityRequest("tools", "prov/chat");
    assert.equal(tools.tools[0].function.name, "get_weather");
    assert.equal(tools.tool_choice, "auto");

    const vision = buildCapabilityRequest("vision", "prov/chat");
    const image = vision.messages[0].content.find((part) => part.type === "image_url");
    assert.ok(image.image_url.url.startsWith("data:image/png;base64,"));

    const json = buildCapabilityRequest("jsonSchema", "prov/chat");
    assert.deepEqual(json.response_format, { type: "json_object" });

    const streaming = buildCapabilityRequest("streaming", "prov/chat");
    assert.equal(streaming.stream, true);
    assert.ok(streaming.max_tokens <= 32, "streaming probe is bounded");
  });
});

describe("capability evaluation", () => {
  it("verifies tools only from a real tool call", () => {
    const called = evaluateCapabilityResponse("tools", ok({
      choices: [{ message: { tool_calls: [{ id: "1" }] } }],
    }));
    assert.equal(called.supported, true);
    assert.match(called.note, /Called 1 tool/);

    const answered = evaluateCapabilityResponse("tools", ok({
      choices: [{ message: { content: "It is sunny." } }],
    }));
    assert.equal(answered.supported, false);
  });

  it("verifies JSON output and strips a code fence", () => {
    const fenced = evaluateCapabilityResponse("jsonSchema", ok({
      choices: [{ message: { content: "```json\n{\"ok\":true}\n```" } }],
    }));
    assert.equal(fenced.supported, true);

    const text = evaluateCapabilityResponse("jsonSchema", ok({
      choices: [{ message: { content: "Sure! ok is true." } }],
    }));
    assert.equal(text.supported, false);
  });

  it("verifies vision only when the model describes the pixel", () => {
    assert.equal(evaluateCapabilityResponse("vision", ok({
      choices: [{ message: { content: "Transparent" } }],
    })).supported, true);
    assert.equal(evaluateCapabilityResponse("vision", ok({
      choices: [{ message: { content: "" } }],
    })).supported, false);
  });

  it("accepts reasoning content or a reasoning-family budget exhaustion", () => {
    assert.equal(evaluateCapabilityResponse("reasoning", ok({
      choices: [{ message: { reasoning_content: "17 × 23 = 391" } }],
    })).supported, true);

    assert.equal(evaluateCapabilityResponse("reasoning", {
      ...ok({ choices: [{ message: {}, finish_reason: "length" }] }),
      model: "prov/deepseek-r1",
    }).supported, true);

    assert.equal(evaluateCapabilityResponse("reasoning", {
      ...ok({ choices: [{ message: {}, finish_reason: "length" }] }),
      model: "prov/gpt-4o",
    }).supported, false);
  });

  it("verifies streaming from a parsed data chunk only", () => {
    const streamed = evaluateCapabilityResponse("streaming", {
      ok: true,
      status: 200,
      parsed: null,
      rawText: 'data: {"choices":[{"delta":{"content":"ok"}}]}\n\ndata: [DONE]\n',
      model: "prov/chat",
    });
    assert.equal(streamed.supported, true);

    const plain = evaluateCapabilityResponse("streaming", {
      ok: true,
      status: 200,
      parsed: null,
      rawText: '{"choices":[{"message":{"content":"ok"}}]}',
      model: "prov/chat",
    });
    assert.equal(plain.supported, false);
  });

  it("leaves every inconclusive answer unknown", () => {
    for (const failure of [
      { ok: false, status: 500, parsed: null, rawText: "", model: "prov/chat" },
      { ok: false, status: 401, parsed: null, rawText: "", model: "prov/chat" },
    ]) {
      assert.equal(evaluateCapabilityResponse("tools", failure).supported, null);
      assert.equal(evaluateCapabilityResponse("vision", failure).supported, null);
    }
  });
});

describe("probe orchestration", () => {
  it("skips already-verified capabilities and never downgrades them", async () => {
    clearMetadataCache();
    await upsertModelMetadata("prov/chat-a", {
      capabilities: { tools: { supported: true, note: "Called 1 tool(s)" } },
    }, "probe");
    await upsertModelMetadata("prov/chat-a", {
      capabilities: { reasoning: false },
    }, "catalog");
    const seeded = await getModelMetadata("prov/chat-a");

    const requests = [];
    const results = await probeModelCapabilities(["prov/chat-a"], {
      baseUrl: "http://router.test",
      gapMs: 0,
      headers: { "Content-Type": "application/json" },
      existing: { "prov/chat-a": seeded.capabilities },
      fetchImpl: async (url, init) => {
        requests.push(JSON.parse(init.body));
        const body = JSON.parse(init.body);
        if (body.stream) {
          return { ok: true, status: 200, text: async () => 'data: {"choices":[{"delta":{"content":"ok"}}]}\n' };
        }
        if (body.tools) {
          return { ok: true, status: 200, text: async () => JSON.stringify({ choices: [{ message: { tool_calls: [{ id: "1" }] } }] }) };
        }
        if (Array.isArray(body.messages?.[0]?.content)) {
          return { ok: true, status: 200, text: async () => JSON.stringify({ choices: [{ message: { content: "Red" } }] }) };
        }
        return { ok: true, status: 200, text: async () => JSON.stringify({ choices: [{ message: { content: '{"ok":true}' } }] }) };
      },
    });

    assert.equal(results.length, 1);
    const [result] = results;
    assert.ok(result.skipped.includes("tools"), "a probe-verified capability is not re-probed");
    assert.ok(!result.skipped.includes("reasoning"), "a non-probe value is refreshed by a probe");
    assert.equal(result.capabilities.tools, undefined);
    assert.equal(result.capabilities.reasoning.supported, false);
    assert.equal(requests.some((body) => body.tools), false, "tools was skipped, so no tool payload was sent");

    const stored = await getModelMetadata("prov/chat-a");
    assert.equal(stored.capabilities.tools.source, "probe", "existing probe evidence is preserved");
    assert.equal(stored.capabilities.vision.supported, true);
    assert.equal(stored.capabilities.vision.source, "probe");
  });

  it("caps the probe list", async () => {
    const models = Array.from({ length: MAX_CAPABILITY_MODELS + 5 }, (_, index) => `prov/m${index}`);
    let calls = 0;
    const results = await probeModelCapabilities(models, {
      baseUrl: "http://router.test",
      gapMs: 0,
      headers: {},
      existing: {},
      fetchImpl: async () => { calls += 1; return { ok: false, status: 500, text: async () => "" }; },
    });
    assert.equal(results.length, MAX_CAPABILITY_MODELS);
    assert.equal(calls, MAX_CAPABILITY_MODELS * 5, "five capabilities per model");
  });
});
