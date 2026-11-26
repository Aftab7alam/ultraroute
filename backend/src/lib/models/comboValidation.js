import { getCombos, getDisabledModels, getBlockedModels } from "../db/index.js";
import { isModelBlocked, isModelHidden, splitModelRef } from "./eligibility.js";

export const COMBO_STRATEGIES = new Set([
  "priority",
  "fill-first",
  "round-robin",
  "least-used",
  "lkgp",
  "fastest",
  "free-first",
  "random",
]);

export function normalizeComboStrategy(strategy) {
  if (strategy === "fallback") return "priority";
  if (strategy === "round-robin") return "round-robin";
  return COMBO_STRATEGIES.has(strategy) ? strategy : null;
}

export function validateComboFields(data, { partial = false } = {}) {
  if (!partial || Object.prototype.hasOwnProperty.call(data, "models")) {
    if (!Array.isArray(data.models) || data.models.some((model) => typeof model !== "string" || !model.trim())) {
      return "Models must be an array of non-empty strings";
    }
  }
  if (data.strategy !== undefined && !normalizeComboStrategy(data.strategy)) {
    return `Strategy must be one of: ${[...COMBO_STRATEGIES].join(", ")}`;
  }
  if (data.stepCount !== undefined &&
      (!Number.isSafeInteger(data.stepCount) || data.stepCount < 1)) {
    return "stepCount must be a positive integer";
  }
  return null;
}

export function validateComboGraph({ combos = [], proposed, blocked = {}, disabled = {} }) {
  const byName = new Map(combos.map((combo) => [combo.name, combo]));
  byName.set(proposed.name, { ...(byName.get(proposed.name) || {}), ...proposed });
  if (proposed.id) {
    const old = combos.find((combo) => combo.id === proposed.id);
    if (old && old.name !== proposed.name) byName.delete(old.name);
  }

  const visited = new Set();
  const active = new Set();
  const checkCombo = (comboName) => {
    if (active.has(comboName)) return `Combo reference cycle detected at "${comboName}"`;
    if (visited.has(comboName)) return null;
    const combo = byName.get(comboName);
    if (!combo) return null;
    active.add(comboName);
    for (const ref of combo.models || []) {
      if (typeof ref !== "string" || !ref.trim()) return `Combo "${comboName}" contains an invalid model reference`;
      const nested = !ref.includes("/") ? byName.get(ref) : null;
      if (nested) {
        const error = checkCombo(nested.name);
        if (error) return error;
        continue;
      }

      const { alias, id: modelId } = splitModelRef(ref);
      if (isModelBlocked(alias, modelId, alias, blocked)) {
        return `Model "${ref}" is blocked and cannot be added to a combo`;
      }
      if (isModelHidden(alias, modelId, alias, disabled)) {
        return `Model "${ref}" is disabled and cannot be added to a combo`;
      }
    }
    active.delete(comboName);
    visited.add(comboName);
    return null;
  };
  return checkCombo(proposed.name);
}

/**
 * Validate the prospective combo graph and all model leaves using one read of
 * the combo and restriction stores. Bare refs matching a combo name are edges.
 */
export async function validateComboMembers({ id = null, name, models }) {
  const [combos, disabled, blocked] = await Promise.all([
    getCombos(),
    getDisabledModels(),
    getBlockedModels(),
  ]);
  return validateComboGraph({
    combos,
    blocked,
    disabled,
    proposed: { id, name, models },
  });
}
