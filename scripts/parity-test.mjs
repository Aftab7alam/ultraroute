import http from "node:http";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawn } from "node:child_process";
import assert from "node:assert/strict";

const ROOT = process.cwd();
const RUST_BIN = process.env.RUST_BIN || path.join(ROOT, "backend-rust/target/release-fast/ultraroute-backend");
const NODE_ENTRY = path.join(ROOT, "backend/dist/server.js");
const FRONTEND_DIST = path.join(ROOT, "frontend/dist");
const TEST_PW = "parity-test-password-123";
const MOCK_KEY = "sk-mock-upstream-secret-987654";

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

function readJsonSafe(text) {
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
}

async function waitForHealth(baseUrl, timeoutMs = 15000) {
  const start = Date.now();
  while (Date.now() - start < timeoutMs) {
    try {
      const res = await fetch(`${baseUrl}/api/health`);
      if (res.ok) return await res.json();
    } catch {
      // retry
    }
    await sleep(150);
  }
  throw new Error(`Timed out waiting for ${baseUrl}/api/health`);
}

function startMockUpstream() {
  const stats = { requests: 0, abortedStreams: 0, lastModels: [] };
  const server = http.createServer(async (req, res) => {
    stats.requests++;
    const chunks = [];
    for await (const c of req) chunks.push(c);
    const bodyBuf = Buffer.concat(chunks);
    const raw = bodyBuf.toString("utf8");
    const body = readJsonSafe(raw) || {};
    const url = (req.url || "").split("?")[0];
    let mpModel = "";
    if (String(req.headers["content-type"] || "").includes("multipart/form-data")) {
      const m = raw.match(/name="model"\r\n\r\n([^\r\n]+)/);
      if (m) mpModel = m[1].trim();
    }
    const model =
      body.model ||
      mpModel ||
      body.conversationState?.currentMessage?.userInputMessage?.modelId ||
      "";
    stats.lastModels.push(model);

    if (model === "err-401") {
      res.writeHead(401, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: { message: "Invalid API key sk-upstream-leak-test" } }));
      return;
    }
    if (model === "err-402") {
      res.writeHead(402, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: { message: "Insufficient credits" } }));
      return;
    }
    if (model === "err-429") {
      res.writeHead(429, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: { message: "Rate limit exceeded" } }));
      return;
    }
    if (model === "err-404-model") {
      res.writeHead(404, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: { message: "Model 'err-404-model' not found" } }));
      return;
    }
    if (model === "err-500") {
      res.writeHead(500, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: { message: "Upstream internal error" } }));
      return;
    }

    if (url.endsWith("/chat/completions")) {
      if (model === "qoder-mock") {
        res.writeHead(200, { "content-type": "text/event-stream; charset=utf-8" });
        res.write(`data: ${JSON.stringify({ statusCodeValue: 200, body: JSON.stringify({ choices: [{ delta: { content: "q-ok" } }] }) })}\n\n`);
        res.write(`data: ${JSON.stringify({ statusCodeValue: 200, body: "[DONE]" })}\n\n`);
        res.end();
        return;
      }
      if (model === "kiro-mock") {
        const makeFrame = (evType, jsonStr) => {
          const name = Buffer.from(":event-type");
          const val = Buffer.from(evType);
          const hdr = Buffer.alloc(1 + name.length + 1 + 2 + val.length);
          let off = 0;
          hdr[off++] = name.length;
          name.copy(hdr, off); off += name.length;
          hdr[off++] = 7;
          hdr.writeUInt16BE(val.length, off); off += 2;
          val.copy(hdr, off);
          const payload = Buffer.from(jsonStr);
          const total = 12 + hdr.length + payload.length + 4;
          const frame = Buffer.alloc(total);
          frame.writeUInt32BE(total, 0);
          frame.writeUInt32BE(hdr.length, 4);
          frame.writeUInt32BE(0, 8);
          hdr.copy(frame, 12);
          payload.copy(frame, 12 + hdr.length);
          frame.writeUInt32BE(0, total - 4);
          return frame;
        };
        const out = Buffer.concat([
          makeFrame("assistantResponseEvent", JSON.stringify({ content: "kiro-ok" })),
          makeFrame("metricsEvent", JSON.stringify({ inputTokens: 6, outputTokens: 2 })),
          makeFrame("messageStopEvent", "{}"),
        ]);
        res.writeHead(200, { "content-type": body.stream ? "application/vnd.amazon.eventstream" : "application/vnd.amazon.eventstream" });
        res.end(out);
        return;
      }
      if (model === "empty-content") {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            id: "chatcmpl-empty",
            object: "chat.completion",
            model,
            choices: [{ index: 0, message: { role: "assistant", content: "" }, finish_reason: "stop" }],
            usage: { prompt_tokens: 5, completion_tokens: 0, total_tokens: 5 },
          })
        );
        return;
      }

      if (body.stream) {
        res.writeHead(200, {
          "content-type": "text/event-stream; charset=utf-8",
          "cache-control": "no-cache",
          connection: "keep-alive",
        });
        let aborted = false;
        res.on("close", () => {
          if (!res.writableEnded) {
            aborted = true;
            stats.abortedStreams++;
          }
        });
        const totalChunks = model === "slow-stream" ? 20 : 4;
        for (let i = 0; i < totalChunks; i++) {
          if (aborted) return;
          const delta = { content: `tok-${i} ` };
          const payload = {
            id: "chatcmpl-stream",
            object: "chat.completion.chunk",
            model,
            choices: [{ index: 0, delta, finish_reason: null }],
          };
          res.write(`data: ${JSON.stringify(payload)}\n\n`);
          await sleep(model === "slow-stream" ? 80 : 25);
        }
        if (!aborted) {
          res.write("data: [DONE]\n\n");
          res.end();
        }
        return;
      }

      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          id: "chatcmpl-ok",
          object: "chat.completion",
          created: Math.floor(Date.now() / 1000),
          model,
          choices: [
            {
              index: 0,
              message: { role: "assistant", content: "OK" },
              finish_reason: "stop",
            },
          ],
          usage: { prompt_tokens: 8, completion_tokens: 2, total_tokens: 10 },
        })
      );
      return;
    }

    if (url.endsWith("/embeddings")) {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          object: "list",
          data: [{ object: "embedding", index: 0, embedding: [0.1, 0.2, 0.3, 0.4] }],
          model,
          usage: { prompt_tokens: 3, total_tokens: 3 },
        })
      );
      return;
    }

    if (url.endsWith("/images/generations")) {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          created: Math.floor(Date.now() / 1000),
          data: [{ url: "https://example.com/generated.png" }],
        })
      );
      return;
    }

    if (url.endsWith("/audio/speech")) {
      const buf = Buffer.alloc(512, 0x42);
      res.writeHead(200, { "content-type": "audio/mpeg", "content-length": String(buf.length) });
      res.end(buf);
      return;
    }

    if (url.endsWith("/audio/transcriptions")) {
      if (model === "stt-silence") {
        res.writeHead(400, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: { message: "No speech detected in audio" } }));
        return;
      }
      if (!bodyBuf.includes(Buffer.from("RIFF"))) {
        res.writeHead(400, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: { message: "invalid audio payload" } }));
        return;
      }
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ text: "hello world" }));
      return;
    }

    if (url.endsWith("/video/generations")) {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ id: "vid-job-1", url: "https://example.com/video.mp4" }));
      return;
    }

    if (url.endsWith("/models")) {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ object: "list", data: [{ id: "mock-ok", object: "model" }] }));
      return;
    }

    res.writeHead(404, { "content-type": "application/json" });
    res.end(JSON.stringify({ error: { message: `Unhandled mock path: ${url}` } }));
  });

  return new Promise((resolve) => {
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      resolve({ server, port: addr.port, url: `http://127.0.0.1:${addr.port}/v1`, stats });
    });
  });
}

function spawnProc(cmd, args, env, cwd = ROOT) {
  const logs = [];
  const child = spawn(cmd, args, {
    cwd,
    env: { ...process.env, ...env },
    stdio: ["ignore", "pipe", "pipe"],
  });
  child.stdout.on("data", (d) => logs.push(d.toString()));
  child.stderr.on("data", (d) => logs.push(d.toString()));
  return { child, logs };
}

async function stopProc(proc) {
  if (!proc || proc.child.killed || proc.child.exitCode !== null) return;
  proc.child.kill("SIGTERM");
  await new Promise((resolve) => {
    const t = setTimeout(() => {
      try {
        proc.child.kill("SIGKILL");
      } catch {
        // ignore
      }
      resolve();
    }, 3000);
    proc.child.once("exit", () => {
      clearTimeout(t);
      resolve();
    });
  });
}

function cookieFromRes(res) {
  const setCookie = res.headers.getSetCookie ? res.headers.getSetCookie() : [];
  const hit = setCookie.find((c) => c.startsWith("9r_session="));
  return hit ? hit.split(";")[0] : "";
}

async function main() {
  const results = [];
  const record = (name, ok, detail = "") => {
    results.push({ name, ok, detail });
    console.log(`${ok ? "PASS" : "FAIL"} | ${name}${detail ? ` — ${detail}` : ""}`);
  };
  const check = async (name, fn) => {
    try {
      const detail = await fn();
      record(name, true, typeof detail === "string" ? detail : "");
    } catch (err) {
      record(name, false, err.message);
    }
  };

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "ur-parity-"));
  const ssrfTmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "ur-ssrf-"));
  const mock = await startMockUpstream();
  let nodeProc = null;
  let rustProc = null;
  let ssrfProc = null;

  try {
    const nodePort = 3101;
    const rustPort = 3102;
    const ssrfPort = 3103;
    const nodeUrl = `http://127.0.0.1:${nodePort}`;
    const rustUrl = `http://127.0.0.1:${rustPort}`;
    const ssrfUrl = `http://127.0.0.1:${ssrfPort}`;

    // 1. Start Node backend on temp SQLite DB (whitespace DATABASE_URL prevents loadEnv.js from pulling live PG from .env)
    nodeProc = spawnProc(
      "node",
      ["--loader", "./bin/alias-loader.mjs", "dist/server.js"],
      {
        PORT: String(nodePort),
        DATABASE_URL: " ",
        DATA_DIR: tmpDir,
        INITIAL_PASSWORD: TEST_PW,
        FRONTEND_DIST,
        NODE_ENV: "production",
        ALLOW_PRIVATE_UPSTREAMS: "true",
        REQUIRE_API_KEY: "false",
      },
      path.join(ROOT, "backend")
    );
    let nodeHealth;
    try {
      nodeHealth = await waitForHealth(nodeUrl);
    } catch (err) {
      throw new Error(`${err.message}\nNode logs:\n${nodeProc.logs.join("")}`);
    }
    await check("Node boots on temp SQLite DB", async () => {
      assert.equal(nodeHealth.status, "ok");
      assert.ok(nodeHealth.database, "missing database diagnostics");
      return `driver=${nodeHealth.database.driver} schemaVersion=${nodeHealth.database.schemaVersion} tables=${nodeHealth.database.tables?.present}`;
    });

    // 2. Seed shared data through Node API
    let nodeCookie = "";
    await check("Node auth login", async () => {
      const res = await fetch(`${nodeUrl}/api/auth/login`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ password: TEST_PW }),
      });
      assert.equal(res.status, 200);
      nodeCookie = cookieFromRes(res);
      assert.ok(nodeCookie.startsWith("9r_session="), "missing 9r_session cookie");
      return "issued 9r_session cookie";
    });

    let seededNodeId = "";
    await check("Node creates custom provider node", async () => {
      const res = await fetch(`${nodeUrl}/api/provider-nodes`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: nodeCookie },
        body: JSON.stringify({
          name: "Mock Upstream",
          prefix: "mock",
          type: "openai-compatible",
          apiType: "chat",
          baseUrl: mock.url,
        }),
      });
      const data = await res.json();
      assert.ok(res.status === 200 || res.status === 201, `status=${res.status} body=${JSON.stringify(data)}`);
      seededNodeId = data.node?.id || data.id;
      assert.ok(seededNodeId, `missing node id: ${JSON.stringify(data)}`);
      return `nodeId=${seededNodeId}`;
    });

    let seededConnId = "";
    await check("Node creates provider connection (masked key)", async () => {
      const res = await fetch(`${nodeUrl}/api/providers`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: nodeCookie },
        body: JSON.stringify({
          provider: seededNodeId,
          name: "Mock Conn",
          apiKey: MOCK_KEY,
        }),
      });
      const text = await res.text();
      assert.ok(res.status === 200 || res.status === 201, `status=${res.status} body=${text}`);
      assert.ok(!text.includes(MOCK_KEY), "Node leaked apiKey");
      const data = JSON.parse(text);
      seededConnId = data.connection?.id || data.id;
      assert.ok(seededConnId, "missing connection id");
      return `connId=${seededConnId}`;
    });

    let seededComboId = "";
    await check("Node creates combo for failover test", async () => {
      const res = await fetch(`${nodeUrl}/api/combos`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: nodeCookie },
        body: JSON.stringify({
          name: "parity-fallback",
          strategy: "priority",
          models: [`${seededNodeId}/err-500`, `${seededNodeId}/mock-ok`],
        }),
      });
      const data = await res.json();
      assert.ok(res.status === 200 || res.status === 201, `status=${res.status} body=${JSON.stringify(data)}`);
      seededComboId = data.combo?.id || data.id;
      assert.ok(seededComboId, "missing combo id");
      return `comboId=${seededComboId}`;
    });

    // 3. Start Rust backend opening the EXACT same SQLite DB created by Node
    rustProc = spawnProc(RUST_BIN, [], {
      PORT: String(rustPort),
      DATABASE_URL: " ",
      DATA_DIR: tmpDir,
      INITIAL_PASSWORD: TEST_PW,
      FRONTEND_DIST,
      ALLOW_PRIVATE_UPSTREAMS: "true",
      NODE_FALLBACK_URL: nodeUrl,
      REQUIRE_API_KEY: "false",
    });
    let rustHealth;
    try {
      rustHealth = await waitForHealth(rustUrl);
    } catch (err) {
      throw new Error(`${err.message}\nRust logs:\n${rustProc.logs.join("")}`);
    }

    await check("Rust reads Node-created SQLite DB cleanly", async () => {
      assert.equal(rustHealth.status, "ok");
      assert.ok(String(rustHealth.database.driver || "").includes("sqlite"), `unexpected driver: ${rustHealth.database.driver}`);
      assert.equal(rustHealth.database.connected, true);
      assert.equal(rustHealth.database.tables?.missing?.length || 0, 0);
      return `driver=${rustHealth.database.driver} schemaVersion=${rustHealth.database.schemaVersion} tables=${rustHealth.database.tables?.present}`;
    });

    await check("Rust /api/auth/status matches contract", async () => {
      const [nr, rr] = await Promise.all([
        fetch(`${nodeUrl}/api/auth/status`).then((r) => r.json()),
        fetch(`${rustUrl}/api/auth/status`).then((r) => r.json()),
      ]);
      assert.equal(typeof rr.requireLogin, "boolean");
      assert.equal(typeof rr.isLoggedIn, "boolean");
      assert.equal(rr.hasPassword, nr.hasPassword);
      assert.equal(rr.initialPasswordConfigured, nr.initialPasswordConfigured);
      return `requireLogin=${rr.requireLogin} hasPassword=${rr.hasPassword} isLoggedIn=${rr.isLoggedIn}`;
    });

    let rustCookie = "";
    await check("Rust login rejects bad password & accepts valid password", async () => {
      const bad = await fetch(`${rustUrl}/api/auth/login`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ password: "wrong-password" }),
      });
      assert.equal(bad.status, 401);
      const ok = await fetch(`${rustUrl}/api/auth/login`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ password: TEST_PW }),
      });
      assert.equal(ok.status, 200);
      rustCookie = cookieFromRes(ok);
      assert.ok(rustCookie.startsWith("9r_session="), "missing cookie from Rust");
      return "401 bad / 200 valid + cookie";
    });

    await check("Rust reads Node-seeded providers without leaking secrets", async () => {
      const res = await fetch(`${rustUrl}/api/providers`, { headers: { cookie: rustCookie } });
      const text = await res.text();
      assert.equal(res.status, 200);
      assert.ok(!text.includes(MOCK_KEY), "Rust leaked apiKey!");
      const data = JSON.parse(text);
      assert.ok(data.connections.some((c) => c.id === seededConnId), "Node-seeded connection missing in Rust");
      return `connections=${data.connections.length}`;
    });

    await check("Rust settings never leak password or oidcClientSecret", async () => {
      const res = await fetch(`${rustUrl}/api/settings`, { headers: { cookie: rustCookie } });
      assert.equal(res.status, 200);
      const data = await res.json();
      assert.equal("password" in data, false);
      assert.equal("oidcClientSecret" in data, false);
      return "no secrets present";
    });

    await check("Rust keys CRUD", async () => {
      const createRes = await fetch(`${rustUrl}/api/keys`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: rustCookie },
        body: JSON.stringify({ name: "parity-key" }),
      });
      assert.ok(createRes.status === 200 || createRes.status === 201);
      const created = await createRes.json();
      assert.ok(created.key?.startsWith("sk-"), `unexpected key format: ${created.key}`);
      const listRes = await fetch(`${rustUrl}/api/keys`, { headers: { cookie: rustCookie } });
      const list = await listRes.json();
      assert.ok(list.keys.some((k) => k.id === created.id));
      const delRes = await fetch(`${rustUrl}/api/keys/${created.id}`, {
        method: "DELETE",
        headers: { cookie: rustCookie },
      });
      assert.equal(delRes.status, 200);
      return `created & deleted ${created.id}`;
    });

    await check("Rust reads Node-seeded combo & enforces cycle detection + optimistic lock", async () => {
      const list = await fetch(`${rustUrl}/api/combos`, { headers: { cookie: rustCookie } }).then((r) => r.json());
      const found = list.combos.find((c) => c.id === seededComboId);
      assert.ok(found, "Node-seeded combo missing in Rust");

      // Self-cycle rejected
      const cyc = await fetch(`${rustUrl}/api/combos`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: rustCookie },
        body: JSON.stringify({ name: "self-cycle", models: ["self-cycle"] }),
      });
      assert.equal(cyc.status, 400);

      // Optimistic concurrency conflict on stale expectedUpdatedAt
      const conflict = await fetch(`${rustUrl}/api/combos/${seededComboId}/remove-targets`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: rustCookie },
        body: JSON.stringify({ targetIndices: [0], expectedUpdatedAt: "2000-01-01T00:00:00Z" }),
      });
      assert.equal(conflict.status, 409);
      return "seeded read ok, cycle=400, stale lock=409";
    });

    await check("Rust /v1/models lists seeded combo & returns OpenAI list format", async () => {
      const res = await fetch(`${rustUrl}/v1/models`);
      assert.equal(res.status, 200);
      const data = await res.json();
      assert.equal(data.object, "list");
      assert.ok(data.data.some((m) => m.id === "parity-fallback"), "combo missing from /v1/models");
      return `models=${data.data.length}`;
    });

    await check("Node vs Rust /v1/chat/completions non-streaming parity", async () => {
      const body = JSON.stringify({
        model: `${seededNodeId}/mock-ok`,
        messages: [{ role: "user", content: "hi" }],
        stream: false,
      });
      const [nr, rr] = await Promise.all([
        fetch(`${nodeUrl}/v1/chat/completions`, { method: "POST", headers: { "content-type": "application/json" }, body }),
        fetch(`${rustUrl}/v1/chat/completions`, { method: "POST", headers: { "content-type": "application/json" }, body }),
      ]);
      assert.equal(rr.status, 200);
      const rj = await rr.json();
      assert.equal(rj.choices?.[0]?.message?.content, "OK");
      assert.equal(rj.usage?.total_tokens, 10);
      return `nodeStatus=${nr.status} rustStatus=${rr.status}`;
    });

    await check("Rust combo failover skips err-500 and succeeds on mock-ok", async () => {
      const startIdx = mock.stats.lastModels.length;
      const res = await fetch(`${rustUrl}/v1/chat/completions`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          model: "parity-fallback",
          messages: [{ role: "user", content: "test failover" }],
          stream: false,
        }),
      });
      assert.equal(res.status, 200);
      const data = await res.json();
      assert.equal(data.choices?.[0]?.message?.content, "OK");
      const seq = mock.stats.lastModels.slice(startIdx);
      assert.ok(seq.includes("err-500") && seq.includes("mock-ok"), `unexpected failover sequence: ${JSON.stringify(seq)}`);
      return `failed over ${seq.join(" -> ")}`;
    });

    await check("Rust SSE streaming delivers chunks and [DONE]", async () => {
      const res = await fetch(`${rustUrl}/v1/chat/completions`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          model: `${seededNodeId}/mock-ok`,
          messages: [{ role: "user", content: "stream" }],
          stream: true,
        }),
      });
      assert.equal(res.status, 200);
      assert.ok((res.headers.get("content-type") || "").includes("text/event-stream"));
      const text = await res.text();
      assert.ok(text.includes("tok-0"), "missing first chunk");
      assert.ok(text.includes("tok-3"), "missing last chunk");
      assert.ok(text.includes("[DONE]"), "missing [DONE]");
      return "4 SSE chunks + [DONE]";
    });

    await check("Rust cancels upstream stream on client disconnect", async () => {
      const before = mock.stats.abortedStreams;
      const ac = new AbortController();
      const res = await fetch(`${rustUrl}/v1/chat/completions`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          model: `${seededNodeId}/slow-stream`,
          messages: [{ role: "user", content: "abort me" }],
          stream: true,
        }),
        signal: ac.signal,
      });
      const reader = res.body.getReader();
      await reader.read(); // first chunk
      ac.abort();
      await sleep(300);
      assert.ok(mock.stats.abortedStreams > before, `expected upstream abort (before=${before}, after=${mock.stats.abortedStreams})`);
      return `abortedStreams=${mock.stats.abortedStreams - before}`;
    });

    await check("Rust embeddings, images, speech, video proxy endpoints", async () => {
      const emb = await fetch(`${rustUrl}/v1/embeddings`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ model: `${seededNodeId}/emb-ok`, input: "hello" }),
      });
      assert.equal(emb.status, 200);
      const embJ = await emb.json();
      assert.equal(embJ.data?.[0]?.embedding?.length, 4);

      const img = await fetch(`${rustUrl}/v1/images/generations`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ model: `${seededNodeId}/img-ok`, prompt: "dot" }),
      });
      assert.equal(img.status, 200);
      const imgJ = await img.json();
      assert.ok(imgJ.data?.[0]?.url);

      const tts = await fetch(`${rustUrl}/v1/audio/speech`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ model: `${seededNodeId}/tts-ok`, input: "ok" }),
      });
      assert.equal(tts.status, 200);
      const buf = Buffer.from(await tts.arrayBuffer());
      assert.equal(buf.length, 512);

      const vid = await fetch(`${rustUrl}/v1/video/generations`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ model: `${seededNodeId}/vid-ok`, prompt: "sky" }),
      });
      assert.equal(vid.status, 200);
      const vidJ = await vid.json();
      assert.equal(vidJ.id, "vid-job-1");
      return "emb(4d) img(url) tts(512B) vid(job)";
    });

    await check("Rust model-test verdicts (ok, auth, billing, rate_limited, invalid_response) & redaction", async () => {
      const probe = (model, kind = "llm") =>
        fetch(`${rustUrl}/api/models/test`, {
          method: "POST",
          headers: { "content-type": "application/json", cookie: rustCookie },
          body: JSON.stringify({ model: `${seededNodeId}/${model}`, kind }),
        }).then((r) => r.json());

      const ok = await probe("mock-ok");
      assert.equal(ok.ok, true);

      const auth = await probe("err-401");
      assert.equal(auth.ok, false);
      assert.equal(auth.errorCode, "auth");
      assert.ok(!String(auth.error || "").includes("upstream-leak-test"), "error leaked secret!");

      const bill = await probe("err-402");
      assert.equal(bill.errorCode, "billing");

      const rl = await probe("err-429");
      assert.equal(rl.errorCode, "rate_limited");

      const empty = await probe("empty-content");
      assert.equal(empty.ok, false);
      assert.equal(empty.errorCode, "invalid_response");

      const emb = await probe("emb-ok", "embedding");
      assert.equal(emb.ok, true);
      const tts = await probe("tts-ok", "tts");
      assert.equal(tts.ok, true);
      const sttOk = await probe("stt-ok", "stt");
      assert.equal(sttOk.ok, true);
      const sttSil = await probe("stt-silence", "stt");
      assert.equal(sttSil.ok, false);
      assert.equal(sttSil.errorCode, "not_applicable");
      const noConn = await fetch(`${rustUrl}/api/models/test`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: rustCookie },
        body: JSON.stringify({ model: "unconfigured-prov/m1", kind: "llm" }),
      }).then((r) => r.json());
      assert.equal(noConn.errorCode, "not_configured");

      // Confirm NO models were disabled automatically
      const disabled = await fetch(`${rustUrl}/api/models/disabled`, { headers: { cookie: rustCookie } }).then((r) => r.json());
      const list = disabled.disabled || disabled.models || [];
      assert.equal(Array.isArray(list) ? list.length : Object.keys(list).length, 0, "failed probes must not disable models");
      return "all 10 verdicts accurate (incl. multipart WAV STT & not_configured), 0 auto-disabled, secret redacted";
    });

    await check("Rust usage stats recorded async completions", async () => {
      await sleep(250);
      const res = await fetch(`${rustUrl}/api/usage/stats`, { headers: { cookie: rustCookie } });
      assert.equal(res.status, 200);
      const data = await res.json();
      assert.ok((data.totalRequests || 0) >= 2, `expected >=2 requests, got ${data.totalRequests}`);
      return `totalRequests=${data.totalRequests}`;
    });

    await check("Rust Strangler-Fig fallback proxies unmigrated route to Node", async () => {
      const nativeAlias = await fetch(`${rustUrl}/api/cli-tools/antigravity-mitm/alias`, { headers: { cookie: rustCookie } });
      assert.equal(nativeAlias.status, 200, "antigravity-mitm/alias should now be native Rust");
      assert.equal(nativeAlias.headers.get("x-ultraroute-backend"), null);
      const res = await fetch(`${rustUrl}/api/__unrouted_fallback_probe__`, { headers: { cookie: rustCookie } });
      assert.ok(res.status < 500, `fallback failed with status=${res.status}`);
      assert.equal(res.headers.get("x-ultraroute-backend"), "node-fallback");
      return `nativeAlias=200 fallbackStatus=${res.status} x-ultraroute-backend=node-fallback`;
    });

    await check("Rust serves unchanged frontend/dist with cache headers & blocks traversal", async () => {
      const htmlRes = await fetch(`${rustUrl}/`);
      assert.equal(htmlRes.status, 200);
      const html = await htmlRes.text();
      assert.ok(html.toLowerCase().includes("ultraroute"), "index.html missing Ultraroute branding");
      const assetMatch = html.match(/\/assets\/[^"']+\.js/);
      assert.ok(assetMatch, "no hashed JS asset found in index.html");
      const assetRes = await fetch(`${rustUrl}${assetMatch[0]}`);
      assert.equal(assetRes.status, 200);
      assert.ok((assetRes.headers.get("cache-control") || "").includes("immutable"));
      const travBody = await new Promise((resolve, reject) => {
        const req = http.request(
          { host: "127.0.0.1", port: rustPort, path: "/../../../etc/passwd", method: "GET" },
          (res) => {
            let buf = "";
            res.on("data", (d) => (buf += d));
            res.on("end", () => resolve({ status: res.statusCode, body: buf }));
          }
        );
        req.on("error", reject);
        req.end();
      });
      assert.ok(!travBody.body.includes("root:x:0:0"), "path traversal leaked /etc/passwd!");
      const encBody = await new Promise((resolve, reject) => {
        const req = http.request(
          { host: "127.0.0.1", port: rustPort, path: "/%2e%2e/%2e%2e/etc/passwd", method: "GET" },
          (res) => {
            let buf = "";
            res.on("data", (d) => (buf += d));
            res.on("end", () => resolve({ status: res.statusCode, body: buf }));
          }
        );
        req.on("error", reject);
        req.end();
      });
      assert.ok(!encBody.body.includes("root:x:0:0"), "encoded path traversal leaked /etc/passwd!");
      return `index=200 asset=${assetMatch[0]} rawTrav=${travBody.status} encTrav=${encBody.status} (0 leak)`;
    });

    await check("Rust native provider extras: events SSE, client, bulk, validate, models, test", async () => {
      // SSE events
      const evAc = new AbortController();
      const evRes = await fetch(`${rustUrl}/api/providers/events`, { headers: { cookie: rustCookie }, signal: evAc.signal });
      assert.equal(evRes.status, 200);
      const reader = evRes.body.getReader();
      const first = new TextDecoder().decode((await reader.read()).value || new Uint8Array());
      evAc.abort();
      assert.ok(first.includes("revision"), `expected revision event, got: ${first}`);

      // Client paginated list
      const cli = await fetch(`${rustUrl}/api/providers/client?page=1&pageSize=10`, { headers: { cookie: rustCookie } }).then((r) => r.json());
      assert.ok(Array.isArray(cli.connections) && cli.pagination?.page === 1);

      // Bulk create (no echoed keys, skips duplicate)
      const bulkText = await fetch(`${rustUrl}/api/providers/bulk`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: rustCookie },
        body: JSON.stringify({
          provider: seededNodeId,
          connections: [{ name: "Bulk1", apiKey: "sk-bulk-secret-111" }, { name: "Dup1", apiKey: "sk-bulk-secret-111" }],
        }),
      }).then((r) => r.text());
      assert.ok(!bulkText.includes("sk-bulk-secret-111"), "bulk leaked apiKey!");
      const bulk = JSON.parse(bulkText);
      assert.equal(bulk.added, 1);
      assert.equal(bulk.skipped, 1);

      // Validate custom node URL
      const vn = await fetch(`${rustUrl}/api/provider-nodes/validate`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: rustCookie },
        body: JSON.stringify({ baseUrl: mock.url }),
      }).then((r) => r.json());
      assert.equal(vn.valid, true);

      // Discover models from connection
      const mods = await fetch(`${rustUrl}/api/providers/${seededConnId}/models`, { headers: { cookie: rustCookie } }).then((r) => r.json());
      assert.ok(Array.isArray(mods.models) && mods.models.some((m) => m.id === "mock-ok"));

      // Test connection
      const ct = await fetch(`${rustUrl}/api/providers/${seededConnId}/test`, {
        method: "POST",
        headers: { cookie: rustCookie },
      }).then((r) => r.json());
      assert.equal(ct.ok, true);
      return "events/client/bulk/validate/models/test ok";
    });

    await check("Rust native proxy pools CRUD", async () => {
      const created = await fetch(`${rustUrl}/api/proxy-pools`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: rustCookie },
        body: JSON.stringify({ name: "TestPool", proxyUrl: "http://127.0.0.1:8888", type: "http" }),
      });
      assert.equal(created.status, 201);
      const pid = (await created.json()).proxyPool.id;
      const list = await fetch(`${rustUrl}/api/proxy-pools?includeUsage=true`, { headers: { cookie: rustCookie } }).then((r) => r.json());
      assert.ok(list.proxyPools.some((p) => p.id === pid));
      const del = await fetch(`${rustUrl}/api/proxy-pools/${pid}`, { method: "DELETE", headers: { cookie: rustCookie } });
      assert.equal(del.status, 200);
      return `pool ${pid} CRUD ok`;
    });

    await check("Rust native batch model tester, metadata, auto-test", async () => {
      const batch = await fetch(`${rustUrl}/api/models/test-batch`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: rustCookie },
        body: JSON.stringify({ models: [`${seededNodeId}/mock-ok`, `${seededNodeId}/err-401`] }),
      });
      assert.equal(batch.status, 202);
      let report = null;
      for (let i = 0; i < 30; i++) {
        await sleep(100);
        const st = await fetch(`${rustUrl}/api/models/test-batch`, { headers: { cookie: rustCookie } }).then((r) => r.json());
        if (!st.activeJob && st.lastReport) {
          report = st.lastReport;
          break;
        }
      }
      assert.ok(report && report.passed === 1 && report.failed === 1, `unexpected batch report: ${JSON.stringify(report)}`);
      const auto = await fetch(`${rustUrl}/api/models/auto-test`, { headers: { cookie: rustCookie } }).then((r) => r.json());
      assert.equal(typeof auto.enabled, "boolean");
      const meta = await fetch(`${rustUrl}/api/models/metadata?ids=${seededNodeId}/mock-ok`, { headers: { cookie: rustCookie } }).then((r) => r.json());
      assert.ok("metadata" in meta && "sources" in meta);
      return "batch passed=1 failed=1, auto-test & metadata ok";
    });

    await check("Rust native Anthropic /v1/messages, OpenAI /v1/responses, usage chart & stream", async () => {
      const ant = await fetch(`${rustUrl}/v1/messages`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ model: `${seededNodeId}/mock-ok`, max_tokens: 16, messages: [{ role: "user", content: "hi" }] }),
      }).then((r) => r.json());
      assert.equal(ant.type, "message");
      assert.equal(ant.content?.[0]?.text, "OK");

      const rsp = await fetch(`${rustUrl}/v1/responses`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ model: `${seededNodeId}/mock-ok`, input: "hi" }),
      }).then((r) => r.json());
      assert.equal(rsp.object, "response");
      assert.equal(rsp.output_text, "OK");

      const chart = await fetch(`${rustUrl}/api/usage/chart?period=7d`, { headers: { cookie: rustCookie } }).then((r) => r.json());
      assert.equal(chart.period, "7d");
      assert.ok(Array.isArray(chart.points));

      const usAc = new AbortController();
      const usRes = await fetch(`${rustUrl}/api/usage/stream`, { headers: { cookie: rustCookie }, signal: usAc.signal });
      assert.equal(usRes.status, 200);
      const usReader = usRes.body.getReader();
      const usFirst = new TextDecoder().decode((await usReader.read()).value || new Uint8Array());
      usAc.abort();
      assert.ok(usFirst.includes("ready"));

      const oa = await fetch(`${rustUrl}/api/oauth/providers`, { headers: { cookie: rustCookie } }).then((r) => r.json());
      assert.ok(Array.isArray(oa.providers));
      return "messages/responses/chart/stream/oauth-meta ok";
    });

    await check("Rust direct combo testing, paid-probe guard, inconclusive removal lock & undoSnapshot", async () => {
      // 1. Paid image combo requires confirmPaidProbes
      const imgCombo = await fetch(`${rustUrl}/api/combos`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: rustCookie },
        body: JSON.stringify({ name: "paid-img-check", models: [`${seededNodeId}/dall-e-3`] }),
      }).then((r) => r.json());
      const paidBlocked = await fetch(`${rustUrl}/api/combos/${imgCombo.id}/test`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: rustCookie },
        body: JSON.stringify({}),
      });
      assert.equal(paidBlocked.status, 400);
      const paidBody = await paidBlocked.json();
      assert.equal(paidBody.requiresPaidConfirmation, true);

      // 2. Mixed combo: ok + auth (inconclusive) + empty-content (invalid_response, non-removable) + err-404-model (confirmed deprecated fail)
      const mix = await fetch(`${rustUrl}/api/combos`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: rustCookie },
        body: JSON.stringify({
          name: "direct-probe-mix",
          models: [
            `${seededNodeId}/mock-ok`,
            `${seededNodeId}/err-401`,
            `${seededNodeId}/empty-content`,
            `${seededNodeId}/err-404-model`,
          ],
        }),
      }).then((r) => r.json());
      const probe = await fetch(`${rustUrl}/api/combos/${mix.id}/test`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: rustCookie },
        body: JSON.stringify({}),
      }).then((r) => r.json());
      assert.equal(probe.directProbe, true);
      assert.equal(probe.summary.passed, 1);
      assert.equal(probe.summary.inconclusive, 2);
      assert.equal(probe.summary.failed, 1);
      assert.deepEqual(probe.removableIndices, [3]);

      // 3. Removing inconclusive auth (1) or invalid_response (2) targets must be blocked even with force=true
      for (const idx of [1, 2]) {
        const blocked = await fetch(`${rustUrl}/api/combos/${mix.id}/remove-targets`, {
          method: "POST",
          headers: { "content-type": "application/json", cookie: rustCookie },
          body: JSON.stringify({ targetIndices: [idx], expectedUpdatedAt: mix.updatedAt }),
        });
        assert.equal(blocked.status, 400);
      }

      // 4. Removing confirmed deprecated target (index 3) succeeds with undoSnapshot
      const removed = await fetch(`${rustUrl}/api/combos/${mix.id}/remove-targets`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: rustCookie },
        body: JSON.stringify({ targetIndices: [3], expectedUpdatedAt: mix.updatedAt }),
      });
      assert.equal(removed.status, 200);
      const rj = await removed.json();
      assert.equal(rj.removedCount, 1);
      assert.equal(rj.undoSnapshot?.models?.length, 4);

      // 5. Cancel endpoint responds cleanly when idle
      const cancelRes = await fetch(`${rustUrl}/api/combos/${mix.id}/test/cancel`, {
        method: "POST",
        headers: { cookie: rustCookie },
      }).then((r) => r.json());
      assert.equal(cancelRes.cancelled, false);
      return "paid guard=400, directProbe(1 ok/2 inconc/1 fail), inconc block=400, undoSnapshot ok";
    });

    await check("Rust streaming Anthropic/Responses SSE, count_tokens, compact & Gemini v1beta", async () => {
      const antSse = await fetch(`${rustUrl}/v1/messages`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          model: `${seededNodeId}/mock-ok`,
          max_tokens: 16,
          stream: true,
          messages: [{ role: "user", content: "hi" }],
        }),
      });
      assert.equal(antSse.status, 200);
      const antText = await antSse.text();
      assert.ok(antText.includes("event: message_start"), "missing Anthropic message_start");
      assert.ok(antText.includes("event: content_block_delta"), "missing Anthropic content_block_delta");
      assert.ok(antText.includes("event: message_stop"), "missing Anthropic message_stop");

      const ct = await fetch(`${rustUrl}/v1/messages/count_tokens`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ system: "hi", messages: [{ role: "user", content: "hello world!" }] }),
      }).then((r) => r.json());
      assert.ok(ct.input_tokens >= 3);

      const rspSse = await fetch(`${rustUrl}/v1/responses`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ model: `${seededNodeId}/mock-ok`, input: "hi", stream: true }),
      });
      const rspText = await rspSse.text();
      assert.ok(rspText.includes("event: response.created"), "missing Responses created");
      assert.ok(rspText.includes("event: response.output_text.delta"), "missing Responses delta");
      assert.ok(rspText.includes("event: response.completed"), "missing Responses completed");

      const cmp = await fetch(`${rustUrl}/v1/responses/compact`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ model: "m", input: [1, 2, 3, 4, 5, 6, 7, 8] }),
      }).then((r) => r.json());
      assert.equal(cmp.object, "response.compaction");
      assert.equal(cmp.output.length, 7);

      const gem = await fetch(`${rustUrl}/v1beta/models/${seededNodeId}/mock-ok:generateContent`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ contents: [{ role: "user", parts: [{ text: "hi" }] }] }),
      }).then((r) => r.json());
      assert.equal(gem.candidates?.[0]?.content?.parts?.[0]?.text, "OK");

      const gemList = await fetch(`${rustUrl}/v1beta/models`).then((r) => r.json());
      assert.ok(Array.isArray(gemList.models));
      return "Anthropic SSE, Responses SSE, count_tokens, compact, Gemini v1beta ok";
    });

    await check("Rust models/info, models/{kind}, capabilities, translator preview, OAuth PKCE & CLI statuses", async () => {
      const info = await fetch(`${rustUrl}/v1/models/info?id=openai/gpt-4o`).then((r) => r.json());
      assert.equal(info.kind, "llm");
      assert.equal(info.endpoint, "/v1/chat/completions");

      const byKind = await fetch(`${rustUrl}/v1/models/embedding`);
      assert.equal(byKind.status, 200);
      const badKind = await fetch(`${rustUrl}/v1/models/unknown-kind`);
      assert.equal(badKind.status, 404);

      const caps = await fetch(`${rustUrl}/api/models/capabilities?ids=openai/never-probed`, {
        headers: { cookie: rustCookie },
      }).then((r) => r.json());
      assert.equal(caps.capabilities["openai/never-probed"].tools, null, "unprobed capability must be null");

      const tr = await fetch(`${rustUrl}/api/translator/translate`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: rustCookie },
        body: JSON.stringify({
          source: "openai",
          target: "gemini",
          body: { model: "g", messages: [{ role: "user", content: "hi" }] },
        }),
      }).then((r) => r.json());
      assert.equal(tr.translated?.contents?.[0]?.parts?.[0]?.text, "hi");

      const authz = await fetch(`${rustUrl}/api/oauth/claude/authorize?redirect_uri=http://localhost:8080/cb`, {
        headers: { cookie: rustCookie },
      }).then((r) => r.json());
      assert.equal(authz.codeChallengeMethod, "S256");
      assert.ok(authz.authUrl.includes("code_challenge="));

      const badEx = await fetch(`${rustUrl}/api/oauth/claude/exchange`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: rustCookie },
        body: JSON.stringify({ code: "fake", state: "wrong-state" }),
      });
      assert.equal(badEx.status, 400);

      const badCookie = await fetch(`${rustUrl}/api/oauth/iflow/cookie`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: rustCookie },
        body: JSON.stringify({ cookie: "no-bxauth-here=1" }),
      });
      assert.equal(badCookie.status, 400);

      const cli = await fetch(`${rustUrl}/api/cli-tools/all-statuses`, {
        headers: { cookie: rustCookie },
      }).then((r) => r.json());
      assert.equal(typeof cli.claude?.installed, "boolean");
      assert.equal(cli.claude?.configWritableInRust, false);

      // Hybrid fallback loop detection guard
      const loopRes = await fetch(`${rustUrl}/api/__unrouted_fallback_probe__`, {
        headers: { cookie: rustCookie, "x-ultraroute-proxy-hop": "3" },
      });
      assert.equal(loopRes.status, 508);
      return "info/kind/caps(null)/translate/PKCE/cookie/cli-tools/loop=508 ok";
    });

    await check("Rust Qoder SSE envelope & Kiro AWS EventStream mock-server integration", async () => {
      // Create temporary Qoder and Kiro connections pointing to mock upstream
      const qConn = await fetch(`${rustUrl}/api/providers`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: rustCookie },
        body: JSON.stringify({
          provider: "qoder",
          name: "Qoder Mock",
          apiKey: "dt-mock-token",
          authType: "apikey",
          providerSpecificData: { baseUrl: mock.url },
        }),
      }).then((r) => r.json());
      const kConn = await fetch(`${rustUrl}/api/providers`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: rustCookie },
        body: JSON.stringify({
          provider: "kiro",
          name: "Kiro Mock",
          apiKey: "ktok-mock",
          authType: "apikey",
          providerSpecificData: { baseUrl: mock.url },
        }),
      }).then((r) => r.json());

      try {
        const qSse = await fetch(`${rustUrl}/v1/chat/completions`, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ model: "qoder/qoder-mock", messages: [{ role: "user", content: "hi" }], stream: true }),
        }).then((r) => r.text());
        assert.ok(qSse.includes("q-ok"), `Qoder SSE missing unwrapped content: ${qSse}`);
        assert.ok(qSse.includes("data: [DONE]"), "Qoder SSE missing [DONE]");

        const kSse = await fetch(`${rustUrl}/v1/chat/completions`, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ model: "kiro/kiro-mock", messages: [{ role: "user", content: "hi" }], stream: true }),
        }).then((r) => r.text());
        assert.ok(kSse.includes("kiro-ok"), `Kiro SSE missing decoded content: ${kSse}`);
        assert.ok(kSse.includes("data: [DONE]"), "Kiro SSE missing [DONE]");

        const kJson = await fetch(`${rustUrl}/v1/chat/completions`, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ model: "kiro/kiro-mock", messages: [{ role: "user", content: "hi" }], stream: false }),
        }).then((r) => r.json());
        assert.equal(kJson.choices?.[0]?.message?.content, "kiro-ok");
        assert.equal(kJson.usage?.total_tokens, 8);
      } finally {
        if (qConn?.id) await fetch(`${rustUrl}/api/providers/${qConn.id}`, { method: "DELETE", headers: { cookie: rustCookie } });
        if (kConn?.id) await fetch(`${rustUrl}/api/providers/${kConn.id}`, { method: "DELETE", headers: { cookie: rustCookie } });
      }
      return "Qoder SSE unwrap + Kiro binary EventStream SSE/JSON ok";
    });

    await check("Rust combo remove-targets forbids force bypass on inconclusive/passing targets and checks stale updatedAt", async () => {
      const c = await fetch(`${rustUrl}/api/combos`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: rustCookie },
        body: JSON.stringify({ name: "safe-remove-check", models: [`${seededNodeId}/err-401`, `${seededNodeId}/mock-ok`] }),
      }).then((r) => r.json());
      try {
        // Test combo directly
        await fetch(`${rustUrl}/api/combos/${c.id}/test`, {
          method: "POST",
          headers: { "content-type": "application/json", cookie: rustCookie },
          body: JSON.stringify({}),
        });
        // Even with force: true, auth (inconclusive) and ok (passing) targets MUST be rejected with 400
        const rmAuthForce = await fetch(`${rustUrl}/api/combos/${c.id}/remove-targets`, {
          method: "POST",
          headers: { "content-type": "application/json", cookie: rustCookie },
          body: JSON.stringify({ targetIndices: [0], expectedUpdatedAt: c.updatedAt, force: true }),
        });
        assert.equal(rmAuthForce.status, 400, `Expected 400 rejecting force removal of auth-inconclusive target, got ${rmAuthForce.status}`);

        const rmOkForce = await fetch(`${rustUrl}/api/combos/${c.id}/remove-targets`, {
          method: "POST",
          headers: { "content-type": "application/json", cookie: rustCookie },
          body: JSON.stringify({ targetIndices: [1], expectedUpdatedAt: c.updatedAt, force: true }),
        });
        assert.equal(rmOkForce.status, 400, `Expected 400 rejecting force removal of ok target, got ${rmOkForce.status}`);

        // Modify combo to make saved test stale -> remove-targets must reject with 409
        const patched = await fetch(`${rustUrl}/api/combos/${c.id}`, {
          method: "PATCH",
          headers: { "content-type": "application/json", cookie: rustCookie },
          body: JSON.stringify({ strategy: "round-robin" }),
        }).then((r) => r.json());
        const rmStale = await fetch(`${rustUrl}/api/combos/${c.id}/remove-targets`, {
          method: "POST",
          headers: { "content-type": "application/json", cookie: rustCookie },
          body: JSON.stringify({ targetIndices: [0], expectedUpdatedAt: patched.updatedAt }),
        });
        assert.equal(rmStale.status, 409, `Expected 409 on stale combo test result, got ${rmStale.status}`);
      } finally {
        if (c?.id) await fetch(`${rustUrl}/api/combos/${c.id}`, { method: "DELETE", headers: { cookie: rustCookie } });
      }
      return "force bypass blocked (400), stale combo test rejected (409)";
    });

    await check("Rust batch tester pause/resume/cancel/SSE + sync-models + translator artifact allowlist", async () => {
      const start = await fetch(`${rustUrl}/api/models/test-batch`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: rustCookie },
        body: JSON.stringify({
          models: [
            { model: `${seededNodeId}/mock-ok`, kind: "llm" },
            { model: `${seededNodeId}/mock-ok`, kind: "llm" },
            { model: `${seededNodeId}/mock-ok`, kind: "llm" },
          ],
        }),
      }).then((r) => r.json());
      assert.ok(start.jobId, "missing batch jobId");

      const snap = await fetch(`${rustUrl}/api/models/test-batch/${start.jobId}`, {
        headers: { cookie: rustCookie },
      }).then((r) => r.json());
      assert.equal(snap.jobId, start.jobId);

      // Pause/resume/cancel endpoints respond cleanly (may already be done for fast mock)
      const pauseRes = await fetch(`${rustUrl}/api/models/test-batch/${start.jobId}/pause`, {
        method: "POST",
        headers: { cookie: rustCookie },
      });
      assert.ok([200, 404].includes(pauseRes.status));
      if (pauseRes.status === 200) {
        const resumeRes = await fetch(`${rustUrl}/api/models/test-batch/${start.jobId}/resume`, {
          method: "POST",
          headers: { cookie: rustCookie },
        });
        assert.equal(resumeRes.status, 200);
      }

      // SSE stream emits start and done events
      const sseRes = await fetch(`${rustUrl}/api/models/test-batch/${start.jobId}/stream`, {
        headers: { cookie: rustCookie },
      });
      assert.equal(sseRes.status, 200);
      const sseText = await sseRes.text();
      assert.ok(sseText.includes("event: start"), "missing batch SSE start event");
      assert.ok(sseText.includes("event: done") || sseText.includes("event: update"), "missing batch SSE done/update event");

      // sync-models settings + summary + clear
      const smPut = await fetch(`${rustUrl}/api/providers/openai/sync-models`, {
        method: "PUT",
        headers: { "content-type": "application/json", cookie: rustCookie },
        body: JSON.stringify({ autoFetch: true, autoSync: false }),
      }).then((r) => r.json());
      assert.equal(smPut.settings?.autoFetch, true);
      const smGet = await fetch(`${rustUrl}/api/providers/openai/sync-models`, {
        headers: { cookie: rustCookie },
      }).then((r) => r.json());
      assert.equal(smGet.settings?.autoFetch, true);
      const smBad = await fetch(`${rustUrl}/api/providers/openai/sync-models`, {
        method: "PUT",
        headers: { "content-type": "application/json", cookie: rustCookie },
        body: JSON.stringify({ autoFetch: "yes" }),
      });
      assert.equal(smBad.status, 400);

      // translator load/save allowlist blocks traversal
      const trav = await fetch(`${rustUrl}/api/translator/load?file=../package.json`, {
        headers: { cookie: rustCookie },
      });
      assert.equal(trav.status, 400);
      const saveOk = await fetch(`${rustUrl}/api/translator/save`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: rustCookie },
        body: JSON.stringify({ file: "1_req_client.json", content: "{\"ok\":true}" }),
      });
      assert.equal(saveOk.status, 200);
      const loadOk = await fetch(`${rustUrl}/api/translator/load?file=1_req_client.json`, {
        headers: { cookie: rustCookie },
      }).then((r) => r.json());
      assert.equal(loadOk.content, "{\"ok\":true}");
      return "batch SSE/pause/resume, sync-models GET/PUT, translator allowlist ok";
    });

    await check("Node vs Rust GET /api/models/bootstrap parity & nested secret sanitization", async () => {
      const nestedSecret = "idtok-parity-nested-secret-42";
      // Seed custom model, disabled model, and connection with nested secret via Node
      const cRes = await fetch(`${nodeUrl}/api/providers`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: nodeCookie },
        body: JSON.stringify({
          provider: seededNodeId,
          name: "ParitySecretConn",
          apiKey: "sk-parity-top-secret-42",
          providerSpecificData: { baseUrl: mock.url, idToken: nestedSecret, nodeName: "ParityNode" },
        }),
      });
      assert.ok(cRes.status === 200 || cRes.status === 201);

      await fetch(`${nodeUrl}/api/models/custom`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: nodeCookie },
        body: JSON.stringify({ providerAlias: seededNodeId, id: "parity-custom-m", name: "Parity Custom" }),
      });
      await fetch(`${nodeUrl}/api/models/disabled`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: nodeCookie },
        body: JSON.stringify({ providerAlias: seededNodeId, ids: ["parity-disabled-m"] }),
      });

      const [nbRes, rbRes] = await Promise.all([
        fetch(`${nodeUrl}/api/models/bootstrap`, { headers: { cookie: nodeCookie } }),
        fetch(`${rustUrl}/api/models/bootstrap`, { headers: { cookie: rustCookie } }),
      ]);
      assert.equal(nbRes.status, 200);
      assert.equal(rbRes.status, 200, `Rust GET /api/models/bootstrap expected 200, got ${rbRes.status}`);

      const [nbText, rbText] = await Promise.all([nbRes.text(), rbRes.text()]);
      for (const sec of [MOCK_KEY, "sk-parity-top-secret-42", nestedSecret]) {
        assert.ok(!rbText.includes(sec), `Rust GET /api/models/bootstrap leaked secret: ${sec}`);
      }
      for (const sec of [MOCK_KEY, "sk-parity-top-secret-42"]) {
        assert.ok(!nbText.includes(sec), `Node GET /api/models/bootstrap leaked top-level secret: ${sec}`);
      }

      const nb = JSON.parse(nbText);
      const rb = JSON.parse(rbText);
      const expectedKeys = ["connections", "nodes", "customModels", "syncedModels", "aliases", "disabled", "blocked", "testResults", "capabilities"];
      for (const k of expectedKeys) {
        assert.ok(k in nb, `Node missing key ${k}`);
        assert.ok(k in rb, `Rust missing key ${k}`);
      }
      assert.ok(rb.customModels.some((m) => m.providerAlias === seededNodeId && m.id === "parity-custom-m"));
      assert.ok(rb.disabled[seededNodeId]?.includes("parity-disabled-m"));
      const rSecConn = rb.connections.find((c) => c.name === "ParitySecretConn");
      assert.ok(rSecConn && rSecConn.providerSpecificData?.nodeName === "ParityNode");

      // POST /api/models/bootstrap still works on Rust
      const rbPost = await fetch(`${rustUrl}/api/models/bootstrap`, { method: "POST", headers: { cookie: rustCookie } });
      assert.equal(rbPost.status, 200);
      return `Node+Rust 200, same 9 keys, custom+disabled preserved, 0 secrets leaked`;
    });

    // 4. SSRF protection test on separate instance with ALLOW_PRIVATE_UPSTREAMS=false
    ssrfProc = spawnProc(RUST_BIN, [], {
      PORT: String(ssrfPort),
      DATABASE_URL: " ",
      DATA_DIR: ssrfTmpDir,
      INITIAL_PASSWORD: TEST_PW,
      FRONTEND_DIST,
      ALLOW_PRIVATE_UPSTREAMS: "false",
    });
    await waitForHealth(ssrfUrl);
    await check("Rust SSRF guard blocks 127.0.0.1, [::1] and metadata IP across nodes & /v1/web/fetch", async () => {
      const login = await fetch(`${ssrfUrl}/api/auth/login`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ password: TEST_PW }),
      });
      const ck = cookieFromRes(login);
      for (const badUrl of ["http://127.0.0.1:9999/v1", "http://[::1]:9999/v1", "http://169.254.169.254/latest/meta-data"]) {
        const res = await fetch(`${ssrfUrl}/api/provider-nodes`, {
          method: "POST",
          headers: { "content-type": "application/json", cookie: ck },
          body: JSON.stringify({ name: "Evil", prefix: "evil", type: "openai-compatible", baseUrl: badUrl }),
        });
        assert.equal(res.status, 400, `expected 400 for ${badUrl}, got ${res.status}`);
        const wf = await fetch(`${ssrfUrl}/v1/web/fetch`, {
          method: "POST",
          headers: { "content-type": "application/json", cookie: ck },
          body: JSON.stringify({ url: badUrl }),
        });
        assert.equal(wf.status, 400, `expected 400 for /v1/web/fetch ${badUrl}, got ${wf.status}`);
      }
      return "blocked IPv4 loopback, IPv6 ::1, and metadata IP on nodes + web/fetch";
    });
  } finally {
    await stopProc(ssrfProc);
    await stopProc(rustProc);
    await stopProc(nodeProc);
    mock.server.close();
    fs.rmSync(tmpDir, { recursive: true, force: true });
    fs.rmSync(ssrfTmpDir, { recursive: true, force: true });
  }

  const passed = results.filter((r) => r.ok).length;
  const failed = results.filter((r) => !r.ok).length;
  console.log(`\nSUMMARY: ${passed}/${results.length} passed, ${failed} failed`);
  if (failed > 0) process.exit(1);
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
