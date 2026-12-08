// Isolated regression coverage for the batch-test state machine.
//
// Runs against a throwaway DATA_DIR with DATABASE_URL removed and injects a
// fake pingFn, so no provider is contacted and nothing is written to the
// configured (remote) database by `npm test`.
import { after, describe, it } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), "9r-batch-state-"));
process.env.DATA_DIR = dataDir;
delete process.env.DATABASE_URL;

const {
  createTestJob, getActiveTestJob, jobSnapshot,
  pauseTestJob, resumeTestJob, cancelTestJob,
} = await import("../src/lib/models/testBatch.js");
const { makeKv } = await import("../src/lib/db/helpers/kvStore.js");

const activeJobStore = makeKv("modelTestBatch");
const resultStore = makeKv("modelTestBatchResults");

// better-sqlite3's adapter closes the database on process "beforeExit". The
// test event loop can drain between awaits (most timers here are unref'd), so
// hold a ref'd handle for the lifetime of the suite.
const keepAlive = setInterval(() => {}, 60_000);

after(() => {
  clearInterval(keepAlive);
  try {
    fs.rmSync(dataDir, { recursive: true, force: true });
  } catch {
    // SQLite may still hold the file on Windows; the OS cleans the temp dir.
  }
});

function deferred() {
  let resolve;
  const promise = new Promise((r) => { resolve = r; });
  return { promise, resolve };
}

function waitFor(predicate, label, timeoutMs = 5000) {
  return new Promise((resolve, reject) => {
    const startedAt = Date.now();
    const timer = setInterval(() => {
      try {
        if (predicate()) {
          clearInterval(timer);
          resolve();
        } else if (Date.now() - startedAt > timeoutMs) {
          clearInterval(timer);
          reject(new Error(`timed out waiting for ${label}`));
        }
      } catch (error) {
        clearInterval(timer);
        reject(error);
      }
    }, 10);
    timer.unref?.();
  });
}

function onceDone(job) {
  return new Promise((resolve) => job.emitter.once("done", resolve));
}

describe("model test batch state machine", () => {
  it("restores a paused checkpoint without re-testing finished models", async () => {
    const id = "restored-paused-job";
    const entries = [{ model: "prov/a", kind: "llm" }, { model: "prov/b", kind: "llm" }];
    const testedAt = new Date().toISOString();
    const passed = (model) => ({
      modelId: model, kind: "llm", status: "passed", latencyMs: 1,
      statusCode: 200, errorCode: null, errorMessage: null, testedAt,
    });

    await activeJobStore.set("activeJob", {
      id, status: "paused", concurrency: 1, timeoutMs: 5000, entries,
      createdAt: testedAt, startedAt: Date.now() - 1000, finishedAt: null,
      paused: true, stopping: false, report: null,
    });
    await resultStore.set(`${id}:prov/a`, passed("prov/a"));
    await resultStore.set(`${id}:prov/b`, passed("prov/b"));

    const job = await getActiveTestJob();
    assert.ok(job, "the paused checkpoint should be restored as the active job");
    assert.equal(job.id, id);
    assert.equal(job.status, "paused");

    const done = onceDone(job);
    cancelTestJob(job.id);
    const snapshot = await done;
    assert.equal(snapshot.status, "cancelled");
    assert.equal(snapshot.summary.total, 2);
    assert.equal(snapshot.summary.passed, 2);
    assert.equal(snapshot.summary.cancelled, 0);
  });

  it("pauses after the active model settles, resumes, then cancels", async () => {
    const gates = new Map();
    const persisted = [];
    const pingFn = (model) => {
      const gate = deferred();
      gates.set(model, gate);
      return gate.promise;
    };

    const job = await createTestJob({
      models: ["prov/a", "prov/b", "prov/c"],
      concurrency: 1,
      timeoutMs: 5000,
      pingFn,
      persistFn: async (model, record) => { persisted.push([model, record.status]); },
    });

    await waitFor(() => gates.has("prov/a"), "first model to start");
    assert.equal(jobSnapshot(job).current, "prov/a");

    // A second job cannot start while this one is active.
    await assert.rejects(
      () => createTestJob({ models: ["prov/z"], pingFn, persistFn: async () => {} }),
      (error) => error.statusCode === 409,
    );

    pauseTestJob(job.id);
    assert.equal(job.status, "pausing");
    gates.get("prov/a").resolve({ ok: true, latencyMs: 5, status: 200 });
    await waitFor(() => job.status === "paused", "job to pause");
    assert.equal(gates.has("prov/b"), false, "no model starts while paused");
    assert.equal(pauseTestJob(job.id), job, "pausing a paused job is a no-op");

    resumeTestJob(job.id);
    await waitFor(() => gates.has("prov/b"), "second model after resume");

    const done = onceDone(job);
    cancelTestJob(job.id);
    assert.equal(job.status, "stopping");
    gates.get("prov/b").resolve({ ok: true, latencyMs: 5, status: 200 });

    const snapshot = await done;
    assert.equal(snapshot.status, "cancelled");
    assert.equal(snapshot.summary.total, 3);
    assert.equal(snapshot.summary.passed, 2);
    assert.equal(snapshot.summary.cancelled, 1);
    assert.deepEqual(
      snapshot.results.map((result) => result.status).sort(),
      ["cancelled", "passed", "passed"],
    );
    assert.equal(snapshot.recentResults.length, 2);
    assert.deepEqual(persisted, [["prov/a", "passed"], ["prov/b", "passed"]]);
    assert.ok(snapshot.report, "terminal snapshot carries the report");
    assert.deepEqual(snapshot.report.timeoutModels, []);

    // Terminal jobs are no longer controllable.
    assert.equal(pauseTestJob(job.id), null);
    assert.equal(resumeTestJob(job.id), null);
    assert.equal(cancelTestJob(job.id), null);
  });

  it("keeps a result terminal when persisting it fails", async () => {
    const gate = deferred();
    const job = await createTestJob({
      models: ["prov/x"],
      concurrency: 1,
      pingFn: () => gate.promise,
      persistFn: async () => { throw new Error("persist failed"); },
    });

    const done = onceDone(job);
    gate.resolve({ ok: true, latencyMs: 1, status: 200 });
    const snapshot = await done;

    assert.equal(snapshot.status, "done");
    assert.equal(snapshot.summary.passed, 1);
    assert.equal(snapshot.summary.failed, 0);
  });
});
