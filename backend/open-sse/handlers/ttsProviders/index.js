// TTS provider registry
import googleTts from "./googleTts.js";
import edgeTts, { fetchEdgeTtsVoices } from "./edgeTts.js";
import localDevice, { fetchLocalDeviceVoices } from "./localDevice.js";
import elevenlabs, { fetchElevenLabsVoices } from "./elevenlabs.js";
import openai from "./openai.js";
import openrouter from "./openrouter.js";
import gemini, { fetchGeminiVoices } from "./gemini.js";
import { FORMAT_HANDLERS } from "./genericFormats.js";
import { parseModelVoice } from "./_base.js";
import { buildCompatibleSpeechUrl } from "../../../src/lib/net/compatibleUrl.js";

// Special providers with custom synthesize() logic
const SPECIAL_ADAPTERS = {
  "google-tts": googleTts,
  "edge-tts": edgeTts,
  "local-device": localDevice,
  elevenlabs,
  openai,
  openrouter,
  gemini,
};

const compatTtsAdapter = {
  async synthesize(text, model, credentials, _responseFormat = "mp3", extra = {}) {
    const apiKey = credentials?.apiKey || credentials?.accessToken;
    const rawBaseUrl = credentials?.providerSpecificData?.baseUrl || credentials?.baseUrl || "https://api.openai.com/v1";
    const url = buildCompatibleSpeechUrl(rawBaseUrl);
    if (!url) throw new Error("Invalid base URL for compatible TTS provider");

    const headers = { "Content-Type": "application/json" };
    if (apiKey) headers["Authorization"] = `Bearer ${apiKey}`;

    const raw = String(model || "").trim();
    const parts = raw.split("/").filter(Boolean);
    const modelId = raw || "tts-1";
    const voice = extra?.voice || (parts.length === 2 ? parts[1] : "alloy");

    const res = await fetch(url, {
      method: "POST",
      headers,
      body: JSON.stringify({
        model: modelId,
        voice,
        input: text,
        ...(extra?.language ? { language: extra.language } : {}),
      }),
    });

    if (!res.ok) {
      const errTxt = await res.text().catch(() => "");
      let msg = errTxt || `TTS failed (${res.status})`;
      try {
        const j = JSON.parse(errTxt);
        msg = j?.error?.message || j?.error || j?.message || msg;
      } catch {}
      throw new Error(typeof msg === "string" ? msg : JSON.stringify(msg));
    }

    const ct = (res.headers.get("content-type") || "").toLowerCase();
    if (ct.includes("application/json")) {
      const j = await res.json();
      if (j?.audio) return { base64: j.audio, format: j.format || "mp3" };
      if (j?.b64_json) return { base64: j.b64_json, format: j.format || "mp3" };
      throw new Error(j?.error?.message || "Unexpected JSON response from TTS provider");
    }

    const buf = await res.arrayBuffer();
    const format = ct.includes("wav") ? "wav" : ct.includes("opus") ? "opus" : "mp3";
    return { base64: Buffer.from(buf).toString("base64"), format };
  },
};

export function getTtsAdapter(provider) {
  if (SPECIAL_ADAPTERS[provider]) return SPECIAL_ADAPTERS[provider];
  if (provider?.startsWith?.("openai-compatible-") || provider?.startsWith?.("anthropic-compatible-")) {
    return compatTtsAdapter;
  }
  return null;
}

// Generic config-driven dispatcher (uses ttsConfig.format)
export async function synthesizeViaConfig(provider, text, model, credentials) {
  const { AI_PROVIDERS } = await import("@/shared/constants/providers");
  const cfg = AI_PROVIDERS[provider]?.ttsConfig;
  if (!cfg) return null;
  const handler = FORMAT_HANDLERS[cfg.format];
  if (!handler) return null;
  const apiKey = credentials?.apiKey;
  if (cfg.authType !== "none" && !apiKey) throw new Error(`${provider} API key required`);
  const defaultModel = cfg.models?.[0]?.id || "";
  const { modelId, voiceId } = parseModelVoice(model, defaultModel, "", cfg.models || []);
  return handler({ baseUrl: cfg.baseUrl, apiKey, text, modelId, voiceId });
}

// Voice fetchers (used by /api/media-providers/tts/voices route)
export const VOICE_FETCHERS = {
  "edge-tts": fetchEdgeTtsVoices,
  "local-device": fetchLocalDeviceVoices,
  elevenlabs: fetchElevenLabsVoices,
  gemini: fetchGeminiVoices,
};

// Re-export for backward compat
export { fetchEdgeTtsVoices, fetchLocalDeviceVoices, fetchElevenLabsVoices, fetchGeminiVoices };
