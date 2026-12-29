
import { useState, useEffect, useCallback } from "react";
import { DndContext, closestCenter, KeyboardSensor, PointerSensor, useSensor, useSensors } from "@dnd-kit/core";
import { arrayMove, SortableContext, sortableKeyboardCoordinates, useSortable, verticalListSortingStrategy } from "@dnd-kit/sortable";
import { CSS } from "@dnd-kit/utilities";
import { restrictToVerticalAxis, restrictToParentElement } from "@dnd-kit/modifiers";
import { Card, Button, Modal, Input, CardSkeleton, ModelSelectModal, ConfirmModal } from "@/shared/components";
import { useCopyToClipboard } from "@/shared/hooks/useCopyToClipboard";
import { isOpenAICompatibleProvider, isAnthropicCompatibleProvider } from "@/shared/constants/providers";
import { splitFullModel, isModelBlocked, isModelHidden } from "@/shared/utils/modelEligibility";
import { invalidateCache } from "@/shared/utils/cachedJson";

// Validate combo name: only a-z, A-Z, 0-9, -, _
const VALID_NAME_REGEX = /^[a-zA-Z0-9_.\-]+$/;
const COMBO_STRATEGIES = [
  ["priority", "Priority", "Try targets in order; fall back after failure."],
  ["fill-first", "Fill First", "Stay on the first healthy target until it fails."],
  ["round-robin", "Round Robin", "Rotate evenly across healthy targets."],
  ["least-used", "Least Used", "Prefer the target with the fewest attempts."],
  ["lkgp", "Last Good", "Try the last successful target first."],
  ["fastest", "Fastest", "Prefer the lowest measured latency."],
  ["free-first", "Free First", "Prefer free, then lower-cost targets."],
  ["random", "Random", "Shuffle healthy targets for each request."],
];

export default function CombosPage() {
  const [combos, setCombos] = useState([]);
  const [loading, setLoading] = useState(true);
  const [showCreateModal, setShowCreateModal] = useState(false);
  const [editingCombo, setEditingCombo] = useState(null);
  const [activeProviders, setActiveProviders] = useState([]);
  const [comboStrategies, setComboStrategies] = useState({});
  const [blocksMap, setBlocksMap] = useState({});
  const [disabledMap, setDisabledMap] = useState({});
  const [confirmState, setConfirmState] = useState(null);
  const [comboTests, setComboTests] = useState({});
  const [testingComboId, setTestingComboId] = useState(null);
  const [expandedTestComboId, setExpandedTestComboId] = useState(null);
  const [paidConfirmState, setPaidConfirmState] = useState(null);
  const [reviewState, setReviewState] = useState(null);
  const [banner, setBanner] = useState(null);
  const { copied, copy } = useCopyToClipboard();

  const blockedInCombo = (models) => (models || []).filter((m) => {
    const { alias, id } = splitFullModel(m);
    return isModelBlocked(alias, alias, id, blocksMap) || isModelHidden(alias, alias, id, disabledMap);
  });

  useEffect(() => {
    fetchData();
  }, []); // eslint-disable-line react-hooks/exhaustive-deps

  const fetchComboTests = async (comboList) => {
    if (!Array.isArray(comboList) || comboList.length === 0) return;
    const entries = await Promise.all(
      comboList.map(async (combo) => {
        try {
          const res = await fetch(`/api/combos/${combo.id}/test`, { cache: "no-store" });
          if (!res.ok) return [combo.id, null];
          const data = await res.json();
          return [combo.id, data?.result || null];
        } catch {
          return [combo.id, null];
        }
      })
    );
    setComboTests((prev) => {
      const next = { ...prev };
      for (const [id, result] of entries) {
        if (result) next[id] = result;
      }
      return next;
    });
  };

  const fetchData = async () => {
    try {
      const [combosRes, providersRes, settingsRes, blocksRes, disabledRes] = await Promise.all([
        fetch("/api/combos"),
        fetch("/api/providers"),
        fetch("/api/settings"),
        fetch("/api/models/blocks", { cache: "no-store" }).catch(() => null),
        fetch("/api/models/disabled", { cache: "no-store" }).catch(() => null),
      ]);
      const combosData = await combosRes.json();
      const providersData = await providersRes.json();
      const settingsData = settingsRes.ok ? await settingsRes.json() : {};
      
      // Only LLM combos here — webSearch/webFetch combos belong to media-providers/web
      if (combosRes.ok) {
        const list = (combosData.combos || []).filter(c => !c.kind);
        setCombos(list);
        fetchComboTests(list);
      }
      if (blocksRes?.ok) setBlocksMap((await blocksRes.json().catch(() => ({}))).blocked || {});
      if (disabledRes?.ok) setDisabledMap((await disabledRes.json().catch(() => ({}))).disabled || {});
      if (providersRes.ok) {
        setActiveProviders(providersData.connections || []);
      }
      setComboStrategies(settingsData.comboStrategies || {});
    } catch (error) {
      console.log("Error fetching data:", error);
    } finally {
      setLoading(false);
    }
  };

  const handleTestCombo = async (combo, confirmPaidProbes = false) => {
    setBanner(null);
    setTestingComboId(combo.id);
    setExpandedTestComboId(combo.id);
    try {
      const res = await fetch(`/api/combos/${combo.id}/test`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ confirmPaidProbes }),
      });
      const data = await res.json().catch(() => ({}));
      if (data?.requiresPaidConfirmation) {
        setPaidConfirmState({
          combo,
          paidTargets: data.paidTargets || [],
          paidKinds: data.paidKinds || [],
          message: data.message,
        });
        return;
      }
      if (!res.ok) {
        setBanner({ type: "error", message: data.error || "Failed to test combo" });
        return;
      }
      setComboTests((prev) => ({ ...prev, [combo.id]: data }));
      const s = data.summary || {};
      setBanner({
        type: s.failed > 0 ? "warning" : "success",
        message: `Tested ${combo.name}: ${s.working || 0} working, ${s.failed || 0} failed, ${s.inconclusive || 0} inconclusive${s.skipped ? `, ${s.skipped} skipped` : ""}.`,
      });
    } catch (error) {
      setBanner({ type: "error", message: error?.message || "Failed to test combo" });
    } finally {
      setTestingComboId(null);
    }
  };

  const handleCancelTest = async (comboId) => {
    try {
      await fetch(`/api/combos/${comboId}/test/cancel`, { method: "POST" });
    } catch { /* ignore */ }
  };

  const handleOpenReview = (combo) => {
    const testResult = comboTests[combo.id];
    if (!testResult) return;
    setReviewState({ combo, testResult });
  };

  const handleConfirmRemove = async (combo, testResult, selectedIndices) => {
    try {
      const res = await fetch(`/api/combos/${combo.id}/remove-targets`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          expectedUpdatedAt: testResult.comboUpdatedAt,
          targetIndices: selectedIndices,
        }),
      });
      const data = await res.json().catch(() => ({}));
      if (!res.ok) {
        setBanner({ type: "error", message: data.error || "Failed to remove models from combo" });
        return false;
      }
      invalidateCache("/api/combos");
      setReviewState(null);
      await fetchData();
      setBanner({
        type: data.warning ? "warning" : "success",
        message: `Removed ${data.removed?.length || 0} model${data.removed?.length === 1 ? "" : "s"} from ${combo.name}.${data.warning ? ` ${data.warning}` : ""}`,
        undoSnapshot: data.undoSnapshot || null,
      });
      return true;
    } catch (error) {
      setBanner({ type: "error", message: error?.message || "Failed to remove models from combo" });
      return false;
    }
  };

  const handleUndoRemoval = async (undoSnapshot) => {
    if (!undoSnapshot?.comboId) return;
    try {
      const res = await fetch(`/api/combos/${undoSnapshot.comboId}`, {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          models: undoSnapshot.models,
          strategy: undoSnapshot.strategy,
          stepCount: undoSnapshot.stepCount,
        }),
      });
      if (!res.ok) {
        const err = await res.json().catch(() => ({}));
        setBanner({ type: "error", message: err.error || "Failed to undo removal" });
        return;
      }
      invalidateCache("/api/combos");
      setBanner({ type: "success", message: `Restored ${undoSnapshot.name || "combo"} models.` });
      await fetchData();
    } catch (error) {
      setBanner({ type: "error", message: error?.message || "Failed to undo removal" });
    }
  };

  const handleCreate = async (data) => {
    try {
      const res = await fetch("/api/combos", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(data),
      });
      if (res.ok) {
        invalidateCache("/api/combos");
        await fetchData();
        setShowCreateModal(false);
      } else {
        const err = await res.json().catch(() => ({}));
        setBanner({ type: "error", message: err.error || "Failed to create combo" });
      }
    } catch (error) {
      setBanner({ type: "error", message: error?.message || "Failed to create combo" });
    }
  };

  const handleUpdate = async (id, data) => {
    try {
      const res = await fetch(`/api/combos/${id}`, {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(data),
      });
      if (res.ok) {
        invalidateCache("/api/combos");
        await fetchData();
        setEditingCombo(null);
      } else {
        const err = await res.json().catch(() => ({}));
        setBanner({ type: "error", message: err.error || "Failed to update combo" });
      }
    } catch (error) {
      setBanner({ type: "error", message: error?.message || "Failed to update combo" });
    }
  };

  const handleDelete = async (id) => {
    setConfirmState({
      title: "Delete Combo",
      message: "Delete this combo?",
      onConfirm: async () => {
        setConfirmState(null);
        try {
          const res = await fetch(`/api/combos/${id}`, { method: "DELETE" });
          if (res.ok) {
            invalidateCache("/api/combos");
            setCombos(combos.filter(c => c.id !== id));
          }
        } catch (error) {
          console.log("Error deleting combo:", error);
        }
      }
    });
  };

  if (loading) {
    return (
      <div className="flex flex-col gap-6">
        <CardSkeleton />
        <CardSkeleton />
      </div>
    );
  }

  return (
    <div className="flex min-w-0 flex-col gap-6 px-1 sm:px-0">
      {/* Header */}
      <div className="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
        <div className="min-w-0">
          <h1 className="text-2xl font-semibold">Combos</h1>
          <p className="text-sm text-text-muted mt-1">
            Create model combos with fallback support
          </p>
        </div>
        <Button icon="add" onClick={() => setShowCreateModal(true)} className="w-full sm:w-auto">
          Create Combo
        </Button>
      </div>

      {/* Feedback Banner */}
      {banner && (
        <div
          className={`flex flex-wrap items-center justify-between gap-3 rounded-lg border px-4 py-2.5 text-sm ${
            banner.type === "error"
              ? "border-red-500/30 bg-red-500/10 text-red-500"
              : banner.type === "warning"
                ? "border-amber-500/30 bg-amber-500/10 text-amber-500"
                : "border-emerald-500/30 bg-emerald-500/10 text-emerald-500"
          }`}
        >
          <span>{banner.message}</span>
          <div className="flex items-center gap-2">
            {banner.undoSnapshot && (
              <Button size="sm" variant="secondary" onClick={() => handleUndoRemoval(banner.undoSnapshot)}>
                Undo
              </Button>
            )}
            <button
              onClick={() => setBanner(null)}
              className="rounded px-1.5 py-0.5 text-xs opacity-80 hover:opacity-100"
              title="Dismiss"
            >
              ✕
            </button>
          </div>
        </div>
      )}

      {/* Combos List */}
      {combos.length === 0 ? (
        <Card>
          <div className="text-center py-12">
            <div className="inline-flex items-center justify-center w-16 h-16 rounded-full bg-primary/10 text-primary mb-4">
              <span className="material-symbols-outlined text-[32px]">layers</span>
            </div>
            <p className="text-text-main font-medium mb-1">No combos yet</p>
            <p className="text-sm text-text-muted mb-4">Create model combos with fallback support</p>
            <Button icon="add" onClick={() => setShowCreateModal(true)} className="w-full sm:w-auto">
              Create Combo
            </Button>
          </div>
        </Card>
      ) : (
        <div className="flex flex-col gap-4">
          {combos.map((combo) => (
            <ComboCard
              key={combo.id}
              combo={combo}
              copied={copied}
              onCopy={copy}
              onEdit={() => setEditingCombo(combo)}
              onDelete={() => handleDelete(combo.id)}
              onTest={() => handleTestCombo(combo, false)}
              onCancelTest={() => handleCancelTest(combo.id)}
              onReviewFailed={() => handleOpenReview(combo)}
              isTesting={testingComboId === combo.id}
              testResult={comboTests[combo.id] || null}
              expanded={expandedTestComboId === combo.id}
              onToggleExpand={() => setExpandedTestComboId((prev) => (prev === combo.id ? null : combo.id))}
              blockedModels={blockedInCombo(combo.models)}
              strategy={combo.strategy || (comboStrategies[combo.name]?.fallbackStrategy === "round-robin" ? "round-robin" : "priority")}
            />
          ))}
        </div>
      )}

      {/* Create Modal - Use key to force remount and reset state */}
      <ComboFormModal
        key="create"
        isOpen={showCreateModal}
        onClose={() => setShowCreateModal(false)}
        onSave={handleCreate}
        activeProviders={activeProviders}
      />

      {/* Edit Modal - Use key to force remount and reset state */}
      <ComboFormModal
        key={editingCombo?.id || "new"}
        isOpen={!!editingCombo}
        combo={editingCombo ? {
          ...editingCombo,
          strategy: editingCombo.strategy
            || (comboStrategies[editingCombo.name]?.fallbackStrategy === "round-robin" ? "round-robin" : "priority"),
        } : null}
        onClose={() => setEditingCombo(null)}
        onSave={(data) => handleUpdate(editingCombo.id, data)}
        activeProviders={activeProviders}
      />

      {/* Paid Probe Confirmation Modal */}
      <Modal
        isOpen={!!paidConfirmState}
        onClose={() => setPaidConfirmState(null)}
        title="Confirm Live Media Probes"
      >
        {paidConfirmState && (
          <div className="flex flex-col gap-4">
            <p className="text-sm text-text-main">{paidConfirmState.message}</p>
            <div className="rounded-lg border border-amber-500/30 bg-amber-500/10 p-3 text-xs text-amber-500">
              <p className="font-semibold mb-1">Potentially billable targets ({paidConfirmState.paidKinds.join(", ")}):</p>
              <ul className="list-disc list-inside space-y-0.5 font-mono">
                {paidConfirmState.paidTargets.map((m) => (
                  <li key={m}>{m}</li>
                ))}
              </ul>
            </div>
            <p className="text-xs text-text-muted">
              Each unique target is probed once directly (no fallback masking). Image and video probes may incur provider charges.
            </p>
            <div className="flex justify-end gap-2">
              <Button variant="ghost" size="sm" onClick={() => setPaidConfirmState(null)}>
                Cancel
              </Button>
              <Button
                variant="primary"
                size="sm"
                onClick={() => {
                  const target = paidConfirmState.combo;
                  setPaidConfirmState(null);
                  handleTestCombo(target, true);
                }}
              >
                Run live probes
              </Button>
            </div>
          </div>
        )}
      </Modal>

      {/* Review Failed Models Modal */}
      <ReviewFailedModelsModal
        state={reviewState}
        onClose={() => setReviewState(null)}
        onConfirm={handleConfirmRemove}
      />

      {/* Confirm Delete Modal */}
      <ConfirmModal
        isOpen={!!confirmState}
        onClose={() => setConfirmState(null)}
        onConfirm={confirmState?.onConfirm}
        title={confirmState?.title || "Confirm"}
        message={confirmState?.message}
        variant="danger"
      />
    </div>
  );
}

function ComboCard({
  combo,
  copied,
  onCopy,
  onEdit,
  onDelete,
  onTest,
  onCancelTest,
  onReviewFailed,
  isTesting = false,
  testResult = null,
  expanded = false,
  onToggleExpand,
  blockedModels = [],
  strategy = "priority",
}) {
  const allBlocked = combo.models.length > 0 && blockedModels.length >= combo.models.length;
  const strategyLabel = COMBO_STRATEGIES.find(([value]) => value === strategy)?.[1] || "Priority";
  const summary = testResult?.summary || null;
  const hasFailed = summary && summary.failed > 0;
  const results = Array.isArray(testResult?.results) ? testResult.results : [];

  return (
    <Card padding="sm" className="group">
      <div className="flex min-w-0 flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
        <div className="flex min-w-0 flex-1 items-start gap-3 sm:items-center">
          <div className="size-8 rounded-lg bg-primary/10 flex items-center justify-center shrink-0">
            <span className="material-symbols-outlined text-primary text-[18px]">layers</span>
          </div>
          <div className="min-w-0 flex-1">
            <div className="flex flex-wrap items-center gap-2">
              <code className="block truncate font-mono text-sm font-medium">{combo.name}</code>
              {blockedModels.length > 0 ? (
                <span
                  title={allBlocked
                    ? "All models in this combo are disabled — requests will fail until one is re-enabled."
                    : `Disabled, skipped at runtime: ${blockedModels.join(", ")}`}
                  className={`text-[10px] font-bold px-1.5 py-0.5 rounded ${allBlocked ? "text-red-500 bg-red-500/10" : "text-amber-500 bg-amber-500/10"}`}
                >
                  {allBlocked ? "UNAVAILABLE — all models disabled" : `${blockedModels.length} disabled model${blockedModels.length === 1 ? "" : "s"} skipped`}
                </span>
              ) : null}
              {testResult?.isStale && (
                <span className="text-[10px] font-medium px-1.5 py-0.5 rounded text-amber-500 bg-amber-500/10">
                  Test stale — re-run
                </span>
              )}
              {summary && !testResult?.isStale && (
                <button
                  onClick={onToggleExpand}
                  className="text-[10px] font-medium px-1.5 py-0.5 rounded bg-black/5 dark:bg-white/5 text-text-muted hover:text-text-main"
                >
                  {summary.working} ok · {summary.failed} failed · {summary.inconclusive} inconclusive{summary.skipped ? ` · ${summary.skipped} skipped` : ""}
                </button>
              )}
            </div>
            <div className="mt-1 flex min-w-0 flex-wrap items-center gap-1">
              {combo.models.length === 0 ? (
                <span className="text-xs text-text-muted italic">No models</span>
              ) : (
                combo.models.slice(0, 3).map((model, index) => (
                  <code key={index} className="max-w-full truncate rounded bg-black/5 px-1.5 py-0.5 font-mono text-[10px] text-text-muted dark:bg-white/5 sm:max-w-[220px]">
                    {model}
                  </code>
                ))
              )}
              {combo.models.length > 3 && (
                <span className="text-[10px] text-text-muted">+{combo.models.length - 3} more</span>
              )}
            </div>
          </div>
        </div>

        {/* Actions */}
        <div className="flex w-full flex-col gap-2 sm:w-auto sm:flex-row sm:items-center sm:gap-3 sm:shrink-0">
          <span className="rounded-full bg-primary/10 px-2.5 py-1 text-[10px] font-medium text-primary" title="Routing strategy">
            {strategyLabel}
          </span>

          <div className="grid grid-cols-4 gap-1 sm:flex">
            {isTesting ? (
              <button
                onClick={onCancelTest}
                className="flex flex-col items-center rounded px-2 py-1 text-amber-500 transition-colors hover:bg-amber-500/10"
                title="Cancel test"
              >
                <span className="material-symbols-outlined text-[18px]">stop_circle</span>
                <span className="text-[10px] leading-tight">Cancel</span>
              </button>
            ) : (
              <button
                onClick={onTest}
                disabled={combo.models.length === 0}
                className="flex flex-col items-center rounded px-2 py-1 text-text-muted transition-colors hover:bg-black/5 hover:text-primary disabled:opacity-40 dark:hover:bg-white/5"
                title="Test every model directly"
              >
                <span className="material-symbols-outlined text-[18px]">biotech</span>
                <span className="text-[10px] leading-tight">Test</span>
              </button>
            )}
            <button
              onClick={(e) => { e.stopPropagation(); onCopy(combo.name, `combo-${combo.id}`); }}
              className="flex flex-col items-center rounded px-2 py-1 text-text-muted transition-colors hover:bg-black/5 hover:text-primary dark:hover:bg-white/5"
              title="Copy combo name"
            >
              <span className="material-symbols-outlined text-[18px]">
                {copied === `combo-${combo.id}` ? "check" : "content_copy"}
              </span>
              <span className="text-[10px] leading-tight">Copy</span>
            </button>
            <button
              onClick={onEdit}
              className="flex flex-col items-center rounded px-2 py-1 text-text-muted transition-colors hover:bg-black/5 hover:text-primary dark:hover:bg-white/5"
              title="Edit"
            >
              <span className="material-symbols-outlined text-[18px]">edit</span>
              <span className="text-[10px] leading-tight">Edit</span>
            </button>
            <button
              onClick={onDelete}
              className="flex flex-col items-center rounded px-2 py-1 text-red-500 transition-colors hover:bg-red-500/10"
              title="Delete"
            >
              <span className="material-symbols-outlined text-[18px]">delete</span>
              <span className="text-[10px] leading-tight">Delete</span>
            </button>
          </div>
        </div>
      </div>

      {/* Inline test progress & results */}
      {isTesting && (
        <div className="mt-3 rounded-lg border border-primary/20 bg-primary/5 px-3 py-2 text-xs text-primary flex items-center justify-between gap-2">
          <span className="flex items-center gap-2">
            <span className="material-symbols-outlined text-[16px] animate-spin">progress_activity</span>
            Testing {combo.models.length} target{combo.models.length === 1 ? "" : "s"} directly (no fallback masking)…
          </span>
          <button onClick={onCancelTest} className="underline text-amber-500 hover:opacity-80">
            Cancel
          </button>
        </div>
      )}

      {!isTesting && testResult && (
        <div className="mt-3 border-t border-black/5 pt-2.5 dark:border-white/5">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <button
              onClick={onToggleExpand}
              className="flex items-center gap-1.5 text-xs text-text-muted hover:text-text-main"
            >
              <span className="material-symbols-outlined text-[16px]">
                {expanded ? "expand_less" : "expand_more"}
              </span>
              <span>
                Last tested {testResult.finishedAt ? new Date(testResult.finishedAt).toLocaleString() : "—"}
                {summary ? ` · ${summary.tested}/${summary.total} tested` : ""}
              </span>
            </button>
            {hasFailed && !testResult.isStale && (
              <Button size="sm" variant="secondary" icon="cleaning_services" onClick={onReviewFailed}>
                Review failed models ({summary.failed})
              </Button>
            )}
          </div>

          {expanded && results.length > 0 && (
            <div className="mt-2 flex flex-col gap-1.5">
              {results.map((r, idx) => (
                <div
                  key={`${r.entryIndex}-${r.model}-${idx}`}
                  className="flex flex-col gap-0.5 rounded-md border border-black/5 bg-black/[0.02] px-2.5 py-1.5 text-xs dark:border-white/5 dark:bg-white/[0.02]"
                >
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex min-w-0 flex-wrap items-center gap-1.5">
                      <span className="text-[10px] text-text-muted">#{r.entryIndex + 1}</span>
                      <code className="truncate font-mono text-xs text-text-main">{r.model}</code>
                      <span className="rounded bg-black/5 px-1.5 py-0.5 text-[10px] text-text-muted dark:bg-white/10">
                        {r.kind}{!r.kindVerified ? ` (${r.kindSource})` : ""}
                      </span>
                      {r.viaCombo && (
                        <span className="rounded bg-black/5 px-1.5 py-0.5 text-[10px] text-text-muted dark:bg-white/10">
                          via {r.viaCombo}
                        </span>
                      )}
                      {r.reusedProbe && (
                        <span className="text-[10px] text-text-muted italic">reused probe</span>
                      )}
                    </div>
                    <div className="flex shrink-0 items-center gap-2 text-[10px]">
                      {r.connectionName && <span className="text-text-muted">{r.connectionName}</span>}
                      {Number.isFinite(Number(r.latencyMs)) && r.latencyMs !== null && (
                        <span className="text-text-muted">{r.latencyMs}ms</span>
                      )}
                      <span
                        className={`rounded px-1.5 py-0.5 font-semibold uppercase ${
                          r.status === "working"
                            ? "bg-emerald-500/10 text-emerald-500"
                            : r.status === "failed"
                              ? "bg-red-500/10 text-red-500"
                              : r.status === "skipped"
                                ? "bg-gray-500/10 text-text-muted"
                                : "bg-amber-500/10 text-amber-500"
                        }`}
                      >
                        {r.status}{r.errorCode && r.status !== "working" ? ` · ${r.errorCode}` : ""}
                      </span>
                    </div>
                  </div>
                  {r.error && <p className="text-[11px] text-red-400 break-words">{r.error}</p>}
                  {r.hint && <p className="text-[11px] text-amber-400">{r.hint}</p>}
                </div>
              ))}
            </div>
          )}
        </div>
      )}
    </Card>
  );
}

function ReviewFailedModelsModal({ state, onClose, onConfirm }) {
  const [selected, setSelected] = useState(new Set());
  const [submitting, setSubmitting] = useState(false);

  const results = state?.testResult?.results || [];
  const isStale = Boolean(state?.testResult?.isStale);
  const candidates = results.filter((r) => r.status !== "working" && !r.isNested);

  useEffect(() => {
    if (!state) return;
    // STRICT: only preselect current, non-stale, top-level, model-specific failures.
    const pre = new Set();
    if (!state.testResult?.isStale) {
      for (const r of state.testResult?.results || []) {
        if (r.eligibleForAutoSelect === true) {
          pre.add(r.entryIndex);
        }
      }
    }
    setSelected(pre);
  }, [state]);

  if (!state) return null;

  const { combo, testResult } = state;
  const totalModels = (combo.models || []).length;
  const selectedIndices = [...selected].sort((a, b) => a - b);
  const willEmptyCombo = totalModels > 0 && selectedIndices.length >= totalModels;
  const selectedNames = selectedIndices.map((idx) => combo.models[idx]).filter(Boolean);

  const candidateIndices = [...new Set(candidates.map((r) => r.entryIndex))];
  const allSelected = candidateIndices.length > 0 && candidateIndices.every((idx) => selected.has(idx));

  const toggleIndex = (idx) => {
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(idx)) next.delete(idx);
      else next.add(idx);
      return next;
    });
  };

  const handleToggleSelectAll = () => {
    if (isStale || candidateIndices.length === 0) return;
    setSelected(allSelected ? new Set() : new Set(candidateIndices));
  };

  const handleSubmit = async () => {
    if (selectedIndices.length === 0) return;
    setSubmitting(true);
    await onConfirm(combo, testResult, selectedIndices);
    setSubmitting(false);
  };

  return (
    <Modal isOpen={true} onClose={onClose} title={`Review failed models in ${combo.name}`}>
      <div className="flex flex-col gap-3">
        <p className="text-xs text-text-muted">
          Only confirmed model-specific failures (<code className="font-mono">deprecated</code> / <code className="font-mono">not_found</code>) are preselected.
          Auth, billing, rate-limit, timeout, network, probe-mismatch, unknown, and skipped entries are never preselected.
          Removing entries only affects this combo — global models, providers, and API keys are untouched.
        </p>

        {isStale && (
          <div className="rounded-lg border border-amber-500/30 bg-amber-500/10 p-2.5 text-xs text-amber-500">
            This test result is stale because the combo was modified after testing. Re-run the test before removing models.
          </div>
        )}

        {candidates.length > 0 && (
          <div className="flex items-center justify-between gap-2 border-b border-black/5 pb-2 dark:border-white/5">
            <span className="text-xs text-text-muted">
              {selectedIndices.length} of {candidateIndices.length} selected
            </span>
            <Button
              size="sm"
              variant="secondary"
              disabled={isStale}
              onClick={handleToggleSelectAll}
            >
              {allSelected ? "Deselect All" : "Select All"}
            </Button>
          </div>
        )}

        <div className="flex max-h-[45vh] flex-col gap-1.5 overflow-y-auto">
          {candidates.length === 0 ? (
            <p className="py-4 text-center text-xs text-text-muted">No top-level failed or inconclusive targets to review.</p>
          ) : (
            candidates.map((r) => (
              <label
                key={`${r.entryIndex}-${r.model}`}
                className="flex cursor-pointer items-start gap-2.5 rounded-md border border-black/5 bg-black/[0.02] p-2 text-xs hover:bg-black/[0.04] dark:border-white/5 dark:bg-white/[0.02]"
              >
                <input
                  type="checkbox"
                  checked={selected.has(r.entryIndex)}
                  disabled={isStale}
                  onChange={() => toggleIndex(r.entryIndex)}
                  className="mt-0.5"
                />
                <div className="min-w-0 flex-1">
                  <div className="flex flex-wrap items-center gap-1.5">
                    <span className="text-[10px] text-text-muted">#{r.entryIndex + 1}</span>
                    <code className="truncate font-mono text-xs text-text-main">{r.model}</code>
                    <span
                      className={`rounded px-1.5 py-0.5 text-[10px] font-semibold uppercase ${
                        r.status === "failed" ? "bg-red-500/10 text-red-500" : "bg-amber-500/10 text-amber-500"
                      }`}
                    >
                      {r.errorCode || r.status}
                    </span>
                    {r.eligibleForAutoSelect && (
                      <span className="text-[10px] text-emerald-500">suggested</span>
                    )}
                  </div>
                  {r.error && <p className="mt-0.5 text-[11px] text-text-muted break-words">{r.error}</p>}
                  {r.hint && <p className="mt-0.5 text-[11px] text-amber-400">{r.hint}</p>}
                </div>
              </label>
            ))
          )}
        </div>

        {selectedIndices.length > 0 && (
          <div className="rounded-lg border border-black/10 bg-black/[0.03] p-2.5 text-xs dark:border-white/10 dark:bg-white/[0.03]">
            <p className="font-medium text-text-main">
              Selected to remove ({selectedIndices.length}):
            </p>
            <p className="mt-0.5 font-mono text-[11px] text-text-muted break-all">
              {selectedNames.join(", ")}
            </p>
          </div>
        )}

        {willEmptyCombo && (
          <div className="rounded-lg border border-red-500/30 bg-red-500/10 p-2.5 text-xs text-red-500 font-medium">
            Warning: Removing these entries will leave this combo empty. Requests routed to it will fail until you add models or undo.
          </div>
        )}

        <div className="flex justify-end gap-2 pt-1">
          <Button variant="ghost" size="sm" onClick={onClose}>
            Cancel
          </Button>
          <Button
            variant="danger"
            size="sm"
            disabled={isStale || selectedIndices.length === 0 || submitting}
            onClick={handleSubmit}
          >
            {submitting ? "Removing…" : `Remove ${selectedIndices.length} model${selectedIndices.length === 1 ? "" : "s"} from combo`}
          </Button>
        </div>
      </div>
    </Modal>
  );
}

function ModelItem({ id, index, model, health = {}, isFirst, isLast, onEdit, onMoveUp, onMoveDown, onRemove }) {
  const { attributes, listeners, setNodeRef, transform, isDragging } = useSortable({ id });
  const style = {
    transform: CSS.Transform.toString(transform),
    // no transition — prevents the CSS settle animation fighting React's re-render on drop
    opacity: isDragging ? 0.4 : 1,
    zIndex: isDragging ? 999 : undefined,
  };
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState(model);
  const commit = () => {
    const trimmed = draft.trim();
    if (trimmed && trimmed !== model) onEdit(trimmed);
    else setDraft(model);
    setEditing(false);
  };

  const handleKeyDown = (e) => {
    if (e.key === "Enter") commit();
    if (e.key === "Escape") { setDraft(model); setEditing(false); }
  };
  const status = health.status || "untested";
  const statusLabel = status === "cooldown"
    ? `Cooldown · ${Math.max(1, Math.ceil((health.cooldownMs || 0) / 1000))}s`
    : status === "working"
      ? `Working${Number.isFinite(Number(health.latencyMs)) ? ` · ${health.latencyMs}ms` : ""}`
      : status === "error" ? "Error" : "Untested";
  const dotClass = status === "cooldown"
    ? "bg-amber-400"
    : status === "working"
      ? "bg-emerald-500"
      : status === "error" ? "bg-red-500" : "bg-gray-400";

  return (
    <div
      ref={setNodeRef}
      style={style}
      className={`group flex min-w-0 items-center gap-1.5 rounded-md px-2 py-1 bg-black/[0.02] hover:bg-black/[0.04] dark:bg-white/[0.02] dark:hover:bg-white/[0.04] transition-colors ${isDragging ? "shadow-md ring-1 ring-primary/30" : ""}`}
    >
      {/* Drag handle */}
      <button
        {...attributes}
        {...listeners}
        type="button"
        className="cursor-grab touch-none p-0.5 rounded text-text-muted hover:text-primary active:cursor-grabbing shrink-0"
        title="Drag to reorder"
      >
        <svg width="16" height="16" viewBox="0 0 24 24" fill="currentColor">
          <circle cx="9" cy="4" r="2"/><circle cx="15" cy="4" r="2"/>
          <circle cx="9" cy="12" r="2"/><circle cx="15" cy="12" r="2"/>
          <circle cx="9" cy="20" r="2"/><circle cx="15" cy="20" r="2"/>
        </svg>
      </button>

      {/* Index badge */}
      <span className="text-[10px] font-medium text-text-muted w-3 text-center shrink-0">{index + 1}</span>

      {/* Inline editable model value */}
      {editing ? (
        <input
          autoFocus
          value={draft}
          onChange={(e) => setDraft(e.target.value)}
          onBlur={commit}
          onKeyDown={handleKeyDown}
          className="min-w-0 flex-1 rounded border border-primary/40 bg-white px-1.5 py-0.5 font-mono text-xs text-text-main outline-none dark:bg-black/20"
        />
      ) : (
        <div
          className="min-w-0 flex-1 cursor-text truncate rounded px-1.5 py-0.5 font-mono text-xs text-text-main hover:bg-black/5 dark:hover:bg-white/5"
          onClick={() => setEditing(true)}
          title="Click to edit"
        >
          {model}
        </div>
      )}

      <span className="inline-flex shrink-0 items-center gap-1 text-[10px] text-text-muted" title={statusLabel}>
        <span className={`size-1.5 rounded-full ${dotClass}`} />
        <span className="hidden sm:inline">{statusLabel}</span>
      </span>

      {/* Priority arrows */}
      <div className="flex shrink-0 items-center gap-0.5">
        <button
          onClick={onMoveUp}
          disabled={isFirst}
          className={`p-0.5 rounded ${isFirst ? "text-text-muted/20 cursor-not-allowed" : "text-text-muted hover:text-primary hover:bg-black/5 dark:hover:bg-white/5"}`}
          title="Move up"
        >
          <span className="material-symbols-outlined text-[12px]">arrow_upward</span>
        </button>
        <button
          onClick={onMoveDown}
          disabled={isLast}
          className={`p-0.5 rounded ${isLast ? "text-text-muted/20 cursor-not-allowed" : "text-text-muted hover:text-primary hover:bg-black/5 dark:hover:bg-white/5"}`}
          title="Move down"
        >
          <span className="material-symbols-outlined text-[12px]">arrow_downward</span>
        </button>
      </div>

      {/* Remove */}
      <button
        onClick={onRemove}
        className="p-0.5 hover:bg-red-500/10 rounded text-text-muted hover:text-red-500 transition-all"
        title="Remove"
      >
        <span className="material-symbols-outlined text-[12px]">close</span>
      </button>
    </div>
  );
}

function ComboFormModal({ isOpen, combo, onClose, onSave, activeProviders, kindFilter = null }) {
  // Initialize state with combo values - key prop on parent handles reset on remount
  const [name, setName] = useState(combo?.name || "");
  const [models, setModels] = useState(combo?.models || []);
  const [strategy, setStrategy] = useState(combo?.strategy || "priority");
  const [stepCount, setStepCount] = useState(Math.max(1, Number(combo?.stepCount) || 1));
  const [showModelSelect, setShowModelSelect] = useState(false);
  const [saving, setSaving] = useState(false);
  const [nameError, setNameError] = useState("");
  const [modelAliases, setModelAliases] = useState({});
  const [targetHealth, setTargetHealth] = useState({});

  const sensors = useSensors(
    useSensor(PointerSensor, { activationConstraint: { distance: 5 } }),
    useSensor(KeyboardSensor, { coordinateGetter: sortableKeyboardCoordinates })
  );

  // Use stable index-based IDs so duplicates and similar names are handled correctly
  const modelItems = models.map((model, i) => ({ uid: `item-${i}`, model }));

  const handleDragEnd = (event) => {
    const { active, over } = event;
    if (over && active.id !== over.id) {
      const oldIndex = modelItems.findIndex((m) => m.uid === active.id);
      const newIndex = modelItems.findIndex((m) => m.uid === over.id);
      if (oldIndex !== -1 && newIndex !== -1) {
        setModels((prev) => arrayMove(prev, oldIndex, newIndex));
      }
    }
  };

  const fetchModalData = async () => {
    try {
      const aliasesRes = await fetch("/api/models/alias");
      if (!aliasesRes.ok) return;
      const aliasesData = await aliasesRes.json();
      setModelAliases(aliasesData.aliases || {});
    } catch (error) {
      console.error("Error fetching modal data:", error);
    }
  };

  useEffect(() => {
    if (isOpen) fetchModalData();
  }, [isOpen]);

  useEffect(() => {
    if (!isOpen) return undefined;
    let active = true;
    let inflight = false;
    const fetchHealth = async () => {
      if (inflight) return;
      if (typeof document !== "undefined" && document.visibilityState !== "visible") return;
      inflight = true;
      try {
        const response = await fetch("/api/combos/health", { cache: "no-store" });
        if (!response.ok) throw new Error(`Failed to fetch combo health: ${response.status}`);
        const data = await response.json();
        if (active) setTargetHealth(data.targets || {});
      } catch (error) {
        console.error("Error fetching combo health:", error);
      } finally {
        inflight = false;
      }
    };
    fetchHealth();
    const timer = setInterval(fetchHealth, 5000);
    const onVisibility = () => {
      if (document.visibilityState === "visible") fetchHealth();
    };
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      active = false;
      clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [isOpen]);

  const validateName = (value) => {
    if (!value.trim()) {
      setNameError("Name is required");
      return false;
    }
    if (!VALID_NAME_REGEX.test(value)) {
      setNameError("Only letters, numbers, -, _ and . allowed");
      return false;
    }
    setNameError("");
    return true;
  };

  const handleNameChange = (e) => {
    const value = e.target.value;
    setName(value);
    if (value) validateName(value);
    else setNameError("");
  };

  const handleAddModel = (model) => {
    setModels((previous) => previous.includes(model.value) ? previous : [...previous, model.value]);
  };

  const handleAddModels = (items) => {
    setModels((previous) => {
      const next = new Set(previous);
      items.forEach((item) => next.add(item.value));
      return [...next];
    });
  };

  const handleDeselectModel = (model) => {
    setModels((previous) => previous.filter((m) => m !== model.value));
  };

  const handleRemoveModel = (index) => {
    setModels(models.filter((_, i) => i !== index));
  };

  const handleMoveUp = (index) => {
    if (index === 0) return;
    const newModels = [...models];
    [newModels[index - 1], newModels[index]] = [newModels[index], newModels[index - 1]];
    setModels(newModels);
  };

  const handleMoveDown = (index) => {
    if (index === models.length - 1) return;
    const newModels = [...models];
    [newModels[index], newModels[index + 1]] = [newModels[index + 1], newModels[index]];
    setModels(newModels);
  };

  const handleSave = async () => {
    if (!validateName(name)) return;
    setSaving(true);
    await onSave({ name: name.trim(), models, strategy, stepCount });
    setSaving(false);
  };

  const isEdit = !!combo;

  return (
    <>
      <Modal
        isOpen={isOpen}
        onClose={onClose}
        title={isEdit ? "Edit Combo" : "Create Combo"}
      >
        <div className="flex flex-col gap-3">
          {/* Name */}
          <div>
            <Input
              label="Combo Name"
              value={name}
              onChange={handleNameChange}
              placeholder="my-combo"
              error={nameError}
            />
            <p className="text-[10px] text-text-muted mt-0.5">
              Only letters, numbers, -, _ and . allowed
            </p>
          </div>

          <div>
            <label className="mb-1 block text-sm font-medium">Routing Strategy</label>
            <select
              value={strategy}
              onChange={(event) => setStrategy(event.target.value)}
              className="w-full rounded-lg border border-border bg-surface px-3 py-2 text-sm text-text-main"
            >
              {COMBO_STRATEGIES.map(([value, label, description]) => (
                <option key={value} value={value}>{label} — {description}</option>
              ))}
            </select>
            {strategy === "round-robin" && (
              <label className="mt-2 flex items-center gap-2 text-xs text-text-muted">
                Requests per target
                <input
                  type="number"
                  min="1"
                  max="100"
                  value={stepCount}
                  onChange={(event) => setStepCount(Math.min(100, Math.max(1, Number(event.target.value) || 1)))}
                  className="w-20 rounded border border-border bg-surface px-2 py-1 text-text-main"
                />
              </label>
            )}
          </div>

          {/* Models */}
          <div>
            <label className="text-sm font-medium mb-1.5 block">Models</label>

            {models.length === 0 ? (
              <div className="text-center py-4 border border-dashed border-black/10 dark:border-white/10 rounded-lg bg-black/[0.01] dark:bg-white/[0.01]">
                <span className="material-symbols-outlined text-text-muted text-xl mb-1">layers</span>
                <p className="text-xs text-text-muted">No models added yet</p>
              </div>
            ) : (
            <DndContext sensors={sensors} collisionDetection={closestCenter} onDragEnd={handleDragEnd} modifiers={[restrictToVerticalAxis, restrictToParentElement]}>
              <SortableContext items={modelItems.map((m) => m.uid)} strategy={verticalListSortingStrategy}>
                <div className="flex max-h-[55vh] min-w-0 flex-col gap-1 overflow-y-auto sm:max-h-[350px]">
                  {modelItems.map(({ uid, model }, index) => (
                    <ModelItem
                      key={uid}
                      id={uid}
                      index={index}
                      model={model}
                      health={targetHealth[model]}
                      isFirst={index === 0}
                      isLast={index === modelItems.length - 1}
                      onEdit={(newVal) => {
                        const updated = [...models];
                        updated[index] = newVal;
                        setModels(updated);
                      }}
                      onMoveUp={() => handleMoveUp(index)}
                      onMoveDown={() => handleMoveDown(index)}
                      onRemove={() => handleRemoveModel(index)}
                    />
                  ))}
                </div>
              </SortableContext>
            </DndContext>
            )}

            {/* Add Model button */}
            <button
              onClick={() => setShowModelSelect(true)}
              className="w-full mt-2 py-2 border border-dashed border-black/10 dark:border-white/10 rounded-lg text-xs text-primary font-medium hover:text-primary hover:border-primary/50 transition-colors flex items-center justify-center gap-1"
            >
              <span className="material-symbols-outlined text-[16px]">add</span>
              Add Model
            </button>
          </div>

          {/* Actions */}
          <div className="flex flex-col gap-2 pt-1 sm:flex-row">
            <Button onClick={onClose} variant="ghost" fullWidth size="sm">
              Cancel
            </Button>
            <Button
              onClick={handleSave}
              fullWidth
              size="sm"
              disabled={!name.trim() || !!nameError || saving}
            >
              {saving ? "Saving..." : isEdit ? "Save" : "Create"}
            </Button>
          </div>
        </div>
      </Modal>

      {/* Model Select Modal */}
      <ModelSelectModal
        isOpen={showModelSelect}
        onClose={() => setShowModelSelect(false)}
        onSelect={handleAddModel}
        onDeselect={handleDeselectModel}
        activeProviders={activeProviders}
        modelAliases={modelAliases}
        title="Add Model to Combo"
        kindFilter={kindFilter}
        addedModelValues={models}
        closeOnSelect={false}
        comboPicker
        currentComboName={combo?.name || ""}
        onSelectMany={handleAddModels}
      />
    </>
  );
}
