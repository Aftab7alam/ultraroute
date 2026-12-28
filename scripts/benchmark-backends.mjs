import http from "node:http";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawn, execSync } from "node:child_process";

const ROOT = process.cwd();
const RUST_BIN = process.env.RUST_BIN || path.join(ROOT, "backend-rust/target/release-fast/ultraroute-backend");
const FRONTEND_DIST = path.join(ROOT, "frontend/dist");
const TEST_PW = "bench-password-123";

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

function percentile(sorted, p) {
  if (!sorted.length) return 0;
  const idx = Math.min(sorted.length - 1, Math.ceil((p / 100) * sorted.length) - 1);
  return Number(sorted[Math.max(0, idx)].toFixed(2));
}

function startMockUpstream() {
  const server = http.createServer(async (req, res) => {
    const chunks = [];
    for await (const c of req) chunks.push(c);
    let body = {};
    try {
      body = JSON.parse(Buffer.concat(chunks).toString("utf8"));
    } catch {
      body = {};
    }
    if (body.stream) {
      res.writeHead(200, {
        "content-type": "text/event-stream; charset=utf-8",
        "cache-control": "no-cache",
      });
      for (let i = 0; i < 4; i++) {
        res.write(
          `data: ${JSON.stringify({
            id: "bench-stream",
            object: "chat.completion.chunk",
            model: body.model,
            choices: [{ index: 0, delta: { content: `t${i} ` }, finish_reason: null }],
          })}\n\n`
        );
        if (i < 3) await sleep(5);
      }
      res.write("data: [DONE]\n\n");
      res.end();
      return;
    }
    res.writeHead(200, { "content-type": "application/json" });
    res.end(
      JSON.stringify({
        id: "bench-ok",
        object: "chat.completion",
        created: Math.floor(Date.now() / 1000),
        model: body.model,
        choices: [{ index: 0, message: { role: "assistant", content: "OK" }, finish_reason: "stop" }],
        usage: { prompt_tokens: 8, completion_tokens: 2, total_tokens: 10 },
      })
    );
  });

  return new Promise((resolve) => {
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      resolve({ server, url: `http://127.0.0.1:${addr.port}/v1` });
    });
  });
}

async function waitForHealth(baseUrl) {
  for (let i = 0; i < 100; i++) {
    try {
      const r = await fetch(`${baseUrl}/api/health`);
      if (r.ok) return;
    } catch {
      // retry
    }
    await sleep(100);
  }
  throw new Error(`Timed out waiting for ${baseUrl}/api/health`);
}

function getProcessMetrics(pid) {
  try {
    const out = execSync(`ps -o rss=,cputime= -p ${pid}`, { encoding: "utf8" }).trim();
    const [rssKb, cputime] = out.split(/\s+/);
    return { rssMiB: Number((Number(rssKb) / 1024).toFixed(2)), cputime };
  } catch {
    return { rssMiB: null, cputime: null };
  }
}

async function runPool(total, concurrency, fn) {
  let next = 0;
  let errors = 0;
  const latencies = [];
  const startAll = performance.now();

  async function worker() {
    while (true) {
      const i = next++;
      if (i >= total) return;
      const t0 = performance.now();
      try {
        await fn();
        latencies.push(performance.now() - t0);
      } catch {
        errors++;
      }
    }
  }

  await Promise.all(Array.from({ length: concurrency }, worker));
  const elapsedSec = (performance.now() - startAll) / 1000;
  latencies.sort((a, b) => a - b);
  return {
    total,
    concurrency,
    errors,
    rps: Number(((total - errors) / elapsedSec).toFixed(1)),
    elapsedMs: Number((elapsedSec * 1000).toFixed(1)),
    p50Ms: percentile(latencies, 50),
    p95Ms: percentile(latencies, 95),
    p99Ms: percentile(latencies, 99),
  };
}

async function stopProc(child) {
  if (!child || child.killed || child.exitCode !== null) return;
  child.kill("SIGTERM");
  await new Promise((resolve) => {
    const t = setTimeout(() => {
      try {
        child.kill("SIGKILL");
      } catch {
        // ignore
      }
      resolve();
    }, 3000);
    child.once("exit", () => {
      clearTimeout(t);
      resolve();
    });
  });
}

async function seedViaNode(port, tmpDir, mockUrl) {
  const baseUrl = `http://127.0.0.1:${port}`;
  const child = spawn("node", ["--loader", "./bin/alias-loader.mjs", "dist/server.js"], {
    cwd: path.join(ROOT, "backend"),
    env: {
      ...process.env,
      PORT: String(port),
      DATABASE_URL: " ",
      DATA_DIR: tmpDir,
      INITIAL_PASSWORD: TEST_PW,
      FRONTEND_DIST,
      NODE_ENV: "production",
      ALLOW_PRIVATE_UPSTREAMS: "true",
      REQUIRE_API_KEY: "false",
    },
    stdio: "ignore",
  });
  try {
    await waitForHealth(baseUrl);
    const login = await fetch(`${baseUrl}/api/auth/login`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ password: TEST_PW }),
    });
    const cookie = (login.headers.getSetCookie?.() || []).find((c) => c.startsWith("9r_session="))?.split(";")[0] || "";
    const nodeRes = await fetch(`${baseUrl}/api/provider-nodes`, {
      method: "POST",
      headers: { "content-type": "application/json", cookie },
      body: JSON.stringify({ name: "Bench", prefix: "bench", type: "openai-compatible", apiType: "chat", baseUrl: mockUrl }),
    });
    const nodeData = await nodeRes.json();
    const nodeId = nodeData.node?.id || nodeData.id;
    await fetch(`${baseUrl}/api/providers`, {
      method: "POST",
      headers: { "content-type": "application/json", cookie },
      body: JSON.stringify({ provider: nodeId, name: "BenchConn", apiKey: "sk-bench-fake-key" }),
    });
    return nodeId;
  } finally {
    await stopProc(child);
  }
}

async function benchTarget(name, cmd, args, env, cwd, port, model) {
  const baseUrl = `http://127.0.0.1:${port}`;
  const child = spawn(cmd, args, {
    cwd,
    env: { ...process.env, ...env },
    stdio: "ignore",
  });
  try {
    await waitForHealth(baseUrl);
    // Warmup
    for (let i = 0; i < 10; i++) {
      await fetch(`${baseUrl}/api/health`).then((r) => r.text());
      await fetch(`${baseUrl}/v1/models`).then((r) => r.text());
      await fetch(`${baseUrl}/v1/chat/completions`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ model, messages: [{ role: "user", content: "hi" }], stream: false }),
      }).then((r) => r.text());
    }
    const rssBefore = getProcessMetrics(child.pid);

    const health = await runPool(200, 20, async () => {
      const r = await fetch(`${baseUrl}/api/health`);
      if (!r.ok) throw new Error(`HTTP ${r.status}`);
      await r.text();
    });

    const models = await runPool(200, 20, async () => {
      const r = await fetch(`${baseUrl}/v1/models`);
      if (!r.ok) throw new Error(`HTTP ${r.status}`);
      await r.text();
    });

    const chatNonStream = await runPool(100, 10, async () => {
      const r = await fetch(`${baseUrl}/v1/chat/completions`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ model, messages: [{ role: "user", content: "bench" }], stream: false }),
      });
      if (!r.ok) throw new Error(`HTTP ${r.status}`);
      await r.text();
    });

    const chatStreamTtft = await runPool(40, 8, async () => {
      const r = await fetch(`${baseUrl}/v1/chat/completions`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ model, messages: [{ role: "user", content: "stream" }], stream: true }),
      });
      if (!r.ok) throw new Error(`HTTP ${r.status}`);
      const reader = r.body.getReader();
      await reader.read(); // TTFT measured as first chunk arrival inside runPool? Drain below!
      await reader.cancel();
    });

    // Separate accurate TTFT-only measurement (first byte latency)
    const ttfts = [];
    for (let i = 0; i < 30; i++) {
      const t0 = performance.now();
      const r = await fetch(`${baseUrl}/v1/chat/completions`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ model, messages: [{ role: "user", content: "ttft" }], stream: true }),
      });
      const reader = r.body.getReader();
      await reader.read();
      ttfts.push(performance.now() - t0);
      while (true) {
        const { done } = await reader.read();
        if (done) break;
      }
    }
    ttfts.sort((a, b) => a - b);

    const rssAfter = getProcessMetrics(child.pid);
    return {
      name,
      rssBeforeMiB: rssBefore.rssMiB,
      rssAfterMiB: rssAfter.rssMiB,
      cpuTime: rssAfter.cputime,
      health,
      models,
      chatNonStream,
      chatStreamConcurrency: chatStreamTtft,
      streamTtftMs: {
        p50: percentile(ttfts, 50),
        p95: percentile(ttfts, 95),
        p99: percentile(ttfts, 99),
      },
    };
  } finally {
    await stopProc(child);
  }
}

async function main() {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "ur-bench-"));
  const mock = await startMockUpstream();
  try {
    const nodeId = await seedViaNode(3110, tmpDir, mock.url);
    const model = `${nodeId}/bench-ok`;
    const commonEnv = {
      DATABASE_URL: " ",
      DATA_DIR: tmpDir,
      INITIAL_PASSWORD: TEST_PW,
      FRONTEND_DIST,
      NODE_ENV: "production",
      ALLOW_PRIVATE_UPSTREAMS: "true",
      REQUIRE_API_KEY: "false",
    };

    const nodeResult = await benchTarget(
      "node-express",
      "node",
      ["--loader", "./bin/alias-loader.mjs", "dist/server.js"],
      { ...commonEnv, PORT: "3111" },
      path.join(ROOT, "backend"),
      3111,
      model
    );

    const rustResult = await benchTarget(
      "rust-axum-release",
      RUST_BIN,
      [],
      { ...commonEnv, PORT: "3112" },
      ROOT,
      3112,
      model
    );

    const report = {
      measuredAt: new Date().toISOString(),
      environment: {
        nodeVersion: process.version,
        cpus: os.cpus().length,
        platform: `${os.platform()} ${os.arch()}`,
      },
      node: nodeResult,
      rust: rustResult,
    };

    console.log(JSON.stringify(report, null, 2));
  } finally {
    mock.server.close();
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
