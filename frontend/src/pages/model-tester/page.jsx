import { useState, useEffect, useMemo, useCallback, useRef } from "react";
import { useSearchParams, Link } from "react-router-dom";
import { Card, Button } from "@/shared/components";
import { AI_PROVIDERS, getProviderAlias } from "@/shared/constants/providers";
import { cachedJson, invalidateCache } from "@/shared/utils/cachedJson";
import { buildActiveModelCatalog, normalizeProviderKey } from "@/shared/utils/activeModelCatalog";
import { modelPrimaryLabel } from "@/shared/utils/modelDisplay";
import { classifyModelTestState } from "@/shared/utils/modelTestStatus";
import ModelBatchTest from "@/pages/providers/components/ModelBatchTest";

const TABS = [
  { id: "image",       label: "Text to Image",  icon: "brush",             badgeCls: "text-purple-400 bg-purple-500/10" },
  { id: "video",       label: "Video",          icon: "movie",             badgeCls: "text-orange-400 bg-orange-500/10" },
  { id: "tts",         label: "Speech (TTS)",   icon: "record_voice_over", badgeCls: "text-emerald-400 bg-emerald-500/10" },
  { id: "stt",         label: "Speech-to-Text", icon: "mic",               badgeCls: "text-cyan-400 bg-cyan-500/10" },
  { id: "embedding",   label: "Embedding",      icon: "hub",               badgeCls: "text-indigo-400 bg-indigo-500/10" },
  { id: "imageToText", label: "Vision",         icon: "image_search",      badgeCls: "text-pink-400 bg-pink-500/10" },
  { id: "llm",         label: "Chat / LLM",     icon: "smart_toy",         badgeCls: "text-blue-400 bg-blue-500/10" },
  { id: "search",      label: "Search & Fetch", icon: "travel_explore",    badgeCls: "text-amber-400 bg-amber-500/10" },
  { id: "suite",       label: "Test All Models",icon: "checklist",         badgeCls: "text-primary bg-primary/10" },
];

const SUITE_TYPE_FILTERS = [
  ["all", "All Types"],
  ["image", "Image"],
  ["video", "Video"],
  ["tts", "TTS"],
  ["stt", "STT"],
  ["embedding", "Embedding"],
  ["chat", "Chat / LLM"],
  ["search", "Search"],
];

const DEFAULT_SAMPLE_IMAGE = "https://upload.wikimedia.org/wikipedia/commons/thumb/3/3a/Cat03.jpg/640px-Cat03.jpg";

function normalizeTabKind(raw) {
  const k = String(raw || "").trim();
  const lower = k.toLowerCase();
  if (lower === "chat" || lower === "llm") return "llm";
  if (lower === "imagetotext" || lower === "vision") return "imageToText";
  if (lower === "websearch" || lower === "webfetch" || lower === "search") return "search";
  if (["image", "video", "tts", "stt", "embedding", "suite"].includes(lower)) return lower;
  return "image";
}

function entryMatchesTab(entry, tab) {
  if (tab === "suite") return true;
  if (tab === "llm") return entry.category === "chat";
  if (tab === "imageToText") {
    const k = String(entry.kind || "").toLowerCase();
    return k === "imagetotext" || k === "vision" || entry.category === "chat";
  }
  if (tab === "search") return entry.category === "search";
  return entry.category === tab || String(entry.kind || "").toLowerCase() === tab;
}

function toProbeKind(tabOrCategory) {
  const lower = String(tabOrCategory || "llm").toLowerCase();
  if (lower === "chat" || lower === "llm") return "llm";
  if (lower === "imagetotext" || lower === "vision") return "imagetotext";
  return lower;
}

function toTesterTabFromCategory(entry) {
  const k = String(entry?.kind || "").toLowerCase();
  if (k === "imagetotext" || k === "vision") return "imageToText";
  if (entry?.category === "chat") return "llm";
  if (["image", "video", "tts", "stt", "embedding", "search"].includes(entry?.category)) {
    return entry.category;
  }
  return "llm";
}

// Synthesizes a valid 16kHz 16-bit mono WAV file containing a short 440Hz tone
// so STT endpoints can be verified without needing an external audio file.
function createSampleWavFile() {
  const sampleRate = 16000;
  const durationSec = 0.6;
  const numSamples = Math.floor(sampleRate * durationSec);
  const dataSize = numSamples * 2;
  const buffer = new ArrayBuffer(44 + dataSize);
  const view = new DataView(buffer);

  const writeStr = (offset, str) => {
    for (let i = 0; i < str.length; i += 1) {
      view.setUint8(offset + i, str.charCodeAt(i));
    }
  };

  writeStr(0, "RIFF");
  view.setUint32(4, 36 + dataSize, true);
  writeStr(8, "WAVE");
  writeStr(12, "fmt ");
  view.setUint32(16, 16, true); // PCM chunk size
  view.setUint16(20, 1, true);  // PCM format
  view.setUint16(22, 1, true);  // Mono
  view.setUint32(24, sampleRate, true);
  view.setUint32(28, sampleRate * 2, true);
  view.setUint16(32, 2, true);
  view.setUint16(34, 16, true);
  writeStr(36, "data");
  view.setUint32(40, dataSize, true);

  for (let i = 0; i < numSamples; i += 1) {
    const t = i / sampleRate;
    const envelope = Math.min(1, i / 400) * Math.min(1, (numSamples - i) / 400);
    const sample = Math.sin(2 * Math.PI * 440 * t) * 0.25 * envelope;
    view.setInt16(44 + i * 2, Math.max(-1, Math.min(1, sample)) * 0x7fff, true);
  }

  return new File([buffer], "sample-test-tone.wav", { type: "audio/wav" });
}

function maskLargeStrings(obj) {
  if (!obj || typeof obj !== "object") return obj;
  if (Array.isArray(obj)) return obj.map(maskLargeStrings);
  const out = {};
  for (const [k, v] of Object.entries(obj)) {
    if ((k === "b64_json" || k === "audio" || k === "image") && typeof v === "string" && v.length > 160) {
      out[k] = `<${v.length} chars base64>`;
    } else {
      out[k] = maskLargeStrings(v);
    }
  }
  return out;
}

function resolveMediaUrl(url) {
  const s = String(url || "").trim();
  if (!s) return "";
  if (s.startsWith("data:") || s.startsWith("blob:") || s.startsWith("/")) return s;
  return `/api/media-proxy?url=${encodeURIComponent(s)}`;
}

export default function ModelTesterPage() {
  const [searchParams, setSearchParams] = useSearchParams();
  const initialKind = normalizeTabKind(searchParams.get("kind"));
  const initialModelParam = searchParams.get("model") || "";

  const [activeTab, setActiveTab] = useState(initialKind);
  const [catalogLoading, setCatalogLoading] = useState(true);
  const [catalogError, setCatalogError] = useState("");
  const [connections, setConnections] = useState([]);
  const [providerNodes, setProviderNodes] = useState([]);
  const [customModels, setCustomModels] = useState([]);
  const [syncedModels, setSyncedModels] = useState([]);
  const [modelAliases, setModelAliases] = useState({});
  const [disabledMap, setDisabledMap] = useState({});
  const [blocksMap, setBlocksMap] = useState({});
  const [testResults, setTestResults] = useState({});

  const [selectedModel, setSelectedModel] = useState(initialModelParam);
  const [showAllModelsInDropdown, setShowAllModelsInDropdown] = useState(false);
  const [pinnedConnectionId, setPinnedConnectionId] = useState("");

  // Quick probe state
  const [probing, setProbing] = useState(false);
  const [probeOutput, setProbeOutput] = useState(null);

  // Interactive test run state
  const [running, setRunning] = useState(false);
  const [error, setError] = useState("");
  const [result, setResult] = useState(null);
  const [showRawJson, setShowRawJson] = useState(false);

  // Image fields
  const [imgPrompt, setImgPrompt] = useState("A minimalist futuristic studio lamp on a warm oak desk, soft morning sunlight, photorealistic");
  const [imgSize, setImgSize] = useState("1024x1024");
  const [imgQuality, setImgQuality] = useState("");
  const [imgStyle, setImgStyle] = useState("");
  const [imgCount, setImgCount] = useState(1);
  const [imgFormat, setImgFormat] = useState("json");
  const [imgOutputCodec, setImgOutputCodec] = useState("png");
  const [imgRefUrl, setImgRefUrl] = useState("");
  const [imgMaskUrl, setImgMaskUrl] = useState("");
  const [imgProgress, setImgProgress] = useState(null);
  const [imgPartialB64, setImgPartialB64] = useState("");

  // Video fields
  const [vidPrompt, setVidPrompt] = useState("Slow cinematic aerial pan over emerald coastal cliffs at golden hour");
  const [vidDuration, setVidDuration] = useState(5);
  const [vidResolution, setVidResolution] = useState("720");
  const [vidAspectRatio, setVidAspectRatio] = useState("16:9");
  const [vidImageUrl, setVidImageUrl] = useState("");
  const [vidVideoUrl, setVidVideoUrl] = useState("");

  // TTS fields
  const [ttsInput, setTtsInput] = useState("Hello! This is a quick voice synthesis check through the Ultraroute media gateway.");
  const [ttsVoice, setTtsVoice] = useState("alloy");
  const [ttsFormat, setTtsFormat] = useState("mp3");
  const [ttsSpeed, setTtsSpeed] = useState("1.0");
  const [ttsVoicesCatalog, setTtsVoicesCatalog] = useState([]);

  // STT fields
  const [sttFile, setSttFile] = useState(null);
  const [sttLanguage, setSttLanguage] = useState("");
  const [sttPrompt, setSttPrompt] = useState("");
  const [sttFormat, setSttFormat] = useState("json");
  const [sttTemp, setSttTemp] = useState("");

  // Embedding fields
  const [embInput, setEmbInput] = useState("The quick brown fox jumps over the lazy dog.");
  const [embMultiLine, setEmbMultiLine] = useState(false);
  const [embDimensions, setEmbDimensions] = useState("");

  // Vision fields
  const [visImageUrl, setVisImageUrl] = useState(DEFAULT_SAMPLE_IMAGE);
  const [visPrompt, setVisPrompt] = useState("Describe what is shown in this image concisely.");
  const [visMaxTokens, setVisMaxTokens] = useState(512);

  // LLM fields
  const [llmSystem, setLlmSystem] = useState("You are a concise, helpful assistant.");
  const [llmPrompt, setLlmPrompt] = useState("Reply with a short confirmation and list three key strengths of open standards.");
  const [llmTemp, setLlmTemp] = useState("0.7");
  const [llmMaxTokens, setLlmMaxTokens] = useState(512);
  const [llmStream, setLlmStream] = useState(true);
  const [llmStreamingText, setLlmStreamingText] = useState("");
  const [llmReasoningText, setLlmReasoningText] = useState("");

  // Search & Fetch fields
  const [searchMode, setSearchMode] = useState("search"); // search | fetch
  const [searchQuery, setSearchQuery] = useState("latest open weight image generation models");
  const [searchType, setSearchType] = useState("web");
  const [searchMaxResults, setSearchMaxResults] = useState(5);
  const [fetchUrl, setFetchUrl] = useState("https://example.com");
  const [fetchFormat, setFetchFormat] = useState("markdown");

  // Suite tab filters
  const [suiteType, setSuiteType] = useState("all");
  const [suiteProvider, setSuiteProvider] = useState("connected");
  const [suiteSearch, setSuiteSearch] = useState("");
  const [suiteSingleTesting, setSuiteSingleTesting] = useState([]);
  const [suiteBatchActiveModels, setSuiteBatchActiveModels] = useState([]);
  const objectUrlsRef = useRef([]);

  const registerBlobUrl = (blob) => {
    const u = URL.createObjectURL(blob);
    objectUrlsRef.current.push(u);
    return u;
  };

  useEffect(() => {
    return () => {
      for (const u of objectUrlsRef.current) {
        try { URL.revokeObjectURL(u); } catch {}
      }
    };
  }, []);

  // Sync URL query params if user clicked a model tester link from elsewhere
  useEffect(() => {
    const qModel = searchParams.get("model");
    const qKind = searchParams.get("kind");
    if (qKind) setActiveTab(normalizeTabKind(qKind));
    if (qModel) setSelectedModel(qModel);
  }, [searchParams]);

  const loadCatalog = useCallback(async ({ force = false } = {}) => {
    setCatalogLoading(true);
    setCatalogError("");
    try {
      const bootRes = await cachedJson("/api/models/bootstrap", { force });
      if (!bootRes.ok) {
        setCatalogError(bootRes.data?.error || `Failed to load models catalog (HTTP ${bootRes.status})`);
        return;
      }
      const data = bootRes.data || {};
      setConnections(data.connections || []);
      setProviderNodes(data.nodes || []);
      setCustomModels(data.customModels || []);
      setSyncedModels(data.syncedModels || []);
      setModelAliases(data.aliases || {});
      setDisabledMap(data.disabled || {});
      setBlocksMap(data.blocked || {});
      setTestResults(data.testResults || {});
    } catch (e) {
      console.log("ModelTester load error:", e);
      setCatalogError(e?.message || "Failed to load models catalog");
    } finally {
      setCatalogLoading(false);
    }
  }, []);

  useEffect(() => {
    loadCatalog();
    fetch("/api/media-providers/tts/voices")
      .then((r) => (r.ok ? r.json() : null))
      .then((d) => {
        if (d?.voices && Array.isArray(d.voices)) setTtsVoicesCatalog(d.voices.slice(0, 60));
      })
      .catch(() => {});
    const onChanged = () => {
      invalidateCache("/api/models/bootstrap");
      invalidateCache("/api/models/custom");
      loadCatalog({ force: true });
    };
    window.addEventListener("customModelChanged", onChanged);
    return () => window.removeEventListener("customModelChanged", onChanged);
  }, [loadCatalog]);

  const allEntries = useMemo(() => {
    return buildActiveModelCatalog({
      providerIds: Object.keys(AI_PROVIDERS),
      providerFilter: "all",
      connections,
      providerNodes,
      customModels,
      syncedModels,
      modelAliases,
      testResults,
      disabledMap,
      blocksMap,
    }).filter((e) => !e.disabled && !e.blocked);
  }, [connections, providerNodes, customModels, syncedModels, modelAliases, testResults, disabledMap, blocksMap]);

  const tabModels = useMemo(() => {
    const list = showAllModelsInDropdown
      ? allEntries
      : allEntries.filter((e) => entryMatchesTab(e, activeTab));
    return [...list].sort((a, b) => {
      if (a.hasConnection !== b.hasConnection) return a.hasConnection ? -1 : 1;
      if (a.isCustom !== b.isCustom) return a.isCustom ? -1 : 1;
      return a.fullModel.localeCompare(b.fullModel);
    });
  }, [allEntries, activeTab, showAllModelsInDropdown]);

  // Auto-select first matching connected model when switching tabs if current model isn't compatible
  useEffect(() => {
    if (activeTab === "suite") return;
    if (searchParams.get("model") && selectedModel === searchParams.get("model")) return;
    if (!selectedModel || (!showAllModelsInDropdown && !tabModels.some((m) => m.fullModel === selectedModel))) {
      const preferred = tabModels.find((m) => m.hasConnection) || tabModels[0];
      if (preferred) setSelectedModel(preferred.fullModel);
    }
  }, [activeTab, tabModels, selectedModel, showAllModelsInDropdown, searchParams]);

  // Resolve active connections matching selectedModel's provider prefix
  const matchingConnections = useMemo(() => {
    if (!selectedModel || !selectedModel.includes("/")) return [];
    const prefix = selectedModel.slice(0, selectedModel.indexOf("/"));
    const normPrefix = normalizeProviderKey(prefix);
    const matchedNodeIds = new Set(
      (providerNodes || [])
        .filter((n) => normalizeProviderKey(n.prefix) === normPrefix || normalizeProviderKey(n.id) === normPrefix)
        .map((n) => n.id)
    );
    return (connections || []).filter((c) => {
      if (c.isActive === false) return false;
      const pKey = normalizeProviderKey(c.provider);
      const aliasKey = normalizeProviderKey(getProviderAlias(c.provider));
      const specPrefix = normalizeProviderKey(c.providerSpecificData?.prefix);
      return pKey === normPrefix || aliasKey === normPrefix || specPrefix === normPrefix || matchedNodeIds.has(c.provider);
    });
  }, [selectedModel, connections, providerNodes]);

  useEffect(() => {
    if (pinnedConnectionId && !matchingConnections.some((c) => c.id === pinnedConnectionId)) {
      setPinnedConnectionId("");
    }
  }, [matchingConnections, pinnedConnectionId]);

  const handleSelectTab = (tabId) => {
    setActiveTab(tabId);
    setError("");
    setResult(null);
    setProbeOutput(null);
    setImgProgress(null);
    setImgPartialB64("");
    setLlmStreamingText("");
    setLlmReasoningText("");
  };

  const handleQuickProbe = async () => {
    const modelStr = selectedModel.trim();
    if (!modelStr || probing) return;
    setProbing(true);
    setProbeOutput(null);
    try {
      const res = await fetch("/api/models/test", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          model: modelStr,
          kind: toProbeKind(activeTab),
          includePreview: true,
          ...(pinnedConnectionId ? { connectionId: pinnedConnectionId } : {}),
        }),
      });
      const data = await res.json();
      setProbeOutput(data);
    } catch (e) {
      setProbeOutput({ ok: false, error: e.message || "Network error" });
    } finally {
      setProbing(false);
    }
  };

  const readJsonOrText = async (res) => {
    const text = await res.text();
    const trimmed = text.trim();
    try {
      return trimmed ? JSON.parse(trimmed) : {};
    } catch {
      return { raw: text };
    }
  };

  const buildRequestHeaders = (jsonContent = true) => {
    const headers = {};
    if (jsonContent) headers["Content-Type"] = "application/json";
    if (pinnedConnectionId) {
      headers["x-connection-id"] = pinnedConnectionId;
      headers["x-9r-preferred-connection"] = pinnedConnectionId;
    }
    return headers;
  };

  const handleRunTest = async () => {
    const modelStr = selectedModel.trim();
    if (!modelStr && !(activeTab === "search")) {
      setError("Please select or enter a model ID (e.g. provider/model).");
      return;
    }
    setRunning(true);
    setError("");
    setResult(null);
    setImgProgress(null);
    setImgPartialB64("");
    setLlmStreamingText("");
    setLlmReasoningText("");
    const start = Date.now();

    try {
      if (activeTab === "image") {
        if (!imgPrompt.trim()) { setError("Prompt is required."); return; }
        const wantBinary = imgFormat === "binary";
        const body = {
          model: modelStr,
          prompt: imgPrompt.trim(),
          n: Number(imgCount) || 1,
          ...(imgSize ? { size: imgSize } : {}),
          ...(imgQuality ? { quality: imgQuality } : {}),
          ...(imgStyle ? { style: imgStyle } : {}),
          ...(imgOutputCodec ? { output_format: imgOutputCodec } : {}),
          ...(imgRefUrl.trim() ? { image: imgRefUrl.trim() } : {}),
          ...(imgMaskUrl.trim() ? { mask_image: imgMaskUrl.trim() } : {}),
        };
        const endpoint = `/api/v1/images/generations${wantBinary ? "?response_format=binary" : ""}`;
        const res = await fetch(endpoint, {
          method: "POST",
          headers: buildRequestHeaders(true),
          body: JSON.stringify(body),
        });
        const ctype = res.headers.get("content-type") || "";
        if (!res.ok) {
          const data = await readJsonOrText(res);
          setError(data?.error?.message || data?.error || data?.raw || `HTTP ${res.status}`);
          return;
        }
        if (ctype.startsWith("image/")) {
          const blob = await res.blob();
          const url = registerBlobUrl(blob);
          setResult({ kind: "image", images: [{ url, isBinary: true }], raw: { mime: ctype, sizeBytes: blob.size }, latencyMs: Date.now() - start });
          return;
        }
        if (ctype.includes("text/event-stream") && res.body) {
          const reader = res.body.getReader();
          const decoder = new TextDecoder();
          let buf = "";
          let finalPayload = null;
          while (true) {
            const { done, value } = await reader.read();
            if (done) break;
            buf += decoder.decode(value, { stream: true });
            let sep;
            while ((sep = buf.indexOf("\n\n")) !== -1) {
              const block = buf.slice(0, sep);
              buf = buf.slice(sep + 2);
              let evt = "";
              let dataStr = "";
              for (const line of block.split("\n")) {
                if (line.startsWith("event:")) evt = line.slice(6).trim();
                else if (line.startsWith("data:")) dataStr += line.slice(5).trim();
              }
              if (!dataStr) continue;
              try {
                const payload = JSON.parse(dataStr);
                if (evt === "progress") setImgProgress(payload);
                else if (evt === "partial_image" && payload.b64_json) setImgPartialB64(payload.b64_json);
                else if (evt === "done") finalPayload = payload;
                else if (evt === "error") throw new Error(payload?.message || "Stream error");
              } catch (err) {
                if (evt === "error") throw err;
              }
            }
          }
          const images = (finalPayload?.data || []).map((item) => ({
            url: item.b64_json ? `data:image/png;base64,${item.b64_json}` : item.url,
            directUrl: item.url || null,
            revisedPrompt: item.revised_prompt || null,
          })).filter((i) => i.url);
          setResult({ kind: "image", images, raw: finalPayload || {}, latencyMs: Date.now() - start });
          return;
        }
        const data = await readJsonOrText(res);
        const items = Array.isArray(data?.data) ? data.data : [];
        const images = items.map((item) => ({
          url: item.b64_json ? `data:image/png;base64,${item.b64_json}` : item.url,
          directUrl: item.url || null,
          revisedPrompt: item.revised_prompt || null,
        })).filter((i) => i.url);
        setResult({ kind: "image", images, raw: data, latencyMs: Date.now() - start });
      } else if (activeTab === "video") {
        if (!vidPrompt.trim()) { setError("Prompt is required."); return; }
        const body = {
          model: modelStr,
          prompt: vidPrompt.trim(),
          ...(vidDuration ? { duration: Number(vidDuration) } : {}),
          ...(vidResolution ? { resolution: vidResolution } : {}),
          ...(vidAspectRatio ? { aspect_ratio: vidAspectRatio } : {}),
          ...(vidImageUrl.trim() ? { image_url: vidImageUrl.trim() } : {}),
          ...(vidVideoUrl.trim() ? { video_url: vidVideoUrl.trim() } : {}),
        };
        const res = await fetch("/api/v1/video/generations", {
          method: "POST",
          headers: buildRequestHeaders(true),
          body: JSON.stringify(body),
        });
        const data = await readJsonOrText(res);
        if (!res.ok) {
          setError(data?.error?.message || data?.error || data?.raw || `HTTP ${res.status}`);
          return;
        }
        const items = Array.isArray(data?.data) ? data.data : [];
        const videoUrl = items.find((d) => /\.mp4(\?|$)/i.test(d.url || "") || /\/video\//i.test(d.url || ""))?.url
          || items.find((d) => d?.url)?.url
          || data?.url
          || "";
        setResult({
          kind: "video",
          videoUrl,
          jobId: data?.id || null,
          jobStatus: data?.status || null,
          raw: data,
          latencyMs: Date.now() - start,
        });
      } else if (activeTab === "tts") {
        if (!ttsInput.trim()) { setError("Input text is required."); return; }
        const isJson = ttsFormat === "json";
        const body = {
          model: modelStr,
          input: ttsInput.trim(),
          voice: ttsVoice.trim() || "alloy",
          ...(ttsSpeed && Number(ttsSpeed) > 0 ? { speed: Number(ttsSpeed) } : {}),
        };
        const endpoint = `/api/v1/audio/speech${isJson ? "?response_format=json" : ""}`;
        const res = await fetch(endpoint, {
          method: "POST",
          headers: buildRequestHeaders(true),
          body: JSON.stringify(body),
        });
        if (!res.ok) {
          const data = await readJsonOrText(res);
          setError(data?.error?.message || data?.error || data?.raw || `HTTP ${res.status}`);
          return;
        }
        if (isJson) {
          const data = await readJsonOrText(res);
          const audioSrc = data?.audio
            ? `data:audio/${data.format || "mp3"};base64,${data.audio}`
            : data?.url || "";
          setResult({ kind: "tts", audioSrc, format: data?.format || "mp3", raw: data, latencyMs: Date.now() - start });
        } else {
          const blob = await res.blob();
          const audioSrc = registerBlobUrl(blob);
          setResult({ kind: "tts", audioSrc, format: "mp3", raw: { sizeBytes: blob.size, mime: blob.type || "audio/mpeg" }, latencyMs: Date.now() - start });
        }
      } else if (activeTab === "stt") {
        if (!sttFile) { setError("Upload an audio file or click 'Generate Sample Test WAV' first."); return; }
        const fd = new FormData();
        fd.append("file", sttFile);
        fd.append("model", modelStr);
        if (sttLanguage.trim()) fd.append("language", sttLanguage.trim());
        if (sttPrompt.trim()) fd.append("prompt", sttPrompt.trim());
        if (sttFormat) fd.append("response_format", sttFormat);
        if (sttTemp.trim()) fd.append("temperature", sttTemp.trim());
        const res = await fetch("/api/v1/audio/transcriptions", {
          method: "POST",
          headers: buildRequestHeaders(false),
          body: fd,
        });
        const data = await readJsonOrText(res);
        if (!res.ok) {
          setError(data?.error?.message || data?.error || data?.raw || `HTTP ${res.status}`);
          return;
        }
        setResult({
          kind: "stt",
          transcript: typeof data === "string" ? data : (data?.text ?? data?.raw ?? JSON.stringify(data)),
          raw: data,
          latencyMs: Date.now() - start,
        });
      } else if (activeTab === "embedding") {
        if (!embInput.trim()) { setError("Embedding input is required."); return; }
        const parsedInput = embMultiLine
          ? embInput.split("\n").map((l) => l.trim()).filter(Boolean)
          : embInput.trim();
        const body = { model: modelStr, input: parsedInput };
        const dim = Number(embDimensions);
        if (embDimensions.trim() && Number.isFinite(dim) && dim > 0) body.dimensions = dim;
        const res = await fetch("/api/v1/embeddings", {
          method: "POST",
          headers: buildRequestHeaders(true),
          body: JSON.stringify(body),
        });
        const data = await readJsonOrText(res);
        if (!res.ok) {
          setError(data?.error?.message || data?.error || data?.raw || `HTTP ${res.status}`);
          return;
        }
        const vectors = Array.isArray(data?.data) ? data.data : [];
        setResult({ kind: "embedding", vectors, usage: data?.usage || null, raw: data, latencyMs: Date.now() - start });
      } else if (activeTab === "imageToText") {
        if (!visImageUrl.trim()) { setError("Image URL or uploaded image is required."); return; }
        const body = {
          model: modelStr,
          max_tokens: Number(visMaxTokens) || 512,
          messages: [
            {
              role: "user",
              content: [
                { type: "text", text: visPrompt.trim() || "Describe this image." },
                { type: "image_url", image_url: { url: visImageUrl.trim() } },
              ],
            },
          ],
        };
        const res = await fetch("/api/v1/chat/completions", {
          method: "POST",
          headers: buildRequestHeaders(true),
          body: JSON.stringify(body),
        });
        const data = await readJsonOrText(res);
        if (!res.ok) {
          setError(data?.error?.message || data?.error || data?.raw || `HTTP ${res.status}`);
          return;
        }
        const content = data?.choices?.[0]?.message?.content;
        const text = Array.isArray(content)
          ? content.map((p) => p?.text || "").join("")
          : (content || "");
        setResult({ kind: "imageToText", text, usage: data?.usage || null, raw: data, latencyMs: Date.now() - start });
      } else if (activeTab === "llm") {
        if (!llmPrompt.trim()) { setError("User prompt is required."); return; }
        const messages = [];
        if (llmSystem.trim()) messages.push({ role: "system", content: llmSystem.trim() });
        messages.push({ role: "user", content: llmPrompt.trim() });
        const body = {
          model: modelStr,
          messages,
          stream: llmStream,
          temperature: Number(llmTemp),
          max_tokens: Number(llmMaxTokens) || 512,
        };
        const res = await fetch("/api/v1/chat/completions", {
          method: "POST",
          headers: buildRequestHeaders(true),
          body: JSON.stringify(body),
        });
        if (!res.ok) {
          const data = await readJsonOrText(res);
          setError(data?.error?.message || data?.error || data?.raw || `HTTP ${res.status}`);
          return;
        }
        const ctype = res.headers.get("content-type") || "";
        if (llmStream && ctype.includes("text/event-stream") && res.body) {
          const reader = res.body.getReader();
          const decoder = new TextDecoder();
          let buf = "";
          let fullText = "";
          let fullReasoning = "";
          let lastUsage = null;
          while (true) {
            const { done, value } = await reader.read();
            if (done) break;
            buf += decoder.decode(value, { stream: true });
            const lines = buf.split("\n");
            buf = lines.pop() || "";
            for (const rawLine of lines) {
              const line = rawLine.trim();
              if (!line.startsWith("data:")) continue;
              const payloadStr = line.slice(5).trim();
              if (payloadStr === "[DONE]") continue;
              try {
                const chunk = JSON.parse(payloadStr);
                const delta = chunk?.choices?.[0]?.delta || {};
                if (delta.reasoning_content) {
                  fullReasoning += delta.reasoning_content;
                  setLlmReasoningText(fullReasoning);
                }
                if (delta.content) {
                  fullText += delta.content;
                  setLlmStreamingText(fullText);
                }
                if (chunk?.usage) lastUsage = chunk.usage;
              } catch {}
            }
          }
          setResult({
            kind: "llm",
            text: fullText,
            reasoning: fullReasoning,
            usage: lastUsage,
            raw: { content: fullText, reasoning_content: fullReasoning || undefined, usage: lastUsage },
            latencyMs: Date.now() - start,
          });
        } else {
          const data = await readJsonOrText(res);
          const msg = data?.choices?.[0]?.message || {};
          setResult({
            kind: "llm",
            text: msg.content || "",
            reasoning: msg.reasoning_content || "",
            usage: data?.usage || null,
            raw: data,
            latencyMs: Date.now() - start,
          });
        }
      } else if (activeTab === "search") {
        if (searchMode === "search") {
          if (!searchQuery.trim()) { setError("Search query is required."); return; }
          const body = {
            ...(modelStr ? { model: modelStr } : {}),
            query: searchQuery.trim(),
            search_type: searchType,
            max_results: Number(searchMaxResults) || 5,
          };
          const res = await fetch("/api/v1/search", {
            method: "POST",
            headers: buildRequestHeaders(true),
            body: JSON.stringify(body),
          });
          const data = await readJsonOrText(res);
          if (!res.ok) {
            setError(data?.error?.message || data?.error || data?.raw || `HTTP ${res.status}`);
            return;
          }
          setResult({ kind: "search", mode: "search", results: data?.results || [], raw: data, latencyMs: Date.now() - start });
        } else {
          if (!fetchUrl.trim()) { setError("URL is required."); return; }
          const body = {
            ...(modelStr ? { model: modelStr } : {}),
            url: fetchUrl.trim(),
            format: fetchFormat,
          };
          const res = await fetch("/api/v1/web/fetch", {
            method: "POST",
            headers: buildRequestHeaders(true),
            body: JSON.stringify(body),
          });
          const data = await readJsonOrText(res);
          if (!res.ok) {
            setError(data?.error?.message || data?.error || data?.raw || `HTTP ${res.status}`);
            return;
          }
          setResult({ kind: "search", mode: "fetch", content: data?.content || data?.text || "", title: data?.title || "", raw: data, latencyMs: Date.now() - start });
        }
      }
    } catch (e) {
      setError(e?.message || "Request failed");
    } finally {
      setRunning(false);
    }
  };

  // Suite tab data
  const suiteProviderOptions = useMemo(() => {
    const map = new Map();
    for (const e of allEntries) {
      if (!map.has(e.providerAlias)) {
        map.set(e.providerAlias, { alias: e.providerAlias, name: e.providerName || e.providerAlias, hasConnection: e.hasConnection });
      }
    }
    return [...map.values()].sort((a, b) => a.name.localeCompare(b.name));
  }, [allEntries]);

  const suiteFiltered = useMemo(() => {
    const q = suiteSearch.trim().toLowerCase();
    return allEntries.filter((e) => {
      if (suiteProvider === "connected" && !e.hasConnection) return false;
      if (suiteProvider !== "all" && suiteProvider !== "connected" && e.providerAlias !== suiteProvider) return false;
      if (suiteType !== "all" && e.category !== suiteType) return false;
      if (q && !e.fullModel.toLowerCase().includes(q) && !(e.name || "").toLowerCase().includes(q)) return false;
      return true;
    });
  }, [allEntries, suiteProvider, suiteType, suiteSearch]);

  const suiteBatchModels = useMemo(() => (
    suiteFiltered.map((e) => ({
      id: e.id,
      fullModel: e.fullModel,
      kind: toProbeKind(e.kind || e.category),
      isFree: !!e.isFree,
    }))
  ), [suiteFiltered]);

  const [suiteTestStatusMap, setSuiteTestStatusMap] = useState({});
  const [suiteTestDetailsMap, setSuiteTestDetailsMap] = useState({});
  const effectiveSuiteResults = useMemo(() => {
    const out = {};
    for (const e of allEntries) {
      if (e.testStatus === "passed") out[e.fullModel] = "ok";
      else if (e.testStatus === "failed") out[e.fullModel] = "error";
      else if (e.testStatus === "deprecated") out[e.fullModel] = "deprecated";
      else if (e.testStatus === "not_configured") out[e.fullModel] = "not_configured";
      else if (e.testStatus === "timeout") out[e.fullModel] = "timeout";
    }
    return { ...out, ...suiteTestStatusMap };
  }, [allEntries, suiteTestStatusMap]);

  const effectiveSuiteDetails = useMemo(() => {
    const out = {};
    for (const e of allEntries) {
      if (testResults[e.key]) out[e.fullModel] = testResults[e.key];
    }
    return { ...out, ...suiteTestDetailsMap };
  }, [allEntries, testResults, suiteTestDetailsMap]);

  const handleSuiteSingleProbe = async (entry) => {
    if (suiteSingleTesting.includes(entry.fullModel)) return;
    setSuiteSingleTesting((prev) => [...prev, entry.fullModel]);
    try {
      const res = await fetch("/api/models/test", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ model: entry.fullModel, kind: toProbeKind(entry.kind || entry.category) }),
      });
      const data = await res.json().catch(() => ({}));
      setSuiteTestStatusMap((prev) => ({
        ...prev,
        [entry.fullModel]: data.ok ? "ok" : data.errorCode === "not_configured" ? "not_configured" : "error",
      }));
      setSuiteTestDetailsMap((prev) => ({
        ...prev,
        [entry.fullModel]: {
          status: data.ok ? "passed" : "failed",
          errorCode: data.errorCode || null,
          statusCode: data.status ?? data.statusCode ?? null,
          errorMessage: data.ok ? null : (data.error || "Probe failed"),
          inconclusive: Boolean(!data.ok && data.inconclusive),
        },
      }));
    } catch {
      setSuiteTestStatusMap((prev) => ({ ...prev, [entry.fullModel]: "error" }));
      setSuiteTestDetailsMap((prev) => ({
        ...prev,
        [entry.fullModel]: { status: "failed", errorCode: "network_error", inconclusive: true, errorMessage: "Network error" },
      }));
    } finally {
      setSuiteSingleTesting((prev) => prev.filter((id) => id !== entry.fullModel));
    }
  };

  const openEntryInTester = (entry) => {
    const tab = toTesterTabFromCategory(entry);
    setSelectedModel(entry.fullModel);
    handleSelectTab(tab);
    setSearchParams({ model: entry.fullModel, kind: tab });
  };

  const activeTabMeta = TABS.find((t) => t.id === activeTab) || TABS[0];

  return (
    <div className="flex flex-col gap-5 min-w-0">
      {/* Header */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="text-xl font-semibold flex items-center gap-2">
            <span className="material-symbols-outlined text-primary">biotech</span>
            Model Tester
          </h1>
          <p className="text-xs text-text-muted mt-0.5">
            Interactive multi-modal testing studio for image, video, speech, STT, embedding, vision, chat, and search models.
          </p>
        </div>
        <div className="flex items-center gap-2">
          <Link
            to="/dashboard/models"
            className="inline-flex items-center gap-1.5 px-3 py-1.5 rounded-lg border border-border text-xs text-text-muted hover:text-primary hover:border-primary/40 transition-colors"
          >
            <span className="material-symbols-outlined text-sm">memory</span>
            Models Catalog
          </Link>
          <Link
            to="/dashboard/providers"
            className="inline-flex items-center gap-1.5 px-3 py-1.5 rounded-lg border border-border text-xs text-text-muted hover:text-primary hover:border-primary/40 transition-colors"
          >
            <span className="material-symbols-outlined text-sm">dns</span>
            Providers
          </Link>
        </div>
      </div>

      {catalogError && (
        <div className="flex items-center justify-between gap-3 rounded-xl border border-amber-500/40 bg-amber-500/10 px-4 py-2.5 text-xs text-amber-500">
          <div className="flex items-center gap-2 min-w-0">
            <span className="material-symbols-outlined text-[16px] shrink-0">warning</span>
            <span className="truncate">{catalogError}{allEntries.length > 0 ? "; showing last loaded catalog." : ""}</span>
          </div>
          <button
            type="button"
            onClick={() => loadCatalog({ force: true })}
            className="shrink-0 rounded-md border border-amber-500/40 px-2.5 py-1 font-medium hover:bg-amber-500/10"
          >
            Retry
          </button>
        </div>
      )}

      {/* Mode Tabs */}
      <div className="flex flex-wrap gap-1.5">
        {TABS.map((tab) => {
          const active = activeTab === tab.id;
          return (
            <button
              key={tab.id}
              onClick={() => handleSelectTab(tab.id)}
              className={`flex items-center gap-1.5 px-3 py-1.5 rounded-lg border text-xs font-medium transition-all ${
                active
                  ? "border-primary bg-primary/10 text-primary"
                  : "border-border bg-card text-text-muted hover:text-text-main hover:border-primary/30"
              }`}
            >
              <span className="material-symbols-outlined text-base">{tab.icon}</span>
              {tab.label}
            </button>
          );
        })}
      </div>

      {/* Interactive Tabs */}
      {activeTab !== "suite" ? (
        <div className="grid grid-cols-1 lg:grid-cols-12 gap-5 items-start">
          {/* Left: Configuration & Inputs */}
          <div className="lg:col-span-5 flex flex-col gap-4">
            <Card>
              <div className="flex items-center justify-between gap-2 mb-3">
                <h2 className="text-sm font-semibold flex items-center gap-1.5">
                  <span className={`material-symbols-outlined text-base ${activeTabMeta.badgeCls.split(" ")[0]}`}>{activeTabMeta.icon}</span>
                  Target Model
                </h2>
                <label className="flex items-center gap-1.5 text-[11px] text-text-muted cursor-pointer">
                  <input
                    type="checkbox"
                    checked={showAllModelsInDropdown}
                    onChange={(e) => setShowAllModelsInDropdown(e.target.checked)}
                    className="accent-primary"
                  />
                  Show all active models
                </label>
              </div>

              <div className="flex flex-col gap-3">
                <div>
                  <label className="text-xs text-text-muted mb-1 block">
                    Select Active Model ({tabModels.length})
                  </label>
                  <select
                    value={tabModels.some((m) => m.fullModel === selectedModel) ? selectedModel : ""}
                    onChange={(e) => {
                      if (e.target.value) setSelectedModel(e.target.value);
                    }}
                    disabled={catalogLoading}
                    className="w-full px-3 py-2 text-xs border border-border rounded-lg bg-background focus:outline-none focus:border-primary font-mono"
                  >
                    <option value="">
                      {catalogLoading
                        ? "Loading active models..."
                        : tabModels.length > 0
                          ? "Pick a model or type manually below..."
                          : `No ${activeTabMeta.label} models added yet — enter manually below`}
                    </option>
                    {tabModels.map((m) => (
                      <option key={m.key} value={m.fullModel}>
                        {m.hasConnection ? "● " : "○ "}
                        {m.fullModel}
                        {m.name && m.name !== m.id ? ` (${modelPrimaryLabel(m)})` : ""}
                      </option>
                    ))}
                  </select>
                </div>

                <div>
                  <label className="text-xs text-text-muted mb-1 block">
                    Model ID (<code className="font-mono">provider/model</code>)
                  </label>
                  <div className="flex gap-2">
                    <input
                      type="text"
                      value={selectedModel}
                      onChange={(e) => setSelectedModel(e.target.value)}
                      placeholder="e.g. openai/dall-e-3 or api/flux-1-schnell"
                      className="flex-1 min-w-0 px-3 py-2 text-xs font-mono border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
                    />
                    <Button
                      size="sm"
                      variant="secondary"
                      icon="science"
                      loading={probing}
                      onClick={handleQuickProbe}
                      disabled={!selectedModel.trim() || probing}
                      title="Run lightweight backend reachability probe"
                    >
                      {probing ? "Probing..." : "Ping"}
                    </Button>
                  </div>
                </div>

                {matchingConnections.length > 0 && (
                  <div>
                    <label className="text-xs text-text-muted mb-1 block">Pin Connection</label>
                    <select
                      value={pinnedConnectionId}
                      onChange={(e) => setPinnedConnectionId(e.target.value)}
                      className="w-full px-3 py-2 text-xs border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
                    >
                      <option value="">Auto (priority / round-robin)</option>
                      {matchingConnections.map((c) => (
                        <option key={c.id} value={c.id}>
                          {c.email || c.name || c.id.slice(0, 8)}
                        </option>
                      ))}
                    </select>
                  </div>
                )}

                {probeOutput && (
                  <div className={`rounded-lg border p-2.5 text-xs ${
                    probeOutput.ok
                      ? "border-green-500/30 bg-green-500/5 text-green-500"
                      : "border-red-500/30 bg-red-500/5 text-red-500"
                  }`}>
                    <div className="flex items-center gap-1.5 font-medium">
                      <span className="material-symbols-outlined text-sm">
                        {probeOutput.ok ? "check_circle" : "cancel"}
                      </span>
                      <span>
                        {probeOutput.ok
                          ? `Reachable${probeOutput.latencyMs != null ? ` (${probeOutput.latencyMs}ms)` : ""}`
                          : (probeOutput.error || "Probe failed")}
                      </span>
                    </div>
                    {probeOutput.verdictNote && (
                      <p className="text-text-muted mt-1">{probeOutput.verdictNote}</p>
                    )}
                  </div>
                )}
              </div>
            </Card>

            {/* Parameters Card per Active Tab */}
            <Card>
              <h2 className="text-sm font-semibold mb-3">{activeTabMeta.label} Parameters</h2>
              <div className="flex flex-col gap-3">
                {activeTab === "image" && (
                  <>
                    <div>
                      <label className="text-xs text-text-muted mb-1 block">Prompt</label>
                      <textarea
                        rows={3}
                        value={imgPrompt}
                        onChange={(e) => setImgPrompt(e.target.value)}
                        className="w-full px-3 py-2 text-xs border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
                      />
                    </div>
                    <div className="grid grid-cols-2 gap-2">
                      <div>
                        <label className="text-xs text-text-muted mb-1 block">Size</label>
                        <select value={imgSize} onChange={(e) => setImgSize(e.target.value)} className="w-full px-2.5 py-1.5 text-xs border border-border rounded-lg bg-background">
                          <option value="">(provider default)</option>
                          <option value="256x256">256x256</option>
                          <option value="512x512">512x512</option>
                          <option value="1024x1024">1024x1024</option>
                          <option value="1024x1536">1024x1536</option>
                          <option value="1536x1024">1536x1024</option>
                          <option value="1024x1792">1024x1792</option>
                          <option value="1792x1024">1792x1024</option>
                        </select>
                      </div>
                      <div>
                        <label className="text-xs text-text-muted mb-1 block">Count (n)</label>
                        <input type="number" min={1} max={4} value={imgCount} onChange={(e) => setImgCount(e.target.value)} className="w-full px-2.5 py-1.5 text-xs border border-border rounded-lg bg-background" />
                      </div>
                      <div>
                        <label className="text-xs text-text-muted mb-1 block">Quality</label>
                        <select value={imgQuality} onChange={(e) => setImgQuality(e.target.value)} className="w-full px-2.5 py-1.5 text-xs border border-border rounded-lg bg-background">
                          <option value="">(default)</option>
                          <option value="auto">auto</option>
                          <option value="low">low</option>
                          <option value="medium">medium</option>
                          <option value="high">high</option>
                          <option value="standard">standard</option>
                          <option value="hd">hd</option>
                        </select>
                      </div>
                      <div>
                        <label className="text-xs text-text-muted mb-1 block">Style</label>
                        <select value={imgStyle} onChange={(e) => setImgStyle(e.target.value)} className="w-full px-2.5 py-1.5 text-xs border border-border rounded-lg bg-background">
                          <option value="">(default)</option>
                          <option value="vivid">vivid</option>
                          <option value="natural">natural</option>
                        </select>
                      </div>
                      <div>
                        <label className="text-xs text-text-muted mb-1 block">Output Mode</label>
                        <select value={imgFormat} onChange={(e) => setImgFormat(e.target.value)} className="w-full px-2.5 py-1.5 text-xs border border-border rounded-lg bg-background">
                          <option value="json">JSON (URL / Base64)</option>
                          <option value="binary">Binary Stream</option>
                        </select>
                      </div>
                      <div>
                        <label className="text-xs text-text-muted mb-1 block">Codec</label>
                        <select value={imgOutputCodec} onChange={(e) => setImgOutputCodec(e.target.value)} className="w-full px-2.5 py-1.5 text-xs border border-border rounded-lg bg-background">
                          <option value="png">png</option>
                          <option value="jpeg">jpeg</option>
                          <option value="webp">webp</option>
                        </select>
                      </div>
                    </div>
                    <div>
                      <label className="text-xs text-text-muted mb-1 block">Reference Image URL / Data URI (optional, for image edit)</label>
                      <input type="text" value={imgRefUrl} onChange={(e) => setImgRefUrl(e.target.value)} placeholder="https://..." className="w-full px-3 py-1.5 text-xs border border-border rounded-lg bg-background" />
                    </div>
                    <div>
                      <label className="text-xs text-text-muted mb-1 block">Mask Image URL (optional)</label>
                      <input type="text" value={imgMaskUrl} onChange={(e) => setImgMaskUrl(e.target.value)} placeholder="https://..." className="w-full px-3 py-1.5 text-xs border border-border rounded-lg bg-background" />
                    </div>
                  </>
                )}

                {activeTab === "video" && (
                  <>
                    <div>
                      <label className="text-xs text-text-muted mb-1 block">Prompt</label>
                      <textarea rows={3} value={vidPrompt} onChange={(e) => setVidPrompt(e.target.value)} className="w-full px-3 py-2 text-xs border border-border rounded-lg bg-background focus:outline-none focus:border-primary" />
                    </div>
                    <div className="grid grid-cols-3 gap-2">
                      <div>
                        <label className="text-xs text-text-muted mb-1 block">Duration (s)</label>
                        <input type="number" min={1} max={15} value={vidDuration} onChange={(e) => setVidDuration(e.target.value)} className="w-full px-2.5 py-1.5 text-xs border border-border rounded-lg bg-background" />
                      </div>
                      <div>
                        <label className="text-xs text-text-muted mb-1 block">Resolution</label>
                        <select value={vidResolution} onChange={(e) => setVidResolution(e.target.value)} className="w-full px-2.5 py-1.5 text-xs border border-border rounded-lg bg-background">
                          <option value="480">480p</option>
                          <option value="720">720p</option>
                          <option value="1080">1080p</option>
                        </select>
                      </div>
                      <div>
                        <label className="text-xs text-text-muted mb-1 block">Aspect Ratio</label>
                        <select value={vidAspectRatio} onChange={(e) => setVidAspectRatio(e.target.value)} className="w-full px-2.5 py-1.5 text-xs border border-border rounded-lg bg-background">
                          <option value="16:9">16:9</option>
                          <option value="9:16">9:16</option>
                          <option value="1:1">1:1</option>
                        </select>
                      </div>
                    </div>
                    <div>
                      <label className="text-xs text-text-muted mb-1 block">Image Reference URL (optional)</label>
                      <input type="text" value={vidImageUrl} onChange={(e) => setVidImageUrl(e.target.value)} placeholder="https://..." className="w-full px-3 py-1.5 text-xs border border-border rounded-lg bg-background" />
                    </div>
                    <div>
                      <label className="text-xs text-text-muted mb-1 block">Video Reference URL (optional)</label>
                      <input type="text" value={vidVideoUrl} onChange={(e) => setVidVideoUrl(e.target.value)} placeholder="https://..." className="w-full px-3 py-1.5 text-xs border border-border rounded-lg bg-background" />
                    </div>
                  </>
                )}

                {activeTab === "tts" && (
                  <>
                    <div>
                      <label className="text-xs text-text-muted mb-1 block">Input Text</label>
                      <textarea rows={3} value={ttsInput} onChange={(e) => setTtsInput(e.target.value)} className="w-full px-3 py-2 text-xs border border-border rounded-lg bg-background focus:outline-none focus:border-primary" />
                    </div>
                    <div className="grid grid-cols-2 gap-2">
                      <div>
                        <label className="text-xs text-text-muted mb-1 block">Voice</label>
                        <input
                          type="text"
                          list="tts-voice-suggestions"
                          value={ttsVoice}
                          onChange={(e) => setTtsVoice(e.target.value)}
                          placeholder="alloy, Kore, nova..."
                          className="w-full px-2.5 py-1.5 text-xs border border-border rounded-lg bg-background"
                        />
                        <datalist id="tts-voice-suggestions">
                          {["alloy", "ash", "coral", "echo", "fable", "onyx", "nova", "sage", "shimmer", "Kore", "Puck", "Zephyr", "Aoede"].map((v) => (
                            <option key={v} value={v} />
                          ))}
                          {ttsVoicesCatalog.map((v) => (
                            <option key={v.id || v.name} value={v.id || v.name} />
                          ))}
                        </datalist>
                      </div>
                      <div>
                        <label className="text-xs text-text-muted mb-1 block">Response Format</label>
                        <select value={ttsFormat} onChange={(e) => setTtsFormat(e.target.value)} className="w-full px-2.5 py-1.5 text-xs border border-border rounded-lg bg-background">
                          <option value="mp3">Audio Binary (MP3)</option>
                          <option value="json">JSON (Base64)</option>
                        </select>
                      </div>
                    </div>
                    <div>
                      <label className="text-xs text-text-muted mb-1 block">Speed (0.25 - 4.0)</label>
                      <input type="text" value={ttsSpeed} onChange={(e) => setTtsSpeed(e.target.value)} className="w-full px-2.5 py-1.5 text-xs border border-border rounded-lg bg-background" />
                    </div>
                  </>
                )}

                {activeTab === "stt" && (
                  <>
                    <div>
                      <label className="text-xs text-text-muted mb-1 block">Audio File</label>
                      <div className="flex flex-wrap items-center gap-2">
                        <label className="inline-flex items-center gap-1.5 px-3 py-1.5 rounded-lg border border-border text-xs cursor-pointer hover:border-primary/40 hover:text-primary bg-background">
                          <span className="material-symbols-outlined text-sm">upload_file</span>
                          {sttFile ? sttFile.name : "Choose Audio File"}
                          <input
                            type="file"
                            accept="audio/*,.wav,.mp3,.m4a,.ogg,.webm,.flac"
                            className="hidden"
                            onChange={(e) => setSttFile(e.target.files?.[0] || null)}
                          />
                        </label>
                        <Button
                          size="sm"
                          variant="secondary"
                          icon="graphic_eq"
                          onClick={() => setSttFile(createSampleWavFile())}
                        >
                          Generate Sample Test WAV
                        </Button>
                      </div>
                      {sttFile && (
                        <p className="text-[11px] text-text-muted mt-1">
                          Ready: {sttFile.name} ({Math.round(sttFile.size / 1024) || 1} KB)
                        </p>
                      )}
                    </div>
                    <div className="grid grid-cols-3 gap-2">
                      <div>
                        <label className="text-xs text-text-muted mb-1 block">Language</label>
                        <input type="text" value={sttLanguage} onChange={(e) => setSttLanguage(e.target.value)} placeholder="en" className="w-full px-2.5 py-1.5 text-xs border border-border rounded-lg bg-background" />
                      </div>
                      <div>
                        <label className="text-xs text-text-muted mb-1 block">Format</label>
                        <select value={sttFormat} onChange={(e) => setSttFormat(e.target.value)} className="w-full px-2.5 py-1.5 text-xs border border-border rounded-lg bg-background">
                          <option value="json">json</option>
                          <option value="verbose_json">verbose_json</option>
                          <option value="text">text</option>
                        </select>
                      </div>
                      <div>
                        <label className="text-xs text-text-muted mb-1 block">Temperature</label>
                        <input type="text" value={sttTemp} onChange={(e) => setSttTemp(e.target.value)} placeholder="0" className="w-full px-2.5 py-1.5 text-xs border border-border rounded-lg bg-background" />
                      </div>
                    </div>
                    <div>
                      <label className="text-xs text-text-muted mb-1 block">Prompt Hint (optional)</label>
                      <input type="text" value={sttPrompt} onChange={(e) => setSttPrompt(e.target.value)} placeholder="Optional domain terminology..." className="w-full px-3 py-1.5 text-xs border border-border rounded-lg bg-background" />
                    </div>
                  </>
                )}

                {activeTab === "embedding" && (
                  <>
                    <div className="flex items-center justify-between">
                      <label className="text-xs text-text-muted">Input Text</label>
                      <label className="flex items-center gap-1.5 text-[11px] text-text-muted cursor-pointer">
                        <input type="checkbox" checked={embMultiLine} onChange={(e) => setEmbMultiLine(e.target.checked)} className="accent-primary" />
                        Batch (1 item per line)
                      </label>
                    </div>
                    <textarea rows={4} value={embInput} onChange={(e) => setEmbInput(e.target.value)} className="w-full px-3 py-2 text-xs border border-border rounded-lg bg-background focus:outline-none focus:border-primary" />
                    <div>
                      <label className="text-xs text-text-muted mb-1 block">Dimensions (optional)</label>
                      <input type="number" min={1} value={embDimensions} onChange={(e) => setEmbDimensions(e.target.value)} placeholder="Provider default (e.g. 1536)" className="w-full px-3 py-1.5 text-xs border border-border rounded-lg bg-background" />
                    </div>
                  </>
                )}

                {activeTab === "imageToText" && (
                  <>
                    <div>
                      <div className="flex items-center justify-between mb-1">
                        <label className="text-xs text-text-muted">Image URL or Data URI</label>
                        <label className="text-[11px] text-primary hover:underline cursor-pointer">
                          Upload Image
                          <input
                            type="file"
                            accept="image/*"
                            className="hidden"
                            onChange={(e) => {
                              const file = e.target.files?.[0];
                              if (!file) return;
                              const reader = new FileReader();
                              reader.onload = () => {
                                if (typeof reader.result === "string") setVisImageUrl(reader.result);
                              };
                              reader.readAsDataURL(file);
                            }}
                          />
                        </label>
                      </div>
                      <input type="text" value={visImageUrl} onChange={(e) => setVisImageUrl(e.target.value)} placeholder="https://..." className="w-full px-3 py-1.5 text-xs border border-border rounded-lg bg-background" />
                      {visImageUrl.trim() && (
                        <img
                          src={visImageUrl.startsWith("data:") ? visImageUrl : resolveMediaUrl(visImageUrl)}
                          alt="Vision input preview"
                          className="mt-2 max-h-36 rounded-lg border border-border object-contain bg-sidebar"
                          onError={(e) => { e.currentTarget.style.display = "none"; }}
                          onLoad={(e) => { e.currentTarget.style.display = "block"; }}
                        />
                      )}
                    </div>
                    <div>
                      <label className="text-xs text-text-muted mb-1 block">Prompt</label>
                      <textarea rows={2} value={visPrompt} onChange={(e) => setVisPrompt(e.target.value)} className="w-full px-3 py-2 text-xs border border-border rounded-lg bg-background" />
                    </div>
                    <div>
                      <label className="text-xs text-text-muted mb-1 block">Max Tokens</label>
                      <input type="number" min={16} max={4096} value={visMaxTokens} onChange={(e) => setVisMaxTokens(e.target.value)} className="w-full px-3 py-1.5 text-xs border border-border rounded-lg bg-background" />
                    </div>
                  </>
                )}

                {activeTab === "llm" && (
                  <>
                    <div>
                      <label className="text-xs text-text-muted mb-1 block">System Prompt (optional)</label>
                      <input type="text" value={llmSystem} onChange={(e) => setLlmSystem(e.target.value)} className="w-full px-3 py-1.5 text-xs border border-border rounded-lg bg-background" />
                    </div>
                    <div>
                      <label className="text-xs text-text-muted mb-1 block">User Message</label>
                      <textarea rows={4} value={llmPrompt} onChange={(e) => setLlmPrompt(e.target.value)} className="w-full px-3 py-2 text-xs border border-border rounded-lg bg-background" />
                    </div>
                    <div className="grid grid-cols-3 gap-2 items-end">
                      <div>
                        <label className="text-xs text-text-muted mb-1 block">Temperature</label>
                        <input type="text" value={llmTemp} onChange={(e) => setLlmTemp(e.target.value)} className="w-full px-2.5 py-1.5 text-xs border border-border rounded-lg bg-background" />
                      </div>
                      <div>
                        <label className="text-xs text-text-muted mb-1 block">Max Tokens</label>
                        <input type="number" min={16} max={16384} value={llmMaxTokens} onChange={(e) => setLlmMaxTokens(e.target.value)} className="w-full px-2.5 py-1.5 text-xs border border-border rounded-lg bg-background" />
                      </div>
                      <label className="flex items-center gap-1.5 text-xs text-text-muted pb-1.5 cursor-pointer">
                        <input type="checkbox" checked={llmStream} onChange={(e) => setLlmStream(e.target.checked)} className="accent-primary" />
                        Stream SSE
                      </label>
                    </div>
                  </>
                )}

                {activeTab === "search" && (
                  <>
                    <div className="flex gap-2">
                      <button
                        type="button"
                        onClick={() => setSearchMode("search")}
                        className={`flex-1 py-1.5 rounded-lg border text-xs font-medium ${searchMode === "search" ? "border-primary bg-primary/10 text-primary" : "border-border text-text-muted"}`}
                      >
                        Web Search
                      </button>
                      <button
                        type="button"
                        onClick={() => setSearchMode("fetch")}
                        className={`flex-1 py-1.5 rounded-lg border text-xs font-medium ${searchMode === "fetch" ? "border-primary bg-primary/10 text-primary" : "border-border text-text-muted"}`}
                      >
                        Web Fetch (URL)
                      </button>
                    </div>
                    {searchMode === "search" ? (
                      <>
                        <div>
                          <label className="text-xs text-text-muted mb-1 block">Search Query</label>
                          <input type="text" value={searchQuery} onChange={(e) => setSearchQuery(e.target.value)} className="w-full px-3 py-1.5 text-xs border border-border rounded-lg bg-background" />
                        </div>
                        <div className="grid grid-cols-2 gap-2">
                          <div>
                            <label className="text-xs text-text-muted mb-1 block">Type</label>
                            <select value={searchType} onChange={(e) => setSearchType(e.target.value)} className="w-full px-2.5 py-1.5 text-xs border border-border rounded-lg bg-background">
                              <option value="web">web</option>
                              <option value="news">news</option>
                            </select>
                          </div>
                          <div>
                            <label className="text-xs text-text-muted mb-1 block">Max Results</label>
                            <input type="number" min={1} max={50} value={searchMaxResults} onChange={(e) => setSearchMaxResults(e.target.value)} className="w-full px-2.5 py-1.5 text-xs border border-border rounded-lg bg-background" />
                          </div>
                        </div>
                      </>
                    ) : (
                      <>
                        <div>
                          <label className="text-xs text-text-muted mb-1 block">Target URL</label>
                          <input type="text" value={fetchUrl} onChange={(e) => setFetchUrl(e.target.value)} className="w-full px-3 py-1.5 text-xs border border-border rounded-lg bg-background" />
                        </div>
                        <div>
                          <label className="text-xs text-text-muted mb-1 block">Format</label>
                          <select value={fetchFormat} onChange={(e) => setFetchFormat(e.target.value)} className="w-full px-2.5 py-1.5 text-xs border border-border rounded-lg bg-background">
                            <option value="markdown">markdown</option>
                            <option value="text">text</option>
                            <option value="html">html</option>
                          </select>
                        </div>
                      </>
                    )}
                  </>
                )}

                <Button
                  icon="play_arrow"
                  onClick={handleRunTest}
                  loading={running}
                  disabled={running}
                  fullWidth
                >
                  {running ? `Running ${activeTabMeta.label} Test...` : `Run ${activeTabMeta.label} Test`}
                </Button>
              </div>
            </Card>
          </div>

          {/* Right: Live Preview & Output */}
          <div className="lg:col-span-7 flex flex-col gap-4">
            <Card>
              <div className="flex items-center justify-between gap-2 mb-3">
                <h2 className="text-sm font-semibold flex items-center gap-2">
                  Test Output
                  {result?.latencyMs != null && (
                    <span className="text-[11px] font-normal px-2 py-0.5 rounded-full bg-green-500/10 text-green-500">
                      {result.latencyMs}ms
                    </span>
                  )}
                </h2>
                {result?.raw && (
                  <button
                    type="button"
                    onClick={() => setShowRawJson((v) => !v)}
                    className="text-xs text-text-muted hover:text-primary"
                  >
                    {showRawJson ? "Hide Raw JSON" : "Show Raw JSON"}
                  </button>
                )}
              </div>

              {error && (
                <div className="rounded-lg border border-red-500/30 bg-red-500/10 p-3 text-xs text-red-500 mb-3 break-words">
                  {error}
                </div>
              )}

              {running && activeTab === "image" && (imgProgress || imgPartialB64) && (
                <div className="flex flex-col gap-2 mb-3">
                  {imgProgress && (
                    <p className="text-xs text-text-muted">Stage: {imgProgress.stage || "generating"}</p>
                  )}
                  {imgPartialB64 && (
                    <img
                      src={`data:image/png;base64,${imgPartialB64}`}
                      alt="Partial preview"
                      className="max-h-72 rounded-lg border border-border object-contain"
                    />
                  )}
                </div>
              )}

              {running && activeTab === "llm" && (llmStreamingText || llmReasoningText) && !result && (
                <div className="flex flex-col gap-2">
                  {llmReasoningText && (
                    <div className="rounded-lg border border-border bg-sidebar/50 p-3 text-xs text-text-muted whitespace-pre-wrap">
                      {llmReasoningText}
                    </div>
                  )}
                  <div className="rounded-lg border border-border bg-background p-3 text-sm whitespace-pre-wrap">
                    {llmStreamingText}
                  </div>
                </div>
              )}

              {!result && !error && !(running && (imgPartialB64 || llmStreamingText || llmReasoningText)) && (
                <div className="py-12 text-center text-xs text-text-muted">
                  <span className="material-symbols-outlined text-3xl opacity-40 block mb-2">{activeTabMeta.icon}</span>
                  Select or enter a model, adjust parameters if needed, and click <strong>Run {activeTabMeta.label} Test</strong>.
                </div>
              )}

              {/* Rendered Results by Kind */}
              {result?.kind === "image" && (
                <div className="flex flex-col gap-3">
                  {result.images.length === 0 ? (
                    <p className="text-xs text-text-muted">Request succeeded but no image URL or base64 data was returned. Check Raw JSON.</p>
                  ) : (
                    <div className="grid grid-cols-1 md:grid-cols-2 gap-3">
                      {result.images.map((img, idx) => (
                        <div key={idx} className="rounded-lg border border-border bg-sidebar/30 p-2 flex flex-col gap-2">
                          <img
                            src={img.url.startsWith("data:") || img.url.startsWith("blob:") ? img.url : resolveMediaUrl(img.url)}
                            alt={`Generated ${idx + 1}`}
                            className="w-full max-h-80 object-contain rounded bg-black/20"
                          />
                          <div className="flex items-center justify-between gap-2 text-xs">
                            <span className="text-text-muted">Image #{idx + 1}</span>
                            <a
                              href={img.directUrl || img.url}
                              download={`generated-${idx + 1}.png`}
                              target="_blank"
                              rel="noopener noreferrer"
                              className="inline-flex items-center gap-1 text-primary hover:underline"
                            >
                              <span className="material-symbols-outlined text-sm">download</span>
                              Download
                            </a>
                          </div>
                          {img.revisedPrompt && (
                            <p className="text-[11px] text-text-muted italic">{img.revisedPrompt}</p>
                          )}
                        </div>
                      ))}
                    </div>
                  )}
                </div>
              )}

              {result?.kind === "video" && (
                <div className="flex flex-col gap-3">
                  {(result.jobId || result.jobStatus) && (
                    <div className="rounded-lg border border-border bg-sidebar px-3 py-2 text-xs flex flex-wrap gap-3">
                      {result.jobId && <span>Job ID: <code className="font-mono">{result.jobId}</code></span>}
                      {result.jobStatus && <span>Status: <strong>{result.jobStatus}</strong></span>}
                    </div>
                  )}
                  {result.videoUrl ? (
                    <div className="flex flex-col gap-2">
                      <video
                        src={resolveMediaUrl(result.videoUrl)}
                        controls
                        preload="metadata"
                        className="w-full max-h-96 rounded-lg border border-border bg-black"
                      />
                      <div className="flex justify-end">
                        <a
                          href={result.videoUrl}
                          target="_blank"
                          rel="noopener noreferrer"
                          className="inline-flex items-center gap-1 text-xs text-primary hover:underline"
                        >
                          <span className="material-symbols-outlined text-sm">download</span>
                          Open / Download Video
                        </a>
                      </div>
                    </div>
                  ) : (
                    <p className="text-xs text-text-muted">
                      Provider accepted the video request{result.jobStatus ? ` (${result.jobStatus})` : ""}. Inspect Raw JSON for job details.
                    </p>
                  )}
                </div>
              )}

              {result?.kind === "tts" && (
                <div className="flex flex-col gap-3">
                  {result.audioSrc ? (
                    <>
                      <audio controls src={result.audioSrc} className="w-full" />
                      <div className="flex justify-end">
                        <a
                          href={result.audioSrc}
                          download={`speech.${result.format || "mp3"}`}
                          className="inline-flex items-center gap-1 text-xs text-primary hover:underline"
                        >
                          <span className="material-symbols-outlined text-sm">download</span>
                          Download Audio
                        </a>
                      </div>
                    </>
                  ) : (
                    <p className="text-xs text-text-muted">Response received with no playable audio stream.</p>
                  )}
                </div>
              )}

              {result?.kind === "stt" && (
                <div className="rounded-lg border border-border bg-background p-3 text-sm whitespace-pre-wrap">
                  {result.transcript || "(empty transcript)"}
                </div>
              )}

              {result?.kind === "embedding" && (
                <div className="flex flex-col gap-3">
                  <div className="flex flex-wrap gap-3 text-xs text-text-muted">
                    <span>Vectors: <strong>{result.vectors.length}</strong></span>
                    {result.vectors[0]?.embedding && (
                      <span>Dimensions: <strong>{result.vectors[0].embedding.length}</strong></span>
                    )}
                    {result.usage?.total_tokens != null && (
                      <span>Tokens: <strong>{result.usage.total_tokens}</strong></span>
                    )}
                  </div>
                  {result.vectors.map((item, idx) => (
                    <div key={idx} className="rounded-lg border border-border bg-sidebar/40 p-2.5 text-xs font-mono">
                      <span className="text-text-muted">#{idx} ({Array.isArray(item.embedding) ? item.embedding.length : 0} dims): </span>
                      <span>
                        [{Array.isArray(item.embedding)
                          ? item.embedding.slice(0, 10).map((n) => Number(n).toFixed(5)).join(", ")
                          : ""}
                        {Array.isArray(item.embedding) && item.embedding.length > 10 ? ", ..." : ""}]
                      </span>
                    </div>
                  ))}
                </div>
              )}

              {(result?.kind === "imageToText" || result?.kind === "llm") && (
                <div className="flex flex-col gap-2">
                  {result.reasoning && (
                    <div className="rounded-lg border border-border bg-sidebar/40 p-3 text-xs text-text-muted whitespace-pre-wrap">
                      <div className="font-semibold mb-1">Reasoning</div>
                      {result.reasoning}
                    </div>
                  )}
                  <div className="rounded-lg border border-border bg-background p-3 text-sm whitespace-pre-wrap">
                    {result.text || "(empty response)"}
                  </div>
                  {result.usage && (
                    <p className="text-[11px] text-text-muted">
                      Tokens — prompt: {result.usage.prompt_tokens ?? "—"} · completion: {result.usage.completion_tokens ?? "—"} · total: {result.usage.total_tokens ?? "—"}
                    </p>
                  )}
                </div>
              )}

              {result?.kind === "search" && (
                result.mode === "search" ? (
                  <div className="flex flex-col gap-2">
                    {(result.results || []).length === 0 ? (
                      <p className="text-xs text-text-muted">No search results returned.</p>
                    ) : (
                      result.results.map((r, idx) => (
                        <div key={idx} className="rounded-lg border border-border bg-sidebar/30 p-3 text-xs flex flex-col gap-1">
                          <a href={r.url} target="_blank" rel="noopener noreferrer" className="font-semibold text-primary hover:underline break-words">
                            {r.title || r.url}
                          </a>
                          <span className="text-[11px] text-text-muted truncate">{r.url}</span>
                          {r.snippet && <p className="text-text-main/90 mt-0.5">{r.snippet}</p>}
                        </div>
                      ))
                    )}
                  </div>
                ) : (
                  <div className="flex flex-col gap-2">
                    {result.title && <p className="text-xs font-semibold">{result.title}</p>}
                    <pre className="rounded-lg border border-border bg-sidebar/40 p-3 text-xs whitespace-pre-wrap max-h-96 overflow-y-auto">
                      {result.content || "(empty content)"}
                    </pre>
                  </div>
                )
              )}

              {showRawJson && result?.raw && (
                <pre className="mt-4 rounded-lg border border-border bg-sidebar p-3 text-xs font-mono overflow-x-auto max-h-96 whitespace-pre-wrap break-all">
                  {JSON.stringify(maskLargeStrings(result.raw), null, 2)}
                </pre>
              )}
            </Card>
          </div>
        </div>
      ) : (
        /* Suite Tab: Test All Models across all types */
        <Card>
          <div className="flex flex-col gap-4">
            <div className="flex flex-wrap items-center gap-2">
              <div className="relative">
                <span className="material-symbols-outlined absolute left-2 top-1/2 -translate-y-1/2 text-sm text-text-muted">search</span>
                <input
                  value={suiteSearch}
                  onChange={(e) => setSuiteSearch(e.target.value)}
                  placeholder="Filter models..."
                  className="pl-8 pr-3 py-1.5 text-xs bg-background border border-border rounded-lg focus:outline-none focus:border-primary w-52"
                />
              </div>
              <select
                value={suiteProvider}
                onChange={(e) => setSuiteProvider(e.target.value)}
                className="text-xs bg-background border border-border rounded-lg px-2.5 py-1.5 text-text-muted focus:outline-none focus:border-primary"
              >
                <option value="connected">Connected providers</option>
                <option value="all">All providers</option>
                {suiteProviderOptions.map((p) => (
                  <option key={p.alias} value={p.alias}>
                    {p.name}{p.hasConnection ? "" : " — no connection"}
                  </option>
                ))}
              </select>
              <div className="flex flex-wrap gap-1.5">
                {SUITE_TYPE_FILTERS.map(([val, label]) => (
                  <button
                    key={val}
                    onClick={() => setSuiteType(val)}
                    className={`px-2.5 py-1 text-xs rounded-lg border transition-colors ${
                      suiteType === val
                        ? "border-primary bg-primary/10 text-primary"
                        : "border-border text-text-muted hover:text-primary"
                    }`}
                  >
                    {label}
                  </button>
                ))}
              </div>
              <span className="ml-auto text-xs text-text-muted">{suiteFiltered.length} models</span>
            </div>

            <ModelBatchTest
              models={suiteBatchModels}
              disabled={suiteBatchModels.length === 0}
              testResults={effectiveSuiteResults}
              testDetails={effectiveSuiteDetails}
              scopeLabel={`Scope: ${suiteBatchModels.length} suite model${suiteBatchModels.length === 1 ? "" : "s"}`}
              onActiveModelsChange={setSuiteBatchActiveModels}
              onResult={(fullModel, status, rec) => {
                if (status === "testing") {
                  setSuiteBatchActiveModels((prev) => (prev.includes(fullModel) ? prev : [...prev, fullModel]));
                  return;
                }
                setSuiteBatchActiveModels((prev) => prev.filter((id) => id !== fullModel));
                setSuiteTestStatusMap((prev) => ({ ...prev, [fullModel]: status }));
                if (rec) setSuiteTestDetailsMap((prev) => ({ ...prev, [fullModel]: rec }));
              }}
              onBatchEnd={() => {
                setSuiteBatchActiveModels([]);
                loadCatalog();
              }}
              scopeLocked
            />

            <div className="grid grid-cols-1 md:grid-cols-2 xl:grid-cols-3 gap-3">
              {suiteFiltered.slice(0, 120).map((entry) => {
                const st = effectiveSuiteResults[entry.fullModel];
                const detail = effectiveSuiteDetails[entry.fullModel] || null;
                const isSingleTesting = suiteSingleTesting.includes(entry.fullModel)
                  || suiteBatchActiveModels.includes(entry.fullModel);
                const semantic = classifyModelTestState(detail || st, { isTesting: isSingleTesting });
                const inlineErr = (semantic.isConfirmedFailure || semantic.isAuthQuota || semantic.isInconclusive)
                  ? (detail?.errorMessage || "")
                  : "";
                return (
                  <div key={entry.key} className={`min-w-0 flex items-center gap-2 px-3 py-2.5 rounded-xl border bg-background/60 ${semantic.borderClass}`}>
                    <span
                      className={`material-symbols-outlined text-base shrink-0 ${semantic.semanticState === "untested" && !isSingleTesting ? "text-text-muted" : semantic.textClass} ${semantic.isSpinning ? "motion-safe:animate-spin" : ""}`}
                      aria-label={semantic.ariaLabel}
                      title={semantic.ariaLabel}
                    >
                      {semantic.semanticState === "untested" && !isSingleTesting ? "smart_toy" : semantic.icon}
                    </span>
                    <div className="min-w-0 flex-1 flex flex-col gap-0.5">
                      <span className="text-xs font-mono truncate" title={entry.fullModel}>
                        {entry.fullModel}
                      </span>
                      <div className="flex flex-wrap items-center gap-1.5">
                        <span className="text-[9px] font-bold px-1.5 py-0.5 rounded bg-sidebar text-text-muted uppercase">
                          {entry.kind || entry.category}
                        </span>
                        {semantic.semanticState !== "untested" && (
                          <span className={`text-[9px] font-semibold px-1.5 py-0.5 rounded ${semantic.bgClass} ${semantic.textClass}`}>
                            {semantic.label}
                          </span>
                        )}
                        {!entry.hasConnection && (
                          <span className="text-[9px] px-1.5 py-0.5 rounded bg-sidebar text-text-muted">NO CONNECTION</span>
                        )}
                      </div>
                      {inlineErr && (
                        <span className={`text-[10px] truncate ${semantic.textClass}`} title={inlineErr}>
                          {inlineErr}
                        </span>
                      )}
                    </div>
                    <button
                      onClick={() => handleSuiteSingleProbe(entry)}
                      disabled={isSingleTesting || !entry.hasConnection}
                      title={entry.hasConnection ? "Quick ping" : "No connection"}
                      className={`p-1 rounded hover:bg-sidebar disabled:opacity-40 ${isSingleTesting ? "text-blue-500" : "text-text-muted hover:text-primary"}`}
                    >
                      <span className={`material-symbols-outlined text-base ${isSingleTesting ? "motion-safe:animate-spin" : ""}`}>
                        {isSingleTesting ? "progress_activity" : "play_arrow"}
                      </span>
                    </button>
                    <button
                      onClick={() => openEntryInTester(entry)}
                      title="Open interactive test"
                      className="inline-flex items-center gap-1 px-2 py-1 rounded-lg border border-border text-[11px] text-text-muted hover:text-primary hover:border-primary/40 whitespace-nowrap"
                    >
                      <span className="material-symbols-outlined text-sm">biotech</span>
                      Run
                    </button>
                  </div>
                );
              })}
            </div>
            {suiteFiltered.length > 120 && (
              <p className="text-xs text-text-muted">Showing first 120 of {suiteFiltered.length} models — filter above to narrow down.</p>
            )}
          </div>
        </Card>
      )}
    </div>
  );
}
