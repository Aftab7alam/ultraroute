import { describe, it } from "node:test";
import assert from "node:assert/strict";
import {
  collectProviderModelIds,
  syncProviderDisabledModels,
  reconcileDisabledProviders,
} from "../src/lib/models/providerDisableCascade.js";

describe("provider-to-model disable cascade", () => {
  it("collects models across static, custom, synced, alias, and combo sources including node prefix", async () => {
    const providerId = "openai-compatible-chat-32ae07ce-a329-4fc7-b00a-e364b536798b";
    const res = await collectProviderModelIds(providerId, {
      providerModels: {},
      getProviderNodes: async () => [{ id: providerId, prefix: "radoxai" }],
      getCustomModels: async () => [{ providerAlias: providerId, id: "custom-1" }],
      getSyncedModels: async () => ({
        [`${providerId}|synced-1`]: { storageAlias: providerId, id: "synced-1" },
      }),
      getModelAliases: async () => ({ fast: "radoxai/alias-model" }),
      getCombos: async () => [{ name: "ooo", models: ["radoxai/claude-fable-5", `${providerId}/mistral-large`] }],
    });

    assert.equal(res.primaryKey, providerId);
    assert.ok(res.allKeys.includes("radoxai"));
    assert.ok(res.modelIds.includes("custom-1"));
    assert.ok(res.modelIds.includes("synced-1"));
    assert.ok(res.modelIds.includes("alias-model"));
    assert.ok(res.modelIds.includes("claude-fable-5"));
    assert.ok(res.modelIds.includes("mistral-large"));
  });

  it("disables all models when provider is disabled and preserves manual disables on re-enable", async () => {
    const providerId = "openai-compatible-chat-radox";
    let active = false;
    const disabledMap = {
      radoxai: ["manual-off"],
      [providerId]: ["manual-off"],
    };
    const autoMap = new Map();

    const deps = {
      providerModels: {},
      getProviderNodes: async () => [{ id: providerId, prefix: "radoxai" }],
      getCustomModels: async () => [],
      getSyncedModels: async () => ({}),
      getModelAliases: async () => ({}),
      getCombos: async () => [{ name: "ooo", models: ["radoxai/claude-fable-5", "radoxai/manual-off"] }],
      getProviderConnections: async () => [{ id: "conn-1", provider: providerId, isActive: active }],
      getDisabledModels: async () => structuredClone(disabledMap),
      disableModels: async (key, ids) => {
        disabledMap[key] = [...new Set([...(disabledMap[key] || []), ...ids])];
      },
      enableModels: async (key, ids) => {
        const drop = new Set(ids);
        disabledMap[key] = (disabledMap[key] || []).filter((id) => !drop.has(id));
      },
      getAutoDisabled: async (key) => autoMap.get(key) || null,
      setAutoDisabled: async (key, val) => { autoMap.set(key, val); },
      removeAutoDisabled: async (key) => { autoMap.delete(key); },
    };

    // Disable provider -> both claude-fable-5 and manual-off are disabled
    const offRes = await syncProviderDisabledModels(providerId, deps);
    assert.equal(offRes.disabled, true);
    assert.ok(disabledMap.radoxai.includes("claude-fable-5"));
    assert.ok(disabledMap[providerId].includes("claude-fable-5"));
    assert.ok(disabledMap.radoxai.includes("manual-off"));

    // Re-enable provider -> claude-fable-5 is restored, manual-off STAYS disabled
    active = true;
    const onRes = await syncProviderDisabledModels(providerId, deps);
    assert.equal(onRes.disabled, false);
    assert.equal(disabledMap.radoxai.includes("claude-fable-5"), false);
    assert.equal(disabledMap[providerId].includes("claude-fable-5"), false);
    assert.equal(disabledMap.radoxai.includes("manual-off"), true);
    assert.equal(disabledMap[providerId].includes("manual-off"), true);
  });

  it("reconciles already-disabled providers without touching active providers", async () => {
    const disabledMap = {};
    const autoMap = new Map();
    const summary = await reconcileDisabledProviders({
      providerModels: {
        beamapi: [{ id: "beam-1" }],
        activep: [{ id: "active-1" }],
      },
      getProviderNodes: async () => [],
      getCustomModels: async () => [],
      getSyncedModels: async () => ({}),
      getModelAliases: async () => ({}),
      getCombos: async () => [],
      getProviderConnections: async (filter) => {
        const all = [
          { id: "c1", provider: "beamapi", isActive: false },
          { id: "c2", provider: "activep", isActive: true },
        ];
        return filter?.provider ? all.filter((c) => c.provider === filter.provider) : all;
      },
      getDisabledModels: async () => structuredClone(disabledMap),
      disableModels: async (key, ids) => {
        disabledMap[key] = [...new Set([...(disabledMap[key] || []), ...ids])];
      },
      enableModels: async () => {},
      getAutoDisabled: async (key) => autoMap.get(key) || null,
      setAutoDisabled: async (key, val) => { autoMap.set(key, val); },
      removeAutoDisabled: async (key) => { autoMap.delete(key); },
    });

    assert.equal(summary.disabledProviders, 1);
    assert.deepEqual(disabledMap.beamapi, ["beam-1"]);
    assert.equal(disabledMap.activep, undefined);
  });
});
