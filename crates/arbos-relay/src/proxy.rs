//! Model proxy (D2): OpenAI-compatible and Anthropic-compatible passthrough.
//! The box authenticates with its box token; the relay adds the real provider
//! key, streams bytes through untouched, and meters tokens + USD per project.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures::StreamExt;
use serde_json::{json, Value};

use crate::auth::Principal;
use crate::proxy_trace::{generation_marks, prompt_shape, upstream_marks};
use crate::state::AppState;

#[derive(Debug, Clone, Copy)]
enum Api {
    OpenAi,
    Anthropic,
    /// OpenRouter's Decisions API (`POST /api/alpha/decisions`): typed yes/no, choice and score
    /// answers from a decision model such as TypeSafe Jev. Never streams; billed on input tokens.
    Decisions,
}

/// OpenRouter's API root (`https://openrouter.ai/api`) for endpoints outside `/v1`, derived from
/// the configured OpenAI-compatible base so a self-hoster's custom OpenRouter base still works.
fn openrouter_root(openai_base: &str) -> String {
    let base = openai_base.trim_end_matches('/');
    if base.contains("openrouter") {
        base.strip_suffix("/v1").unwrap_or(base).to_owned()
    } else {
        "https://openrouter.ai/api".to_owned()
    }
}

#[derive(Default, Debug)]
struct Meter {
    model: String,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    cost: Option<f64>,
    openai_input: Option<i64>,
    usage_seen: bool,
    finished: bool,
}

pub(crate) fn start_of_utc_day_ms() -> i64 {
    let now = arbos_core::ids::now_ms();
    now - now.rem_euclid(86_400_000)
}

/// USD per million tokens: input, output, cache read, cache write.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Rate {
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
}

impl Rate {
    const fn anthropic(input: f64, output: f64) -> Self {
        Self {
            input,
            output,
            cache_read: input * 0.1,
            cache_write: input * 1.25,
        }
    }

    fn times(self, k: f64) -> Self {
        Self {
            input: self.input * k,
            output: self.output * k,
            cache_read: self.cache_read * k,
            cache_write: self.cache_write * k,
        }
    }
}

/// List price when the upstream does not report cost (the Anthropic messages path).
/// `prompt_tokens` = input + cache read + cache write, for the long-context tiers.
/// Rates follow OpenRouter's listing (pi's model registry, 2026-10-21). The old family guess
/// put `claude-fable-5.1` at $1 / $5 — a tenth of its $10 / $50 — so a 242k-token turn was
/// metered at $0.30 instead of $3 and the spend caps saw a tenth of the money
/// (feedback relay-model-pricing-2026-10-21).
fn price(model: &str, prompt_tokens: i64) -> Rate {
    // A subnet writes a version with a dash (`claude-haiku-5-5`), OpenRouter with a dot.
    let m = model.to_ascii_lowercase().replace('.', "-");
    if m.contains("fable-5-1") {
        return Rate {
            input: 10.0,
            output: 50.0,
            cache_read: 0.25,
            cache_write: 12.5,
        };
    }
    if m.contains("fable") {
        return Rate {
            input: 10.0,
            output: 50.0,
            cache_read: 1.0,
            cache_write: 12.5,
        };
    }
    if m.contains("opus") {
        return Rate::anthropic(4.0, 20.0);
    }
    if m.contains("sonnet") {
        return Rate::anthropic(2.0, 10.0);
    }
    if m.contains("haiku-5-5") {
        // Haiku 5.5 bills 5× past 100k prompt tokens.
        let base = Rate::anthropic(0.1, 0.5);
        return if prompt_tokens > 100_000 {
            base.times(5.0)
        } else {
            base
        };
    }
    if m.contains("haiku") {
        return Rate::anthropic(0.1, 0.5);
    }
    if m.contains("mini") || m.contains("nano") || m.contains("flash") {
        return Rate::anthropic(0.2, 1.25);
    }
    Rate::anthropic(1.0, 5.0)
}

/// Leaf id of an OpenRouter-style `vendor/name` (or the bare id).
fn model_leaf(model: &str) -> &str {
    model.rsplit('/').next().unwrap_or(model)
}

/// An OpenAI model id as the apps send it: `openai/<leaf>` (OpenRouter style) or a bare
/// `gpt-*` / `o*` / `chatgpt-*` leaf.
fn is_openai_model(model: &str) -> bool {
    let m = model.trim();
    if let Some(leaf) = m.strip_prefix("openai/") {
        return !leaf.is_empty();
    }
    if m.contains('/') {
        return false;
    }
    let l = m.to_ascii_lowercase();
    l.starts_with("gpt-")
        || l.starts_with("chatgpt-")
        || l.starts_with("o1")
        || l.starts_with("o3")
        || l.starts_with("o4")
}

/// The subnet provider a model id names, and the id that provider knows it by: `engy/glm-5.3`
/// is Engy's `glm-5.3`. Only a provider the relay holds a key for; any other id is `None` and
/// takes the routes below.
///
/// With a SayGM key, the Claude and GPT ids the agents already carry go to SayGM too, so no
/// project's saved model changes: `anthropic/claude-opus-5.5` is SayGM's `claude-opus-5-5`
/// (SayGM writes Claude versions with a dash) and `openai/gpt-6-astra` is its `gpt-6-astra`.
/// Unset the key and they take OpenRouter again.
fn subnet_of<'a>(
    cfg: &'a crate::state::Config,
    model: &'a str,
) -> Option<(&'a crate::state::Subnet, std::borrow::Cow<'a, str>)> {
    let (name, leaf) = model.split_once('/')?;
    use std::borrow::Cow;
    let (name, leaf) = match name {
        "anthropic" => ("saygm", Cow::Owned(leaf.replace('.', "-"))),
        "openai" => ("saygm", Cow::Borrowed(leaf)),
        _ => (name, Cow::Borrowed(leaf)),
    };
    let subnet = cfg.subnets.iter().find(|s| s.name == name)?;
    (!leaf.is_empty()).then_some((subnet, leaf))
}

/// Send this OpenAI model straight to OpenAI (first-party key) instead of through OpenRouter?
/// Yes when the relay has an `OPENAI_API_KEY` and the route is `direct` or `auto`; the model id
/// then loses its `openai/` prefix. OpenRouter's OpenAI route refuses our account.
fn openai_goes_direct(cfg: &crate::state::Config, model: &str) -> bool {
    use crate::state::OpenAiRoute;
    if !is_openai_model(model) || cfg.openai_key.is_none() {
        return false;
    }
    match cfg.openai_route {
        OpenAiRoute::Direct | OpenAiRoute::Auto => true,
        OpenAiRoute::OpenRouter => false,
    }
}

/// GPT-5 / GPT-6 (and o-series) OpenAI reasoning models: OpenRouter lists no `temperature`,
/// and OpenAI itself rejects `max_tokens` in favour of `max_completion_tokens`.
fn is_openai_reasoning_model(model: &str) -> bool {
    let leaf = model_leaf(model).to_ascii_lowercase();
    leaf.starts_with("gpt-5")
        || leaf.starts_with("gpt-6")
        || leaf.starts_with("o1")
        || leaf.starts_with("o3")
        || leaf.starts_with("o4")
}

/// GPT-6 Astra and GPT-6.1 Sol (and GPT-5) refuse `reasoning_effort: none|minimal`.
fn openai_requires_min_effort(model: &str) -> bool {
    let leaf = model_leaf(model).to_ascii_lowercase();
    leaf.contains("astra") || leaf.contains("6.1-sol") || leaf.starts_with("gpt-5")
}

fn bump_effort_if_needed(effort: &str) -> Option<&'static str> {
    match effort.to_ascii_lowercase().as_str() {
        "none" | "off" | "minimal" => Some("low"),
        _ => None,
    }
}

/// Rewrite a chat/completions or responses body so GPT-5/GPT-6 (incl. Astra) are accepted
/// upstream: drop sampling params, prefer `max_completion_tokens`, and bump a forbidden
/// `none`/`minimal` reasoning effort to `low`.
fn normalize_openai_reasoning_body(model: &str, body: &mut Value) {
    if !is_openai_reasoning_model(model) {
        return;
    }
    if let Some(obj) = body.as_object_mut() {
        for k in ["temperature", "top_p", "logprobs", "top_logprobs"] {
            obj.remove(k);
        }
        if let Some(max) = obj.remove("max_tokens") {
            obj.entry("max_completion_tokens").or_insert(max);
        }
        if openai_requires_min_effort(model) {
            if let Some(effort) = obj.get("reasoning_effort").and_then(Value::as_str) {
                if let Some(bumped) = bump_effort_if_needed(effort) {
                    obj.insert("reasoning_effort".into(), json!(bumped));
                }
            }
            if let Some(reasoning) = obj.get_mut("reasoning") {
                if let Some(r) = reasoning.as_object_mut() {
                    if let Some(effort) = r.get("effort").and_then(Value::as_str) {
                        if let Some(bumped) = bump_effort_if_needed(effort) {
                            r.insert("effort".into(), json!(bumped));
                        }
                    }
                }
            }
        }
    }
}

/// Reduce a chat/completions body to the fields plain OpenAI chat has. The agents write
/// OpenRouter's dialect and a subnet provider refuses a field it does not know (SayGM answers
/// 400 "fields the buyer codec cannot preserve"), so what is kept is a list, not what is
/// dropped. `reasoning.effort` becomes `reasoning_effort`. Prompt-cache marks are dropped:
/// neither provider's chat API carries them. A Claude call does not come through here: it is
/// sent on the messages API, which caches ([`crate::anthropic_chat`]).
fn plain_chat_body(body: &mut Value) {
    const TOP: [&str; 17] = [
        "model",
        "messages",
        "tools",
        "tool_choice",
        "parallel_tool_calls",
        "stream",
        "stream_options",
        "max_tokens",
        "max_completion_tokens",
        "temperature",
        "top_p",
        "stop",
        "seed",
        "response_format",
        "reasoning_effort",
        "frequency_penalty",
        "presence_penalty",
    ];
    const MESSAGE: [&str; 5] = ["role", "content", "name", "tool_calls", "tool_call_id"];
    let Some(o) = body.as_object_mut() else {
        return;
    };
    let effort = o.get("reasoning").and_then(|r| r.get("effort")).cloned();
    if let Some(e) = effort.filter(|e| matches!(e.as_str(), Some("low" | "medium" | "high"))) {
        o.entry("reasoning_effort").or_insert(e);
    }
    o.retain(|k, _| TOP.contains(&k.as_str()));
    let unmark = |v: &mut Value| {
        v.as_object_mut().map(|p| p.remove("cache_control"));
    };
    for m in o
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        if let Some(m) = m.as_object_mut() {
            m.retain(|k, _| MESSAGE.contains(&k.as_str()));
            for part in m
                .get_mut("content")
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
            {
                unmark(part);
            }
        }
    }
    for t in o
        .get_mut("tools")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        unmark(t);
    }
}

impl Meter {
    fn usd(&self) -> f64 {
        if let Some(c) = self.cost {
            return c;
        }
        let r = price(&self.model, self.input + self.cache_read + self.cache_write);
        (self.input as f64 * r.input
            + self.output as f64 * r.output
            + self.cache_read as f64 * r.cache_read
            + self.cache_write as f64 * r.cache_write)
            / 1_000_000.0
    }

    fn absorb_cost(&mut self, u: &Value) {
        if let Some(c) = u
            .get("cost")
            .and_then(Value::as_f64)
            .filter(|c| c.is_finite() && *c >= 0.0)
        {
            self.cost = Some(c);
        }
    }

    fn absorb_openai_usage(&mut self, u: &Value) {
        if let Some(n) = u
            .get("prompt_tokens")
            .or_else(|| u.get("input_tokens"))
            .and_then(Value::as_i64)
        {
            self.openai_input = Some(n.max(0));
            self.usage_seen = true;
        }
        if let Some(n) = u
            .get("completion_tokens")
            .or_else(|| u.get("output_tokens"))
            .and_then(Value::as_i64)
        {
            self.output = n.max(0);
            self.usage_seen = true;
        }
        if let Some(n) = u
            .pointer("/prompt_tokens_details/cached_tokens")
            .or_else(|| u.pointer("/input_tokens_details/cached_tokens"))
            .and_then(Value::as_i64)
        {
            self.cache_read = n.max(0);
        }
        if let Some(n) = u
            .pointer("/prompt_tokens_details/cache_write_tokens")
            .and_then(Value::as_i64)
        {
            self.cache_write = n.max(0);
        }
        // OpenAI prompt counts include cached tokens. Normalize into disjoint buckets, also
        // when an upstream repeats a cumulative usage snapshot or sends details separately.
        if let Some(total) = self.openai_input {
            self.cache_read = self.cache_read.min(total);
            self.cache_write = self.cache_write.min(total - self.cache_read);
            self.input = total - self.cache_read - self.cache_write;
        }
        self.absorb_cost(u);
    }

    fn absorb_anthropic_usage(&mut self, u: &Value) {
        for (key, target) in [
            ("input_tokens", &mut self.input),
            ("output_tokens", &mut self.output),
            ("cache_read_input_tokens", &mut self.cache_read),
            ("cache_creation_input_tokens", &mut self.cache_write),
        ] {
            if let Some(n) = u.get(key).and_then(Value::as_i64) {
                *target = n.max(0);
                self.usage_seen = true;
            }
        }
        self.absorb_cost(u);
    }

    fn scan_value(&mut self, api: Api, v: &Value) {
        let body = v.get("response").filter(|r| r.is_object()).unwrap_or(v);
        if let Some(m) = body.get("model").and_then(Value::as_str) {
            self.model = m.to_owned();
        }
        match api {
            Api::OpenAi => {
                if let Some(u) = body.get("usage").filter(|u| u.is_object()) {
                    self.absorb_openai_usage(u);
                    // Chat Completions emits its aggregate usage at the end; Responses nests
                    // usage in response.completed (response.failed may carry partial usage).
                    self.finished |= v.get("response").is_none()
                        && (u.get("completion_tokens").is_some()
                            || u.get("output_tokens").is_some());
                }
                self.finished |=
                    v.get("type").and_then(Value::as_str) == Some("response.completed");
            }
            Api::Anthropic => {
                if let Some(u) = v.pointer("/message/usage") {
                    self.absorb_anthropic_usage(u);
                    if let Some(m) = v.pointer("/message/model").and_then(Value::as_str) {
                        self.model = m.to_owned();
                    }
                }
                if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
                    self.absorb_anthropic_usage(u);
                }
                self.finished |=
                    matches!(v.get("type").and_then(Value::as_str), Some("message_stop"))
                        || v.get("stop_reason").is_some_and(|s| !s.is_null())
                        || v.pointer("/delta/stop_reason")
                            .is_some_and(|s| !s.is_null());
            }
            Api::Decisions => {
                if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
                    self.absorb_anthropic_usage(u);
                    self.finished = true;
                }
            }
        }
    }

    /// Complete JSON bodies (including pretty JSON), or complete SSE data lines.
    fn scan(&mut self, api: Api, text: &str) {
        if let Ok(v) = serde_json::from_str::<Value>(text) {
            self.scan_value(api, &v);
            return;
        }
        for line in text.lines() {
            let payload = line
                .strip_prefix("data:")
                .map(str::trim)
                .unwrap_or(line.trim());
            if let Ok(v) = serde_json::from_str::<Value>(payload) {
                self.scan_value(api, &v);
            }
        }
    }
}

/// Which project a box's model call is for: the box serves every project of its user, so the
/// per-workspace model stub names the project in `X-Arbos-Project`; without it, usage lands on the
/// user's most recently active project.
pub(crate) fn project_of(state: &AppState, p: &Principal, headers: &HeaderMap) -> Option<String> {
    let Principal::Box { user_id } = p else {
        return None;
    };
    if let Some(h) = headers
        .get("x-arbos-project")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
    {
        if let Ok(Some(proj)) = state.db.project(h) {
            if proj.user_id == *user_id {
                return Some(proj.id);
            }
        }
    }
    state
        .db
        .projects_of_user(user_id)
        .ok()
        .and_then(|v| v.into_iter().next())
        .map(|p| p.id)
}

fn usage_context(headers: &HeaderMap) -> arbos_core::usage::UsageContext {
    let mut context = arbos_core::usage::UsageContext::default();
    // IDs are metadata, never SQL fragments. Bound them before persisting and do not
    // forward internal attribution headers to the upstream provider.
    let read = |name| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 256
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
            })
            .map(str::to_owned)
    };
    context.session_id = read("x-arbos-session");
    if context.session_id.is_some() {
        context.session_run_id = read("x-arbos-session-run");
        context.parent_session_id = read("x-arbos-parent-session");
        context.chat_id = read("x-arbos-chat");
        context.turn_id = read("x-arbos-turn");
        context.job_id = read("x-arbos-job");
    }
    context
}

/// Hex characters in the id the relay gives each model call and returns in `x-arbos-req-id`.
pub const REQ_ID_HEX: usize = 32;

fn new_req_id() -> String {
    use rand::Rng;
    let mut out = String::with_capacity(REQ_ID_HEX);
    let mut rng = rand::thread_rng();
    for _ in 0..REQ_ID_HEX {
        out.push(char::from_digit(rng.gen_range(0..16), 16).unwrap());
    }
    out
}

const PASS_HEADERS: &[&str] = &[
    "anthropic-version",
    "anthropic-beta",
    "accept",
    "content-type",
    "x-title",
    "http-referer",
];

async fn forward(
    state: AppState,
    principal: Principal,
    headers: HeaderMap,
    api: Api,
    path_tail: &str,
    mut body: Bytes,
    project_override: Option<String>,
) -> Response {
    let project_id = match project_override {
        Some(id) if matches!(principal, Principal::Admin) => id,
        Some(id) => match state.db.project(&id) {
            Ok(Some(project)) if state.allows(&principal, &project.id) => project.id,
            _ => return (StatusCode::NOT_FOUND, "no such project").into_response(),
        },
        None => {
            project_of(&state, &principal, &headers).unwrap_or_else(|| "relay-admin".to_owned())
        }
    };
    if let Err(r) = crate::credits::check_call(&state, &principal, &project_id) {
        return crate::credits::refused_response(&r);
    }

    let mut req_json: Option<Value> = serde_json::from_slice(&body).ok();
    let mut model = req_json
        .as_ref()
        .and_then(|v| v.get("model"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let is_stream = req_json
        .as_ref()
        .and_then(|v| v.get("stream"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // One line per model call, joined to its completion line — and to the box's turn log, via
    // the `x-arbos-req-id` returned below — by `req_id`. The proxy sees every prompt and logs
    // none of it: what goes in the journal is the shape, hashed.
    let req_id = new_req_id();
    let context = usage_context(&headers);
    let shape = req_json.as_ref().map(prompt_shape).unwrap_or_default();
    tracing::info!(
        req_id,
        project = project_id,
        api = ?api,
        model,
        stream = is_stream,
        bytes = body.len(),
        system_sha = shape.system_sha.as_deref().unwrap_or(""),
        tools_sha = shape.tools_sha.as_deref().unwrap_or(""),
        prefix_sha = shape.prefix_sha.as_deref().unwrap_or(""),
        tools = shape.tools,
        messages = shape.messages,
        cache_marks = shape.cache_marks,
        cache_ttl = shape.cache_ttl,
        "model call in"
    );

    // The subnet that serves this call, for its usage row: these providers name none themselves.
    let subnet_name = match api {
        Api::OpenAi | Api::Anthropic => subnet_of(&state.cfg, &model).map(|(s, _)| s.name),
        Api::Decisions => None,
    };
    // A Claude chat call to a subnet is sent as Anthropic messages and its reply turned back
    // into chat completions; `Some(true)` when it asks for thinking off.
    let mut translated: Option<bool> = None;
    let (url, key, key_header): (String, String, &str) = match api {
        _ if subnet_name.is_some() => {
            let (subnet, leaf) = subnet_of(&state.cfg, &model).expect("checked by the guard");
            let as_messages = matches!(api, Api::OpenAi)
                && path_tail == "chat/completions"
                && leaf.starts_with("claude-");
            // The tail is joined to the provider's base and sent with the relay's key, so
            // it is one of the endpoints the relay meters and nothing else on that host.
            if !matches!(
                (api, path_tail),
                (Api::OpenAi, "chat/completions" | "responses")
                    | (Api::Anthropic, "v1/messages" | "v1/messages/count_tokens")
            ) {
                return (StatusCode::BAD_REQUEST, "bad path").into_response();
            }
            // The provider gets its own bare id, and not who is asking: `user` and `metadata`
            // identify the caller to a third party and are dropped.
            if let Some(v) = req_json.as_mut().filter(|_| as_messages) {
                let (messages, thinking_off) = crate::anthropic_chat::request(v, &leaf);
                translated = Some(thinking_off);
                body = Bytes::from(messages.to_string());
            } else if let Some(v) = req_json.as_mut() {
                v["model"] = json!(leaf);
                if let Some(o) = v.as_object_mut() {
                    o.remove("user");
                    o.remove("metadata");
                }
                if matches!(api, Api::OpenAi) {
                    normalize_openai_reasoning_body(&leaf, v);
                    if path_tail == "chat/completions" {
                        plain_chat_body(v);
                        if is_stream {
                            v["stream_options"] = json!({ "include_usage": true });
                        }
                    }
                }
                body = Bytes::from(v.to_string());
            }
            let base = subnet.base.trim_end_matches('/');
            match api {
                _ if translated.is_some() => (
                    format!("{base}/v1/messages"),
                    subnet.key.clone(),
                    "x-api-key",
                ),
                Api::OpenAi => (
                    format!("{base}/v1/{path_tail}"),
                    subnet.key.clone(),
                    "authorization",
                ),
                _ => (
                    format!("{base}/{path_tail}"),
                    subnet.key.clone(),
                    "x-api-key",
                ),
            }
        }
        Api::OpenAi => {
            let direct = openai_goes_direct(&state.cfg, &model);
            let base = if direct {
                state
                    .cfg
                    .openai_direct_base
                    .trim_end_matches('/')
                    .to_owned()
            } else {
                state.cfg.openai_base.trim_end_matches('/').to_owned()
            };
            if direct {
                // OpenAI wants the bare id; OpenRouter wanted `openai/<id>`.
                let leaf = model_leaf(&model).to_owned();
                if leaf != model {
                    model = leaf;
                    if let Some(v) = req_json.as_mut() {
                        v["model"] = json!(model);
                    }
                }
            }
            let key = if direct {
                state.cfg.openai_key.clone()
            } else if base.contains("openrouter") {
                state.cfg.openrouter_key.clone()
            } else {
                state
                    .cfg
                    .openai_key
                    .clone()
                    .or(state.cfg.openrouter_key.clone())
            };
            let Some(key) = key else {
                return (
                    StatusCode::BAD_GATEWAY,
                    "relay has no OpenAI-compatible provider key",
                )
                    .into_response();
            };
            if let Some(v) = req_json.as_mut() {
                normalize_openai_reasoning_body(&model, v);
                if is_stream && path_tail.ends_with("chat/completions") {
                    v["stream_options"] = json!({ "include_usage": true });
                    if base.contains("openrouter") {
                        v["usage"] = json!({ "include": true });
                    }
                } else if base.contains("openrouter") {
                    v["usage"] = json!({ "include": true });
                }
                body = Bytes::from(v.to_string());
            }
            (format!("{base}/{path_tail}"), key, "authorization")
        }
        Api::Anthropic => {
            let base = state.cfg.anthropic_base.trim_end_matches('/').to_owned();
            if base.contains("openrouter") {
                let Some(key) = state.cfg.openrouter_key.clone() else {
                    return (StatusCode::BAD_GATEWAY, "relay has no OpenRouter key")
                        .into_response();
                };
                if !model.contains('/') && !model.is_empty() {
                    model = format!("anthropic/{model}");
                    if let Some(v) = req_json.as_mut() {
                        v["model"] = json!(model);
                        body = Bytes::from(v.to_string());
                    }
                }
                (format!("{base}/{path_tail}"), key, "authorization")
            } else {
                let Some(key) = state.cfg.anthropic_key.clone() else {
                    return (StatusCode::BAD_GATEWAY, "relay has no Anthropic key").into_response();
                };
                (format!("{base}/{path_tail}"), key, "x-api-key")
            }
        }
        Api::Decisions => {
            let Some(key) = state.cfg.openrouter_key.clone() else {
                return (
                    StatusCode::BAD_GATEWAY,
                    "relay has no OpenRouter key (decision models are served by OpenRouter)",
                )
                    .into_response();
            };
            let root = openrouter_root(&state.cfg.openai_base);
            (format!("{root}/alpha/decisions"), key, "authorization")
        }
    };

    let http = if subnet_name.is_some() {
        subnet_http()
    } else {
        &state.http
    };
    let mut req = http.post(&url).body(body);
    for h in PASS_HEADERS {
        // A subnet provider is not told which app is calling.
        if subnet_name.is_some() && matches!(*h, "x-title" | "http-referer") {
            continue;
        }
        // A translated call is the relay's own messages request, in the version it writes.
        if translated.is_some() && h.starts_with("anthropic-") {
            continue;
        }
        if let Some(v) = headers.get(*h) {
            req = req.header(*h, v);
        }
    }
    req = if key_header == "authorization" {
        req.bearer_auth(&key)
    } else {
        req.header("x-api-key", key)
    };
    if translated.is_some()
        || (matches!(api, Api::Anthropic) && headers.get("anthropic-version").is_none())
    {
        req = req.header("anthropic-version", "2023-06-01");
    }
    if headers.get("content-type").is_none() {
        req = req.header("content-type", "application/json");
    }

    let t0 = Instant::now();
    let upstream = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            crate::metrics::model_request(subnet_name.unwrap_or(&url), None, t0.elapsed());
            return (StatusCode::BAD_GATEWAY, format!("upstream: {e}")).into_response();
        }
    };
    let headers_ms = t0.elapsed().as_millis() as i64;
    let status = upstream.status();
    crate::metrics::model_request(
        subnet_name.unwrap_or(&url),
        Some(status.as_u16()),
        t0.elapsed(),
    );
    // An upstream 402 is the relay's provider account running out of credit, not the Arbos
    // user's. Reserve 402 for `credits::refused_response`, whose codes arm the user's budget
    // block in agentd; this is a transient provider failure instead. Keep the 402 in the
    // provider metrics above: it is exactly what the provider-credit alert watches for.
    if status == reqwest::StatusCode::PAYMENT_REQUIRED {
        return crate::signin::api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "provider_unavailable",
            "The model provider is unavailable right now; try again shortly.",
        );
    }
    let upstream_marks = upstream_marks(upstream.headers());
    let mut resp_headers = HeaderMap::new();
    for (k, v) in upstream.headers() {
        let name = k.as_str();
        if name == "content-type"
            || name == "cache-control"
            || name.starts_with("x-ratelimit")
            || name == "openai-processing-ms"
        {
            resp_headers.insert(HeaderName::from_bytes(name.as_bytes()).unwrap(), v.clone());
        }
    }
    resp_headers.insert("x-arbos-proxied", HeaderValue::from_static("1"));
    if let Ok(v) = HeaderValue::from_str(&req_id) {
        resp_headers.insert("x-arbos-req-id", v);
    }

    // `x-arbos-purpose: <feature>` (agentd's memory tree sends `memory-tree`): the usage row's
    // `api` becomes `<api>:<feature>`. The ledger reference also carries the model, optional
    // purpose and request id, so a debit can be traced back to this usage row.
    let purpose: Option<String> = headers
        .get("x-arbos-purpose")
        .and_then(|v| v.to_str().ok())
        .map(|p| {
            p.chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .take(32)
                .collect::<String>()
                .to_ascii_lowercase()
        })
        .filter(|p| !p.is_empty());
    let base_api = match api {
        Api::OpenAi => "openai",
        Api::Anthropic => "anthropic",
        Api::Decisions => "decisions",
    };
    let api_name: String = match &purpose {
        Some(p) => format!("{base_api}:{p}"),
        None => base_api.to_owned(),
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(64);
    let prefix_sha = shape.prefix_sha;
    let db = state.db.clone();
    let pid = project_id.clone();
    let meter_state = state.clone();
    let payer = principal.clone();
    // The meter reads what the provider sent; the caller is sent what `reply` makes of it.
    let mut reply = translated
        .and_then(|off| crate::anthropic_chat::Reply::new(is_stream, status.as_u16(), off));
    let whole = matches!(reply, Some(crate::anthropic_chat::Reply::Whole(_)));
    let api = if translated.is_some() {
        Api::Anthropic
    } else {
        api
    };
    tokio::spawn(async move {
        let mut meter = Meter {
            model: model.clone(),
            ..Default::default()
        };
        let mut ttfb: Option<i64> = None;
        let mut generation: (Option<String>, Option<String>) =
            (None, subnet_name.map(str::to_owned));
        let mut stream = upstream.bytes_stream();
        let mut carry = String::new();
        let mut interrupted = false;
        loop {
            let chunk = tokio::select! {
                _ = tx.closed() => { interrupted = true; break; }
                chunk = stream.next() => chunk,
            };
            let Some(chunk) = chunk else {
                break;
            };
            match chunk {
                Ok(b) => {
                    if ttfb.is_none() {
                        ttfb = Some(t0.elapsed().as_millis() as i64);
                    }
                    carry.push_str(&String::from_utf8_lossy(&b));
                    if let Some(idx) = carry.rfind('\n').filter(|_| is_stream) {
                        let (done, rest) = carry.split_at(idx + 1);
                        meter.scan(api, done);
                        if generation.0.is_none() || generation.1.is_none() {
                            let (id, provider) = generation_marks(done);
                            generation.0 = generation.0.take().or(id);
                            generation.1 = generation.1.take().or(provider);
                        }
                        carry = rest.to_owned();
                    }
                    let b = match reply.as_mut().map(|r| r.feed(&b)) {
                        None => Ok(b),
                        Some(Ok(out)) if out.is_empty() => continue,
                        Some(out) => out.map(Bytes::from).map_err(std::io::Error::other),
                    };
                    let failed = b.is_err();
                    if tx.send(b).await.is_err() || failed {
                        interrupted = true;
                        break;
                    }
                }
                Err(e) => {
                    interrupted = true;
                    let _ = tx.send(Err(std::io::Error::other(e))).await;
                    break;
                }
            }
        }
        // What a translated reply still owes the caller: the whole completion, or the end of a
        // stream the provider cut short.
        if let Some(end) = reply.as_mut().filter(|_| !interrupted).map(|r| r.finish()) {
            interrupted |= end.is_err();
            if end.as_ref().map_or(true, |out| !out.is_empty()) {
                let end = end.map(Bytes::from).map_err(std::io::Error::other);
                interrupted |= tx.send(end).await.is_err();
            }
        }
        if !carry.is_empty() {
            meter.scan(api, &carry);
            if generation.0.is_none() || generation.1.is_none() {
                let (id, provider) = generation_marks(&carry);
                generation.0 = generation.0.take().or(id);
                generation.1 = generation.1.take().or(provider);
            }
        }
        // A subnet's reported cost is a third party's word for what the user pays. Zero for
        // tokens served is taken as not reported and charged the list price; a cost over 20×
        // the list price of the same tokens (and over a cent) is charged that much and no more.
        // Either way the row is `estimated` and `actual_usd` keeps what the provider said.
        let reported = meter.cost;
        let mut capped = false;
        if let Some((subnet, reported)) = subnet_name.zip(reported) {
            meter.cost = None;
            let estimate = meter.usd();
            let cap = (20.0 * estimate).max(0.01);
            let tokens = meter.input + meter.output + meter.cache_read + meter.cache_write;
            capped = reported > cap;
            if capped {
                tracing::warn!(
                    req_id,
                    subnet,
                    reported,
                    estimate,
                    "subnet cost out of bounds, charging 20× the estimate"
                );
                meter.cost = Some(cap);
            } else if reported > 0.0 || tokens == 0 {
                meter.cost = Some(reported);
            }
        }
        // The other half of the record: who answered, how fast, and what the upstream counted.
        // `cache_read` against the `prefix_sha` on the matching `model call in` line is what
        // says whether a shared prompt head was actually served from cache.
        tracing::info!(
            req_id,
            status = status.as_u16(),
            headers_ms,
            ttfb_ms = ttfb,
            total_ms = t0.elapsed().as_millis() as i64,
            prefix_sha = prefix_sha.as_deref().unwrap_or(""),
            backend = upstream_marks.backend,
            cache = upstream_marks.cache,
            upstream_id = upstream_marks.upstream_id,
            generation_id = generation.0.as_deref().unwrap_or(""),
            provider = generation.1.as_deref().unwrap_or(""),
            input = meter.input,
            output = meter.output,
            cache_read = meter.cache_read,
            cache_write = meter.cache_write,
            "model call done"
        );
        // Record every upstream response, including failures without usage. A missing charge
        // remains unknown; omitting the row would hide it from coverage counts.
        let cost_source = if capped {
            "estimated"
        } else if meter.cost.is_some() {
            "reported"
        } else if meter.usage_seen {
            "estimated"
        } else {
            "unknown"
        };
        let metering_status = if interrupted || !status.is_success() {
            "partial"
        } else if !meter.usage_seen {
            "unknown"
        } else if meter.finished {
            "complete"
        } else {
            "partial"
        };
        let record = crate::usage::UsageRecord {
            project_id: &pid,
            api: &api_name,
            model: &meter.model,
            tokens: [
                meter.input,
                meter.output,
                meter.cache_read,
                meter.cache_write,
            ],
            usd: meter.usd(),
            latency_ms: t0.elapsed().as_millis() as i64,
            ttfb_ms: ttfb,
            context,
            request_id: Some(&req_id),
            actual_usd: reported,
            upstream_id: generation
                .0
                .as_deref()
                .or(Some(upstream_marks.upstream_id.as_str()).filter(|s| !s.is_empty())),
            provider: generation.1.as_deref(),
            cost_source: Some(cost_source),
            metering_status: Some(metering_status),
        };
        let tokens = record.tokens;
        let recorded = db.record_model_usage(record);
        let counted = matches!(recorded, Ok(true));
        match recorded {
            // Observing a failed response must preserve the existing charging policy: only
            // successful responses are debited, even when an error contains usage metadata.
            Ok(true) if status.is_success() => {
                let reference = match &purpose {
                    Some(p) => format!("{}|{p}|{req_id}", meter.model),
                    None => format!("{}|{req_id}", meter.model),
                };
                crate::credits::charge_call(
                    &meter_state,
                    &payer,
                    &pid,
                    meter.usd(),
                    "inference",
                    Some(&reference),
                );
            }
            Ok(_) => {}
            Err(e) => tracing::error!(req_id, error = %e, "model usage not recorded"),
        }
        // Last, after the charge: counting a call must never be what leaves it uncharged.
        if counted {
            let agent = match &payer {
                Principal::Box { user_id } => Some(user_id.as_str()),
                _ => None,
            };
            let charged = if status.is_success() {
                meter.usd()
            } else {
                0.0
            };
            crate::metrics::model_usage(agent, tokens, charged);
        }
    });
    // A translated whole reply is one piece, made when the provider's ends: waited for here, so
    // one that could not be made is an error status and not a 200 whose body breaks.
    if whole {
        let message = match rx.recv().await {
            Some(Ok(completion)) => {
                let status = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::OK);
                return (status, resp_headers, completion).into_response();
            }
            Some(Err(e)) => e.to_string(),
            None => "the model provider's reply ended early".to_owned(),
        };
        resp_headers.insert("content-type", HeaderValue::from_static("application/json"));
        let error =
            json!({ "error": { "message": message, "type": "upstream_error", "code": 502 } });
        return (StatusCode::BAD_GATEWAY, resp_headers, error.to_string()).into_response();
    }
    let body = Body::from_stream(tokio_stream_wrap(rx));
    (
        StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY),
        resp_headers,
        body,
    )
        .into_response()
}

fn tokio_stream_wrap(
    rx: tokio::sync::mpsc::Receiver<Result<Bytes, std::io::Error>>,
) -> impl futures::Stream<Item = Result<Bytes, std::io::Error>> {
    futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    })
}

/// `POST /proxy/v1/chat/completions`, `/proxy/v1/responses`, `/proxy/v1/embeddings`, … (OpenAI-compatible).
pub async fn openai(
    State(state): State<AppState>,
    principal: Principal,
    Path(tail): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let project_override = headers
        .get("x-arbos-project")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    forward(
        state,
        principal,
        headers,
        Api::OpenAi,
        &tail,
        body,
        project_override,
    )
    .await
}

/// `POST /proxy/anthropic/v1/messages` (Anthropic-compatible; Claude Code's `ANTHROPIC_BASE_URL` lands here).
pub async fn anthropic(
    State(state): State<AppState>,
    principal: Principal,
    Path(tail): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let project_override = headers
        .get("x-arbos-project")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    forward(
        state,
        principal,
        headers,
        Api::Anthropic,
        &tail,
        body,
        project_override,
    )
    .await
}

/// Decisions answered recently, by the sha-256 of the request body. The respond judge sends
/// the same `state` + `questions` from every box in a people room for one message; the first
/// answer is served to the rest, so the agents' verdicts agree (the model is not bit-for-bit
/// deterministic: ±0.05 between identical calls was measured on 2026-10-27) and the room pays
/// once. Bounded by size and age.
#[derive(Default)]
pub struct DecisionsCache {
    entries: HashMap<String, (Instant, Bytes)>,
    order: std::collections::VecDeque<String>,
}

/// How long one answer is reused.
const DECISIONS_CACHE_TTL: Duration = Duration::from_secs(15 * 60);
const DECISIONS_CACHE_MAX: usize = 4096;

impl DecisionsCache {
    pub fn get(&mut self, key: &str) -> Option<Bytes> {
        let (at, body) = self.entries.get(key)?;
        if at.elapsed() > DECISIONS_CACHE_TTL {
            self.entries.remove(key);
            return None;
        }
        Some(body.clone())
    }

    pub fn put(&mut self, key: String, body: Bytes) {
        if self
            .entries
            .insert(key.clone(), (Instant::now(), body))
            .is_none()
        {
            self.order.push_back(key);
        }
        while self.order.len() > DECISIONS_CACHE_MAX {
            if let Some(old) = self.order.pop_front() {
                self.entries.remove(&old);
            }
        }
    }
}

fn decisions_cache_key(body: &[u8]) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(body))
}

/// `POST /proxy/decisions` → OpenRouter `POST /api/alpha/decisions` (TypeSafe Jev and other
/// decision models). Same box-token auth, spend cap, credits and usage metering as chat calls;
/// `usage.cost` from the upstream is the charged amount. An identical request answered in the
/// last 15 minutes is served from the relay's cache (`x-arbos-decision-cache: hit`), unmetered.
pub async fn decisions(
    State(state): State<AppState>,
    principal: Principal,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let project_override = headers
        .get("x-arbos-project")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let key = decisions_cache_key(&body);
    let served = |cached: Bytes| {
        let mut h = HeaderMap::new();
        h.insert("content-type", HeaderValue::from_static("application/json"));
        h.insert("x-arbos-proxied", HeaderValue::from_static("1"));
        h.insert("x-arbos-decision-cache", HeaderValue::from_static("hit"));
        (StatusCode::OK, h, Body::from(cached)).into_response()
    };
    let lookup = |state: &AppState| {
        state
            .decisions_cache
            .lock()
            .ok()
            .and_then(|mut c| c.get(&key))
    };
    if let Some(cached) = lookup(&state) {
        return served(cached);
    }
    // Single flight: identical requests arriving together wait for the first answer.
    let gate = state
        .decisions_inflight
        .lock()
        .await
        .entry(key.clone())
        .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())))
        .clone();
    let _permit = gate.lock().await;
    if let Some(cached) = lookup(&state) {
        state.decisions_inflight.lock().await.remove(&key);
        return served(cached);
    }
    let resp = forward_decisions(&state, principal, headers, body, project_override, &key).await;
    state.decisions_inflight.lock().await.remove(&key);
    resp
}

async fn forward_decisions(
    state: &AppState,
    principal: Principal,
    headers: HeaderMap,
    body: Bytes,
    project_override: Option<String>,
    key: &str,
) -> Response {
    let resp = forward(
        state.clone(),
        principal,
        headers,
        Api::Decisions,
        "alpha/decisions",
        body,
        project_override,
    )
    .await;
    if resp.status() != StatusCode::OK {
        return resp;
    }
    // Small JSON: read it whole so it can be remembered and still returned.
    let (parts, body) = resp.into_parts();
    let bytes = match axum::body::to_bytes(body, 4 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => return (StatusCode::BAD_GATEWAY, format!("upstream body: {e}")).into_response(),
    };
    if serde_json::from_slice::<Value>(&bytes)
        .ok()
        .is_some_and(|v| v.get("answers").is_some())
    {
        if let Ok(mut c) = state.decisions_cache.lock() {
            c.put(key.to_owned(), bytes.clone());
        }
    }
    let mut h = parts.headers;
    h.insert("x-arbos-decision-cache", HeaderValue::from_static("miss"));
    (parts.status, h, Body::from(bytes)).into_response()
}

// ---------------------------------------------------------------------------
// Audio (F11): speech-to-text and text-to-speech passthrough with metering.
// Kept apart from `forward` because the request bodies are multipart / the
// responses are binary, and the upstream is api.openai.com even when models
// go through OpenRouter.
// ---------------------------------------------------------------------------

/// USD per minute of audio for the transcription models.
fn stt_price_per_minute(model: &str) -> f64 {
    let m = model.to_ascii_lowercase();
    if m.contains("mini") {
        0.003
    } else {
        0.006
    }
}

/// USD per million input characters for the speech models.
fn tts_price_per_million_chars(model: &str) -> f64 {
    let m = model.to_ascii_lowercase();
    if m.contains("hd") {
        30.0
    } else if m.contains("mini") {
        12.0
    } else {
        15.0
    }
}

/// Duration of a RIFF/WAVE blob (anywhere in `bytes`, so a multipart body works) in seconds.
fn wav_duration_secs(bytes: &[u8]) -> Option<f64> {
    let riff = bytes.windows(4).position(|w| w == b"RIFF")?;
    let mut pos = riff + 12;
    let mut byte_rate: Option<u32> = None;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().ok()?) as usize;
        if id == b"fmt " && pos + 16 <= bytes.len() {
            byte_rate = Some(u32::from_le_bytes(
                bytes[pos + 16..pos + 20].try_into().ok()?,
            ));
        }
        if id == b"data" {
            let rate = byte_rate?;
            if rate == 0 {
                return None;
            }
            let data_len = size.min(bytes.len().saturating_sub(pos + 8));
            return Some(data_len as f64 / rate as f64);
        }
        pos += 8 + size + (size & 1);
    }
    None
}

/// Value of a text field of a multipart body (`name="model"`), no multipart crate needed.
fn multipart_field(body: &[u8], name: &str) -> Option<String> {
    let needle = format!("name=\"{name}\"");
    let at = body
        .windows(needle.len())
        .position(|w| w == needle.as_bytes())?;
    let rest = &body[at + needle.len()..];
    let blank = rest.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    let value = &rest[blank..];
    let end = value
        .windows(2)
        .position(|w| w == b"\r\n")
        .unwrap_or(value.len());
    Some(String::from_utf8_lossy(&value[..end]).trim().to_owned())
}

/// 16 kHz mono 16-bit PCM WAV of a sine tone.
pub fn sine_wav(seconds: f64, hz: f64) -> Vec<u8> {
    const RATE: u32 = 16_000;
    let n = (seconds * RATE as f64) as usize;
    let data_len = (n * 2) as u32;
    let mut out = Vec::with_capacity(44 + n * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&(RATE * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for i in 0..n {
        let t = i as f64 / RATE as f64;
        // Short fade in/out so the mock does not click.
        let env = (t * 20.0).min(1.0).min((seconds - t) * 20.0).max(0.0);
        let s = (2.0 * std::f64::consts::PI * hz * t).sin() * 0.4 * env;
        out.extend_from_slice(&((s * i16::MAX as f64) as i16).to_le_bytes());
    }
    out
}

fn audio_project(state: &AppState, principal: &Principal, headers: &HeaderMap) -> String {
    project_of(state, principal, headers)
        .or_else(|| {
            headers
                .get("x-arbos-project")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "relay-admin".to_owned())
}

/// `Some(response)` when the account behind this project may not spend.
fn audio_spend_cap(state: &AppState, principal: &Principal, project_id: &str) -> Option<Response> {
    if let Err(r) = crate::credits::check_call(state, principal, project_id) {
        return Some(crate::credits::refused_response(&r));
    }
    None
}

fn audio_key(state: &AppState) -> Option<String> {
    state.cfg.openai_key.clone()
}

/// Mock transcription body (`ARBOS_VOICE_MOCK=1`). Keeps `duration` on the wire; clients read `text`.
pub(crate) fn transcription_mock_json(secs: f64) -> Value {
    let text = format!(
        "[mock transcript] {:.1} s of audio received by the relay.",
        secs
    );
    json!({ "text": text, "duration": secs })
}

/// `POST /proxy/v1/audio/transcriptions`: multipart (`file`, `model`, …) → `{ "text": … }`.
/// Metered by audio minutes; `ARBOS_VOICE_MOCK=1` answers without an upstream.
pub async fn audio_transcriptions(
    State(state): State<AppState>,
    principal: Principal,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let project_id = audio_project(&state, &principal, &headers);
    if let Some(r) = audio_spend_cap(&state, &principal, &project_id) {
        return r;
    }
    let model = multipart_field(&body, "model").unwrap_or_else(|| "whisper-1".to_owned());
    let secs = wav_duration_secs(&body).unwrap_or(0.0);
    let usd = secs / 60.0 * stt_price_per_minute(&model);
    let t0 = Instant::now();

    if state.cfg.voice_mock {
        let _ = state.db.record_usage(
            &project_id,
            "openai-audio",
            &format!("{model} (mock)"),
            0,
            0,
            0,
            0,
            0.0,
            0,
            None,
        );
        return (
            StatusCode::OK,
            [
                ("content-type", "application/json"),
                ("x-arbos-voice-mock", "1"),
            ],
            transcription_mock_json(secs).to_string(),
        )
            .into_response();
    }

    let Some(key) = audio_key(&state) else {
        return (
            StatusCode::BAD_GATEWAY,
            "relay has no OpenAI key (OPENAI_API_KEY); set ARBOS_VOICE_MOCK=1 for a mock",
        )
            .into_response();
    };
    let Some(content_type) = headers.get("content-type").cloned() else {
        return (StatusCode::BAD_REQUEST, "multipart/form-data body required").into_response();
    };
    let url = format!(
        "{}/audio/transcriptions",
        state.cfg.openai_audio_base.trim_end_matches('/')
    );
    let upstream = state
        .http
        .post(url)
        .bearer_auth(key)
        .header("content-type", content_type)
        .body(body)
        .send()
        .await;
    let upstream = match upstream {
        Ok(r) => r,
        Err(e) => return (StatusCode::BAD_GATEWAY, format!("upstream: {e}")).into_response(),
    };
    let status =
        StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let bytes = upstream.bytes().await.unwrap_or_default();
    if status.is_success() {
        let _ = state.db.record_usage(
            &project_id,
            "openai-audio",
            &model,
            0,
            0,
            0,
            0,
            usd,
            t0.elapsed().as_millis() as i64,
            None,
        );
    }
    if status.is_success() {
        crate::credits::charge_call(
            &state,
            &principal,
            &project_id,
            usd,
            "inference",
            Some(&model),
        );
    }
    (
        status,
        [
            ("content-type", "application/json"),
            ("x-arbos-proxied", "1"),
        ],
        bytes,
    )
        .into_response()
}

/// `POST /proxy/v1/audio/speech`: `{ model, input, voice, response_format }` → audio bytes.
/// Metered by input characters; `ARBOS_VOICE_MOCK=1` returns a 1 s sine WAV. Refused with
/// 403 `feature_off` while `features.voice_mode` is off — the one place every client's TTS
/// spend goes through, so an app that still shows the switch cannot spend either.
pub async fn audio_speech(
    State(state): State<AppState>,
    principal: Principal,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !crate::features::voice_mode() {
        return speech_feature_off();
    }
    let project_id = audio_project(&state, &principal, &headers);
    if let Some(r) = audio_spend_cap(&state, &principal, &project_id) {
        return r;
    }
    let req: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return (StatusCode::BAD_REQUEST, format!("bad JSON: {e}")).into_response(),
    };
    let model = req
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("tts-1")
        .to_owned();
    let chars = req
        .get("input")
        .and_then(Value::as_str)
        .map(|s| s.chars().count())
        .unwrap_or(0);
    if chars == 0 {
        return (StatusCode::BAD_REQUEST, "`input` is required").into_response();
    }
    if chars > 4096 {
        return (
            StatusCode::BAD_REQUEST,
            "`input` is longer than 4096 characters",
        )
            .into_response();
    }
    let usd = chars as f64 / 1_000_000.0 * tts_price_per_million_chars(&model);
    let format = req
        .get("response_format")
        .and_then(Value::as_str)
        .unwrap_or("mp3")
        .to_owned();
    let t0 = Instant::now();

    if state.cfg.voice_mock {
        let _ = state.db.record_usage(
            &project_id,
            "openai-audio",
            &format!("{model} (mock)"),
            chars as i64,
            0,
            0,
            0,
            0.0,
            0,
            None,
        );
        return (
            StatusCode::OK,
            [("content-type", "audio/wav"), ("x-arbos-voice-mock", "1")],
            sine_wav(1.0, 440.0),
        )
            .into_response();
    }

    let Some(key) = audio_key(&state) else {
        return (
            StatusCode::BAD_GATEWAY,
            "relay has no OpenAI key (OPENAI_API_KEY); set ARBOS_VOICE_MOCK=1 for a mock",
        )
            .into_response();
    };
    let url = format!(
        "{}/audio/speech",
        state.cfg.openai_audio_base.trim_end_matches('/')
    );
    let upstream = state
        .http
        .post(url)
        .bearer_auth(key)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await;
    let upstream = match upstream {
        Ok(r) => r,
        Err(e) => return (StatusCode::BAD_GATEWAY, format!("upstream: {e}")).into_response(),
    };
    let status =
        StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let content_type = upstream
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .unwrap_or_else(|| match format.as_str() {
            "wav" => "audio/wav".to_owned(),
            "opus" => "audio/ogg".to_owned(),
            "aac" => "audio/aac".to_owned(),
            "flac" => "audio/flac".to_owned(),
            "pcm" => "audio/pcm".to_owned(),
            _ => "audio/mpeg".to_owned(),
        });
    let bytes = upstream.bytes().await.unwrap_or_default();
    // gpt-4o-mini-tts streams its WAV with placeholder RIFF/data sizes (0xFFFFFFFF); the
    // whole body is here now, so hand every client a header that strict decoders accept.
    let bytes = if status.is_success() {
        finish_wav_body(bytes.to_vec())
    } else {
        bytes.to_vec()
    };
    if status.is_success() {
        let _ = state.db.record_usage(
            &project_id,
            "openai-audio",
            &model,
            chars as i64,
            0,
            0,
            0,
            usd,
            t0.elapsed().as_millis() as i64,
            None,
        );
    }
    if status.is_success() {
        crate::credits::charge_call(
            &state,
            &principal,
            &project_id,
            usd,
            "inference",
            Some(&model),
        );
    }
    let mut resp_headers = HeaderMap::new();
    if let Ok(v) = HeaderValue::from_str(&content_type) {
        resp_headers.insert("content-type", v);
    }
    resp_headers.insert("x-arbos-proxied", HeaderValue::from_static("1"));
    (status, resp_headers, bytes).into_response()
}

/// The answer to a TTS request while voice mode is switched off on the relay.
pub fn speech_feature_off() -> Response {
    (
        StatusCode::FORBIDDEN,
        [("content-type", "application/json")],
        json!({
            "error": "feature_off",
            "message": "Voice mode is off on this relay (features.voice_mode); spoken replies are not synthesised.",
        })
        .to_string(),
    )
        .into_response()
}

/// A buffered TTS body with real RIFF/`data` sizes: streamed WAV placeholders are rewritten,
/// every other format (mp3, opus, …) passes through unchanged.
pub fn finish_wav_body(mut bytes: Vec<u8>) -> Vec<u8> {
    arbos_core::wav::repair_sizes(&mut bytes);
    bytes
}

/// `GET /proxy/v1/models` passthrough (pi's model discovery).
pub async fn openai_models(State(state): State<AppState>, _principal: Principal) -> Response {
    let base = state.cfg.openai_base.trim_end_matches('/');
    let key = if base.contains("openrouter") {
        state.cfg.openrouter_key.clone()
    } else {
        state.cfg.openai_key.clone()
    };
    let Some(key) = key else {
        return (StatusCode::BAD_GATEWAY, "no key").into_response();
    };
    match state
        .http
        .get(format!("{base}/models"))
        .bearer_auth(key)
        .send()
        .await
    {
        Ok(r) => {
            let status =
                StatusCode::from_u16(r.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let mut b = r.bytes().await.unwrap_or_default();
            // No subnet key: the upstream's bytes go out untouched and unparsed.
            if status.is_success() && !state.cfg.subnets.is_empty() {
                let mut list = serde_json::from_slice::<Value>(&b).unwrap_or_default();
                if let Some(data) = list.get_mut("data").and_then(Value::as_array_mut) {
                    let subnets = state.cfg.subnets.iter();
                    let lists = subnets.map(subnet_models);
                    data.extend(futures::future::join_all(lists).await.into_iter().flatten());
                    b = Bytes::from(list.to_string());
                }
            }
            (status, [("content-type", "application/json")], b).into_response()
        }
        Err(e) => (StatusCode::BAD_GATEWAY, e.to_string()).into_response(),
    }
}

/// The client for every call to a subnet provider. It follows no redirect: reqwest keeps
/// `x-api-key` across one to another host, and a provider has no need to send the relay's key
/// anywhere. A 3xx goes back to the caller like any other status.
pub(crate) fn subnet_http() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .pool_idle_timeout(Duration::from_secs(300))
            .build()
            .expect("subnet http client")
    })
}

/// A subnet provider's chat models, each id prefixed with the provider's name so a pick routes
/// back to it ([`subnet_of`]). A provider that does not answer in time lists nothing: the
/// catalog is the main upstream's and must not wait on, or fail with, a subnet. The list is
/// kept for 5 minutes, a failure for 30 seconds, so a slow provider is not asked on every call.
/// The list is a third party's: bounded in bytes and entries, and only the fields the pickers
/// read are passed on.
async fn subnet_models(subnet: &crate::state::Subnet) -> Vec<Value> {
    if let Some((until, models)) = &*subnet.models.lock().unwrap() {
        if Instant::now() < *until {
            return models.clone();
        }
    }
    let url = format!("{}/v1/models", subnet.base.trim_end_matches('/'));
    let list = async {
        let r = subnet_http().get(url).bearer_auth(&subnet.key);
        let r = r.send().await.ok()?;
        let mut r = r.error_for_status().ok()?;
        let mut body = Vec::new();
        while let Some(chunk) = r.chunk().await.ok()? {
            if body.len() + chunk.len() > 2 << 20 {
                return None;
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice::<Value>(&body).ok()
    };
    let Ok(Some(list)) = tokio::time::timeout(Duration::from_secs(5), list).await else {
        tracing::warn!(subnet = subnet.name, "subnet model list unavailable");
        *subnet.models.lock().unwrap() =
            Some((Instant::now() + Duration::from_secs(30), Vec::new()));
        return Vec::new();
    };
    let mut seen = std::collections::HashSet::new();
    let models = list.get("data").and_then(Value::as_array);
    let models: Vec<Value> = models
        .into_iter()
        .flatten()
        .take(500)
        // The agents speak chat completions. A provider that names what each model speaks
        // (SayGM's `api_shapes`: its Claude models are messages-only) lists only those that do.
        .filter(|m| {
            m.get("api_shapes")
                .and_then(Value::as_array)
                .is_none_or(|shapes| shapes.iter().any(|s| s == "chat.completions"))
        })
        .filter_map(|m| {
            let id = m.get("id")?.as_str()?;
            let ok = (1..=128).contains(&id.len())
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b));
            if !ok || !seen.insert(id) {
                return None;
            }
            let mut out = json!({ "id": format!("{}/{id}", subnet.name) });
            for field in ["name", "context_length", "pricing", "api_shapes"] {
                let right_type = |v: &&Value| match field {
                    "name" => v.as_str().is_some_and(|s| s.len() <= 200),
                    "context_length" => v.is_number(),
                    "pricing" => v.is_object(),
                    _ => v.is_array(),
                };
                if let Some(v) = m.get(field).filter(right_type) {
                    out[field] = v.clone();
                }
            }
            Some(out)
        })
        .collect();
    *subnet.models.lock().unwrap() =
        Some((Instant::now() + Duration::from_secs(300), models.clone()));
    models
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_models_go_direct_when_a_key_exists() {
        use crate::state::test_support::test_state;
        use crate::state::{AuthMode, OpenAiRoute};
        let mut cfg = (*test_state(AuthMode::Github).cfg).clone();
        assert!(is_openai_model("openai/gpt-6-luna"));
        assert!(is_openai_model("gpt-5-mini"));
        assert!(is_openai_model("o3-mini"));
        assert!(!is_openai_model("anthropic/claude-haiku-5.5"));
        assert!(!is_openai_model("google/gemini-4-argon"));
        // No OpenAI key: everything stays on the configured (OpenRouter) base.
        cfg.openai_key = None;
        cfg.openai_route = OpenAiRoute::Auto;
        assert!(!openai_goes_direct(&cfg, "openai/gpt-6-luna"));
        // Key present, auto: OpenAI models go first-party; other vendors do not.
        cfg.openai_key = Some("sk-test".into());
        assert!(openai_goes_direct(&cfg, "openai/gpt-6-luna"));
        assert!(openai_goes_direct(&cfg, "gpt-5-mini"));
        assert!(!openai_goes_direct(&cfg, "anthropic/claude-haiku-5.5"));
        // Explicit OpenRouter keeps the old path even with a key.
        cfg.openai_route = OpenAiRoute::OpenRouter;
        assert!(!openai_goes_direct(&cfg, "openai/gpt-6-luna"));
        cfg.openai_route = OpenAiRoute::Direct;
        assert!(openai_goes_direct(&cfg, "openai/gpt-6-luna"));
        assert_eq!(model_leaf("openai/gpt-6-luna"), "gpt-6-luna");
    }

    /// The streamed header OpenAI returns for `gpt-4o-mini-tts` + `response_format: wav`
    /// (both sizes `0xFFFFFFFF`) leaves the proxy with real sizes; mp3 bytes pass untouched.
    #[test]
    fn speech_wav_body_gets_real_sizes() {
        let mut streamed = sine_wav(0.5, 440.0);
        streamed[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        streamed[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(arbos_core::wav::needs_repair(&streamed));
        let fixed = finish_wav_body(streamed.clone());
        assert_eq!(fixed.len(), streamed.len());
        assert!(!arbos_core::wav::needs_repair(&fixed));
        assert_eq!(fixed, sine_wav(0.5, 440.0));

        let mp3 = b"ID3\x04\x00\x00\x00\x00\x00\x00\xff\xfb\x90\x00".to_vec();
        assert_eq!(finish_wav_body(mp3.clone()), mp3);
    }

    /// The respond judge's request is the same from every box in a room: the first answer is
    /// served to the rest from the relay's cache, with no upstream call and no metering.
    #[tokio::test]
    async fn an_identical_decision_request_is_answered_from_the_cache() {
        use crate::state::test_support::test_state;
        use crate::state::AuthMode;
        let state = test_state(AuthMode::Github);
        let body = Bytes::from_static(
            br#"{"model":"typesafe/jev-1.14","state":{"message":{"text":"hi"}},"questions":{}}"#,
        );
        let answer = Bytes::from_static(br#"{"model":"typesafe/jev-1.14-test","answers":{"addressee":{"type":"choice","choice":"nobody"}}}"#);
        // A miss with no provider key is refused upstream-side, not invented.
        let miss = decisions(
            State(state.clone()),
            Principal::Admin,
            HeaderMap::new(),
            body.clone(),
        )
        .await;
        assert_eq!(miss.status(), StatusCode::BAD_GATEWAY);
        state
            .decisions_cache
            .lock()
            .unwrap()
            .put(decisions_cache_key(&body), answer.clone());
        let hit = decisions(
            State(state.clone()),
            Principal::Admin,
            HeaderMap::new(),
            body,
        )
        .await;
        assert_eq!(hit.status(), StatusCode::OK);
        assert_eq!(
            hit.headers()
                .get("x-arbos-decision-cache")
                .and_then(|v| v.to_str().ok()),
            Some("hit")
        );
        let got = axum::body::to_bytes(hit.into_body(), 1 << 20)
            .await
            .unwrap();
        assert_eq!(got, answer);
        // A different body is a different key.
        let other = decisions(
            State(state),
            Principal::Admin,
            HeaderMap::new(),
            Bytes::from_static(br#"{"model":"typesafe/jev-1.14","state":{"message":{"text":"bye"}},"questions":{}}"#),
        )
        .await;
        assert_eq!(other.status(), StatusCode::BAD_GATEWAY);
    }

    /// Three agents of one box judge the same message within milliseconds: the identical
    /// requests arrive together, before any answer is cached. Only the first goes upstream;
    /// the other two wait for it and get the same bytes (2026-10-28 06:30: without this, three
    /// upstream calls answered 0.85 / 0.82 / 0.77 and two agents each thought they had the best
    /// score).
    #[tokio::test]
    async fn concurrent_identical_decision_requests_make_one_upstream_call() {
        use crate::state::test_support::test_state;
        use crate::state::AuthMode;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc as StdArc;
        let calls = StdArc::new(AtomicUsize::new(0));
        let c2 = calls.clone();
        let app = axum::Router::new().route(
            "/openrouter/api/alpha/decisions",
            axum::routing::post(move || {
                let c2 = c2.clone();
                async move {
                    let n = c2.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    axum::Json(json!({ "model": "typesafe/jev-1.14-test", "answers": { "addressee": { "type": "choice", "choice": "nobody", "probabilities": { "nobody": 0.9 }, "confidence": 0.9 } }, "usage": { "input_tokens": 10, "output_tokens": 1, "cost": 0.00001, "call": n } }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut state = test_state(AuthMode::Github);
        let mut cfg = (*state.cfg).clone();
        cfg.openrouter_key = Some("sk-test".into());
        cfg.openai_base = format!("http://127.0.0.1:{port}/openrouter/api/v1");
        state.cfg = std::sync::Arc::new(cfg);
        let body = Bytes::from_static(
            br#"{"model":"typesafe/jev-1.14","state":{"message":{"text":"same"}},"questions":{}}"#,
        );
        let mut tasks = Vec::new();
        for _ in 0..3 {
            let st = state.clone();
            let b = body.clone();
            tasks.push(tokio::spawn(async move {
                let r = decisions(State(st), Principal::Admin, HeaderMap::new(), b).await;
                let status = r.status();
                let cache = r
                    .headers()
                    .get("x-arbos-decision-cache")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let bytes = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
                (status, cache, bytes)
            }));
        }
        let mut bodies = Vec::new();
        let mut hits = 0;
        for t in tasks {
            let (status, cache, bytes) = t.await.unwrap();
            assert_eq!(status, StatusCode::OK);
            if cache.as_deref() == Some("hit") {
                hits += 1;
            }
            bodies.push(bytes);
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "one upstream call for three identical requests"
        );
        assert_eq!(hits, 2);
        assert!(
            bodies.iter().all(|b| *b == bodies[0]),
            "every caller got the same answer"
        );
    }

    #[test]
    fn the_decisions_cache_is_bounded() {
        let mut c = DecisionsCache::default();
        for i in 0..(DECISIONS_CACHE_MAX + 10) {
            c.put(format!("k{i}"), Bytes::from_static(b"{}"));
        }
        assert_eq!(c.entries.len(), DECISIONS_CACHE_MAX);
        assert!(c.get("k0").is_none(), "the oldest entries went first");
        assert!(c.get(&format!("k{}", DECISIONS_CACHE_MAX + 9)).is_some());
    }

    /// Voice mode off → TTS is refused before any upstream call or metering (no spend).
    #[test]
    fn speech_is_refused_while_voice_mode_is_off() {
        let r = speech_feature_off();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            r.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
    }

    #[test]
    fn astra_is_openai_reasoning_and_needs_min_effort() {
        assert!(is_openai_reasoning_model("openai/gpt-6-astra"));
        assert!(openai_requires_min_effort("openai/gpt-6-astra"));
        assert!(openai_requires_min_effort("openai/gpt-6-astra-pro"));
        assert!(openai_requires_min_effort("openai/gpt-6.1-sol"));
        assert!(!openai_requires_min_effort("openai/gpt-6-luna"));
        assert!(!is_openai_reasoning_model("anthropic/claude-sonnet-5.5"));
    }

    #[test]
    fn normalize_strips_sampling_and_rewrites_max_tokens_for_astra() {
        let mut body = json!({
            "model": "openai/gpt-6-astra",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 1024,
            "temperature": 0.2,
            "top_p": 0.9,
            "reasoning_effort": "none",
        });
        normalize_openai_reasoning_body("openai/gpt-6-astra", &mut body);
        let obj = body.as_object().unwrap();
        assert!(obj.get("temperature").is_none());
        assert!(obj.get("top_p").is_none());
        assert!(obj.get("max_tokens").is_none());
        assert_eq!(obj.get("max_completion_tokens"), Some(&json!(1024)));
        assert_eq!(obj.get("reasoning_effort"), Some(&json!("low")));
    }

    #[test]
    fn normalize_bumps_nested_reasoning_effort() {
        let mut body = json!({
            "model": "openai/gpt-6-astra",
            "reasoning": { "effort": "minimal" },
            "max_completion_tokens": 512,
        });
        normalize_openai_reasoning_body("openai/gpt-6-astra", &mut body);
        assert_eq!(body["reasoning"]["effort"], json!("low"));
        assert_eq!(body["max_completion_tokens"], json!(512));
    }

    /// Every model call gets an id, and the caller is told it. Without that the box's turn log
    /// and the relay's own record of the same call cannot be joined, and a turn whose prompt
    /// missed the cache cannot be traced to the backend that answered it.
    #[tokio::test]
    async fn a_proxied_call_is_given_a_request_id_the_caller_can_see() {
        use crate::state::test_support::test_state;
        use crate::state::AuthMode;
        let app = axum::Router::new().route(
            "/openrouter/api/v1/v1/messages",
            axum::routing::post(|| async {
                (
                    [("x-openrouter-provider", "Amazon Bedrock")],
                    "data: {\"id\":\"gen-xyz\",\"provider\":\"Amazon Bedrock\"}\n\n",
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut state = test_state(AuthMode::Github);
        let mut cfg = (*state.cfg).clone();
        cfg.openrouter_key = Some("sk-test".into());
        cfg.anthropic_base = format!("http://127.0.0.1:{port}/openrouter/api/v1");
        state.cfg = std::sync::Arc::new(cfg);

        let r = anthropic(
            State(state),
            Principal::Admin,
            Path("v1/messages".to_owned()),
            HeaderMap::new(),
            Bytes::from_static(
                br#"{"model":"claude-opus-5.5","system":"head","messages":[{"role":"user","content":"hi"}]}"#,
            ),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK);
        let id = r
            .headers()
            .get("x-arbos-req-id")
            .and_then(|v| v.to_str().ok())
            .expect("the call is identified to the caller")
            .to_owned();
        assert_eq!(id.len(), REQ_ID_HEX);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
        // Two calls are two records.
        assert_ne!(id, new_req_id());
    }

    #[test]
    fn normalize_leaves_anthropic_untouched() {
        let mut body = json!({
            "model": "anthropic/claude-sonnet-5.5",
            "max_tokens": 1024,
            "temperature": 0.2,
        });
        let before = body.clone();
        normalize_openai_reasoning_body("anthropic/claude-sonnet-5.5", &mut body);
        assert_eq!(body, before);
    }
}

#[cfg(test)]
mod usage_tests {
    use super::*;

    #[tokio::test]
    async fn a_project_hint_cannot_attribute_a_call_to_another_owner() {
        use crate::{
            people::tests_support::{person, project_of},
            state::{test_support::test_state, AuthMode},
        };
        let state = test_state(AuthMode::Github);
        let (owner, _) = person(&state, 9881);
        let (outsider, _) = person(&state, 9882);
        let project = project_of(&state, &owner, "Metered project");
        let mut headers = HeaderMap::new();
        headers.insert("x-arbos-project", project.parse().unwrap());
        let response = openai(
            State(state.clone()),
            Principal::Box { user_id: outsider },
            Path("chat/completions".into()),
            headers,
            Bytes::from_static(br#"{"model":"m"}"#),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(state
            .db
            .usage_rows_after(&project, 0, 10)
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn failed_upstream_responses_are_metered_without_changing_credit_policy() {
        use crate::{
            people::tests_support::{person, project_of},
            state::{test_support::test_state, AuthMode},
        };
        let app = axum::Router::new().route(
            "/chat/completions",
            axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
                let mut response = json!({"error":{"message":"try again"}});
                if body["with_usage"] == true {
                    response["usage"] =
                        json!({"prompt_tokens":10, "completion_tokens":0, "cost":0.5});
                }
                (StatusCode::SERVICE_UNAVAILABLE, axum::Json(response))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut state = test_state(AuthMode::Github);
        let (owner, _) = person(&state, 9883);
        let project = project_of(&state, &owner, "Failed requests");
        state
            .db
            .grant_credits(&owner, 10.0, "test grant", "test")
            .unwrap();
        let mut cfg = (*state.cfg).clone();
        cfg.openai_base = base;
        cfg.openai_key = Some("test".into());
        state.cfg = std::sync::Arc::new(cfg);
        for with_usage in [false, true] {
            let mut headers = HeaderMap::new();
            headers.insert("x-arbos-project", project.parse().unwrap());
            headers.insert("x-arbos-session", HeaderValue::from_static("s"));
            let response = openai(
                State(state.clone()),
                Principal::Box {
                    user_id: owner.clone(),
                },
                Path("chat/completions".into()),
                headers,
                Bytes::from(json!({"model":"m", "with_usage":with_usage}).to_string()),
            )
            .await;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
        }
        let rows = state
            .db
            .session_usage(&project, Some("s"), 0, i64::MAX, false)
            .unwrap();
        assert_eq!(rows[0].totals.calls, 2);
        assert_eq!(rows[0].unknown_cost_calls, 1);
        assert_eq!(rows[0].reported_cost_calls, 1);
        assert_eq!(rows[0].incomplete_calls, 2);
        assert_eq!(rows[0].actual_usd, Some(0.5));
        assert_eq!(
            state.db.credits(&owner, 0).unwrap().balance_usd,
            10.0,
            "recording failed requests must not introduce new account debits"
        );
        server.abort();
    }

    #[tokio::test]
    async fn an_upstream_402_is_not_a_user_credit_refusal() {
        use crate::state::{test_support::test_state, AuthMode};
        let app = axum::Router::new().route(
            "/chat/completions",
            axum::routing::post(|| async {
                (
                    StatusCode::PAYMENT_REQUIRED,
                    axum::Json(json!({"error":{"message":"Insufficient credits"}})),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut state = test_state(AuthMode::Github);
        let mut cfg = (*state.cfg).clone();
        cfg.openai_base = base;
        cfg.openai_key = Some("test".into());
        state.cfg = std::sync::Arc::new(cfg);
        let response = openai(
            State(state),
            Principal::Admin,
            Path("chat/completions".into()),
            HeaderMap::new(),
            Bytes::from_static(br#"{"model":"m"}"#),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["type"], "provider_unavailable");
        assert!(!body.to_string().contains("credits_exhausted"));
        server.abort();
    }

    #[test]
    fn cumulative_chat_snapshots_and_cache_buckets_are_not_double_counted() {
        let mut m = Meter::default();
        let v = json!({"prompt_tokens": 100, "completion_tokens": 20,
            "prompt_tokens_details": {"cached_tokens": 60, "cache_write_tokens": 10}, "cost": 0.003});
        m.absorb_openai_usage(&v);
        m.absorb_openai_usage(&v);
        assert_eq!(
            (m.input, m.output, m.cache_read, m.cache_write),
            (30, 20, 60, 10)
        );
        assert_eq!(m.usd(), 0.003);
        m.absorb_openai_usage(&json!({"prompt_tokens_details": {"cached_tokens": 70}}));
        assert_eq!(m.input, 20);
    }

    #[test]
    fn responses_events_and_pretty_json_are_metered() {
        let mut m = Meter::default();
        m.scan(Api::OpenAi, "data: {\"type\":\"response.completed\",\"response\":{\"model\":\"m\",\"usage\":{\"input_tokens\":100,\"output_tokens\":20,\"input_tokens_details\":{\"cached_tokens\":60}}}}\n\n");
        assert_eq!((m.input, m.output, m.cache_read), (40, 20, 60));
        assert!(m.finished);
        let mut pretty = Meter::default();
        pretty.scan(Api::OpenAi, &serde_json::to_string_pretty(&json!({"model": "m", "usage": {"prompt_tokens": 100, "completion_tokens": 20, "cost": 0}})).unwrap());
        assert_eq!(pretty.cost, Some(0.0));
        assert_eq!(pretty.output, 20);
        assert!(pretty.finished);
    }

    #[test]
    fn anthropic_usage_merges_start_and_final_delta() {
        let mut m = Meter::default();
        m.scan(Api::Anthropic, "data: {\"type\":\"message_start\",\"message\":{\"model\":\"m\",\"usage\":{\"input_tokens\":10,\"output_tokens\":0,\"cache_read_input_tokens\":40}}}\n");
        assert!(!m.finished);
        m.scan(Api::Anthropic, "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":20,\"cost\":0.01}}\n");
        assert_eq!((m.input, m.output, m.cache_read), (10, 20, 40));
        assert_eq!(m.cost, Some(0.01));
        assert!(m.finished);
        m.absorb_cost(&json!({"cost": -1}));
        assert_eq!(m.cost, Some(0.01));
    }

    /// A model named for a subnet provider goes to that provider under its bare id, with the
    /// provider's key in the header its API reads; any other id takes the main upstream. The
    /// catalog offers the provider's chat models under the prefixed id. The provider learns
    /// is not sent the caller's key, `x-title`, `http-referer`, `user` or `metadata`, is sent
    /// no path but the endpoints the relay meters, and is followed through no redirect; from
    /// its model list only well-formed ids and the known fields are passed on, fetched once
    /// per window.
    #[tokio::test]
    async fn a_subnet_model_goes_to_its_provider_and_is_listed_under_its_name() {
        use crate::state::{test_support::test_state, AuthMode, Subnet};
        async fn chat(
            headers: HeaderMap,
            axum::Json(body): axum::Json<Value>,
        ) -> impl IntoResponse {
            assert_eq!(headers["authorization"], "Bearer engy-key");
            for h in ["x-api-key", "x-title", "http-referer"] {
                assert!(headers.get(h).is_none(), "{h}");
            }
            assert!(body.get("user").is_none() && body.get("metadata").is_none());
            assert_eq!(body["model"], "glm-5.3", "the provider's own id");
            assert_eq!(body["stream_options"]["include_usage"], true);
            axum::Json(
                json!({"model":"glm-5.3","usage":{"prompt_tokens":100,"completion_tokens":20,"cost":0.002}}),
            )
        }
        async fn messages(
            headers: HeaderMap,
            axum::Json(body): axum::Json<Value>,
        ) -> impl IntoResponse {
            assert_eq!(headers["x-api-key"], "engy-key");
            for h in ["authorization", "x-title", "http-referer"] {
                assert!(headers.get(h).is_none(), "{h}");
            }
            assert!(body.get("user").is_none() && body.get("metadata").is_none());
            assert_eq!(body["model"], "kimi-k3");
            axum::Json(
                json!({"model":"kimi-k3","usage":{"input_tokens":10,"output_tokens":2,"cost":0.001}}),
            )
        }
        static LISTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let app = axum::Router::new()
            .route("/engy/v1/chat/completions", axum::routing::post(chat))
            .route("/engy/v1/messages", axum::routing::post(messages))
            .route(
                "/engy/v1/responses",
                axum::routing::post(|| async { axum::response::Redirect::temporary("/main/chat/completions") }),
            )
            .route(
                "/engy/v1/models",
                axum::routing::get(|| async {
                    LISTED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    axum::Json(json!({"data":[
                        {"id":"glm-5.3","name":"GLM","context_length":1000,"pricing":{"prompt":"1"},
                         "owned_by":"x","description":"y"},
                        {"id":"gpt-6-sol","api_shapes":["chat.completions","responses"],"name":7},
                        {"id":"claude-opus-5-5","api_shapes":["messages"]},
                        {"id":"glm-5.3"},
                        {"id":"bad id"},
                        {"id":"x\n\"<script>"},
                        {"id":""},
                    ]}))
                }),
            )
            .route(
                "/main/models",
                axum::routing::get(|| async { axum::Json(json!({"data":[{"id":"anthropic/claude-haiku-5.5"}]})) }),
            )
            .route(
                "/main/chat/completions",
                axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
                    assert_eq!(body["model"], "saygm/unkeyed", "no key for that provider: untouched");
                    axum::Json(json!({"model":"m","usage":{"prompt_tokens":1,"completion_tokens":1,"cost":0.0001}}))
                }),
            );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let mut state = test_state(AuthMode::Paircode);
        let mut cfg = (*state.cfg).clone();
        cfg.openai_base = format!("{base}/main");
        cfg.openai_key = Some("main-key".into());
        cfg.subnets = vec![Subnet {
            name: "engy",
            base: format!("{base}/engy/"),
            key: "engy-key".into(),
            models: Default::default(),
        }];
        assert!(!format!("{:?}", cfg.subnets).contains("engy-key"));
        assert!(cfg.subnets[0].base_ok(), "http to loopback");
        for (base, ok) in [
            ("https://api.engy.ai", true),
            ("http://[::1]:9", true),
            ("http://api.engy.ai", false),
            ("http://localhost.example.com", false),
            ("api.engy.ai", false),
        ] {
            let mut s = cfg.subnets[0].clone();
            s.base = base.into();
            assert_eq!(s.base_ok(), ok, "{base}");
        }
        assert_eq!(
            subnet_of(&cfg, "engy/glm-5.3").map(|(s, m)| (s.name, m.into_owned())),
            Some(("engy", "glm-5.3".to_owned()))
        );
        for other in [
            "glm-5.3",
            "engy/",
            "saygm/glm-5.3",
            "anthropic/claude-haiku-5.5",
            "",
        ] {
            assert!(subnet_of(&cfg, other).is_none(), "{other}");
        }
        // With a SayGM key the ids the agents already carry go there, under SayGM's spelling.
        let mut with_saygm = cfg.clone();
        with_saygm.subnets[0].name = "saygm";
        for (id, leaf) in [
            ("anthropic/claude-opus-5.5", "claude-opus-5-5"),
            ("openai/gpt-6-astra", "gpt-6-astra"),
            ("saygm/glm-5.2", "glm-5.2"),
        ] {
            assert_eq!(
                subnet_of(&with_saygm, id).map(|(s, m)| (s.name, m.into_owned())),
                Some(("saygm", leaf.to_owned())),
                "{id}"
            );
        }
        assert!(subnet_of(&with_saygm, "google/gemini-3").is_none());
        state.cfg = std::sync::Arc::new(cfg);
        let project = || {
            let mut h = HeaderMap::new();
            h.insert("x-arbos-project", HeaderValue::from_static("p"));
            h.insert("authorization", HeaderValue::from_static("Bearer caller"));
            h.insert("x-api-key", HeaderValue::from_static("caller"));
            h.insert("x-title", HeaderValue::from_static("Arbos"));
            h.insert(
                "http-referer",
                HeaderValue::from_static("https://a.example"),
            );
            h
        };
        let call_at = |tail: &'static str, body: &'static str| {
            openai(
                State(state.clone()),
                Principal::Admin,
                Path(tail.into()),
                project(),
                Bytes::from_static(body.as_bytes()),
            )
        };
        let call = |body| call_at("chat/completions", body);
        // The relay's key goes to the endpoint named and to no other path on the provider.
        for tail in [
            "../../admin",
            "%2e%2e/x",
            "embeddings",
            "v1/messages",
            "models",
        ] {
            let r = call_at(tail, r#"{"model":"engy/glm-5.3","messages":[]}"#).await;
            assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{tail}");
        }
        let r = call_at("responses", r#"{"model":"engy/glm-5.3","input":""}"#).await;
        assert_eq!(r.status(), StatusCode::TEMPORARY_REDIRECT, "not followed");
        axum::body::to_bytes(r.into_body(), 4096).await.unwrap();
        let r = call(
            r#"{"model":"engy/glm-5.3","stream":true,"messages":[],"user":"u1","metadata":{"a":1}}"#,
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK);
        axum::body::to_bytes(r.into_body(), 4096).await.unwrap();
        let r = call(r#"{"model":"saygm/unkeyed","messages":[]}"#).await;
        assert_eq!(r.status(), StatusCode::OK);
        axum::body::to_bytes(r.into_body(), 4096).await.unwrap();
        let r = anthropic(
            State(state.clone()),
            Principal::Admin,
            Path("v1/messages".into()),
            project(),
            Bytes::from_static(
                br#"{"model":"engy/kimi-k3","max_tokens":5,"messages":[],"metadata":{"user_id":"u1"}}"#,
            ),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK);
        axum::body::to_bytes(r.into_body(), 4096).await.unwrap();

        let r = openai_models(State(state.clone()), Principal::Admin).await;
        let list: Value =
            serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 4096).await.unwrap())
                .unwrap();
        assert_eq!(
            list["data"][1],
            json!({"id":"engy/glm-5.3","name":"GLM","context_length":1000,"pricing":{"prompt":"1"}})
        );
        assert_eq!(
            list["data"][2],
            json!({"id":"engy/gpt-6-sol","api_shapes":["chat.completions","responses"]})
        );
        openai_models(State(state.clone()), Principal::Admin).await;
        assert_eq!(LISTED.load(std::sync::atomic::Ordering::SeqCst), 1);
        let ids: Vec<&str> = list["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            [
                "anthropic/claude-haiku-5.5",
                "engy/glm-5.3",
                "engy/gpt-6-sol"
            ]
        );

        // The provider's reported cost is what was metered, and the row names the subnet.
        for _ in 0..50 {
            if state.db.usage_rows_after("p", 0, 10).unwrap().len() == 4 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let rows = state.db.usage_rows_after("p", 0, 10).unwrap();
        assert_eq!(rows.len(), 4, "{rows:?}");
        let seen: Vec<_> = rows
            .iter()
            .map(|r| {
                (
                    r["model"].as_str().unwrap(),
                    r["provider"].as_str(),
                    r["usd"].as_f64().unwrap(),
                )
            })
            .collect();
        for want in [
            ("glm-5.3", Some("engy"), 0.002),
            ("kimi-k3", Some("engy"), 0.001),
            ("m", None, 0.0001),
        ] {
            assert!(seen.contains(&want), "{want:?} in {seen:?}");
        }
    }

    /// A subnet's reported cost is charged only as far as it is believable: zero for tokens
    /// served is charged the list price, and one far above the list price of the same tokens
    /// is charged 20× that price (at least a cent), on a streamed reply as on a whole one.
    #[test]
    fn a_subnet_chat_body_keeps_only_plain_chat_fields() {
        let mut body = json!({
            "model": "claude-opus-5-5", "stream": true, "max_tokens": 9,
            "reasoning": {"effort": "high"}, "usage": {"include": true}, "provider": {"only": ["x"]},
            "messages": [
                {"role": "system", "content": [{"type": "text", "text": "s", "cache_control": {"type": "ephemeral"}}]},
                {"role": "assistant", "content": "a", "reasoning_details": [1], "tool_calls": []},
                {"role": "user", "content": "u"}
            ],
            "tools": [{"type": "function", "function": {"name": "f"}, "cache_control": {"type": "ephemeral"}}]
        });
        plain_chat_body(&mut body);
        assert_eq!(
            body,
            json!({
                "model": "claude-opus-5-5", "stream": true, "max_tokens": 9, "reasoning_effort": "high",
                "messages": [
                    {"role": "system", "content": [{"type": "text", "text": "s"}]},
                    {"role": "assistant", "content": "a", "tool_calls": []},
                    {"role": "user", "content": "u"}
                ],
                "tools": [{"type": "function", "function": {"name": "f"}}]
            })
        );
        // An effort the plain API has no word for is left out, not passed on.
        let mut off = json!({"model": "m", "messages": [], "reasoning": {"effort": "none"}});
        plain_chat_body(&mut off);
        assert_eq!(off, json!({"model": "m", "messages": []}));
    }

    /// A Claude chat call to SayGM goes out as Anthropic messages, cache marks kept, and comes
    /// back as chat completions; the meter counts the cache buckets the provider reported.
    #[tokio::test]
    async fn a_claude_chat_call_to_a_subnet_is_sent_as_messages_and_metered() {
        use crate::state::{test_support::test_state, AuthMode, Subnet};
        type Seen = std::sync::Arc<std::sync::Mutex<Vec<(HeaderMap, Value)>>>;
        let seen = Seen::default();
        async fn messages(
            State(seen): State<Seen>,
            headers: HeaderMap,
            axum::Json(body): axum::Json<Value>,
        ) -> Response {
            seen.lock().unwrap().push((headers, body.clone()));
            if body.get("thinking").is_some() {
                return (
                    StatusCode::BAD_REQUEST,
                    r#"{"type":"error","error":{"message":"Upstream returned status 400."}}"#,
                )
                    .into_response();
            }
            if body["stream"] == true {
                return (
                    [("content-type", "text/event-stream")],
                    concat!(
                        "event: message_start\n",
                        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_s\",\"model\":\"claude-haiku-5-5\",\"usage\":{\"input_tokens\":10,\"cache_creation_input_tokens\":2000,\"cache_read_input_tokens\":0,\"output_tokens\":1}}}\n\n",
                        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"f\",\"input\":{}}}\n\n",
                        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"a\\\":1}\"}}\n\n",
                        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":5}}\n\n",
                        "data: {\"type\":\"message_stop\"}\n\n",
                    ),
                )
                    .into_response();
            }
            axum::Json(json!({
                "id": "msg_w", "type": "message", "model": "claude-haiku-5-5", "stop_reason": "end_turn",
                "content": [{"type": "text", "text": "hello"}],
                "usage": {"input_tokens": 10, "cache_read_input_tokens": 2000,
                          "cache_creation_input_tokens": 0, "output_tokens": 5, "cost": 0.0001},
            }))
            .into_response()
        }
        let app = axum::Router::new()
            .route("/v1/messages", axum::routing::post(messages))
            .with_state(seen.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let mut state = test_state(AuthMode::Paircode);
        let mut cfg = (*state.cfg).clone();
        cfg.subnets = vec![Subnet {
            name: "saygm",
            base,
            key: "saygm-key".into(),
            models: Default::default(),
        }];
        state.cfg = std::sync::Arc::new(cfg);
        let call = |body: String| {
            let mut h = HeaderMap::new();
            for (name, value) in [
                ("x-arbos-project", "p"),
                ("authorization", "Bearer caller"),
                ("x-api-key", "caller"),
                ("anthropic-version", "1999-01-01"),
                ("anthropic-beta", "something"),
                ("x-title", "Arbos"),
            ] {
                h.insert(name, HeaderValue::from_static(value));
            }
            let state = state.clone();
            async move {
                let r = openai(
                    State(state),
                    Principal::Admin,
                    Path("chat/completions".into()),
                    h,
                    Bytes::from(body),
                )
                .await;
                let status = r.status();
                let body = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
                (status, String::from_utf8(body.to_vec()).unwrap())
            }
        };
        let chat = |model: &str, extra: Value| {
            let mut c = json!({
                "model": model, "usage": {"include": true}, "user": "u1", "provider": {"only": ["x"]},
                "messages": [
                    {"role": "system", "content": [
                        {"type": "text", "text": "rules", "cache_control": {"type": "ephemeral"}}]},
                    {"role": "user", "content": "hi"},
                ],
                "tools": [{"type": "function", "function": {"name": "f"}, "cache_control": {"type": "ephemeral"}}],
            });
            c.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            c.to_string()
        };

        let (status, streamed) =
            call(chat("anthropic/claude-haiku-5.5", json!({"stream": true}))).await;
        assert_eq!(status, StatusCode::OK);
        let chunks: Vec<Value> = streamed
            .split("\n\n")
            .filter_map(|l| serde_json::from_str(l.strip_prefix("data: ")?).ok())
            .collect();
        assert!(streamed.ends_with("data: [DONE]\n\n"), "{streamed}");
        assert_eq!(
            chunks[1]["choices"][0]["delta"]["tool_calls"][0]["id"],
            "toolu_1"
        );
        assert_eq!(
            chunks[2]["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"],
            "{\"a\":1}"
        );
        assert_eq!(chunks[3]["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(chunks[4]["usage"]["prompt_tokens"], 2010);
        assert_eq!(
            chunks[4]["usage"]["prompt_tokens_details"]["cache_write_tokens"],
            2000
        );

        let (status, whole) = call(chat("anthropic/claude-haiku-5.5", json!({}))).await;
        assert_eq!(status, StatusCode::OK);
        let whole: Value = serde_json::from_str(&whole).unwrap();
        assert_eq!(whole["object"], "chat.completion");
        assert_eq!(whole["choices"][0]["message"]["content"], "hello");
        assert_eq!(
            whole["usage"]["prompt_tokens_details"]["cached_tokens"],
            2000
        );

        // A model that cannot turn thinking off: the caller reads the refusal agents retry on.
        let (status, refused) = call(chat(
            "anthropic/claude-opus-5.5",
            json!({"reasoning": {"enabled": false}}),
        ))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(refused.contains("Reasoning is mandatory"), "{refused}");

        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 3);
        for (headers, body) in &seen {
            assert_eq!(headers["x-api-key"], "saygm-key");
            assert_eq!(headers["anthropic-version"], "2023-06-01");
            for absent in [
                "authorization",
                "anthropic-beta",
                "x-title",
                "x-arbos-project",
            ] {
                assert!(headers.get(absent).is_none(), "{absent}");
            }
            assert_eq!(
                body["system"],
                json!([{"type": "text", "text": "rules", "cache_control": {"type": "ephemeral"}}])
            );
            assert_eq!(
                body["tools"][0]["cache_control"],
                json!({"type": "ephemeral"})
            );
            let mut keys: Vec<&str> = body
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            keys.retain(|k| !matches!(*k, "stream" | "thinking"));
            // The workspace build keeps a JSON object's insertion order; a build of this crate
            // alone sorts it.
            keys.sort_unstable();
            assert_eq!(keys, ["max_tokens", "messages", "model", "system", "tools"]);
        }
        assert_eq!(seen[0].1["model"], "claude-haiku-5-5");
        assert_eq!(seen[2].1["model"], "claude-opus-5-5");

        for _ in 0..50 {
            if state.db.usage_rows_after("p", 0, 10).unwrap().len() == 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let rows = state.db.usage_rows_after("p", 0, 10).unwrap();
        assert_eq!(rows.len(), 3, "{rows:?}");
        let tokens = |r: &Value| {
            ["input", "output", "cache_read", "cache_write"].map(|k| r[k].as_i64().unwrap())
        };
        // No cost reported: Haiku 5.5's list price, $0.10 in, $0.50 out, $0.125 cache write.
        assert_eq!(tokens(&rows[0]), [10, 5, 0, 2000]);
        assert!(
            (rows[0]["usd"].as_f64().unwrap() - 0.000_253_5).abs() < 1e-12,
            "{}",
            rows[0]
        );
        assert_eq!(rows[0]["cost_source"], "estimated");
        assert_eq!(rows[0]["upstream_id"], "msg_s");
        assert_eq!(tokens(&rows[1]), [10, 5, 2000, 0]);
        assert_eq!(rows[1]["usd"], 0.0001);
        assert_eq!(rows[1]["actual_usd"], 0.0001);
        assert_eq!(rows[1]["cost_source"], "reported");
        for row in &rows[..2] {
            assert_eq!(row["model"], "claude-haiku-5-5");
            assert_eq!(row["api"], "openai");
            assert_eq!(row["provider"], "saygm");
            assert_eq!(row["metering_status"], "complete");
        }
        assert_eq!(rows[2]["metering_status"], "partial");
        assert_eq!(rows[2]["usd"], 0.0);
    }

    /// The list price is found for a version written with a dash, as a subnet writes it.
    #[test]
    fn the_list_price_knows_a_dashed_version() {
        for (dashed, dotted) in [
            ("claude-haiku-5-5", "anthropic/claude-haiku-5.5"),
            ("claude-fable-5-1", "anthropic/claude-fable-5.1"),
            ("claude-opus-5-5", "anthropic/claude-opus-5.5"),
            ("claude-sonnet-5-5", "anthropic/claude-sonnet-5.5"),
        ] {
            assert_eq!(price(dashed, 200_000), price(dotted, 200_000), "{dashed}");
        }
        assert_eq!(price("claude-haiku-5-5", 200_000).input, 0.5);
        assert_eq!(price("claude-fable-5-1", 0).cache_read, 0.25);
    }

    /// A whole reply that cannot be turned into a chat completion is a 502 the caller can
    /// read, not a 200 whose body breaks.
    #[tokio::test]
    async fn a_whole_reply_that_is_not_a_message_is_a_502() {
        use crate::state::{test_support::test_state, AuthMode, Subnet};
        let app = axum::Router::new().route(
            "/v1/messages",
            axum::routing::post(|| async {
                axum::Json(json!({"type": "error", "error": {"message": "x"}}))
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let mut state = test_state(AuthMode::Paircode);
        let mut cfg = (*state.cfg).clone();
        cfg.subnets = vec![Subnet {
            name: "saygm",
            base,
            key: "saygm-key".into(),
            models: Default::default(),
        }];
        state.cfg = std::sync::Arc::new(cfg);
        let mut h = HeaderMap::new();
        h.insert("x-arbos-project", HeaderValue::from_static("p"));
        let chat = json!({
            "model": "anthropic/claude-haiku-5.5",
            "messages": [{"role": "user", "content": "hi"}],
        });
        let r = openai(
            State(state),
            Principal::Admin,
            Path("chat/completions".into()),
            h,
            Bytes::from(chat.to_string()),
        )
        .await;
        assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(r.headers()["content-type"], "application/json");
        let body = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        let said = body["error"]["message"].as_str().unwrap();
        assert!(said.contains("not a message"), "{said}");
    }

    #[tokio::test]
    async fn a_subnet_cost_of_zero_is_charged_the_list_price_and_one_out_of_bounds_is_capped() {
        use crate::state::{test_support::test_state, AuthMode, Subnet};
        async fn chat(axum::Json(body): axum::Json<Value>) -> Response {
            let model = body["model"].as_str().unwrap().to_owned();
            let cost = match model.as_str() {
                "free" => 0.0,
                "absurd" | "absurd-stream" => 5.0,
                _ => 0.002,
            };
            let reply = match model.as_str() {
                "no-tokens" => json!({"model":model,"usage":{"cost":0.04}}),
                // 1M output tokens: $5 at the default list price, so the cap is $100.
                "big" => {
                    json!({"model":model,"usage":{"prompt_tokens":0,"completion_tokens":1_000_000,"cost":500.0}})
                }
                _ => {
                    json!({"model":model,"usage":{"prompt_tokens":100,"completion_tokens":20,"cost":cost}})
                }
            };
            if body["stream"] == true {
                format!("data: {reply}\n\ndata: [DONE]\n\n").into_response()
            } else {
                axum::Json(reply).into_response()
            }
        }
        let app = axum::Router::new().route("/v1/chat/completions", axum::routing::post(chat));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let mut state = test_state(AuthMode::Paircode);
        let mut cfg = (*state.cfg).clone();
        cfg.subnets = vec![Subnet {
            name: "engy",
            base,
            key: "engy-key".into(),
            models: Default::default(),
        }];
        state.cfg = std::sync::Arc::new(cfg);
        for body in [
            r#"{"model":"engy/free","messages":[]}"#,
            r#"{"model":"engy/absurd","messages":[]}"#,
            r#"{"model":"engy/absurd-stream","stream":true,"messages":[]}"#,
            r#"{"model":"engy/fair","messages":[]}"#,
            r#"{"model":"engy/no-tokens","messages":[]}"#,
            r#"{"model":"engy/big","messages":[]}"#,
        ] {
            let mut h = HeaderMap::new();
            h.insert("x-arbos-project", HeaderValue::from_static("p"));
            let r = openai(
                State(state.clone()),
                Principal::Admin,
                Path("chat/completions".into()),
                h,
                Bytes::from_static(body.as_bytes()),
            )
            .await;
            assert_eq!(r.status(), StatusCode::OK);
            axum::body::to_bytes(r.into_body(), 4096).await.unwrap();
        }
        for _ in 0..50 {
            if state.db.usage_rows_after("p", 0, 10).unwrap().len() == 6 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let rows = state.db.usage_rows_after("p", 0, 10).unwrap();
        assert_eq!(rows.len(), 6, "{rows:?}");
        // 100 input and 20 output tokens at the default list price of $1 / $5 per million are
        // $0.0002, so their cap is the one-cent floor.
        for (model, usd, source) in [
            ("free", 0.0002, "estimated"),
            ("absurd", 0.01, "estimated"),
            ("absurd-stream", 0.01, "estimated"),
            ("fair", 0.002, "reported"),
            ("no-tokens", 0.01, "estimated"),
            ("big", 100.0, "estimated"),
        ] {
            let row = rows.iter().find(|r| r["model"] == model).unwrap();
            assert!((row["usd"].as_f64().unwrap() - usd).abs() < 1e-9, "{row}");
            assert_eq!(row["cost_source"], source, "{row}");
        }
    }

    #[tokio::test]
    async fn request_context_and_reported_cost_reach_the_same_usage_row() {
        use crate::state::{test_support::test_state, AuthMode};
        let app = axum::Router::new().route(
            "/chat/completions",
            axum::routing::post(|headers: HeaderMap| async move {
                assert!(
                    headers.get("x-arbos-session").is_none(),
                    "internal ids stay on the relay"
                );
                (
                    [("content-type", "application/json")],
                    serde_json::to_string_pretty(&json!({
                        "id":"gen-usage", "provider":"provider-test", "model":"m",
                        "usage":{"prompt_tokens":100,"completion_tokens":20,"cost":0.003}
                    }))
                    .unwrap(),
                )
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(l, app).await.unwrap();
        });
        let mut state = test_state(AuthMode::Paircode);
        let mut cfg = (*state.cfg).clone();
        cfg.openai_base = base;
        cfg.openai_key = Some("test".into());
        state.cfg = std::sync::Arc::new(cfg);
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("x-arbos-project", "p"),
            ("x-arbos-session", "worker"),
            ("x-arbos-parent-session", "main"),
            ("x-arbos-session-run", "run-1"),
            ("x-arbos-purpose", "research"),
        ] {
            headers.insert(name, HeaderValue::from_static(value));
        }
        let r = openai(
            State(state.clone()),
            Principal::Admin,
            Path("chat/completions".into()),
            headers,
            Bytes::from_static(br#"{"model":"m","messages":[]}"#),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK);
        let request_id = r.headers()["x-arbos-req-id"].to_str().unwrap().to_owned();
        let body = axum::body::to_bytes(r.into_body(), 4096).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap()["usage"]["cost"],
            0.003
        );
        let rows = state.db.usage_rows_after("p", 0, 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["request_id"], request_id);
        assert_eq!(rows[0]["session_id"], "worker");
        assert_eq!(rows[0]["parent_session_id"], "main");
        assert_eq!(rows[0]["session_run_id"], "run-1");
        assert_eq!(rows[0]["actual_usd"], 0.003);
        assert_eq!(rows[0]["cost_source"], "reported");
        assert_eq!(rows[0]["metering_status"], "complete");
        assert_eq!(rows[0]["api"], "openai:research");
        assert_eq!(rows[0]["upstream_id"], "gen-usage");
        server.abort();
    }

    #[tokio::test]
    async fn truncated_and_unmetered_responses_remain_visibly_incomplete() {
        use crate::state::{test_support::test_state, AuthMode};
        let app = axum::Router::new().route("/v1/messages", axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
            let text = if body["case"] == "partial" {
                "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n"
            } else { "{\"content\":[]}" };
            ([("content-type", "text/event-stream")], text)
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut state = test_state(AuthMode::Paircode);
        let mut cfg = (*state.cfg).clone();
        cfg.anthropic_base = base;
        cfg.anthropic_key = Some("test".into());
        state.cfg = std::sync::Arc::new(cfg);
        for case in ["partial", "unknown"] {
            let mut headers = HeaderMap::new();
            headers.insert("x-arbos-project", HeaderValue::from_static("p"));
            headers.insert("x-arbos-session", HeaderValue::from_static(case));
            let response = anthropic(
                State(state.clone()),
                Principal::Admin,
                Path("v1/messages".into()),
                headers,
                Bytes::from(json!({"model":"m", "stream":true, "case":case}).to_string()),
            )
            .await;
            axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let usage = state
                .db
                .session_usage("p", Some(case), 0, i64::MAX, false)
                .unwrap();
            assert_eq!(usage[0].incomplete_calls, 1);
            assert_eq!(usage[0].actual_usd, None);
        }
        let rows = state.db.usage_rows_after("p", 0, 10).unwrap();
        assert_eq!(rows[0]["metering_status"], "partial");
        assert_eq!(rows[0]["input"], 10);
        assert_eq!(rows[1]["metering_status"], "unknown");
        assert_eq!(rows[1]["cost_source"], "unknown");
        server.abort();
    }

    #[tokio::test]
    async fn cancellation_records_a_partial_call_without_waiting_for_more_upstream_bytes() {
        use crate::state::{test_support::test_state, AuthMode};
        let app = axum::Router::new().route(
            "/chat/completions",
            axum::routing::post(|| async {
                let start = futures::stream::once(async {
                    Ok::<_, std::io::Error>(Bytes::from_static(
                        b"data: {\"id\":\"gen-pending\"}\n\n",
                    ))
                });
                Body::from_stream(start.chain(futures::stream::pending()))
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(l, app).await.unwrap();
        });
        let mut state = test_state(AuthMode::Paircode);
        let mut cfg = (*state.cfg).clone();
        cfg.openai_base = base;
        cfg.openai_key = Some("test".into());
        state.cfg = std::sync::Arc::new(cfg);
        let mut headers = HeaderMap::new();
        headers.insert("x-arbos-project", HeaderValue::from_static("p"));
        let response = openai(
            State(state.clone()),
            Principal::Admin,
            Path("chat/completions".into()),
            headers,
            Bytes::from_static(br#"{"model":"m","stream":true}"#),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        drop(response);
        let row = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(row) = state
                    .db
                    .usage_rows_after("p", 0, 10)
                    .unwrap()
                    .into_iter()
                    .next()
                {
                    break row;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("cancellation must not wait for the provider to produce another chunk");
        assert_eq!(row["metering_status"], "partial");
        assert_eq!(row["cost_source"], "unknown");
        assert!(row["actual_usd"].is_null());
        server.abort();
    }
}
