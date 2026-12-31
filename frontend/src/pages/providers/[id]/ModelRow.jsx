import PropTypes from "prop-types";
import { Link } from "react-router-dom";
import { classifyModelTestState } from "@/shared/utils/modelTestStatus";

const KIND_BADGES = {
  image: { label: "IMAGE", cls: "text-purple-400 bg-purple-500/10" },
  video: { label: "VIDEO", cls: "text-orange-400 bg-orange-500/10" },
  tts: { label: "TTS", cls: "text-emerald-400 bg-emerald-500/10" },
  stt: { label: "STT", cls: "text-cyan-400 bg-cyan-500/10" },
  embedding: { label: "EMBED", cls: "text-indigo-400 bg-indigo-500/10" },
  search: { label: "SEARCH", cls: "text-amber-400 bg-amber-500/10" },
  imagetotext: { label: "VISION", cls: "text-pink-400 bg-pink-500/10" },
};

function testerKind(type) {
  const k = String(type || "llm").toLowerCase();
  if (k === "imagetotext" || k === "vision") return "imageToText";
  if (k === "chat") return "llm";
  return k;
}

export default function ModelRow({
  model,
  fullModel,
  alias,
  copied,
  onCopy,
  testStatus,
  testDetail,
  isCustom,
  isFree,
  onDeleteAlias,
  onTest,
  isTesting,
  onDisable,
}) {
  const semantic = classifyModelTestState(testDetail || testStatus, { isTesting: Boolean(isTesting) });
  const borderColor = semantic.borderClass;
  const kindKey = String(model?.type || "llm").toLowerCase();
  const kindMeta = KIND_BADGES[kindKey] || null;
  const testerHref = `/dashboard/model-tester?model=${encodeURIComponent(fullModel)}&kind=${encodeURIComponent(testerKind(kindKey))}`;
  const inlineError = (semantic.isConfirmedFailure || semantic.isAuthQuota || semantic.isInconclusive)
    ? (testDetail?.errorMessage || testDetail?.verdictNote || "")
    : "";
  const canRetry = !isTesting && onTest && (semantic.isConfirmedFailure || semantic.isAuthQuota || semantic.isInconclusive);

  return (
    <div className={`group w-full min-w-0 max-w-full rounded-lg border px-3 py-2 ${borderColor} hover:bg-sidebar/50`}>
      <div className="flex min-w-0 items-center gap-2">
        <span
          className={`material-symbols-outlined shrink-0 text-base ${semantic.semanticState === "untested" && !isTesting ? "text-text-muted" : semantic.textClass} ${semantic.isSpinning ? "motion-safe:animate-spin" : ""}`}
          aria-label={semantic.ariaLabel}
          title={semantic.ariaLabel}
        >
          {semantic.semanticState === "untested" && !isTesting ? "smart_toy" : semantic.icon}
        </span>
        <div className="flex min-w-0 flex-1 flex-col gap-1">
          <div className="flex min-w-0 items-center gap-1.5">
            <code className="min-w-0 flex-1 truncate rounded bg-sidebar px-1.5 py-0.5 font-mono text-xs text-text-muted" title={fullModel}>
              {fullModel}
            </code>
            {semantic.semanticState !== "untested" && (
              <span className={`shrink-0 rounded px-1.5 py-0.5 text-[9px] font-semibold ${semantic.bgClass} ${semantic.textClass}`}>
                {semantic.label}
              </span>
            )}
            {kindMeta && (
              <span className={`shrink-0 rounded px-1.5 py-0.5 text-[9px] font-bold ${kindMeta.cls}`}>
                {kindMeta.label}
              </span>
            )}
            {isFree && (
              <span className="shrink-0 rounded bg-green-500/10 px-1.5 py-0.5 text-[9px] font-bold text-green-500">
                FREE
              </span>
            )}
          </div>
          {model.name && <span className="truncate pl-1 text-[9px] italic text-text-muted/70">{model.name}</span>}
          {inlineError && (
            <div className="flex items-center gap-2 pl-1 min-w-0">
              <span className={`truncate text-[10px] ${semantic.textClass}`} title={inlineError}>
                {inlineError}
              </span>
              {canRetry && (
                <button
                  type="button"
                  onClick={onTest}
                  className="shrink-0 text-[10px] font-medium text-primary hover:underline"
                >
                  Retry
                </button>
              )}
            </div>
          )}
        </div>
        <div className="flex shrink-0 items-center gap-0.5">
          {onTest && (
            <button
              onClick={onTest}
              disabled={isTesting}
              title={isTesting ? "Testing..." : "Quick health check"}
              className={`rounded p-1 text-text-muted transition-opacity hover:bg-sidebar hover:text-primary ${isTesting ? "opacity-100 text-blue-500" : "opacity-80 sm:group-hover:opacity-100"}`}
            >
              <span className={`material-symbols-outlined text-sm ${isTesting ? "motion-safe:animate-spin" : ""}`}>
                {isTesting ? "progress_activity" : "science"}
              </span>
            </button>
          )}
          <Link
            to={testerHref}
            title="Test in Model Tester"
            className="rounded p-1 text-text-muted transition-colors hover:bg-sidebar hover:text-primary"
          >
            <span className="material-symbols-outlined text-sm">biotech</span>
          </Link>
          <button
            onClick={() => onCopy(fullModel, `model-${model.id}`)}
            title={copied === `model-${model.id}` ? "Copied!" : "Copy"}
            className="rounded p-1 text-text-muted hover:bg-sidebar hover:text-primary"
          >
            <span className="material-symbols-outlined text-sm">
              {copied === `model-${model.id}` ? "check" : "content_copy"}
            </span>
          </button>
          {isCustom ? (
            <button
              onClick={onDeleteAlias}
              className="rounded p-1 text-text-muted transition-colors hover:bg-red-500/10 hover:text-red-500"
              title="Remove custom model"
            >
              <span className="material-symbols-outlined text-sm">close</span>
            </button>
          ) : onDisable ? (
            <button
              onClick={onDisable}
              className="rounded p-1 text-text-muted transition-colors hover:bg-red-500/10 hover:text-red-500"
              title="Disable this model"
            >
              <span className="material-symbols-outlined text-sm">close</span>
            </button>
          ) : null}
        </div>
      </div>
    </div>
  );
}

ModelRow.propTypes = {
  model: PropTypes.shape({
    id: PropTypes.string.isRequired,
    name: PropTypes.string,
    type: PropTypes.string,
  }).isRequired,
  fullModel: PropTypes.string.isRequired,
  alias: PropTypes.string,
  copied: PropTypes.string,
  onCopy: PropTypes.func.isRequired,
  testStatus: PropTypes.string,
  testDetail: PropTypes.object,
  isCustom: PropTypes.bool,
  isFree: PropTypes.bool,
  onDeleteAlias: PropTypes.func,
  onTest: PropTypes.func,
  isTesting: PropTypes.bool,
  onDisable: PropTypes.func,
};
