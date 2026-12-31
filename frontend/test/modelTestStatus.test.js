import test from "node:test";
import assert from "node:assert/strict";
import {
  classifyModelTestState,
  isConfirmedModelFailure,
  isInconclusiveRecord,
  isAuthQuotaRecord,
  containsPaidLiveProbes,
  formatBatchScopeLabel,
} from "../src/shared/utils/modelTestStatus.js";

test("classifyModelTestState covers all 6 accessible semantic states without spinning when idle", () => {
  const passed = classifyModelTestState({ status: "passed" });
  assert.equal(passed.semanticState, "passed");
  assert.equal(passed.icon, "check_circle");
  assert.equal(passed.isSpinning, false);
  assert.match(passed.textClass, /green/);

  const confirmed = classifyModelTestState({ status: "deprecated", errorCode: "model_not_found" });
  assert.equal(confirmed.semanticState, "confirmed_failed");
  assert.equal(confirmed.icon, "cancel");
  assert.equal(confirmed.isConfirmedFailure, true);
  assert.equal(confirmed.isSpinning, false);
  assert.match(confirmed.textClass, /red/);

  const auth = classifyModelTestState({ status: "failed", errorCode: "auth", statusCode: 401 });
  assert.equal(auth.semanticState, "auth_quota");
  assert.equal(auth.icon, "warning");
  assert.equal(auth.isAuthQuota, true);
  assert.equal(auth.isConfirmedFailure, false);
  assert.equal(auth.isSpinning, false);
  assert.match(auth.textClass, /amber/);

  const billing = classifyModelTestState({ status: "failed", errorCode: "billing", statusCode: 402 });
  assert.equal(billing.semanticState, "auth_quota");
  assert.equal(billing.label, "Billing / Quota");
  assert.equal(billing.isConfirmedFailure, false);

  const rateLimited = classifyModelTestState({ status: "failed", errorCode: "rate_limited", statusCode: 429 });
  assert.equal(rateLimited.semanticState, "auth_quota");
  assert.equal(rateLimited.label, "Rate limited");
  assert.equal(rateLimited.isConfirmedFailure, false);

  const timeout = classifyModelTestState({ status: "timeout", errorCode: "timeout", inconclusive: true });
  assert.equal(timeout.semanticState, "inconclusive");
  assert.equal(timeout.icon, "schedule");
  assert.equal(timeout.isInconclusive, true);
  assert.equal(timeout.isConfirmedFailure, false);
  assert.equal(timeout.isSpinning, false);
  assert.doesNotMatch(timeout.textClass, /red/);
  assert.match(timeout.textClass, /indigo/);

  const serverErr = classifyModelTestState({ status: "failed", errorCode: "upstream_error", statusCode: 503 });
  assert.equal(serverErr.semanticState, "inconclusive");
  assert.equal(serverErr.isInconclusive, true);
  assert.equal(serverErr.isConfirmedFailure, false);
  assert.doesNotMatch(serverErr.textClass, /red/);

  const untested = classifyModelTestState(null);
  assert.equal(untested.semanticState, "untested");
  assert.equal(untested.icon, "schedule");
  assert.equal(untested.isSpinning, false);

  const disabled = classifyModelTestState(null, { isDisabled: true });
  assert.equal(disabled.semanticState, "untested");
  assert.equal(disabled.label, "Disabled");
  assert.equal(disabled.icon, "block");
  assert.equal(disabled.isSpinning, false);

  const testing = classifyModelTestState({ status: "failed" }, { isTesting: true });
  assert.equal(testing.semanticState, "testing");
  assert.equal(testing.icon, "progress_activity");
  assert.equal(testing.isSpinning, true);
  assert.match(testing.textClass, /blue/);
});

test("isConfirmedModelFailure excludes inconclusive, timeout, auth, billing, rate limit, and 5xx", () => {
  const rejected = [
    null,
    { status: "passed" },
    { status: "timeout", errorCode: "timeout", inconclusive: true },
    { status: "failed", errorCode: "network_error", inconclusive: true },
    { status: "failed", errorCode: "auth", statusCode: 401 },
    { status: "failed", errorCode: "billing", statusCode: 402 },
    { status: "failed", errorCode: "rate_limited", statusCode: 429 },
    { status: "not_applicable", errorCode: "probe_mismatch" },
    { status: "failed", errorCode: "upstream_error", statusCode: 502 },
    { status: "failed", inconclusive: true },
    { status: "failed", errorCode: "cancelled" },
    { status: "not_configured", errorCode: "not_configured" },
  ];
  for (const r of rejected) {
    assert.equal(isConfirmedModelFailure(r), false, `Expected rejected for ${JSON.stringify(r)}`);
  }

  assert.equal(isConfirmedModelFailure({ status: "deprecated", errorCode: "deprecated", inconclusive: false }), true);
  assert.equal(isConfirmedModelFailure({ status: "failed", errorCode: "model_not_found", statusCode: 404 }), true);
  assert.equal(isConfirmedModelFailure({ status: "failed", errorCode: "invalid_response", inconclusive: false }), true);
});

test("isAuthQuotaRecord and isInconclusiveRecord classify diagnosis/statusCode records", () => {
  assert.equal(isAuthQuotaRecord({ diagnosis: { type: "auth", code: 401 } }), true);
  assert.equal(isInconclusiveRecord({ diagnosis: { type: "auth", code: 401 }, inconclusive: true }), false);
  assert.equal(isInconclusiveRecord({ diagnosis: { type: "network_error" } }), true);
  assert.equal(isInconclusiveRecord({ statusCode: 500 }), true);
});

test("containsPaidLiveProbes detects paid and paid media models", () => {
  const freeOnly = containsPaidLiveProbes([
    { id: "a", fullModel: "groq/llama", isFree: true, kind: "llm" },
  ]);
  assert.equal(freeOnly.hasPaid, false);
  assert.equal(freeOnly.paidCount, 0);
  assert.equal(freeOnly.paidMediaCount, 0);

  const mixed = containsPaidLiveProbes([
    { id: "a", fullModel: "groq/llama", isFree: true, kind: "llm" },
    { id: "b", fullModel: "openai/gpt-4o", isFree: false, kind: "llm" },
    { id: "c", fullModel: "fal/flux", isFree: false, kind: "image" },
  ]);
  assert.equal(mixed.hasPaid, true);
  assert.equal(mixed.paidCount, 2);
  assert.equal(mixed.paidMediaCount, 1);
  assert.deepEqual(mixed.sampleModels, ["openai/gpt-4o", "fal/flux"]);
});

test("formatBatchScopeLabel matches batch scopes", () => {
  assert.equal(formatBatchScopeLabel("free", 12), "Scope: Free only (12)");
  assert.equal(formatBatchScopeLabel("paid", 3), "Scope: Paid only (3)");
  assert.equal(formatBatchScopeLabel("all", 20, true), "Scope: Filtered selection (20)");
  assert.equal(formatBatchScopeLabel("all", 20, false), "Scope: All listed (20)");
});
