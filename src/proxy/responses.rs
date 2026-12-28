//! OpenAI Responses ingress and the Messages -> Responses return boundary.
//! Native Codex payloads stay native; only Claude/other Messages backends translate.
use std::collections::{BTreeMap, HashSet};

use axum::{body::Body, response::Response};
use bytes::Bytes;
use http::{header, StatusCode};
use serde_json::{json, Value};
use tokio_stream::StreamExt;

use super::ingress::{MessageTools, ToolUpdate, Translated};
use super::sse::{EventBuffer, ResponseBoundary};
use crate::provider::responses::CompatibilityReport;
use crate::provider::responses_request::{known_phase, replay_phase, ResponsesFlavor, PHASE_FIELD};
use crate::routing::BackendGroup;

pub fn is_responses_path(path: &str) -> bool {
    matches!(path.split('?').next(), Some("/v1/responses" | "/responses"))
}

fn output_cap(v: &Value) -> Result<Option<u64>, String> {
    match &v["max_output_tokens"] {
        Value::Null => Ok(None),
        cap => cap
            .as_u64()
            .filter(|&n| n > 0)
            .map(Some)
            .ok_or_else(|| "max_output_tokens must be a positive integer".into()),
    }
}

/// Plain text needs no control. JSON-object mode is a constraint, but
/// doesn't supply a schema for the SDK or the Messages adapters.
fn text_format(v: &Value) -> Result<Option<&Value>, String> {
    let Some(text) = v.get("text").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    if !text.is_object() {
        return Err("text must be an object".into());
    }
    let Some(format) = text.get("format") else {
        return Ok(None);
    };
    match format["type"].as_str() {
        Some("text") => Ok(None),
        Some("json_object") => Ok(Some(format)),
        Some("json_schema") if format["schema"].is_object() => Ok(Some(format)),
        _ => {
            Err("text.format must be text, json_object or json_schema with an object schema".into())
        }
    }
}

pub fn validate(body: &[u8]) -> Result<Value, String> {
    let v: Value = serde_json::from_slice(body).map_err(|_| "body must be a JSON object")?;
    if !v.is_object() {
        return Err("body must be a JSON object".into());
    }
    if !v
        .get("model")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
    {
        return Err("model must be a nonempty string".into());
    }
    if !v
        .get("input")
        .is_some_and(|x| x.is_string() || x.is_array())
    {
        return Err("input must be a string or array".into());
    }
    for field in ["previous_response_id", "conversation"] {
        if v.get(field).is_some_and(|x| !x.is_null()) {
            return Err(format!(
                "{field} is unavailable; send the full input history with store:false"
            ));
        }
    }
    if v.get("store").and_then(Value::as_bool) == Some(true)
        || v.get("background").and_then(Value::as_bool) == Some(true)
    {
        return Err("stored/background responses are unavailable; use store:false".into());
    }
    for field in ["stream", "store", "background", "parallel_tool_calls"] {
        if v.get(field)
            .is_some_and(|x| !x.is_boolean() && !x.is_null())
        {
            return Err(format!("{field} must be boolean"));
        }
    }
    if v.get("tools").is_some_and(|x| !x.is_array()) {
        return Err("tools must be an array".into());
    }
    output_cap(&v)?;
    if let Some(instructions) = v.get("instructions") {
        if !instructions.is_null() && !instructions.is_string() {
            return Err("instructions must be a string".into());
        }
    }
    if let Some(reasoning) = v.get("reasoning").filter(|v| !v.is_null()) {
        if !reasoning.is_object() {
            return Err("reasoning must be an object".into());
        }
        if let Some(effort) = reasoning.get("effort").filter(|v| !v.is_null()) {
            if !matches!(
                effort.as_str(),
                Some(
                    "none"
                        | "minimal"
                        | "low"
                        | "medium"
                        | "high"
                        | "xhigh"
                        | "max"
                        | "ultra"
                        // Codex's persistent mode, in llmux's word and in the
                        // wire spelling a native Codex client sends (#349).
                        | "persistent"
                        | "disabled"
                )
            ) {
                return Err("reasoning.effort is invalid".into());
            }
        }
    }
    text_format(&v)?;
    fn validate_tools(tools: &Value) -> Result<(), String> {
        let tools = tools.as_array().ok_or("tools must be an array")?;
        for tool in tools {
            match tool["type"].as_str() {
                Some("namespace") => {
                    if !tool["name"].as_str().is_some_and(|s| !s.is_empty()) {
                        return Err("namespace.name must be nonempty".into());
                    }
                    validate_tools(&tool["tools"])?;
                }
                Some("function" | "custom") => {
                    if !tool["name"].as_str().is_some_and(|s| !s.is_empty()) {
                        return Err("tools.name must be nonempty".into());
                    }
                    if tool.get("parameters").is_some_and(|p| !p.is_object()) {
                        return Err("tools.parameters must be an object".into());
                    }
                }
                Some(_) => {}
                None => return Err("tools.type must be a string".into()),
            }
        }
        Ok(())
    }
    if let Some(tools) = v.get("tools") {
        validate_tools(tools)?;
    }
    for item in v["input"].as_array().into_iter().flatten() {
        if !item.is_object() {
            return Err("input items must be objects".into());
        }
        if item["type"] == "additional_tools" {
            validate_tools(&item["tools"])?;
        }
    }
    Ok(v)
}

/// On this code the codex client marks its window full and compacts next. xAI
/// and Claude have no code for it, just these words.
fn error_code(message: &str) -> Option<&'static str> {
    let message = message.to_ascii_lowercase();
    ["maximum prompt length is", "prompt is too long"]
        .iter()
        .any(|words| message.contains(words))
        .then_some("context_length_exceeded")
}

fn error_body(message: &str, code: Option<&str>) -> String {
    let code = code.or_else(|| error_code(message));
    json!({"error":{"type":"invalid_request_error","message":message,"code":code,"param":null}})
        .to_string()
}

pub fn error(status: StatusCode, message: &str) -> Response {
    error_reply(status, error_body(message, None))
}

fn error_reply(status: StatusCode, body: String) -> Response {
    let mut r = Response::new(Body::from(body));
    *r.status_mut() = status;
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    r
}

fn string<'a>(v: &'a Value, key: &str) -> Result<&'a str, String> {
    v.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("input.{key} must be a string"))
}

fn content(v: &Value) -> Result<Vec<Value>, String> {
    if let Some(s) = v.as_str() {
        return Ok(vec![json!({"type":"text","text":s})]);
    }
    v.as_array()
        .ok_or("input.content must be string or array")?
        .iter()
        .map(|part| match part["type"].as_str() {
            Some("input_text" | "output_text") => {
                Ok(json!({"type":"text","text": string(part,"text")?}))
            }
            Some("input_image") => {
                let url = string(part, "image_url")?;
                let source = if let Some(data) = url.strip_prefix("data:") {
                    let (media, data) = data
                        .split_once(";base64,")
                        .ok_or("input.image_url must be a base64 data URL")?;
                    json!({"type":"base64","media_type":media,"data":data})
                } else if url.starts_with("https://") || url.starts_with("http://") {
                    json!({"type":"url","url":url})
                } else {
                    return Err("input.image_url must be an HTTP or base64 URL".into());
                };
                Ok(json!({"type":"image","source":source}))
            }
            // Only codex models take audio, and they are served natively; a
            // bridged backend never gets it (`.prd/29-audio-input.md`).
            Some("input_audio") => Err(
                "input_audio: this model does not take audio input (input_modalities without \"audio\")"
                    .into(),
            ),
            _ => Err("unsupported input.content type".into()),
        })
        .collect()
}

/// Flatten namespaced tool declarations into SDK-safe, reversible names.
fn tool_definitions(request: &Value) -> Vec<Value> {
    fn append(out: &mut Vec<Value>, tools: &[Value], namespace: Option<&str>) {
        for tool in tools {
            if tool["type"] == "namespace" {
                if let (Some(name), Some(children)) =
                    (tool["name"].as_str(), tool["tools"].as_array())
                {
                    append(out, children, Some(name));
                }
            } else {
                let mut tool = tool.clone();
                if let Some(namespace) = namespace {
                    if let Some(name) = tool["name"].as_str().map(str::to_string) {
                        tool["_original_name"] = json!(name);
                        tool["_namespace"] = json!(namespace);
                        tool["name"] = json!(format!("{namespace}__{name}"));
                    }
                }
                out.push(tool);
            }
        }
    }
    let mut out = Vec::new();
    if let Some(tools) = request["tools"].as_array() {
        append(&mut out, tools, None);
    }
    for item in request["input"].as_array().into_iter().flatten() {
        if item["type"] == "additional_tools" {
            if let Some(tools) = item["tools"].as_array() {
                append(&mut out, tools, None);
            }
        }
    }
    out
}
fn call_name(item: &Value) -> Result<String, String> {
    let name = string(item, "name")?;
    Ok(match item["namespace"].as_str() {
        Some(ns) => format!("{ns}__{name}"),
        None => name.to_string(),
    })
}

fn push_message(messages: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if let Some(last) = messages.last_mut().filter(|m| m["role"] == role) {
        if let Some(content) = last["content"].as_array_mut() {
            content.extend(blocks);
        }
    } else {
        messages.push(json!({"role":role,"content":blocks}));
    }
}

/// The Messages body of [`translate`] for the Claude SDK.
#[cfg(test)]
pub fn messages_request(v: &Value) -> Result<Value, String> {
    translate(v, BackendGroup::Claude).map(|t| t.body)
}

/// Only translated attempts come here. Record omissions where the corresponding
/// items are dropped, including tools declared inside the transcript.
pub(crate) fn translate(v: &Value, served: BackendGroup) -> Result<Translated, String> {
    let mut report = CompatibilityReport::default();
    let sdk = served == BackendGroup::Claude;
    let definitions = tool_definitions(v);
    let mut messages = Vec::new();
    let mut system = Vec::new();
    if let Some(instructions) = v.get("instructions").filter(|x| !x.is_null()) {
        let s = instructions
            .as_str()
            .ok_or("instructions must be a string")?;
        if !s.is_empty() {
            system.push(json!({"type":"text","text":s}));
        }
    }
    if let Some(text) = v["input"].as_str() {
        push_message(
            &mut messages,
            "user",
            vec![json!({"type":"text","text":text})],
        );
    }
    for item in v["input"].as_array().into_iter().flatten() {
        match item["type"].as_str().unwrap_or("message") {
            "additional_tools" => {}
            "message" => {
                let role = string(item, "role")?;
                let mut blocks = content(&item["content"])?;
                if let Some(phase) = item.get("phase").filter(|v| !v.is_null()) {
                    if role != "assistant" {
                        return Err("input.phase is only valid on assistant messages".into());
                    }
                    if let Some(phase) = phase
                        .as_str()
                        .filter(|p| known_phase(p) && served == BackendGroup::Grok)
                    {
                        for block in &mut blocks {
                            block[PHASE_FIELD] = json!(format!("grok:{phase}"));
                        }
                    } else {
                        report.omit("input.phase");
                    }
                }
                match role {
                    // Don't merge adjacent operator messages or promote a later
                    // instruction into the cached prefix. Grok accepts developer.
                    "system" | "developer" if served == BackendGroup::Grok => {
                        messages.push(json!({"role":"developer","content":blocks}));
                    }
                    "system" | "developer" => {
                        if !messages.is_empty() {
                            report.warn("operator_position");
                        }
                        system.extend(blocks);
                    }
                    "user" | "assistant" => push_message(&mut messages, role, blocks),
                    _ => return Err("unsupported input.role".into()),
                }
            }
            "function_call" | "custom_tool_call" | "tool_search_call" => {
                let kind = item["type"].as_str().unwrap_or_default();
                let (name, args) = if kind == "custom_tool_call" {
                    (call_name(item)?, json!({"input":string(item,"input")?}))
                } else if kind == "tool_search_call" {
                    (
                        "tool_search".to_string(),
                        if item["arguments"].is_object() {
                            item["arguments"].clone()
                        } else {
                            serde_json::from_str(string(item, "arguments")?)
                                .map_err(|_| "input.arguments must be valid JSON")?
                        },
                    )
                } else {
                    (
                        call_name(item)?,
                        serde_json::from_str::<Value>(string(item, "arguments")?)
                            .map_err(|_| "input.arguments must be valid JSON")?,
                    )
                };
                if !args.is_object() {
                    return Err("input.arguments must be a JSON object".into());
                }
                push_message(
                    &mut messages,
                    "assistant",
                    vec![
                        json!({"type":"tool_use","id":string(item,"call_id")?,"name":name,"input":args}),
                    ],
                );
            }
            "function_call_output" | "custom_tool_call_output" | "tool_search_output" => {
                let out = if item["type"] == "tool_search_output" {
                    Value::String(item["tools"].to_string())
                } else if item["output"].is_string() {
                    item["output"].clone()
                } else {
                    Value::Array(content(&item["output"])?)
                };
                push_message(
                    &mut messages,
                    "user",
                    vec![
                        json!({"type":"tool_result","tool_use_id":string(item,"call_id")?,"content":out}),
                    ],
                );
            }
            "reasoning" => report.omit("reasoning_history"),
            "web_search_call" => { /* the accompanying assistant text carries citations */ }
            _ => return Err("unsupported input item type for this model".into()),
        }
    }
    if messages.iter().all(|m| m["role"] == "developer") {
        return Err("input must contain a user conversation".into());
    }
    let mut tools = Vec::new();
    let mut web_search = false;
    for tool in &definitions {
        let kind = tool["type"].as_str().ok_or("tools.type must be a string")?;
        let (name, schema) = match kind {
            "function" => (
                string(tool, "name")?,
                tool.get("parameters")
                    .cloned()
                    .unwrap_or(json!({"type":"object","properties":{}})),
            ),
            "custom" => (
                string(tool, "name")?,
                json!({"type":"object","properties":{"input":{"type":"string","description":tool["format"].to_string()}},"required":["input"],"additionalProperties":false}),
            ),
            "tool_search" => ("tool_search", tool["parameters"].clone()),
            "web_search" | "web_search_preview" => {
                web_search = true;
                continue;
            }
            _ => return Err("unsupported tools.type for this model".into()),
        };
        let mut declaration = json!({"name":name,"description":tool["description"].as_str().unwrap_or(""),"input_schema":schema});
        if kind == "function" && !tool["strict"].is_null() {
            let strict = tool["strict"]
                .as_bool()
                .ok_or("tools.strict must be boolean")?;
            if sdk || served == BackendGroup::Gemini {
                if strict {
                    report.omit("tools.strict");
                }
            } else {
                declaration["strict"] = json!(strict);
            }
        }
        tools.push(declaration);
    }
    let mut result =
        json!({"model":v["model"],"messages":messages,"system":system,"tools":tools,"stream":true});
    let cap = output_cap(v)?;
    if let Some(cap) = cap {
        result["max_tokens"] = json!(cap);
    }
    if let Some(effort) = v.pointer("/reasoning/effort").and_then(Value::as_str) {
        let effort = match effort {
            "persistent" | "disabled" => {
                report.warn("reasoning.effort");
                "max"
            }
            "minimal" | "ultra" if sdk => {
                report.warn("reasoning.effort");
                effort // the SDK dispatch maps these to low/max
            }
            _ => effort,
        };
        result["output_config"] = json!({"effort":effort});
    }
    if v.pointer("/text/verbosity").is_some_and(|v| !v.is_null()) {
        report.omit("text.verbosity");
    }
    if !v["service_tier"].is_null() && v["service_tier"] != "auto" && v["service_tier"] != "default"
    {
        if sdk {
            return Err("Claude Agent SDK does not expose service_tier".into());
        }
        report.omit("service_tier");
    }
    if let Some(format) = text_format(v)? {
        match (format["type"].as_str(), served) {
            (Some("json_schema"), BackendGroup::Claude) => {
                result["_llmux_output_format"] = format.clone();
            }
            (Some("json_schema"), BackendGroup::Grok) => {
                if format.get("name").is_none() {
                    return Err("text.format.name is required for json_schema".into());
                }
                result["output_config"]["format"] = format.clone();
            }
            _ => report.omit("text.format"),
        }
    }
    if web_search {
        if sdk {
            result["_llmux_web_search"] = json!(true);
        } else {
            report.omit("tools.web_search");
        }
    }
    if sdk && cap.is_some() && (result.get("_llmux_output_format").is_some() || web_search) {
        report.warn("max_output_tokens_semantics");
    }
    if let Some(choice) = v.get("tool_choice") {
        if sdk && !matches!(choice.as_str(), Some("auto" | "none")) {
            return Err("Claude Agent SDK supports tool_choice auto or none".into());
        }
        result["tool_choice"] = match choice.as_str() {
            Some("auto") => json!({"type":"auto"}),
            Some("required") => json!({"type":"any"}),
            Some("none") => json!({"type":"none"}),
            _ if choice["type"] == "function" => json!({"type":"tool","name":call_name(choice)?}),
            _ => return Err("unsupported tool_choice".into()),
        };
    }
    if v["parallel_tool_calls"] == false {
        if sdk {
            return Err("Claude Agent SDK cannot enforce parallel_tool_calls:false".into());
        }
        // OpenRouter sends this as Messages, whose `none` accepts no other fields.
        let messages_none =
            served == BackendGroup::OpenRouter && result["tool_choice"]["type"] == "none";
        if !messages_none && result["tools"].as_array().is_some_and(|t| !t.is_empty()) {
            if result["tool_choice"].is_null() {
                result["tool_choice"] = json!({"type":"auto"});
            }
            result["tool_choice"]["disable_parallel_tool_use"] = json!(true);
        }
    }
    for key in ["temperature", "top_p"] {
        if let Some(value) = v.get(key).filter(|v| !v.is_null()) {
            if sdk {
                return Err(format!("Claude Agent SDK does not expose {key}"));
            }
            result[key] = value.clone();
        }
    }
    Ok(Translated {
        body: result,
        report,
    })
}

/// Keep only metadata used by the shared scheduler/activity, without touching
/// native Responses items (encrypted reasoning, custom tools, future events).
pub fn metadata_request(v: &Value) -> Bytes {
    let text = if let Some(text) = v["input"].as_str() {
        text.to_string()
    } else {
        v["input"]
            .as_array()
            .into_iter()
            .flatten()
            .rev()
            .find(|i| i["role"] == "user")
            .map(|i| {
                if let Some(text) = i["content"].as_str() {
                    text.to_string()
                } else {
                    i["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|p| p["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            })
            .unwrap_or_default()
    };
    Bytes::from(json!({"model":v["model"],"stream":true,"_llmux_native_responses":true,"service_tier":v["service_tier"],"system":v["instructions"],"output_config":{"effort":v.pointer("/reasoning/effort")},"metadata":v["metadata"],"messages":[{"role":"user","content":text}]}).to_string())
}

// Only direct Messages streams carry real incremental arguments. A synthetic
// Messages leg can contain a private truncation marker, never client progress.
#[derive(PartialEq)]
enum ArgumentDelivery {
    Buffered,
    Ready,
    Streaming(usize),
}

const CUT_OFF: &str = "upstream stream ended before a terminal response";

struct Converter {
    id: String,
    model: Value,
    tools: Value,
    tool_choice: Value,
    parallel_tool_calls: bool,
    reasoning: Option<u64>,
    reported_total: Option<u64>,
    sequence: u64,
    announced: bool,
    blocks: BTreeMap<u64, usize>,
    message_tools: MessageTools,
    output: Vec<Value>,
    published: usize,
    arguments: ArgumentDelivery,
    /// A late Grok phase can delay an item snapshot, not subsequent deltas.
    closed: usize,
    custom: HashSet<String>,
    names: BTreeMap<String, (String, String)>,
    terminal: Option<Value>,
    created_at: u64,
    tool_search: bool,
    tokens: crate::proxy::ingress::MessageUsage,
    done: bool,
    truncated: Option<Truncation>,
    refused: bool,
    /// Calls that stopped without arguments and wait for the stop reason.
    blank: Vec<usize>,
    streaming: bool,
    /// The last native error event, for a stream that ends without a terminal.
    cause: Option<Value>,
}

/// The code and message of a provider `error` event, nested or flat.
fn provider_error(event: &Value) -> Value {
    let error = event
        .get("error")
        .filter(|e| e.is_object())
        .unwrap_or(event);
    let message = error["message"].as_str().unwrap_or("upstream error");
    json!({
        "code": error["code"].as_str().unwrap_or("server_error"),
        "message": super::logging::mask_credentials(message),
    })
}

/// Both stop reasons leave a usable partial answer. The Responses schema has
/// a public reason only for the output cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Truncation {
    OutputCap,
    ContextWindow,
}

impl Converter {
    fn new(request: &Value, served: Option<BackendGroup>) -> Self {
        let definitions = tool_definitions(request);
        Self {
            names: definitions
                .iter()
                .filter_map(|t| {
                    Some((
                        t["name"].as_str()?.to_string(),
                        (
                            t["_namespace"].as_str()?.to_string(),
                            t["_original_name"].as_str()?.to_string(),
                        ),
                    ))
                })
                .collect(),
            terminal: None,
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            id: format!("resp_{}", ulid::Ulid::new()),
            model: request["model"].clone(),
            tools: request.get("tools").cloned().unwrap_or_else(|| json!([])),
            tool_choice: request
                .get("tool_choice")
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or_else(|| json!("auto")),
            parallel_tool_calls: request["parallel_tool_calls"].as_bool().unwrap_or(true),
            reasoning: None,
            reported_total: None,
            sequence: 0,
            announced: false,
            blocks: BTreeMap::new(),
            message_tools: MessageTools::default(),
            output: Vec::new(),
            published: 0,
            arguments: if request["stream"] == true
                && matches!(
                    served,
                    Some(BackendGroup::Claude | BackendGroup::OpenRouter)
                ) {
                ArgumentDelivery::Ready
            } else {
                ArgumentDelivery::Buffered
            },
            closed: 0,
            custom: definitions
                .iter()
                .filter(|t| t["type"] == "custom")
                .filter_map(|t| t["name"].as_str().map(str::to_string))
                .collect(),
            tool_search: definitions.iter().any(|t| t["type"] == "tool_search"),
            tokens: Default::default(),
            done: false,
            truncated: None,
            refused: false,
            blank: Vec::new(),
            streaming: request["stream"] == true,
            cause: None,
        }
    }
    fn restore_name(&self, item: &mut Value) {
        if let Some((namespace, name)) = item["name"].as_str().and_then(|n| self.names.get(n)) {
            item["name"] = json!(name);
            item["namespace"] = json!(namespace);
        }
    }

    fn response(&self, status: &str) -> Value {
        let mut output = self.output[..self.published].to_vec();
        for item in &mut output {
            self.restore_name(item);
        }
        let mut response = json!({
            "id": self.id, "object":"response", "created_at": self.created_at,
            "model": self.model, "status": status, "output": output,
            "tools": self.tools, "tool_choice": self.tool_choice,
            "parallel_tool_calls": self.parallel_tool_calls,
            "usage": null, "error": null,
            "incomplete_details": (self.truncated == Some(Truncation::OutputCap))
                .then(|| json!({"reason":"max_output_tokens"})),
        });
        if self.truncated == Some(Truncation::ContextWindow) {
            response["llmux_stop_reason"] = json!("model_context_window_exceeded");
        }
        let prompt = self.tokens.prompt();
        if let Some((input, output)) = prompt.zip(self.tokens.output) {
            // Detail defaults belong to the public schema, not to metering.
            let mut missing = Vec::new();
            let mut detail = |key, value: Option<u64>| {
                value.unwrap_or_else(|| {
                    missing.push(key);
                    0
                })
            };
            response["usage"] = json!({
                "input_tokens":input, "output_tokens":output,
                "total_tokens":input.saturating_add(output),
                "input_tokens_details":{
                    "cached_tokens":detail("cached_tokens", self.tokens.read),
                    "cache_write_tokens":detail("cache_write_tokens", self.tokens.write),
                },
                "output_tokens_details":{"reasoning_tokens":detail("reasoning_tokens", self.reasoning)},
            });
            if !missing.is_empty() {
                response["llmux_unreported_details"] = json!(missing);
            }
        } else {
            // A non-null Responses usage requires a complete pair. Preserve
            // measured fields separately rather than inventing the other side.
            let mut partial = json!({});
            for (name, value) in [
                ("input_tokens", prompt),
                ("output_tokens", self.tokens.output),
                ("total_tokens", self.reported_total),
            ] {
                if let Some(n) = value {
                    partial[name] = json!(n);
                }
            }
            for (section, name, value) in [
                ("input_tokens_details", "cached_tokens", self.tokens.read),
                (
                    "input_tokens_details",
                    "cache_write_tokens",
                    self.tokens.write,
                ),
                ("output_tokens_details", "reasoning_tokens", self.reasoning),
            ] {
                if let Some(n) = value {
                    partial[section][name] = json!(n);
                }
            }
            if partial.as_object().is_some_and(|m| !m.is_empty()) {
                response["llmux_partial_usage"] = partial;
            }
        }
        response
    }
    fn emit(&mut self, out: &mut Vec<u8>, kind: &'static str, mut data: Value) {
        if let Some(item) = data.get_mut("item") {
            self.restore_name(item);
        }
        if matches!(
            kind,
            "response.output_text.delta" | "response.output_text.done"
        ) {
            data["logprobs"] = json!([]);
        }
        data["type"] = json!(kind);
        data["sequence_number"] = json!(self.sequence);
        self.sequence = self.sequence.saturating_add(1);
        out.extend_from_slice(format!("event: {kind}\ndata: {data}\n\n").as_bytes());
    }
    // Only the published prefix owns public indices. An ordinary call can
    // stream under its own index, but no sibling can pass an unvalidated call.
    fn publish_ready(&mut self, out: &mut Vec<u8>) {
        while !matches!(self.arguments, ArgumentDelivery::Streaming(_)) {
            let Some(item) = self.output.get(self.published) else {
                break;
            };
            let index = self.published;
            let completed = item["status"] == "completed";
            if item["type"] == "function_call" && !completed {
                // Search and custom tools change type at stop. Their JSON
                // wrappers must never be advertised as ordinary functions.
                if self.arguments != ArgumentDelivery::Ready
                    || item["status"] != "in_progress"
                    || (self.tool_search && item["name"] == "tool_search")
                    || item["name"]
                        .as_str()
                        .is_none_or(|n| self.custom.contains(n))
                {
                    break;
                }
                self.arguments = ArgumentDelivery::Streaming(index);
            }
            let mut start = item.clone();
            // Items waiting behind a tool can already contain deltas. Replay
            // the accumulated data once, after their own start, at release.
            let delta = match item["type"].as_str() {
                Some("function_call") => Some((
                    "response.function_call_arguments.delta",
                    std::mem::replace(&mut start["arguments"], json!("")),
                )),
                Some("message") => Some((
                    "response.output_text.delta",
                    std::mem::replace(&mut start["content"][0]["text"], json!("")),
                )),
                Some("reasoning") => {
                    start["summary"] = json!([]);
                    Some((
                        "response.reasoning_summary_text.delta",
                        item["summary"][0]["text"].clone(),
                    ))
                }
                _ => None,
            };
            if delta.is_some() {
                start["status"] = json!("in_progress");
            }
            self.published += 1;
            self.emit(
                out,
                "response.output_item.added",
                json!({"output_index":index,"item":start}),
            );
            if let Some((kind, Value::String(text))) = delta {
                if !text.is_empty() {
                    self.delta(out, index, kind, &text);
                }
            }
            if completed {
                self.close_item(out, index);
            }
        }
    }

    fn delta(&mut self, out: &mut Vec<u8>, index: usize, kind: &'static str, text: &str) {
        self.emit(out, kind, json!({"item_id":self.output[index]["id"],"output_index":index,"content_index":0,"summary_index":0,"delta":text}));
    }

    fn close_item(&mut self, out: &mut Vec<u8>, index: usize) {
        let item = &self.output[index];
        match item["type"].as_str() {
            Some("function_call") => self.emit(out,"response.function_call_arguments.done",json!({"item_id":item["id"],"output_index":index,"arguments":item["arguments"]})),
            Some("message") => self.emit(out,"response.output_text.done",json!({"item_id":item["id"],"output_index":index,"content_index":0,"text":item["content"][0]["text"]})),
            _ => {}
        }
        // An indexed text block may still be waiting for its phase. Finish
        // payloads immediately but keep item snapshots in public output order.
        while self.closed < self.published {
            let status = &self.output[self.closed]["status"];
            if status != "completed" {
                if !self.done {
                    break;
                }
                // A cap can release completed siblings past an interrupted slot.
                self.closed += 1;
                continue;
            }
            self.emit(
                out,
                "response.output_item.done",
                json!({"output_index":self.closed,"item":self.output[self.closed]}),
            );
            self.closed += 1;
        }
    }

    /// Give a stopped call its final input under the client's own tool type.
    fn finish_call(&mut self, out: &mut Vec<u8>, index: usize, args: Value) {
        if self.done {
            return; // An earlier call failed the turn and dropped this one.
        }
        let item = &mut self.output[index];
        let mut snapshot = None;
        if self.tool_search && item["name"] == "tool_search" {
            item["type"] = json!("tool_search_call");
            item["arguments"] = args;
            item["execution"] = json!("client");
        } else if item["name"]
            .as_str()
            .is_some_and(|n| self.custom.contains(n))
        {
            let Some(input) = args["input"].as_str() else {
                self.fail(out, "malformed custom tool input from Claude SDK");
                return;
            };
            item["type"] = json!("custom_tool_call");
            item["input"] = json!(input);
            if let Some(fields) = item.as_object_mut() {
                fields.remove("arguments");
            }
        } else if item["arguments"] == "" {
            let text = args.to_string();
            item["arguments"] = json!(text);
            snapshot = Some(text);
        }
        self.finish_item(out, index, snapshot);
    }

    fn finish_item(&mut self, out: &mut Vec<u8>, index: usize, snapshot: Option<String>) {
        self.output[index]["status"] = json!("completed");
        if self.arguments == ArgumentDelivery::Streaming(index) {
            self.arguments = ArgumentDelivery::Ready;
        }
        if index < self.published {
            if let Some(text) = snapshot {
                self.delta(out, index, "response.function_call_arguments.delta", &text);
            }
            self.close_item(out, index);
        }
        self.publish_ready(out);
    }

    fn finish_pending(&mut self, out: &mut Vec<u8>, capped: bool) {
        self.done = true;
        if let ArgumentDelivery::Streaming(index) = self.arguments {
            // Never renumber an announced item or emit either done event for
            // it. Even parseable bytes without a block stop aren't a call.
            self.output[index]["status"] = json!("incomplete");
            self.output[index]["arguments"] = json!("");
            self.arguments = ArgumentDelivery::Buffered;
        }
        // Only the unpublished suffix can be compacted. On a failure keep its
        // text but no calls. A confirmed cap can release closed siblings too.
        let pending = self.output.split_off(self.published);
        self.output.extend(pending.into_iter().filter(|item| {
            item.get("call_id").is_none() || (capped && item["status"] == "completed")
        }));
        self.publish_ready(out);
    }
    fn announce(&mut self, out: &mut Vec<u8>) {
        if !self.announced {
            self.announced = true;
            self.emit(
                out,
                "response.created",
                json!({"response":self.response("in_progress")}),
            );
        }
    }

    fn fail(&mut self, out: &mut Vec<u8>, message: &str) {
        self.fail_with(out, json!({"code":"server_error","message":message}));
    }

    /// The stream has no usable ending. An error event on the way explains
    /// it better than `message`.
    fn cut_off(&mut self, out: &mut Vec<u8>, message: &str) {
        match self.cause.take() {
            Some(cause) => self.fail_with(out, cause),
            None => self.fail(out, message),
        }
    }

    fn fail_with(&mut self, out: &mut Vec<u8>, error: Value) {
        if self.done {
            return;
        }
        self.announce(out);
        self.finish_pending(out, false);
        let mut response = self.response("failed");
        response["error"] = error;
        self.terminal = Some(response.clone());
        self.emit(out, "response.failed", json!({"response":response}));
    }
    /// Never expose a partial native data line: a synthetic failure appended
    /// to it would be part of that line, not a new event. A provider terminal
    /// restores plain passthrough, including duplicate terminals and `[DONE]`.
    fn native_frame(
        &mut self,
        frame: super::sse::EventFrame,
        boundary: &mut ResponseBoundary,
        out: &mut Vec<u8>,
    ) {
        if self.terminal.is_some() {
            return; // A locally generated failure already terminated this stream.
        }
        if self.done {
            out.extend_from_slice(&frame.wire);
            return;
        }
        let Ok(text) = frame.text() else {
            self.fail(out, "invalid UTF-8 in upstream event");
            return;
        };
        let v = match super::sse::decode_event(&text) {
            Ok(Some(v)) => v,
            Ok(None) => {
                if frame.complete {
                    if super::sse::event_data(&text).is_some() {
                        out.extend_from_slice(b": keepalive\n\n");
                    } else {
                        out.extend_from_slice(&frame.wire);
                    }
                }
                return;
            }
            Err(message) => {
                self.cut_off(out, message);
                return;
            }
        };
        if super::sse::native_error(&v) {
            // Relayed like any other event: the client knows which codes are
            // fatal, and the provider's own terminal usually follows.
            self.cause = Some(provider_error(&v));
        }
        if !boundary.accepts(&v, frame.complete) {
            return;
        }
        if !self.announced && v["type"] == "response.created" {
            let start = &v["response"];
            if let Some(id) = start["id"].as_str().filter(|id| !id.trim().is_empty()) {
                self.announced = true;
                self.id = id.to_owned();
                if let Some(at) = start["created_at"].as_u64() {
                    self.created_at = at;
                }
                if start["model"].is_string() {
                    self.model = start["model"].clone();
                }
            }
        }
        let terminal = super::sse::native_terminal(&v);
        if let (true, Some(Err(message))) = (self.announced, &terminal) {
            // The client already opened this turn. Relaying the event would
            // let it run calls from a completion the provider never confirmed.
            self.fail(out, message);
            return;
        }
        self.done = terminal.is_some();
        if let Some(n) = v["sequence_number"].as_u64() {
            self.sequence = self.sequence.max(n.saturating_add(1));
        }
        out.extend_from_slice(&frame.wire);
        if !frame.complete && self.announced {
            // At clean EOF only, finish the delimiter of a valid lifecycle
            // event. Bare terminal-only recordings retain their raw shape.
            if !frame.wire.ends_with(b"\n") {
                out.push(b'\n');
            }
            out.push(b'\n');
        }
    }

    fn event(&mut self, v: &Value, out: &mut Vec<u8>) {
        if self.done {
            return;
        }
        let update = match self.message_tools.observe(v) {
            Ok(update) => update,
            Err(message) => return self.fail(out, message),
        };
        let index = v["index"].as_u64().unwrap_or(0);
        match v["type"].as_str().unwrap_or("") {
            "message_start" => {
                self.tokens.update(&v["message"]["usage"]);
                self.announce(out);
            }
            "content_block_start" => {
                self.announce(out);
                let b = &v["content_block"];
                let id = format!("item_{}_{}", self.id, index);
                let item = match b["type"].as_str() {
                    Some("tool_use") => {
                        json!({"id":id,"type":"function_call","call_id":b["id"],"name":b["name"],"arguments":"","status":"in_progress"})
                    }
                    Some("thinking") => {
                        json!({"id":id,"type":"reasoning","summary":[],"status":"in_progress"})
                    }
                    Some("text") => {
                        let mut item = json!({"id":id,"type":"message","role":"assistant","content":[{"type":"output_text","text":b["text"].as_str().unwrap_or(""),"annotations":[]}],"status":"in_progress"});
                        if let Some(phase) = replay_phase(b, ResponsesFlavor::Grok) {
                            item["phase"] = json!(phase);
                        }
                        item
                    }
                    _ => return,
                };
                self.blocks.insert(index, self.output.len());
                self.output.push(item);
                self.publish_ready(out);
            }
            "content_block_delta" => {
                let Some(&index) = self.blocks.get(&index) else {
                    return;
                };
                let item = &mut self.output[index];
                if item["status"] != "in_progress" {
                    return;
                }
                let (kind, field, delta) = match v["delta"]["type"].as_str() {
                    Some("text_delta") if item["type"] == "message" => (
                        "response.output_text.delta",
                        "text",
                        v["delta"]["text"].as_str().unwrap_or(""),
                    ),
                    Some("input_json_delta") => {
                        let ToolUpdate::Fragment(part) = update else {
                            return;
                        };
                        ("response.function_call_arguments.delta", "arguments", part)
                    }
                    Some("thinking_delta") if item["type"] == "reasoning" => (
                        "response.reasoning_summary_text.delta",
                        "summary",
                        v["delta"]["thinking"].as_str().unwrap_or(""),
                    ),
                    _ => return,
                };
                let target = match field {
                    "text" => &mut item["content"][0]["text"],
                    "summary" => {
                        if item["summary"][0].is_null() {
                            item["summary"] = json!([{"type":"summary_text","text":""}]);
                        }
                        &mut item["summary"][0]["text"]
                    }
                    _ => &mut item["arguments"],
                };
                if let Value::String(text) = target {
                    text.push_str(delta);
                }
                if index < self.published {
                    self.delta(out, index, kind, delta);
                }
            }
            "content_block_stop" => {
                let Some(&index) = self.blocks.get(&index) else {
                    return;
                };
                let item = &mut self.output[index];
                if item["status"] != "in_progress" {
                    return;
                }
                if let ToolUpdate::Stop(input) = update {
                    let bytes = item["arguments"].as_str().unwrap_or("");
                    if input.is_blank(bytes) {
                        self.blank.push(index);
                        return;
                    }
                    let Some(args) = input.finish(bytes) else {
                        // Wait for message_stop: a confirmed cap can still release later calls.
                        item["status"] = json!("incomplete");
                        return;
                    };
                    self.finish_call(out, index, args);
                    return;
                }
                if item["type"] == "message" {
                    if let Some(phase) = replay_phase(v, ResponsesFlavor::Grok) {
                        item["phase"] = json!(phase);
                    }
                }
                self.finish_item(out, index, None);
            }
            "message_delta" => {
                let usage = &v["usage"];
                self.tokens.update(usage);
                self.reasoning = usage["llmux_reasoning_tokens"].as_u64().or(self.reasoning);
                self.reported_total = usage["llmux_total_tokens"].as_u64().or(self.reported_total);
                if let Some(reason) = v["delta"]["stop_reason"].as_str() {
                    self.truncated = match reason {
                        "max_tokens" => Some(Truncation::OutputCap),
                        "model_context_window_exceeded" => Some(Truncation::ContextWindow),
                        _ => None,
                    };
                    self.refused = reason == "refusal";
                    if reason == "tool_use" {
                        for index in std::mem::take(&mut self.blank) {
                            self.finish_call(out, index, json!({}));
                        }
                    }
                }
            }
            "message_stop" => {
                let truncated = self.truncated.is_some();
                if self.refused && !self.streaming {
                    // Nothing was sent yet, so even a finished call can go.
                    self.output.retain(|item| item.get("call_id").is_none());
                    (self.published, self.closed) = (0, 0);
                    self.arguments = ArgumentDelivery::Buffered;
                }
                if self.closed < self.output.len() && !truncated && !self.refused {
                    self.fail(out, "unfinished content block in completed response");
                    return;
                }
                self.finish_pending(out, truncated);
                let (status, kind) = if truncated {
                    ("incomplete", "response.incomplete")
                } else {
                    ("completed", "response.completed")
                };
                let response = self.response(status);
                self.terminal = Some(response.clone());
                self.emit(out, kind, json!({"response":response}));
            }
            "error" => {
                let message = v["error"]["message"].as_str().unwrap_or("upstream error");
                let code = error_code(message).unwrap_or("server_error");
                self.fail_with(out, json!({"code":code,"message":message}));
            }
            _ => {}
        }
    }
}

/// Per-request capture at the actual client protocol boundary. The upstream
/// leg is the SDK transport (Messages SSE) or native provider Responses SSE.
pub struct Capture {
    pub path: std::path::PathBuf,
    pub id: u64,
    pub group: Option<String>,
    pub model: Option<String>,
    pub account: Option<String>,
    /// Pool of the lane `account` was leased from (`.prd/28`).
    pub pool: Option<String>,
    pub started: std::time::Instant,
    pub request: Bytes,
    pub request_headers: Vec<(String, String)>,
    pub max_body: usize,
    pub upstream: Option<super::raw_io::UpstreamRaw>,
}
impl Capture {
    pub(crate) fn finish(
        self,
        status: StatusCode,
        upstream: &super::sse::RawCapture,
        output: &super::sse::RawCapture,
        headers: &http::HeaderMap,
    ) {
        let mut upstream_meta = self.upstream;
        if let Some(meta) = &mut upstream_meta {
            meta.response_body = Some(super::raw_io::bounded_body_streamed(
                upstream.bytes(),
                upstream.total(),
            ));
        }
        super::raw_io::capture_streamed(
            Some(&self.path),
            self.id,
            self.group,
            self.model,
            self.account,
            self.pool,
            Some(status.as_u16()),
            Some(u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)),
            &self.request,
            output.bytes(),
            output.total(),
            self.max_body,
            Some(self.request_headers),
            Some(super::forward::redacted_header_pairs(headers)),
            upstream_meta,
        );
    }
}

/// The relay owns measurements and the lease. This adapter reports a failed
/// conversion separately, without inferring usage from the public envelope.
pub async fn adapt(mut response: Response, request: Value, capture: Option<Capture>) -> Response {
    if !response.status().is_success() {
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap_or_default();
        let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        let detail = v
            .pointer("/error/message")
            .and_then(Value::as_str)
            .or_else(|| v["detail"].as_str())
            .or_else(|| v["message"].as_str())
            .unwrap_or("llmux upstream failure");
        let detail = super::logging::mask_credentials(detail);
        let body = error_body(&detail, v.pointer("/error/code").and_then(Value::as_str));
        let mut out = error_reply(status, body.clone());
        if let Some(capture) = capture {
            let mut raw = super::sse::RawCapture::new(capture.max_body);
            raw.push(&bytes);
            let mut output = super::sse::RawCapture::new(capture.max_body);
            output.push(body.as_bytes());
            capture.finish(status, &raw, &output, out.headers());
        }
        if let Some(retry) = headers.get(header::RETRY_AFTER) {
            out.headers_mut().insert(header::RETRY_AFTER, retry.clone());
        }
        return out;
    }
    let mut headers = response.headers().clone();
    headers.remove(header::CONTENT_LENGTH);
    let streaming = request["stream"].as_bool().unwrap_or(false);
    let served = response.extensions_mut().remove::<BackendGroup>();
    let native = served == Some(BackendGroup::Codex);
    let delivery = response
        .extensions_mut()
        .remove::<super::forward::ReturnActivity>();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    let mut stream = response.into_body().into_data_stream();
    let mut capture_headers = headers.clone();
    capture_headers.insert(
        header::CONTENT_TYPE,
        http::HeaderValue::from_static(if streaming {
            "text/event-stream"
        } else {
            "application/json"
        }),
    );
    let task = tokio::spawn(async move {
        let capture_limit = capture.as_ref().map(|c| c.max_body).unwrap_or(0);
        let mut upstream_capture = super::sse::RawCapture::new(capture_limit);
        let mut output_capture = super::sse::RawCapture::new(capture_limit);
        let mut buffer = EventBuffer::default();
        let mut converter = Converter::new(&request, served);
        let mut terminal = None;
        let mut native_items = BTreeMap::<u64, Value>::new();
        let mut boundary = ResponseBoundary::default();
        loop {
            let next = tokio::select! { _=tx.closed()=>break, next=stream.next()=>next };
            let (chunk, eof, reset) = match next {
                Some(Ok(chunk)) => {
                    upstream_capture.push(&chunk);
                    (chunk, false, false)
                }
                Some(Err(_)) => (Bytes::new(), true, true),
                None => (Bytes::new(), true, false),
            };
            let mut out = Vec::new();
            for frame in buffer.frames(&chunk, eof) {
                // A transport error can resolve the last CR, but can't
                // confirm an unfinished record, even if its JSON parses.
                if reset && !frame.complete {
                    break;
                }
                if native && streaming {
                    converter.native_frame(frame, &mut boundary, &mut out);
                    continue;
                }
                // JSON delivery and metering both take the first terminal.
                if terminal.is_some() {
                    break;
                }
                let v = match frame.decode() {
                    Ok(Some(v)) => v,
                    Ok(None) => continue,
                    Err(message) => {
                        converter.cut_off(&mut out, message);
                        terminal = converter.terminal.take();
                        break;
                    }
                };
                if native {
                    if super::sse::native_error(&v) {
                        converter.cause = Some(provider_error(&v));
                        continue;
                    }
                    if !boundary.accepts(&v, frame.complete) {
                        break;
                    }
                    if v["type"] == "response.output_item.done" && v["item"].is_object() {
                        let index = v["output_index"]
                            .as_u64()
                            .unwrap_or(native_items.len() as u64);
                        native_items.insert(index, v["item"].clone());
                    }
                    if let Some(result) = super::sse::native_terminal(&v) {
                        let mut response = match result {
                            Ok(response) => response.clone(),
                            Err(message) => {
                                terminal = Some(
                                    json!({"status":"failed", "error":{"type":"server_error","message":message}}),
                                );
                                break;
                            }
                        };
                        if v["type"] == "response.failed" {
                            response["status"] = json!("failed");
                        }
                        if response
                            .get("output")
                            .is_none_or(|o| o.as_array().is_none_or(Vec::is_empty))
                            && !native_items.is_empty()
                        {
                            response["output"] = json!(native_items.values().collect::<Vec<_>>());
                        }
                        terminal = Some(response);
                    }
                } else if frame.complete {
                    converter.event(&v, &mut out);
                    if converter.done {
                        terminal = converter.terminal.clone();
                    }
                }
            }
            if streaming && !out.is_empty() {
                output_capture.push(&out);
                if tx.send(Ok(Bytes::from(out))).await.is_err() {
                    break;
                }
            }
            if eof {
                break;
            }
        }
        // A native stream relays provider terminals directly, without a
        // buffered terminal. Only a locally generated failure sets its slot.
        // The codex client hangs up on an error it knows, so a closed channel
        // excuses the missing terminal only if no error event came first.
        let failed = if native && streaming {
            converter.terminal.is_some()
                || (!converter.done && (converter.cause.is_some() || !tx.is_closed()))
        } else {
            terminal
                .as_ref()
                .map_or_else(|| !tx.is_closed(), super::sse::response_failed)
        };
        if let Some(delivery) = delivery.filter(|_| failed) {
            delivery.failed(if streaming {
                StatusCode::OK
            } else {
                StatusCode::BAD_GATEWAY
            });
        }
        if streaming {
            if !converter.done && !tx.is_closed() {
                let mut out = Vec::new();
                converter.cut_off(&mut out, CUT_OFF);
                output_capture.push(&out);
                let _ = tx.send(Ok(Bytes::from(out))).await;
            }
        } else {
            // Without a terminal this is an error envelope, not a synthetic
            // response with a new ID, empty usage and the request tools.
            let result = terminal.unwrap_or_else(|| {
                let mut error = converter
                    .cause
                    .take()
                    .unwrap_or_else(|| json!({"message":CUT_OFF}));
                error["type"] = json!("server_error");
                json!({"error":error})
            });
            let data = result.to_string();
            output_capture.push(data.as_bytes());
            let _ = tx.send(Ok(Bytes::from(data))).await;
        }
        if let Some(capture) = capture {
            capture.finish(
                if !streaming && failed {
                    StatusCode::BAD_GATEWAY
                } else {
                    StatusCode::OK
                },
                &upstream_capture,
                &output_capture,
                &capture_headers,
            );
        }
    });
    let body = Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx));
    if streaming {
        let mut out = Response::new(body);
        *out.headers_mut() = headers;
        out.headers_mut().insert(
            header::CONTENT_TYPE,
            http::HeaderValue::from_static("text/event-stream"),
        );
        out
    } else {
        let data = axum::body::to_bytes(body, 64 * 1024 * 1024)
            .await
            .unwrap_or_default();
        let _ = task.await;
        let value: Value = serde_json::from_slice(&data).unwrap_or(Value::Null);
        let mut out = Response::new(Body::from(data));
        *out.headers_mut() = headers;
        out.headers_mut().insert(
            header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        if super::sse::response_failed(&value) {
            *out.status_mut() = StatusCode::BAD_GATEWAY;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn full_tool_history_preserves_roles_and_custom_input() {
        let v = json!({"model":"opus","instructions":"system","input":[{"role":"developer","content":"dev"},{"role":"user","content":"change"},{"type":"custom_tool_call","call_id":"c1","name":"apply_patch","input":"*** patch"},{"type":"custom_tool_call_output","call_id":"c1","output":"ok"}],"tools":[{"type":"custom","name":"apply_patch"}]});
        let m = messages_request(&v).unwrap();
        assert_eq!(m["system"].as_array().unwrap().len(), 2);
        assert_eq!(
            m["messages"][1]["content"][0]["input"]["input"],
            "*** patch"
        );
        assert_eq!(m["messages"][2]["content"][0]["tool_use_id"], "c1");
    }
    #[test]
    fn persistent_effort_is_accepted_in_both_spellings() {
        // A native Codex client sends Persistent as `disabled` (#349).
        for effort in ["persistent", "disabled"] {
            let body = format!(
                r#"{{"model":"gpt-6.3-astra","input":"hi","reasoning":{{"effort":"{effort}"}}}}"#
            );
            assert!(validate(body.as_bytes()).is_ok(), "{effort}");
        }
        assert!(
            validate(br#"{"model":"sol","input":"hi","reasoning":{"effort":"forever"}}"#).is_err()
        );
    }
    #[test]
    fn persistent_becomes_max_for_backends_reached_through_messages() {
        // Claude, OpenRouter, Grok and Gemini on the Responses ingress go
        // through this translation; none has Codex's persistent mode.
        for effort in ["persistent", "disabled"] {
            let v = json!({"model":"opus","input":"hi","reasoning":{"effort":effort}});
            let m = messages_request(&v).unwrap();
            assert_eq!(m["output_config"]["effort"], "max", "{effort}");
        }
        let v = json!({"model":"opus","input":"hi","reasoning":{"effort":"high"}});
        assert_eq!(
            messages_request(&v).unwrap()["output_config"]["effort"],
            "high"
        );
    }
    #[test]
    fn translated_json_object_is_not_plain_text_or_an_sdk_schema() {
        for served in [
            BackendGroup::Claude,
            BackendGroup::Grok,
            BackendGroup::Gemini,
            BackendGroup::OpenRouter,
        ] {
            let mut v = json!({"model":"opus","input":"JSON","max_output_tokens":32,
                "text":{"format":{"type":"json_object"}}});
            let translated = translate(&v, served).unwrap();
            assert_eq!(
                translated.report.omitted_fields,
                ["text.format"],
                "{served}"
            );
            assert_eq!(translated.report.warnings, ["text.format"], "{served}");
            assert!(translated.body.get("_llmux_output_format").is_none());
            assert!(translated.body.pointer("/output_config/format").is_none());
            assert_eq!(translated.body["max_tokens"], 32);
            v["text"]["format"]["type"] = json!("text");
            assert!(translate(&v, served).unwrap().report.is_empty());
            for bad in [
                json!({}),
                json!(null),
                json!({"type":"yaml"}),
                json!({"type":"json_schema"}),
            ] {
                v["text"]["format"] = bad;
                assert!(validate(v.to_string().as_bytes()).is_err());
                assert!(translate(&v, served).is_err());
            }
        }
    }

    #[test]
    fn stored_history_is_never_silently_lost() {
        assert!(validate(br#"{"model":"sol","input":"hi","previous_response_id":"r1"}"#).is_err());
    }
    fn messages_sse(events: &[Value]) -> Response {
        let body = events
            .iter()
            .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
            .collect::<String>();
        let mut response = Response::new(Body::from(body));
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            http::HeaderValue::from_static("text/event-stream"),
        );
        response
    }
    async fn stream_bytes(native: bool, input: &[u8], width: usize, reset: bool) -> Bytes {
        let mut chunks = input
            .chunks(width)
            .map(|s| Ok(Bytes::copy_from_slice(s)))
            .collect::<Vec<_>>();
        if reset {
            chunks.push(Err(std::io::Error::other("disconnected")));
        }
        let mut res = Response::new(Body::from_stream(tokio_stream::iter(chunks)));
        if native {
            res.extensions_mut().insert(BackendGroup::Codex);
        }
        let out = adapt(res, json!({"model":"alias", "stream":true}), None).await;
        axum::body::to_bytes(out.into_body(), 16_384).await.unwrap()
    }

    fn assert_failed_stream(bytes: &[u8]) -> Vec<Value> {
        let text = std::str::from_utf8(bytes)
            .unwrap()
            .replace("\r\n", "\n")
            .replace('\r', "\n");
        assert!(text.ends_with("\n\n"));
        let frames: Vec<_> = text
            .split("\n\n")
            .filter_map(super::super::sse::event_data)
            .map(|d| serde_json::from_str::<Value>(&d).unwrap())
            .collect();
        assert_eq!(frames.len(), 2, "{text}");
        assert_eq!(frames[0]["type"], "response.created");
        assert_eq!(frames[1]["type"], "response.failed");
        assert_eq!(frames[1]["response"]["status"], "failed");
        assert!(frames[1]["response"]["usage"].is_null());
        assert_eq!(frames[1]["response"]["output"], json!([]));
        assert!(frames[0]["response"]["id"].is_string());
        assert_eq!(frames[0]["response"]["id"], frames[1]["response"]["id"]);
        assert_eq!(
            frames[0]["sequence_number"].as_u64().unwrap() + 1,
            frames[1]["sequence_number"]
        );
        frames
    }

    #[tokio::test]
    async fn early_stream_failure_has_one_lifecycle_on_both_routes() {
        for native in [true, false] {
            for input in [
                "",
                ": ping\n\n",
                "data: {\"type\":\"response.cre",
                "data: [DONE]\n\n",
                "event: error\ndata: {\"type\":\"error\",\"message\":\"down\"}\n\n",
                "event: error\ndata: {\"type\":\"error\",\"error\":{\"message\":\"down\"}}\n\n",
            ] {
                let output = stream_bytes(native, input.as_bytes(), 3, false).await;
                // A native error event arrives as sent, before the lifecycle.
                let relayed = native && input.starts_with("event: error");
                let output = &output[if relayed { input.len() } else { 0 }..];
                let frames = assert_failed_stream(output);
                assert_eq!(frames[0]["sequence_number"], 0);
            }
        }
    }

    #[tokio::test]
    async fn native_truncated_record_cannot_swallow_a_failure() {
        for ending in ["\n", "\r\n", "\r"] {
            let first = format!("data: {{\"type\":\"response.created\",\"sequence_number\":6,\"response\":{{\"id\":\"resp_kept\"}}}}{ending}{ending}");
            for tail in [
                b"data: {\"delta\":\"broken".as_slice(),
                b"data: {\"delta\":\"\xed\x95",
                b"data: [DONE]\n\n",
                b"data: {\"type\":\"response.function_call_arguments.done\",\"arguments\":\"{}\"}",
            ] {
                let wire = [first.as_bytes(), tail].concat();
                for reset in [false, true] {
                    for width in [1, 7, wire.len()] {
                        let bytes = stream_bytes(true, &wire, width, reset).await;
                        assert!(bytes.starts_with(first.as_bytes()));
                        let frames = assert_failed_stream(&bytes);
                        assert_eq!(frames[1]["response"]["id"], "resp_kept");
                        assert_eq!(frames[1]["sequence_number"], 7);
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn native_heartbeats_do_not_hide_the_terminal_or_repair_invalid_eof() {
        let first = "data: {\"type\":\"response.created\",\"sequence_number\":0,\"response\":{\"id\":\"r\"}}\n\n";
        let last = "data: {\"type\":\"response.completed\",\"sequence_number\":1,\"response\":{\"id\":\"r\",\"status\":\"completed\"}}\n\n";
        for ping in [
            "data:\n\n",
            "event: ping\ndata: ping\n\n",
            "event:heartbeat\rdata: alive\r\r",
            "event: earlier\nevent: ping\ndata: idle\n\n",
        ] {
            let input = format!("{first}{ping}{last}");
            let output = stream_bytes(true, input.as_bytes(), 1, false).await;
            let events = EventBuffer::default().push(&output);
            let records: Vec<_> = events
                .iter()
                .filter_map(|event| super::super::sse::event_data(event))
                .collect();
            assert_eq!(records.len(), 2);
            assert!(output.starts_with(first.as_bytes()) && output.ends_with(last.as_bytes()));
        }
        for response in [
            json!({"id":"r", "status":"in_progress"}),
            json!({"id":"other", "status":"completed"}),
            json!({"id":"r", "status":"incomplete"}),
            json!({"id":"r", "status":"completed", "output":{}}),
            json!({"id":"r", "status":"completed", "error":{"message":"failed"}}),
            json!({"id":"r", "status":"completed", "output":[{"type":"function_call","arguments":"{}","status":"in_progress"}]}),
        ] {
            let tail =
                json!({"type":"response.completed", "response":response, "sequence_number":1});
            let wire = format!("{first}data: {tail}");
            assert_failed_stream(&stream_bytes(true, wire.as_bytes(), 3, false).await);
        }
    }

    #[tokio::test]
    async fn native_completed_frames_keep_bytes_and_only_repair_an_announced_eof() {
        let first = "data: {\"type\":\"response.created\",\"sequence_number\":0,\"response\":{\"id\":\"r\"}}\n\n";
        let last = "data: {\"type\":\"response.completed\",\"sequence_number\":1,\"response\":{\"id\":\"r\",\"status\":\"completed\"}}";
        for ending in ["\n\n", "\r\n\r\n", "\r\r", "\r\n\n", "\n\r\n"] {
            let wire = format!(": ping{ending}{first}{last}{ending}");
            for width in [1, 7, wire.len()] {
                assert_eq!(
                    stream_bytes(true, wire.as_bytes(), width, false).await,
                    wire.as_bytes()
                );
            }
        }
        for tail in ["", "\r", "\n", "\r\n"] {
            let wire = format!("{first}{last}{tail}");
            let bytes = stream_bytes(true, wire.as_bytes(), 1, false).await;
            assert!(bytes.starts_with(wire.as_bytes()));
            let mut buf = EventBuffer::default();
            let events = buf.push(&bytes);
            assert_eq!(events.len(), 2);
            assert_eq!(events[1], last);
            assert!(buf.take_remainder().is_none());
            assert_failed_stream(&stream_bytes(true, wire.as_bytes(), 3, true).await);
        }
        assert_eq!(
            stream_bytes(true, last.as_bytes(), 7, false).await,
            last.as_bytes()
        );
    }

    #[tokio::test]
    async fn native_interruption_keeps_the_announced_response_identity_and_sequence() {
        let created = json!({"type":"response.created","sequence_number":0,
            "response":{"id":"resp_announced","created_at":42,"model":"served"}});
        for last in [
            json!({"type":"response.output_text.delta","sequence_number":7,"delta":"partial"}),
            json!({"type":"error","sequence_number":7,"message":"unavailable"}),
            json!({"type":"response.in_progress","sequence_number":7,"response":{"id":"conflict"}}),
        ] {
            let mut res = messages_sse(&[created.clone(), last.clone()]);
            res.extensions_mut().insert(BackendGroup::Codex);
            let out = adapt(res, json!({"model":"alias", "stream":true}), None).await;
            let bytes = axum::body::to_bytes(out.into_body(), 8192).await.unwrap();
            let events: Vec<_> = std::str::from_utf8(&bytes)
                .unwrap()
                .split("\n\n")
                .filter_map(super::super::sse::event_json)
                .collect();
            assert_eq!(events.len(), 3);
            assert_eq!(events[..2], [created.clone(), last]);
            let failed = &events[2];
            assert_eq!(failed["type"], "response.failed");
            assert_eq!(failed["response"]["id"], "resp_announced");
            assert_eq!(failed["response"]["created_at"], 42);
            assert_eq!(failed["response"]["model"], "served");
            assert_eq!(failed["sequence_number"], 8);
            assert!(failed["response"]["usage"].is_null());
        }
    }

    #[tokio::test]
    async fn damaged_argument_record_cannot_be_skipped_between_valid_deltas() {
        let start = json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"cut","name":"inspect","input":{}}});
        let delta = |s: &str| json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":s}});
        let body = format!("data: {start}\n\ndata: {}\n\ndata: {{\n\ndata: {}\n\ndata: {{\"type\":\"content_block_stop\",\"index\":1}}\n\ndata: {{\"type\":\"message_stop\"}}\n\n",delta("{"),delta("}"));
        for stream in [false, true] {
            let response = adapt(
                Response::new(Body::from(body.clone())),
                json!({"model":"alias","stream":stream}),
                None,
            )
            .await;
            let bytes = axum::body::to_bytes(response.into_body(), 16384)
                .await
                .unwrap();
            let text = std::str::from_utf8(&bytes).unwrap();
            assert!(!text.contains("\"cut\"") && text.contains("\"failed\""));
        }
    }

    /// The codex client stops only on error codes it knows and reads on past
    /// the others, so an error event must not end the turn here.
    #[tokio::test]
    async fn native_error_events_leave_the_outcome_to_the_provider() {
        let created = json!({"type":"response.created","sequence_number":0,"response":{"id":"r"}});
        let error = |code: &str| {
            json!({"type":"error","sequence_number":1,
                "error":{"type":"invalid_request_error","code":code,"message":"too long"}})
        };
        let failed = json!({"type":"response.failed","sequence_number":2,"response":{"id":"r",
            "status":"failed","error":{"code":"context_length_exceeded","message":"too long"}}});
        let completed = json!({"type":"response.completed","sequence_number":2,"response":{"id":"r",
            "status":"completed","output":[]}});
        for (notice, last) in [
            (error("context_length_exceeded"), Some(&failed)),
            (error("new_notice"), Some(&completed)),
            (error("context_length_exceeded"), None),
        ] {
            let mut events = vec![created.clone(), notice];
            events.extend(last.cloned());
            let wire: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
            for (stream, done) in [(true, false), (false, false), (true, true), (false, true)] {
                let sent = format!("{wire}{}", if done { "data: [DONE]\n\n" } else { "" });
                let mut res = Response::new(Body::from(sent.clone()));
                res.extensions_mut().insert(BackendGroup::Codex);
                let out = adapt(res, json!({"model":"m","stream":stream}), None).await;
                let status = out.status();
                let bytes = axum::body::to_bytes(out.into_body(), 8192).await.unwrap();
                let body = std::str::from_utf8(&bytes).unwrap();
                if let Some(last) = last {
                    if stream {
                        assert_eq!(body, sent);
                    } else {
                        let reply: Value = serde_json::from_str(body).unwrap();
                        assert_eq!(reply, last["response"]);
                        assert_eq!(status.is_success(), last == &completed);
                    }
                    continue;
                }
                // Without a terminal the notice is the best explanation left.
                let cause = if stream {
                    let rest = body.strip_prefix(wire.as_str()).expect("relayed as sent");
                    let end = super::super::sse::event_json(rest).unwrap();
                    assert_eq!(end["type"], "response.failed");
                    assert_eq!(end["sequence_number"], 2);
                    end["response"]["error"].clone()
                } else {
                    assert_eq!(status, StatusCode::BAD_GATEWAY);
                    serde_json::from_str::<Value>(body).unwrap()["error"].clone()
                };
                assert_eq!(
                    body.matches("response.failed").count(),
                    usize::from(stream) * 2
                );
                assert_eq!(cause["code"], "context_length_exceeded");
                assert_eq!(cause["message"], "too long");
            }
        }
    }

    /// Claude opens every call with `{}` and an empty fragment. A call without
    /// arguments and one cut before its first argument differ only in the
    /// stop reason.
    #[tokio::test]
    async fn blank_arguments_run_only_when_the_turn_ends_for_a_tool() {
        for (reason, runs) in [
            ("tool_use", true),
            ("max_tokens", false),
            ("refusal", false),
        ] {
            let events = [
                json!({"type":"message_start","message":{"usage":{"input_tokens":3}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"Checking."}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t","name":"list_tasks","input":{}}}),
                json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":""}}),
                json!({"type":"content_block_stop","index":1}),
                json!({"type":"message_delta","delta":{"stop_reason":reason},"usage":{"output_tokens":4}}),
                json!({"type":"message_stop"}),
            ];
            for stream in [true, false] {
                let out = adapt(
                    messages_sse(&events),
                    json!({"model":"m","stream":stream}),
                    None,
                )
                .await;
                assert_eq!(out.status(), StatusCode::OK, "{reason}");
                let bytes = axum::body::to_bytes(out.into_body(), 16384).await.unwrap();
                let body = std::str::from_utf8(&bytes).unwrap();
                let response = if stream {
                    assert_eq!(
                        body.contains("function_call_arguments.done"),
                        runs,
                        "{body}"
                    );
                    let last = body.trim_end().rsplit("\n\n").next().unwrap();
                    super::super::sse::event_json(last).unwrap()["response"].clone()
                } else {
                    serde_json::from_str(body).unwrap()
                };
                assert_ne!(response["status"], "failed", "{reason}: {response}");
                assert_eq!(response["output"][0]["content"][0]["text"], "Checking.");
                assert_eq!(response["usage"]["total_tokens"], 7);
                let done: Vec<_> = response["output"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|i| i["type"] == "function_call" && i["status"] == "completed")
                    .collect();
                assert_eq!(done.len(), usize::from(runs), "{reason}: {response}");
                if runs {
                    assert_eq!(done[0]["arguments"], "{}");
                }
            }
        }
    }

    /// The first of two waiting calls can fail the turn, which drops the second.
    #[tokio::test]
    async fn a_failed_blank_call_ends_the_turn_once() {
        let mut events = vec![json!({"type":"message_start","message":{"usage":{}}})];
        for (i, name) in ["apply_patch", "list_tasks"].iter().enumerate() {
            events.extend([
                json!({"type":"content_block_start","index":i,"content_block":{"type":"tool_use","id":name,"name":name,"input":{}}}),
                json!({"type":"content_block_stop","index":i}),
            ]);
        }
        events.extend([
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":4}}),
            json!({"type":"message_stop"}),
        ]);
        let tools = json!([{"type":"custom","name":"apply_patch"},
            {"type":"function","name":"list_tasks","parameters":{"type":"object"}}]);
        for stream in [true, false] {
            let request = json!({"model":"m","stream":stream,"tools":tools});
            let out = adapt(messages_sse(&events), request, None).await;
            assert_eq!(out.status().is_success(), stream);
            let bytes = axum::body::to_bytes(out.into_body(), 16384).await.unwrap();
            let body = std::str::from_utf8(&bytes).unwrap();
            assert!(body.contains("malformed custom tool input"), "{body}");
            let endings = body.matches("event: response.failed").count();
            assert_eq!(endings, usize::from(stream), "{body}");
        }
    }

    #[tokio::test]
    async fn a_refused_request_keeps_its_code() {
        for (error, code) in [
            (
                json!({"code":"context_length_exceeded","message":"Too big."}),
                json!("context_length_exceeded"),
            ),
            (
                json!({"message":"Prompt is too long."}),
                json!("context_length_exceeded"),
            ),
            (json!({"message":"Bad tool."}), Value::Null),
        ] {
            let mut refusal = Response::new(Body::from(json!({"error":error}).to_string()));
            *refusal.status_mut() = StatusCode::BAD_REQUEST;
            let out = adapt(refusal, json!({"model":"m"}), None).await;
            assert_eq!(out.status(), StatusCode::BAD_REQUEST);
            let bytes = axum::body::to_bytes(out.into_body(), 4096).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["error"]["message"], error["message"]);
            assert_eq!(body["error"]["code"], code);
        }
    }

    /// A refusal can follow a finished call or cut one short. Neither may run.
    #[tokio::test]
    async fn a_refusal_ends_the_turn_without_its_calls() {
        for arguments in ["{\"path\":\"a\"}", "{\"path\":"] {
            let events = [
                json!({"type":"message_start","message":{"usage":{"input_tokens":3}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"I can't."}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t","name":"read","input":{}}}),
                json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":arguments}}),
                json!({"type":"content_block_stop","index":1}),
                json!({"type":"message_delta","delta":{"stop_reason":"refusal"},"usage":{"output_tokens":4}}),
                json!({"type":"message_stop"}),
            ];
            let out = adapt(messages_sse(&events), json!({"model":"m"}), None).await;
            assert_eq!(out.status(), StatusCode::OK, "{arguments}");
            let bytes = axum::body::to_bytes(out.into_body(), 16384).await.unwrap();
            let response: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(response["status"], "completed");
            assert_eq!(
                response["output"].as_array().unwrap().len(),
                1,
                "{response}"
            );
            assert_eq!(response["output"][0]["content"][0]["text"], "I can't.");
            assert_eq!(response["usage"]["total_tokens"], 7);
        }
    }

    #[tokio::test]
    async fn native_json_distinguishes_a_bare_error_from_a_failed_response() {
        let failure = json!({
            "id":"resp_provider", "status":"failed", "output":[],
            "error":{"code":"server_error","message":"failed"},
            "usage":{"input_tokens":23,"output_tokens":7,"total_tokens":30}
        });
        for (event, expected) in [
            (
                json!({"type":"error","message":"not a Response"}),
                json!({"error":{"type":"server_error","code":"server_error","message":"not a Response"}}),
            ),
            (
                json!({"type":"response.failed","response":failure}),
                failure,
            ),
        ] {
            let mut res = Response::new(Body::from(format!("data: {event}\n\n")));
            res.extensions_mut().insert(BackendGroup::Codex);
            let request = json!({"model":"astra","stream":false,
                "tools":[{"type":"function","name":"private_tool"}]});
            let out = adapt(res, request, None).await;
            assert_eq!(out.status(), StatusCode::BAD_GATEWAY);
            let body = axum::body::to_bytes(out.into_body(), 4096).await.unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn framed_nonterminal_status_cannot_complete_an_announced_stream() {
        let first = json!({"type":"response.created","sequence_number":0,"response":{"id":"r","status":"in_progress"}});
        for status in ["in_progress", "queued"] {
            let bad = json!({"type":"response.completed","sequence_number":1,"response":{"id":"r","status":status,"output":[{"type":"function_call","call_id":"early","name":"inspect","arguments":"{}"}]}});
            let wire = format!("data: {first}\n\ndata: {bad}\n\n");
            let frames = assert_failed_stream(&stream_bytes(true, wire.as_bytes(), 3, false).await);
            assert_eq!(frames[1]["response"]["id"], "r");
        }
    }

    #[tokio::test]
    async fn messages_context_exhaustion_keeps_partial_output_and_counts() {
        let events = [
            json!({"type":"message_start","message":{"usage":{"input_tokens":13}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"partial"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"model_context_window_exceeded"},"usage":{"output_tokens":7}}),
            json!({"type":"message_stop"}),
        ];
        for stream in [false, true] {
            let r = adapt(
                messages_sse(&events),
                json!({"stream":stream,"model":"m"}),
                None,
            )
            .await;
            let bytes = axum::body::to_bytes(r.into_body(), 16384).await.unwrap();
            let body = if stream {
                let last = std::str::from_utf8(&bytes)
                    .unwrap()
                    .lines()
                    .filter_map(|s| s.strip_prefix("data: "))
                    .next_back()
                    .unwrap();
                let last: Value = serde_json::from_str(last).unwrap();
                assert_eq!(last["type"], "response.incomplete");
                last["response"].clone()
            } else {
                serde_json::from_slice(&bytes).unwrap()
            };
            assert_eq!(body["status"], "incomplete");
            assert_eq!(body["output"][0]["content"][0]["text"], "partial");
            assert_eq!(body["usage"]["total_tokens"], 20);
            assert_eq!(body["llmux_stop_reason"], "model_context_window_exceeded");
            assert!(body["incomplete_details"].is_null());
        }
    }

    #[tokio::test]
    async fn native_bad_record_cannot_be_overruled_by_a_later_completion() {
        let first = r#"data: {"type":"response.created","sequence_number":0,"response":{"id":"r","status":"in_progress"}}"#;
        for opening in [first.to_owned(), first.replace("in_progress", "completed")] {
            let bytes = stream_bytes(true, opening.as_bytes(), 1, false).await;
            assert_failed_stream(&bytes);
        }
        let last = r#"data: {"type":"response.completed","sequence_number":2,"response":{"id":"r","status":"completed","output":[{"type":"function_call","call_id":"late","arguments":"{}"}]}}"#;
        for bad in ["data: [DONE]", "data: {"] {
            let wire = format!("{first}\n\n{bad}\n\n{last}\n\n");
            let bytes = stream_bytes(true, wire.as_bytes(), 5, false).await;
            let text = std::str::from_utf8(&bytes).unwrap();
            assert!(text.contains("response.failed") && !text.contains("late"));
            let mut res = Response::new(Body::from(wire));
            res.extensions_mut().insert(BackendGroup::Codex);
            let out = adapt(res, json!({"model":"astra","stream":false}), None).await;
            assert_eq!(out.status(), 502);
        }
    }

    #[tokio::test]
    async fn native_tool_bytes_must_be_framed_and_valid_utf8() {
        let first =
            r#"data: {"type":"response.created","sequence_number":0,"response":{"id":"r"}}"#;
        let done = r#"data: {"type":"response.completed","sequence_number":1,"response":{"id":"r","status":"completed","output":[{"type":"function_call","call_id":"cut","name":"read","status":"completed","arguments":"{\"note\":\"한\"}"}]}}"#;
        let framed = format!("{first}\r\n\r\n{done}\r\n\r\n");
        let mut invalid = framed.as_bytes().to_vec();
        invalid[framed.find('한').unwrap()] = 0xff;
        let unframed = format!("{first}\n\n{done}");
        let prefix = r#"data: {"type":"response.function_call_arguments.delta","sequence_number":1,"item_id":"fc","delta":"{}"}"#;
        let sparse = format!("{first}\n\n{prefix}\n\ndata: {{\"type\":\"response.completed\",\"sequence_number\":2,\"response\":{{\"id\":\"r\",\"status\":\"completed\",\"output\":[]}}}}");
        for wire in [invalid.as_slice(), unframed.as_bytes(), sparse.as_bytes()] {
            let mut res = Response::new(Body::from(wire.to_vec()));
            res.extensions_mut().insert(BackendGroup::Codex);
            let out = adapt(res, json!({"model":"astra","stream":false}), None).await;
            assert_eq!(out.status(), 502);
            let bytes = stream_bytes(true, wire, 1, false).await;
            let text = std::str::from_utf8(&bytes).unwrap();
            assert!(text.contains("response.failed") && !text.contains("response.completed"));
            assert!(!text.contains("\"cut\""));
        }
        assert_eq!(
            stream_bytes(true, framed.as_bytes(), 1, false).await,
            framed
        );
    }

    #[tokio::test]
    async fn native_aggregate_and_metering_use_the_same_first_terminal() {
        let first = "data: {\"type\":\"response.completed\",\r\ndata: \"response\":{\"id\":\"a\",\"status\":\"completed\",\"usage\":{\"input_tokens\":23}}}";
        let repeated = "data: {\"type\":\"response.failed\",\"response\":{\"id\":\"b\",\"status\":\"failed\"}}";
        for wire in [first.to_string(), format!("{first}\r\n\r\n{repeated}\n\n")] {
            let mut res = Response::new(Body::from(wire));
            res.extensions_mut().insert(BackendGroup::Codex);
            let out = adapt(res, json!({"model":"astra", "stream":false}), None).await;
            assert_eq!(out.status(), 200);
            let v: Value =
                serde_json::from_slice(&axum::body::to_bytes(out.into_body(), 1024).await.unwrap())
                    .unwrap();
            assert_eq!(v["id"], "a");
            assert_eq!(v["usage"]["input_tokens"], 23);
        }
    }

    #[tokio::test]
    async fn failures_never_aggregate_to_completed() {
        for events in [
            vec![json!({"type":"error","error":{"message":"failed"}})],
            vec![
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"open"}}),
                json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"call","name":"read"}}),
                json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{}"}}),
                json!({"type":"content_block_stop","index":1}),
                json!({"type":"message_stop"}),
            ],
            vec![
                json!({"type":"message_start","message":{"usage":{"input_tokens":1}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"c1","name":"f"}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_stop"}),
            ],
            vec![json!({"type":"message_start","message":{"usage":{"input_tokens":1}}})],
        ] {
            let out = adapt(
                messages_sse(&events),
                json!({"model":"opus","stream":false}),
                None,
            )
            .await;
            assert_eq!(out.status(), 502);
            let value: Value = serde_json::from_slice(
                &axum::body::to_bytes(out.into_body(), 10000).await.unwrap(),
            )
            .unwrap();
            assert_ne!(value["status"], "completed");
            assert!(value["error"].is_object());
        }
    }
    #[test]
    fn held_calls_wait_for_the_cap_stop_not_just_the_reason() {
        for terminal in ["message_stop", "error"] {
            let mut c = Converter::new(
                &json!({"model":"m", "stream":true}),
                Some(BackendGroup::OpenRouter),
            );
            let mut out = Vec::new();
            for (index, id, args) in [(0, "cut", "{"), (1, "a", "{}"), (2, "b", "{}")] {
                for frame in [
                    json!({"type":"content_block_start","index":index,"content_block":{"type":"tool_use","name":"f","id":id}}),
                    json!({"type":"content_block_delta","index":index,"delta":{"type":"input_json_delta","partial_json":args}}),
                    json!({"type":"content_block_stop","index":index}),
                ] {
                    c.event(&frame, &mut out);
                    assert_eq!(c.published, 1);
                    assert_eq!(c.closed, 0);
                }
            }
            c.event(
                &json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"}}),
                &mut out,
            );
            let early = String::from_utf8(out).unwrap();
            assert!(!early.contains("arguments.done") && !early.contains("output_item.done"));
            assert_eq!(c.published, 1);
            let mut last = Vec::new();
            c.event(
                &json!({"type":terminal,"error":{"message":"failure"}}),
                &mut last,
            );
            let done: Vec<Value> = std::str::from_utf8(&last)
                .unwrap()
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .filter(|e| e["type"] == "response.output_item.done")
                .map(|e| e["item"]["call_id"].clone())
                .collect();
            if terminal == "message_stop" {
                assert_eq!(done, ["a", "b"]);
            } else {
                assert!(done.is_empty());
            }
        }
    }

    #[test]
    fn translated_envelopes_keep_tool_controls_and_distinguish_partial_counts() {
        let request = json!({"model":"grok-4.7","parallel_tool_calls":false,
            "tool_choice":{"type":"function","name":"lookup"},
            "tools":[{"type":"function","name":"lookup","strict":true,
                "parameters":{"type":"object","properties":{},"additionalProperties":false}}]});
        let mut c = Converter::new(&request, Some(BackendGroup::Grok));
        let mut out = Vec::new();
        c.event(
            &json!({"type":"message_start","message":{"usage":{}}}),
            &mut out,
        );
        for status in ["in_progress", "completed", "incomplete", "failed"] {
            let envelope = c.response(status);
            for field in ["tools", "tool_choice", "parallel_tool_calls"] {
                assert_eq!(envelope[field], request[field], "{status}: {field}");
            }
            assert!(envelope["usage"].is_null());
            assert!(envelope.get("llmux_partial_usage").is_none());
        }
        c.event(
            &json!({"type":"message_delta","usage":{"input_tokens":38,
            "cache_read_input_tokens":64, "cache_creation_input_tokens":17}}),
            &mut out,
        );
        let partial = c.response("completed");
        assert!(partial["usage"].is_null());
        assert_eq!(
            partial["llmux_partial_usage"],
            json!({"input_tokens":119,
            "input_tokens_details":{"cached_tokens":64,"cache_write_tokens":17}})
        );
        c.event(
            &json!({"type":"message_delta","usage":{"output_tokens":13,
            "llmux_reasoning_tokens":5}}),
            &mut out,
        );
        let complete = c.response("completed");
        assert_eq!(complete["usage"]["total_tokens"], 132);
        assert_eq!(
            complete["usage"]["output_tokens_details"]["reasoning_tokens"],
            5
        );
        assert!(complete.get("llmux_partial_usage").is_none());
        let mut c = Converter::new(&json!({"model":"m"}), None);
        c.event(
            &json!({"type":"message_delta","usage":{"output_tokens":0}}),
            &mut out,
        );
        assert_eq!(
            c.response("completed")["llmux_partial_usage"],
            json!({"output_tokens":0})
        );
    }

    #[test]
    fn incomplete_messages_usage_is_not_a_complete_responses_quote() {
        for usage in [
            json!({}),
            json!({"cache_read_input_tokens":5,"cache_creation_input_tokens":2}),
            json!({"input_tokens":0}),
            json!({"output_tokens":7}),
        ] {
            let mut c = Converter::new(&json!({"model":"m"}), None);
            let mut out = Vec::new();
            c.event(
                &json!({"type":"message_start","message":{"usage":usage}}),
                &mut out,
            );
            c.event(&json!({"type":"message_stop"}), &mut out);
            assert!(c.terminal.unwrap()["usage"].is_null(), "{usage}");
        }
        let mut c = Converter::new(&json!({"model":"m"}), None);
        let mut out = Vec::new();
        for u in [json!({"input_tokens":0}), json!({"output_tokens":0})] {
            c.event(&json!({"type":"message_delta","usage":u}), &mut out);
        }
        c.event(&json!({"type":"message_stop"}), &mut out);
        assert_eq!(c.terminal.unwrap()["usage"]["total_tokens"], 0);
    }

    #[test]
    fn sparse_usage_updates_keep_cache_buckets_and_explicit_zeroes() {
        let mut c = Converter::new(&json!({"model":"opus"}), None);
        let mut out = Vec::new();
        c.event(
            &json!({"type":"message_start","message":{"usage":{
            "input_tokens":3,"cache_read_input_tokens":40,"cache_creation_input_tokens":7,
            "output_tokens":1}}}),
            &mut out,
        );
        c.event(
            &json!({"type":"message_delta","usage":{"input_tokens":5,"output_tokens":8}}),
            &mut out,
        );
        let u = &c.response("in_progress")["usage"];
        assert_eq!(u["input_tokens"], 52);
        assert_eq!(u["total_tokens"], 60);
        assert_eq!(u["input_tokens_details"]["cached_tokens"], 40);
        assert_eq!(u["input_tokens_details"]["cache_write_tokens"], 7);
        c.event(
            &json!({"type":"message_delta","usage":{"cache_read_input_tokens":0},
            "delta":{"stop_reason":"end_turn"}}),
            &mut out,
        );
        c.event(&json!({"type":"message_stop"}), &mut out);
        let u = &c.terminal.unwrap()["usage"];
        assert_eq!(u["input_tokens"], 12);
        assert_eq!(u["input_tokens_details"]["cached_tokens"], 0);
        assert_eq!(u["output_tokens"], 8);
        assert_eq!(u["total_tokens"], 20);
    }

    #[test]
    fn namespace_custom_roundtrip_and_usage_are_preserved() {
        let request = json!({"model":"opus","input":[{"type":"additional_tools","tools":[{"type":"namespace","name":"functions","tools":[{"type":"custom","name":"exec"}]}]},{"role":"user","content":"hi"}]});
        let messages = messages_request(&request).unwrap();
        assert_eq!(messages["tools"][0]["name"], "functions__exec");
        let mut c = Converter::new(&request, None);
        let mut out = Vec::new();
        for e in [
            json!({"type":"message_start","message":{"usage":{"input_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","name":"functions__exec","id":"c1"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"input\":\"text(1)\"}"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"input_tokens":20,"cache_read_input_tokens":5,"output_tokens":3}}),
            json!({"type":"message_stop"}),
        ] {
            c.event(&e, &mut out);
        }
        let terminal = c.terminal.unwrap();
        assert_eq!(terminal["output"][0]["name"], "exec");
        assert_eq!(terminal["output"][0]["namespace"], "functions");
        assert_eq!(terminal["output"][0]["type"], "custom_tool_call");
        assert_eq!(terminal["output"][0]["input"], "text(1)");
        assert_eq!(terminal["usage"]["input_tokens"], 25);
    }
}
