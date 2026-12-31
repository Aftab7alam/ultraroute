// Shared classification and accessibility descriptors for model & provider test results.
//
// Enforces 6 distinct semantic states (never relying on color alone):
//   1. passed           (green,  check_circle)
//   2. confirmed_failed (red,    cancel)
//   3. auth_quota       (amber,  warning)
//   4. inconclusive     (indigo, help / schedule — NEVER red)
//   5. untested         (grey,   schedule / link_off / block)
//   6. testing          (blue,   progress_activity with motion-safe:animate-spin ONLY while active)

export const INCONCLUSIVE_ERROR_CODES = new Set([
  "timeout",
  "network",
  "network_error",
  "upstream_error",
  "probe_mismatch",
  "unknown",
  "cancelled",
  "config_error",
  "not_configured",
  "not_applicable",
]);

export const AUTH_QUOTA_ERROR_CODES = new Set([
  "auth",
  "auth_error",
  "billing",
  "billing_quota",
  "rate_limited",
  "rate_limit",
]);

const PAID_MEDIA_KINDS = new Set(["image", "video", "tts", "stt"]);

function normalizeErrorCode(detail) {
  if (!detail || typeof detail !== "object") return "";
  return String(
    detail.errorCode ||
      detail.diagnosis?.type ||
      detail.type ||
      ""
  )
    .trim()
    .toLowerCase();
}

function normalizeStatus(detailOrStatus) {
  if (typeof detailOrStatus === "string") return detailOrStatus.trim().toLowerCase();
  if (!detailOrStatus || typeof detailOrStatus !== "object") return "untested";
  if (detailOrStatus.valid === true || detailOrStatus.ok === true) return "passed";
  return String(detailOrStatus.status || "untested").trim().toLowerCase();
}

function normalizeStatusCode(detail) {
  if (!detail || typeof detail !== "object") return null;
  const code = Number(detail.statusCode ?? detail.status ?? detail.diagnosis?.code);
  return Number.isFinite(code) && code >= 100 ? code : null;
}

export function isAuthQuotaRecord(detail) {
  if (!detail || typeof detail !== "object") return false;
  const errorCode = normalizeErrorCode(detail);
  if (AUTH_QUOTA_ERROR_CODES.has(errorCode)) return true;
  const code = normalizeStatusCode(detail);
  return code === 401 || code === 402 || code === 403 || code === 429;
}

export function isInconclusiveRecord(detail) {
  if (!detail || typeof detail !== "object") return false;
  if (detail.inconclusive === true) return !isAuthQuotaRecord(detail);
  const status = normalizeStatus(detail);
  if (status === "timeout" || status === "inconclusive") return true;
  const errorCode = normalizeErrorCode(detail);
  if (INCONCLUSIVE_ERROR_CODES.has(errorCode)) return true;
  const code = normalizeStatusCode(detail);
  if (code !== null && code >= 500) return true;
  return false;
}

// Strict eligibility check for auto-disable / "Disable Failed" actions:
// requires a structured failure record that is explicitly NOT inconclusive,
// NOT auth/billing/rate-limit, and NOT not_configured/not_applicable/cancelled.
export function isConfirmedModelFailure(result) {
  if (!result || typeof result !== "object") return false;
  const status = normalizeStatus(result);
  if (status !== "failed" && status !== "deprecated" && status !== "error") {
    return false;
  }
  if (result.inconclusive === true) return false;
  if (isAuthQuotaRecord(result)) return false;
  const errorCode = normalizeErrorCode(result);
  if (errorCode && INCONCLUSIVE_ERROR_CODES.has(errorCode)) return false;
  const code = normalizeStatusCode(result);
  if (code !== null && code >= 500) return false;
  if (status === "deprecated" || errorCode === "deprecated" || errorCode === "model_not_found") {
    return true;
  }
  // A structured failure record with no inconclusive code/status qualifies
  return status === "failed" || status === "error";
}

export function classifyModelTestState(detailOrStatus, { isTesting = false, isDisabled = false } = {}) {
  if (isTesting) {
    return {
      semanticState: "testing",
      label: "Testing",
      shortLabel: "Testing",
      ariaLabel: "Testing in progress",
      icon: "progress_activity",
      badgeVariant: "primary",
      borderClass: "border-blue-500/50",
      textClass: "text-blue-500",
      bgClass: "bg-blue-500/10",
      isSpinning: true,
      isConfirmedFailure: false,
      isAuthQuota: false,
      isInconclusive: false,
    };
  }

  const raw = typeof detailOrStatus === "string"
    ? { status: detailOrStatus }
    : (detailOrStatus && typeof detailOrStatus === "object" ? detailOrStatus : { status: "untested" });
  const status = normalizeStatus(detailOrStatus);
  const errorCode = normalizeErrorCode(raw);

  if (status === "ok" || status === "passed") {
    return {
      semanticState: "passed",
      label: "Working",
      shortLabel: "OK",
      ariaLabel: "Model probe passed",
      icon: "check_circle",
      badgeVariant: "success",
      borderClass: "border-green-500/40",
      textClass: "text-green-500",
      bgClass: "bg-green-500/10",
      isSpinning: false,
      isConfirmedFailure: false,
      isAuthQuota: false,
      isInconclusive: false,
    };
  }

  if (isAuthQuotaRecord(raw)) {
    const label =
      errorCode === "billing" || errorCode === "billing_quota" || normalizeStatusCode(raw) === 402
        ? "Billing / Quota"
        : errorCode === "rate_limited" || errorCode === "rate_limit" || normalizeStatusCode(raw) === 429
        ? "Rate limited"
        : "Auth issue";
    return {
      semanticState: "auth_quota",
      label,
      shortLabel: label.toUpperCase(),
      ariaLabel: `Credential or quota issue: ${label}`,
      icon: "warning",
      badgeVariant: "warning",
      borderClass: "border-amber-500/40",
      textClass: "text-amber-500",
      bgClass: "bg-amber-500/10",
      isSpinning: false,
      isConfirmedFailure: false,
      isAuthQuota: true,
      isInconclusive: false,
    };
  }

  if (isInconclusiveRecord(raw)) {
    const label =
      status === "timeout" || errorCode === "timeout"
        ? "Timed out"
        : errorCode === "probe_mismatch"
        ? "Probe mismatch"
        : errorCode === "not_configured"
        ? "No connection"
        : errorCode === "not_applicable"
        ? "Not applicable"
        : "Inconclusive";
    return {
      semanticState: "inconclusive",
      label,
      shortLabel: "INCONCLUSIVE",
      ariaLabel: `Inconclusive result: ${label}`,
      icon: status === "timeout" || errorCode === "timeout" ? "schedule" : "help",
      badgeVariant: "default",
      borderClass: "border-indigo-500/40",
      textClass: "text-indigo-400",
      bgClass: "bg-indigo-500/10",
      isSpinning: false,
      isConfirmedFailure: false,
      isAuthQuota: false,
      isInconclusive: true,
    };
  }

  if (status === "deprecated" || errorCode === "deprecated" || status === "failed" || status === "error") {
    const isDeprecated = status === "deprecated" || errorCode === "deprecated";
    return {
      semanticState: "confirmed_failed",
      label: isDeprecated ? "Deprecated / 404" : "Confirmed failed",
      shortLabel: isDeprecated ? "DEPRECATED" : "FAILED",
      ariaLabel: isDeprecated ? "Confirmed failure: deprecated or missing model" : "Confirmed model failure",
      icon: "cancel",
      badgeVariant: "error",
      borderClass: "border-red-500/40",
      textClass: "text-red-500",
      bgClass: "bg-red-500/10",
      isSpinning: false,
      isConfirmedFailure: true,
      isAuthQuota: false,
      isInconclusive: false,
    };
  }

  if (status === "not_configured" || status === "not_applicable" || isDisabled) {
    const label = isDisabled
      ? "Disabled"
      : status === "not_configured"
      ? "No connection"
      : "Not applicable";
    return {
      semanticState: "untested",
      label,
      shortLabel: label.toUpperCase(),
      ariaLabel: `Untested (${label})`,
      icon: isDisabled ? "block" : status === "not_configured" ? "link_off" : "schedule",
      badgeVariant: "default",
      borderClass: isDisabled ? "border-amber-500/40" : "border-border",
      textClass: "text-text-muted",
      bgClass: "bg-sidebar",
      isSpinning: false,
      isConfirmedFailure: false,
      isAuthQuota: false,
      isInconclusive: false,
    };
  }

  return {
    semanticState: "untested",
    label: "Untested",
    shortLabel: "UNTESTED",
    ariaLabel: "Not yet tested",
    icon: "schedule",
    badgeVariant: "default",
    borderClass: "border-border",
    textClass: "text-text-muted",
    bgClass: "bg-sidebar",
    isSpinning: false,
    isConfirmedFailure: false,
    isAuthQuota: false,
    isInconclusive: false,
  };
}

export function containsPaidLiveProbes(entries = []) {
  let paidCount = 0;
  let paidMediaCount = 0;
  const sampleModels = [];
  for (const entry of entries || []) {
    if (!entry) continue;
    const isFree = entry.isFree === true;
    if (!isFree) {
      paidCount += 1;
      const kind = String(entry.kind || entry.category || "llm").toLowerCase();
      if (PAID_MEDIA_KINDS.has(kind)) {
        paidMediaCount += 1;
      }
      if (sampleModels.length < 5) {
        sampleModels.push(entry.fullModel || entry.id);
      }
    }
  }
  return {
    hasPaid: paidCount > 0,
    paidCount,
    paidMediaCount,
    sampleModels,
  };
}

export function formatBatchScopeLabel(scope, count, scopeLocked = false) {
  if (scope === "free") return `Scope: Free only (${count})`;
  if (scope === "paid") return `Scope: Paid only (${count})`;
  return scopeLocked ? `Scope: Filtered selection (${count})` : `Scope: All listed (${count})`;
}
