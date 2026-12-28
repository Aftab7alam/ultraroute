use bytes::Bytes;
use futures_util::stream::{self, Stream};
use futures_util::StreamExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

/// RFC 2104 HMAC-SHA256 hex digest using the existing `sha2` crate.
pub fn hmac_sha256_hex(key: &[u8], data: &[u8]) -> String {
    const BLOCK_SIZE: usize = 64;
    let mut k_pad = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let digest = Sha256::digest(key);
        k_pad[..digest.len()].copy_from_slice(&digest);
    } else {
        k_pad[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= k_pad[i];
        opad[i] ^= k_pad[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    hex::encode(outer.finalize())
}

// ============================================================================
// Anthropic Messages <-> OpenAI Chat Completions
// ============================================================================

pub fn anthropic_req_to_openai(body: &Value) -> Value {
    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("");
    let stream = body.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
    let mut messages: Vec<Value> = Vec::new();

    if let Some(sys) = body.get("system") {
        let sys_text = extract_text_from_value(sys);
        if !sys_text.is_empty() {
            messages.push(json!({ "role": "system", "content": sys_text }));
        }
    }

    if let Some(arr) = body.get("messages").and_then(|v| v.as_array()) {
        for m in arr {
            let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("user");
            match m.get("content") {
                Some(Value::String(s)) => {
                    messages.push(json!({ "role": role, "content": s }));
                }
                Some(Value::Array(blocks)) => {
                    let mut tool_calls: Vec<Value> = Vec::new();
                    let mut tool_results: Vec<Value> = Vec::new();
                    let mut content_parts: Vec<Value> = Vec::new();
                    let mut text_only = true;

                    for b in blocks {
                        let btype = b.get("type").and_then(|v| v.as_str()).unwrap_or("");
                        match btype {
                            "text" => {
                                let t = b.get("text").and_then(|v| v.as_str()).unwrap_or("");
                                content_parts.push(json!({ "type": "text", "text": t }));
                            }
                            "image" => {
                                text_only = false;
                                if let Some(src) = b.get("source") {
                                    let stype = src.get("type").and_then(|v| v.as_str()).unwrap_or("");
                                    if stype == "base64" {
                                        let mime = src
                                            .get("media_type")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or("image/png");
                                        let data = src.get("data").and_then(|v| v.as_str()).unwrap_or("");
                                        content_parts.push(json!({
                                            "type": "image_url",
                                            "image_url": { "url": format!("data:{mime};base64,{data}") }
                                        }));
                                    } else if stype == "url" {
                                        let url = src.get("url").and_then(|v| v.as_str()).unwrap_or("");
                                        content_parts.push(json!({
                                            "type": "image_url",
                                            "image_url": { "url": url }
                                        }));
                                    }
                                }
                            }
                            "tool_use" => {
                                let id = b
                                    .get("id")
                                    .and_then(|v| v.as_str())
                                    .map(|s| s.to_string())
                                    .unwrap_or_else(|| format!("call_{}", uuid::Uuid::new_v4()));
                                let name = b.get("name").and_then(|v| v.as_str()).unwrap_or("");
                                let input = b.get("input").cloned().unwrap_or_else(|| json!({}));
                                let args = serde_json::to_string(&input).unwrap_or_else(|_| "{}".into());
                                tool_calls.push(json!({
                                    "id": id,
                                    "type": "function",
                                    "function": { "name": name, "arguments": args }
                                }));
                            }
                            "tool_result" => {
                                let id = b.get("tool_use_id").and_then(|v| v.as_str()).unwrap_or("");
                                let content = match b.get("content") {
                                    Some(Value::String(s)) => s.clone(),
                                    Some(v) => extract_text_from_value(v),
                                    None => String::new(),
                                };
                                tool_results.push(json!({
                                    "role": "tool",
                                    "tool_call_id": id,
                                    "content": content,
                                }));
                            }
                            _ => {}
                        }
                    }

                    // Anthropic puts tool_result blocks in a user message; OpenAI expects separate role:"tool" messages
                    if !tool_results.is_empty() {
                        messages.extend(tool_results);
                    }

                    if !content_parts.is_empty() || !tool_calls.is_empty() {
                        let content_val = if content_parts.is_empty() {
                            Value::Null
                        } else if text_only {
                            let joined = content_parts
                                .iter()
                                .filter_map(|p| p.get("text").and_then(|v| v.as_str()))
                                .collect::<Vec<_>>()
                                .join("\n");
                            Value::String(joined)
                        } else {
                            Value::Array(content_parts)
                        };
                        let mut msg = json!({ "role": role, "content": content_val });
                        if !tool_calls.is_empty() {
                            msg["tool_calls"] = Value::Array(tool_calls);
                        }
                        messages.push(msg);
                    }
                }
                _ => {
                    messages.push(json!({ "role": role, "content": "" }));
                }
            }
        }
    }

    let mut out = json!({
        "model": model,
        "messages": messages,
        "stream": stream,
    });
    for (src, dst) in [
        ("max_tokens", "max_tokens"),
        ("temperature", "temperature"),
        ("top_p", "top_p"),
        ("stop_sequences", "stop"),
    ] {
        if let Some(v) = body.get(src) {
            out[dst] = v.clone();
        }
    }
    if let Some(tools) = body.get("tools").and_then(|v| v.as_array()) {
        let converted: Vec<Value> = tools
            .iter()
            .filter_map(|t| {
                let name = t.get("name")?.as_str()?;
                Some(json!({
                    "type": "function",
                    "function": {
                        "name": name,
                        "description": t.get("description").cloned().unwrap_or(json!("")),
                        "parameters": t.get("input_schema").cloned().unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
                    }
                }))
            })
            .collect();
        if !converted.is_empty() {
            out["tools"] = Value::Array(converted);
        }
    }
    if let Some(tc) = body.get("tool_choice") {
        let mapped = match tc.get("type").and_then(|v| v.as_str()) {
            Some("auto") => json!("auto"),
            Some("any") => json!("required"),
            Some("none") => json!("none"),
            Some("tool") => json!({
                "type": "function",
                "function": { "name": tc.get("name").and_then(|v| v.as_str()).unwrap_or("") }
            }),
            _ => tc.clone(),
        };
        out["tool_choice"] = mapped;
    }
    out
}

pub fn openai_resp_to_anthropic(oai: &Value, requested_model: &str) -> Value {
    let choice = oai
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|a| a.first());
    let msg = choice.and_then(|c| c.get("message"));
    let mut content: Vec<Value> = Vec::new();

    if let Some(thinking) = msg
        .and_then(|m| m.get("reasoning_content"))
        .and_then(|v| v.as_str())
    {
        if !thinking.is_empty() {
            content.push(json!({ "type": "thinking", "thinking": thinking }));
        }
    }
    if let Some(text) = msg.and_then(|m| m.get("content")).and_then(|v| v.as_str()) {
        if !text.is_empty() {
            content.push(json!({ "type": "text", "text": text }));
        }
    }
    if let Some(tcs) = msg
        .and_then(|m| m.get("tool_calls"))
        .and_then(|v| v.as_array())
    {
        for tc in tcs {
            let id = tc
                .get("id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("toolu_{}", uuid::Uuid::new_v4()));
            let name = tc
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let args_str = tc
                .get("function")
                .and_then(|f| f.get("arguments"))
                .and_then(|v| v.as_str())
                .unwrap_or("{}");
            let input: Value = serde_json::from_str(args_str).unwrap_or_else(|_| json!({}));
            content.push(json!({
                "type": "tool_use",
                "id": id,
                "name": name,
                "input": input,
            }));
        }
    }
    if content.is_empty() {
        content.push(json!({ "type": "text", "text": "" }));
    }

    let stop_reason = match choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(|v| v.as_str())
    {
        Some("length") => "max_tokens",
        Some("tool_calls") | Some("function_call") => "tool_use",
        Some("stop") | None => "end_turn",
        Some(other) => other,
    };
    let input_tokens = oai
        .get("usage")
        .and_then(|u| u.get("prompt_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let output_tokens = oai
        .get("usage")
        .and_then(|u| u.get("completion_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    json!({
        "id": oai.get("id").cloned().unwrap_or_else(|| json!(format!("msg_{}", uuid::Uuid::new_v4()))),
        "type": "message",
        "role": "assistant",
        "model": if requested_model.is_empty() {
            oai.get("model").and_then(|v| v.as_str()).unwrap_or("")
        } else {
            requested_model
        },
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": {
            "input_tokens": input_tokens,
            "output_tokens": output_tokens,
        }
    })
}

pub fn openai_req_to_anthropic(body: &Value) -> Value {
    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("");
    let stream = body.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
    let mut system_parts: Vec<String> = Vec::new();
    let mut messages: Vec<Value> = Vec::new();

    if let Some(arr) = body.get("messages").and_then(|v| v.as_array()) {
        for m in arr {
            let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("user");
            if role == "system" || role == "developer" {
                let t = m.get("content").map(extract_text_from_value).unwrap_or_default();
                if !t.is_empty() {
                    system_parts.push(t);
                }
                continue;
            }
            if role == "tool" {
                let call_id = m.get("tool_call_id").and_then(|v| v.as_str()).unwrap_or("");
                let txt = m.get("content").map(extract_text_from_value).unwrap_or_default();
                messages.push(json!({
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": call_id,
                        "content": txt,
                    }]
                }));
                continue;
            }

            let mut blocks: Vec<Value> = Vec::new();
            match m.get("content") {
                Some(Value::String(s)) if !s.is_empty() => {
                    blocks.push(json!({ "type": "text", "text": s }));
                }
                Some(Value::Array(parts)) => {
                    for p in parts {
                        match p.get("type").and_then(|v| v.as_str()) {
                            Some("text") => {
                                blocks.push(json!({
                                    "type": "text",
                                    "text": p.get("text").and_then(|v| v.as_str()).unwrap_or("")
                                }));
                            }
                            Some("image_url") => {
                                let url = p
                                    .get("image_url")
                                    .and_then(|i| i.get("url").or(Some(i)))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                if let Some(rest) = url.strip_prefix("data:") {
                                    if let Some((meta, data)) = rest.split_once(";base64,") {
                                        blocks.push(json!({
                                            "type": "image",
                                            "source": {
                                                "type": "base64",
                                                "media_type": meta,
                                                "data": data,
                                            }
                                        }));
                                    }
                                } else if !url.is_empty() {
                                    blocks.push(json!({
                                        "type": "image",
                                        "source": { "type": "url", "url": url }
                                    }));
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            if let Some(tcs) = m.get("tool_calls").and_then(|v| v.as_array()) {
                for tc in tcs {
                    let id = tc.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    let name = tc
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let args_str = tc
                        .get("function")
                        .and_then(|f| f.get("arguments"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("{}");
                    let input: Value = serde_json::from_str(args_str).unwrap_or_else(|_| json!({}));
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": id,
                        "name": name,
                        "input": input,
                    }));
                }
            }
            if blocks.is_empty() {
                blocks.push(json!({ "type": "text", "text": "" }));
            }
            messages.push(json!({
                "role": if role == "assistant" { "assistant" } else { "user" },
                "content": blocks,
            }));
        }
    }

    let max_tokens = body
        .get("max_completion_tokens")
        .or_else(|| body.get("max_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(4096);
    let mut out = json!({
        "model": model,
        "messages": messages,
        "max_tokens": max_tokens,
        "stream": stream,
    });
    if !system_parts.is_empty() {
        out["system"] = Value::String(system_parts.join("\n"));
    }
    if let Some(t) = body.get("temperature") {
        out["temperature"] = t.clone();
    }
    if let Some(p) = body.get("top_p") {
        out["top_p"] = p.clone();
    }
    if let Some(stop) = body.get("stop") {
        out["stop_sequences"] = if stop.is_array() {
            stop.clone()
        } else {
            json!([stop])
        };
    }
    if let Some(tools) = body.get("tools").and_then(|v| v.as_array()) {
        let converted: Vec<Value> = tools
            .iter()
            .filter_map(|t| {
                let f = t.get("function")?;
                let name = f.get("name")?.as_str()?;
                Some(json!({
                    "name": name,
                    "description": f.get("description").cloned().unwrap_or(json!("")),
                    "input_schema": f.get("parameters").cloned().unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
                }))
            })
            .collect();
        if !converted.is_empty() {
            out["tools"] = Value::Array(converted);
        }
    }
    out
}

pub fn anthropic_resp_to_openai(anth: &Value, requested_model: &str) -> Value {
    let mut text_parts: Vec<String> = Vec::new();
    let mut reasoning_parts: Vec<String> = Vec::new();
    let mut tool_calls: Vec<Value> = Vec::new();

    if let Some(arr) = anth.get("content").and_then(|v| v.as_array()) {
        for b in arr {
            match b.get("type").and_then(|v| v.as_str()) {
                Some("text") => {
                    if let Some(t) = b.get("text").and_then(|v| v.as_str()) {
                        text_parts.push(t.to_string());
                    }
                }
                Some("thinking") => {
                    if let Some(t) = b.get("thinking").and_then(|v| v.as_str()) {
                        reasoning_parts.push(t.to_string());
                    }
                }
                Some("tool_use") => {
                    let id = b.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    let name = b.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let input = b.get("input").cloned().unwrap_or_else(|| json!({}));
                    tool_calls.push(json!({
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": serde_json::to_string(&input).unwrap_or_else(|_| "{}".into()),
                        }
                    }));
                }
                _ => {}
            }
        }
    }

    let finish_reason = match anth.get("stop_reason").and_then(|v| v.as_str()) {
        Some("max_tokens") => "length",
        Some("tool_use") => "tool_calls",
        _ => "stop",
    };
    let in_tok = anth
        .get("usage")
        .and_then(|u| u.get("input_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let out_tok = anth
        .get("usage")
        .and_then(|u| u.get("output_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    let mut message = json!({
        "role": "assistant",
        "content": if text_parts.is_empty() && !tool_calls.is_empty() {
            Value::Null
        } else {
            Value::String(text_parts.join(""))
        },
    });
    if !reasoning_parts.is_empty() {
        message["reasoning_content"] = Value::String(reasoning_parts.join(""));
    }
    if !tool_calls.is_empty() {
        message["tool_calls"] = Value::Array(tool_calls);
    }

    json!({
        "id": anth.get("id").cloned().unwrap_or_else(|| json!(format!("chatcmpl-{}", uuid::Uuid::new_v4()))),
        "object": "chat.completion",
        "created": chrono::Utc::now().timestamp(),
        "model": if requested_model.is_empty() {
            anth.get("model").and_then(|v| v.as_str()).unwrap_or("")
        } else {
            requested_model
        },
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish_reason,
        }],
        "usage": {
            "prompt_tokens": in_tok,
            "completion_tokens": out_tok,
            "total_tokens": in_tok + out_tok,
        }
    })
}

pub fn estimate_anthropic_tokens(body: &Value) -> u64 {
    let mut chars = 0usize;
    if let Some(sys) = body.get("system") {
        chars += extract_text_from_value(sys).len();
    }
    if let Some(arr) = body.get("messages").and_then(|v| v.as_array()) {
        for m in arr {
            if let Some(c) = m.get("content") {
                chars += extract_text_from_value(c).len();
            }
        }
    }
    if let Some(tools) = body.get("tools") {
        chars += tools.to_string().len() / 2;
    }
    ((chars as f64) / 4.0).ceil() as u64
}

// ============================================================================
// Gemini generateContent <-> OpenAI Chat Completions
// ============================================================================

pub fn gemini_req_to_openai(body: &Value, model: &str, stream: bool) -> Value {
    let mut messages: Vec<Value> = Vec::new();
    if let Some(sys) = body.get("systemInstruction") {
        let t = extract_gemini_parts_text(sys.get("parts"));
        if !t.is_empty() {
            messages.push(json!({ "role": "system", "content": t }));
        }
    }
    if let Some(contents) = body.get("contents").and_then(|v| v.as_array()) {
        for c in contents {
            let role = match c.get("role").and_then(|v| v.as_str()) {
                Some("model") => "assistant",
                Some("system") => "system",
                _ => "user",
            };
            let t = extract_gemini_parts_text(c.get("parts"));
            messages.push(json!({ "role": role, "content": t }));
        }
    }
    let mut out = json!({
        "model": model,
        "messages": messages,
        "stream": stream,
    });
    if let Some(cfg) = body.get("generationConfig") {
        if let Some(mt) = cfg.get("maxOutputTokens") {
            out["max_tokens"] = mt.clone();
        }
        if let Some(temp) = cfg.get("temperature") {
            out["temperature"] = temp.clone();
        }
        if let Some(top_p) = cfg.get("topP") {
            out["top_p"] = top_p.clone();
        }
        if let Some(stops) = cfg.get("stopSequences") {
            out["stop"] = stops.clone();
        }
    }
    out
}

pub fn openai_resp_to_gemini(oai: &Value) -> Value {
    let choice = oai
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|a| a.first());
    let text = choice
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let finish_reason = match choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(|v| v.as_str())
    {
        Some("length") => "MAX_TOKENS",
        _ => "STOP",
    };
    let in_tok = oai
        .get("usage")
        .and_then(|u| u.get("prompt_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let out_tok = oai
        .get("usage")
        .and_then(|u| u.get("completion_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    json!({
        "candidates": [{
            "content": {
                "role": "model",
                "parts": [{ "text": text }],
            },
            "finishReason": finish_reason,
            "index": 0,
        }],
        "usageMetadata": {
            "promptTokenCount": in_tok,
            "candidatesTokenCount": out_tok,
            "totalTokenCount": in_tok + out_tok,
        }
    })
}

pub fn openai_req_to_gemini(body: &Value) -> Value {
    let mut system_parts: Vec<Value> = Vec::new();
    let mut contents: Vec<Value> = Vec::new();

    if let Some(arr) = body.get("messages").and_then(|v| v.as_array()) {
        for m in arr {
            let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("user");
            if role == "system" || role == "developer" {
                let t = m.get("content").map(extract_text_from_value).unwrap_or_default();
                if !t.is_empty() {
                    system_parts.push(json!({ "text": t }));
                }
                continue;
            }
            if role == "tool" {
                let name = m.get("name").and_then(|v| v.as_str()).unwrap_or("tool");
                let text = m.get("content").map(extract_text_from_value).unwrap_or_default();
                contents.push(json!({
                    "role": "user",
                    "parts": [{
                        "functionResponse": {
                            "name": name,
                            "response": { "result": text },
                        }
                    }]
                }));
                continue;
            }

            let mut parts: Vec<Value> = Vec::new();
            match m.get("content") {
                Some(Value::String(s)) if !s.is_empty() => {
                    parts.push(json!({ "text": s }));
                }
                Some(Value::Array(items)) => {
                    for it in items {
                        match it.get("type").and_then(|v| v.as_str()) {
                            Some("text") => {
                                parts.push(json!({
                                    "text": it.get("text").and_then(|v| v.as_str()).unwrap_or("")
                                }));
                            }
                            Some("image_url") => {
                                let url = it
                                    .get("image_url")
                                    .and_then(|i| i.get("url").or(Some(i)))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                if let Some(rest) = url.strip_prefix("data:") {
                                    if let Some((mime, data)) = rest.split_once(";base64,") {
                                        parts.push(json!({
                                            "inlineData": { "mimeType": mime, "data": data }
                                        }));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            if let Some(tcs) = m.get("tool_calls").and_then(|v| v.as_array()) {
                for tc in tcs {
                    let name = tc
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let args_str = tc
                        .get("function")
                        .and_then(|f| f.get("arguments"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("{}");
                    let args: Value = serde_json::from_str(args_str).unwrap_or_else(|_| json!({}));
                    parts.push(json!({ "functionCall": { "name": name, "args": args } }));
                }
            }
            if parts.is_empty() {
                parts.push(json!({ "text": "" }));
            }
            contents.push(json!({
                "role": if role == "assistant" { "model" } else { "user" },
                "parts": parts,
            }));
        }
    }

    let mut out = json!({ "contents": contents });
    if !system_parts.is_empty() {
        out["systemInstruction"] = json!({ "parts": system_parts });
    }
    let mut cfg = serde_json::Map::new();
    if let Some(mt) = body
        .get("max_completion_tokens")
        .or_else(|| body.get("max_tokens"))
    {
        cfg.insert("maxOutputTokens".into(), mt.clone());
    }
    if let Some(t) = body.get("temperature") {
        cfg.insert("temperature".into(), t.clone());
    }
    if let Some(p) = body.get("top_p") {
        cfg.insert("topP".into(), p.clone());
    }
    if let Some(s) = body.get("stop") {
        cfg.insert(
            "stopSequences".into(),
            if s.is_array() { s.clone() } else { json!([s]) },
        );
    }
    if !cfg.is_empty() {
        out["generationConfig"] = Value::Object(cfg);
    }
    if let Some(tools) = body.get("tools").and_then(|v| v.as_array()) {
        let decls: Vec<Value> = tools
            .iter()
            .filter_map(|t| {
                let f = t.get("function")?;
                let name = f.get("name")?.as_str()?;
                Some(json!({
                    "name": name,
                    "description": f.get("description").cloned().unwrap_or(json!("")),
                    "parameters": f.get("parameters").cloned().unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
                }))
            })
            .collect();
        if !decls.is_empty() {
            out["tools"] = json!([{ "functionDeclarations": decls }]);
        }
    }
    out
}

pub fn gemini_resp_to_openai(gem: &Value, requested_model: &str) -> Value {
    let root = gem.get("response").unwrap_or(gem);
    let cand = root
        .get("candidates")
        .and_then(|c| c.as_array())
        .and_then(|a| a.first());
    let parts = cand
        .and_then(|c| c.get("content"))
        .and_then(|ct| ct.get("parts"))
        .and_then(|p| p.as_array());

    let mut text_parts: Vec<String> = Vec::new();
    let mut tool_calls: Vec<Value> = Vec::new();
    if let Some(arr) = parts {
        for p in arr {
            if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                text_parts.push(t.to_string());
            } else if let Some(fc) = p.get("functionCall") {
                let name = fc.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                tool_calls.push(json!({
                    "id": format!("call_{}", uuid::Uuid::new_v4()),
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": serde_json::to_string(&args).unwrap_or_else(|_| "{}".into()),
                    }
                }));
            }
        }
    }

    let finish_reason = if !tool_calls.is_empty() {
        "tool_calls"
    } else {
        match cand.and_then(|c| c.get("finishReason")).and_then(|v| v.as_str()) {
            Some("MAX_TOKENS") => "length",
            _ => "stop",
        }
    };
    let in_tok = root
        .get("usageMetadata")
        .and_then(|u| u.get("promptTokenCount"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let out_tok = root
        .get("usageMetadata")
        .and_then(|u| u.get("candidatesTokenCount"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    let mut msg = json!({
        "role": "assistant",
        "content": if text_parts.is_empty() && !tool_calls.is_empty() {
            Value::Null
        } else {
            Value::String(text_parts.join(""))
        },
    });
    if !tool_calls.is_empty() {
        msg["tool_calls"] = Value::Array(tool_calls);
    }

    json!({
        "id": format!("chatcmpl-{}", uuid::Uuid::new_v4()),
        "object": "chat.completion",
        "created": chrono::Utc::now().timestamp(),
        "model": requested_model,
        "choices": [{
            "index": 0,
            "message": msg,
            "finish_reason": finish_reason,
        }],
        "usage": {
            "prompt_tokens": in_tok,
            "completion_tokens": out_tok,
            "total_tokens": in_tok + out_tok,
        }
    })
}

// ============================================================================
// OpenAI Responses API <-> Chat Completions
// ============================================================================

pub fn responses_req_to_openai(body: &Value) -> Value {
    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("");
    let stream = body.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
    let mut messages: Vec<Value> = Vec::new();
    if let Some(inst) = body.get("instructions").and_then(|v| v.as_str()) {
        if !inst.is_empty() {
            messages.push(json!({ "role": "system", "content": inst }));
        }
    }
    match body.get("input") {
        Some(Value::String(s)) => messages.push(json!({ "role": "user", "content": s })),
        Some(Value::Array(arr)) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    messages.push(json!({ "role": "user", "content": s }));
                } else {
                    let role = item.get("role").and_then(|v| v.as_str()).unwrap_or("user");
                    let content = item
                        .get("content")
                        .cloned()
                        .unwrap_or_else(|| Value::String(String::new()));
                    messages.push(json!({ "role": role, "content": content }));
                }
            }
        }
        _ => {}
    }

    let mut out = json!({
        "model": model,
        "messages": messages,
        "stream": stream,
    });
    if let Some(mt) = body.get("max_output_tokens") {
        if !mt.is_null() {
            out["max_tokens"] = mt.clone();
        }
    }
    if let Some(t) = body.get("temperature") {
        out["temperature"] = t.clone();
    }
    if let Some(tools) = body.get("tools") {
        out["tools"] = tools.clone();
    }
    out
}

pub fn openai_req_to_responses(body: &Value) -> Value {
    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("");
    let stream = body.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
    let mut instructions: Vec<String> = Vec::new();
    let mut input: Vec<Value> = Vec::new();

    if let Some(arr) = body.get("messages").and_then(|v| v.as_array()) {
        for m in arr {
            let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("user");
            if role == "system" || role == "developer" {
                let t = m.get("content").map(extract_text_from_value).unwrap_or_default();
                if !t.is_empty() {
                    instructions.push(t);
                }
                continue;
            }
            let text = m.get("content").map(extract_text_from_value).unwrap_or_default();
            let ctype = if role == "assistant" { "output_text" } else { "input_text" };
            input.push(json!({
                "role": role,
                "content": [{ "type": ctype, "text": text }],
            }));
        }
    }

    let mut out = json!({
        "model": model,
        "input": input,
        "stream": stream,
        "store": false,
    });
    if !instructions.is_empty() {
        out["instructions"] = Value::String(instructions.join("\n"));
    }
    if let Some(mt) = body.get("max_tokens") {
        out["max_output_tokens"] = mt.clone();
    }
    out
}

pub fn openai_resp_to_responses(oai: &Value, requested_model: &str) -> Value {
    let text = oai
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|a| a.first())
        .and_then(|x| x.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let resp_id = format!("resp_{}", uuid::Uuid::new_v4());
    json!({
        "id": resp_id,
        "object": "response",
        "created_at": chrono::Utc::now().timestamp(),
        "status": "completed",
        "model": requested_model,
        "output_text": text,
        "output": [{
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [{ "type": "output_text", "text": text, "annotations": [] }]
        }],
        "usage": oai.get("usage").cloned().unwrap_or_else(|| json!({})),
    })
}

pub fn responses_resp_to_openai(resp: &Value, requested_model: &str) -> Value {
    let mut text = resp
        .get("output_text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if text.is_empty() {
        if let Some(arr) = resp.get("output").and_then(|v| v.as_array()) {
            for item in arr {
                if let Some(parts) = item.get("content").and_then(|v| v.as_array()) {
                    for p in parts {
                        if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                            text.push_str(t);
                        }
                    }
                }
            }
        }
    }
    let in_tok = resp
        .get("usage")
        .and_then(|u| u.get("input_tokens").or_else(|| u.get("prompt_tokens")))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let out_tok = resp
        .get("usage")
        .and_then(|u| u.get("output_tokens").or_else(|| u.get("completion_tokens")))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    json!({
        "id": resp.get("id").cloned().unwrap_or_else(|| json!(format!("chatcmpl-{}", uuid::Uuid::new_v4()))),
        "object": "chat.completion",
        "created": chrono::Utc::now().timestamp(),
        "model": requested_model,
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": text },
            "finish_reason": "stop",
        }],
        "usage": {
            "prompt_tokens": in_tok,
            "completion_tokens": out_tok,
            "total_tokens": in_tok + out_tok,
        }
    })
}

pub fn compact_responses_input(body: &Value) -> Value {
    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("");
    let raw_items = body
        .get("input")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let keep_recent = 6usize;
    let compacted = if raw_items.len() <= keep_recent {
        raw_items
    } else {
        let split_at = raw_items.len() - keep_recent;
        let summary_chars: usize = raw_items[..split_at]
            .iter()
            .map(|i| i.to_string().len())
            .sum();
        let mut out = vec![json!({
            "role": "developer",
            "content": format!("[Compacted {} earlier items (~{} chars)]", split_at, summary_chars)
        })];
        out.extend_from_slice(&raw_items[split_at..]);
        out
    };
    json!({
        "id": format!("resp_cmp_{}", uuid::Uuid::new_v4()),
        "object": "response.compaction",
        "model": model,
        "output": compacted,
        "usage": { "input_tokens": 0, "output_tokens": 0, "total_tokens": 0 },
    })
}

// ============================================================================
// Chunk-boundary-safe SSE Stream Translators
// ============================================================================

#[derive(Default)]
struct OaiToAnthropicSseState {
    started: bool,
    text_block_open: bool,
    text_block_idx: usize,
    next_block_idx: usize,
    tool_blocks: HashMap<usize, usize>,
    msg_id: String,
    model: String,
    input_tokens: u64,
    output_tokens: u64,
    finish_reason: Option<String>,
    closed: bool,
}

impl OaiToAnthropicSseState {
    fn new(model: String) -> Self {
        Self {
            msg_id: format!("msg_{}", uuid::Uuid::new_v4()),
            model,
            ..Default::default()
        }
    }

    fn process_line(&mut self, line: &str) -> Vec<String> {
        let mut events = Vec::new();
        let trimmed = line.trim();
        let Some(data) = trimmed.strip_prefix("data:") else {
            return events;
        };
        let payload = data.trim();
        if payload == "[DONE]" {
            if !self.closed {
                events.extend(self.finalize());
            }
            return events;
        }
        let Ok(chunk) = serde_json::from_str::<Value>(payload) else {
            return events;
        };
        if !self.started {
            self.started = true;
            if let Some(id) = chunk.get("id").and_then(|v| v.as_str()) {
                self.msg_id = id.to_string();
            }
            events.push(sse_event(
                "message_start",
                &json!({
                    "type": "message_start",
                    "message": {
                        "id": self.msg_id,
                        "type": "message",
                        "role": "assistant",
                        "model": self.model,
                        "content": [],
                        "stop_reason": null,
                        "stop_sequence": null,
                        "usage": { "input_tokens": self.input_tokens, "output_tokens": 0 }
                    }
                }),
            ));
        }

        if let Some(u) = chunk.get("usage") {
            if let Some(p) = u.get("prompt_tokens").and_then(|v| v.as_u64()) {
                self.input_tokens = p;
            }
            if let Some(c) = u.get("completion_tokens").and_then(|v| v.as_u64()) {
                self.output_tokens = c;
            }
        }

        let Some(choice) = chunk
            .get("choices")
            .and_then(|c| c.as_array())
            .and_then(|a| a.first())
        else {
            return events;
        };

        if let Some(fr) = choice.get("finish_reason").and_then(|v| v.as_str()) {
            self.finish_reason = Some(fr.to_string());
        }

        let Some(delta) = choice.get("delta") else {
            return events;
        };

        if let Some(text) = delta.get("content").and_then(|v| v.as_str()) {
            if !text.is_empty() {
                if !self.text_block_open {
                    let idx = self.next_block_idx;
                    self.next_block_idx += 1;
                    self.text_block_idx = idx;
                    self.text_block_open = true;
                    events.push(sse_event(
                        "content_block_start",
                        &json!({
                            "type": "content_block_start",
                            "index": idx,
                            "content_block": { "type": "text", "text": "" }
                        }),
                    ));
                }
                events.push(sse_event(
                    "content_block_delta",
                    &json!({
                        "type": "content_block_delta",
                        "index": self.text_block_idx,
                        "delta": { "type": "text_delta", "text": text }
                    }),
                ));
            }
        }

        if let Some(tcs) = delta.get("tool_calls").and_then(|v| v.as_array()) {
            for tc in tcs {
                let oai_idx = tc.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                let block_idx = if let Some(&existing) = self.tool_blocks.get(&oai_idx) {
                    existing
                } else {
                    if self.text_block_open {
                        events.push(sse_event(
                            "content_block_stop",
                            &json!({ "type": "content_block_stop", "index": self.text_block_idx }),
                        ));
                        self.text_block_open = false;
                    }
                    let idx = self.next_block_idx;
                    self.next_block_idx += 1;
                    self.tool_blocks.insert(oai_idx, idx);
                    let id = tc
                        .get("id")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| format!("toolu_{}", uuid::Uuid::new_v4()));
                    let name = tc
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    events.push(sse_event(
                        "content_block_start",
                        &json!({
                            "type": "content_block_start",
                            "index": idx,
                            "content_block": { "type": "tool_use", "id": id, "name": name, "input": {} }
                        }),
                    ));
                    idx
                };
                if let Some(partial) = tc
                    .get("function")
                    .and_then(|f| f.get("arguments"))
                    .and_then(|v| v.as_str())
                {
                    if !partial.is_empty() {
                        events.push(sse_event(
                            "content_block_delta",
                            &json!({
                                "type": "content_block_delta",
                                "index": block_idx,
                                "delta": { "type": "input_json_delta", "partial_json": partial }
                            }),
                        ));
                    }
                }
            }
        }

        events
    }

    fn finalize(&mut self) -> Vec<String> {
        let mut events = Vec::new();
        if self.closed {
            return events;
        }
        self.closed = true;
        if !self.started {
            self.started = true;
            events.push(sse_event(
                "message_start",
                &json!({
                    "type": "message_start",
                    "message": {
                        "id": self.msg_id,
                        "type": "message",
                        "role": "assistant",
                        "model": self.model,
                        "content": [],
                        "stop_reason": null,
                        "stop_sequence": null,
                        "usage": { "input_tokens": self.input_tokens, "output_tokens": 0 }
                    }
                }),
            ));
        }
        if self.text_block_open {
            events.push(sse_event(
                "content_block_stop",
                &json!({ "type": "content_block_stop", "index": self.text_block_idx }),
            ));
            self.text_block_open = false;
        }
        for (_, idx) in self.tool_blocks.drain() {
            events.push(sse_event(
                "content_block_stop",
                &json!({ "type": "content_block_stop", "index": idx }),
            ));
        }
        let stop_reason = match self.finish_reason.as_deref() {
            Some("length") => "max_tokens",
            Some("tool_calls") | Some("function_call") => "tool_use",
            _ => "end_turn",
        };
        events.push(sse_event(
            "message_delta",
            &json!({
                "type": "message_delta",
                "delta": { "stop_reason": stop_reason, "stop_sequence": null },
                "usage": { "output_tokens": self.output_tokens }
            }),
        ));
        events.push(sse_event("message_stop", &json!({ "type": "message_stop" })));
        events
    }
}

pub fn openai_sse_to_anthropic_sse<S, E>(
    byte_stream: S,
    model: String,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: std::fmt::Display + Send + 'static,
{
    let state = (byte_stream, String::new(), OaiToAnthropicSseState::new(model), false);
    stream::unfold(state, |(mut s, mut buf, mut st, done)| async move {
        if done {
            return None;
        }
        loop {
            if let Some(pos) = buf.find('\n') {
                let line = buf.drain(..=pos).collect::<String>();
                let evs = st.process_line(&line);
                if !evs.is_empty() {
                    return Some((Ok(Bytes::from(evs.join(""))), (s, buf, st, false)));
                }
                continue;
            }
            match s.next().await {
                Some(Ok(chunk)) => {
                    buf.push_str(&String::from_utf8_lossy(&chunk));
                }
                Some(Err(e)) => {
                    return Some((Err(std::io::Error::other(e.to_string())), (s, buf, st, true)));
                }
                None => {
                    let mut out = String::new();
                    if !buf.trim().is_empty() {
                        out.push_str(&st.process_line(&buf).join(""));
                    }
                    out.push_str(&st.finalize().join(""));
                    if out.is_empty() {
                        return None;
                    }
                    return Some((Ok(Bytes::from(out)), (s, String::new(), st, true)));
                }
            }
        }
    })
}

pub fn openai_sse_to_responses_sse<S, E>(
    byte_stream: S,
    model: String,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: std::fmt::Display + Send + 'static,
{
    let resp_id = format!("resp_{}", uuid::Uuid::new_v4());
    let state = (byte_stream, String::new(), model, resp_id, String::new(), false, false);
    stream::unfold(state, |(mut s, mut buf, model, resp_id, mut full_text, mut started, done)| async move {
        if done {
            return None;
        }
        loop {
            if let Some(pos) = buf.find('\n') {
                let line = buf.drain(..=pos).collect::<String>();
                let trimmed = line.trim();
                let Some(data) = trimmed.strip_prefix("data:") else {
                    continue;
                };
                let payload = data.trim();
                if payload == "[DONE]" {
                    let mut out = String::new();
                    if !started {
                        out.push_str(&sse_event(
                            "response.created",
                            &json!({ "type": "response.created", "response": { "id": resp_id, "object": "response", "status": "in_progress", "model": model } }),
                        ));
                    }
                    out.push_str(&sse_event(
                        "response.completed",
                        &json!({
                            "type": "response.completed",
                            "response": {
                                "id": resp_id,
                                "object": "response",
                                "status": "completed",
                                "model": model,
                                "output_text": full_text,
                                "output": [{
                                    "type": "message",
                                    "role": "assistant",
                                    "status": "completed",
                                    "content": [{ "type": "output_text", "text": full_text, "annotations": [] }]
                                }]
                            }
                        }),
                    ));
                    return Some((Ok(Bytes::from(out)), (s, buf, model, resp_id, full_text, true, true)));
                }
                let Ok(chunk) = serde_json::from_str::<Value>(payload) else {
                    continue;
                };
                let mut out = String::new();
                if !started {
                    started = true;
                    out.push_str(&sse_event(
                        "response.created",
                        &json!({ "type": "response.created", "response": { "id": resp_id, "object": "response", "status": "in_progress", "model": model } }),
                    ));
                }
                if let Some(delta) = chunk
                    .get("choices")
                    .and_then(|c| c.as_array())
                    .and_then(|a| a.first())
                    .and_then(|c| c.get("delta"))
                    .and_then(|d| d.get("content"))
                    .and_then(|v| v.as_str())
                {
                    if !delta.is_empty() {
                        full_text.push_str(delta);
                        out.push_str(&sse_event(
                            "response.output_text.delta",
                            &json!({
                                "type": "response.output_text.delta",
                                "item_id": resp_id,
                                "output_index": 0,
                                "content_index": 0,
                                "delta": delta,
                            }),
                        ));
                    }
                }
                if !out.is_empty() {
                    return Some((Ok(Bytes::from(out)), (s, buf, model, resp_id, full_text, started, false)));
                }
                continue;
            }
            match s.next().await {
                Some(Ok(chunk)) => buf.push_str(&String::from_utf8_lossy(&chunk)),
                Some(Err(e)) => {
                    return Some((Err(std::io::Error::other(e.to_string())), (s, buf, model, resp_id, full_text, started, true)));
                }
                None => {
                    let out = sse_event(
                        "response.completed",
                        &json!({
                            "type": "response.completed",
                            "response": {
                                "id": resp_id,
                                "object": "response",
                                "status": "completed",
                                "model": model,
                                "output_text": full_text,
                            }
                        }),
                    );
                    return Some((Ok(Bytes::from(out)), (s, String::new(), model, resp_id, full_text, true, true)));
                }
            }
        }
    })
}

pub fn anthropic_sse_to_openai_sse<S, E>(
    byte_stream: S,
    model: String,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: std::fmt::Display + Send + 'static,
{
    let id = format!("chatcmpl-{}", uuid::Uuid::new_v4());
    let state = (byte_stream, String::new(), model, id, false);
    stream::unfold(state, |(mut s, mut buf, model, id, done)| async move {
        if done {
            return None;
        }
        loop {
            if let Some(pos) = buf.find('\n') {
                let line = buf.drain(..=pos).collect::<String>();
                let trimmed = line.trim();
                let Some(data) = trimmed.strip_prefix("data:") else {
                    continue;
                };
                let Ok(ev) = serde_json::from_str::<Value>(data.trim()) else {
                    continue;
                };
                match ev.get("type").and_then(|v| v.as_str()) {
                    Some("content_block_delta") => {
                        if let Some(t) = ev
                            .get("delta")
                            .and_then(|d| d.get("text"))
                            .and_then(|v| v.as_str())
                        {
                            let chunk = json!({
                                "id": id,
                                "object": "chat.completion.chunk",
                                "created": chrono::Utc::now().timestamp(),
                                "model": model,
                                "choices": [{ "index": 0, "delta": { "content": t }, "finish_reason": null }],
                            });
                            return Some((Ok(Bytes::from(format!("data: {chunk}\n\n"))), (s, buf, model, id, false)));
                        }
                    }
                    Some("message_stop") => {
                        let chunk = json!({
                            "id": id,
                            "object": "chat.completion.chunk",
                            "created": chrono::Utc::now().timestamp(),
                            "model": model,
                            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
                        });
                        return Some((
                            Ok(Bytes::from(format!("data: {chunk}\n\ndata: [DONE]\n\n"))),
                            (s, buf, model, id, true),
                        ));
                    }
                    _ => {}
                }
                continue;
            }
            match s.next().await {
                Some(Ok(chunk)) => buf.push_str(&String::from_utf8_lossy(&chunk)),
                Some(Err(e)) => {
                    return Some((Err(std::io::Error::other(e.to_string())), (s, buf, model, id, true)));
                }
                None => {
                    return Some((Ok(Bytes::from("data: [DONE]\n\n")), (s, String::new(), model, id, true)));
                }
            }
        }
    })
}

pub fn gemini_sse_to_openai_sse<S, E>(
    byte_stream: S,
    model: String,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: std::fmt::Display + Send + 'static,
{
    let id = format!("chatcmpl-{}", uuid::Uuid::new_v4());
    let state = (byte_stream, String::new(), model, id, false);
    stream::unfold(state, |(mut s, mut buf, model, id, done)| async move {
        if done {
            return None;
        }
        loop {
            if let Some(pos) = buf.find('\n') {
                let line = buf.drain(..=pos).collect::<String>();
                let trimmed = line.trim();
                let Some(data) = trimmed.strip_prefix("data:") else {
                    continue;
                };
                let Ok(ev) = serde_json::from_str::<Value>(data.trim()) else {
                    continue;
                };
                let root = ev.get("response").unwrap_or(&ev);
                let text = root
                    .get("candidates")
                    .and_then(|c| c.as_array())
                    .and_then(|a| a.first())
                    .and_then(|c| c.get("content"))
                    .and_then(|ct| ct.get("parts"))
                    .and_then(|p| p.as_array())
                    .map(|parts| {
                        parts
                            .iter()
                            .filter_map(|p| p.get("text").and_then(|v| v.as_str()))
                            .collect::<Vec<_>>()
                            .join("")
                    })
                    .unwrap_or_default();
                let finish = root
                    .get("candidates")
                    .and_then(|c| c.as_array())
                    .and_then(|a| a.first())
                    .and_then(|c| c.get("finishReason"))
                    .and_then(|v| v.as_str())
                    .map(|f| if f == "MAX_TOKENS" { "length" } else { "stop" });
                let mut delta = serde_json::Map::new();
                if !text.is_empty() {
                    delta.insert("content".into(), Value::String(text));
                }
                if !delta.is_empty() || finish.is_some() {
                    let chunk = json!({
                        "id": id,
                        "object": "chat.completion.chunk",
                        "created": chrono::Utc::now().timestamp(),
                        "model": model,
                        "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }],
                    });
                    return Some((Ok(Bytes::from(format!("data: {chunk}\n\n"))), (s, buf, model, id, false)));
                }
                continue;
            }
            match s.next().await {
                Some(Ok(chunk)) => buf.push_str(&String::from_utf8_lossy(&chunk)),
                Some(Err(e)) => {
                    return Some((Err(std::io::Error::other(e.to_string())), (s, buf, model, id, true)));
                }
                None => {
                    return Some((Ok(Bytes::from("data: [DONE]\n\n")), (s, String::new(), model, id, true)));
                }
            }
        }
    })
}

pub fn commandcode_ndjson_to_openai_sse<S, E>(
    byte_stream: S,
    model: String,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: std::fmt::Display + Send + 'static,
{
    let id = format!("chatcmpl-{}", uuid::Uuid::new_v4());
    let state = (byte_stream, String::new(), model, id, false);
    stream::unfold(state, |(mut s, mut buf, model, id, done)| async move {
        if done {
            return None;
        }
        loop {
            if let Some(pos) = buf.find('\n') {
                let line = buf.drain(..=pos).collect::<String>();
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(ev) = serde_json::from_str::<Value>(trimmed) {
                    let etype = ev.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    match etype {
                        "text-delta" => {
                            let text = ev
                                .get("textDelta")
                                .or_else(|| ev.get("delta"))
                                .or_else(|| ev.get("text"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            if !text.is_empty() {
                                let chunk = json!({
                                    "id": id,
                                    "object": "chat.completion.chunk",
                                    "created": chrono::Utc::now().timestamp(),
                                    "model": model,
                                    "choices": [{ "index": 0, "delta": { "content": text }, "finish_reason": null }],
                                });
                                return Some((Ok(Bytes::from(format!("data: {chunk}\n\n"))), (s, buf, model, id, false)));
                            }
                        }
                        "finish" => {
                            let chunk = json!({
                                "id": id,
                                "object": "chat.completion.chunk",
                                "created": chrono::Utc::now().timestamp(),
                                "model": model,
                                "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
                            });
                            return Some((
                                Ok(Bytes::from(format!("data: {chunk}\n\ndata: [DONE]\n\n"))),
                                (s, buf, model, id, true),
                            ));
                        }
                        _ => {}
                    }
                }
                continue;
            }
            match s.next().await {
                Some(Ok(chunk)) => buf.push_str(&String::from_utf8_lossy(&chunk)),
                Some(Err(e)) => {
                    return Some((Err(std::io::Error::other(e.to_string())), (s, buf, model, id, true)));
                }
                None => {
                    return Some((Ok(Bytes::from("data: [DONE]\n\n")), (s, String::new(), model, id, true)));
                }
            }
        }
    })
}

fn sse_event(name: &str, data: &Value) -> String {
    format!("event: {name}\ndata: {data}\n\n")
}

fn extract_text_from_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(arr) => arr
            .iter()
            .filter_map(|p| {
                p.get("text")
                    .and_then(|t| t.as_str())
                    .or_else(|| p.as_str())
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn extract_gemini_parts_text(parts: Option<&Value>) -> String {
    parts
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

// ============================================================================
// Qoder WAF Body Encoder, Message Normalizer & SSE Envelope Unwrapper
// ============================================================================

const QODER_STD_ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const QODER_CUSTOM_ALPHABET: &[u8] = b"_doRTgHZBKcGVjlvpC,@aFSx#DPuNJme&i*MzLOEn)sUrthbf%Y^w.(kIQyXqWA!";

/// Encode plaintext bytes using Qoder's WAF-bypass scheme (`encoding.js`):
/// 1) standard base64, 2) reorder thirds as `[tail][mid][head]`, 3) custom alphabet map (`=` -> `$`).
pub fn qoder_encode_body(plaintext: &[u8]) -> Vec<u8> {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;

    let std = STANDARD.encode(plaintext);
    let bytes = std.as_bytes();
    let n = bytes.len();
    let a = n / 3;
    let mut rearranged = Vec::with_capacity(n);
    rearranged.extend_from_slice(&bytes[n - a..]);
    rearranged.extend_from_slice(&bytes[a..n - a]);
    rearranged.extend_from_slice(&bytes[..a]);

    let mut table = [-1i16; 128];
    for i in 0..64 {
        table[QODER_STD_ALPHABET[i] as usize] = QODER_CUSTOM_ALPHABET[i] as i16;
    }
    table[b'=' as usize] = b'$' as i16;

    rearranged
        .into_iter()
        .map(|c| {
            if (c as usize) < 128 && table[c as usize] >= 0 {
                table[c as usize] as u8
            } else {
                c
            }
        })
        .collect()
}

/// Hoist `role: "system"` messages out of `messages` and flatten multipart content arrays (`qoder.js`).
pub fn normalize_qoder_messages(messages: &[Value]) -> (Vec<Value>, String) {
    let mut system_parts = Vec::new();
    let mut out = Vec::new();
    for msg in messages {
        let Some(obj) = msg.as_object() else { continue };
        let role = obj.get("role").and_then(|v| v.as_str()).unwrap_or("user");
        let text = match obj.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|it| it.get("text").and_then(|v| v.as_str()))
                .collect::<Vec<_>>()
                .join("\n"),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        };
        if role == "system" {
            if !text.is_empty() {
                system_parts.push(text);
            }
            continue;
        }
        let mut cloned = obj.clone();
        cloned.insert("content".into(), Value::String(text));
        out.push(Value::Object(cloned));
    }
    (out, system_parts.join("\n\n"))
}

pub struct QoderSseState {
    model: String,
    buffer: String,
    done_emitted: bool,
}

impl QoderSseState {
    pub fn new(model: String) -> Self {
        Self {
            model,
            buffer: String::new(),
            done_emitted: false,
        }
    }

    fn process_line(&mut self, line: &str) -> Vec<String> {
        if self.done_emitted {
            return Vec::new();
        }
        let trimmed = line.trim_end_matches('\r').trim();
        if trimmed.is_empty() || !trimmed.starts_with("data:") {
            return Vec::new();
        }
        let data = trimmed[5..].trim_start();
        if data == "[DONE]" {
            self.done_emitted = true;
            return vec!["data: [DONE]\n\n".to_string()];
        }
        let Ok(envelope) = serde_json::from_str::<Value>(data) else {
            return Vec::new();
        };
        let status_val = envelope
            .get("statusCodeValue")
            .and_then(|v| v.as_i64())
            .unwrap_or(200);
        let inner = envelope.get("body").and_then(|v| v.as_str()).unwrap_or("");
        if status_val != 200 {
            let raw_msg = if inner.is_empty() {
                format!("upstream status {status_val}")
            } else {
                inner.to_string()
            };
            let truncated: String = raw_msg.chars().take(200).collect();
            let err_msg = if raw_msg.chars().count() > 200 {
                format!("{truncated}...")
            } else {
                truncated
            };
            let now_ms = chrono::Utc::now().timestamp_millis();
            let now_s = chrono::Utc::now().timestamp();
            let chunk = json!({
                "id": format!("qoder-error-{now_ms}"),
                "object": "chat.completion.chunk",
                "created": now_s,
                "model": self.model,
                "choices": [{
                    "index": 0,
                    "delta": { "content": format!("\n[qoder error {status_val}: {err_msg}]") },
                    "finish_reason": "stop"
                }]
            });
            self.done_emitted = true;
            return vec![format!("data: {chunk}\n\n"), "data: [DONE]\n\n".to_string()];
        }
        if inner.is_empty() {
            return Vec::new();
        }
        if inner == "[DONE]" {
            self.done_emitted = true;
            return vec!["data: [DONE]\n\n".to_string()];
        }
        let sanitized = inner.replace("\r\n", "").replace('\n', "").replace('\r', "");
        vec![format!("data: {sanitized}\n\n")]
    }

    pub fn push_chunk(&mut self, chunk: &str) -> Vec<String> {
        self.buffer.push_str(chunk);
        let mut out = Vec::new();
        while let Some(nl) = self.buffer.find('\n') {
            let line = self.buffer[..nl].to_string();
            self.buffer.drain(..=nl);
            out.extend(self.process_line(&line));
            if self.done_emitted {
                self.buffer.clear();
                break;
            }
        }
        out
    }

    pub fn finish(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.buffer.is_empty() && !self.done_emitted {
            let rem = std::mem::take(&mut self.buffer);
            out.extend(self.process_line(&rem));
        }
        if !self.done_emitted {
            self.done_emitted = true;
            out.push("data: [DONE]\n\n".to_string());
        }
        out
    }
}

/// Unwrap Qoder `{statusCodeValue, body}` SSE envelopes into plain OpenAI SSE chunks.
pub fn qoder_sse_to_openai_sse<S, E>(
    upstream: S,
    model: String,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    let initial_state = (upstream.boxed(), QoderSseState::new(model), false);
    stream::unfold(initial_state, |(mut st, mut parser, finished)| async move {
        if finished {
            return None;
        }
        loop {
            match st.next().await {
                Some(Ok(chunk)) => {
                    let text = String::from_utf8_lossy(&chunk);
                    let events = parser.push_chunk(&text);
                    if !events.is_empty() {
                        let done = parser.done_emitted;
                        return Some((Ok(Bytes::from(events.concat())), (st, parser, done)));
                    }
                }
                Some(Err(e)) => {
                    return Some((Err(std::io::Error::other(e.to_string())), (st, parser, true)));
                }
                None => {
                    let tail = parser.finish();
                    if tail.is_empty() {
                        return None;
                    }
                    return Some((Ok(Bytes::from(tail.concat())), (st, parser, true)));
                }
            }
        }
    })
}

// ============================================================================
// Kiro (AWS CodeWhisperer) Binary EventStream Frame Decoder -> OpenAI SSE/JSON
// ============================================================================

/// Parse a single AWS EventStream binary frame (`kiro.js::parseEventFrame`).
/// Frame layout:
///   [0..4]   total_length (big-endian u32)
///   [4..8]   headers_length (big-endian u32)
///   [8..12]  prelude_crc (u32)
///   [12..12+headers_length] headers (currently string headers type=7)
///   [12+headers_length..total_length-4] JSON payload
///   [total_length-4..total_length] message_crc (u32)
pub fn parse_aws_event_frame(data: &[u8]) -> Option<(HashMap<String, String>, Option<Value>)> {
    if data.len() < 16 {
        return None;
    }
    let total_len = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    let headers_len = u32::from_be_bytes([data[4], data[5], data[6], data[7]]) as usize;
    if total_len < 16 || total_len > data.len() {
        return None;
    }
    let header_end = 12usize.checked_add(headers_len)?;
    if header_end > total_len.saturating_sub(4) {
        return None;
    }

    let mut headers = HashMap::new();
    let mut offset = 12usize;
    while offset < header_end {
        let name_len = *data.get(offset)? as usize;
        offset += 1;
        if offset + name_len > header_end {
            break;
        }
        let name = std::str::from_utf8(&data[offset..offset + name_len]).ok()?.to_string();
        offset += name_len;
        let header_type = *data.get(offset)?;
        offset += 1;
        if header_type == 7 {
            if offset + 2 > header_end {
                break;
            }
            let val_len = u16::from_be_bytes([data[offset], data[offset + 1]]) as usize;
            offset += 2;
            if offset + val_len > header_end {
                break;
            }
            let val = String::from_utf8_lossy(&data[offset..offset + val_len]).to_string();
            offset += val_len;
            headers.insert(name, val);
        } else {
            break;
        }
    }

    let payload_start = header_end;
    let payload_end = total_len - 4;
    let payload = if payload_end > payload_start {
        let payload_str = std::str::from_utf8(&data[payload_start..payload_end]).ok()?;
        let trimmed = payload_str.trim();
        if trimmed.is_empty() {
            None
        } else {
            serde_json::from_str::<Value>(trimmed)
                .ok()
                .or_else(|| Some(json!({ "raw": payload_str })))
        }
    } else {
        None
    };
    Some((headers, payload))
}

pub struct KiroEventStreamState {
    model: String,
    response_id: String,
    created: i64,
    buffer: Vec<u8>,
    chunk_index: usize,
    finish_emitted: bool,
    has_tool_calls: bool,
    has_context_usage: bool,
    has_metering_event: bool,
    reasoning_chunk_count: usize,
    total_content_len: usize,
    context_usage_pct: f64,
    tool_call_index: usize,
    seen_tool_ids: HashMap<String, usize>,
    usage: Option<Value>,
}

impl KiroEventStreamState {
    pub fn new(model: String) -> Self {
        let now_ms = chrono::Utc::now().timestamp_millis();
        Self {
            model,
            response_id: format!("chatcmpl-{now_ms}"),
            created: now_ms / 1000,
            buffer: Vec::new(),
            chunk_index: 0,
            finish_emitted: false,
            has_tool_calls: false,
            has_context_usage: false,
            has_metering_event: false,
            reasoning_chunk_count: 0,
            total_content_len: 0,
            context_usage_pct: 0.0,
            tool_call_index: 0,
            seen_tool_ids: HashMap::new(),
            usage: None,
        }
    }

    fn emit_chunk(&self, delta: Value, finish_reason: Option<&str>, usage: Option<&Value>) -> String {
        let mut obj = json!({
            "id": self.response_id,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.model,
            "choices": [{
                "index": 0,
                "delta": delta,
                "finish_reason": finish_reason
            }]
        });
        if let Some(u) = usage {
            obj["usage"] = u.clone();
        }
        format!("data: {obj}\n\n")
    }

    fn process_frame(&mut self, frame: &[u8]) -> Vec<String> {
        let Some((headers, payload)) = parse_aws_event_frame(frame) else {
            return Vec::new();
        };
        let event_type = headers.get(":event-type").map(|s| s.as_str()).unwrap_or("");
        let mut out = Vec::new();

        match event_type {
            "assistantResponseEvent" => {
                if let Some(content) = payload.as_ref().and_then(|p| p.get("content")).and_then(|v| v.as_str()) {
                    if !content.is_empty() {
                        self.total_content_len += content.chars().count();
                        let delta = if self.chunk_index == 0 {
                            json!({ "role": "assistant", "content": content })
                        } else {
                            json!({ "content": content })
                        };
                        self.chunk_index += 1;
                        out.push(self.emit_chunk(delta, None, None));
                    }
                }
            }
            "reasoningContentEvent" => {
                let text = payload
                    .as_ref()
                    .and_then(|p| {
                        let inner = p.get("reasoningContentEvent").unwrap_or(p);
                        inner
                            .as_str()
                            .or_else(|| inner.get("text").and_then(|v| v.as_str()))
                            .or_else(|| inner.get("content").and_then(|v| v.as_str()))
                    })
                    .unwrap_or("");
                if !text.is_empty() {
                    self.total_content_len += text.chars().count();
                    let delta = if self.reasoning_chunk_count == 0 && self.chunk_index == 0 {
                        json!({ "role": "assistant", "reasoning_content": text })
                    } else {
                        json!({ "reasoning_content": text })
                    };
                    self.chunk_index += 1;
                    self.reasoning_chunk_count += 1;
                    out.push(self.emit_chunk(delta, None, None));
                }
            }
            "codeEvent" => {
                if let Some(content) = payload.as_ref().and_then(|p| p.get("content")).and_then(|v| v.as_str()) {
                    if !content.is_empty() {
                        self.chunk_index += 1;
                        out.push(self.emit_chunk(json!({ "content": content }), None, None));
                    }
                }
            }
            "toolUseEvent" => {
                if let Some(p) = payload.as_ref() {
                    self.has_tool_calls = true;
                    let items: Vec<&Value> = match p.as_array() {
                        Some(arr) => arr.iter().collect(),
                        None => vec![p],
                    };
                    for item in items {
                        let tc_id = item
                            .get("toolUseId")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| format!("call_{}", chrono::Utc::now().timestamp_millis()));
                        let tc_name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
                        let idx = if let Some(&existing) = self.seen_tool_ids.get(&tc_id) {
                            existing
                        } else {
                            let new_idx = self.tool_call_index;
                            self.tool_call_index += 1;
                            self.seen_tool_ids.insert(tc_id.clone(), new_idx);
                            let mut delta = json!({
                                "tool_calls": [{
                                    "index": new_idx,
                                    "id": tc_id,
                                    "type": "function",
                                    "function": { "name": tc_name, "arguments": "" }
                                }]
                            });
                            if self.chunk_index == 0 {
                                delta["role"] = json!("assistant");
                            }
                            self.chunk_index += 1;
                            out.push(self.emit_chunk(delta, None, None));
                            new_idx
                        };
                        if let Some(input) = item.get("input") {
                            let args_str = match input {
                                Value::String(s) => Some(s.clone()),
                                Value::Object(_) | Value::Array(_) => Some(input.to_string()),
                                _ => None,
                            };
                            if let Some(args) = args_str {
                                self.chunk_index += 1;
                                out.push(self.emit_chunk(
                                    json!({
                                        "tool_calls": [{
                                            "index": idx,
                                            "function": { "arguments": args }
                                        }]
                                    }),
                                    None,
                                    None,
                                ));
                            }
                        }
                    }
                }
            }
            "messageStopEvent" => {
                self.finish_emitted = true;
                let reason = if self.has_tool_calls { "tool_calls" } else { "stop" };
                out.push(self.emit_chunk(json!({}), Some(reason), self.usage.as_ref()));
            }
            "contextUsageEvent" => {
                if let Some(pct) = payload
                    .as_ref()
                    .and_then(|p| p.get("contextUsagePercentage"))
                    .and_then(|v| v.as_f64())
                {
                    self.context_usage_pct = pct;
                    self.has_context_usage = true;
                }
            }
            "meteringEvent" => {
                self.has_metering_event = true;
            }
            "metricsEvent" => {
                if let Some(metrics) = payload.as_ref().map(|p| p.get("metricsEvent").unwrap_or(p)) {
                    let inp = metrics.get("inputTokens").and_then(|v| v.as_i64()).unwrap_or(0);
                    let outp = metrics.get("outputTokens").and_then(|v| v.as_i64()).unwrap_or(0);
                    if inp > 0 || outp > 0 {
                        self.usage = Some(json!({
                            "prompt_tokens": inp,
                            "completion_tokens": outp,
                            "total_tokens": inp + outp
                        }));
                    }
                }
            }
            _ => {}
        }

        if self.has_metering_event && self.has_context_usage && !self.finish_emitted {
            self.finish_emitted = true;
            if self.usage.is_none() {
                let est_out = if self.total_content_len > 0 {
                    (self.total_content_len / 4).max(1) as i64
                } else {
                    0
                };
                let est_in = if self.context_usage_pct > 0.0 {
                    ((self.context_usage_pct * 200_000.0) / 100.0) as i64
                } else {
                    0
                };
                self.usage = Some(json!({
                    "prompt_tokens": est_in,
                    "completion_tokens": est_out,
                    "total_tokens": est_in + est_out
                }));
            }
            let reason = if self.has_tool_calls { "tool_calls" } else { "stop" };
            out.push(self.emit_chunk(json!({}), Some(reason), self.usage.as_ref()));
        }

        out
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<String> {
        self.buffer.extend_from_slice(bytes);
        let mut out = Vec::new();
        let mut iters = 0;
        while self.buffer.len() >= 16 && iters < 1000 {
            iters += 1;
            let total_len = u32::from_be_bytes([
                self.buffer[0],
                self.buffer[1],
                self.buffer[2],
                self.buffer[3],
            ]) as usize;
            if total_len < 16 || total_len > self.buffer.len() {
                break;
            }
            let frame: Vec<u8> = self.buffer.drain(..total_len).collect();
            out.extend(self.process_frame(&frame));
        }
        out
    }

    pub fn finish(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.finish_emitted {
            self.finish_emitted = true;
            let reason = if self.has_tool_calls { "tool_calls" } else { "stop" };
            out.push(self.emit_chunk(json!({}), Some(reason), self.usage.as_ref()));
        }
        out.push("data: [DONE]\n\n".to_string());
        out
    }
}

/// Convert a streaming binary AWS EventStream response from Kiro into OpenAI SSE.
pub fn kiro_eventstream_to_openai_sse<S, E>(
    upstream: S,
    model: String,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    let initial_state = (upstream.boxed(), KiroEventStreamState::new(model), false);
    stream::unfold(initial_state, |(mut st, mut parser, finished)| async move {
        if finished {
            return None;
        }
        loop {
            match st.next().await {
                Some(Ok(chunk)) => {
                    let events = parser.push_bytes(&chunk);
                    if !events.is_empty() {
                        return Some((Ok(Bytes::from(events.concat())), (st, parser, false)));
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

/// Aggregate a full Kiro AWS EventStream binary payload into a single OpenAI chat completion JSON.
pub fn kiro_eventstream_to_openai_json(bytes: &[u8], model: &str) -> Value {
    let mut parser = KiroEventStreamState::new(model.to_string());
    let mut events = parser.push_bytes(bytes);
    events.extend(parser.finish());

    let mut content = String::new();
    let mut reasoning = String::new();
    let mut usage = json!({ "prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0 });
    let mut finish_reason = "stop".to_string();
    let mut tool_calls_by_idx: std::collections::BTreeMap<usize, Value> = std::collections::BTreeMap::new();

    for ev in events {
        let trimmed = ev.trim();
        let Some(data) = trimmed.strip_prefix("data:").map(str::trim) else {
            continue;
        };
        if data == "[DONE]" {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        if let Some(u) = parsed.get("usage") {
            usage = u.clone();
        }
        if let Some(c) = parsed.get("choices").and_then(|v| v.as_array()).and_then(|a| a.first()) {
            if let Some(fr) = c.get("finish_reason").and_then(|v| v.as_str()) {
                finish_reason = fr.to_string();
            }
            if let Some(delta) = c.get("delta") {
                if let Some(t) = delta.get("content").and_then(|v| v.as_str()) {
                    content.push_str(t);
                }
                if let Some(r) = delta.get("reasoning_content").and_then(|v| v.as_str()) {
                    reasoning.push_str(r);
                }
                if let Some(tcs) = delta.get("tool_calls").and_then(|v| v.as_array()) {
                    for tc in tcs {
                        let idx = tc.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                        let entry = tool_calls_by_idx.entry(idx).or_insert_with(|| {
                            json!({
                                "id": tc.get("id").cloned().unwrap_or_else(|| json!("")),
                                "type": "function",
                                "function": {
                                    "name": tc.get("function").and_then(|f| f.get("name")).cloned().unwrap_or_else(|| json!("")),
                                    "arguments": ""
                                }
                            })
                        });
                        if let Some(arg) = tc.get("function").and_then(|f| f.get("arguments")).and_then(|v| v.as_str()) {
                            let existing = entry["function"]["arguments"].as_str().unwrap_or("").to_string();
                            entry["function"]["arguments"] = Value::String(format!("{existing}{arg}"));
                        }
                    }
                }
            }
        }
    }

    let mut message = json!({ "role": "assistant", "content": content });
    if !reasoning.is_empty() {
        message["reasoning_content"] = Value::String(reasoning);
    }
    if !tool_calls_by_idx.is_empty() {
        message["tool_calls"] = Value::Array(tool_calls_by_idx.into_values().collect());
    }
    json!({
        "id": parser.response_id,
        "object": "chat.completion",
        "created": parser.created,
        "model": model,
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish_reason
        }],
        "usage": usage
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rfc2104_hmac_sha256() {
        // RFC 4231 test vector 2 ("Jefe" / "what do ya want for nothing?")
        let mac = hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            mac,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn test_anthropic_roundtrip_with_tools_and_images() {
        let req = json!({
            "model": "claude-3-5-sonnet",
            "system": [{ "type": "text", "text": "Be terse." }],
            "messages": [
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "Describe" },
                        { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "AA==" } }
                    ]
                },
                {
                    "role": "assistant",
                    "content": [{ "type": "tool_use", "id": "tu_1", "name": "get_weather", "input": { "city": "Tokyo" } }]
                },
                {
                    "role": "user",
                    "content": [{ "type": "tool_result", "tool_use_id": "tu_1", "content": "Sunny" }]
                }
            ],
            "tools": [{ "name": "get_weather", "description": "Weather", "input_schema": { "type": "object" } }],
            "tool_choice": { "type": "any" },
            "max_tokens": 128
        });

        let oai = anthropic_req_to_openai(&req);
        assert_eq!(oai["messages"][0]["role"], "system");
        assert_eq!(oai["messages"][1]["content"][1]["image_url"]["url"], "data:image/png;base64,AA==");
        assert_eq!(oai["messages"][2]["tool_calls"][0]["function"]["name"], "get_weather");
        assert_eq!(oai["messages"][3]["role"], "tool");
        assert_eq!(oai["messages"][3]["tool_call_id"], "tu_1");
        assert_eq!(oai["tool_choice"], "required");

        let back = openai_req_to_anthropic(&oai);
        assert_eq!(back["system"], "Be terse.");
        assert_eq!(back["tools"][0]["name"], "get_weather");
        assert_eq!(back["messages"][2]["content"][0]["type"], "tool_result");
    }

    #[test]
    fn test_openai_to_anthropic_sse_state_machine() {
        let mut st = OaiToAnthropicSseState::new("mock-model".into());
        let e1 = st.process_line("data: {\"id\":\"c1\",\"choices\":[{\"delta\":{\"content\":\"Hel\"},\"finish_reason\":null}]}\n");
        assert!(e1.iter().any(|e| e.contains("event: message_start")));
        assert!(e1.iter().any(|e| e.contains("event: content_block_start")));
        assert!(e1.iter().any(|e| e.contains("\"text\":\"Hel\"")));

        let e2 = st.process_line("data: {\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}\n");
        assert!(e2.iter().any(|e| e.contains("\"text\":\"lo\"")));

        let e3 = st.process_line("data: [DONE]\n");
        assert!(e3.iter().any(|e| e.contains("event: content_block_stop")));
        assert!(e3.iter().any(|e| e.contains("\"output_tokens\":2")));
        assert!(e3.iter().any(|e| e.contains("event: message_stop")));
    }

    #[test]
    fn test_gemini_translation() {
        let oai = json!({
            "model": "gemini-2.0-flash",
            "messages": [
                { "role": "system", "content": "Help" },
                { "role": "user", "content": "Hi" }
            ],
            "max_tokens": 64,
            "temperature": 0.2
        });
        let gem = openai_req_to_gemini(&oai);
        assert_eq!(gem["systemInstruction"]["parts"][0]["text"], "Help");
        assert_eq!(gem["contents"][0]["parts"][0]["text"], "Hi");
        assert_eq!(gem["generationConfig"]["maxOutputTokens"], 64);

        let gem_resp = json!({
            "candidates": [{ "content": { "parts": [{ "text": "Hello!" }] }, "finishReason": "STOP" }],
            "usageMetadata": { "promptTokenCount": 3, "candidatesTokenCount": 1 }
        });
        let back = gemini_resp_to_openai(&gem_resp, "gemini-2.0-flash");
        assert_eq!(back["choices"][0]["message"]["content"], "Hello!");
        assert_eq!(back["usage"]["total_tokens"], 4);
    }

    #[tokio::test]
    async fn test_split_chunk_sse_boundary() {
        let chunks = vec![
            Ok::<_, std::io::Error>(Bytes::from("data: {\"id\":\"s1\",\"choices\":[{\"delta\":")),
            Ok(Bytes::from("{\"content\":\"hi\"}}]}\n\ndata: [DONE]\n\n")),
        ];
        let s = stream::iter(chunks);
        let out: Vec<Bytes> = openai_sse_to_anthropic_sse(s, "m".into())
            .filter_map(|r| async { r.ok() })
            .collect()
            .await;
        let joined = String::from_utf8_lossy(&out.concat()).to_string();
        assert!(joined.contains("event: message_start"));
        assert!(joined.contains("\"text\":\"hi\""));
        assert!(joined.contains("event: message_stop"));
    }

    fn build_aws_event_frame(event_type: &str, payload_json: &str) -> Vec<u8> {
        let mut headers = Vec::new();
        let name = b":event-type";
        headers.push(name.len() as u8);
        headers.extend_from_slice(name);
        headers.push(7u8); // string header
        let val = event_type.as_bytes();
        headers.extend_from_slice(&(val.len() as u16).to_be_bytes());
        headers.extend_from_slice(val);

        let payload = payload_json.as_bytes();
        let total_len = (12 + headers.len() + payload.len() + 4) as u32;
        let headers_len = headers.len() as u32;

        let mut frame = Vec::with_capacity(total_len as usize);
        frame.extend_from_slice(&total_len.to_be_bytes());
        frame.extend_from_slice(&headers_len.to_be_bytes());
        frame.extend_from_slice(&0u32.to_be_bytes()); // prelude CRC (ignored by parser)
        frame.extend_from_slice(&headers);
        frame.extend_from_slice(payload);
        frame.extend_from_slice(&0u32.to_be_bytes()); // message CRC
        frame
    }

    #[test]
    fn test_qoder_encode_and_normalize() {
        let encoded = qoder_encode_body(b"hello");
        assert!(!encoded.is_empty());
        assert_ne!(encoded, b"hello");
        assert!(encoded.contains(&b'$')); // '=' padding mapped to '$'

        let (msgs, sys) = normalize_qoder_messages(&[
            json!({ "role": "system", "content": "Rule 1" }),
            json!({ "role": "system", "content": "Rule 2" }),
            json!({ "role": "user", "content": [{ "type": "text", "text": "Hi" }, { "type": "text", "text": "there" }] }),
        ]);
        assert_eq!(sys, "Rule 1\n\nRule 2");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["content"], "Hi\nthere");
    }

    #[tokio::test]
    async fn test_qoder_sse_split_chunks_and_error_envelope() {
        let chunks = vec![
            Ok::<_, std::io::Error>(Bytes::from("data: {\"statusCodeValue\":200,\"body\":\"{\\\"choices\\\":[{\\\"delta\\\":")),
            Ok(Bytes::from("{\\\"content\\\":\\\"ok\\\"}]}]}\"}\ndata: {\"statusCodeValue\":200,\"body\":\"[DONE]\"}")),
        ];
        let out: Vec<Bytes> = qoder_sse_to_openai_sse(stream::iter(chunks), "qoder/auto".into())
            .filter_map(|r| async { r.ok() })
            .collect()
            .await;
        let joined = String::from_utf8_lossy(&out.concat()).to_string();
        assert!(joined.contains("data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n") || joined.contains("\"content\":\"ok\""));
        assert!(joined.contains("data: [DONE]\n\n"));

        let err_chunks = vec![
            Ok::<_, std::io::Error>(Bytes::from("data: {\"statusCodeValue\":429,\"body\":\"rate limited\"}\n")),
        ];
        let err_out: Vec<Bytes> = qoder_sse_to_openai_sse(stream::iter(err_chunks), "qoder/auto".into())
            .filter_map(|r| async { r.ok() })
            .collect()
            .await;
        let err_joined = String::from_utf8_lossy(&err_out.concat()).to_string();
        assert!(err_joined.contains("[qoder error 429: rate limited]"));
        assert!(err_joined.contains("data: [DONE]\n\n"));
    }

    #[tokio::test]
    async fn test_kiro_eventstream_split_binary_frames_and_tools() {
        let mut combined = Vec::new();
        combined.extend(build_aws_event_frame("reasoningContentEvent", r#"{"text":"think"}"#));
        combined.extend(build_aws_event_frame("assistantResponseEvent", r#"{"content":"Hel"}"#));
        combined.extend(build_aws_event_frame("assistantResponseEvent", r#"{"content":"lo"}"#));
        combined.extend(build_aws_event_frame("toolUseEvent", r#"{"toolUseId":"t1","name":"ping","input":{"a":1}}"#));
        combined.extend(build_aws_event_frame("metricsEvent", r#"{"inputTokens":12,"outputTokens":7}"#));
        combined.extend(build_aws_event_frame("messageStopEvent", r#"{}"#));

        // Split arbitrarily mid-frame to verify cross-chunk buffering
        let split_at = 19;
        let s = stream::iter(vec![
            Ok::<_, std::io::Error>(Bytes::from(combined[..split_at].to_vec())),
            Ok(Bytes::from(combined[split_at..split_at + 43].to_vec())),
            Ok(Bytes::from(combined[split_at + 43..].to_vec())),
        ]);
        let out: Vec<Bytes> = kiro_eventstream_to_openai_sse(s, "claude-sonnet".into())
            .filter_map(|r| async { r.ok() })
            .collect()
            .await;
        let joined = String::from_utf8_lossy(&out.concat()).to_string();
        assert!(joined.contains("\"reasoning_content\":\"think\""));
        assert!(joined.contains("\"content\":\"Hel\""));
        assert!(joined.contains("\"content\":\"lo\""));
        assert!(joined.contains("\"name\":\"ping\""));
        assert!(joined.contains("\"finish_reason\":\"tool_calls\""));
        assert!(joined.contains("data: [DONE]\n\n"));

        let agg = kiro_eventstream_to_openai_json(&combined, "claude-sonnet");
        assert_eq!(agg["choices"][0]["message"]["content"], "Hello");
        assert_eq!(agg["choices"][0]["message"]["reasoning_content"], "think");
        assert_eq!(agg["choices"][0]["message"]["tool_calls"][0]["function"]["name"], "ping");
        assert_eq!(agg["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(agg["usage"]["total_tokens"], 19);
    }
}
