// The client and server must resolve a model id to the same kind, or cards
// and probes disagree. This mirrors the backend test table.
import { describe, it } from "node:test";
import assert from "node:assert/strict";
import { classifyModelCategory } from "../src/shared/utils/modelEligibility.js";
import { resolveModelKind } from "../../backend/src/lib/models/modelKind.js";

const IDS = [
  "gpt-4o",
  "claude-sonnet-4-5",
  "gemini-2.5-pro",
  "llama-3.3-70b-versatile",
  "grok-4",
  "mistral-large-latest",
  "deepseek-chat",
  "flux-1.1-pro",
  "dall-e-3",
  "gpt-image-1",
  "imagen-3.0-generate-002",
  "sdxl-turbo",
  "gpt-4o-mini-tts",
  "tts-1",
  "gemini-2.5-flash-preview-tts",
  "polly-neural",
  "whisper-1",
  "gpt-4o-transcribe",
  "whisper-large-v3",
  "text-embedding-3-small",
  "bge-m3",
  "veo-3.0-generate-001",
  "sora-2",
  "kling-v2",
  "sonar-pro",
  "tavily-search",
  "brave-search",
];

describe("client/server kind parity", () => {
  for (const id of IDS) {
    it(id, () => {
      const client = classifyModelCategory({ id }, {});
      const server = resolveModelKind({ modelId: id });
      assert.equal(client, server);
    });
  }

  it("agrees on explicit types", () => {
    const cases = [
      { model: { id: "whisper-1", type: "image" }, provider: {} },
      { model: { id: "gpt-4o", type: "tts" }, provider: {} },
      { model: { id: "flux-1", kinds: ["video"] }, provider: {} },
    ];
    for (const { model, provider } of cases) {
      assert.equal(
        classifyModelCategory(model, provider),
        resolveModelKind({ modelId: model.id, model, provider })
      );
    }
  });

  it("agrees on provider config lists and serviceKinds", () => {
    const cases = [
      { id: "custom-voice", provider: { ttsConfig: { models: [{ id: "custom-voice" }] } } },
      { id: "custom-image", provider: { imageConfig: { models: [{ id: "custom-image" }] } } },
      { id: "indexed", provider: { embeddingConfig: { models: [{ id: "indexed" }] } } },
      { id: "only-image", provider: { serviceKinds: ["image"] } },
      { id: "ambiguous", provider: { serviceKinds: ["llm", "tts"] } },
    ];
    for (const { id, provider } of cases) {
      assert.equal(
        classifyModelCategory({ id }, provider),
        resolveModelKind({ modelId: id, provider })
      );
    }
  });
});
