// resolveModelKind: explicit type → provider config lists → single serviceKind
// → strict id keywords → chat. Twenty real ids across seven kinds.
import { describe, it } from "node:test";
import assert from "node:assert/strict";
import {
  resolveModelKind,
  normalizeModelKind,
} from "../src/lib/models/modelKind.js";

const CASES = [
  // chat
  ["gpt-4o", "chat"],
  ["claude-sonnet-4-5", "chat"],
  ["gemini-2.5-pro", "chat"],
  ["llama-3.3-70b-versatile", "chat"],
  ["grok-4", "chat"],
  ["mistral-large-latest", "chat"],
  ["deepseek-chat", "chat"],
  // image
  ["flux-1.1-pro", "image"],
  ["dall-e-3", "image"],
  ["gpt-image-1", "image"],
  ["imagen-3.0-generate-002", "image"],
  ["sdxl-turbo", "image"],
  // tts
  ["gpt-4o-mini-tts", "tts"],
  ["tts-1", "tts"],
  ["gemini-2.5-flash-preview-tts", "tts"],
  ["polly-neural", "tts"],
  // stt
  ["whisper-1", "stt"],
  ["gpt-4o-transcribe", "stt"],
  ["whisper-large-v3", "stt"],
  // embedding
  ["text-embedding-3-small", "embedding"],
  ["bge-m3", "embedding"],
  // video
  ["veo-3.0-generate-001", "video"],
  ["sora-2", "video"],
  ["kling-v2", "video"],
  // search
  ["sonar-pro", "search"],
  ["tavily-search", "search"],
  ["brave-search", "search"],
];

describe("id keyword resolution", () => {
  for (const [id, expected] of CASES) {
    it(`${id} -> ${expected}`, () => {
      assert.equal(resolveModelKind({ modelId: id }), expected);
    });
  }

  it("covers all seven kinds and at least twenty ids", () => {
    assert.equal(new Set(CASES.map(([, kind]) => kind)).size, 7);
    assert.ok(CASES.length >= 20);
  });
});

describe("precedence", () => {
  it("an explicit type beats id keywords", () => {
    assert.equal(resolveModelKind({ modelId: "whisper-1", model: { type: "image" } }), "image");
    assert.equal(resolveModelKind({ modelId: "flux-1", providerModels: [{ id: "flux-1", type: "chat" }] }), "chat");
  });

  it("a provider config list beats id keywords", () => {
    const provider = { ttsConfig: { models: [{ id: "custom-voice" }] } };
    assert.equal(resolveModelKind({ modelId: "custom-voice", provider }), "tts");
    assert.equal(resolveModelKind({ modelId: "plain-model", provider: { ttsConfig: { models: ["listed-tts"] } } }), "chat");
  });

  it("a single non-chat serviceKind is used when unambiguous", () => {
    assert.equal(resolveModelKind({ modelId: "some-model", provider: { serviceKinds: ["image"] } }), "image");
    assert.equal(resolveModelKind({ modelId: "some-model", provider: { serviceKinds: ["llm", "tts"] } }), "chat");
    assert.equal(resolveModelKind({ modelId: "some-model", provider: { serviceKinds: ["embedding", "tts"] } }), "chat");
  });

  it("defaults to chat", () => {
    assert.equal(resolveModelKind({ modelId: "mystery-model" }), "chat");
    assert.equal(resolveModelKind({}), "chat");
  });

  it("normalizes aliases without inventing kinds", () => {
    assert.equal(normalizeModelKind("llm"), "chat");
    assert.equal(normalizeModelKind("speech-to-text"), "stt");
    assert.equal(normalizeModelKind("text-to-speech"), "tts");
    assert.equal(normalizeModelKind("webfetch"), "search");
    assert.equal(normalizeModelKind("not-a-kind"), null);
  });
});
