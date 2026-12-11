// Automated tests: provider health diagnostics helpers (pure parts).
// Run: npm test   (node --test, no network or DB needed)
import { describe, it } from "node:test";
import assert from "node:assert/strict";

import {
  buildConnectionCurl,
  connectionHealthState,
  describeConnectionBaseUrl,
  getConnectionCooldowns,
  getTokenState,
  modelsUrlForBuiltin,
  originOf,
  summarizeProviderHealth,
} from "../src/lib/providers/health.js";

describe("provider health helpers", () => {
  it("normalizes a compatible base URL and reports the change", () => {
    const descriptor = describeConnectionBaseUrl({
      provider: "openai-compatible-chat-abc",
      providerSpecificData: { baseUrl: "https://api.example.com/v1/chat/completions/" },
    });
    assert.equal(descriptor.valid, true);
    assert.equal(descriptor.changed, true);
    assert.equal(descriptor.kind, "openai");
    assert.equal(descriptor.normalized, "https://api.example.com/v1");
    assert.equal(descriptor.chatUrl, "https://api.example.com/v1/chat/completions");
    assert.equal(descriptor.modelsUrl, "https://api.example.com/v1/models");
  });

  it("detects anthropic and embedding compatible nodes", () => {
    assert.equal(
      describeConnectionBaseUrl({
        provider: "anthropic-compatible-abc",
        providerSpecificData: { baseUrl: "https://api.example.com" },
      }).kind,
      "anthropic",
    );
    assert.equal(
      describeConnectionBaseUrl({
        provider: "custom-embedding-abc",
        providerSpecificData: { baseUrl: "https://api.example.com/v1" },
      }).kind,
      "embedding",
    );
  });

  it("reports a missing compatible base URL as invalid", () => {
    const descriptor = describeConnectionBaseUrl({
      provider: "openai-compatible-chat-abc",
      providerSpecificData: {},
    });
    assert.equal(descriptor.valid, false);
    assert.equal(descriptor.configured, "");
  });

  it("uses built-in catalog URLs as-is", () => {
    const descriptor = describeConnectionBaseUrl({ provider: "openai" });
    assert.equal(descriptor.valid, true);
    assert.equal(descriptor.changed, false);
    assert.equal(descriptor.kind, "builtin");
    assert.equal(descriptor.normalized, "https://api.openai.com/v1/chat/completions");
    assert.equal(descriptor.modelsUrl, "https://api.openai.com/v1/models");
  });

  it("derives /models from provider endpoints", () => {
    assert.equal(modelsUrlForBuiltin("https://api.anthropic.com/v1/messages"), "https://api.anthropic.com/v1/models");
    assert.equal(modelsUrlForBuiltin("https://generativelanguage.googleapis.com/v1beta/models"), "https://generativelanguage.googleapis.com/v1beta/models");
    assert.equal(modelsUrlForBuiltin("https://api.example.com/v1/"), "https://api.example.com/v1");
    assert.equal(modelsUrlForBuiltin(""), "");
  });

  it("reads origins and rejects non-URLs", () => {
    assert.equal(originOf("https://api.example.com/v1/chat/completions"), "https://api.example.com");
    assert.equal(originOf("local-device"), "");
    assert.equal(originOf(""), "");
  });

  it("classifies token expiry", () => {
    const now = Date.now();
    assert.equal(getTokenState({}, now).status, "none");
    assert.equal(getTokenState({ expiresAt: new Date(now - 60000).toISOString() }, now).expired, true);
    assert.equal(getTokenState({ expiresAt: new Date(now + 5 * 60000).toISOString() }, now).status, "expiring");
    assert.equal(getTokenState({ expiresAt: new Date(now + 60 * 60000).toISOString() }, now).status, "ok");
  });

  it("lists only active model cooldowns", () => {
    const now = Date.now();
    const cooldowns = getConnectionCooldowns({
      modelLock_gpt4: new Date(now + 60000).toISOString(),
      modelLock_old: new Date(now - 60000).toISOString(),
    }, now);
    assert.deepEqual(cooldowns.map((lock) => lock.model), ["gpt4"]);
  });

  it("rolls connection and provider health up", () => {
    const active = { testStatus: "active" };
    const error = { testStatus: "error" };
    assert.equal(connectionHealthState(active), "ok");
    assert.equal(connectionHealthState(error), "error");
    assert.equal(connectionHealthState({ testStatus: "active", expiresAt: new Date(0).toISOString() }), "error");
    assert.equal(summarizeProviderHealth([]), "unknown");
    assert.equal(summarizeProviderHealth([active, active]), "ok");
    assert.equal(summarizeProviderHealth([active, error]), "warning");
    assert.equal(summarizeProviderHealth([error, error]), "error");
  });

  it("builds a copy-safe cURL without the stored key", () => {
    const connection = {
      provider: "openai-compatible-chat-abc",
      apiKey: "sk-super-secret",
      defaultModel: "gpt-4o-mini",
      providerSpecificData: { baseUrl: "https://api.example.com/v1" },
    };
    const descriptor = describeConnectionBaseUrl(connection);
    const curl = buildConnectionCurl(connection, descriptor);
    assert.ok(curl.includes("https://api.example.com/v1/chat/completions"));
    assert.ok(curl.includes("$API_KEY"));
    assert.ok(!curl.includes("sk-super-secret"));
  });
});
