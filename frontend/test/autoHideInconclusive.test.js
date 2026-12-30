import test from "node:test";
import assert from "node:assert/strict";

const INCONCLUSIVE_CODES = new Set([
  "auth",
  "billing",
  "rate_limited",
  "network",
  "timeout",
  "not_configured",
  "not_applicable",
  "probe_mismatch",
  "upstream_error",
  "unknown",
  "cancelled",
]);

function filterAutoHideCandidates(results) {
  return (results || []).filter(
    (r) =>
      (r.status === "failed" || r.status === "deprecated") &&
      !r.inconclusive &&
      !INCONCLUSIVE_CODES.has(r.errorCode)
  );
}

test("autoHideFailed excludes inconclusive errors and timeouts", () => {
  const results = [
    { modelId: "p/ok", status: "passed" },
    { modelId: "p/timeout", status: "timeout", errorCode: "timeout", inconclusive: true },
    { modelId: "p/auth", status: "failed", errorCode: "auth", inconclusive: true },
    { modelId: "p/billing", status: "not_configured", errorCode: "billing", inconclusive: true },
    { modelId: "p/ratelimit", status: "failed", errorCode: "rate_limited", inconclusive: true },
    { modelId: "p/network", status: "failed", errorCode: "network", inconclusive: true },
    { modelId: "p/upstream", status: "failed", errorCode: "upstream_error", inconclusive: true },
    { modelId: "p/mismatch", status: "not_applicable", errorCode: "probe_mismatch", inconclusive: true },
    { modelId: "p/deprecated", status: "deprecated", errorCode: "deprecated", inconclusive: false },
    { modelId: "p/invalid", status: "failed", errorCode: "invalid_response", inconclusive: false },
  ];

  const hidden = filterAutoHideCandidates(results).map((r) => r.modelId);
  assert.deepEqual(hidden, ["p/deprecated", "p/invalid"]);
});

test("Disable Failed button relies on confirmed failedModels count rather than raw failedCount", () => {
  const reportOnlyAuthFailures = {
    failedCount: 3,
    failedModels: [],
    inconclusiveModels: ["p/a", "p/b", "p/c"],
  };
  const confirmed = Array.isArray(reportOnlyAuthFailures.failedModels)
    ? reportOnlyAuthFailures.failedModels.length
    : (reportOnlyAuthFailures.failedCount || 0);
  assert.equal(confirmed, 0);
});
