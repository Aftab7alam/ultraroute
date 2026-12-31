import { useMemo } from "react";
import PropTypes from "prop-types";
import { Button } from "@/shared/components";
import { classifyModelTestState } from "@/shared/utils/modelTestStatus";

// ── DisabledModelsSection ───────────────────────────────────────
// Dedicated, provider-scoped view of the Disabled models system.
//
// Disabled state lives in the shared `disabledModels` kv store keyed by the
// provider's storage alias, alongside optional metadata in `disabledModelDetails`.
// It is intentionally separate from the Added models list so a model never appears
// in both places.

function formatDisabledAt(iso) {
  if (!iso) return "";
  const ms = Date.parse(String(iso));
  if (!Number.isFinite(ms)) return "";
  try {
    return new Date(ms).toLocaleString();
  } catch {
    return "";
  }
}

function testBadge(testResults, modelId, detail) {
  const semantic = classifyModelTestState(detail || testResults?.[modelId]);
  return (
    <span
      className={`inline-flex items-center gap-1 text-[10px] px-1.5 py-0.5 rounded font-medium ${semantic.bgClass} ${semantic.textClass}`}
      aria-label={semantic.ariaLabel}
    >
      <span className="material-symbols-outlined text-[11px]" aria-hidden="true">{semantic.icon}</span>
      {semantic.label}
    </span>
  );
}

export default function DisabledModelsSection({
  disabledIds = [],
  disabledDetails = {},
  providerName,
  catalog = [],
  testResults = {},
  modelAliases = {},
  onEnable,
  onEnableAll,
  busy = false,
}) {
  const providerLabel = providerName || "this provider";

  const rows = useMemo(() => {
    const catalogById = new Map(catalog.filter((m) => m?.id).map((m) => [m.id, m]));
    const aliasNames = new Map();
    for (const [alias, fullModel] of Object.entries(modelAliases || {})) {
      if (typeof fullModel !== "string") continue;
      const slash = fullModel.indexOf("/");
      if (slash <= 0) continue;
      const id = fullModel.slice(slash + 1);
      if (!aliasNames.has(id)) aliasNames.set(id, alias);
    }
    return (disabledIds || []).map((id) => {
      const entry = catalogById.get(id);
      const detail = disabledDetails?.[id] || null;
      return {
        id,
        name: entry?.name || aliasNames.get(id) || id,
        type: entry?.type || "llm",
        isFree: entry?.isFree ?? null,
        detail,
      };
    });
  }, [disabledIds, disabledDetails, catalog, modelAliases]);

  if (rows.length === 0) return null;

  return (
    <div className="mt-6 rounded-xl border border-border bg-sidebar/20 px-3 py-3">
      <div className="mb-2 flex flex-wrap items-center gap-2">
        <span className="material-symbols-outlined text-base text-text-muted">block</span>
        <h3 className="text-sm font-semibold">Disabled Models</h3>
        <span className="text-[10px] text-text-muted bg-sidebar px-1.5 py-0.5 rounded-full">
          {rows.length}
        </span>
        <span className="text-[11px] text-text-muted">
          Excluded from routing, the Playground and the model lists.
        </span>
        {onEnableAll && rows.length > 1 && (
          <Button
            size="sm"
            variant="ghost"
            icon="restart_alt"
            onClick={onEnableAll}
            disabled={busy}
            className="ml-auto"
            title={`Enable every disabled model of ${providerLabel}`}
          >
            Enable all
          </Button>
        )}
      </div>

      <div className="flex flex-col divide-y divide-black/[0.03] dark:divide-white/[0.03]">
        {rows.map((row) => {
          const reason = row.detail?.reason || row.detail?.errorMessage || "";
          const when = formatDisabledAt(row.detail?.disabledAt);
          const sourceLabel = row.detail?.source === "auto_disable"
            ? "auto-disabled"
            : row.detail?.source === "manual"
            ? "manual"
            : "";
          return (
            <div
              key={row.id}
              className="flex flex-wrap items-center justify-between gap-2 py-2"
              title={`${row.name} — upstream model id: ${row.id}`}
            >
              <div className="min-w-0 flex-1 flex flex-col gap-0.5">
                <div className="flex flex-wrap items-center gap-2">
                  {testBadge(testResults, row.id, row.detail)}
                  <span className="text-sm truncate max-w-[280px]">{row.name}</span>
                  {row.name !== row.id && (
                    <code className="text-[11px] font-mono text-text-muted bg-sidebar px-1.5 py-0.5 rounded">
                      {row.id}
                    </code>
                  )}
                  <span className="text-[11px] text-text-muted truncate">{providerLabel}</span>
                  {sourceLabel && (
                    <span className="text-[10px] font-mono text-text-muted bg-sidebar px-1.5 py-0.5 rounded">
                      {sourceLabel}
                    </span>
                  )}
                </div>
                {(reason || when) && (
                  <p className="text-[11px] text-text-muted truncate">
                    {reason || "Disabled"}
                    {when ? ` · ${when}` : ""}
                  </p>
                )}
              </div>
              {onEnable && (
                <button
                  onClick={() => onEnable(row.id)}
                  disabled={busy}
                  className="ml-auto flex items-center gap-1 rounded-lg border border-border px-2 py-1 text-[11px] text-text-muted transition-colors hover:border-primary/40 hover:text-primary disabled:opacity-40"
                  title={`Enable ${row.id} again`}
                >
                  <span className="material-symbols-outlined text-[13px]">restart_alt</span>
                  Enable
                </button>
              )}
            </div>
          );
        })}
      </div>
    </div>
  );
}

DisabledModelsSection.propTypes = {
  disabledIds: PropTypes.arrayOf(PropTypes.string),
  disabledDetails: PropTypes.object,
  providerName: PropTypes.string,
  catalog: PropTypes.array,
  testResults: PropTypes.object,
  modelAliases: PropTypes.object,
  onEnable: PropTypes.func,
  onEnableAll: PropTypes.func,
  busy: PropTypes.bool,
};
