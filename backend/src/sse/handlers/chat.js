import "open-sse/index.js";

import {
  getProviderCredentials,
  markAccountUnavailable,
  clearAccountError,
  extractApiKey,
} from "../services/auth.js";
import { authorizeClientRequest, hasInternalToken } from "../services/clientAccess.js";
import { INTERNAL_PROBE_HEADER, PROBE_ATTR_HEADERS, PROBE_PIN_HEADER } from "../../lib/models/kindProbes.js";
import { cacheClaudeHeaders } from "open-sse/utils/claudeHeaderCache.js";
import { getSettings, getComboByName } from "../../lib/localDb.js";
import { getModelInfo, getComboModels } from "../services/model.js";
import { handleChatCore } from "open-sse/handlers/chatCore.js";
import { errorResponse, unavailableResponse } from "open-sse/utils/error.js";
import { handleComboChat } from "open-sse/services/combo.js";
import { handleBypassRequest } from "open-sse/utils/bypassHandler.js";
import { HTTP_STATUS } from "open-sse/config/runtimeConfig.js";
import { detectFormatByEndpoint } from "open-sse/translator/formats.js";
import * as log from "../utils/logger.js";
import { updateProviderCredentials, checkAndRefreshToken } from "../services/tokenRefresh.js";
import { getProjectIdForConnection } from "open-sse/services/projectId.js";
import { getEligibleComboModels, isModelBlocked, loadBlocks } from "../../lib/models/eligibility.js";
import { PROVIDER_ID_TO_ALIAS } from "open-sse/config/providerModels.js";
import { normalizeComboStrategy } from "../../lib/models/comboValidation.js";

// Attach attribution headers to a probe response so pingModelByKind can name
// the connection and upstream model that produced the verdict.
function applyProbeAttribution(response, isProbe, meta) {
  if (!isProbe || !response?.headers || !meta) return response;
  const entries = Object.entries({
    [PROBE_ATTR_HEADERS.connectionId]: meta.connectionId,
    [PROBE_ATTR_HEADERS.connectionName]: meta.connectionName,
    [PROBE_ATTR_HEADERS.upstreamModel]: meta.upstreamModel,
  }).filter(([, value]) => value !== undefined && value !== null && value !== "");
  if (entries.length === 0) return response;
  try {
    for (const [key, value] of entries) response.headers.set(key, String(value));
    return response;
  } catch {
    try {
      const headers = new Headers(response.headers);
      for (const [key, value] of entries) headers.set(key, String(value));
      return new Response(response.body, {
        status: response.status,
        statusText: response.statusText,
        headers,
      });
    } catch {
      return response;
    }
  }
}

async function getComboRoutingConfig(comboName, settings) {
  const combo = await getComboByName(comboName);
  const legacyStrategy = settings.comboStrategies?.[comboName]?.fallbackStrategy;
  const legacyStrategyValue = normalizeComboStrategy(legacyStrategy);
  const storedStrategy = normalizeComboStrategy(combo?.strategy);
  const globalStrategy = normalizeComboStrategy(settings.comboStrategy);
  const strategy = legacyStrategyValue
    || (storedStrategy && storedStrategy !== "priority" ? storedStrategy : null)
    || (globalStrategy && globalStrategy !== "priority" ? globalStrategy : null)
    || storedStrategy
    || globalStrategy
    || "priority";
  const legacyRoundRobin = legacyStrategy === "round-robin" || settings.comboStrategy === "round-robin";
  const stepCount = Number(
    settings.comboStrategies?.[comboName]?.stepCount
      ?? settings.comboStrategies?.[comboName]?.stickyLimit
      ?? (legacyRoundRobin ? settings.comboStickyRoundRobinLimit : undefined)
      ?? combo?.stepCount
      ?? settings.comboStickyRoundRobinLimit
      ?? 1
  );
  return { strategy, stepCount: Number.isInteger(stepCount) && stepCount > 0 ? stepCount : 1 };
}

async function filterComboCandidates(models, comboName) {
  try {
    const { eligible, blocked } = await getEligibleComboModels(models);
    if (blocked.length > 0) {
      log.warn("COMBO", `"${comboName}" skipping disabled models: ${blocked.join(", ")}`);
    }
    if (eligible.length === 0) {
      return {
        response: errorResponse(HTTP_STATUS.FORBIDDEN, `Combo "${comboName}" is unavailable: all ${models.length} model(s) are disabled. Re-enable a model on the Models page.`),
      };
    }
    return { models: eligible };
  } catch (error) {
    log.error("COMBO", `Could not verify disabled models for "${comboName}"`, { error: error?.message || String(error) });
    return {
      response: errorResponse(HTTP_STATUS.SERVICE_UNAVAILABLE, "Could not verify disabled models for this combo. Please retry."),
    };
  }
}

/**
 * Handle chat completion request
 * Supports: OpenAI, Claude, Gemini, OpenAI Responses API formats
 * Format detection and translation handled by translator
 */
export async function handleChat(request, clientRawRequest = null) {
  let body;
  try {
    body = await request.json();
  } catch {
    log.warn("CHAT", "Invalid JSON body");
    return errorResponse(HTTP_STATUS.BAD_REQUEST, "Invalid JSON body");
  }

  // Build clientRawRequest for logging (if not provided)
  if (!clientRawRequest) {
    const url = new URL(request.url);
    clientRawRequest = {
      endpoint: url.pathname,
      body,
      headers: Object.fromEntries(request.headers.entries())
    };
  }
  cacheClaudeHeaders(clientRawRequest.headers);

  // Log request endpoint and model
  const url = new URL(request.url);
  const modelStr = body.model;

  // Count messages (support both messages[] and input[] formats)
  const msgCount = body.messages?.length || body.input?.length || 0;
  const toolCount = body.tools?.length || 0;
  const effort = body.reasoning_effort || body.reasoning?.effort || null;
  log.request("POST", `${url.pathname} | ${modelStr} | ${msgCount} msgs${toolCount ? ` | ${toolCount} tools` : ""}${effort ? ` | effort=${effort}` : ""}`);

  // Log API key (masked)
  const authHeader = request.headers?.["authorization"] ?? request.headers?.get?.("Authorization");
  const apiKey = extractApiKey(request);
  if (authHeader && apiKey) {
    const masked = log.maskKey(apiKey);
    log.debug("AUTH", `API Key: ${masked}`);
  } else {
    log.debug("AUTH", "No API key provided (local mode)");
  }

  // Enforce API key if enabled in settings. First-party dashboard surfaces
  // (Playground) authenticate with the dashboard session cookie instead.
  const settings = await getSettings();
  // Internal model probes ask for an untransformed request so gateway-side
  // rewriting (RTK, caveman, naming filters, forced thinking) cannot turn a
  // healthy model into a false failure.
  const headerValue = (name) =>
    request?.headers?.[name] ?? request?.headers?.get?.(name) ?? null;
  const probeHeader = headerValue(INTERNAL_PROBE_HEADER);
  const isProbe = !!probeHeader && await hasInternalToken(request);
  // A probe may pin the account it tests ("Test on this connection").
  const pinnedConnectionId = isProbe ? headerValue(PROBE_PIN_HEADER) : null;
  const access = await authorizeClientRequest(request, apiKey, settings);
  if (!access.allowed) {
    log.warn("AUTH", `${access.message} (requireApiKey=true)`);
    return errorResponse(HTTP_STATUS.UNAUTHORIZED, access.message);
  }
  if (access.via === "dashboard-session") {
    log.debug("AUTH", "Authorized by dashboard session");
  }

  if (!modelStr) {
    log.warn("CHAT", "Missing model");
    return errorResponse(HTTP_STATUS.BAD_REQUEST, "Missing model");
  }

  // Bypass naming/warmup requests before combo rotation to avoid wasting rotation slots
  const userAgent = request?.headers?.get("user-agent") || "";
  const bypassResponse = handleBypassRequest(body, modelStr, userAgent, !!settings.ccFilterNaming);
  if (bypassResponse) return bypassResponse.response || bypassResponse;

  // Check if model is a combo (has multiple models with fallback)
  const comboModels = await getComboModels(modelStr);
  if (comboModels) {
    const filteredCombo = await filterComboCandidates(comboModels, modelStr);
    if (filteredCombo.response) return filteredCombo.response;
    const eligibleModels = filteredCombo.models;
    // Check for combo-specific strategy first, fallback to global
    const { strategy: comboStrategy, stepCount } = await getComboRoutingConfig(modelStr, settings);
    log.info("CHAT", `Combo "${modelStr}" with ${eligibleModels.length} models (strategy: ${comboStrategy}, step: ${stepCount})`);
    return handleComboChat({
      body,
      models: eligibleModels,
      handleSingleModel: (b, m) => handleSingleModelChat(b, m, clientRawRequest, request, apiKey, { isProbe, pinnedConnectionId }),
      log,
      comboName: modelStr,
      comboStrategy,
      stepCount
    });
  }

  // Single model request
  return handleSingleModelChat(body, modelStr, clientRawRequest, request, apiKey, { isProbe, pinnedConnectionId });
}

/**
 * Handle single model chat request
 */
async function handleSingleModelChat(body, modelStr, clientRawRequest = null, request = null, apiKey = null, probe = {}) {
  // Probe context is computed once in handleChat (it needs the original
  // request headers) and threaded through every single-model path, including
  // combos. Defaults keep non-probe callers working unchanged.
  const { isProbe = false, pinnedConnectionId = null } = probe;
  const modelInfo = await getModelInfo(modelStr);

  // If provider is null, this might be a combo name - check and handle
  if (!modelInfo.provider) {
    const comboModels = await getComboModels(modelStr);
    if (comboModels) {
      const filteredCombo = await filterComboCandidates(comboModels, modelStr);
      if (filteredCombo.response) return filteredCombo.response;
      const eligibleModels = filteredCombo.models;
      const chatSettings = await getSettings();
      // Check for combo-specific strategy first, fallback to global
      const { strategy: comboStrategy, stepCount } = await getComboRoutingConfig(modelStr, chatSettings);
      log.info("CHAT", `Combo "${modelStr}" with ${eligibleModels.length} models (strategy: ${comboStrategy}, step: ${stepCount})`);
      return handleComboChat({
        body,
        models: eligibleModels,
        handleSingleModel: (b, m) => handleSingleModelChat(b, m, clientRawRequest, request, apiKey, { isProbe, pinnedConnectionId }),
        log,
        comboName: modelStr,
        comboStrategy,
        stepCount
      });
    }
    log.warn("CHAT", "Invalid model format", { model: modelStr });
    return errorResponse(HTTP_STATUS.BAD_REQUEST, "Invalid model format");
  }

  const { provider, model } = modelInfo;

  // Debug trace: requested vs resolved routing (no secrets — ids only).
  // Proves which provider/model actually serve the request and whether any
  // fallback to another connection happened.
  log.info("ROUTING", `requested=${modelStr} resolved=${provider}/${model}`);

  // Hard-disabled (blocked) models are rejected here — single choke point for
  // direct API calls, Playground, Model Test, and per-model combo execution.
  // Never fall through to another model as a silent replacement.
  try {
    const blocks = await loadBlocks();
    const alias = PROVIDER_ID_TO_ALIAS[provider] || provider;
    if (isModelBlocked(provider, model, alias, blocks)) {
      log.warn("BLOCKED", `Rejected request for disabled model: ${provider}/${model}`);
      return errorResponse(HTTP_STATUS.FORBIDDEN, `Model ${alias}/${model} is disabled and cannot receive requests. Re-enable it on the Models page.`);
    }
  } catch { /* on lookup failure, allow the request through */ }

  // Extract userAgent from request
  const userAgent = request?.headers?.get("user-agent") || "";

  // Try with available accounts (fallback on errors)
  const excludeConnectionIds = new Set();
  let lastError = null;
  let lastStatus = null;

  while (true) {
    // Probes pin connection selection to fill-first so the same test twice
    // gives the same verdict instead of rotating through accounts. An explicit
    // pin from "Test on this connection" wins over the strategy.
    const credentials = await getProviderCredentials(
      provider,
      excludeConnectionIds,
      model,
      isProbe
        ? { strategy: "fill-first", ...(pinnedConnectionId ? { preferredConnectionId: pinnedConnectionId } : {}) }
        : {}
    );

    // All accounts unavailable
    if (!credentials || credentials.allRateLimited) {
      if (credentials?.allRateLimited) {
        const errorMsg = lastError || credentials.lastError || "Unavailable";
        const status = lastStatus || Number(credentials.lastErrorCode) || HTTP_STATUS.SERVICE_UNAVAILABLE;
        log.warn("CHAT", `[${provider}/${model}] ${errorMsg} (${credentials.retryAfterHuman})`);
        return unavailableResponse(status, `[${provider}/${model}] ${errorMsg}`, credentials.retryAfter, credentials.retryAfterHuman);
      }
      if (excludeConnectionIds.size === 0) {
        log.warn("AUTH", `No active credentials for provider: ${provider}`);
        return applyProbeAttribution(
          errorResponse(HTTP_STATUS.NOT_FOUND, `No active credentials for provider: ${provider}`),
          isProbe,
          { upstreamModel: `${provider}/${model}` }
        );
      }
      log.warn("CHAT", "No more accounts available", { provider });
      return applyProbeAttribution(
        errorResponse(lastStatus || HTTP_STATUS.SERVICE_UNAVAILABLE, lastError || "All accounts unavailable"),
        isProbe,
        { upstreamModel: `${provider}/${model}` }
      );
    }

    // Log account selection
    log.info("AUTH", `\x1b[32mUsing ${provider} account: ${credentials.connectionName}\x1b[0m`);

    const refreshedCredentials = await checkAndRefreshToken(provider, credentials);

    // Ensure real project ID is available for providers that need it (P0 fix: cold miss)
    if ((provider === "antigravity" || provider === "gemini-cli") && !refreshedCredentials.projectId) {
      const pid = await getProjectIdForConnection(credentials.connectionId, refreshedCredentials.accessToken);
      if (pid) {
        refreshedCredentials.projectId = pid;
        // Persist to DB in background so subsequent requests have it immediately
        updateProviderCredentials(credentials.connectionId, { projectId: pid }).catch(() => { });
      }
    }

    // Use shared chatCore
    const chatSettings = await getSettings();
    const providerThinking = isProbe ? null : ((chatSettings.providerThinking || {})[provider] || null);
    const result = await handleChatCore({
      body: { ...body, model: `${provider}/${model}` },
      modelInfo: { provider, model },
      credentials: refreshedCredentials,
      log,
      clientRawRequest,
      connectionId: credentials.connectionId,
      userAgent,
      apiKey,
      ccFilterNaming: isProbe ? false : !!chatSettings.ccFilterNaming,
      rtkEnabled: isProbe ? false : !!chatSettings.rtkEnabled,
      cavemanEnabled: isProbe ? false : !!chatSettings.cavemanEnabled,
      cavemanLevel: chatSettings.cavemanLevel || "full",
      providerThinking,
      // Detect source format by endpoint + body
      sourceFormatOverride: request?.url ? detectFormatByEndpoint(new URL(request.url).pathname, body) : null,
      onCredentialsRefreshed: async (newCreds) => {
        await updateProviderCredentials(credentials.connectionId, {
          ...newCreds,
          existingProviderSpecificData: credentials.providerSpecificData,
          testStatus: "active"
        });
      },
      onRequestSuccess: async () => {
        await clearAccountError(credentials.connectionId, credentials, model);
      }
    });

    if (result.success) {
      return applyProbeAttribution(result.response, isProbe, {
        connectionId: credentials.connectionId,
        connectionName: credentials.connectionName,
        upstreamModel: `${provider}/${model}`,
      });
    }

    // Mark account unavailable (auto-calculates cooldown with exponential backoff, or precise resetsAtMs)
    const { shouldFallback } = await markAccountUnavailable(credentials.connectionId, result.status, result.error, provider, model, result.resetsAtMs);

    if (shouldFallback && !pinnedConnectionId) {
      log.warn("AUTH", `Account ${credentials.connectionName} unavailable (${result.status}), trying fallback (same provider ${provider}, same model ${model})`);
      excludeConnectionIds.add(credentials.connectionId);
      lastError = result.error;
      lastStatus = result.status;
      continue;
    }

    return applyProbeAttribution(result.response, isProbe, {
      connectionId: credentials.connectionId,
      connectionName: credentials.connectionName,
      upstreamModel: `${provider}/${model}`,
    });
  }
}
