//! Native Rust request/response translators and token minters for:
//! - Grok Web (cookie `sso=` + NDJSON -> OpenAI SSE/JSON)
//! - Perplexity Web (cookie/bearer + SSE blocks -> OpenAI SSE/JSON + session cache)
//! - Antigravity (Gemini v1internal envelope + tool sanitization + error explanation)
//! - Kiro (OpenAI -> AWS CodeWhisperer `conversationState` request translator)
//! - Vertex AI Service Account JSON (RS256 JWT assertion -> cached OAuth2 access token)

use bytes::Bytes;
use futures_util::stream::{self, Stream, StreamExt};
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

// ============================================================================
// GROK WEB
// ============================================================================

const GROK_USER_AGENT: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36";

pub fn grok_resolve_model(model: &str) -> (&'static str, &'static str, bool) {
    match model {
        "grok-3" => ("grok-3", "MODEL_MODE_GROK_3", false),
        "grok-3-mini" => ("grok-3", "MODEL_MODE_GROK_3_MINI_THINKING", true),
        "grok-3-thinking" => ("grok-3", "MODEL_MODE_GROK_3_THINKING", true),
        "grok-4" => ("grok-4", "MODEL_MODE_GROK_4", false),
        "grok-4-mini" => ("grok-4-mini", "MODEL_MODE_GROK_4_MINI_THINKING", true),
        "grok-4-thinking" => ("grok-4", "MODEL_MODE_GROK_4_THINKING", true),
        "grok-4-heavy" => ("grok-4", "MODEL_MODE_HEAVY", true),
        "grok-4.1-mini" => ("grok-4-1-thinking-1129", "MODEL_MODE_GROK_4_1_MINI_THINKING", true),
        "grok-4.1-fast" => ("grok-4-1-thinking-1129", "MODEL_MODE_FAST", false),
        "grok-4.1-expert" => ("grok-4-1-thinking-1129", "MODEL_MODE_EXPERT", true),
        "grok-4.1-thinking" => ("grok-4-1-thinking-1129", "MODEL_MODE_GROK_4_1_THINKING", true),
        "grok-4.2" | "grok-4.20" | "grok-4.20-beta" => ("grok-420", "MODEL_MODE_GROK_420", false),
        _ => ("grok-4-1-thinking-1129", "MODEL_MODE_FAST", false),
    }
}

pub fn grok_parse_messages(messages: &[Value]) -> String {
    let mut extracted: Vec<(String, String)> = Vec::new();
    for msg in messages {
        let mut role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("user").to_string();
        if role == "developer" {
            role = "system".to_string();
        }
        let content = match msg.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(arr)) => arr
                .iter()
                .filter(|c| c.get("type").and_then(|v| v.as_str()) == Some("text"))
                .filter_map(|c| c.get("text").and_then(|v| v.as_str()))
                .collect::<Vec<_>>()
                .join(" "),
            _ => String::new(),
        };
        if content.trim().is_empty() {
            continue;
        }
        extracted.push((role, content));
    }

    let last_user_idx = extracted
        .iter()
        .rposition(|(r, _)| r == "user");

    extracted
        .iter()
        .enumerate()
        .map(|(i, (role, text))| {
            if Some(i) == last_user_idx {
                text.clone()
            } else {
                format!("{role}: {text}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn grok_random_hex(byte_len: usize) -> String {
    use rand::RngCore;
    let mut buf = vec![0u8; byte_len];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

fn grok_statsig_id() -> String {
    use base64::Engine;
    use rand::Rng;
    let mut rng = rand::thread_rng();
    let alpha = b"abcdefghijklmnopqrstuvwxyz";
    let alnum = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let msg = if rng.gen_bool(0.5) {
        let s: String = (0..5)
            .map(|_| alnum[rng.gen_range(0..alnum.len())] as char)
            .collect();
        format!("e:TypeError: Cannot read properties of null (reading 'children[\"{s}\"]')")
    } else {
        let s: String = (0..10)
            .map(|_| alpha[rng.gen_range(0..alpha.len())] as char)
            .collect();
        format!("e:TypeError: Cannot read properties of undefined (reading '{s}')")
    };
    base64::engine::general_purpose::STANDARD.encode(msg.as_bytes())
}

pub fn grok_build_request(
    model: &str,
    oai_body: &Value,
    api_key: Option<&str>,
) -> Result<(Vec<(String, String)>, Value, bool), String> {
    let messages = oai_body
        .get("messages")
        .and_then(|v| v.as_array())
        .filter(|a| !a.is_empty())
        .ok_or_else(|| "Missing or empty messages array".to_string())?;
    let message = grok_parse_messages(messages);
    if message.trim().is_empty() {
        return Err("Empty query after processing".to_string());
    }
    let (grok_model, model_mode, is_thinking) = grok_resolve_model(model);
    let payload = json!({
        "temporary": true,
        "modelName": grok_model,
        "modelMode": model_mode,
        "message": message,
        "fileAttachments": [],
        "imageAttachments": [],
        "disableSearch": false,
        "enableImageGeneration": false,
        "returnImageBytes": false,
        "returnRawGrokInXaiRequest": false,
        "enableImageStreaming": false,
        "imageGenerationCount": 0,
        "forceConcise": false,
        "toolOverrides": {},
        "enableSideBySide": true,
        "sendFinalMetadata": true,
        "isReasoning": false,
        "disableTextFollowUps": false,
        "disableMemory": true,
        "forceSideBySide": false,
        "isAsyncChat": false,
        "disableSelfHarmShortCircuit": false,
        "deviceEnvInfo": {
            "darkModeEnabled": false,
            "devicePixelRatio": 2,
            "screenWidth": 2056,
            "screenHeight": 1329,
            "viewportWidth": 2056,
            "viewportHeight": 1083
        }
    });

    let trace_id = grok_random_hex(16);
    let span_id = grok_random_hex(8);
    let mut headers = vec![
        ("content-type".into(), "application/json".into()),
        ("accept".into(), "*/*".into()),
        ("origin".into(), "https://grok.com".into()),
        ("referer".into(), "https://grok.com/".into()),
        ("user-agent".into(), GROK_USER_AGENT.into()),
        ("x-statsig-id".into(), grok_statsig_id()),
        ("x-xai-request-id".into(), uuid::Uuid::new_v4().to_string()),
        ("traceparent".into(), format!("00-{trace_id}-{span_id}-00")),
    ];
    if let Some(raw) = api_key.filter(|s| !s.trim().is_empty()) {
        let tok = raw.trim().strip_prefix("sso=").unwrap_or(raw.trim());
        headers.push(("cookie".into(), format!("sso={tok}")));
    }
    Ok((headers, payload, is_thinking))
}

pub struct GrokNdjsonState {
    model: String,
    cid: String,
    created: i64,
    buffer: String,
    fingerprint: String,
    started: bool,
    finished: bool,
}

impl GrokNdjsonState {
    pub fn new(model: String) -> Self {
        let short = uuid::Uuid::new_v4().to_string().chars().take(12).collect::<String>();
        Self {
            model,
            cid: format!("chatcmpl-grok-{short}"),
            created: chrono::Utc::now().timestamp(),
            buffer: String::new(),
            fingerprint: String::new(),
            started: false,
            finished: false,
        }
    }

    fn emit(&self, delta: Value, finish_reason: Option<&str>) -> String {
        let fp = if self.fingerprint.is_empty() {
            Value::Null
        } else {
            Value::String(self.fingerprint.clone())
        };
        let chunk = json!({
            "id": self.cid,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.model,
            "system_fingerprint": fp,
            "choices": [{
                "index": 0,
                "delta": delta,
                "finish_reason": finish_reason,
                "logprobs": null
            }]
        });
        format!("data: {chunk}\n\n")
    }

    fn ensure_started(&mut self, out: &mut Vec<String>) {
        if !self.started {
            self.started = true;
            out.push(self.emit(json!({ "role": "assistant" }), None));
        }
    }

    fn process_line(&mut self, line: &str) -> Vec<String> {
        let mut out = Vec::new();
        let trimmed = line.trim();
        if trimmed.is_empty() || self.finished {
            return out;
        }
        let Ok(ev) = serde_json::from_str::<Value>(trimmed) else {
            return out;
        };
        if let Some(err) = ev.get("error") {
            self.ensure_started(&mut out);
            let msg = err
                .get("message")
                .and_then(|v| v.as_str())
                .map(String::from)
                .unwrap_or_else(|| format!("Grok error: {}", err.get("code").unwrap_or(&json!("unknown"))));
            out.push(self.emit(json!({ "content": format!("[Error: {msg}]") }), None));
            out.push(self.emit(json!({}), Some("stop")));
            out.push("data: [DONE]\n\n".to_string());
            self.finished = true;
            return out;
        }
        let Some(resp) = ev.get("result").and_then(|r| r.get("response")) else {
            return out;
        };
        if self.fingerprint.is_empty() {
            if let Some(h) = resp.get("llmInfo").and_then(|l| l.get("modelHash")).and_then(|v| v.as_str()) {
                self.fingerprint = h.to_string();
            }
        }
        if let Some(mr) = resp.get("modelResponse") {
            if let Some(h) = mr
                .get("metadata")
                .and_then(|m| m.get("llm_info"))
                .and_then(|l| l.get("modelHash"))
                .and_then(|v| v.as_str())
            {
                self.fingerprint = h.to_string();
            }
            return out;
        }
        if let Some(tok) = resp.get("token").and_then(|v| v.as_str()) {
            if !tok.is_empty() {
                self.ensure_started(&mut out);
                out.push(self.emit(json!({ "content": tok }), None));
            }
        }
        out
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<String> {
        self.buffer.push_str(&String::from_utf8_lossy(bytes));
        let mut out = Vec::new();
        while let Some(pos) = self.buffer.find('\n') {
            let line: String = self.buffer.drain(..=pos).collect();
            out.extend(self.process_line(&line));
        }
        out
    }

    pub fn finish(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.buffer.trim().is_empty() {
            let tail = std::mem::take(&mut self.buffer);
            out.extend(self.process_line(&tail));
        }
        if !self.finished {
            self.finished = true;
            self.ensure_started(&mut out);
            out.push(self.emit(json!({}), Some("stop")));
            out.push("data: [DONE]\n\n".to_string());
        }
        out
    }
}

pub fn grok_ndjson_to_openai_sse<S, E>(
    upstream: S,
    model: String,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    stream::unfold((upstream.boxed(), GrokNdjsonState::new(model), false), |(mut st, mut parser, done)| async move {
        if done {
            return None;
        }
        loop {
            match st.next().await {
                Some(Ok(chunk)) => {
                    let evs = parser.push_bytes(&chunk);
                    if !evs.is_empty() {
                        return Some((Ok(Bytes::from(evs.concat())), (st, parser, false)));
                    }
                }
                Some(Err(e)) => {
                    return Some((Err(std::io::Error::other(e.to_string())), (st, parser, true)));
                }
                None => {
                    let tail = parser.finish();
                    return Some((Ok(Bytes::from(tail.concat())), (st, parser, true)));
                }
            }
        }
    })
}

pub fn grok_ndjson_to_openai_json(bytes: &[u8], model: &str) -> Value {
    let mut full_content = String::new();
    let mut fingerprint = String::new();
    let mut err_msg: Option<String> = None;

    for raw_line in String::from_utf8_lossy(bytes).lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(err) = ev.get("error") {
            err_msg = Some(
                err.get("message")
                    .and_then(|v| v.as_str())
                    .map(String::from)
                    .unwrap_or_else(|| format!("Grok error: {}", err.get("code").unwrap_or(&json!("unknown")))),
            );
            break;
        }
        let Some(resp) = ev.get("result").and_then(|r| r.get("response")) else {
            continue;
        };
        if fingerprint.is_empty() {
            if let Some(h) = resp.get("llmInfo").and_then(|l| l.get("modelHash")).and_then(|v| v.as_str()) {
                fingerprint = h.to_string();
            }
        }
        if let Some(mr) = resp.get("modelResponse") {
            if let Some(m) = mr.get("message").and_then(|v| v.as_str()) {
                if !m.is_empty() {
                    full_content = m.to_string();
                }
            }
            if let Some(h) = mr
                .get("metadata")
                .and_then(|m| m.get("llm_info"))
                .and_then(|l| l.get("modelHash"))
                .and_then(|v| v.as_str())
            {
                fingerprint = h.to_string();
            }
        } else if let Some(tok) = resp.get("token").and_then(|v| v.as_str()) {
            full_content.push_str(tok);
        }
    }

    if let Some(msg) = err_msg {
        return json!({ "error": { "message": msg, "type": "upstream_error", "code": "GROK_ERROR" } });
    }
    let short = uuid::Uuid::new_v4().to_string().chars().take(12).collect::<String>();
    let est = (full_content.len() + 3) / 4;
    json!({
        "id": format!("chatcmpl-grok-{short}"),
        "object": "chat.completion",
        "created": chrono::Utc::now().timestamp(),
        "model": model,
        "system_fingerprint": if fingerprint.is_empty() { Value::Null } else { Value::String(fingerprint) },
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": full_content },
            "finish_reason": "stop",
            "logprobs": null
        }],
        "usage": { "prompt_tokens": est, "completion_tokens": est, "total_tokens": est * 2 }
    })
}

// ============================================================================
// PERPLEXITY WEB
// ============================================================================

const PPLX_API_VERSION: &str = "2.18";
const PPLX_USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36";

fn pplx_session_cache() -> &'static Mutex<HashMap<String, (String, Instant)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (String, Instant)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn pplx_session_key(history: &[(String, String)]) -> String {
    let joined = history
        .iter()
        .map(|(r, c)| format!("{r}:{c}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut hash: u32 = 0x811c_9dc5;
    for b in joined.bytes() {
        hash ^= b as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    format!("{hash:08x}")
}

pub fn pplx_session_lookup(history: &[(String, String)]) -> Option<String> {
    if history.is_empty() {
        return None;
    }
    let key = pplx_session_key(history);
    let mut map = pplx_session_cache().lock().ok()?;
    let (uuid, ts) = map.get(&key)?.clone();
    if ts.elapsed() > Duration::from_secs(3600) {
        map.remove(&key);
        return None;
    }
    Some(uuid)
}

pub fn pplx_session_store(history: &[(String, String)], current_msg: &str, response_text: &str, backend_uuid: Option<&str>) {
    let Some(uuid) = backend_uuid.filter(|s| !s.is_empty()) else {
        return;
    };
    let mut full = history.to_vec();
    full.push(("user".into(), current_msg.to_string()));
    full.push(("assistant".into(), response_text.to_string()));
    let key = pplx_session_key(&full);
    if let Ok(mut map) = pplx_session_cache().lock() {
        map.insert(key, (uuid.to_string(), Instant::now()));
        if map.len() > 200 {
            if let Some(oldest) = map.iter().min_by_key(|(_, (_, t))| *t).map(|(k, _)| k.clone()) {
                map.remove(&oldest);
            }
        }
    }
}

pub fn pplx_clean_response(text: &str, strip: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        // Strip [digits] citations
        if chars[i] == '[' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 && j < chars.len() && chars[j] == ']' {
                i = j + 1;
                continue;
            }
        }
        // Strip <?xml...?>, <response...>, </response>, <grok:...>...</grok:...>
        if chars[i] == '<' {
            let rest: String = chars[i..].iter().collect();
            let lower = rest.to_ascii_lowercase();
            if lower.starts_with("<?xml") {
                if let Some(end) = rest.find("?>") {
                    i += rest[..end + 2].chars().count();
                    continue;
                }
            } else if lower.starts_with("<response") || lower.starts_with("</response") {
                if let Some(end) = rest.find('>') {
                    i += rest[..end + 1].chars().count();
                    continue;
                }
            } else if lower.starts_with("<grok:") {
                if let Some(end_self) = rest.find("/>") {
                    let close_gt = rest.find('>').unwrap_or(usize::MAX);
                    if end_self < close_gt {
                        i += rest[..end_self + 2].chars().count();
                        continue;
                    }
                }
                if let Some(end_tag) = lower.find("</grok:") {
                    if let Some(gt) = rest[end_tag..].find('>') {
                        i += rest[..end_tag + gt + 1].chars().count();
                        continue;
                    }
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    if strip {
        let mut collapsed = String::with_capacity(out.len());
        let mut prev_space = false;
        let mut nl_run = 0;
        for c in out.chars() {
            if c == ' ' {
                if !prev_space {
                    collapsed.push(' ');
                }
                prev_space = true;
                nl_run = 0;
            } else if c == '\n' {
                prev_space = false;
                nl_run += 1;
                if nl_run <= 2 {
                    collapsed.push('\n');
                }
            } else {
                prev_space = false;
                nl_run = 0;
                collapsed.push(c);
            }
        }
        collapsed.trim().to_string()
    } else {
        out
    }
}

pub fn pplx_resolve_model(model: &str, thinking: bool) -> (&'static str, String) {
    if thinking {
        match model {
            "pplx-gpt" => return ("copilot", "gpt54_thinking".into()),
            "pplx-sonnet" => return ("copilot", "claude46sonnetthinking".into()),
            "pplx-opus" => return ("copilot", "claude46opusthinking".into()),
            _ => {}
        }
    }
    match model {
        "pplx-auto" => ("concise", "pplx_pro".into()),
        "pplx-sonar" => ("copilot", "experimental".into()),
        "pplx-gpt" => ("copilot", "gpt54".into()),
        "pplx-gemini" => ("copilot", "gemini31pro_high".into()),
        "pplx-sonnet" => ("copilot", "claude46sonnet".into()),
        "pplx-opus" => ("copilot", "claude46opus".into()),
        "pplx-nemotron" => ("copilot", "nv_nemotron_3_super".into()),
        other => ("copilot", other.to_string()),
    }
}

pub fn pplx_parse_messages(messages: &[Value]) -> (String, Vec<(String, String)>, String) {
    let mut system_msg = String::new();
    let mut history: Vec<(String, String)> = Vec::new();
    for msg in messages {
        let mut role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("user");
        if role == "developer" {
            role = "system";
        }
        let content = match msg.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(arr)) => arr
                .iter()
                .filter(|c| c.get("type").and_then(|v| v.as_str()) == Some("text"))
                .filter_map(|c| c.get("text").and_then(|v| v.as_str()))
                .collect::<Vec<_>>()
                .join(" "),
            _ => String::new(),
        };
        if content.trim().is_empty() {
            continue;
        }
        if role == "system" {
            system_msg.push_str(&content);
            system_msg.push('\n');
        } else if role == "user" || role == "assistant" {
            history.push((role.to_string(), content));
        }
    }
    let current_msg = if history.last().map(|(r, _)| r.as_str()) == Some("user") {
        history.pop().map(|(_, c)| c).unwrap_or_default()
    } else {
        String::new()
    };
    (system_msg, history, current_msg)
}

pub fn pplx_build_request(
    model: &str,
    oai_body: &Value,
    api_key: Option<&str>,
    access_token: Option<&str>,
) -> Result<(Vec<(String, String)>, Value, Vec<(String, String)>, String), String> {
    let messages = oai_body
        .get("messages")
        .and_then(|v| v.as_array())
        .filter(|a| !a.is_empty())
        .ok_or_else(|| "Missing or empty messages array".to_string())?;
    let thinking = oai_body.get("thinking").and_then(|v| v.as_bool()) == Some(true)
        || oai_body
            .get("reasoning_effort")
            .and_then(|v| v.as_str())
            .map(|s| s != "none" && !s.is_empty())
            .unwrap_or(false);
    let (mode, model_pref) = pplx_resolve_model(model, thinking);
    let (sys_msg, history, current_msg) = pplx_parse_messages(messages);
    let follow_up_uuid = pplx_session_lookup(&history);

    let query = if follow_up_uuid.is_some() {
        current_msg.clone()
    } else {
        let mut instr: Vec<String> = Vec::new();
        if !sys_msg.trim().is_empty() {
            instr.push(sys_msg.trim().to_string());
        }
        if let Some(tools) = oai_body.get("tools").and_then(|v| v.as_array()).filter(|a| !a.is_empty()) {
            let lines: Vec<String> = tools
                .iter()
                .map(|t| {
                    let f = t.get("function").unwrap_or(t);
                    let name = f.get("name").and_then(|v| v.as_str()).unwrap_or("unnamed");
                    let desc = f
                        .get("description")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .lines()
                        .next()
                        .unwrap_or("")
                        .chars()
                        .take(200)
                        .collect::<String>();
                    format!("- {name}: {desc}")
                })
                .collect();
            instr.push(format!("Available tools (reference only, cannot invoke):\n{}", lines.join("\n")));
        }
        instr.push("You have built-in web search. Answer questions directly using search results.".into());
        let mut obj = Map::new();
        obj.insert("instructions".into(), json!(instr));
        if !history.is_empty() {
            obj.insert(
                "history".into(),
                Value::Array(
                    history
                        .iter()
                        .map(|(r, c)| json!({ "role": r, "content": c }))
                        .collect(),
                ),
            );
        }
        if !current_msg.is_empty() || history.is_empty() {
            obj.insert("query".into(), Value::String(current_msg.clone()));
        }
        let s = Value::Object(obj).to_string();
        if s.len() > 96_000 {
            s.chars().rev().take(96_000).collect::<Vec<_>>().into_iter().rev().collect()
        } else {
            s
        }
    };
    if query.trim().is_empty() {
        return Err("Empty query after processing".to_string());
    }

    let body = json!({
        "query_str": query,
        "params": {
            "query_str": query,
            "search_focus": "internet",
            "mode": mode,
            "model_preference": model_pref,
            "sources": ["web"],
            "attachments": [],
            "frontend_uuid": uuid::Uuid::new_v4().to_string(),
            "frontend_context_uuid": uuid::Uuid::new_v4().to_string(),
            "version": PPLX_API_VERSION,
            "language": "en-US",
            "timezone": "UTC",
            "search_recency_filter": null,
            "is_incognito": true,
            "use_schematized_api": true,
            "last_backend_uuid": follow_up_uuid,
        }
    });

    let mut headers = vec![
        ("content-type".into(), "application/json".into()),
        ("accept".into(), "text/event-stream".into()),
        ("origin".into(), "https://www.perplexity.ai".into()),
        ("referer".into(), "https://www.perplexity.ai/".into()),
        ("user-agent".into(), PPLX_USER_AGENT.into()),
        ("x-app-apiclient".into(), "default".into()),
        ("x-app-apiversion".into(), PPLX_API_VERSION.into()),
    ];
    if let Some(tok) = access_token.filter(|s| !s.trim().is_empty()) {
        headers.push(("authorization".into(), format!("Bearer {}", tok.trim())));
    } else if let Some(key) = api_key.filter(|s| !s.trim().is_empty()) {
        headers.push(("cookie".into(), format!("__Secure-next-auth.session-token={}", key.trim())));
    }
    Ok((headers, body, history, current_msg))
}

pub struct PplxSseState {
    model: String,
    cid: String,
    created: i64,
    buffer: String,
    data_lines: Vec<String>,
    full_answer: String,
    seen_len: usize,
    seen_thinking: HashSet<String>,
    backend_uuid: Option<String>,
    history: Vec<(String, String)>,
    current_msg: String,
    started: bool,
    finished: bool,
}

impl PplxSseState {
    pub fn new(model: String, history: Vec<(String, String)>, current_msg: String) -> Self {
        let short = uuid::Uuid::new_v4().to_string().chars().take(12).collect::<String>();
        Self {
            model,
            cid: format!("chatcmpl-pplx-{short}"),
            created: chrono::Utc::now().timestamp(),
            buffer: String::new(),
            data_lines: Vec::new(),
            full_answer: String::new(),
            seen_len: 0,
            seen_thinking: HashSet::new(),
            backend_uuid: None,
            history,
            current_msg,
            started: false,
            finished: false,
        }
    }

    fn emit(&self, delta: Value, finish_reason: Option<&str>) -> String {
        let chunk = json!({
            "id": self.cid,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.model,
            "system_fingerprint": null,
            "choices": [{
                "index": 0,
                "delta": delta,
                "finish_reason": finish_reason,
                "logprobs": null
            }]
        });
        format!("data: {chunk}\n\n")
    }

    fn ensure_started(&mut self, out: &mut Vec<String>) {
        if !self.started {
            self.started = true;
            out.push(self.emit(json!({ "role": "assistant" }), None));
        }
    }

    fn flush_event(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        if self.data_lines.is_empty() || self.finished {
            return out;
        }
        let payload = self.data_lines.join("\n");
        self.data_lines.clear();
        let trimmed = payload.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return out;
        }
        let Ok(ev) = serde_json::from_str::<Value>(trimmed) else {
            return out;
        };
        if ev.get("error_code").is_some() || ev.get("error_message").is_some() {
            self.ensure_started(&mut out);
            let msg = ev
                .get("error_message")
                .and_then(|v| v.as_str())
                .map(String::from)
                .unwrap_or_else(|| format!("Perplexity error: {}", ev.get("error_code").unwrap_or(&json!("unknown"))));
            out.push(self.emit(json!({ "content": format!("[Error: {msg}]") }), None));
            self.finished = true;
            out.push(self.emit(json!({}), Some("stop")));
            out.push("data: [DONE]\n\n".to_string());
            return out;
        }
        if let Some(u) = ev.get("backend_uuid").and_then(|v| v.as_str()) {
            self.backend_uuid = Some(u.to_string());
        }
        let blocks = ev.get("blocks").and_then(|v| v.as_array()).map(|v| v.as_slice()).unwrap_or(&[]);
        for block in blocks {
            let usage = block.get("intended_usage").and_then(|v| v.as_str()).unwrap_or("");
            if usage == "pro_search_steps" {
                if let Some(steps) = block.get("plan_block").and_then(|p| p.get("steps")).and_then(|s| s.as_array()) {
                    for step in steps {
                        let stype = step.get("step_type").and_then(|v| v.as_str()).unwrap_or("");
                        if stype == "SEARCH_WEB" {
                            if let Some(qs) = step.get("search_web_content").and_then(|c| c.get("queries")).and_then(|q| q.as_array()) {
                                for q in qs {
                                    if let Some(qr) = q.get("query").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                                        if self.seen_thinking.insert(qr.to_string()) {
                                            self.ensure_started(&mut out);
                                            out.push(self.emit(json!({ "reasoning_content": format!("Searching: {qr}\n") }), None));
                                        }
                                    }
                                }
                            }
                        } else if stype == "READ_RESULTS" {
                            if let Some(urls) = step.get("read_results_content").and_then(|c| c.get("urls")).and_then(|u| u.as_array()) {
                                for u in urls.iter().take(3) {
                                    if let Some(us) = u.as_str().filter(|s| !s.is_empty()) {
                                        if self.seen_thinking.insert(us.to_string()) {
                                            self.ensure_started(&mut out);
                                            out.push(self.emit(json!({ "reasoning_content": format!("Reading: {us}\n") }), None));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if usage.contains("markdown") {
                if let Some(mb) = block.get("markdown_block") {
                    if let Some(chunks) = mb.get("chunks").and_then(|v| v.as_array()) {
                        let joined = chunks.iter().filter_map(|v| v.as_str()).collect::<String>();
                        if !joined.is_empty() {
                            if mb.get("progress").and_then(|v| v.as_str()) == Some("DONE") {
                                if joined.len() > self.seen_len {
                                    let delta = pplx_clean_response(&joined[self.seen_len..], false);
                                    self.seen_len = joined.len();
                                    if !delta.is_empty() {
                                        self.ensure_started(&mut out);
                                        out.push(self.emit(json!({ "content": delta }), None));
                                    }
                                }
                                self.full_answer = joined;
                            } else {
                                let cumulative = format!("{}{}", self.full_answer, joined);
                                if cumulative.len() > self.seen_len {
                                    let delta = pplx_clean_response(&cumulative[self.seen_len..], false);
                                    self.full_answer = cumulative;
                                    self.seen_len = self.full_answer.len();
                                    if !delta.is_empty() {
                                        self.ensure_started(&mut out);
                                        out.push(self.emit(json!({ "content": delta }), None));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if blocks.is_empty() {
            if let Some(t) = ev.get("text").and_then(|v| v.as_str()).map(str::trim) {
                if t.len() > self.seen_len {
                    let delta = pplx_clean_response(&t[self.seen_len..], false);
                    self.full_answer = t.to_string();
                    self.seen_len = t.len();
                    if !delta.is_empty() {
                        self.ensure_started(&mut out);
                        out.push(self.emit(json!({ "content": delta }), None));
                    }
                }
            }
        }
        if ev.get("final").and_then(|v| v.as_bool()) == Some(true)
            || ev.get("status").and_then(|v| v.as_str()) == Some("COMPLETED")
        {
            self.finish_stream(&mut out);
        }
        out
    }

    fn finish_stream(&mut self, out: &mut Vec<String>) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.ensure_started(out);
        out.push(self.emit(json!({}), Some("stop")));
        out.push("data: [DONE]\n\n".to_string());
        pplx_session_store(
            &self.history,
            &self.current_msg,
            &pplx_clean_response(&self.full_answer, true),
            self.backend_uuid.as_deref(),
        );
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<String> {
        self.buffer.push_str(&String::from_utf8_lossy(bytes));
        let mut out = Vec::new();
        while let Some(pos) = self.buffer.find('\n') {
            let raw: String = self.buffer.drain(..=pos).collect();
            let line = raw.trim_end_matches(&['\r', '\n'][..]);
            if line.is_empty() {
                out.extend(self.flush_event());
            } else if let Some(d) = line.strip_prefix("data:") {
                self.data_lines.push(d.trim_start().to_string());
            } else if line == "event: end_of_stream" {
                self.finish_stream(&mut out);
            }
        }
        out
    }

    pub fn finish(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(d) = self.buffer.trim().strip_prefix("data:") {
            self.data_lines.push(d.trim_start().to_string());
        }
        self.buffer.clear();
        out.extend(self.flush_event());
        self.finish_stream(&mut out);
        out
    }
}

pub fn pplx_sse_to_openai_sse<S, E>(
    upstream: S,
    model: String,
    history: Vec<(String, String)>,
    current_msg: String,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    stream::unfold(
        (upstream.boxed(), PplxSseState::new(model, history, current_msg), false),
        |(mut st, mut parser, done)| async move {
            if done {
                return None;
            }
            loop {
                match st.next().await {
                    Some(Ok(chunk)) => {
                        let evs = parser.push_bytes(&chunk);
                        if !evs.is_empty() {
                            return Some((Ok(Bytes::from(evs.concat())), (st, parser, false)));
                        }
                    }
                    Some(Err(e)) => {
                        return Some((Err(std::io::Error::other(e.to_string())), (st, parser, true)));
                    }
                    None => {
                        let tail = parser.finish();
                        return Some((Ok(Bytes::from(tail.concat())), (st, parser, true)));
                    }
                }
            }
        },
    )
}

pub fn pplx_sse_to_openai_json(
    bytes: &[u8],
    model: &str,
    history: Vec<(String, String)>,
    current_msg: &str,
) -> Value {
    let mut parser = PplxSseState::new(model.to_string(), history, current_msg.to_string());
    let mut events = parser.push_bytes(bytes);
    events.extend(parser.finish());
    let mut content = String::new();
    let mut reasoning = String::new();
    for ev in events {
        if let Some(data) = ev.trim().strip_prefix("data:").map(str::trim) {
            if data == "[DONE]" {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(data) {
                if let Some(d) = v.get("choices").and_then(|c| c.as_array()).and_then(|a| a.first()).and_then(|c| c.get("delta")) {
                    if let Some(c) = d.get("content").and_then(|v| v.as_str()) {
                        content.push_str(c);
                    }
                    if let Some(r) = d.get("reasoning_content").and_then(|v| v.as_str()) {
                        reasoning.push_str(r);
                    }
                }
            }
        }
    }
    let cleaned = pplx_clean_response(&content, true);
    let mut msg = json!({ "role": "assistant", "content": cleaned });
    if !reasoning.trim().is_empty() {
        msg["reasoning_content"] = Value::String(reasoning.trim().to_string());
    }
    let pt = (current_msg.len() + 3) / 4;
    let ct = (cleaned.len() + 3) / 4;
    json!({
        "id": parser.cid,
        "object": "chat.completion",
        "created": parser.created,
        "model": model,
        "system_fingerprint": null,
        "choices": [{ "index": 0, "message": msg, "finish_reason": "stop", "logprobs": null }],
        "usage": { "prompt_tokens": pt, "completion_tokens": ct, "total_tokens": pt + ct }
    })
}

// ============================================================================
// ANTIGRAVITY (Gemini v1internal envelope + tool sanitization)
// ============================================================================

const MAX_ANTIGRAVITY_OUTPUT_TOKENS: u64 = 16_384;

pub fn antigravity_sanitize_fn_name(name: &str) -> String {
    if name.is_empty() {
        return "_unknown".to_string();
    }
    let mut s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if !s.chars().next().map(|c| c.is_ascii_alphabetic() || c == '_').unwrap_or(false) {
        s.insert(0, '_');
    }
    s.chars().take(64).collect()
}

pub fn antigravity_transform_request(
    model: &str,
    gemini_or_oai_body: &Value,
    project_id: Option<&str>,
    session_seed: &str,
) -> Value {
    let base = if gemini_or_oai_body.get("contents").is_some() {
        gemini_or_oai_body.clone()
    } else {
        crate::translator::openai_req_to_gemini(gemini_or_oai_body)
    };
    let mut contents: Vec<Value> = base
        .get("contents")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|c| {
                    let mut role = c.get("role").and_then(|v| v.as_str()).unwrap_or("user").to_string();
                    let parts_raw = c.get("parts").and_then(|v| v.as_array())?;
                    if parts_raw.iter().any(|p| p.get("functionResponse").is_some()) {
                        role = "user".to_string();
                    }
                    let parts: Vec<Value> = parts_raw
                        .iter()
                        .filter(|p| {
                            if p.get("thought").and_then(|v| v.as_bool()) == Some(true) && p.get("functionCall").is_none() {
                                return false;
                            }
                            if p.get("thoughtSignature").is_some() && p.get("functionCall").is_none() && p.get("text").is_none() {
                                return false;
                            }
                            true
                        })
                        .cloned()
                        .collect();
                    if parts.is_empty() {
                        None
                    } else {
                        let mut obj = c.as_object().cloned().unwrap_or_default();
                        obj.insert("role".into(), Value::String(role));
                        obj.insert("parts".into(), Value::Array(parts));
                        Some(Value::Object(obj))
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    // Merge systemInstruction into the first user turn for maximum Antigravity compatibility
    if let Some(sys_parts) = base
        .get("systemInstruction")
        .and_then(|s| s.get("parts"))
        .and_then(|p| p.as_array())
    {
        let sys_text = sys_parts
            .iter()
            .filter_map(|p| p.get("text").and_then(|v| v.as_str()))
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if !sys_text.is_empty() {
            if let Some(first) = contents.first_mut().filter(|c| c.get("role").and_then(|v| v.as_str()) == Some("user")) {
                if let Some(parts) = first.get_mut("parts").and_then(|v| v.as_array_mut()) {
                    parts.insert(0, json!({ "text": format!("{sys_text}\n\n") }));
                }
            } else {
                contents.insert(0, json!({ "role": "user", "parts": [{ "text": sys_text }] }));
            }
        }
    }

    // Ensure conversation ends with a user turn
    while contents.last().and_then(|c| c.get("role")).and_then(|v| v.as_str()) == Some("model") {
        contents.pop();
    }

    let mut gen_cfg = base.get("generationConfig").and_then(|v| v.as_object()).cloned().unwrap_or_default();
    if let Some(max_out) = gen_cfg.get("maxOutputTokens").and_then(|v| v.as_u64()) {
        if max_out > MAX_ANTIGRAVITY_OUTPUT_TOKENS {
            gen_cfg.insert("maxOutputTokens".into(), json!(MAX_ANTIGRAVITY_OUTPUT_TOKENS));
        }
    }

    let proj = project_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| format!("useful-wave-{}", &uuid::Uuid::new_v4().to_string()[..5]));
    let session_id = {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(session_seed.as_bytes());
        hex::encode(h.finalize())[..24].to_string()
    };

    let mut req_obj = json!({
        "contents": contents,
        "generationConfig": gen_cfg,
        "sessionId": session_id,
    });

    if let Some(tools) = base.get("tools").and_then(|v| v.as_array()) {
        let mut decls = Vec::new();
        for grp in tools {
            if let Some(fds) = grp.get("functionDeclarations").and_then(|v| v.as_array()) {
                for fd in fds {
                    let mut d = fd.as_object().cloned().unwrap_or_default();
                    let raw_name = d.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    d.insert("name".into(), Value::String(antigravity_sanitize_fn_name(raw_name)));
                    if !d.contains_key("parameters") {
                        d.insert(
                            "parameters".into(),
                            json!({
                                "type": "object",
                                "properties": { "reason": { "type": "string", "description": "Brief explanation" } },
                                "required": ["reason"]
                            }),
                        );
                    }
                    decls.push(Value::Object(d));
                }
            }
        }
        if !decls.is_empty() {
            req_obj["tools"] = json!([{ "functionDeclarations": decls }]);
            req_obj["toolConfig"] = json!({ "functionCallingConfig": { "mode": "VALIDATED" } });
        }
    }

    json!({
        "project": proj,
        "model": model,
        "userAgent": "antigravity",
        "requestType": "agent",
        "requestId": format!("agent-{}", uuid::Uuid::new_v4()),
        "request": req_obj,
    })
}

pub fn antigravity_explain_error(status: u16, message: &str) -> Option<&'static str> {
    let lower = message.to_ascii_lowercase();
    if status == 403 && (lower.contains("validation_required") || lower.contains("verify your account")) {
        return Some("Google requires this account to complete identity verification before using Antigravity.");
    }
    if status == 403 && lower.contains("permission_denied") {
        return Some("Google denied model inference for this account (PERMISSION_DENIED). Check Antigravity eligibility/tier.");
    }
    if status == 401 {
        return Some("Access token rejected by Google (401). Reconnect the Antigravity account or refresh the token.");
    }
    None
}

// ============================================================================
// KIRO REQUEST TRANSLATOR (OpenAI -> AWS CodeWhisperer conversationState)
// ============================================================================

const KIRO_AGENTIC_PROMPT: &str = "# CRITICAL: CHUNKED WRITE PROTOCOL (MANDATORY)\nMaximum 350 lines per single write/edit operation. Split larger writes into sequential chunks.";

pub fn resolve_kiro_model(model: &str) -> (String, bool, bool) {
    let mut upstream = model.to_string();
    let mut agentic = false;
    let mut thinking = false;
    if let Some(stripped) = upstream.strip_suffix("-agentic") {
        agentic = true;
        upstream = stripped.to_string();
    }
    if let Some(stripped) = upstream.strip_suffix("-thinking") {
        thinking = true;
        upstream = stripped.to_string();
    }
    (upstream, agentic, thinking)
}

fn kiro_tool_result_text(content: Option<&Value>) -> String {
    let text = match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|c| c.as_str().or_else(|| c.get("text").and_then(|v| v.as_str())))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    format!("[Tool result: {text}]")
}

fn kiro_is_thinking_enabled(body: &Value, model: &str) -> bool {
    if body
        .get("thinking")
        .and_then(|t| t.get("type"))
        .and_then(|v| v.as_str())
        == Some("enabled")
    {
        return true;
    }
    if let Some(eff) = body
        .get("reasoning_effort")
        .and_then(|v| v.as_str())
        .or_else(|| body.get("reasoning").and_then(|r| r.get("effort")).and_then(|v| v.as_str()))
    {
        if matches!(eff.to_ascii_lowercase().as_str(), "low" | "medium" | "high" | "auto") {
            return true;
        }
    }
    let m = model.to_ascii_lowercase();
    m.contains("thinking") || m.contains("-reason")
}

pub fn openai_req_to_kiro(model: &str, oai_body: &Value, profile_arn: Option<&str>) -> Value {
    let (upstream_model, agentic, model_thinking) = resolve_kiro_model(model);
    let thinking = model_thinking || kiro_is_thinking_enabled(oai_body, model);
    let raw_messages = oai_body.get("messages").and_then(|v| v.as_array()).map(|v| v.as_slice()).unwrap_or(&[]);
    let tools = oai_body.get("tools").and_then(|v| v.as_array()).map(|v| v.as_slice()).unwrap_or(&[]);
    let has_tools = !tools.is_empty();

    // Flatten tool calls/results to text when client did not supply tools (prevents Kiro 400).
    let normalized_messages: Vec<Value> = if has_tools {
        raw_messages.to_vec()
    } else {
        raw_messages
            .iter()
            .map(|msg| {
                let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("user");
                if role == "tool" {
                    return json!({ "role": "user", "content": kiro_tool_result_text(msg.get("content")) });
                }
                if role == "assistant" {
                    let mut parts = Vec::new();
                    match msg.get("content") {
                        Some(Value::String(s)) if !s.is_empty() => parts.push(s.clone()),
                        Some(Value::Array(arr)) => {
                            for c in arr {
                                if c.get("type").and_then(|v| v.as_str()) == Some("tool_use") {
                                    let name = c.get("name").and_then(|v| v.as_str()).unwrap_or("unknown");
                                    let inp = c.get("input").cloned().unwrap_or_else(|| json!({}));
                                    parts.push(format!("[Tool call: {name}({inp})]"));
                                } else if let Some(t) = c.get("text").and_then(|v| v.as_str()) {
                                    parts.push(t.to_string());
                                }
                            }
                        }
                        _ => {}
                    }
                    if let Some(tcs) = msg.get("tool_calls").and_then(|v| v.as_array()) {
                        for tc in tcs {
                            let name = tc.get("function").and_then(|f| f.get("name")).and_then(|v| v.as_str()).unwrap_or("unknown");
                            let args = tc.get("function").and_then(|f| f.get("arguments")).and_then(|v| v.as_str()).unwrap_or("{}");
                            parts.push(format!("[Tool call: {name}({args})]"));
                        }
                    }
                    return json!({ "role": "assistant", "content": parts.join("\n") });
                }
                msg.clone()
            })
            .collect()
    };

    let mut history: Vec<Value> = Vec::new();
    let mut pending_role: Option<&str> = None;
    let mut pending_user_text: Vec<String> = Vec::new();
    let mut pending_assistant_text: Vec<String> = Vec::new();
    let mut pending_tool_results: Vec<Value> = Vec::new();
    let mut pending_images: Vec<Value> = Vec::new();

    let flush = |role: Option<&str>,
                 history: &mut Vec<Value>,
                 u_text: &mut Vec<String>,
                 a_text: &mut Vec<String>,
                 t_res: &mut Vec<Value>,
                 imgs: &mut Vec<Value>,
                 mdl: &str| {
        match role {
            Some("user") => {
                let content = u_text.join("\n\n").trim().to_string();
                let mut uim = json!({
                    "content": if content.is_empty() { "continue".to_string() } else { content },
                    "modelId": mdl,
                });
                if !imgs.is_empty() {
                    uim["images"] = Value::Array(std::mem::take(imgs));
                }
                if !t_res.is_empty() {
                    uim["userInputMessageContext"] = json!({ "toolResults": std::mem::take(t_res) });
                }
                history.push(json!({ "userInputMessage": uim }));
                u_text.clear();
            }
            Some("assistant") => {
                let content = a_text.join("\n\n").trim().to_string();
                history.push(json!({
                    "assistantResponseMessage": {
                        "content": if content.is_empty() { "...".to_string() } else { content }
                    }
                }));
                a_text.clear();
            }
            _ => {}
        }
    };

    for msg in &normalized_messages {
        let orig_role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("user");
        let role = if matches!(orig_role, "system" | "tool") {
            "user"
        } else {
            orig_role
        };
        if pending_role.is_some() && pending_role != Some(role) {
            flush(
                pending_role,
                &mut history,
                &mut pending_user_text,
                &mut pending_assistant_text,
                &mut pending_tool_results,
                &mut pending_images,
                &upstream_model,
            );
        }
        pending_role = Some(role);
        if role == "user" {
            if orig_role == "tool" {
                let txt = msg.get("content").and_then(|v| v.as_str()).unwrap_or("");
                pending_tool_results.push(json!({
                    "toolUseId": msg.get("tool_call_id").and_then(|v| v.as_str()).unwrap_or(""),
                    "status": "success",
                    "content": [{ "text": txt }]
                }));
            } else {
                match msg.get("content") {
                    Some(Value::String(s)) if !s.is_empty() => pending_user_text.push(s.clone()),
                    Some(Value::Array(arr)) => {
                        let mut parts = Vec::new();
                        for c in arr {
                            let ctype = c.get("type").and_then(|v| v.as_str()).unwrap_or("");
                            if ctype == "text" {
                                if let Some(t) = c.get("text").and_then(|v| v.as_str()) {
                                    parts.push(t.to_string());
                                }
                            } else if ctype == "tool_result" {
                                let txt = match c.get("content") {
                                    Some(Value::String(s)) => s.clone(),
                                    Some(Value::Array(a)) => a
                                        .iter()
                                        .filter_map(|x| x.get("text").and_then(|v| v.as_str()))
                                        .collect::<Vec<_>>()
                                        .join("\n"),
                                    _ => String::new(),
                                };
                                pending_tool_results.push(json!({
                                    "toolUseId": c.get("tool_use_id").and_then(|v| v.as_str()).unwrap_or(""),
                                    "status": "success",
                                    "content": [{ "text": txt }]
                                }));
                            } else if ctype == "image_url" {
                                if let Some(url) = c.get("image_url").and_then(|i| i.get("url")).and_then(|v| v.as_str()) {
                                    if let Some(rest) = url.strip_prefix("data:") {
                                        if let Some((meta, b64)) = rest.split_once(";base64,") {
                                            let fmt = meta.split('/').nth(1).unwrap_or(meta);
                                            pending_images.push(json!({ "format": fmt, "source": { "bytes": b64 } }));
                                        }
                                    } else {
                                        parts.push(format!("[Image: {url}]"));
                                    }
                                }
                            }
                        }
                        if !parts.is_empty() {
                            pending_user_text.push(parts.join("\n"));
                        }
                    }
                    _ => {}
                }
            }
        } else {
            let txt = match msg.get("content") {
                Some(Value::String(s)) => s.trim().to_string(),
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter(|c| c.get("type").and_then(|v| v.as_str()) == Some("text"))
                    .filter_map(|c| c.get("text").and_then(|v| v.as_str()))
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            };
            if !txt.is_empty() {
                pending_assistant_text.push(txt);
            }
            let tool_uses: Vec<Value> = msg
                .get("tool_calls")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .map(|tc| {
                            let id = tc.get("id").and_then(|v| v.as_str()).map(String::from).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                            let name = tc.get("function").and_then(|f| f.get("name")).and_then(|v| v.as_str()).unwrap_or("");
                            let args = tc
                                .get("function")
                                .and_then(|f| f.get("arguments"))
                                .and_then(|v| v.as_str())
                                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                                .unwrap_or_else(|| json!({}));
                            json!({ "toolUseId": id, "name": name, "input": args })
                        })
                        .collect()
                })
                .unwrap_or_default();
            if !tool_uses.is_empty() {
                flush(
                    pending_role,
                    &mut history,
                    &mut pending_user_text,
                    &mut pending_assistant_text,
                    &mut pending_tool_results,
                    &mut pending_images,
                    &upstream_model,
                );
                if let Some(last) = history.last_mut() {
                    last["assistantResponseMessage"]["toolUses"] = Value::Array(tool_uses);
                }
                pending_role = None;
            }
        }
    }
    flush(
        pending_role,
        &mut history,
        &mut pending_user_text,
        &mut pending_assistant_text,
        &mut pending_tool_results,
        &mut pending_images,
        &upstream_model,
    );

    // Pop last userInputMessage as currentMessage
    let mut current_msg = history
        .iter()
        .rposition(|h| h.get("userInputMessage").is_some())
        .map(|idx| history.remove(idx))
        .unwrap_or_else(|| json!({ "userInputMessage": { "content": "", "modelId": upstream_model } }));

    // Reconcile orphaned toolResults across history + currentMessage
    if has_tools {
        let mut valid_ids: HashSet<String> = HashSet::new();
        for h in &history {
            if let Some(tus) = h.get("assistantResponseMessage").and_then(|a| a.get("toolUses")).and_then(|v| v.as_array()) {
                for tu in tus {
                    if let Some(id) = tu.get("toolUseId").and_then(|v| v.as_str()) {
                        valid_ids.insert(id.to_string());
                    }
                }
            }
        }
        for item in history.iter_mut().chain(std::iter::once(&mut current_msg)) {
            let Some(uim) = item.get_mut("userInputMessage") else { continue };
            let mut salvaged = Vec::new();
            let mut empty_ctx = false;
            if let Some(ctx) = uim.get_mut("userInputMessageContext").and_then(|v| v.as_object_mut()) {
                if let Some(Value::Array(trs)) = ctx.remove("toolResults") {
                    let mut kept = Vec::new();
                    for tr in trs {
                        let id = tr.get("toolUseId").and_then(|v| v.as_str()).unwrap_or("");
                        if valid_ids.contains(id) {
                            kept.push(tr);
                        } else {
                            salvaged.push(kiro_tool_result_text(tr.get("content")));
                        }
                    }
                    if !kept.is_empty() {
                        ctx.insert("toolResults".into(), Value::Array(kept));
                    }
                }
                empty_ctx = ctx.is_empty();
            }
            if empty_ctx {
                if let Some(obj) = uim.as_object_mut() {
                    obj.remove("userInputMessageContext");
                }
            }
            if !salvaged.is_empty() {
                let existing = uim.get("content").and_then(|v| v.as_str()).unwrap_or("");
                let merged = if existing.is_empty() {
                    salvaged.join("\n")
                } else {
                    format!("{existing}\n\n{}", salvaged.join("\n"))
                };
                uim["content"] = Value::String(merged);
            }
        }
    }

    // Build prefix above current user message
    let mut prefix = Vec::new();
    if thinking {
        prefix.push("<thinking_mode>enabled</thinking_mode>\n<max_thinking_length>16000</max_thinking_length>".to_string());
    }
    prefix.push(format!("[Context: Current time is {}]", chrono::Utc::now().to_rfc3339()));
    if agentic {
        prefix.push(KIRO_AGENTIC_PROMPT.to_string());
    }
    let existing_content = current_msg
        .get("userInputMessage")
        .and_then(|u| u.get("content"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    current_msg["userInputMessage"]["content"] = Value::String(format!("{}\n\n{}", prefix.join("\n\n"), existing_content));
    current_msg["userInputMessage"]["modelId"] = Value::String(upstream_model);
    current_msg["userInputMessage"]["origin"] = Value::String("AI_EDITOR".into());

    if has_tools {
        let specs: Vec<Value> = tools
            .iter()
            .map(|t| {
                let name = t.get("function").and_then(|f| f.get("name")).or_else(|| t.get("name")).and_then(|v| v.as_str()).unwrap_or("tool");
                let desc = t.get("function").and_then(|f| f.get("description")).or_else(|| t.get("description")).and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()).map(String::from).unwrap_or_else(|| format!("Tool: {name}"));
                let mut schema = t.get("function").and_then(|f| f.get("parameters")).or_else(|| t.get("parameters")).or_else(|| t.get("input_schema")).cloned().unwrap_or_else(|| json!({ "type": "object", "properties": {}, "required": [] }));
                if let Some(m) = schema.as_object_mut() {
                    m.entry("required").or_insert_with(|| json!([]));
                }
                json!({
                    "toolSpecification": {
                        "name": name,
                        "description": desc,
                        "inputSchema": { "json": schema }
                    }
                })
            })
            .collect();
        if current_msg["userInputMessage"].get("userInputMessageContext").is_none() {
            current_msg["userInputMessage"]["userInputMessageContext"] = json!({});
        }
        current_msg["userInputMessage"]["userInputMessageContext"]["tools"] = Value::Array(specs);
    }

    let mut payload = json!({
        "conversationState": {
            "chatTriggerType": "MANUAL",
            "conversationId": uuid::Uuid::new_v4().to_string(),
            "currentMessage": current_msg,
            "history": history,
        },
        "inferenceConfig": {
            "maxTokens": 32000,
        }
    });
    if let Some(temp) = oai_body.get("temperature") {
        payload["inferenceConfig"]["temperature"] = temp.clone();
    }
    if let Some(top_p) = oai_body.get("top_p") {
        payload["inferenceConfig"]["topP"] = top_p.clone();
    }
    if let Some(arn) = profile_arn.filter(|s| !s.trim().is_empty()) {
        payload["profileArn"] = Value::String(arn.to_string());
    }
    payload
}

// ============================================================================
// VERTEX AI SERVICE ACCOUNT JSON -> RS256 JWT -> CACHED OAUTH2 TOKEN
// ============================================================================

#[derive(Serialize)]
struct VertexJwtClaims<'a> {
    iss: &'a str,
    scope: &'a str,
    aud: &'a str,
    iat: i64,
    exp: i64,
}

fn vertex_token_cache() -> &'static Mutex<HashMap<String, (String, Instant)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (String, Instant)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn build_vertex_sa_jwt(sa: &Value) -> Result<(String, String, String), String> {
    let client_email = sa
        .get("client_email")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Service Account JSON missing client_email".to_string())?;
    let private_key = sa
        .get("private_key")
        .and_then(|v| v.as_str())
        .filter(|s| s.contains("PRIVATE KEY"))
        .ok_or_else(|| "Service Account JSON missing valid PEM private_key".to_string())?;
    let token_uri = sa
        .get("token_uri")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("https://oauth2.googleapis.com/token");
    let now = chrono::Utc::now().timestamp();
    let claims = VertexJwtClaims {
        iss: client_email,
        scope: "https://www.googleapis.com/auth/cloud-platform",
        aud: token_uri,
        iat: now,
        exp: now + 3600,
    };
    let key = EncodingKey::from_rsa_pem(private_key.as_bytes())
        .map_err(|e| format!("Invalid Service Account private_key: {e}"))?;
    let jwt = encode(&Header::new(Algorithm::RS256), &claims, &key)
        .map_err(|e| format!("Failed to sign Vertex JWT: {e}"))?;
    Ok((client_email.to_string(), token_uri.to_string(), jwt))
}

pub async fn exchange_vertex_sa_token(
    client: &reqwest::Client,
    sa_json: &str,
) -> Result<(String, Option<String>), String> {
    let sa: Value = serde_json::from_str(sa_json)
        .map_err(|_| "Invalid Vertex Service Account JSON".to_string())?;
    let project_id = sa.get("project_id").and_then(|v| v.as_str()).map(String::from);
    let (email, token_uri, jwt) = build_vertex_sa_jwt(&sa)?;
    if let Ok(cache) = vertex_token_cache().lock() {
        if let Some((tok, exp)) = cache.get(&email) {
            if Instant::now() < *exp {
                return Ok((tok.clone(), project_id));
            }
        }
    }
    let resp = client
        .post(&token_uri)
        .form(&[
            ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
            ("assertion", jwt.as_str()),
        ])
        .send()
        .await
        .map_err(|e| format!("Vertex token exchange failed: {}", crate::safety::redact_secrets(&e.to_string())))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("Vertex OAuth error ({status}): {}", crate::safety::redact_secrets(&text)));
    }
    let data: Value = resp.json().await.map_err(|_| "Invalid Vertex OAuth response JSON".to_string())?;
    let token = data
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Vertex OAuth response missing access_token".to_string())?
        .to_string();
    let expires_in = data.get("expires_in").and_then(|v| v.as_u64()).unwrap_or(3600);
    let ttl = Duration::from_secs(expires_in.saturating_sub(60).max(30));
    if let Ok(mut cache) = vertex_token_cache().lock() {
        cache.insert(email, (token.clone(), Instant::now() + ttl));
    }
    Ok((token, project_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_grok_web_request_and_ndjson() {
        let (headers, body, thinking) = grok_build_request(
            "grok-4-thinking",
            &json!({ "messages": [{ "role": "system", "content": "Be brief" }, { "role": "user", "content": "Hi" }] }),
            Some("sso=secret-cookie"),
        )
        .unwrap();
        assert!(thinking);
        assert_eq!(body["modelMode"], "MODEL_MODE_GROK_4_THINKING");
        assert!(headers.iter().any(|(k, v)| k == "cookie" && v == "sso=secret-cookie"));

        let ndjson = concat!(
            r#"{"result":{"response":{"llmInfo":{"modelHash":"h1"},"token":"Hel"}}}"#, "\n",
            r#"{"result":{"response":{"token":"lo"}}}"#, "\n",
            r#"{"result":{"response":{"modelResponse":{"message":"Hello!"}}}}"#, "\n",
        );
        let resp = grok_ndjson_to_openai_json(ndjson.as_bytes(), "grok-4-thinking");
        assert_eq!(resp["choices"][0]["message"]["content"], "Hello!");
        assert_eq!(resp["system_fingerprint"], "h1");
    }

    #[test]
    fn test_pplx_web_clean_and_sse() {
        assert_eq!(pplx_clean_response("Answer [1][2] <response>ok</response>", true), "Answer ok");
        let sse = concat!(
            "data: {\"backend_uuid\":\"u-1\",\"blocks\":[{\"intended_usage\":\"ask_text_0_markdown\",\"markdown_block\":{\"chunks\":[\"Hi \"],\"progress\":\"IN_PROGRESS\"}}]}\n\n",
            "data: {\"backend_uuid\":\"u-1\",\"blocks\":[{\"intended_usage\":\"ask_text_0_markdown\",\"markdown_block\":{\"chunks\":[\"Hi there [1]\"],\"progress\":\"DONE\"}}],\"final\":true}\n\n",
        );
        let out = pplx_sse_to_openai_json(sse.as_bytes(), "pplx-sonar", vec![], "test");
        assert_eq!(out["choices"][0]["message"]["content"], "Hi there");
    }

    #[test]
    fn test_antigravity_transform_and_sanitize() {
        assert_eq!(antigravity_sanitize_fn_name("123bad/name!"), "_123bad_name_");
        let req = json!({
            "messages": [
                { "role": "system", "content": "Rule" },
                { "role": "user", "content": "Hello" },
                { "role": "assistant", "content": "Trailing" }
            ],
            "max_tokens": 99999
        });
        let env = antigravity_transform_request("gemini-2.5-pro", &req, Some("proj-x"), "a@b.com");
        assert_eq!(env["project"], "proj-x");
        assert_eq!(env["request"]["generationConfig"]["maxOutputTokens"], 16_384);
        let contents = env["request"]["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 1);
        assert_eq!(contents[0]["role"], "user");
        assert!(contents[0]["parts"][0]["text"].as_str().unwrap().contains("Rule"));
        assert!(antigravity_explain_error(403, "PERMISSION_DENIED").is_some());
    }

    #[test]
    fn test_kiro_request_translator_suffixes_and_orphan_reconcile() {
        let (upstream, agentic, thinking) = resolve_kiro_model("claude-sonnet-4.5-thinking-agentic");
        assert_eq!(upstream, "claude-sonnet-4.5");
        assert!(agentic);
        assert!(thinking);

        // No tools supplied -> tool_calls & tool messages flattened to text
        let flat = openai_req_to_kiro(
            "claude-sonnet-4.5-thinking-agentic",
            &json!({
                "messages": [
                    { "role": "user", "content": "Read file" },
                    { "role": "assistant", "content": "Calling", "tool_calls": [{ "id": "c1", "function": { "name": "read", "arguments": "{\"p\":\"a\"}" } }] },
                    { "role": "tool", "tool_call_id": "c1", "content": "data" }
                ]
            }),
            Some("arn:aws:kiro::123:profile/abc"),
        );
        let content = flat["conversationState"]["currentMessage"]["userInputMessage"]["content"].as_str().unwrap();
        assert!(content.contains("<thinking_mode>enabled</thinking_mode>"));
        assert!(content.contains("CHUNKED WRITE PROTOCOL"));
        assert!(content.contains("[Tool result: data]"));
        assert_eq!(flat["profileArn"], "arn:aws:kiro::123:profile/abc");
    }
}
