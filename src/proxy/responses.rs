//! OpenAI Responses ingress and the Messages -> Responses return boundary.
//! Native Codex payloads stay native; only Claude/other Messages backends translate.
use std::collections::{BTreeMap, HashSet};

use axum::{body::Body, response::Response};
use bytes::Bytes;
use http::{header, StatusCode};
use serde_json::{json, Value};
use tokio_stream::StreamExt;

use super::ingress::Translated;
use super::sse::EventBuffer;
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

pub fn error(status: StatusCode, message: &str) -> Response {
    let mut r = Response::new(Body::from(json!({"error":{"type":"invalid_request_error","message":message,"code":null,"param":null}}).to_string()));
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

/// The public Messages helper retains the Claude SDK mapping.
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

struct Converter {
    id: String,
    model: Value,
    sequence: u64,
    blocks: BTreeMap<u64, usize>,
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
    incomplete: bool,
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
            sequence: 0,
            blocks: BTreeMap::new(),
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
            incomplete: false,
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
        // Responses clients require all three totals when usage is non-null.
        // Keep partial charges in the accounting record, not a fabricated total.
        let usage = self
            .tokens
            .prompt()
            .zip(self.tokens.output)
            .map(|(prompt, output)| {
                let mut details = json!({"cached_tokens": self.tokens.read.unwrap_or(0)});
                if let Some(writes) = self.tokens.write {
                    details["cache_write_tokens"] = json!(writes);
                }
                json!({
                    "input_tokens":prompt, "input_tokens_details":details,
                    "output_tokens":output, "total_tokens":prompt.saturating_add(output),
                })
            });
        json!({
            "id": self.id, "object":"response", "created_at": self.created_at,
            "model": self.model, "status": status, "output": output,
            "usage": usage,
            "error": null,
            "incomplete_details": self.incomplete.then(|| json!({"reason":"max_output_tokens"})),
        })
    }
    fn emit(&mut self, out: &mut Vec<u8>, kind: &'static str, mut data: Value) {
        if let Some(item) = data.get_mut("item") {
            self.restore_name(item);
        }
        data["type"] = json!(kind);
        data["sequence_number"] = json!(self.sequence);
        self.sequence += 1;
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
    fn fail(&mut self, out: &mut Vec<u8>, message: &str) {
        if self.done {
            return;
        }
        self.finish_pending(out, false);
        let mut response = self.response("failed");
        response["error"] = json!({"code":"server_error","message":message});
        self.terminal = Some(response.clone());
        self.emit(out, "response.failed", json!({"response":response}));
    }
    fn event(&mut self, v: &Value, out: &mut Vec<u8>) {
        if self.done {
            return;
        }
        let index = v["index"].as_u64().unwrap_or(0);
        match v["type"].as_str().unwrap_or("") {
            "message_start" => {
                self.tokens.update(&v["message"]["usage"]);
                self.emit(
                    out,
                    "response.created",
                    json!({"response":self.response("in_progress")}),
                );
            }
            "content_block_start" => {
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
                if self.blocks.insert(index, self.output.len()).is_some() {
                    self.fail(out, "repeated Messages block index");
                    return;
                }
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
                    Some("input_json_delta") if item["type"] == "function_call" => (
                        "response.function_call_arguments.delta",
                        "arguments",
                        v["delta"]["partial_json"].as_str().unwrap_or(""),
                    ),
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
                if item["type"] == "function_call" {
                    let args = match serde_json::from_str::<Value>(
                        item["arguments"].as_str().unwrap_or(""),
                    ) {
                        Ok(args) if args.is_object() => args,
                        _ => {
                            // Wait for message_stop: a confirmed cap can still release later calls.
                            item["status"] = json!("incomplete");
                            return;
                        }
                    };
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
                    }
                } else if item["type"] == "message" {
                    if let Some(phase) = replay_phase(v, ResponsesFlavor::Grok) {
                        item["phase"] = json!(phase);
                    }
                }
                item["status"] = json!("completed");
                if self.arguments == ArgumentDelivery::Streaming(index) {
                    self.arguments = ArgumentDelivery::Ready;
                }
                if index < self.published {
                    self.close_item(out, index);
                }
                self.publish_ready(out);
            }
            "message_delta" => {
                self.tokens.update(&v["usage"]);
                if let Some(reason) = v["delta"]["stop_reason"].as_str() {
                    self.incomplete = reason == "max_tokens";
                }
            }
            "message_stop" => {
                if self.closed < self.output.len() && !self.incomplete {
                    self.fail(out, "unfinished content block in completed response");
                    return;
                }
                self.finish_pending(out, self.incomplete);
                let status = if self.incomplete {
                    "incomplete"
                } else {
                    "completed"
                };
                let kind = if self.incomplete {
                    "response.incomplete"
                } else {
                    "response.completed"
                };
                let response = self.response(status);
                self.terminal = Some(response.clone());
                self.emit(out, kind, json!({"response":response}));
            }
            "error" => self.fail(
                out,
                v["error"]["message"].as_str().unwrap_or("upstream error"),
            ),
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

/// Return conversion is outside shared accounting: the existing relay sees
/// the provider's true usage/terminal events and retains the account lease.
pub async fn adapt(mut response: Response, request: Value, capture: Option<Capture>) -> Response {
    let native = response
        .headers_mut()
        .remove("x-llmux-native-responses")
        .is_some();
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
        let mut out = error(status, &detail);
        if let Some(capture) = capture {
            let mut raw = super::sse::RawCapture::new(capture.max_body);
            raw.push(&bytes);
            // Error envelope remains structured; content differs only in wrapper shape.
            let rendered=json!({"error":{"type":"invalid_request_error","message":detail,"code":null,"param":null}}).to_string();
            let mut output = super::sse::RawCapture::new(capture.max_body);
            output.push(rendered.as_bytes());
            capture.finish(status, &raw, &output, out.headers());
        }
        if let Some(retry) = headers.get(header::RETRY_AFTER) {
            out.headers_mut().insert(header::RETRY_AFTER, retry.clone());
        }
        return out;
    }
    let mut headers = response.headers().clone();
    headers.remove(header::CONTENT_LENGTH);
    headers.remove("x-llmux-native-responses");
    let streaming = request["stream"].as_bool().unwrap_or(false);
    let served = response.extensions_mut().remove::<BackendGroup>();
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
        loop {
            let next = tokio::select! { _=tx.closed()=>break, next=stream.next()=>next };
            let (chunk, events, eof) = match next {
                Some(Ok(chunk)) => {
                    upstream_capture.push(&chunk);
                    let events = buffer.push(&chunk);
                    (chunk, events, false)
                }
                Some(Err(_)) => break,
                None => (
                    Bytes::new(),
                    buffer.take_remainder().into_iter().collect(),
                    true,
                ),
            };
            let mut out = Vec::new();
            for event in events {
                // The observer charges the first terminal only. Deliver that
                // envelope for JSON clients, even if the upstream repeats it.
                if terminal.is_some() {
                    break;
                }
                let Some(v) = super::sse::event_json(&event) else {
                    continue;
                };
                if native {
                    if !streaming
                        && v["type"] == "response.output_item.done"
                        && v["item"].is_object()
                    {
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
                } else {
                    converter.event(&v, &mut out);
                    if converter.done {
                        terminal = converter.terminal.clone();
                    }
                }
            }
            if streaming {
                let data = if native { chunk } else { Bytes::from(out) };
                output_capture.push(&data);
                if !data.is_empty() && tx.send(Ok(data)).await.is_err() {
                    break;
                }
            }
            if eof {
                break;
            }
        }
        let failed = terminal.as_ref().is_none_or(super::sse::response_failed);
        if streaming {
            if terminal.is_none() {
                let mut out = Vec::new();
                converter.fail(&mut out, "upstream stream ended before a terminal response");
                output_capture.push(&out);
                let _ = tx.send(Ok(Bytes::from(out))).await;
            }
        } else {
            let result=terminal.unwrap_or_else(||json!({"error":{"type":"server_error","message":"upstream stream ended before a terminal response"}}));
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
    #[tokio::test]
    async fn native_aggregate_and_metering_use_the_same_first_terminal() {
        let first = "data: {\"type\":\"response.completed\",\r\ndata: \"response\":{\"id\":\"a\",\"status\":\"completed\",\"usage\":{\"input_tokens\":23}}}";
        let repeated = "data: {\"type\":\"response.failed\",\"response\":{\"id\":\"b\",\"status\":\"failed\"}}";
        for wire in [first.to_string(), format!("{first}\r\n\r\n{repeated}\n\n")] {
            let mut res = Response::new(Body::from(wire));
            res.headers_mut().insert(
                "x-llmux-native-responses",
                http::HeaderValue::from_static("1"),
            );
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
