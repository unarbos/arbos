//! OpenAI chat completions ⇄ Anthropic messages, for a Claude call the relay sends to a
//! provider's `/v1/messages` (where prompt-cache marks work) while the caller speaks chat
//! completions: [`request`] turns the chat body into a messages body, [`Reply`] turns the
//! provider's answer, whole or as SSE, back into a chat completion.
//!
//! The field mapping (roles to content blocks, tool calls, stop reasons, the cache buckets in
//! `usage`, and the streamed tool-call index) follows LiteLLM's Anthropic adapter,
//! `litellm/llms/anthropic/chat/{transformation,handler}.py`, rewritten here in Rust:
//!
//! > MIT License. Copyright (c) 2023 Berri AI.
//! > Permission is hereby granted, free of charge, to any person obtaining a copy of this
//! > software and associated documentation files (the "Software"), to deal in the Software
//! > without restriction, including without limitation the rights to use, copy, modify, merge,
//! > publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons
//! > to whom the Software is furnished to do so, subject to the following conditions: The above
//! > copyright notice and this permission notice shall be included in all copies or substantial
//! > portions of the Software. THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND.
//!
//! Both sides are untrusted. The outgoing body is built field by field, so nothing the caller
//! wrote reaches the provider unless it is named here; the provider's reply is read with
//! `get`, never by index, and is bounded in size.

use std::collections::HashMap;

use serde_json::{json, Value};

/// `max_tokens` when the caller names none: Anthropic requires the field. A whole reply stays
/// small enough to arrive inside an HTTP timeout; a streamed one has room for a long turn.
/// Both are the defaults Anthropic's API guidance gives.
const MAX_TOKENS_WHOLE: u64 = 16_000;
const MAX_TOKENS_STREAM: u64 = 64_000;
/// A whole reply larger than this is refused rather than held in memory.
const MAX_REPLY: usize = 32 << 20;
/// One SSE line larger than this ends the stream with an error.
const MAX_LINE: usize = 8 << 20;
/// Tool calls tracked in one streamed reply.
const MAX_TOOLS: usize = 256;

fn text_of(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str)
}

/// Copy a prompt-cache mark, keeping only what Anthropic defines for it.
fn mark(from: &Value, to: &mut Value) {
    let Some(c) = from.get("cache_control") else {
        return;
    };
    if text_of(c.get("type")) != Some("ephemeral") {
        return;
    }
    let mut m = json!({ "type": "ephemeral" });
    if let Some(ttl @ ("5m" | "1h")) = text_of(c.get("ttl")) {
        m["ttl"] = json!(ttl);
    }
    to["cache_control"] = m;
}

/// One chat content part as an Anthropic block: text, or an image by data URL or https URL.
/// Anything else, and text that is empty (Anthropic refuses it), is left out.
fn block(part: &Value) -> Option<Value> {
    let mut b = match text_of(part.get("type"))? {
        "text" => {
            let t = text_of(part.get("text")).filter(|t| !t.trim().is_empty())?;
            json!({ "type": "text", "text": t })
        }
        "image_url" => {
            let url = text_of(part.pointer("/image_url/url").or(part.get("image_url")))?;
            let source = match url
                .strip_prefix("data:")
                .and_then(|d| d.split_once(";base64,"))
            {
                Some((media, data)) => {
                    json!({ "type": "base64", "media_type": media, "data": data })
                }
                None if url.starts_with("https://") => json!({ "type": "url", "url": url }),
                None => return None,
            };
            json!({ "type": "image", "source": source })
        }
        _ => return None,
    };
    mark(part, &mut b);
    Some(b)
}

fn blocks(content: Option<&Value>) -> Vec<Value> {
    match content {
        Some(Value::String(s)) if !s.trim().is_empty() => {
            vec![json!({ "type": "text", "text": s })]
        }
        Some(Value::Array(parts)) => parts.iter().filter_map(block).collect(),
        _ => Vec::new(),
    }
}

fn is_text(b: &Value) -> bool {
    text_of(b.get("type")) == Some("text")
}

/// Add blocks to the turn being built, or open a new turn: Anthropic wants the roles to
/// alternate, so a run of `tool` messages and the `user` message after it become one turn.
fn push(turns: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if blocks.is_empty() {
        return;
    }
    let open = turns
        .last_mut()
        .filter(|t| text_of(t.get("role")) == Some(role))
        .and_then(|t| t.get_mut("content"))
        .and_then(Value::as_array_mut);
    match open {
        Some(content) => content.extend(blocks),
        None => turns.push(json!({ "role": role, "content": blocks })),
    }
}

/// A chat completions body as an Anthropic messages body for `model`, and whether it asks for
/// thinking to be off (`reasoning.enabled: false` or effort `none`), which some models refuse.
///
/// Not carried, because Anthropic has no field for it or the relay does not map it:
/// `response_format`, `seed`, `n`, `logprobs`, penalties, `reasoning.max_tokens`, audio and
/// file parts, and reasoning blocks from an earlier turn.
pub fn request(chat: &Value, model: &str) -> (Value, bool) {
    let stream = chat.get("stream").and_then(Value::as_bool) == Some(true);
    let mut system = Vec::new();
    let mut turns = Vec::new();
    for m in chat
        .get("messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let content = m.get("content");
        match text_of(m.get("role")) {
            Some("system" | "developer") => {
                system.extend(blocks(content).into_iter().filter(is_text))
            }
            Some("user") => push(&mut turns, "user", blocks(content)),
            Some("assistant") => {
                let mut out: Vec<Value> = blocks(content).into_iter().filter(is_text).collect();
                for call in m
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let (Some(id), Some(name)) = (
                        text_of(call.get("id")),
                        text_of(call.pointer("/function/name")),
                    ) else {
                        continue;
                    };
                    // The arguments are the model's own JSON text; what is not an object is
                    // sent as an empty one, since `input` must be an object.
                    let input = text_of(call.pointer("/function/arguments"))
                        .and_then(|a| serde_json::from_str::<Value>(a).ok())
                        .filter(Value::is_object)
                        .unwrap_or_else(|| json!({}));
                    out.push(json!({ "type": "tool_use", "id": id, "name": name, "input": input }));
                }
                push(&mut turns, "assistant", out);
            }
            Some("tool") => {
                let Some(id) = text_of(m.get("tool_call_id")) else {
                    continue;
                };
                let mut result = json!({ "type": "tool_result", "tool_use_id": id });
                let mut inner = blocks(content);
                // A cache mark on the result's text belongs on the result block.
                for b in &mut inner {
                    mark(b, &mut result);
                    if let Some(o) = b.as_object_mut() {
                        o.remove("cache_control");
                    }
                }
                if !inner.is_empty() {
                    result["content"] = json!(inner);
                }
                push(&mut turns, "user", vec![result]);
            }
            _ => {}
        }
    }

    let max_tokens = chat
        .get("max_completion_tokens")
        .or_else(|| chat.get("max_tokens"))
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .unwrap_or(if stream {
            MAX_TOKENS_STREAM
        } else {
            MAX_TOKENS_WHOLE
        });
    let mut body = json!({ "model": model, "max_tokens": max_tokens, "messages": turns });
    if !system.is_empty() {
        body["system"] = json!(system);
    }
    if stream {
        body["stream"] = json!(true);
    }

    let tools: Vec<Value> = chat
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|t| {
            let f = t.get("function")?;
            let mut tool = json!({
                "name": text_of(f.get("name"))?,
                "input_schema": f.get("parameters").filter(|p| p.is_object()).cloned()
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
            });
            if let Some(d) = text_of(f.get("description")) {
                tool["description"] = json!(d);
            }
            mark(t, &mut tool);
            Some(tool)
        })
        .collect();
    if !tools.is_empty() {
        let choice = chat.get("tool_choice");
        let mut tool_choice = match text_of(choice) {
            Some("none") => Some(json!({ "type": "none" })),
            Some("required") => Some(json!({ "type": "any" })),
            Some(_) => Some(json!({ "type": "auto" })),
            None => text_of(choice.and_then(|c| c.pointer("/function/name")))
                .map(|name| json!({ "type": "tool", "name": name })),
        };
        if chat.get("parallel_tool_calls").and_then(Value::as_bool) == Some(false) {
            let c = tool_choice.get_or_insert_with(|| json!({ "type": "auto" }));
            if text_of(c.get("type")) != Some("none") {
                c["disable_parallel_tool_use"] = json!(true);
            }
        }
        if let Some(c) = tool_choice {
            body["tool_choice"] = c;
        }
        body["tools"] = json!(tools);
    }

    // OpenAI's temperature runs to 2, Anthropic's to 1.
    if let Some(t) = chat.get("temperature").and_then(Value::as_f64) {
        body["temperature"] = json!(t.clamp(0.0, 1.0));
    }
    if let Some(p) = chat.get("top_p").and_then(Value::as_f64) {
        body["top_p"] = json!(p.clamp(0.0, 1.0));
    }
    let stop: Vec<&str> = match chat.get("stop") {
        Some(Value::String(s)) => vec![s.as_str()],
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    let stop: Vec<&str> = stop.into_iter().filter(|s| !s.trim().is_empty()).collect();
    if !stop.is_empty() {
        body["stop_sequences"] = json!(stop);
    }

    // Thinking on the current Claude models is adaptive and on unless turned off; its depth is
    // `output_config.effort`. A token budget (`budget_tokens`) is refused by them, so
    // `reasoning.max_tokens` has nothing to map to.
    let reasoning = chat.get("reasoning");
    let effort = text_of(
        reasoning
            .and_then(|r| r.get("effort"))
            .or_else(|| chat.get("reasoning_effort")),
    );
    let thinking_off = effort == Some("none")
        || reasoning
            .and_then(|r| r.get("enabled"))
            .and_then(Value::as_bool)
            == Some(false);
    if thinking_off {
        body["thinking"] = json!({ "type": "disabled" });
    } else if let Some(e) = match effort {
        Some("minimal" | "low") => Some("low"),
        Some(e @ ("medium" | "high" | "xhigh" | "max")) => Some(e),
        _ => None,
    } {
        body["output_config"] = json!({ "effort": e });
    }
    (body, thinking_off)
}

fn finish_reason(stop_reason: Option<&str>) -> &'static str {
    match stop_reason {
        Some("tool_use") => "tool_calls",
        Some("max_tokens" | "model_context_window_exceeded") => "length",
        Some("refusal") => "content_filter",
        _ => "stop",
    }
}

/// Token counts as Anthropic reports them: the three input buckets are disjoint.
#[derive(Default)]
struct Usage {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    cost: Option<f64>,
}

impl Usage {
    fn absorb(&mut self, u: Option<&Value>) {
        let Some(u) = u else {
            return;
        };
        for (key, target) in [
            ("input_tokens", &mut self.input),
            ("output_tokens", &mut self.output),
            ("cache_read_input_tokens", &mut self.cache_read),
            ("cache_creation_input_tokens", &mut self.cache_write),
        ] {
            if let Some(n) = u.get(key).and_then(Value::as_u64) {
                *target = n;
            }
        }
        if let Some(c) = u
            .get("cost")
            .and_then(Value::as_f64)
            .filter(|c| c.is_finite() && *c >= 0.0)
        {
            self.cost = Some(c);
        }
    }

    /// As chat completions counts: `prompt_tokens` includes what was read from and written to
    /// the cache, which `prompt_tokens_details` then breaks out.
    fn chat(&self) -> Value {
        let prompt = self
            .input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write);
        let mut u = json!({
            "prompt_tokens": prompt,
            "completion_tokens": self.output,
            "total_tokens": prompt.saturating_add(self.output),
            "prompt_tokens_details": {
                "cached_tokens": self.cache_read,
                "cache_write_tokens": self.cache_write,
            },
        });
        if let Some(c) = self.cost {
            u["cost"] = json!(c);
        }
        u
    }
}

fn clip(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn now_s() -> i64 {
    arbos_core::ids::now_ms() / 1000
}

/// An Anthropic message as a chat completion; `None` when it is not a message.
fn completion(msg: &Value) -> Option<Value> {
    let content = msg.get("content")?.as_array()?;
    if text_of(msg.get("type")) != Some("message") {
        return None;
    }
    let mut text = String::new();
    let mut tool_calls = Vec::new();
    for b in content {
        match text_of(b.get("type")) {
            Some("text") => text.push_str(text_of(b.get("text")).unwrap_or("")),
            Some("tool_use") => tool_calls.push(json!({
                "id": text_of(b.get("id")).unwrap_or(""),
                "type": "function",
                "function": {
                    "name": text_of(b.get("name")).unwrap_or(""),
                    "arguments": b.get("input").filter(|i| i.is_object())
                        .map_or_else(|| "{}".to_owned(), Value::to_string),
                },
            })),
            _ => {}
        }
    }
    let mut message = json!({ "role": "assistant", "content": text });
    if !tool_calls.is_empty() {
        if text.is_empty() {
            message["content"] = Value::Null;
        }
        message["tool_calls"] = json!(tool_calls);
    }
    let mut usage = Usage::default();
    usage.absorb(msg.get("usage"));
    Some(json!({
        "id": clip(text_of(msg.get("id")).unwrap_or(""), 128),
        "object": "chat.completion",
        "created": now_s(),
        "model": clip(text_of(msg.get("model")).unwrap_or(""), 128),
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish_reason(text_of(msg.get("stop_reason"))),
        }],
        "usage": usage.chat(),
    }))
}

/// Anthropic's SSE events in, `chat.completion.chunk` lines out. Fed whatever bytes the
/// network delivered: an event split across reads is completed by the next one.
#[derive(Default)]
pub struct Stream {
    buf: Vec<u8>,
    id: String,
    model: String,
    usage: Usage,
    stop_reason: Option<String>,
    /// Anthropic content-block index to (tool-call index, the input to send when the block
    /// closes: what its start gave, until a piece of it is streamed).
    tools: HashMap<u64, (usize, Option<String>)>,
    done: bool,
}

impl Stream {
    fn chunk(&self, out: &mut Vec<u8>, delta: Value, finish: Option<&str>, extra: Option<Value>) {
        let mut c = json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "created": now_s(),
            "model": self.model,
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }],
        });
        if let Some((key, value)) = extra.as_ref().and_then(|e| e.as_object()?.iter().next()) {
            c[key.as_str()] = value.clone();
            if key == "usage" {
                c["choices"] = json!([]);
            }
        }
        out.extend_from_slice(format!("data: {c}\n\n").as_bytes());
    }

    /// End the reply with an error the caller can read, in the shape OpenRouter uses for an
    /// error after the stream began, and close it: the caller is never left waiting.
    fn fail(&mut self, out: &mut Vec<u8>, kind: &str, message: &str) {
        let error = json!({ "error": {
            "message": clip(message, 500), "type": clip(kind, 64), "code": 502,
        }});
        self.chunk(out, json!({}), Some("error"), Some(error));
        out.extend_from_slice(b"data: [DONE]\n\n");
        self.done = true;
    }

    fn tool_delta(&self, out: &mut Vec<u8>, index: usize, arguments: &str) {
        let call = json!({ "index": index, "function": { "arguments": arguments } });
        self.chunk(out, json!({ "tool_calls": [call] }), None, None);
    }

    fn event(&mut self, v: &Value, out: &mut Vec<u8>) {
        let index = v.get("index").and_then(Value::as_u64);
        match text_of(v.get("type")) {
            Some("message_start") => {
                let m = v.get("message");
                self.id = clip(text_of(m.and_then(|m| m.get("id"))).unwrap_or(""), 128);
                self.model = clip(text_of(m.and_then(|m| m.get("model"))).unwrap_or(""), 128);
                self.usage.absorb(m.and_then(|m| m.get("usage")));
                self.chunk(
                    out,
                    json!({ "role": "assistant", "content": "" }),
                    None,
                    None,
                );
            }
            Some("content_block_start") => {
                let b = v.get("content_block");
                let field = |k| b.and_then(|b: &Value| b.get(k));
                match text_of(field("type")) {
                    Some("text") => {
                        if let Some(t) = text_of(field("text")).filter(|t| !t.is_empty()) {
                            self.chunk(out, json!({ "content": t }), None, None);
                        }
                    }
                    Some("tool_use") => {
                        let Some(i) = index.filter(|_| self.tools.len() < MAX_TOOLS) else {
                            return;
                        };
                        // Tool calls are numbered in the order they open, whatever blocks of
                        // text or thinking sit between them.
                        let n = self.tools.len();
                        // A tool that takes no input is streamed no piece of it, or an
                        // empty one; the caller parses `arguments`, so it gets `{}`.
                        let whole = field("input")
                            .filter(|i| i.is_object())
                            .map_or_else(|| "{}".to_owned(), Value::to_string);
                        self.tools.insert(i, (n, Some(whole)));
                        let call = json!({
                            "index": n,
                            "id": text_of(field("id")).unwrap_or(""),
                            "type": "function",
                            "function": {
                                "name": text_of(field("name")).unwrap_or(""),
                                "arguments": "",
                            },
                        });
                        self.chunk(out, json!({ "tool_calls": [call] }), None, None);
                    }
                    _ => {}
                }
            }
            Some("content_block_delta") => {
                let d = v.get("delta");
                match text_of(d.and_then(|d| d.get("type"))) {
                    Some("text_delta") => {
                        if let Some(t) = text_of(d.and_then(|d| d.get("text"))) {
                            self.chunk(out, json!({ "content": t }), None, None);
                        }
                    }
                    Some("input_json_delta") => {
                        let json = text_of(d.and_then(|d| d.get("partial_json"))).unwrap_or("");
                        let Some((n, whole)) = index.and_then(|i| self.tools.get_mut(&i)) else {
                            return;
                        };
                        if !json.is_empty() {
                            *whole = None;
                            let n = *n;
                            self.tool_delta(out, n, json);
                        }
                    }
                    _ => {}
                }
            }
            Some("content_block_stop") => {
                // Input that was never streamed: what the block's start gave.
                let whole = index
                    .and_then(|i| self.tools.get_mut(&i))
                    .and_then(|(n, whole)| Some((*n, whole.take()?)));
                if let Some((n, json)) = whole {
                    self.tool_delta(out, n, &json);
                }
            }
            Some("message_delta") => {
                if let Some(s) = text_of(v.pointer("/delta/stop_reason")) {
                    self.stop_reason = Some(clip(s, 64));
                }
                self.usage.absorb(v.get("usage"));
            }
            Some("message_stop") => {
                let finish = finish_reason(self.stop_reason.as_deref());
                self.chunk(out, json!({}), Some(finish), None);
                let usage = json!({ "usage": self.usage.chat() });
                self.chunk(out, json!({}), None, Some(usage));
                out.extend_from_slice(b"data: [DONE]\n\n");
                self.done = true;
            }
            Some("error") => {
                let e = v.get("error");
                let field = |k| text_of(e.and_then(|e: &Value| e.get(k)));
                self.fail(
                    out,
                    field("type").unwrap_or("upstream_error"),
                    field("message").unwrap_or("the model provider reported an error"),
                );
            }
            // `ping`, thinking blocks and events this relay does not know.
            _ => {}
        }
    }

    fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        if self.done {
            return out;
        }
        self.buf.extend_from_slice(bytes);
        let buf = std::mem::take(&mut self.buf);
        let mut rest = &buf[..];
        while let Some(n) = rest.iter().position(|b| *b == b'\n') {
            let line = &rest[..n];
            rest = &rest[n + 1..];
            let event = std::str::from_utf8(line)
                .ok()
                .and_then(|l| l.trim().strip_prefix("data:"))
                .and_then(|d| serde_json::from_str::<Value>(d.trim()).ok());
            if let Some(v) = event {
                self.event(&v, &mut out);
            }
            if self.done {
                return out;
            }
        }
        if rest.len() > MAX_LINE {
            self.fail(
                &mut out,
                "upstream_error",
                "the model provider sent an oversized event",
            );
        } else {
            self.buf = rest.to_vec();
        }
        out
    }

    fn finish(&mut self) -> Vec<u8> {
        // A last line the provider did not end is still an event.
        let mut out = self.feed(b"\n");
        if !self.done {
            self.fail(
                &mut out,
                "upstream_error",
                "the model provider's reply ended early",
            );
        }
        out
    }
}

/// The provider's answer to a translated call, turned back as it arrives.
pub enum Reply {
    Stream(Stream),
    /// A whole message, held until it ends.
    Whole(Vec<u8>),
    /// The provider refused a call that asked for thinking off. The models that cannot turn
    /// it off answer 400 in words that differ by backend; the caller gets the sentence
    /// OpenRouter uses, which agents already know to retry on with thinking left on.
    ThinkingRefused,
}

impl Reply {
    /// How to read the answer to a call that got `status`; `None` passes it through as it is
    /// (an error body from the provider is already JSON with `error.message`).
    pub fn new(stream: bool, status: u16, thinking_off: bool) -> Option<Self> {
        match status {
            200..=299 if stream => Some(Self::Stream(Stream::default())),
            200..=299 => Some(Self::Whole(Vec::new())),
            400 if thinking_off => Some(Self::ThinkingRefused),
            _ => None,
        }
    }

    /// Bytes for the caller from bytes the provider sent. `Err` ends the reply.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<u8>, &'static str> {
        match self {
            Self::Stream(s) => Ok(s.feed(bytes)),
            Self::Whole(buf) if buf.len() + bytes.len() > MAX_REPLY => {
                Err("the model provider's reply is too large")
            }
            Self::Whole(buf) => {
                buf.extend_from_slice(bytes);
                Ok(Vec::new())
            }
            Self::ThinkingRefused => Ok(Vec::new()),
        }
    }

    /// What is left to send once the provider's reply has ended.
    pub fn finish(&mut self) -> Result<Vec<u8>, &'static str> {
        match self {
            Self::Stream(s) => Ok(s.finish()),
            Self::Whole(buf) => serde_json::from_slice::<Value>(buf)
                .ok()
                .as_ref()
                .and_then(completion)
                .map(|c| c.to_string().into_bytes())
                .ok_or("the model provider's reply is not a message"),
            Self::ThinkingRefused => Ok(json!({ "error": {
                "message": "Reasoning is mandatory for this endpoint and cannot be disabled.",
                "type": "invalid_request_error",
                "code": 400,
            }})
            .to_string()
            .into_bytes()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agent_body_becomes_a_messages_body() {
        let chat = json!({
            "model": "anthropic/claude-haiku-5.5",
            "stream": true,
            "usage": { "include": true },
            "provider": { "order": ["anthropic"] },
            "user": "u1",
            "metadata": { "a": 1 },
            "seed": 7,
            "reasoning": { "effort": "minimal" },
            "temperature": 1.4,
            "top_p": 0.9,
            "stop": ["END", ""],
            "max_completion_tokens": 900,
            "parallel_tool_calls": false,
            "tool_choice": "required",
            "tools": [
                { "type": "function", "function": { "name": "read", "description": "Read a file",
                    "parameters": { "type": "object", "properties": { "path": { "type": "string" } } } } },
                { "type": "function", "function": { "name": "now" },
                  "cache_control": { "type": "ephemeral", "ttl": "1h", "x": 1 } },
                { "type": "function" },
            ],
            "messages": [
                { "role": "system", "content": "You are Arbos." },
                { "role": "system", "content": [
                    { "type": "text", "text": "Long rules.", "cache_control": { "type": "ephemeral" } },
                    { "type": "text", "text": "" },
                ]},
                { "role": "user", "name": "doug", "content": [
                    { "type": "text", "text": "What is in this?" },
                    { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } },
                    { "type": "image_url", "image_url": { "url": "https://x.example/a.png" } },
                    { "type": "image_url", "image_url": { "url": "file:///etc/passwd" } },
                    { "type": "input_audio", "input_audio": {} },
                ]},
                { "role": "assistant", "content": "Looking.", "reasoning_details": [{ "x": 1 }],
                  "tool_calls": [
                    { "id": "t1", "type": "function", "function": { "name": "read", "arguments": "{\"path\":\"a\"}" } },
                    { "id": "t2", "type": "function", "function": { "name": "now", "arguments": "not json" } },
                    { "type": "function", "function": { "name": "no_id" } },
                ]},
                { "role": "tool", "tool_call_id": "t1", "content": "file a" },
                { "role": "tool", "tool_call_id": "t2", "content": [
                    { "type": "text", "text": "noon", "cache_control": { "type": "ephemeral" } },
                ]},
                { "role": "user", "content": "Thanks." },
                { "role": "assistant", "content": null },
                { "role": "mystery", "content": "dropped" },
            ],
        });
        let (body, thinking_off) = request(&chat, "claude-haiku-5-5");
        assert!(!thinking_off);
        assert_eq!(
            body,
            json!({
                "model": "claude-haiku-5-5",
                "max_tokens": 900,
                "stream": true,
                "system": [
                    { "type": "text", "text": "You are Arbos." },
                    { "type": "text", "text": "Long rules.", "cache_control": { "type": "ephemeral" } },
                ],
                "messages": [
                    { "role": "user", "content": [
                        { "type": "text", "text": "What is in this?" },
                        { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "AAAA" } },
                        { "type": "image", "source": { "type": "url", "url": "https://x.example/a.png" } },
                    ]},
                    { "role": "assistant", "content": [
                        { "type": "text", "text": "Looking." },
                        { "type": "tool_use", "id": "t1", "name": "read", "input": { "path": "a" } },
                        { "type": "tool_use", "id": "t2", "name": "now", "input": {} },
                    ]},
                    { "role": "user", "content": [
                        { "type": "tool_result", "tool_use_id": "t1",
                          "content": [{ "type": "text", "text": "file a" }] },
                        { "type": "tool_result", "tool_use_id": "t2",
                          "content": [{ "type": "text", "text": "noon" }],
                          "cache_control": { "type": "ephemeral" } },
                        { "type": "text", "text": "Thanks." },
                    ]},
                ],
                "tools": [
                    { "name": "read", "description": "Read a file",
                      "input_schema": { "type": "object", "properties": { "path": { "type": "string" } } } },
                    { "name": "now", "input_schema": { "type": "object", "properties": {} },
                      "cache_control": { "type": "ephemeral", "ttl": "1h" } },
                ],
                "tool_choice": { "type": "any", "disable_parallel_tool_use": true },
                "temperature": 1.0,
                "top_p": 0.9,
                "stop_sequences": ["END"],
                "output_config": { "effort": "low" },
            })
        );
    }

    #[test]
    fn defaults_tool_choice_and_thinking_off() {
        let tools = json!([{ "type": "function", "function": { "name": "f" } }]);
        let chat = |extra: Value| {
            let mut c =
                json!({ "messages": [{ "role": "user", "content": "hi" }], "tools": tools });
            c.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            request(&c, "m").0
        };
        let plain = chat(json!({}));
        assert_eq!(plain["max_tokens"], MAX_TOKENS_WHOLE);
        assert_eq!(
            chat(json!({ "stream": true }))["max_tokens"],
            MAX_TOKENS_STREAM
        );
        assert_eq!(chat(json!({ "max_tokens": 5 }))["max_tokens"], 5);
        for absent in [
            "tool_choice",
            "thinking",
            "output_config",
            "system",
            "stream",
        ] {
            assert!(plain.get(absent).is_none(), "{absent}");
        }
        for (choice, want) in [
            (json!("auto"), json!({ "type": "auto" })),
            (json!("none"), json!({ "type": "none" })),
            (
                json!({ "type": "function", "function": { "name": "f" } }),
                json!({ "type": "tool", "name": "f" }),
            ),
        ] {
            assert_eq!(chat(json!({ "tool_choice": choice }))["tool_choice"], want);
        }
        for off in [
            json!({ "reasoning": { "enabled": false, "effort": "high" } }),
            json!({ "reasoning_effort": "none" }),
        ] {
            let mut c = json!({ "messages": [] });
            c.as_object_mut()
                .unwrap()
                .extend(off.as_object().unwrap().clone());
            let (body, thinking_off) = request(&c, "m");
            assert!(thinking_off);
            assert_eq!(body["thinking"], json!({ "type": "disabled" }));
            assert!(body.get("output_config").is_none());
        }
        assert_eq!(
            chat(json!({ "reasoning_effort": "xhigh" }))["output_config"]["effort"],
            "xhigh"
        );
        // Not an object, no messages: still a body, never a panic.
        assert_eq!(request(&json!([1]), "m").0["messages"], json!([]));
    }

    fn whole(status: u16, body: &Value) -> Result<Value, &'static str> {
        let mut r = Reply::new(false, status, false).unwrap();
        assert!(r.feed(body.to_string().as_bytes())?.is_empty());
        Ok(serde_json::from_slice(&r.finish()?).unwrap())
    }

    #[test]
    fn a_message_becomes_a_chat_completion() {
        let c = whole(
            200,
            &json!({
                "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-haiku-5-5",
                "content": [
                    { "type": "thinking", "thinking": "", "signature": "s" },
                    { "type": "text", "text": "On it. " },
                    { "type": "text", "text": "Reading." },
                    { "type": "tool_use", "id": "toolu_1", "name": "read", "input": { "path": "a" } },
                    { "type": "tool_use", "id": "toolu_2", "name": "now", "input": "bad" },
                ],
                "stop_reason": "tool_use",
                "usage": { "input_tokens": 10, "output_tokens": 7, "cache_read_input_tokens": 100,
                           "cache_creation_input_tokens": 30, "cost": 0.002 },
            }),
        )
        .unwrap();
        assert_eq!(c["object"], "chat.completion");
        assert_eq!(c["id"], "msg_1");
        assert_eq!(c["model"], "claude-haiku-5-5");
        let choice = &c["choices"][0];
        assert_eq!(choice["finish_reason"], "tool_calls");
        assert_eq!(choice["message"]["content"], "On it. Reading.");
        assert_eq!(
            choice["message"]["tool_calls"],
            json!([
                { "id": "toolu_1", "type": "function",
                  "function": { "name": "read", "arguments": "{\"path\":\"a\"}" } },
                { "id": "toolu_2", "type": "function", "function": { "name": "now", "arguments": "{}" } },
            ])
        );
        assert_eq!(
            c["usage"],
            json!({
                "prompt_tokens": 140, "completion_tokens": 7, "total_tokens": 147,
                "prompt_tokens_details": { "cached_tokens": 100, "cache_write_tokens": 30 },
                "cost": 0.002,
            })
        );

        let only_tool = whole(
            200,
            &json!({ "type": "message", "stop_reason": "max_tokens", "content": [
                { "type": "tool_use", "id": "t", "name": "f", "input": {} },
            ]}),
        )
        .unwrap();
        assert_eq!(only_tool["choices"][0]["message"]["content"], Value::Null);
        assert_eq!(only_tool["choices"][0]["finish_reason"], "length");
        for (stop, want) in [
            ("end_turn", "stop"),
            ("stop_sequence", "stop"),
            ("refusal", "content_filter"),
        ] {
            let c = whole(
                200,
                &json!({ "type": "message", "content": [], "stop_reason": stop }),
            );
            assert_eq!(c.unwrap()["choices"][0]["finish_reason"], want);
        }

        // What is not a message is an error for the caller, not a reply with nothing in it.
        for bad in [
            json!({ "type": "error" }),
            json!({ "content": "x" }),
            json!([]),
        ] {
            assert!(whole(200, &bad).is_err(), "{bad}");
        }
        let mut r = Reply::new(false, 200, false).unwrap();
        assert!(r.feed(b"{not json").unwrap().is_empty());
        assert!(r.finish().is_err());
        let mut big = Reply::Whole(vec![0; MAX_REPLY]);
        assert!(big.feed(b"x").is_err());

        // An error status goes through as the provider wrote it, except the one refusal agents
        // act on.
        assert!(Reply::new(true, 429, true).is_none());
        assert!(Reply::new(false, 400, false).is_none());
        let mut refused = Reply::new(true, 400, true).unwrap();
        assert!(refused.feed(b"{\"type\":\"error\"}").unwrap().is_empty());
        let body: Value = serde_json::from_slice(&refused.finish().unwrap()).unwrap();
        let said = body["error"]["message"].as_str().unwrap().to_lowercase();
        assert!(said.contains("reasoning") && said.contains("cannot be disabled"));
    }

    /// The chunks in what the caller was sent, and whether it ended with `[DONE]`.
    fn sent(out: &[u8]) -> (Vec<Value>, bool) {
        let text = std::str::from_utf8(out).unwrap();
        let mut lines: Vec<&str> = text.split("\n\n").filter(|l| !l.is_empty()).collect();
        let done = lines.last() == Some(&"data: [DONE]");
        if done {
            lines.pop();
        }
        let parsed = lines
            .iter()
            .map(|l| serde_json::from_str(l.strip_prefix("data: ").unwrap()).unwrap())
            .collect();
        (parsed, done)
    }

    const SSE: &str = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_9\",\"model\":\"claude-haiku-5-5\",\"usage\":{\"input_tokens\":12,\"cache_read_input_tokens\":1000,\"cache_creation_input_tokens\":50,\"output_tokens\":1}}}\n\n",
        "event: ping\ndata: {\"type\":\"ping\"}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"abc\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Héllo\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_a\",\"name\":\"read\",\"input\":{}}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"pa\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"th\\\":\\\"a\\\"}\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":3,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_b\",\"name\":\"now\",\"input\":{\"tz\":\"utc\"}}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":3}\n\n",
        "data: {\"type\":\"some_new_event\",\"index\":\"x\"}\n\n",
        "data: not json\n\n",
        "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"lost\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":99,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"lost\"}}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":40,\"cost\":0.0005}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"after the end\"}}\n\n",
    );

    fn check_stream(out: &[u8]) {
        let (chunks, done) = sent(out);
        assert!(done);
        for c in &chunks {
            assert_eq!(c["object"], "chat.completion.chunk");
            assert_eq!(c["id"], "msg_9");
            assert_eq!(c["model"], "claude-haiku-5-5");
        }
        let deltas: Vec<&Value> = chunks.iter().map(|c| &c["choices"][0]["delta"]).collect();
        assert_eq!(deltas[0], &json!({ "role": "assistant", "content": "" }));
        assert_eq!(deltas[1], &json!({ "content": "Héllo" }));
        let call = |d: &Value| d["tool_calls"][0].clone();
        assert_eq!(
            call(deltas[2]),
            json!({ "index": 0, "id": "toolu_a", "type": "function",
                    "function": { "name": "read", "arguments": "" } })
        );
        assert_eq!(
            call(deltas[3]),
            json!({ "index": 0, "function": { "arguments": "{\"pa" } })
        );
        assert_eq!(
            call(deltas[4]),
            json!({ "index": 0, "function": { "arguments": "th\":\"a\"}" } })
        );
        assert_eq!(call(deltas[5])["index"], 1);
        assert_eq!(call(deltas[5])["id"], "toolu_b");
        assert_eq!(
            call(deltas[6]),
            json!({ "index": 1, "function": { "arguments": "{\"tz\":\"utc\"}" } })
        );
        assert_eq!(chunks[7]["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(chunks[8]["choices"], json!([]));
        assert_eq!(
            chunks[8]["usage"],
            json!({
                "prompt_tokens": 1062, "completion_tokens": 40, "total_tokens": 1102,
                "prompt_tokens_details": { "cached_tokens": 1000, "cache_write_tokens": 50 },
                "cost": 0.0005,
            })
        );
        assert_eq!(chunks.len(), 9, "nothing after the end");
    }

    #[test]
    fn a_stream_becomes_chunks_however_the_bytes_are_cut() {
        let mut r = Reply::new(true, 200, false).unwrap();
        let mut out = r.feed(SSE.as_bytes()).unwrap();
        out.extend(r.finish().unwrap());
        check_stream(&out);
        // One byte at a time cuts every event, and the two-byte `é`, across reads.
        for size in [1, 7, 64] {
            let mut r = Reply::new(true, 200, false).unwrap();
            let mut out = Vec::new();
            for piece in SSE.as_bytes().chunks(size) {
                out.extend(r.feed(piece).unwrap());
            }
            out.extend(r.finish().unwrap());
            check_stream(&out);
        }
    }

    #[test]
    fn a_stream_that_fails_tells_the_caller_and_ends() {
        let start =
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"model\":\"x\"}}\n\n";
        let error = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";
        let mut s = Stream::default();
        let mut out = s.feed(format!("{start}{error}").as_bytes());
        out.extend(s.feed(start.as_bytes()));
        out.extend(s.finish());
        let (chunks, done) = sent(&out);
        assert!(done);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[1]["choices"][0]["finish_reason"], "error");
        assert_eq!(
            chunks[1]["error"],
            json!({ "message": "Overloaded", "type": "overloaded_error", "code": 502 })
        );

        // The provider hangs up before `message_stop`.
        let mut s = Stream::default();
        let mut out = s.feed(start.as_bytes());
        out.extend(s.feed(b"data: {\"type\":\"content_block_del"));
        out.extend(s.finish());
        let (chunks, done) = sent(&out);
        assert!(done);
        assert_eq!(chunks[1]["choices"][0]["finish_reason"], "error");
        assert!(chunks[1]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("ended early"));

        // An error with nothing in it, and a line that never ends.
        let mut s = Stream::default();
        let (chunks, done) = sent(&s.feed(b"data: {\"type\":\"error\"}\n"));
        assert!(done);
        assert_eq!(chunks[0]["error"]["type"], "upstream_error");
        let mut s = Stream::default();
        let (chunks, done) = sent(&s.feed(&vec![b'a'; MAX_LINE + 1]));
        assert!(done);
        assert!(chunks[0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("oversized"));
        assert!(s.buf.is_empty() && s.feed(b"more").is_empty());

        // More tool calls than are tracked: the rest are left out, nothing grows.
        let mut s = Stream::default();
        for i in 0..MAX_TOOLS + 5 {
            s.feed(format!("data: {{\"type\":\"content_block_start\",\"index\":{i},\"content_block\":{{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"f\"}}}}\n").as_bytes());
        }
        assert_eq!(s.tools.len(), MAX_TOOLS);
    }

    #[test]
    fn a_tool_call_with_no_input_has_an_empty_object_for_arguments() {
        // Anthropic streams nothing, or one empty piece, for a tool that takes no input; the
        // caller parses `arguments` as JSON, and "" is not JSON.
        for delta in [
            "",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\"}}\n\n",
        ] {
            let mut s = Stream::default();
            let out = s.feed(
                format!(
                    "data: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"now\",\"input\":{{}}}}}}\n\n{delta}data: {{\"type\":\"content_block_stop\",\"index\":0}}\n\ndata: {{\"type\":\"message_stop\"}}\n\n"
                )
                .as_bytes(),
            );
            let (chunks, done) = sent(&out);
            assert!(done);
            let arguments: String = chunks
                .iter()
                .filter_map(|c| {
                    c.pointer("/choices/0/delta/tool_calls/0/function/arguments")?
                        .as_str()
                })
                .collect();
            assert_eq!(arguments, "{}");
        }
    }

    #[test]
    fn a_stream_with_crlf_lines_or_no_last_newline_still_ends_well() {
        let crlf = SSE.replace('\n', "\r\n");
        let unended = SSE
            .split_once("data: {\"type\":\"message_stop\"}")
            .unwrap()
            .0
            .to_owned()
            + "data: {\"type\":\"message_stop\"}";
        for sse in [crlf, unended] {
            let mut s = Stream::default();
            let mut out = Vec::new();
            for piece in sse.as_bytes().chunks(5) {
                out.extend(s.feed(piece));
            }
            out.extend(s.finish());
            check_stream(&out);
        }
    }
}
