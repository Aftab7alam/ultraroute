import { describe, it } from "node:test";
import assert from "node:assert/strict";
import { classifyModelKindInfo } from "../src/shared/utils/modelEligibility.js";
import { resolveModelKindInfo } from "../../backend/src/lib/models/modelKind.js";
import { USAGE_SUPPORTED_PROVIDERS as FRONTEND_USAGE } from "../src/shared/constants/providers.js";
import { USAGE_SUPPORTED_PROVIDERS as BACKEND_USAGE } from "../../backend/src/shared/constants/providers.js";

describe("Ultraroute frontend/backend parity", () => {
  it("matches model kind provenance between client and server", () => {
    const cases = [
      { model: { id: "custom", type: "image" }, provider: {} },
      { model: { id: "v1" }, provider: { ttsConfig: { models: ["v1"] } } },
      { model: { id: "vid" }, provider: { serviceKinds: ["video"] } },
      { model: { id: "flux-1.1-pro" }, provider: {} },
      { model: { id: "completely-unknown-id-xyz" }, provider: {} },
    ];
    for (const { model, provider } of cases) {
      assert.deepEqual(
        classifyModelKindInfo(model, provider),
        resolveModelKindInfo({ modelId: model.id, model, provider })
      );
    }
  });

  it("matches USAGE_SUPPORTED_PROVIDERS between client and server", () => {
    assert.deepEqual([...FRONTEND_USAGE].sort(), [...BACKEND_USAGE].sort());
  });
});
