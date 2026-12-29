import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import crypto from "node:crypto";
import { spawn, execSync } from "node:child_process";
import { DatabaseSync } from "node:sqlite";

const ROOT = process.cwd();
const RUST_BIN = process.env.RUST_BIN || path.join(ROOT, "backend-rust/target/release-fast/ultraroute-backend");
const FRONTEND_DIST = path.join(ROOT, "frontend/dist");
const TEST_PW = "bench-load-secret-123";

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

function percentile(sorted, p) {
  if (!sorted.length) return 0;
  const idx = Math.min(sorted.length - 1, Math.ceil((p / 100) * sorted.length) - 1);
  return Number(sorted[Math.max(0, idx)].toFixed(2));
}

function parseArgs(argv) {
  const args = { out: null, port: Number(process.env.BENCH_PORT || 3218), quick: false };
  for (let i = 2; i < argv.length; i++) {
    if (argv[i] === "--out" && argv[i + 1]) {
      args.out = argv[++i];
    } else if (argv[i] === "--port" && argv[i + 1]) {
      args.port = Number(argv[++i]);
    } else if (argv[i] === "--quick") {
      args.quick = true;
    }
  }
  return args;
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

function hashPasswordPbkdf2(password) {
  const salt = crypto.randomBytes(16).toString("hex");
  const hash = crypto.pbkdf2Sync(password, salt, 10000, 32, "sha256").toString("hex");
  return `pbkdf2:${salt}:${hash}`;
}

function seedHeavySqliteDb(tmpDir) {
  const dbDir = path.join(tmpDir, "db");
  fs.mkdirSync(dbDir, { recursive: true });
  const dbPath = path.join(dbDir, "data.sqlite");
  const db = new DatabaseSync(dbPath);
  const now = new Date().toISOString();
  const futureIso = new Date(Date.now() + 180_000).toISOString();

  db.exec(`
    PRAGMA journal_mode = WAL;
    CREATE TABLE IF NOT EXISTS _meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS settings (id INTEGER PRIMARY KEY CHECK (id = 1), data TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS providerConnections (id TEXT PRIMARY KEY, provider TEXT NOT NULL, authType TEXT NOT NULL, name TEXT, email TEXT, priority INTEGER, isActive INTEGER DEFAULT 1, data TEXT NOT NULL, createdAt TEXT NOT NULL, updatedAt TEXT NOT NULL);
    CREATE INDEX IF NOT EXISTS idx_pc_provider ON providerConnections(provider);
    CREATE INDEX IF NOT EXISTS idx_pc_provider_active ON providerConnections(provider, isActive);
    CREATE INDEX IF NOT EXISTS idx_pc_priority ON providerConnections(provider, priority);
    CREATE TABLE IF NOT EXISTS providerNodes (id TEXT PRIMARY KEY, type TEXT, name TEXT, data TEXT NOT NULL, createdAt TEXT NOT NULL, updatedAt TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS proxyPools (id TEXT PRIMARY KEY, isActive INTEGER DEFAULT 1, testStatus TEXT, data TEXT NOT NULL, createdAt TEXT NOT NULL, updatedAt TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS apiKeys (id TEXT PRIMARY KEY, key TEXT UNIQUE NOT NULL, name TEXT, machineId TEXT, isActive INTEGER DEFAULT 1, createdAt TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS combos (id TEXT PRIMARY KEY, name TEXT UNIQUE NOT NULL, kind TEXT, models TEXT NOT NULL, strategy TEXT NOT NULL DEFAULT 'priority', stepCount INTEGER NOT NULL DEFAULT 1, createdAt TEXT NOT NULL, updatedAt TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS kv (scope TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, PRIMARY KEY (scope, key));
    CREATE INDEX IF NOT EXISTS idx_kv_scope ON kv(scope);
    CREATE TABLE IF NOT EXISTS usageHistory (id INTEGER PRIMARY KEY AUTOINCREMENT, timestamp TEXT NOT NULL, provider TEXT, model TEXT, connectionId TEXT, apiKey TEXT, endpoint TEXT, promptTokens INTEGER DEFAULT 0, completionTokens INTEGER DEFAULT 0, cost REAL DEFAULT 0, status TEXT, tokens TEXT, meta TEXT);
    CREATE TABLE IF NOT EXISTS usageDaily (dateKey TEXT PRIMARY KEY, data TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS requestDetails (id TEXT PRIMARY KEY, timestamp TEXT NOT NULL, provider TEXT, model TEXT, connectionId TEXT, status TEXT, data TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS codebuddyAccounts (id INTEGER PRIMARY KEY AUTOINCREMENT, email TEXT NOT NULL, password TEXT NOT NULL, profileDir TEXT, ammailAlias TEXT, signupMethod TEXT DEFAULT 'google', apiKey TEXT, apiKeyStatus TEXT DEFAULT 'pending', lastError TEXT, lastRunAt INTEGER, createdAt TEXT NOT NULL, provider TEXT DEFAULT 'codebuddy', canvaEnrolled INTEGER DEFAULT 0, UNIQUE(email, provider));
    CREATE TABLE IF NOT EXISTS codebuddyJobs (id TEXT PRIMARY KEY, type TEXT NOT NULL, status TEXT DEFAULT 'queued', count INTEGER DEFAULT 0, completed INTEGER DEFAULT 0, success INTEGER DEFAULT 0, failed INTEGER DEFAULT 0, progress INTEGER DEFAULT 0, resultsJson TEXT NOT NULL DEFAULT '[]', createdAt TEXT NOT NULL, startedAt INTEGER, finishedAt INTEGER);
    CREATE TABLE IF NOT EXISTS ammailOtps (id INTEGER PRIMARY KEY AUTOINCREMENT, address TEXT NOT NULL, alias TEXT NOT NULL, domain TEXT, sender TEXT, subject TEXT, otpCode TEXT, verifyUrl TEXT, bodyText TEXT, bodyHtml TEXT, messageShortId TEXT, rawEventJson TEXT, receivedAt INTEGER NOT NULL, usedAt INTEGER DEFAULT 0);
  `);

  db.prepare("INSERT OR REPLACE INTO _meta (key, value) VALUES (?, ?)").run("schemaVersion", "2");
  db.prepare("INSERT OR REPLACE INTO settings (id, data) VALUES (1, ?)").run(
    JSON.stringify({
      requireLogin: true,
      requireApiKey: false,
      passwordHash: hashPasswordPbkdf2(TEST_PW),
      theme: "dark",
    })
  );

  // 5 custom providerNodes
  const customNodeIds = [];
  const insNode = db.prepare(
    "INSERT INTO providerNodes (id, type, name, data, createdAt, updatedAt) VALUES (?, ?, ?, ?, ?, ?)"
  );
  for (let i = 0; i < 5; i++) {
    const id = `openai-compatible-custom-${i}`;
    const prefix = `customnode${i}`;
    customNodeIds.push({ id, prefix });
    insNode.run(
      id,
      "openai-compatible",
      `Custom Node ${i}`,
      JSON.stringify({
        id,
        type: "openai-compatible",
        name: `Custom Node ${i}`,
        prefix,
        apiType: "chat",
        baseUrl: `https://custom-${i}.example.com/v1`,
        createdAt: now,
        updatedAt: now,
      }),
      now,
      now
    );
  }

  // 40 connections (30 static across providers + 10 custom nodes)
  const staticProviders = [
    ["openai", "openai"],
    ["anthropic", "claude"],
    ["openrouter", "openrouter"],
    ["google", "gemini"],
    ["groq", "groq"],
    ["deepseek", "deepseek"],
    ["nvidia", "nvidia"],
    ["together", "together"],
    ["fireworks", "fireworks"],
    ["mistral", "mistral"],
    ["cohere", "cohere"],
    ["perplexity", "perplexity"],
    ["xai", "xai"],
    ["cerebras", "cerebras"],
    ["qwen", "qwen"],
  ];

  const insConn = db.prepare(
    "INSERT INTO providerConnections (id, provider, authType, name, email, priority, isActive, data, createdAt, updatedAt) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
  );
  for (let i = 0; i < 40; i++) {
    const id = `conn-bench-${String(i).padStart(2, "0")}`;
    const isCustom = i >= 30;
    const prov = isCustom ? customNodeIds[i % 5].id : staticProviders[i % staticProviders.length][0];
    const isActive = i % 7 === 0 ? 0 : 1;
    const rateLimited = i % 9 === 0 ? futureIso : null;
    const lastError = i % 11 === 0 ? "upstream 429 rate limited" : null;
    const data = {
      id,
      provider: prov,
      authType: i % 5 === 0 ? "oauth" : "apikey",
      name: `Connection ${i} (${prov})`,
      priority: (i % 4) + 1,
      isActive: Boolean(isActive),
      apiKey: `sk-secret-do-not-leak-${i}-abcdef123456`,
      accessToken: i % 5 === 0 ? `tok-secret-access-${i}-xyz` : undefined,
      refreshToken: i % 5 === 0 ? `tok-secret-refresh-${i}-xyz` : undefined,
      rateLimitedUntil: rateLimited,
      testStatus: rateLimited ? "unavailable" : lastError ? "error" : "active",
      lastError,
      providerSpecificData: {
        baseUrl: isCustom ? `https://custom-${i % 5}.example.com/v1` : undefined,
        clientSecret: `client-secret-hidden-${i}`,
      },
      createdAt: now,
      updatedAt: now,
    };
    insConn.run(
      id,
      prov,
      data.authType,
      data.name,
      `user${i}@example.com`,
      data.priority,
      isActive,
      JSON.stringify(data),
      now,
      now
    );
  }

  // API keys (10)
  const insKey = db.prepare(
    "INSERT INTO apiKeys (id, key, name, machineId, isActive, createdAt) VALUES (?, ?, ?, ?, ?, ?)"
  );
  for (let i = 0; i < 10; i++) {
    insKey.run(`key-${i}`, `sk-9r-bench-key-${i}-0000`, `Bench Key ${i}`, "bench-machine", 1, now);
  }

  // Combos (15)
  const insCombo = db.prepare(
    "INSERT INTO combos (id, name, kind, models, strategy, stepCount, createdAt, updatedAt) VALUES (?, ?, ?, ?, ?, ?, ?, ?)"
  );
  for (let i = 0; i < 15; i++) {
    insCombo.run(
      `combo-${i}`,
      `bench-combo-${i}`,
      i % 5 === 0 ? "image" : "chat",
      JSON.stringify(["openai/gpt-4o", "openrouter/gpt-4o", "claude/claude-sonnet-4", "groq/llama-3.3-70b"]),
      i % 2 === 0 ? "priority" : "round-robin",
      1,
      now,
      now
    );
  }

  // KV bulk insert
  const insKv = db.prepare("INSERT INTO kv (scope, key, value) VALUES (?, ?, ?)");
  db.exec("BEGIN");

  // 5,000 synced models in Node "alias|model" row format
  const objectAliases = [
    "openai",
    "claude",
    "openrouter",
    "gemini",
    "deepseek",
    "nvidia",
    "together",
    "fireworks",
    "mistral",
    "cohere",
    "xai",
    "cerebras",
    "qwen",
    ...customNodeIds.map((n) => n.prefix),
  ];
  const sharedModels = ["gpt-4o", "claude-sonnet-4", "llama-3.3-70b", "deepseek-r1"];
  const metadataIds = [];
  let syncedObjectCount = 0;

  // Duplicate bare IDs across multiple aliases
  for (const alias of ["openai", "openrouter", "nvidia", "together", customNodeIds[0].prefix]) {
    for (const m of sharedModels) {
      const key = `${alias}|${m}`;
      const fullId = `${alias}/${m}`;
      metadataIds.push(fullId);
      insKv.run(
        "syncedModels",
        key,
        JSON.stringify({
          id: m,
          name: `${m} (${alias})`,
          providerAlias: alias,
          kind: "llm",
          context_length: 128000,
          owned_by: alias,
          source: alias === "openai" && m === "gpt-4o" ? "manual" : "sync",
          manual: alias === "openai" && m === "gpt-4o",
          stale: false,
          syncedAt: now,
        })
      );
      syncedObjectCount++;
    }
  }

  for (let i = syncedObjectCount; i < 5000; i++) {
    const alias = objectAliases[i % objectAliases.length];
    const kind = i % 25 === 0 ? "image" : i % 33 === 0 ? "embedding" : i % 47 === 0 ? "tts" : "llm";
    const id = `bench-${kind}-model-${String(i).padStart(4, "0")}`;
    const stale = i >= 4960; // 40 stale non-manual models
    const manual = i === 101;
    const key = `${alias}|${id}`;
    if (metadataIds.length < 6500) metadataIds.push(`${alias}/${id}`);
    insKv.run(
      "syncedModels",
      key,
      JSON.stringify({
        id,
        name: `Bench ${kind.toUpperCase()} ${i}`,
        providerAlias: alias,
        kind,
        context_length: kind === "llm" ? 65536 : null,
        owned_by: alias,
        source: manual ? "manual" : "sync",
        manual,
        stale,
        syncedAt: now,
      })
    );
    syncedObjectCount++;
  }

  // 1,200 synced models in Rust array format (key='groq' and key='perplexity')
  const groqArr = [];
  for (let i = 0; i < 800; i++) {
    const id = i === 0 ? "llama-3.3-70b" : `groq-bench-model-${String(i).padStart(4, "0")}`;
    groqArr.push({ id, name: `Groq Model ${i}`, kind: "llm", context_length: 32768 });
    metadataIds.push(`groq/${id}`);
  }
  insKv.run("syncedModels", "groq", JSON.stringify(groqArr));

  const pplxArr = [];
  for (let i = 0; i < 400; i++) {
    const id = `pplx-bench-model-${String(i).padStart(4, "0")}`;
    pplxArr.push({ id, name: `Perplexity Model ${i}`, kind: i % 10 === 0 ? "search" : "llm" });
    metadataIds.push(`perplexity/${id}`);
  }
  insKv.run("syncedModels", "perplexity", JSON.stringify(pplxArr));

  // 6,500 modelMetadata rows (~1.1KB each to mirror Supabase production table size)
  const sampleCapabilities = {
    toolCalling: true,
    streaming: true,
    vision: true,
    reasoning: false,
    jsonMode: true,
    structuredOutput: true,
    inputModalities: ["text", "image"],
    outputModalities: ["text"],
    contextWindow: 128000,
    maxOutputTokens: 16384,
  };
  for (let i = 0; i < 6500; i++) {
    const id = metadataIds[i] || `extra/model-${i}`;
    insKv.run(
      "modelMetadata",
      id,
      JSON.stringify({
        id,
        name: `Metadata ${id}`,
        description: "Benchmark model metadata entry simulating realistic production capability & pricing payload size for egress measurement.",
        capabilities: sampleCapabilities,
        pricing: { prompt: "0.0000025", completion: "0.000010", currency: "USD" },
        sources: { openrouter: { fetchedAt: now }, modelsDev: { fetchedAt: now } },
        updatedAt: now,
      })
    );
  }

  // 120 customModels (both alias|id|kind and alias/id formats)
  for (let i = 0; i < 120; i++) {
    const alias = objectAliases[i % objectAliases.length];
    const kind = i % 6 === 0 ? "image" : "llm";
    if (i % 2 === 0) {
      const id = `custom-model-${i}`;
      insKv.run(
        "customModels",
        `${alias}|${id}|${kind}`,
        JSON.stringify({ id, name: `Custom Model ${i}`, kind, providerAlias: alias, source: "manual" })
      );
    } else {
      const id = `custom-slash-${i}`;
      insKv.run(
        "customModels",
        `${alias}/${id}`,
        JSON.stringify({ id: `${alias}/${id}`, name: `Custom Slash ${i}`, kind })
      );
    }
  }

  // 150 disabledModels
  for (let i = 0; i < 150; i++) {
    const alias = objectAliases[i % objectAliases.length];
    const mid = `bench-llm-model-${String(i + 200).padStart(4, "0")}`;
    insKv.run("disabledModels", `${alias}/${mid}`, JSON.stringify(true));
  }

  // 40 modelBlocks
  for (let i = 0; i < 40; i++) {
    const alias = objectAliases[i % objectAliases.length];
    const mid = `bench-llm-model-${String(i + 400).padStart(4, "0")}`;
    insKv.run("modelBlocks", `${alias}/${mid}`, JSON.stringify({ reason: "blocked-by-bench", blockedAt: now }));
  }

  // 60 modelAliases
  for (let i = 0; i < 60; i++) {
    insKv.run(`modelAliases`, `alias-${i}`, JSON.stringify(`openai/bench-llm-model-${String(i + 50).padStart(4, "0")}`));
  }

  // 1,800 modelTestResults + 25 modelLock cooldowns
  for (let i = 0; i < 1800; i++) {
    const full = metadataIds[i] || `openai/gpt-4o`;
    insKv.run(
      "modelTestResults",
      `${full}::llm`,
      JSON.stringify({
        kind: "llm",
        status: i % 19 === 0 ? "unavailable" : i % 13 === 0 ? "failed" : "passed",
        latencyMs: 120 + (i % 400),
        statusCode: i % 19 === 0 ? 429 : 200,
        testedAt: now,
      })
    );
  }
  // Clean up duplicate dummy loop — attach modelLock_ directly on providerConnections rows too
  const updConnLock = db.prepare("UPDATE providerConnections SET data = ? WHERE id = ?");
  for (let i = 0; i < 10; i++) {
    const cid = `conn-bench-${String(i).padStart(2, "0")}`;
    const row = db.prepare("SELECT data FROM providerConnections WHERE id = ?").get(cid);
    if (row) {
      const parsed = JSON.parse(row.data);
      parsed[`modelLock_bench-llm-model-${String(i + 30).padStart(4, "0")}`] = futureIso;
      parsed.modelLock_gpt_4o = i === 0 ? futureIso : undefined;
      if (i === 0) parsed["modelLock_gpt-4o"] = futureIso;
      updConnLock.run(JSON.stringify(parsed), cid);
    }
  }

  db.exec("COMMIT");
  const stats = {
    sqliteBytes: fs.statSync(dbPath).size,
    syncedObjectRows: syncedObjectCount,
    syncedArrayModels: groqArr.length + pplxArr.length,
    totalSyncedSeeded: syncedObjectCount + groqArr.length + pplxArr.length,
    metadataRows: 6500,
    customModelRows: 120,
    disabledRows: 150,
    blockedRows: 40,
    aliasRows: 60,
    testResultRows: 1800,
    connections: 40,
    customNodes: 5,
    combos: 15,
    sampleMetadataIds: metadataIds.slice(0, 100),
  };
  db.close();
  return stats;
}

async function waitForHealth(baseUrl, getErr) {
  for (let i = 0; i < 120; i++) {
    try {
      const r = await fetch(`${baseUrl}/api/health`);
      if (r.ok) return;
    } catch {
      // retry
    }
    await sleep(100);
  }
  const errDetail = getErr ? getErr() : "";
  throw new Error(`Timed out waiting for ${baseUrl}/api/health. stderr: ${errDetail}`);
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

async function measureEndpoint(name, url, opts, total, concurrency) {
  const latencies = [];
  const statuses = {};
  let totalBytes = 0;
  let errors = 0;
  let sampleParsed = null;

  // 1 cold measurement
  const c0 = performance.now();
  const coldRes = await fetch(url, opts);
  const coldBuf = Buffer.from(await coldRes.arrayBuffer());
  const coldMs = Number((performance.now() - c0).toFixed(2));
  try {
    sampleParsed = JSON.parse(coldBuf.toString("utf8"));
  } catch {
    sampleParsed = null;
  }

  // pooled measurements
  let next = 0;
  const startAll = performance.now();
  async function worker() {
    while (true) {
      const idx = next++;
      if (idx >= total) return;
      const t0 = performance.now();
      try {
        const res = await fetch(url, opts);
        const buf = Buffer.from(await res.arrayBuffer());
        latencies.push(performance.now() - t0);
        statuses[res.status] = (statuses[res.status] || 0) + 1;
        totalBytes += buf.length;
        if (!res.ok) errors++;
      } catch {
        errors++;
      }
    }
  }

  await Promise.all(Array.from({ length: concurrency }, worker));
  const elapsedSec = Math.max(0.0001, (performance.now() - startAll) / 1000);
  latencies.sort((a, b) => a - b);

  return {
    name,
    coldMs,
    coldStatus: coldRes.status,
    coldBytes: coldBuf.length,
    totalRequests: total,
    concurrency,
    errors,
    statuses,
    rps: Number(((total - errors) / elapsedSec).toFixed(1)),
    avgBytes: Math.round(totalBytes / Math.max(1, total)),
    totalResponseMiB: Number((totalBytes / (1024 * 1024)).toFixed(3)),
    p50Ms: percentile(latencies, 50),
    p95Ms: percentile(latencies, 95),
    p99Ms: percentile(latencies, 99),
    _sample: sampleParsed,
  };
}

function summarizePayloadCorrectness(samples) {
  const bootstrap = samples.bootstrap;
  const providers = samples.providers;
  const nodes = samples.nodes;
  const synced = samples.synced;
  const disabled = samples.disabled;
  const custom = samples.custom;
  const compat = samples.compatibility;
  const avail = samples.availability;
  const metadata = samples.metadata;
  const v1 = samples.v1Models;
  const v1Img = samples.v1ModelsImage;
  const v1beta = samples.v1BetaModels;

  // Check secret leak across public responses
  const jsonDump = JSON.stringify({
    bootstrap,
    providers,
    nodes,
    synced_sample: Array.isArray(synced?.models) ? synced.models.slice(0, 5) : synced,
    compat,
  });
  const leakedSecret =
    jsonDump.includes("sk-secret-do-not-leak") ||
    jsonDump.includes("tok-secret-access") ||
    jsonDump.includes("tok-secret-refresh") ||
    jsonDump.includes("client-secret-hidden");

  return {
    leakedSecret,
    providersCount: Array.isArray(providers?.connections) ? providers.connections.length : null,
    nodesCount: Array.isArray(nodes?.nodes) ? nodes.nodes.length : null,
    bootstrapKeys: bootstrap && typeof bootstrap === "object" ? Object.keys(bootstrap) : null,
    bootstrapSyncedCount: Array.isArray(bootstrap?.syncedModels) ? bootstrap.syncedModels.length : null,
    bootstrapCapabilitiesCount: bootstrap?.capabilities ? Object.keys(bootstrap.capabilities).length : null,
    syncedContractHasModelsArray: Array.isArray(synced?.models),
    syncedModelsCount: Array.isArray(synced?.models) ? synced.models.length : null,
    disabledContractHasIds: Array.isArray(disabled?.ids),
    disabledIdsCount: Array.isArray(disabled?.ids) ? disabled.ids.length : null,
    customContractHasModelsArray: Array.isArray(custom?.models),
    customModelsCount: Array.isArray(custom?.models) ? custom.models.length : null,
    metadataReturnedCount: metadata?.metadata ? Object.keys(metadata.metadata).length : null,
    compatibilityHasReadiness: Boolean(compat?.readiness),
    compatibilityHasMaskedConnections: Array.isArray(compat?.connections) && compat.connections.every((c) => !c.apiKey && (c.maskedKey === null || typeof c.maskedKey === "string")),
    availabilityHasModelsArray: Array.isArray(avail?.models),
    availabilityUnavailableCount: typeof avail?.unavailableCount === "number" ? avail.unavailableCount : null,
    v1ModelsCount: Array.isArray(v1?.data) ? v1.data.length : null,
    v1DuplicateGpt4oCount: Array.isArray(v1?.data)
      ? v1.data.filter((m) => String(m.id || "").endsWith("/gpt-4o")).length
      : null,
    v1ImageModelsCount: Array.isArray(v1Img?.data) ? v1Img.data.length : null,
    v1BetaModelsCount: Array.isArray(v1beta?.models) ? v1beta.models.length : null,
  };
}

async function main() {
  const args = parseArgs(process.argv);
  if (!fs.existsSync(RUST_BIN)) {
    throw new Error(`Rust binary not found at ${RUST_BIN}`);
  }
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "ur-load-bench-"));
  const seedStats = seedHeavySqliteDb(tmpDir);
  const baseUrl = `http://127.0.0.1:${args.port}`;
  const child = spawn(RUST_BIN, [], {
    cwd: ROOT,
    env: {
      ...process.env,
      PORT: String(args.port),
      DATABASE_URL: " ",
      DATA_DIR: tmpDir,
      INITIAL_PASSWORD: TEST_PW,
      FRONTEND_DIST,
      NODE_ENV: "production",
      ALLOW_PRIVATE_UPSTREAMS: "true",
      REQUIRE_API_KEY: "false",
      ENABLE_BENCHMARK_METRICS: "true",
    },
    stdio: ["ignore", "pipe", "pipe"],
  });

  let logTail = "";
  child.stdout.on("data", (d) => {
    logTail = (logTail + d.toString()).slice(-3000);
  });
  child.stderr.on("data", (d) => {
    logTail = (logTail + d.toString()).slice(-3000);
  });

  try {
    await waitForHealth(baseUrl, () => logTail);
    const login = await fetch(`${baseUrl}/api/auth/login`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ password: TEST_PW }),
    });
    if (!login.ok) {
      throw new Error(`Login failed HTTP ${login.status}`);
    }
    const cookie = (login.headers.getSetCookie?.() || [])
      .find((c) => c.startsWith("9r_session="))
      ?.split(";")[0];
    if (!cookie) throw new Error("Missing session cookie from /api/auth/login");

    const hdrs = { cookie };
    const rssStart = getProcessMetrics(child.pid);

    // Optional DB metrics baseline snapshot (AFTER binary supports /api/diagnostics/metrics when ENABLE_BENCHMARK_METRICS=true)
    let metricsBefore = null;
    try {
      const mr = await fetch(`${baseUrl}/api/diagnostics/metrics`, { headers: hdrs });
      if (mr.ok) metricsBefore = await mr.json();
    } catch {
      // BEFORE binary does not expose this endpoint
    }

    const mult = args.quick ? 0.4 : 1;
    const n = (v) => Math.max(5, Math.round(v * mult));
    const metaIdsParam = encodeURIComponent(seedStats.sampleMetadataIds.slice(0, 100).join(","));

    const tests = [
      ["bootstrap", `${baseUrl}/api/models/bootstrap`, n(30), 10],
      ["providers", `${baseUrl}/api/providers`, n(100), 15],
      ["providersHealth", `${baseUrl}/api/providers/health`, n(80), 15],
      ["nodes", `${baseUrl}/api/provider-nodes`, n(100), 15],
      ["metadata", `${baseUrl}/api/models/metadata?ids=${metaIdsParam}`, n(100), 15],
      ["synced", `${baseUrl}/api/models/synced`, n(40), 10],
      ["disabled", `${baseUrl}/api/models/disabled?providerAlias=openai`, n(100), 15],
      ["custom", `${baseUrl}/api/models/custom`, n(100), 15],
      ["compatibility", `${baseUrl}/api/models/compatibility?fullModel=${encodeURIComponent("openai/gpt-4o")}`, n(50), 10],
      ["availability", `${baseUrl}/api/models/availability`, n(100), 15],
      ["v1Models", `${baseUrl}/v1/models`, n(60), 12],
      ["v1ModelsImage", `${baseUrl}/v1/models/image`, n(60), 12],
      ["v1BetaModels", `${baseUrl}/v1beta/models`, n(60), 12],
      ["combos", `${baseUrl}/api/combos`, n(100), 15],
    ];

    const results = {};
    const samples = {};
    const suiteStart = performance.now();
    for (const [key, url, count, conc] of tests) {
      const m = await measureEndpoint(key, url, { headers: hdrs }, count, conc);
      samples[key] = m._sample;
      delete m._sample;
      results[key] = m;
    }
    const suiteElapsedMs = Number((performance.now() - suiteStart).toFixed(1));

    const rssEnd = getProcessMetrics(child.pid);
    let metricsAfter = null;
    try {
      const mr = await fetch(`${baseUrl}/api/diagnostics/metrics`, { headers: hdrs });
      if (mr.ok) metricsAfter = await mr.json();
    } catch {
      // ignore
    }

    const totalHttpBytes = Object.values(results).reduce(
      (acc, r) => acc + Math.round(r.totalResponseMiB * 1024 * 1024),
      0
    );
    const totalHttpReqs = Object.values(results).reduce((acc, r) => acc + r.totalRequests, 0);

    const report = {
      measuredAt: new Date().toISOString(),
      binary: RUST_BIN,
      seedStats: { ...seedStats, sampleMetadataIds: undefined },
      rssStart,
      rssEnd,
      suiteElapsedMs,
      totalHttpReqs,
      totalHttpMiB: Number((totalHttpBytes / (1024 * 1024)).toFixed(3)),
      correctness: summarizePayloadCorrectness(samples),
      endpoints: results,
      dbAndCacheMetrics: metricsAfter ? { before: metricsBefore, after: metricsAfter } : null,
      stderrTail: logTail.trim() || null,
    };

    const jsonOut = JSON.stringify(report, null, 2);
    if (args.out) {
      fs.writeFileSync(args.out, jsonOut);
    }
    console.log(jsonOut);
  } finally {
    await stopProc(child);
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
