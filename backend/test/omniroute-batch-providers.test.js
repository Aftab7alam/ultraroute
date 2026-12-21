/**
 * Integration & contract tests for the OmniRoute parity batch (first 10 providers):
 *   1. qoder (Device OAuth + PAT)
 *   2. codebuddy (Device OAuth + API Key)
 *   3. xai (deduplicated OAuth + API Key)
 *   4. gitlab (OAuth PKCE + PAT + self-hosted SSRF guard)
 *   5. iflow (OAuth + cookie import + Bearer accessToken header fix)
 *   6. kiro (OAuth + tokenImport formalized)
 *   7. deepinfra (chat + embedding)
 *   8. sambanova (chat + embedding)
 *   9. novita (canonical /openai/v1 + embedding)
 *  10. scaleway (chat + embedding)
 *
 * All network calls are mocked and database operations use a throwaway temp SQLite dir.
 * Never touches live DATABASE_URL or real credentials.
 */
import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import module from "node:module";
import { fileURLToPath, pathToFileURL } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const backendRoot = path.resolve(__dirname, "..");
const srcRoot = path.join(backendRoot, "src");
const distRoot = path.join(backendRoot, "dist");

// Isolate DB tests in a throwaway SQLite directory — never mutate DATABASE_URL.
const tempDir = fs.mkdtempSync(path.join(os.tmpdir(), "ultraroute-omniroute-batch-"));
delete process.env.DATABASE_URL;
process.env.DATA_DIR = tempDir;

// Register @/ alias resolution so QoderExecutor & qoderModels load directly under plain node --test.
if (typeof module.registerHooks === "function") {
  module.registerHooks({
    resolve(specifier, context, nextResolve) {
      if (specifier.startsWith("@/")) {
        const target = path.join(srcRoot, specifier.slice(2));
        for (const candidate of [target, `${target}.js`, path.join(target, "index.js")]) {
          if (fs.existsSync(candidate)) {
            return { shortCircuit: true, url: pathToFileURL(candidate).href };
          }
        }
      }
      if (specifier.startsWith("open-sse/")) {
        const target = path.join(backendRoot, specifier);
        for (const candidate of [target, `${target}.js`, path.join(target, "index.js")]) {
          if (fs.existsSync(candidate)) {
            return { shortCircuit: true, url: pathToFileURL(candidate).href };
          }
        }
      }
      return nextResolve(specifier, context);
    },
  });
}

const { validateExternalBaseUrl } = await import("../src/lib/net/safeUrl.js");
const { isQoderPat, resolveQoderToken, QODER_USERINFO_URL } = await import("../src/lib/qoder/constants.js");
const { IFlowExecutor } = await import("../open-sse/executors/iflow.js");
const { QoderExecutor } = await import("../open-sse/executors/qoder.js");
const { resolveQoderModels, clearQoderCatalog } = await import("../open-sse/services/qoderModels.js");
const { PROVIDERS } = await import("../open-sse/config/providers.js");
const { getProviderModels } = await import("../open-sse/config/providerModels.js");
const { listProviders, getManifest, validateRegistry } = await import("../src/lib/oauth/registry.js");
const backendProviders = await import("../src/shared/constants/providers.js");
const frontendProviders = await import("../../frontend/src/shared/constants/providers.js");
const db = await import("../src/lib/db/driver.js");
const { createProviderConnection, getProviderConnections } = await import("../src/lib/localDb.js");
const distDbPath = path.join(distRoot, "lib/db/driver.js");
const distDb = fs.existsSync(distDbPath) ? await import(pathToFileURL(distDbPath).href) : null;

const originalFetch = globalThis.fetch;

test.after(async () => {
  globalThis.fetch = originalFetch;
  clearQoderCatalog();
  try { await distDb?.closeDb?.(); } catch {}
  try { await db.closeDb?.(); } catch {}
  fs.rmSync(tempDir, { recursive: true, force: true });
});

// Helper to build a mock Express-like req/res pair
function createMockRes() {
  return {
    statusCode: 200,
    body: null,
    status(code) { this.statusCode = code; return this; },
    json(payload) { this.body = payload; return this; },
  };
}

// ─── 1. Qoder (#1 priority): PAT detection, token resolution, non-DashScope guard ─

test("qoder: isQoderPat detects pt- prefix and resolveQoderToken prefers accessToken", () => {
  assert.equal(isQoderPat("pt-example-123"), true);
  assert.equal(isQoderPat("  pt-trimmed-456  "), true);
  assert.equal(isQoderPat("sk-dashscope-789"), false);
  assert.equal(isQoderPat("oauth-token"), false);
  assert.equal(isQoderPat(""), false);
  assert.equal(isQoderPat(null), false);

  assert.equal(resolveQoderToken({ accessToken: "oauth-tok", apiKey: "pt-fallback" }), "oauth-tok");
  assert.equal(resolveQoderToken({ apiKey: "  pt-only-tok  " }), "pt-only-tok");
  assert.equal(resolveQoderToken({}), "");
  assert.equal(resolveQoderToken(null), "");
});

test("qoder: QoderExecutor returns 401 with non-DashScope PAT hint when userId missing", async () => {
  let fetchCalled = false;
  globalThis.fetch = async (url) => {
    fetchCalled = true;
    throw new Error(`Unexpected upstream call to ${url}`);
  };

  const exec = new QoderExecutor();

  const missingToken = await exec.execute({
    model: "qoder/auto",
    body: { messages: [{ role: "user", content: "hi" }] },
    stream: true,
    credentials: { providerSpecificData: { userId: "u1" } },
  });
  assert.equal(missingToken.response.status, 401);
  const missingBody = await missingToken.response.json();
  assert.match(missingBody.error.message, /missing accessToken or PAT/i);

  const patNoUserId = await exec.execute({
    model: "qoder/auto",
    body: { messages: [{ role: "user", content: "hi" }] },
    stream: true,
    credentials: { apiKey: "pt-test-token-only", providerSpecificData: {} },
  });
  assert.equal(patNoUserId.response.status, 401);
  const patBody = await patNoUserId.response.json();
  assert.match(patBody.error.message, /openapi\.qoder\.sh\/api\/v1\/userinfo/i);
  assert.match(patBody.error.message, /unverified/i);
  assert.equal(patBody.error.message.includes("dashscope.aliyuncs.com"), false);
  assert.equal(fetchCalled, false, "executor must not touch upstream or DashScope without userId");
});

test("qoder: resolveQoderModels returns null without token or userId", async () => {
  let fetchCalled = false;
  globalThis.fetch = async () => {
    fetchCalled = true;
    throw new Error("Should not fetch");
  };

  assert.equal(await resolveQoderModels({}), null);
  assert.equal(await resolveQoderModels({ apiKey: "pt-abc" }), null);
  assert.equal(await resolveQoderModels({ providerSpecificData: { userId: "u1" } }), null);
  assert.equal(fetchCalled, false);
});

// ─── 2. Registry, dedup safety, backend/frontend parity ─────────────────────

test("registry: all 10 providers exist with no duplicates and byte-identical backend/frontend providers.js", () => {
  const beRaw = fs.readFileSync(path.join(srcRoot, "shared/constants/providers.js"), "utf8");
  const feRaw = fs.readFileSync(path.resolve(backendRoot, "../frontend/src/shared/constants/providers.js"), "utf8");
  assert.equal(beRaw, feRaw, "backend and frontend providers.js must remain byte-for-byte synced");

  // xAI must have a single identity in OAUTH_PROVIDERS (never duplicated in APIKEY_PROVIDERS).
  assert.ok(backendProviders.OAUTH_PROVIDERS.xai, "xai must be in OAUTH_PROVIDERS");
  assert.equal(backendProviders.APIKEY_PROVIDERS.xai, undefined, "xai must NOT be duplicated in APIKEY_PROVIDERS");
  assert.deepEqual(backendProviders.OAUTH_PROVIDERS.xai.authModes, ["oauth", "apikey"]);
  assert.ok(backendProviders.OAUTH_PROVIDERS.xai.endpointSupport.includes("imageToText"));
  assert.ok(backendProviders.OAUTH_PROVIDERS.xai.endpointSupport.includes("image"));

  // OAuth / dual-auth providers
  assert.deepEqual(backendProviders.AI_PROVIDERS.qoder.authModes, ["oauth", "apikey"]);
  assert.equal(backendProviders.AI_PROVIDERS.qoder.capabilityEvidence?.patChat, "Unknown");
  assert.deepEqual(backendProviders.AI_PROVIDERS.gitlab.authModes, ["oauth", "apikey"]);
  assert.deepEqual(backendProviders.AI_PROVIDERS.iflow.authModes, ["oauth", "cookie"]);
  assert.deepEqual(backendProviders.AI_PROVIDERS.kiro.authModes, ["oauth"]);
  assert.equal(backendProviders.AI_PROVIDERS.codebuddy.hasOAuth, true);

  // Activated API-key providers
  for (const id of ["deepinfra", "sambanova", "novita", "scaleway"]) {
    const p = backendProviders.APIKEY_PROVIDERS[id];
    assert.ok(p, `${id} must be active in APIKEY_PROVIDERS`);
    assert.equal(p.passthroughModels, true);
    assert.deepEqual(p.serviceKinds, ["llm", "embedding"]);
    assert.deepEqual(p.endpointSupport, ["chat", "embedding"]);
    assert.ok(p.embeddingConfig?.baseUrl, `${id} missing embeddingConfig.baseUrl`);
  }

  // Frontend mirrors backend
  assert.equal(frontendProviders.APIKEY_PROVIDERS.xai, undefined);
  assert.ok(frontendProviders.OAUTH_PROVIDERS.xai);
  for (const id of ["qoder", "codebuddy", "gitlab", "iflow", "kiro", "deepinfra", "sambanova", "novita", "scaleway"]) {
    assert.ok(frontendProviders.AI_PROVIDERS[id], `frontend AI_PROVIDERS missing ${id}`);
  }
});

test("oauth/registry: validateRegistry returns [] and manifests expose honest authMethods & capabilities", () => {
  assert.deepEqual(validateRegistry(), []);
  const ids = new Set(listProviders().map((m) => m.id));
  for (const id of ["qoder", "codebuddy", "xai", "gitlab", "iflow", "kiro"]) {
    assert.ok(ids.has(id), `OAuth registry missing ${id}`);
  }

  const qoder = getManifest("qoder");
  assert.ok(qoder.authMethods.includes("deviceCode"));
  assert.ok(qoder.authMethods.includes("apiKey"));
  assert.ok(qoder.authMethods.includes("pat"));
  assert.equal(qoder.capabilities.pat, true);
  assert.match(qoder.notice, /openapi\.qoder\.sh\/api\/v1\/userinfo/i);

  const gitlab = getManifest("gitlab");
  assert.ok(gitlab.authMethods.includes("tokenImport"));
  assert.ok(gitlab.authMethods.includes("apiKey"));
  assert.ok(gitlab.authMethods.includes("pat"));
  assert.equal(gitlab.capabilities.pat, true);

  const codebuddy = getManifest("codebuddy");
  assert.ok(codebuddy.authMethods.includes("apiKey"));
  assert.equal(codebuddy.capabilities.apiKey, true);

  const xai = getManifest("xai");
  assert.ok(xai.authMethods.includes("apiKey"));
  assert.equal(xai.capabilities.apiKey, true);

  const iflow = getManifest("iflow");
  assert.ok(iflow.authMethods.includes("cookieImport"));
  assert.equal(iflow.capabilities.cookieImport, true);

  const kiro = getManifest("kiro");
  assert.ok(kiro.authMethods.includes("tokenImport"));
  assert.equal(kiro.capabilities.tokenImport, true);
});

// ─── 3. Endpoint & model catalog classification ──────────────────────────────

test("endpoints & catalog: canonical Novita URL, explicit modelsUrl, and labeled chat/embedding evidence", () => {
  const expected = {
    novita: {
      baseUrl: "https://api.novita.ai/openai/v1/chat/completions",
      modelsUrl: "https://api.novita.ai/openai/v1/models",
      embedId: "baai/bge-m3",
    },
    scaleway: {
      baseUrl: "https://api.scaleway.ai/v1/chat/completions",
      modelsUrl: "https://api.scaleway.ai/v1/models",
      embedId: "bge-multilingual-gemma2",
    },
    deepinfra: {
      baseUrl: "https://api.deepinfra.com/v1/openai/chat/completions",
      modelsUrl: "https://api.deepinfra.com/v1/openai/models",
      embedId: "Qwen/Qwen3-Embedding-8B",
    },
    sambanova: {
      baseUrl: "https://api.sambanova.ai/v1/chat/completions",
      modelsUrl: "https://api.sambanova.ai/v1/models",
      embedId: null,
    },
  };

  for (const [id, spec] of Object.entries(expected)) {
    const cfg = PROVIDERS[id];
    assert.ok(cfg, `PROVIDERS missing ${id}`);
    assert.equal(cfg.baseUrl, spec.baseUrl);
    assert.equal(cfg.modelsUrl, spec.modelsUrl);
    assert.equal(cfg.authHeader, "bearer");
    assert.equal(cfg.unknownKindDefault, "unknown");
    assert.equal(cfg.baseUrl.includes("/v3/openai"), false, `${id} must not use legacy /v3/openai`);

    const models = getProviderModels(id);
    assert.ok(models.length > 0, `${id} should have static catalog entries`);
    for (const m of models) {
      if (m.type === "embedding") {
        assert.equal(m.evidence, "provider-declared", `${id}:${m.id} embedding should be provider-declared`);
      } else {
        assert.equal(m.evidence, "catalog", `${id}:${m.id} chat model should be catalog`);
      }
    }
    if (spec.embedId) {
      assert.ok(
        models.some((m) => m.id === spec.embedId && m.type === "embedding" && m.evidence === "provider-declared"),
        `${id} missing declared embedding model ${spec.embedId}`,
      );
    }
  }
});

// ─── 4. Security: SSRF guard & IFlowExecutor accessToken Bearer header ───────

test("security: validateExternalBaseUrl allows public https hosts and blocks private/loopback/credentials", () => {
  assert.deepEqual(validateExternalBaseUrl("https://gitlab.com/"), {
    ok: true,
    baseUrl: "https://gitlab.com",
  });
  assert.deepEqual(validateExternalBaseUrl("https://git.company.example/gitlab/"), {
    ok: true,
    baseUrl: "https://git.company.example/gitlab",
  });
  assert.deepEqual(validateExternalBaseUrl("", "https://gitlab.com"), {
    ok: true,
    baseUrl: "https://gitlab.com",
  });

  const blocked = [
    "http://127.0.0.1",
    "http://127.0.0.1:8080",
    "http://localhost/api/v4",
    "http://sub.localhost",
    "http://printer.local",
    "http://169.254.169.254/latest/meta-data",
    "http://10.0.0.1",
    "http://172.16.0.5",
    "http://192.168.1.10",
    "http://0.0.0.0",
    "http://[::1]",
    "http://[::ffff:127.0.0.1]",
    "http://[::ffff:7f00:1]",
    "http://[::ffff:169.254.169.254]",
    "http://[fe80::1]",
    "http://[fc00::1]",
    "http://[fd12::1]",
    "ftp://gitlab.com",
    "https://user:pass@gitlab.com",
    "not-a-url",
  ];
  for (const url of blocked) {
    assert.equal(validateExternalBaseUrl(url).ok, false, `Expected blocked URL: ${url}`);
  }
});

test("iflow: buildHeaders sends Authorization Bearer and HMAC signature for OAuth-only accessToken", () => {
  const exec = new IFlowExecutor();
  const headers = exec.buildHeaders({ accessToken: "oauth-iflow-token-xyz" }, true);
  assert.equal(headers.Authorization, "Bearer oauth-iflow-token-xyz");
  assert.ok(headers["x-iflow-signature"] && headers["x-iflow-signature"].length === 64);
  assert.equal(headers.Accept, "text/event-stream");

  const apiKeyHeaders = exec.buildHeaders({ apiKey: "api-iflow-key-abc" }, false);
  assert.equal(apiKeyHeaders.Authorization, "Bearer api-iflow-key-abc");
  assert.ok(apiKeyHeaders["x-iflow-signature"] && apiKeyHeaders["x-iflow-signature"].length === 64);
});

// ─── 5. Route handlers (mocked fetch + isolated SQLite) ──────────────────────

const providersRoutePath = path.join(distRoot, "routes/providers/route.js");
const validateRoutePath = path.join(distRoot, "routes/providers/validate/route.js");
const hasCompiledRoutes = fs.existsSync(providersRoutePath) && fs.existsSync(validateRoutePath);

test("routes: POST/GET /api/providers accepts Qoder PAT, tags authKind=pat, and masks secrets", { skip: !hasCompiledRoutes && "backend/dist not built yet" }, async () => {
  const { GET, POST_handler } = await import(pathToFileURL(providersRoutePath).href);

  // Create Qoder PAT connection
  const createRes = createMockRes();
  await POST_handler({
    body: {
      provider: "qoder",
      apiKey: "pt-super-secret-pat-value",
      name: "Qoder PAT Test",
    },
  }, createRes);
  assert.equal(createRes.statusCode, 201);
  assert.equal(createRes.body.connection.provider, "qoder");
  assert.equal(createRes.body.connection.providerSpecificData.authKind, "pat");
  assert.equal(createRes.body.connection.apiKey, undefined);
  assert.equal(createRes.body.connection.accessToken, undefined);
  assert.equal(createRes.body.connection.refreshToken, undefined);
  assert.equal(createRes.body.connection.idToken, undefined);
  assert.equal(createRes.body.connection.cookie, undefined);

  // Seed a connection with cookie field and verify GET masks it too
  await createProviderConnection({
    provider: "iflow",
    authType: "cookie",
    name: "iFlow Cookie Test",
    cookie: "session=super-secret-cookie",
    accessToken: "secret-access",
    refreshToken: "secret-refresh",
    idToken: "secret-id",
    isActive: true,
    testStatus: "unknown",
  });

  const listRes = createMockRes();
  await GET({}, listRes);
  assert.equal(listRes.statusCode, 200);
  const serialized = JSON.stringify(listRes.body);
  assert.equal(serialized.includes("pt-super-secret-pat-value"), false, "PAT leaked in GET /api/providers");
  assert.equal(serialized.includes("session=super-secret-cookie"), false, "cookie leaked in GET /api/providers");
  assert.equal(serialized.includes("secret-access"), false, "accessToken leaked in GET /api/providers");
  assert.equal(serialized.includes("secret-refresh"), false, "refreshToken leaked in GET /api/providers");
  assert.equal(serialized.includes("secret-id"), false, "idToken leaked in GET /api/providers");

  // Confirm DB itself kept the connection record intact
  const storedQoder = await getProviderConnections({ provider: "qoder" });
  assert.equal(storedQoder.length, 1);
  assert.equal(storedQoder[0].providerSpecificData.authKind, "pat");
});

test("routes: POST /api/providers/validate handles qoder, codebuddy, gitlab SSRF, iflow, and kiro", { skip: !hasCompiledRoutes && "backend/dist not built yet" }, async () => {
  const { POST_handler } = await import(pathToFileURL(validateRoutePath).href);

  const seenUrls = [];
  globalThis.fetch = async (url) => {
    const s = String(url);
    seenUrls.push(s);
    if (s === QODER_USERINFO_URL) {
      return new Response(JSON.stringify({ user_id: "q-user-1", email: "dev@qoder.test", name: "Dev" }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    }
    if (s === "https://www.codebuddy.ai/v2/chat/completions") {
      return new Response(JSON.stringify({ id: "cb-1" }), { status: 200 });
    }
    if (s === "https://gitlab.com/api/v4/user") {
      return new Response(JSON.stringify({ id: 42 }), { status: 200 });
    }
    if (s.startsWith("https://iflow.cn/api/oauth/getUserInfo?accessToken=")) {
      return new Response(JSON.stringify({ ok: true }), { status: 200 });
    }
    throw new Error(`Unexpected fetch URL: ${s}`);
  };

  // Qoder PAT -> hits openapi.qoder.sh/api/v1/userinfo, never DashScope
  const qRes = createMockRes();
  await POST_handler({ body: { provider: "qoder", apiKey: "pt-validate-123" } }, qRes);
  assert.equal(qRes.body.valid, true);
  assert.equal(qRes.body.keyVerified, true);
  assert.deepEqual(qRes.body.profile, { userId: "q-user-1", email: "dev@qoder.test", name: "Dev" });
  assert.equal(seenUrls.some((u) => u.includes("dashscope")), false);

  // CodeBuddy
  const cbRes = createMockRes();
  await POST_handler({ body: { provider: "codebuddy", apiKey: "cb-key-123" } }, cbRes);
  assert.equal(cbRes.body.valid, true);

  // GitLab rejects loopback baseUrl before fetching
  const glBlocked = createMockRes();
  await POST_handler({
    body: { provider: "gitlab", apiKey: "glpat-123", providerSpecificData: { baseUrl: "http://127.0.0.1:9999" } },
  }, glBlocked);
  assert.equal(glBlocked.statusCode, 400);
  assert.equal(glBlocked.body.valid, false);
  assert.equal(seenUrls.some((u) => u.includes("127.0.0.1")), false);

  // GitLab allows default gitlab.com
  const glOk = createMockRes();
  await POST_handler({ body: { provider: "gitlab", apiKey: "glpat-123" } }, glOk);
  assert.equal(glOk.body.valid, true);

  // iFlow
  const ifRes = createMockRes();
  await POST_handler({ body: { provider: "iflow", apiKey: "iflow-tok-123" } }, ifRes);
  assert.equal(ifRes.body.valid, true);

  // Kiro directs user to OAuth / token import
  const kiroRes = createMockRes();
  await POST_handler({ body: { provider: "kiro", apiKey: "not-supported" } }, kiroRes);
  assert.equal(kiroRes.statusCode, 400);
  assert.equal(kiroRes.body.valid, false);
  assert.match(kiroRes.body.error, /OAuth|token import/i);
});
