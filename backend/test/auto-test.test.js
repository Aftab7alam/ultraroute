// Automated tests: auto-test schedule math and settings sanitation.
// Run: npm test   (node --test; pure helpers only, no network or database)
import { describe, it } from "node:test";
import assert from "node:assert/strict";

import {
  DEFAULT_AUTO_TEST_SETTINGS,
  computeNextRunAt,
  createAutoTestSettingsUpdater,
  sanitizeAutoTestSettings,
} from "../src/lib/models/autoTest.js";

const HOUR = 60 * 60 * 1000;

function localDate(hour, minute = 0) {
  // Month is 0-based; the day is irrelevant to the schedule math as long as the
  // clock time is what the test intends.
  return new Date(2026, 11, 11, hour, minute, 0, 0);
}

describe("computeNextRunAt", () => {
  it("schedules later the same day when the time is still ahead", () => {
    const from = localDate(12, 0);
    const next = computeNextRunAt("13:30", null, from);
    assert.ok(next, "expected an ISO timestamp");
    const delta = Date.parse(next) - from.getTime();
    assert.ok(delta > 0, "next run must be in the future");
    assert.ok(delta <= 24 * HOUR, "next run must be within a day");
    assert.equal(delta, 90 * 60 * 1000, "12:00 → 13:30 is 90 minutes");
  });

  it("rolls over to tomorrow once the time has passed", () => {
    const from = localDate(14, 0);
    const next = computeNextRunAt("13:30", null, from);
    assert.ok(next, "expected an ISO timestamp");
    const delta = Date.parse(next) - from.getTime();
    assert.ok(delta > 22 * HOUR && delta <= 24 * HOUR, `unexpected delta ${delta}`);
    const at = new Date(next);
    assert.equal(at.getDate(), 12, "should be the next calendar day");
    assert.equal(at.getHours(), 13);
    assert.equal(at.getMinutes(), 30);
  });

  it("returns null for an invalid time", () => {
    assert.equal(computeNextRunAt("25:00", null, localDate(12)), null);
    assert.equal(computeNextRunAt("abc", null, localDate(12)), null);
    assert.equal(computeNextRunAt("", null, localDate(12)), null);
  });
});

describe("sanitizeAutoTestSettings", () => {
  it("falls back to the documented defaults", () => {
    const settings = sanitizeAutoTestSettings(undefined);
    assert.equal(settings.enabled, false);
    assert.equal(settings.runAt, "13:30");
    assert.equal(settings.concurrency, 6);
    assert.equal(settings.disableFailed, true);
    assert.equal(settings.testDisabled, false);
    assert.equal(settings.disableAfterFailures, 2);
    assert.equal(settings.maxRunMinutes, 360);
    assert.equal(settings.freeOnlyMedia, true);
    assert.equal(settings.onlyFree, false);
    assert.equal(settings.scope, "all");
    assert.deepEqual(settings.selectedProviders, []);
    assert.equal(settings.nextRunAt, null);
    assert.equal(settings.lastRun, null);
    assert.deepEqual(settings.failureStreaks, {});
  });

  it("keeps the persisted settings shape unchanged", () => {
    assert.deepEqual(
      Object.keys(sanitizeAutoTestSettings({})).sort(),
      Object.keys(DEFAULT_AUTO_TEST_SETTINGS).sort(),
    );
  });

  it("clamps numbers into their supported ranges", () => {
    const high = sanitizeAutoTestSettings({
      concurrency: 99,
      disableAfterFailures: 50,
      maxRunMinutes: 5000,
    });
    assert.equal(high.concurrency, 10);
    assert.equal(high.disableAfterFailures, 10);
    assert.equal(high.maxRunMinutes, 720);

    const low = sanitizeAutoTestSettings({
      concurrency: 0,
      disableAfterFailures: 0,
      maxRunMinutes: 1,
    });
    assert.equal(low.concurrency, 1);
    assert.equal(low.disableAfterFailures, 1);
    assert.equal(low.maxRunMinutes, 5);

    const nonsense = sanitizeAutoTestSettings({ concurrency: "many" });
    assert.equal(nonsense.concurrency, DEFAULT_AUTO_TEST_SETTINGS.concurrency);
  });

  it("normalises scope, runAt and timezone", () => {
    assert.equal(sanitizeAutoTestSettings({ scope: "weird" }).scope, "all");
    assert.equal(sanitizeAutoTestSettings({ scope: "selected" }).scope, "selected");
    assert.equal(sanitizeAutoTestSettings({ runAt: "25:00" }).runAt, "13:30");
    assert.equal(sanitizeAutoTestSettings({ timezone: "Mars/Olympus" }).timezone, null);
    assert.equal(sanitizeAutoTestSettings({ timezone: "Asia/Kolkata" }).timezone, "Asia/Kolkata");
  });

  it("sanitises failure streaks", () => {
    const settings = sanitizeAutoTestSettings({
      failureStreaks: {
        "openai/gpt-4o": 3,
        "zero/streak": 0,
        "negative/streak": -2,
        "numeric/string": "7",
        "huge/streak": 5000,
        "not/a/number": "nope",
      },
    });
    assert.deepEqual(settings.failureStreaks, {
      "openai/gpt-4o": 3,
      "numeric/string": 7,
      // Streaks above the ceiling are clamped, not discarded.
      "huge/streak": 1000,
    });

    assert.deepEqual(sanitizeAutoTestSettings({ failureStreaks: [1, 2] }).failureStreaks, {});
    assert.deepEqual(sanitizeAutoTestSettings({ failureStreaks: "nope" }).failureStreaks, {});
  });
});

describe("createAutoTestSettingsUpdater", () => {
  function memoryStore(initial) {
    let stored = initial;
    return {
      read: async () => stored,
      write: async (patch) => { stored = { ...(stored || {}), ...patch.autoTest }; },
      peek: () => stored,
    };
  }

  it("disabling auto test clears the scheduled time", async () => {
    const store = memoryStore({ enabled: true, nextRunAt: new Date(Date.now() + HOUR).toISOString() });
    const update = createAutoTestSettingsUpdater(store);
    const settings = await update({ enabled: false });
    assert.equal(settings.enabled, false);
    assert.equal(settings.nextRunAt, null);
    assert.equal(store.peek().nextRunAt, null, "the cleared value must be persisted");
  });

  it("enabling auto test schedules the next run", async () => {
    const store = memoryStore({ enabled: false });
    const update = createAutoTestSettingsUpdater(store);
    const settings = await update({ enabled: true });
    assert.equal(settings.enabled, true);
    assert.ok(settings.nextRunAt, "expected a scheduled time");
    assert.ok(Date.parse(settings.nextRunAt) > Date.now() - HOUR);
    assert.equal(store.peek().enabled, true);
  });

  it("changing the run time reschedules an enabled job", async () => {
    const store = memoryStore({ enabled: true, runAt: "13:30" });
    const update = createAutoTestSettingsUpdater(store);
    const settings = await update({ runAt: "18:45" });
    assert.equal(settings.runAt, "18:45");
    const at = new Date(settings.nextRunAt);
    assert.equal(at.getHours(), 18);
    assert.equal(at.getMinutes(), 45);
  });

  it("keeps an existing schedule when the patch is unrelated", async () => {
    const scheduled = new Date(Date.now() + 3 * HOUR).toISOString();
    const store = memoryStore({ enabled: true, nextRunAt: scheduled });
    const update = createAutoTestSettingsUpdater(store);
    const settings = await update({ concurrency: 4 });
    assert.equal(settings.concurrency, 4);
    assert.equal(settings.nextRunAt, scheduled);
  });
});
