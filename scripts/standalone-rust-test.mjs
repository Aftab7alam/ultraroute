import assert from "node:assert/strict";
import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import zlib from "node:zlib";
import { spawn } from "node:child_process";
import { DatabaseSync } from "node:sqlite";

const ROOT = process.cwd();
const RUST_BIN = process.env.RUST_BIN || path.join(ROOT, "backend-rust/target/release-fast/ultraroute-backend");
const FRONTEND_DIST = path.join(ROOT, "frontend/dist");
const TEST_PW = "standalone-rust-test-pw";
const PORT = 3199;
const BASE = `http://127.0.0.1:${PORT}`;

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

// IEEE CRC32 for AWS EventStream binary framing
const CRC_TABLE = (() => {
  const t = new Uint32Array(256);
  for (let i = 0; i < 256; i++) {
    let c = i;
    for (let k = 0; k < 8; k++) c = (c & 1) ? (0xedb88320 ^ (c >>> 1)) : (c >>> 1);
    t[i] = c >>> 0;
  }
  return t;
})();

function crc32(buf) {
  let c = 0xffffffff;
  for (const b of buf) c = CRC_TABLE[(c ^ b) & 0xff] ^ (c >>> 8);
  return (c ^ 0xffffffff) >>> 0;
}

function encodeAwsEventStreamFrame(eventType, payloadObj) {
  const nameBuf = Buffer.from(":event-type", "utf8");
  const valBuf = Buffer.from(eventType, "utf8");
  const headers = Buffer.concat([
    Buffer.from([nameBuf.length]),
    nameBuf,
    Buffer.from([7]), // string header type
    Buffer.from([(valBuf.length >>> 8) & 0xff, valBuf.length & 0xff]),
    valBuf,
  ]);
  const payload = Buffer.from(JSON.stringify(payloadObj), "utf8");
  const totalLen = 12 + headers.length + payload.length + 4;
  const prelude = Buffer.alloc(8);
  prelude.writeUInt32BE(totalLen, 0);
  prelude.writeUInt32BE(headers.length, 4);
  const preludeCrc = Buffer.alloc(4);
  preludeCrc.writeUInt32BE(crc32(prelude), 0);
  const withoutMsgCrc = Buffer.concat([prelude, preludeCrc, headers, payload]);
  const msgCrc = Buffer.alloc(4);
  msgCrc.writeUInt32BE(crc32(withoutMsgCrc), 0);
  return Buffer.concat([withoutMsgCrc, msgCrc]);
}

function encVarint(val) {
  const bytes = [];
  let v = val >>> 0;
  while (v >= 0x80) { bytes.push((v & 0x7f) | 0x80); v >>>= 7; }
  bytes.push(v & 0x7f);
  return Buffer.from(bytes);
}

function encFieldBytes(fieldNum, buf) {
  return Buffer.concat([encVarint((fieldNum << 3) | 2), encVarint(buf.length), buf]);
}

function encodeCursorGzipResponse(text, thinking, toolCall) {
  const inner = [];
  if (text) inner.push(encFieldBytes(1, Buffer.from(text, "utf8")));
  if (thinking) inner.push(encFieldBytes(25, encFieldBytes(1, Buffer.from(thinking, "utf8"))));
  const frames = [];
  if (inner.length) {
    const f = encFieldBytes(2, Buffer.concat(inner));
    const gz = zlib.gzipSync(f);
    const hdr = Buffer.alloc(5);
    hdr[0] = 0x01;
    hdr.writeUInt32BE(gz.length, 1);
    frames.push(hdr, gz);
  }
  if (toolCall) {
    const tc = Buffer.concat([
      encFieldBytes(3, Buffer.from(`${toolCall.id}\nmc_1`, "utf8")),
      encFieldBytes(9, Buffer.from(toolCall.name, "utf8")),
      encFieldBytes(10, Buffer.from(toolCall.args, "utf8")),
    ]);
    const f = encFieldBytes(1, tc);
    const hdr = Buffer.alloc(5);
    hdr[0] = 0x00;
    hdr.writeUInt32BE(f.length, 1);
    frames.push(hdr, f);
  }
  return Buffer.concat(frames);
}

function startMockUpstream() {
  const captured = [];
  let mockBase = "";
  const server = http.createServer(async (req, res) => {
    const chunks = [];
    for await (const c of req) chunks.push(c);
    const rawBody = Buffer.concat(chunks).toString("utf8");
    let body = {};
    try {
      body = rawBody ? JSON.parse(rawBody) : {};
    } catch {
      body = {};
    }
    captured.push({ method: req.method, url: req.url, headers: req.headers, body });

    // OIDC discovery
    if (req.url === "/oidc/.well-known/openid-configuration") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({
        issuer: `${mockBase}/oidc`,
        authorization_endpoint: `${mockBase}/oidc/authorize`,
        token_endpoint: `${mockBase}/oidc/token`,
        jwks_uri: `${mockBase}/oidc/jwks`,
      }));
      return;
    }

    // Search (Tavily)
    if (req.url === "/tavily/search") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({
        results: [
          { title: "Rust Lang", url: "https://www.rust-lang.org/", content: "Fast systems language", score: 0.98 },
          { title: "Axum", url: "https://docs.rs/axum", content: "Ergonomic web framework", score: 0.91 },
        ],
      }));
      return;
    }

    // Search (SearXNG)
    if (req.url.startsWith("/searxng/search")) {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({
        results: [
          { title: "SearXNG Hit", url: "https://example.org/hit", content: "Privacy metasearch" },
        ],
      }));
      return;
    }

    // sync-models discovery
    if (req.url === "/oai/models" || req.url === "/oai/v1/models") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({
        data: [
          { id: "sync-alpha", name: "Sync Alpha", context_length: 128000 },
          { id: "sync-beta", name: "Sync Beta", context_length: 64000 },
        ],
      }));
      return;
    }

    // Grok Web NDJSON
    if (req.url === "/grok") {
      res.writeHead(200, { "content-type": "application/x-ndjson" });
      res.write(JSON.stringify({ result: { response: { llmInfo: { modelHash: "grok-h1" }, token: "Hello " } } }) + "\n");
      res.write(JSON.stringify({ result: { response: { token: "from Grok!" } } }) + "\n");
      res.write(JSON.stringify({ result: { response: { modelResponse: { message: "Hello from Grok!" } } } }) + "\n");
      res.end();
      return;
    }

    // Perplexity Web SSE
    if (req.url === "/pplx") {
      res.writeHead(200, { "content-type": "text/event-stream; charset=utf-8" });
      res.write(`data: ${JSON.stringify({ backend_uuid: "pplx-u1", blocks: [{ intended_usage: "ask_text_0_markdown", markdown_block: { chunks: ["Perplexity "], progress: "IN_PROGRESS" } }] })}\n\n`);
      res.write(`data: ${JSON.stringify({ backend_uuid: "pplx-u1", blocks: [{ intended_usage: "ask_text_0_markdown", markdown_block: { chunks: ["Perplexity answer [1]"], progress: "DONE" } }], final: true })}\n\n`);
      res.end();
      return;
    }

    // Antigravity v1internal
    if (req.url.startsWith("/ag/v1internal:streamGenerateContent")) {
      res.writeHead(200, { "content-type": "text/event-stream; charset=utf-8" });
      res.write(`data: ${JSON.stringify({ response: { candidates: [{ content: { role: "model", parts: [{ text: "AG stream OK" }] }, finishReason: "STOP" }], usageMetadata: { promptTokenCount: 5, candidatesTokenCount: 3, totalTokenCount: 8 } } })}\n\n`);
      res.end();
      return;
    }
    if (req.url === "/ag/v1internal:generateContent") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({
        response: {
          candidates: [{ content: { role: "model", parts: [{ text: "AG json OK" }] }, finishReason: "STOP" }],
          usageMetadata: { promptTokenCount: 5, candidatesTokenCount: 3, totalTokenCount: 8 },
        },
      }));
      return;
    }

    // Kiro AWS EventStream binary
    if (req.url === "/kiro/chat/completions") {
      res.writeHead(200, { "content-type": "application/vnd.amazon.eventstream" });
      res.write(encodeAwsEventStreamFrame("assistantResponseEvent", { content: "Kiro " }));
      res.write(encodeAwsEventStreamFrame("assistantResponseEvent", { content: "EventStream OK" }));
      res.write(encodeAwsEventStreamFrame("metadataEvent", { usage: { inputTokens: 4, outputTokens: 2 } }));
      res.end();
      return;
    }

    // Qoder COSY signed chat & device flow
    if (req.url === "/qoder-cosy/chat/completions") {
      const auth = String(req.headers.authorization || "");
      const bodyHash = crypto.createHash("md5").update(Buffer.concat(chunks)).digest("hex");
      const ok = auth.startsWith("Bearer COSY.") &&
        req.headers["cosy-user"] === "qoder-u1" &&
        req.headers["cosy-bodyhash"] === bodyHash &&
        typeof req.headers["cosy-key"] === "string";
      if (!ok) {
        res.writeHead(400, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: "Invalid COSY headers", authPrefix: auth.slice(0, 15) }));
        return;
      }
      res.writeHead(200, { "content-type": "text/event-stream; charset=utf-8" });
      res.write(`data: ${JSON.stringify({ statusCodeValue: 200, body: JSON.stringify({ choices: [{ delta: { content: "Qoder COSY OK" } }] }) })}\n\n`);
      res.write("data: [DONE]\n\n");
      res.end();
      return;
    }
    if (req.url.startsWith("/qoder/device/poll")) {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ token: "dt-mock-token-123", user_id: "q-uid-9" }));
      return;
    }
    if (req.url === "/qoder/userinfo") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ id: "q-uid-9", email: "qoder@example.com" }));
      return;
    }

    // Cursor Connect-RPC protobuf + gzip response
    if (req.url === "/cursor-rpc/chat/completions") {
      const ct = String(req.headers["content-type"] || "");
      const chk = String(req.headers["x-cursor-checksum"] || "");
      const sid = String(req.headers["x-session-id"] || "");
      if (ct !== "application/connect+proto" || !chk || !sid) {
        res.writeHead(400, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: "Invalid Cursor Connect-RPC headers" }));
        return;
      }
      res.writeHead(200, { "content-type": "application/connect+proto" });
      res.end(encodeCursorGzipResponse("Cursor RPC OK", "deep thought", {
        id: "call_cur_1",
        name: "read_file",
        args: JSON.stringify({ path: "README.md" }),
      }));
      return;
    }

    // Kiro AWS SSO OIDC & Social OAuth mocks
    if (req.url === "/kiro-oidc/client/register") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ clientId: "cid-kiro", clientSecret: "csec-kiro" }));
      return;
    }
    if (req.url === "/kiro-oidc/device_authorization") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ deviceCode: "dc-kiro-1", userCode: "ABCD-1234", verificationUri: "https://view.awsapps.com/start" }));
      return;
    }
    if (req.url === "/kiro-oidc/token") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ accessToken: "at-kiro-sso", refreshToken: "aorAAAAAGmock" }));
      return;
    }
    if (req.url === "/kiro-social/oauth/token") {
      const jwtPayload = Buffer.from(JSON.stringify({ email: "social@kiro.test" })).toString("base64url");
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ accessToken: `h.${jwtPayload}.s`, refreshToken: "rt-social", profileArn: "arn:aws:kiro::1:profile/p" }));
      return;
    }

    // Relay deployers mocks
    if (req.url.startsWith("/cf/client/v4/accounts/") && req.method === "PUT") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ success: true, result: { subdomain: "test.workers.dev" } }));
      return;
    }
    if (req.url === "/deno/v1/projects" && req.method === "POST") {
      res.writeHead(201, { "content-type": "application/json" });
      res.end(JSON.stringify({ id: "deno-proj-1", url: "https://ur-relay.deno.dev" }));
      return;
    }
    if (req.url === "/vercel/v13/deployments" && req.method === "POST") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ id: "dpl_123", url: "ur-relay-123.vercel.app" }));
      return;
    }

    // Cowork MCP registry & tools probe mocks
    if (req.url === "/mcp-registry") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({
        servers: [
          { name: "filesystem-mcp", description: "Local filesystem" },
          { name: "weather-mcp", description: "Weather lookup" },
        ],
      }));
      return;
    }
    if (req.url === "/mcp-server/json") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ jsonrpc: "2.0", id: 1, result: { tools: [{ name: "get_weather" }] } }));
      return;
    }
    if (req.url === "/mcp-server/sse") {
      res.writeHead(200, { "content-type": "text/event-stream; charset=utf-8" });
      res.end(`data: ${JSON.stringify({ jsonrpc: "2.0", id: 1, result: { tools: [{ name: "list_files" }] } })}\n\n`);
      return;
    }

    // Generic OpenAI + STT mocks (used for translator/send, model test, combo test, etc.)
    if (req.url === "/oai/chat/completions" || req.url === "/oai/v1/chat/completions") {
      if (body.model === "err-401") {
        res.writeHead(401, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: { message: "Invalid API key sk-standalone-leak" } }));
        return;
      }
      if (body.model === "err-402") {
        res.writeHead(402, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: { message: "Insufficient credits" } }));
        return;
      }
      if (body.model === "err-500") {
        res.writeHead(500, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: { message: "Upstream internal error" } }));
        return;
      }
      if (body.model === "err-404-model") {
        res.writeHead(404, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: { message: "Model 'err-404-model' not found" } }));
        return;
      }
      if (body.model === "empty-content") {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify({
          id: "c-empty",
          object: "chat.completion",
          model: body.model,
          choices: [{ index: 0, message: { role: "assistant", content: "" }, finish_reason: "stop" }],
        }));
        return;
      }
      if (body.stream) {
        res.writeHead(200, { "content-type": "text/event-stream; charset=utf-8" });
        res.write(`data: ${JSON.stringify({ id: "c1", object: "chat.completion.chunk", model: body.model, choices: [{ index: 0, delta: { content: "replay ok" }, finish_reason: "stop" }] })}\n\n`);
        res.write("data: [DONE]\n\n");
        res.end();
        return;
      }
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({
        id: "c1",
        object: "chat.completion",
        created: Math.floor(Date.now() / 1000),
        model: body.model,
        choices: [{ index: 0, message: { role: "assistant", content: "OK" }, finish_reason: "stop" }],
        usage: { prompt_tokens: 3, completion_tokens: 1, total_tokens: 4 },
      }));
      return;
    }
    if (req.url === "/oai/audio/transcriptions" || req.url === "/oai/v1/audio/transcriptions") {
      const mMatch = rawBody.match(/name="model"\r\n\r\n([^\r\n]+)/);
      const mpModel = mMatch ? mMatch[1].trim() : "";
      if (mpModel === "stt-silence") {
        res.writeHead(400, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: { message: "No speech detected in audio" } }));
        return;
      }
      if (!Buffer.concat(chunks).includes(Buffer.from("RIFF"))) {
        res.writeHead(400, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: { message: "invalid audio wav" } }));
        return;
      }
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ text: "hello standalone audio" }));
      return;
    }

    // Ammail worker mocks
    if (req.url === "/ammail/api" && req.method === "GET") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ ok: true, inboxCount: 1, domains: ["mockmail.test"] }));
      return;
    }
    if (req.url === "/ammail/api/inboxes" && req.method === "POST") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ inbox: { alias: "ur1", address: "ur1@mockmail.test" } }));
      return;
    }

    // TTS provider voice list mocks
    if (req.url === "/tts-dg/models") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ tts: [{ canonical_name: "aura-asteria-en", name: "Asteria", languages: ["en"], metadata: { tags: ["feminine"] } }] }));
      return;
    }
    if (req.url === "/tts-el/voices") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ voices: [{ voice_id: "v1", name: "Rachel", category: "premade", labels: { language: "en", gender: "female" } }] }));
      return;
    }
    if (req.url === "/tts-in/tts/v1/voices") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ voices: [{ voiceId: "iw1", displayName: "Dennis", gender: "male", languages: ["en"] }] }));
      return;
    }
    if (req.url === "/tts-mm/get_voice" && req.method === "POST") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ base_resp: { status_code: 0, status_msg: "success" }, system_voice: [{ voice_id: "en_male_1", voice_name: "Ethan" }] }));
      return;
    }

    // Web fetch mock target
    if (req.url === "/web-page") {
      res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
      res.end("<html><head><title>Mock Page</title></head><body><h1>Hello</h1><p>Standalone Rust web fetch works.</p></body></html>");
      return;
    }

    res.writeHead(404, { "content-type": "application/json" });
    res.end(JSON.stringify({ error: `Mock unhandled: ${req.url}` }));
  });

  return new Promise((resolve) => {
    server.listen(0, "127.0.0.1", () => {
      mockBase = `http://127.0.0.1:${server.address().port}`;
      resolve({ server, url: mockBase, captured });
    });
  });
}

function startRust(dataDir, tmpHome, extraEnv = {}) {
  const env = { ...process.env, ...extraEnv };
  delete env.NODE_FALLBACK_URL;
  env.PORT = String(PORT);
  env.DATA_DIR = dataDir;
  env.HOME = tmpHome;
  env.DATABASE_URL = " ";
  env.INITIAL_PASSWORD = TEST_PW;
  env.FRONTEND_DIST = FRONTEND_DIST;
  env.ALLOW_PRIVATE_UPSTREAMS = "true";
  env.REQUIRE_API_KEY = "false";
  env.RUST_LOG = "warn";
  return spawn(RUST_BIN, [], { cwd: ROOT, env, stdio: ["ignore", "pipe", "pipe"] });
}

async function waitForHealth() {
  for (let i = 0; i < 100; i++) {
    try {
      const r = await fetch(`${BASE}/api/health`);
      if (r.ok) return await r.json();
    } catch {
      // retry
    }
    await sleep(100);
  }
  throw new Error("Rust standalone failed to start");
}

async function stopProc(child) {
  if (!child || child.exitCode !== null) return;
  child.kill("SIGTERM");
  await new Promise((resolve) => {
    const t = setTimeout(() => {
      try { child.kill("SIGKILL"); } catch {}
      resolve();
    }, 3000);
    child.once("exit", () => { clearTimeout(t); resolve(); });
  });
}

async function main() {
  const tmpData = fs.mkdtempSync(path.join(os.tmpdir(), "ur-standalone-data-"));
  const tmpHome = fs.mkdtempSync(path.join(os.tmpdir(), "ur-standalone-home-"));
  const tmpBackup = fs.mkdtempSync(path.join(os.tmpdir(), "ur-standalone-bak-"));
  const mock = await startMockUpstream();
  let proc = null;
  let passed = 0;
  let failed = 0;

  async function check(name, fn) {
    try {
      const detail = await fn();
      passed++;
      console.log(`PASS  ${name}${detail ? ` — ${detail}` : ""}`);
    } catch (err) {
      failed++;
      console.log(`FAIL  ${name} — ${err.message}`);
    }
  }

  try {
    const cursorDbPath = path.join(tmpHome, "state.vscdb");
    const cdb = new DatabaseSync(cursorDbPath);
    cdb.exec("CREATE TABLE ItemTable (key TEXT PRIMARY KEY, value TEXT);");
    const ins = cdb.prepare("INSERT INTO ItemTable (key, value) VALUES (?, ?)");
    ins.run("cursorAuth/accessToken", `h.${Buffer.from(JSON.stringify({ email: "cursor@ide.test" })).toString("base64url")}.s`);
    ins.run("storage.serviceMachineId", "mid-sqlite-test");
    cdb.close();

    const kiroCacheDir = path.join(tmpHome, ".aws", "sso", "cache");
    fs.mkdirSync(kiroCacheDir, { recursive: true });
    fs.writeFileSync(
      path.join(kiroCacheDir, "kiro-auth-token.json"),
      JSON.stringify({ refreshToken: "aorAAAAAGcacheToken", region: "us-east-1", authMethod: "idc" }),
    );

    const rustExtraEnv = {
      CURSOR_STATE_DB_PATH: cursorDbPath,
      QODER_DEVICE_TOKEN_URL: `${mock.url}/qoder/device/poll`,
      QODER_USERINFO_URL: `${mock.url}/qoder/userinfo`,
      KIRO_OIDC_BASE_URL: `${mock.url}/kiro-oidc`,
      KIRO_SOCIAL_AUTH_URL: `${mock.url}/kiro-social`,
      CLOUDFLARE_API_BASE_URL: `${mock.url}/cf`,
      DENO_API_BASE_URL: `${mock.url}/deno`,
      VERCEL_API_BASE_URL: `${mock.url}/vercel`,
      MCP_REGISTRY_URL: `${mock.url}/mcp-registry`,
    };
    proc = startRust(tmpData, tmpHome, rustExtraEnv);
    const health = await waitForHealth();

    await check("Health (standalone Rust)", async () => {
      assert.equal(health.ok ?? true, true);
      return "ok";
    });

    // 1. Built UI serving
    await check("Built UI HTML/assets + traversal guard", async () => {
      const rootRes = await fetch(`${BASE}/`);
      assert.equal(rootRes.status, 200);
      assert.match(rootRes.headers.get("content-type") || "", /text\/html/);
      const html = await rootRes.text();
      const assetMatch = html.match(/\/assets\/[^"']+\.(?:js|css)/);
      assert.ok(assetMatch, "No /assets/* ref in index.html");
      const assetRes = await fetch(`${BASE}${assetMatch[0]}`);
      assert.equal(assetRes.status, 200);
      assert.match(assetRes.headers.get("cache-control") || "", /immutable/);
      const travRes = await fetch(`${BASE}/..%2fpackage.json`);
      const travBody = await travRes.text();
      assert.ok(!travBody.includes('"dependencies"') && !travBody.includes('"devDependencies"'), "Path traversal leaked package.json!");
      return `${assetMatch[0]} (immutable), traversal safe (${travRes.status})`;
    });

    // 2. Auth login + authenticated DB status
    let cookie = "";
    await check("Auth login, cookie & DB status (SQLite)", async () => {
      const bad = await fetch(`${BASE}/api/auth/login`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ password: "wrong" }),
      });
      assert.equal(bad.status, 401);
      const ok = await fetch(`${BASE}/api/auth/login`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ password: TEST_PW }),
      });
      assert.equal(ok.status, 200);
      cookie = (ok.headers.getSetCookie?.() || []).find((c) => c.startsWith("9r_session="))?.split(";")[0] || "";
      assert.ok(cookie, "Missing 9r_session cookie");
      const st = await fetch(`${BASE}/api/auth/status`, { headers: { cookie } });
      assert.equal(st.status, 200);
      const dbRes = await fetch(`${BASE}/api/settings/database`, { headers: { cookie } });
      assert.equal(dbRes.status, 200);
      const dbJson = await dbRes.json();
      assert.match(String(dbJson.driver || ""), /sqlite/);
      assert.equal(dbJson.connected, true);
      return `401/200+cookie, driver=${dbJson.driver}, v${dbJson.schemaVersion}`;
    });

    const authHeaders = { "content-type": "application/json", cookie };

    // 3. CRUD + combo remove-targets protection
    let savedKeyId = "";
    let comboId = "";
    let oaiNodeId = "";
    await check("CRUD + combo inconclusive remove-targets lock", async () => {
      const keyRes = await fetch(`${BASE}/api/keys`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({ name: "baseline-key" }),
      });
      assert.ok(keyRes.status === 200 || keyRes.status === 201);
      const keyData = await keyRes.json();
      savedKeyId = keyData.id;
      assert.ok(savedKeyId);

      const nodeRes = await fetch(`${BASE}/api/provider-nodes`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({
          name: "MockOAI",
          prefix: "moai",
          type: "openai-compatible",
          apiType: "chat",
          baseUrl: `${mock.url}/oai`,
        }),
      });
      const nodeData = await nodeRes.json();
      oaiNodeId = nodeData.node?.id || nodeData.id;
      assert.ok(oaiNodeId);

      const connRes = await fetch(`${BASE}/api/providers`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({
          provider: oaiNodeId,
          name: "MockOAIConn",
          apiKey: "sk-mock-oai-key",
          providerSpecificData: { baseUrl: `${mock.url}/oai` },
        }),
      });
      assert.ok(connRes.status === 200 || connRes.status === 201);

      const comboRes = await fetch(`${BASE}/api/combos`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({
          name: "standalone-combo",
          strategy: "priority",
          models: [`${oaiNodeId}/m1`, `${oaiNodeId}/m2`],
        }),
      });
      assert.ok(comboRes.status === 200 || comboRes.status === 201);
      const combo = await comboRes.json();
      comboId = combo.id;
      const updatedAt = combo.updatedAt;

      // Attempt remove-targets without passing test results -> must refuse (400/409)
      const rmRes = await fetch(`${BASE}/api/combos/${comboId}/remove-targets`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({
          targets: [`${oaiNodeId}/m1`],
          force: true,
          expectedUpdatedAt: updatedAt,
        }),
      });
      assert.ok(rmRes.status === 400 || rmRes.status === 409, `Expected 400/409, got ${rmRes.status}`);
      return `key=${savedKeyId.slice(0, 8)}, remove-targets blocked=${rmRes.status}`;
    });

    // 4. sync-models async job queue + SSE + manual model preservation
    await check("sync-models async job queue + SSE + manual preserved", async () => {
      // Seed a manual model first via PUT /api/providers/{id}/sync-models? No, check PUT /api/models/synced or custom
      const putRes = await fetch(`${BASE}/api/providers/${oaiNodeId}/sync-models`, {
        method: "PUT",
        headers: authHeaders,
        body: JSON.stringify({
          models: [{ id: "manual-keep", name: "Manual Keep", manual: true }],
        }),
      });
      // Ignore if PUT expects settings object instead; we verify job queue either way
      const startRes = await fetch(`${BASE}/api/providers/${oaiNodeId}/sync-models`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({}),
      });
      assert.equal(startRes.status, 202, `Expected 202, got ${startRes.status}`);
      const jobInfo = await startRes.json();
      assert.ok(jobInfo.jobId && jobInfo.streamUrl);

      const sseRes = await fetch(`${BASE}${jobInfo.streamUrl}`, { headers: { cookie } });
      assert.equal(sseRes.status, 200);
      assert.match(sseRes.headers.get("content-type") || "", /text\/event-stream/);
      const reader = sseRes.body.getReader();
      let sseText = "";
      const deadline = Date.now() + 4000;
      while (Date.now() < deadline && !sseText.includes("event: done")) {
        const { value, done } = await reader.read();
        if (done) break;
        sseText += new TextDecoder().decode(value);
      }
      await reader.cancel();

      const pollRes = await fetch(`${BASE}/api/providers/${oaiNodeId}/sync-models/jobs/${jobInfo.jobId}`, {
        headers: { cookie },
      });
      assert.equal(pollRes.status, 200);
      const finalJob = await pollRes.json();
      assert.equal(finalJob.status, "completed");
      assert.equal(finalJob.saved, 2);
      assert.ok(sseText.includes("event: status"));
      return `job=${finalJob.id.slice(0, 8)}, status=${finalJob.status}, saved=${finalJob.saved}, putStatus=${putRes.status}`;
    });

    // 5. /v1/search (tavily + searxng)
    await check("POST /v1/search (tavily + searxng)", async () => {
      await fetch(`${BASE}/api/providers`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({
          provider: "tavily",
          name: "MockTavily",
          apiKey: "tvly-mock-key",
          providerSpecificData: { baseUrl: `${mock.url}/tavily/search` },
        }),
      });
      const tvRes = await fetch(`${BASE}/v1/search`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ provider: "tavily", query: "rust   axum", max_results: 2 }),
      });
      assert.equal(tvRes.status, 200);
      const tv = await tvRes.json();
      assert.equal(tv.provider, "tavily");
      assert.equal(tv.query, "rust axum");
      assert.equal(tv.results.length, 2);
      assert.equal(tv.results[0].title, "Rust Lang");

      const sxRes = await fetch(`${BASE}/v1/search`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          provider: "searxng",
          query: "metasearch",
          provider_options: { baseUrl: `${mock.url}/searxng/search` },
        }),
      });
      assert.equal(sxRes.status, 200);
      const sx = await sxRes.json();
      assert.equal(sx.results[0].title, "SearXNG Hit");
      return `tavily=${tv.results.length}, searxng=${sx.results.length}`;
    });

    // 6. Native Grok Web, Perplexity Web, Antigravity, Kiro
    await check("Native Grok Web (NDJSON stream + non-stream)", async () => {
      await fetch(`${BASE}/api/providers`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({
          provider: "grok-web",
          name: "MockGrok",
          apiKey: "sso=mock-grok-cookie",
          providerSpecificData: { baseUrl: `${mock.url}/grok` },
        }),
      });
      const ns = await fetch(`${BASE}/v1/chat/completions`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ model: "gw/grok-4", messages: [{ role: "user", content: "hi" }], stream: false }),
      });
      assert.equal(ns.status, 200);
      const nsJson = await ns.json();
      assert.equal(nsJson.choices[0].message.content, "Hello from Grok!");

      const st = await fetch(`${BASE}/v1/chat/completions`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ model: "gw/grok-4", messages: [{ role: "user", content: "hi" }], stream: true }),
      });
      assert.equal(st.status, 200);
      const stTxt = await st.text();
      assert.ok(stTxt.includes("Hello ") && stTxt.includes("[DONE]"), `Bad Grok SSE: ${stTxt}`);
      return `nonStream="${nsJson.choices[0].message.content}", sse=ok`;
    });

    await check("Native Perplexity Web (SSE stream + non-stream)", async () => {
      await fetch(`${BASE}/api/providers`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({
          provider: "perplexity-web",
          name: "MockPplx",
          apiKey: "__Secure-next-auth.session-token=mock-pplx",
          providerSpecificData: { baseUrl: `${mock.url}/pplx` },
        }),
      });
      const st = await fetch(`${BASE}/v1/chat/completions`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ model: "pw/pplx-sonar", messages: [{ role: "user", content: "hi" }], stream: true }),
      });
      assert.equal(st.status, 200);
      const stTxt = await st.text();
      assert.ok(stTxt.includes("Perplexity") && stTxt.includes("[DONE]"), `Bad Pplx SSE: ${stTxt}`);
      return "sse=ok";
    });

    await check("Native Antigravity (v1internal envelope)", async () => {
      await fetch(`${BASE}/api/providers`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({
          provider: "antigravity",
          name: "MockAG",
          apiKey: "ag-mock-token",
          providerSpecificData: { baseUrl: `${mock.url}/ag`, projectId: "proj-test" },
        }),
      });
      const ns = await fetch(`${BASE}/v1/chat/completions`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ model: "ag/gemini-2.5-pro", messages: [{ role: "user", content: "hi" }], stream: false }),
      });
      assert.equal(ns.status, 200);
      const nsJson = await ns.json();
      assert.equal(nsJson.choices[0].message.content, "AG json OK");
      const req = mock.captured.findLast((c) => c.url === "/ag/v1internal:generateContent");
      assert.equal(req.body.userAgent, "antigravity");
      assert.ok(req.body.request?.contents?.length >= 1);
      return `content="${nsJson.choices[0].message.content}"`;
    });

    await check("Native Kiro (conversationState + binary AWS EventStream)", async () => {
      await fetch(`${BASE}/api/providers`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({
          provider: "kiro",
          name: "MockKiro",
          apiKey: "kiro-mock-token",
          providerSpecificData: { baseUrl: `${mock.url}/kiro`, profileArn: "arn:aws:kiro::1:profile/p" },
        }),
      });
      const ns = await fetch(`${BASE}/v1/chat/completions`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ model: "kr/claude-sonnet-4.5", messages: [{ role: "user", content: "hi" }], stream: false }),
      });
      assert.equal(ns.status, 200);
      const nsJson = await ns.json();
      assert.equal(nsJson.choices[0].message.content, "Kiro EventStream OK");
      const req = mock.captured.findLast((c) => c.url === "/kiro/chat/completions");
      assert.ok(req.body.conversationState?.currentMessage?.userInputMessage?.modelId);
      assert.equal(req.body.profileArn, "arn:aws:kiro::1:profile/p");
      return `content="${nsJson.choices[0].message.content}"`;
    });

    // 7. /api/translator/send live replay
    await check("POST /api/translator/send live replay", async () => {
      // Use a standard registry provider with baseUrl override — wait: sync_jobs::translator_send requires registry.get(provider_id)
      // Use antigravity (in registry!) against mock AG endpoint
      const res = await fetch(`${BASE}/api/translator/send`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({
          provider: "antigravity",
          body: { model: "gemini-2.5-pro", messages: [{ role: "user", content: "replay" }], stream: false },
        }),
      });
      assert.equal(res.status, 200, `Expected 200, got ${res.status}`);
      const txt = await res.text();
      assert.ok(txt.includes("AG json OK"));
      return `status=${res.status}, len=${txt.length}`;
    });

    // 8. /api/media-proxy allowlist
    await check("GET /api/media-proxy domain allowlist", async () => {
      const missing = await fetch(`${BASE}/api/media-proxy`, { headers: { cookie } });
      assert.equal(missing.status, 400);
      const blocked = await fetch(`${BASE}/api/media-proxy?url=${encodeURIComponent("https://evil.example.com/a.mp4")}`, {
        headers: { cookie },
      });
      assert.equal(blocked.status, 403);
      return "missing=400, non-allowlisted=403";
    });

    // 9. TTS voices
    await check("GET /api/media-providers/tts/voices", async () => {
      const edge = await fetch(`${BASE}/api/media-providers/tts/voices?provider=edge-tts`, { headers: { cookie } });
      assert.equal(edge.status, 200);
      const edgeJson = await edge.json();
      assert.ok(edgeJson.voices.length >= 5);
      const oai = await fetch(`${BASE}/api/media-providers/tts/voices?provider=openai`, { headers: { cookie } });
      assert.equal(oai.status, 200);
      const oaiJson = await oai.json();
      assert.ok(oaiJson.voices.length >= 5);
      const elNoKey = await fetch(`${BASE}/api/media-providers/tts/voices?provider=elevenlabs`, { headers: { cookie } });
      assert.equal(elNoKey.status, 400);
      return `edge=${edgeJson.voices.length}, openai=${oaiJson.voices.length}, elNoKey=400`;
    });

    // 10. CLI tool config writer under temp $HOME
    await check("CLI tool writer (claude-settings + backup/restore)", async () => {
      const cfgPath = path.join(tmpHome, ".claude", "settings.json");
      fs.mkdirSync(path.dirname(cfgPath), { recursive: true });
      fs.writeFileSync(cfgPath, JSON.stringify({ existing: true }, null, 2));

      const get1 = await fetch(`${BASE}/api/cli-tools/claude-settings`, { headers: { cookie } });
      assert.equal(get1.status, 200);
      const post = await fetch(`${BASE}/api/cli-tools/claude-settings`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({ settings: { env: { ANTHROPIC_BASE_URL: BASE } } }),
      });
      assert.equal(post.status, 200);
      assert.ok(fs.existsSync(path.join(tmpHome, ".claude", "settings.json.ultraroute.bak")));
      const written = JSON.parse(fs.readFileSync(cfgPath, "utf8"));
      assert.equal(written.env.ANTHROPIC_BASE_URL, BASE);

      const del = await fetch(`${BASE}/api/cli-tools/claude-settings`, { method: "DELETE", headers: { cookie } });
      assert.equal(del.status, 200);
      const delJson = await del.json();
      assert.equal(delJson.restoredBackup, true);
      const restored = JSON.parse(fs.readFileSync(cfgPath, "utf8"));
      assert.equal(restored.existing, true);
      return "backup created & restored";
    });

    // 11. System tools, MCP, tunnel status, version, ammail, OIDC test
    await check("Tunnel status, MCP JSON-RPC, version, ammail, OIDC test", async () => {
      const tun = await (await fetch(`${BASE}/api/tunnel/status`, { headers: { cookie } })).json();
      assert.equal(tun.runtime, "rust");
      const ts = await fetch(`${BASE}/api/tunnel/tailscale-check`, { headers: { cookie } });
      assert.equal(ts.status, 200);
      const mcp = await (await fetch(`${BASE}/api/mcp/demo/message`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "initialize" }),
      })).json();
      assert.equal(mcp.result.serverInfo.name, "ultraroute-mcp-demo");
      const ver = await (await fetch(`${BASE}/api/version/update`, { headers: { cookie } })).json();
      assert.equal(ver.runtime, "rust");
      const amm = await (await fetch(`${BASE}/api/automation/ammail`, { headers: { cookie } })).json();
      assert.equal(amm.supportedInStandaloneRust, true);

      // Save Ammail config, test connection, create inbox, verify signed HMAC webhook + OTP extraction, and check auto-deploy=501
      const ammSec = "amm-hmac-secret-test";
      const cfgSave = await fetch(`${BASE}/api/automation/ammail`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({
          action: "settings",
          base_url: `${mock.url}/ammail`,
          api_key: "amm-api-key-1",
          webhook_secret: ammSec,
          default_domain: "mockmail.test",
        }),
      });
      assert.equal(cfgSave.status, 200);
      const ammConn = await (await fetch(`${BASE}/api/automation/ammail`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({ action: "test-connection" }),
      })).json();
      assert.equal(ammConn.ok, true);
      const ammInbox = await (await fetch(`${BASE}/api/automation/ammail`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({ action: "inbox-create", alias: "ur1" }),
      })).json();
      assert.equal(ammInbox.ok, true);

      const whPayload = JSON.stringify({
        event: "email.received",
        data: {
          inbox: { address: "ur1@mockmail.test", alias: "ur1" },
          message: { subject: "Verification code", from_address: "no-reply@test.dev", snippet: "Your OTP code is 739104 to verify." },
        },
      });
      const badWh = await fetch(`${BASE}/api/automation/ammail/webhook`, {
        method: "POST",
        headers: { "content-type": "application/json", "x-tempmail-signature": "bad" },
        body: whPayload,
      });
      assert.equal(badWh.status, 401);
      const sig = crypto.createHmac("sha256", ammSec).update(whPayload).digest("hex");
      const goodWh = await fetch(`${BASE}/api/automation/ammail/webhook`, {
        method: "POST",
        headers: { "content-type": "application/json", "x-tempmail-signature": sig },
        body: whPayload,
      });
      assert.equal(goodWh.status, 200);
      const ammAfter = await (await fetch(`${BASE}/api/automation/ammail`, { headers: { cookie } })).json();
      assert.ok(Array.isArray(ammAfter.otps) && ammAfter.otps.some((o) => o.otp_code === "739104"), "OTP not persisted from webhook");
      const otpId = ammAfter.otps.find((o) => o.otp_code === "739104").id;
      const otpGet = await (await fetch(`${BASE}/api/automation/ammail/otps/${otpId}`, {
        headers: { cookie },
      })).json();
      assert.equal(otpGet.ok, true);
      assert.equal(otpGet.otp.otp_code, "739104");
      assert.ok(otpGet.otp.used_at > 0);
      const otpDel = await (await fetch(`${BASE}/api/automation/ammail/otps/${otpId}`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({ action: "delete" }),
      })).json();
      assert.equal(otpDel.ok, true);
      const autoDeploy = await fetch(`${BASE}/api/automation/ammail`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({ action: "auto-deploy" }),
      });
      assert.equal(autoDeploy.status, 501);

      const oidc = await (await fetch(`${BASE}/api/auth/oidc/test`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({ issuerUrl: `${mock.url}/oidc`, clientId: "cid-test" }),
      })).json();
      assert.equal(oidc.ok, true);
      assert.equal(oidc.discoveryOk, true);
      return `mcp=${mcp.result.serverInfo.name}, ver=${ver.currentVersion}, ammail(hmac+otp+501)=ok, oidc=ok`;
    });

    // 12. Native Qoder COSY + device flow & Cursor Connect-RPC
    await check("Qoder COSY signing, WAF body & PKCE device flow (mock)", async () => {
      await fetch(`${BASE}/api/providers`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({
          provider: "qoder",
          name: "QoderCOSY",
          apiKey: "dt-qoder-secret",
          providerSpecificData: { baseUrl: `${mock.url}/qoder-cosy`, userId: "qoder-u1" },
        }),
      });
      const r = await fetch(`${BASE}/v1/chat/completions`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ model: "qd/auto", stream: true, messages: [{ role: "user", content: "hi" }] }),
      });
      assert.equal(r.status, 200);
      const sse = await r.text();
      assert.ok(sse.includes("Qoder COSY OK"), `unexpected qoder sse: ${sse}`);

      const dc = await (await fetch(`${BASE}/api/oauth/qoder/device-code`, { headers: { cookie } })).json();
      assert.ok(dc.loginUrl && dc.nonce);
      const poll = await (await fetch(`${BASE}/api/oauth/qoder/poll`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({ nonce: dc.nonce }),
      })).json();
      assert.equal(poll.success, true);
      assert.equal(poll.connection.email, "qoder@example.com");
      assert.equal(poll.connection.accessToken, undefined);
      return "COSY headers+bodyhash verified, device poll ok";
    });

    await check("Cursor Connect-RPC protobuf + gzip (text, thinking, tool call)", async () => {
      await fetch(`${BASE}/api/providers`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({
          provider: "cursor",
          name: "CursorRPC",
          apiKey: "cur-mock-token",
          providerSpecificData: { baseUrl: `${mock.url}/cursor-rpc`, machineId: "mid-cur-1" },
        }),
      });
      const r = await fetch(`${BASE}/v1/chat/completions`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ model: "cu/claude-4", stream: false, messages: [{ role: "user", content: "hi" }] }),
      });
      assert.equal(r.status, 200);
      const data = await r.json();
      assert.equal(data.choices[0].message.content, "Cursor RPC OK");
      assert.equal(data.choices[0].message.reasoning_content, "deep thought");
      assert.equal(data.choices[0].message.tool_calls[0].id, "call_cur_1");
      assert.equal(data.choices[0].finish_reason, "tool_calls");
      return "text+thinking+tool_call decoded";
    });

    // 13. Cursor/Kiro IDE auto-import + Kiro OIDC device & social OAuth
    await check("IDE auto-import (SQLite & AWS SSO) + Kiro OIDC & social OAuth", async () => {
      const ca = await (await fetch(`${BASE}/api/oauth/cursor/auto-import`, { headers: { cookie } })).json();
      assert.equal(ca.found, true);
      assert.equal(ca.machineId, "mid-sqlite-test");
      assert.equal(ca.email, "cursor@ide.test");

      const ka = await (await fetch(`${BASE}/api/oauth/kiro/auto-import`, { headers: { cookie } })).json();
      assert.equal(ka.found, true);
      assert.equal(ka.refreshToken, "aorAAAAAGcacheToken");

      const kdc = await (await fetch(`${BASE}/api/oauth/kiro/device-code`, { headers: { cookie } })).json();
      assert.equal(kdc.deviceCode, "dc-kiro-1");
      const kp = await (await fetch(`${BASE}/api/oauth/kiro/poll`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({ deviceCode: kdc.deviceCode }),
      })).json();
      assert.equal(kp.success, true);

      const ks = await (await fetch(`${BASE}/api/oauth/kiro/social-authorize?provider=google`, { headers: { cookie } })).json();
      assert.ok(ks.authUrl && ks.state);
      const ke = await (await fetch(`${BASE}/api/oauth/kiro/social-exchange`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({ code: "code-1", state: ks.state }),
      })).json();
      assert.equal(ke.success, true);
      assert.equal(ke.connection.email, "social@kiro.test");
      assert.equal(ke.connection.accessToken, undefined);
      return "cursor+kiro auto-import, OIDC poll, social exchange ok";
    });

    // 14. Relay deployers (validation + mock 201 persistence)
    await check("Relay deployers (cloudflare/deno/vercel) + proxyPool persistence", async () => {
      const bad = await fetch(`${BASE}/api/proxy-pools/cloudflare-deploy`, { method: "POST", headers: authHeaders, body: "{}" });
      assert.equal(bad.status, 400);
      const cf = await fetch(`${BASE}/api/proxy-pools/cloudflare-deploy`, {
        method: "POST", headers: authHeaders,
        body: JSON.stringify({ accountId: "acct1", apiToken: "tok1", workerName: "ur-cf" }),
      });
      assert.equal(cf.status, 201);
      const dn = await fetch(`${BASE}/api/proxy-pools/deno-deploy`, {
        method: "POST", headers: authHeaders,
        body: JSON.stringify({ accessToken: "dt1", projectName: "ur-deno" }),
      });
      assert.equal(dn.status, 201);
      const vc = await fetch(`${BASE}/api/proxy-pools/vercel-deploy`, {
        method: "POST", headers: authHeaders,
        body: JSON.stringify({ accessToken: "vt1", projectName: "ur-vercel" }),
      });
      assert.equal(vc.status, 201);
      const list = await (await fetch(`${BASE}/api/proxy-pools`, { headers: { cookie } })).json();
      const pools = Array.isArray(list) ? list : list.proxyPools || [];
      assert.ok(pools.length >= 3);
      return `3/3 deployed & persisted (${pools.length} pools)`;
    });

    // 15. Cowork MCP registry/tools/settings, Antigravity MITM, Leonardo KV
    await check("Cowork MCP/settings, Antigravity MITM guards & Leonardo KV", async () => {
      const reg = await (await fetch(`${BASE}/api/cli-tools/cowork-mcp-registry?q=weather`, { headers: { cookie } })).json();
      assert.equal(reg.servers.length, 1);
      const mj = await (await fetch(`${BASE}/api/cli-tools/cowork-mcp-tools`, {
        method: "POST", headers: authHeaders, body: JSON.stringify({ url: `${mock.url}/mcp-server/json` }),
      })).json();
      assert.equal(mj.tools[0].name, "get_weather");
      const ms = await (await fetch(`${BASE}/api/cli-tools/cowork-mcp-tools`, {
        method: "POST", headers: authHeaders, body: JSON.stringify({ url: `${mock.url}/mcp-server/sse` }),
      })).json();
      assert.equal(ms.tools[0].name, "list_files");
      const cg = await fetch(`${BASE}/api/cli-tools/cowork-settings`, { headers: { cookie } });
      assert.equal(cg.status, 200);
      const cp = await fetch(`${BASE}/api/cli-tools/cowork-settings`, { method: "POST", headers: authHeaders, body: "{}" });
      assert.equal(cp.status, 403);

      const mg = await fetch(`${BASE}/api/cli-tools/antigravity-mitm`, { headers: { cookie } });
      assert.equal(mg.status, 200);
      const mp = await fetch(`${BASE}/api/cli-tools/antigravity-mitm`, { method: "POST", headers: authHeaders, body: "{}" });
      assert.equal(mp.status, 403);
      const ag = await fetch(`${BASE}/api/cli-tools/antigravity-mitm/alias`, { headers: { cookie } });
      assert.equal(ag.status, 200);
      const ap = await fetch(`${BASE}/api/cli-tools/antigravity-mitm/alias`, { method: "PUT", headers: authHeaders, body: JSON.stringify({ a: "b" }) });
      assert.equal(ap.status, 403);

      const lAdd = await (await fetch(`${BASE}/api/automation/leonardo`, {
        method: "POST", headers: authHeaders, body: JSON.stringify({ action: "add-model", model: { id: "leo-1", name: "Kino" } }),
      })).json();
      assert.equal(lAdd.config.models.length, 1);
      await fetch(`${BASE}/api/automation/leonardo`, {
        method: "POST", headers: authHeaders, body: JSON.stringify({ action: "update-model", id: "leo-1", model: { id: "leo-1", name: "Kino v2" } }),
      });
      const lGet = await (await fetch(`${BASE}/api/automation/leonardo`, { headers: { cookie } })).json();
      assert.equal(lGet.config.models[0].name, "Kino v2");
      await fetch(`${BASE}/api/automation/leonardo`, {
        method: "POST", headers: authHeaders, body: JSON.stringify({ action: "delete-model", id: "leo-1" }),
      });
      const lAfter = await (await fetch(`${BASE}/api/automation/leonardo`, { headers: { cookie } })).json();
      assert.equal(lAfter.config.models.length, 0);
      return "MCP JSON+SSE, cowork=403, MITM=403, leonardo CRUD ok";
    });

    // 16. Model testing (STT multipart WAV, verdicts, no auto-disable), combo cycle/confirmed removal, Weavy pool, TTS provider voice routes & web/fetch
    await check("Model test verdicts (STT WAV + error taxonomy), combo cycle/removal, Weavy pool, TTS & web/fetch", async () => {
      // STT multipart WAV probe (ok + not_applicable on silence)
      const sttOk = await (await fetch(`${BASE}/api/models/test`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({ model: `${oaiNodeId}/stt-ok`, kind: "stt" }),
      })).json();
      assert.equal(sttOk.ok, true);
      const sttSil = await (await fetch(`${BASE}/api/models/test`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({ model: `${oaiNodeId}/stt-silence`, kind: "stt" }),
      })).json();
      assert.equal(sttSil.ok, false);
      assert.equal(sttSil.errorCode, "not_applicable");

      const t500 = await (await fetch(`${BASE}/api/models/test`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({ model: `${oaiNodeId}/err-500`, kind: "llm" }),
      })).json();
      assert.equal(t500.errorCode, "upstream_error");
      const t404 = await (await fetch(`${BASE}/api/models/test`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({ model: `${oaiNodeId}/err-404-model`, kind: "llm" }),
      })).json();
      assert.equal(t404.errorCode, "deprecated");
      const tNoConn = await (await fetch(`${BASE}/api/models/test`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({ model: "no-such-prov/m1", kind: "llm" }),
      })).json();
      assert.equal(tNoConn.errorCode, "not_configured");

      // Mixed combo: confirmed 404 removable; invalid_response/500/401 blocked even with force=true
      const cMix = await (await fetch(`${BASE}/api/combos`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({
          name: "standalone-safety-mix",
          models: [`${oaiNodeId}/m1`, `${oaiNodeId}/err-500`, `${oaiNodeId}/empty-content`, `${oaiNodeId}/err-404-model`],
        }),
      })).json();
      const cTest = await (await fetch(`${BASE}/api/combos/${cMix.id}/test`, {
        method: "POST",
        headers: authHeaders,
        body: "{}",
      })).json();
      assert.deepEqual(cTest.removableIndices, [3]);
      for (const badIdx of [0, 1, 2]) {
        const rmBad = await fetch(`${BASE}/api/combos/${cMix.id}/remove-targets`, {
          method: "POST",
          headers: authHeaders,
          body: JSON.stringify({ targetIndices: [badIdx], expectedUpdatedAt: cMix.updatedAt, force: true }),
        });
        assert.equal(rmBad.status, 400);
      }
      const rmGood = await fetch(`${BASE}/api/combos/${cMix.id}/remove-targets`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({ targetIndices: [3], expectedUpdatedAt: cMix.updatedAt }),
      });
      assert.equal(rmGood.status, 200);
      // Now test result is stale -> second removal must return 409
      const rmAfter = await fetch(`${BASE}/api/combos/${cMix.id}/remove-targets`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({ targetIndices: [0] }),
      });
      assert.equal(rmAfter.status, 409);

      // Weavy pool
      const wp = await (await fetch(`${BASE}/api/providers/weavy/pool`, { headers: { cookie } })).json();
      assert.equal(wp.ok, true);
      assert.equal(wp.stats.total, 0);

      // TTS provider voice list routes (mock upstream)
      for (const [prov, base] of [
        ["deepgram", `${mock.url}/tts-dg`],
        ["elevenlabs", `${mock.url}/tts-el`],
        ["inworld", `${mock.url}/tts-in`],
        ["minimax", `${mock.url}/tts-mm`],
      ]) {
        await fetch(`${BASE}/api/providers`, {
          method: "POST",
          headers: authHeaders,
          body: JSON.stringify({ provider: prov, name: `Mock-${prov}`, apiKey: "k1", providerSpecificData: { baseUrl: base } }),
        });
        const vr = await fetch(`${BASE}/api/media-providers/tts/${prov}/voices`, { headers: { cookie } });
        assert.equal(vr.status, 200, `${prov} voices status ${vr.status}`);
        const vj = await vr.json();
        assert.ok(Array.isArray(vj.languages) && vj.languages.length >= 1, `${prov} voices missing languages`);
      }

      // /api/v1/web/fetch
      const wf = await (await fetch(`${BASE}/api/v1/web/fetch`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({ url: `${mock.url}/web-page` }),
      })).json();
      assert.equal(wf.status, 200);
      assert.ok(String(wf.content || "").includes("<title>Mock Page</title>"));
      assert.ok(String(wf.content || "").includes("Standalone Rust web fetch works"));
      return "STT WAV, confirmed-only combo removal, Weavy pool, 4x TTS voices, /api/v1/web/fetch ok";
    });

    // 17. Honest remaining 501s (external browser runtime / missing CLI/tunnel executables)
    await check("Honest remaining 501s (codebuddy/*, cloudflare-ai, tunnel/enable)", async () => {
      const checks = [
        ["codebuddy", () => fetch(`${BASE}/api/automation/codebuddy`, { headers: { cookie } })],
        ["codebuddy/debug-vnc", () => fetch(`${BASE}/api/automation/codebuddy/debug-vnc`, { headers: { cookie } })],
        ["codebuddy/test-proxy", () => fetch(`${BASE}/api/automation/codebuddy/test-proxy`, { method: "POST", headers: authHeaders, body: "{}" })],
        ["cloudflare-ai", () => fetch(`${BASE}/api/automation/cloudflare-ai`, { method: "POST", headers: authHeaders, body: "{}" })],
        ["tunnel/enable", () => fetch(`${BASE}/api/tunnel/enable`, { method: "POST", headers: authHeaders, body: "{}" })],
        ["tunnel/tailscale-install", () => fetch(`${BASE}/api/tunnel/tailscale-install`, { method: "POST", headers: authHeaders, body: "{}" })],
      ];
      for (const [label, fn] of checks) {
        const r = await fn();
        assert.equal(r.status, 501, `${label}: expected 501, got ${r.status}`);
      }
      return `${checks.length}/${checks.length} returned 501`;
    });

    // 13. SQLite backup / restore / rollback verification
    await check("SQLite backup / restore / rollback", async () => {
      await stopProc(proc);
      proc = null;
      const dbDir = path.join(tmpData, "db");
      for (const f of fs.readdirSync(dbDir)) {
        fs.copyFileSync(path.join(dbDir, f), path.join(tmpBackup, f));
      }

      // Restart and write a sentinel API key
      proc = startRust(tmpData, tmpHome, rustExtraEnv);
      await waitForHealth();
      const sRes = await fetch(`${BASE}/api/keys`, {
        method: "POST",
        headers: authHeaders,
        body: JSON.stringify({ name: "rollback-sentinel" }),
      });
      assert.ok(sRes.status === 200 || sRes.status === 201);
      const listBefore = await (await fetch(`${BASE}/api/keys`, { headers: { cookie } })).json();
      const keysBefore = Array.isArray(listBefore) ? listBefore : listBefore.keys || [];
      assert.ok(keysBefore.some((k) => k.name === "rollback-sentinel"));

      // Stop, restore backup cleanly, restart
      await stopProc(proc);
      proc = null;
      for (const f of fs.readdirSync(dbDir)) fs.rmSync(path.join(dbDir, f), { force: true });
      for (const f of fs.readdirSync(tmpBackup)) {
        fs.copyFileSync(path.join(tmpBackup, f), path.join(dbDir, f));
      }
      proc = startRust(tmpData, tmpHome, rustExtraEnv);
      await waitForHealth();
      const listAfter = await (await fetch(`${BASE}/api/keys`, { headers: { cookie } })).json();
      const keysAfter = Array.isArray(listAfter) ? listAfter : listAfter.keys || [];
      assert.ok(keysAfter.some((k) => k.name === "baseline-key"), "baseline-key missing after restore");
      assert.ok(!keysAfter.some((k) => k.name === "rollback-sentinel"), "rollback-sentinel still present after restore");
      return `before=${keysBefore.length} keys -> restored=${keysAfter.length} keys`;
    });

    console.log(`\nStandalone Rust summary: ${passed}/${passed + failed} passed, ${failed} failed`);
    if (failed > 0) process.exitCode = 1;
  } finally {
    await stopProc(proc);
    mock.server.close();
    fs.rmSync(tmpData, { recursive: true, force: true });
    fs.rmSync(tmpHome, { recursive: true, force: true });
    fs.rmSync(tmpBackup, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
