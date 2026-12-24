//! The genai return boundary: whatever the shared loop answered, back in the
//! public Gemini API shape.
//!
//! The loop answers a genai request with one of two SSE streams:
//!
//! - **Anthropic Messages SSE** (claude through the Agent SDK, and codex /
//!   grok / openrouter through their Messages arms) — converted here, event by
//!   event ([`FromMessages`]).
//! - **Native genai frames** (the gemini group) — the Cloud Code stream with
//!   its `{"response":…}` wrapper already removed by [`NativeStream`] in the
//!   relay, `thoughtSignature`s and all. Relayed as they are.
//!
//! The leased backend selects the protocol for the whole response. Frames
//! go out as `data: <json>\r\n\r\n` (the
//! public API's framing); `generateContent` folds them into one response
//! ([`Aggregate`]). Non-2xx answers become Google errors (`retry-after`
//! kept); a stream that fails mid-way ends in an `{"error":…}` frame.

use axum::{body::Body, response::Response};
use bytes::Bytes;
use http::{header, StatusCode};
use serde_json::{json, Value};
use tokio_stream::StreamExt;

use super::super::sse::{event_data, EventBuffer, SseTransform, StreamUsage, Unconfirmed};
use super::{error, error_object, Method};
use crate::proxy::ingress::{Capture, MessageTools, ToolUpdate};

/// One genai SSE frame.
fn frame(value: &Value) -> Vec<u8> {
    format!("data: {value}\r\n\r\n").into_bytes()
}

/// The Google error object for a mid-stream failure of `kind` (the
/// Anthropic error type, when known).
fn stream_error(kind: Option<&str>, message: &str) -> Value {
    let status = match kind {
        Some("overloaded_error") => StatusCode::SERVICE_UNAVAILABLE,
        Some("rate_limit_error") => StatusCode::TOO_MANY_REQUESTS,
        Some("invalid_request_error") => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    json!({"error": error_object(status, message)})
}

/// A Messages call is held until its block stops.
#[derive(Debug)]
struct Call {
    id: String,
    name: String,
    args: String,
}

// Bound both JSON payload and per-fragment overhead while waiting for message_stop.
const MAX_HELD_PARTS: usize = 4096;
const MAX_HELD_BYTES: usize = 1024 * 1024;

/// Count compact JSON bytes (including escapes) without allocating a second
/// copy of a potentially oversized part.
#[derive(Debug)]
struct HeldBudget(usize);

impl std::fmt::Write for HeldBudget {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.0 = self.0.checked_sub(s.len()).ok_or(std::fmt::Error)?;
        Ok(())
    }
}

#[derive(Debug)]
struct Held {
    part: Value,
    /// A call that stopped without arguments. Only `tool_use` confirms it.
    blank: bool,
}

/// Anthropic Messages SSE → genai frames. One per response.
#[derive(Debug)]
pub(crate) struct FromMessages {
    model: String,
    response_id: String,
    calls: std::collections::HashMap<u64, Call>,
    message_tools: MessageTools,
    tokens: crate::proxy::ingress::MessageUsage,
    stop_reason: Option<String>,
    malformed_tool: Option<String>,
    // Once a call is held, later parts must not overtake it.
    held_parts: Vec<Held>,
    held_budget: HeldBudget,
    overflowed: bool,
    done: bool,
}

impl FromMessages {
    pub(crate) fn new(model: &str) -> Self {
        Self {
            model: model.to_string(),
            response_id: format!("llmux-{}", ulid::Ulid::new().to_string().to_lowercase()),
            calls: std::collections::HashMap::new(),
            message_tools: MessageTools::default(),
            tokens: Default::default(),
            stop_reason: None,
            malformed_tool: None,
            held_parts: Vec::new(),
            held_budget: HeldBudget(MAX_HELD_BYTES),
            overflowed: false,
            done: false,
        }
    }

    fn content(&self, part: Value) -> Value {
        json!({
            "candidates": [{"content": {"role": "model", "parts": [part]}, "index": 0}],
            "modelVersion": self.model,
            "responseId": self.response_id,
        })
    }

    fn usage(&self) -> Value {
        let prompt = self.tokens.prompt();
        let mut usage = json!({});
        for (field, count) in [
            ("promptTokenCount", prompt),
            ("candidatesTokenCount", self.tokens.output),
            ("cachedContentTokenCount", self.tokens.read),
            (
                "totalTokenCount",
                prompt
                    .zip(self.tokens.output)
                    .map(|(i, o)| i.saturating_add(o)),
            ),
        ] {
            if let Some(n) = count {
                usage[field] = n.into();
            }
        }
        usage
    }

    fn part(&mut self, out: &mut Vec<Value>, part: Value) {
        if !self.held_parts.is_empty()
            || (self.malformed_tool.is_some() && part.get("functionCall").is_some())
        {
            self.hold(out, Held { part, blank: false });
        } else {
            out.push(self.content(part));
        }
    }

    fn hold(&mut self, out: &mut Vec<Value>, held: Held) {
        use std::fmt::Write;
        if self.held_parts.len() >= MAX_HELD_PARTS
            || write!(self.held_budget, "{}", held.part).is_err()
        {
            self.overflowed = true;
            self.fail(out, None, "Gemini held part buffer limit exceeded");
            return;
        }
        self.held_parts.push(held);
    }

    /// Text always survives. `runs` decides which held calls do.
    fn flush_held(&mut self, out: &mut Vec<Value>, runs: impl Fn(&Held) -> bool) {
        for held in std::mem::take(&mut self.held_parts) {
            if held.part.get("functionCall").is_none() || runs(&held) {
                out.push(self.content(held.part));
            }
        }
    }

    fn refused(&self) -> bool {
        self.stop_reason.as_deref() == Some("refusal")
    }

    fn fail(&mut self, out: &mut Vec<Value>, kind: Option<&str>, message: &str) {
        if !self.done {
            self.flush_held(out, |_| false);
            self.done = true;
            out.push(stream_error(kind, message));
        }
    }

    /// One Messages event → zero or more genai frames.
    pub(crate) fn event(&mut self, v: &Value, out: &mut Vec<Value>) {
        if self.done {
            return;
        }
        let update = match self.message_tools.observe(v) {
            Ok(update) => update,
            Err(message) => return self.fail(out, None, message),
        };
        let index = v["index"].as_u64().unwrap_or(0);
        match v["type"].as_str().unwrap_or("") {
            "message_start" => {
                let message = &v["message"];
                if let Some(model) = message["model"].as_str().filter(|m| !m.is_empty()) {
                    self.model = model.to_string();
                }
                if let Some(id) = message["id"].as_str().filter(|id| !id.is_empty()) {
                    self.response_id = id.to_string();
                }
                self.tokens.update(&message["usage"]);
            }
            "content_block_start" => {
                let block = &v["content_block"];
                match block["type"].as_str() {
                    Some("text") => {
                        if let Some(text) = block["text"].as_str().filter(|t| !t.is_empty()) {
                            self.part(out, json!({"text": text}));
                        }
                    }
                    Some("thinking") => {
                        if let Some(text) = block["thinking"].as_str().filter(|t| !t.is_empty()) {
                            self.part(out, json!({"text": text, "thought": true}));
                        }
                    }
                    Some("tool_use") => {
                        self.calls.insert(
                            index,
                            Call {
                                id: block["id"].as_str().unwrap_or_default().to_owned(),
                                name: block["name"].as_str().unwrap_or_default().to_owned(),
                                args: String::new(),
                            },
                        );
                    }
                    _ => {}
                }
            }
            "content_block_delta" => {
                // Text and thinking deltas stand on their own (a relay that
                // skipped the block start still delivers its text); tool
                // arguments need their open `tool_use` block.
                let delta = &v["delta"];
                match delta["type"].as_str() {
                    Some("text_delta") => {
                        if let Some(text) = delta["text"].as_str().filter(|t| !t.is_empty()) {
                            self.part(out, json!({"text": text}));
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(text) = delta["thinking"].as_str().filter(|t| !t.is_empty()) {
                            self.part(out, json!({"text": text, "thought": true}));
                        }
                    }
                    Some("input_json_delta") => {
                        if let (ToolUpdate::Fragment(part), Some(call)) =
                            (update, self.calls.get_mut(&index))
                        {
                            call.args.push_str(part);
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                if let (ToolUpdate::Stop(input), Some(Call { id, name, args })) =
                    (update, self.calls.remove(&index))
                {
                    if input.is_blank(&args) {
                        let part = json!({"functionCall":{"name": name, "id":id, "args":{}}});
                        self.hold(out, Held { part, blank: true });
                    } else if let Some(args) = input.finish(&args) {
                        self.part(
                            out,
                            json!({"functionCall":{"name": name, "id":id, "args":args}}),
                        );
                    } else {
                        // A later cap can explain truncated JSON, not turn it into a call.
                        self.malformed_tool = Some(name);
                    }
                }
            }
            "message_delta" => {
                self.tokens.update(&v["usage"]);
                if let Some(reason) = v["delta"]["stop_reason"].as_str() {
                    self.stop_reason = Some(reason.to_string());
                }
            }
            "message_stop" => {
                let finish = match self.stop_reason.as_deref() {
                    Some("max_tokens" | "model_context_window_exceeded") => "MAX_TOKENS",
                    Some("refusal") => "SAFETY",
                    _ => "STOP",
                };
                // A cap or a refusal explains an unfinished call. A normal end
                // does not, and only `tool_use` ends a turn for a blank one.
                let unconfirmed = self.stop_reason.as_deref() != Some("tool_use")
                    && self.held_parts.iter().any(|held| held.blank);
                if finish == "STOP" && (unconfirmed || self.message_tools.unfinished()) {
                    return self.fail(out, None, "unfinished tool block in completed response");
                }
                if let Some(name) = self.malformed_tool.take().filter(|_| finish == "STOP") {
                    self.fail(
                        out,
                        None,
                        &format!("malformed arguments for tool call {name:?}"),
                    );
                    return;
                }
                self.flush_held(out, |held| match finish {
                    "STOP" => true,
                    "MAX_TOKENS" => !held.blank,
                    _ => false,
                });
                let mut last = self.content(json!({"text": ""}));
                last["candidates"][0]["finishReason"] = json!(finish);
                last["usageMetadata"] = self.usage();
                out.push(last);
                self.done = true;
            }
            "error" => {
                let kind = v["error"]["type"].as_str().map(str::to_string);
                let message = v["error"]["message"]
                    .as_str()
                    .unwrap_or("upstream error")
                    .to_string();
                self.fail(out, kind.as_deref(), &message);
            }
            _ => {}
        }
    }
}

/// Whether a genai frame ends the response: a `finishReason`, a blocked
/// prompt, or an error.
fn is_terminal(frame: &Value) -> bool {
    frame.get("error").is_some()
        || frame
            .pointer("/candidates/0/finishReason")
            .and_then(Value::as_str)
            .is_some_and(|reason| !reason.is_empty())
        || frame.pointer("/promptFeedback/blockReason").is_some()
}

/// The usage of a frame that reports counts, without anything else it carries.
fn usage_only(frame: &Value) -> Option<Value> {
    let usage = frame.get("usageMetadata")?;
    let counted = [
        "promptTokenCount",
        "candidatesTokenCount",
        "thoughtsTokenCount",
    ]
    .iter()
    .any(|key| usage[key].is_u64());
    counted.then(|| json!({"usageMetadata": usage}))
}

/// `generateContent`: every frame of a stream folded into one response.
#[derive(Debug, Default)]
struct Aggregate {
    parts: Vec<Value>,
    candidate: serde_json::Map<String, Value>,
    top: serde_json::Map<String, Value>,
    error: Option<Value>,
}

impl Aggregate {
    fn push(&mut self, frame: &Value) {
        if let Some(error) = frame.get("error") {
            self.error.get_or_insert_with(|| error.clone());
            return;
        }
        if let Some(object) = frame.as_object() {
            for (key, value) in object {
                if key != "candidates" {
                    self.top.insert(key.clone(), value.clone());
                }
            }
        }
        let Some(candidate) = frame.pointer("/candidates/0").and_then(Value::as_object) else {
            return;
        };
        for (key, value) in candidate {
            if key != "content" {
                self.candidate.insert(key.clone(), value.clone());
            }
        }
        for part in candidate
            .get("content")
            .and_then(|c| c["parts"].as_array())
            .into_iter()
            .flatten()
        {
            self.push_part(part);
        }
    }

    /// Adjacent text parts of the same kind merge (a signature rides on the
    /// merged part); every other part is kept as it came.
    fn push_part(&mut self, part: &Value) {
        if let (Some(text), Some(last)) = (part["text"].as_str(), self.parts.last_mut()) {
            if last["text"].is_string()
                && last["thought"] == part["thought"]
                && last.get("thoughtSignature").is_none()
            {
                let merged = format!("{}{text}", last["text"].as_str().unwrap_or(""));
                last["text"] = json!(merged);
                if let Some(signature) = part.get("thoughtSignature") {
                    last["thoughtSignature"] = signature.clone();
                }
                return;
            }
        }
        if part["text"] == "" && part.get("thoughtSignature").is_none() {
            return;
        }
        self.parts.push(part.clone());
    }

    /// The one response, or the error (status, Google error object).
    fn finish(self) -> Result<Value, (StatusCode, Value)> {
        if let Some(error) = self.error {
            let status = error["code"]
                .as_u64()
                .and_then(|code| u16::try_from(code).ok())
                .and_then(|code| StatusCode::from_u16(code).ok())
                .filter(|status| !status.is_success())
                .unwrap_or(StatusCode::BAD_GATEWAY);
            return Err((status, error));
        }
        let mut candidate = Value::Object(self.candidate);
        candidate["content"] = json!({"role": "model", "parts": self.parts});
        candidate["index"] = json!(0);
        let mut response = Value::Object(self.top);
        response["candidates"] = json!([candidate]);
        Ok(response)
    }
}

/// Convert the shared loop's response for a genai request of `method` back to
/// the Gemini API, capturing both sides at this boundary when `capture` is set.
pub(crate) async fn adapt(
    mut response: Response,
    model: String,
    method: Method,
    capture: Option<Capture>,
) -> Response {
    if !response.status().is_success() {
        return adapt_error(response, capture).await;
    }
    let native = response.extensions().get::<crate::routing::BackendGroup>()
        == Some(&crate::routing::BackendGroup::Gemini);
    let delivery = response
        .extensions_mut()
        .remove::<crate::proxy::forward::ReturnActivity>();
    let mut headers = response.headers().clone();
    headers.remove(header::CONTENT_LENGTH);
    let streaming = method.streams();
    let content_type = if streaming {
        "text/event-stream"
    } else {
        "application/json"
    };
    headers.insert(
        header::CONTENT_TYPE,
        http::HeaderValue::from_static(content_type),
    );
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    let mut stream = response.into_body().into_data_stream();
    let capture_headers = headers.clone();
    let task = tokio::spawn(async move {
        let limit = capture.as_ref().map(|c| c.max_body).unwrap_or(0);
        let mut upstream_capture = super::super::sse::RawCapture::new(limit);
        let mut output_capture = super::super::sse::RawCapture::new(limit);
        let mut buffer = EventBuffer::default();
        let mut converter = FromMessages::new(&model);
        let mut aggregate = Aggregate::default();
        let mut terminal = false;
        let mut failed = false;
        // Overflow is a local terminal error; don't wait for upstream EOF.
        while !converter.overflowed {
            let next = tokio::select! { _ = tx.closed() => break, next = stream.next() => next };
            let (chunk, eof) = match next {
                Some(Ok(chunk)) => (chunk, false),
                _ => (Bytes::new(), true),
            };
            upstream_capture.push(&chunk);
            let mut frames = Vec::new();
            for record in buffer.frames(&chunk, eof) {
                if failed || !record.complete || (terminal && !native) {
                    break;
                }
                let value = match record.decode() {
                    Ok(Some(value)) => value,
                    Ok(None) => continue,
                    // Nothing after a finished answer can turn it into a failure.
                    Err(_) if terminal => continue,
                    Err(message) => {
                        converter.fail(&mut frames, None, message);
                        failed = true;
                        terminal = true;
                        break;
                    }
                };
                if terminal {
                    // The answer is finished, but its final counts can follow.
                    frames.extend(usage_only(&value));
                    continue;
                }
                if native {
                    frames.push(value);
                } else {
                    converter.event(&value, &mut frames);
                }
                terminal = frames.last().is_some_and(is_terminal);
                failed = frames.last().is_some_and(|f| f.get("error").is_some());
                if converter.overflowed {
                    break;
                }
            }
            let mut out = Vec::new();
            for value in &frames {
                if streaming {
                    out.extend(frame(value));
                } else {
                    aggregate.push(value);
                }
            }
            if !out.is_empty() {
                output_capture.push(&out);
                if tx.send(Ok(Bytes::from(out))).await.is_err() {
                    break;
                }
            }
            if eof {
                break;
            }
        }
        if !terminal {
            failed = !tx.is_closed();
            let failure = json!({"error": error_object(
                StatusCode::BAD_GATEWAY,
                "upstream stream ended before a terminal response",
            )});
            if streaming {
                let mut remaining = Vec::new();
                converter.flush_held(&mut remaining, |_| false);
                remaining.push(failure);
                let out: Vec<_> = remaining.iter().flat_map(frame).collect();
                output_capture.push(&out);
                let _ = tx.send(Ok(Bytes::from(out))).await;
            } else {
                aggregate.push(&failure);
            }
        }
        let mut status = StatusCode::OK;
        if !streaming {
            if converter.refused() {
                // Nothing was sent yet, so even a finished call can go.
                aggregate.parts.retain(|p| p.get("functionCall").is_none());
            }
            let body = match aggregate.finish() {
                Ok(response) => response,
                Err((failed, error)) => {
                    status = failed;
                    json!({"error": error})
                }
            };
            let data = body.to_string();
            output_capture.push(data.as_bytes());
            let _ = tx.send(Ok(Bytes::from(data))).await;
        }
        if let Some(delivery) = delivery.filter(|_| failed) {
            delivery.failed(status);
        }
        if let Some(capture) = capture {
            capture.finish(status, &upstream_capture, &output_capture, &capture_headers);
        }
        status
    });
    let body = Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx));
    if streaming {
        let mut out = Response::new(body);
        *out.headers_mut() = headers;
        return out;
    }
    let data = axum::body::to_bytes(body, 64 * 1024 * 1024)
        .await
        .unwrap_or_default();
    let status = task.await.unwrap_or(StatusCode::BAD_GATEWAY);
    let mut out = Response::new(Body::from(data));
    *out.headers_mut() = headers;
    *out.status_mut() = status;
    out
}

/// A non-2xx answer as a Google error: the message the answer carried
/// (credentials masked), the same status, `retry-after` kept.
async fn adapt_error(response: Response, capture: Option<Capture>) -> Response {
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let detail = value
        .pointer("/error/message")
        .and_then(Value::as_str)
        .or_else(|| value["detail"].as_str())
        .or_else(|| value["message"].as_str())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let text = String::from_utf8_lossy(&bytes);
            let text = text.trim();
            if text.is_empty() {
                format!("llmux upstream failure ({status})")
            } else {
                text.chars().take(2000).collect()
            }
        });
    let detail = super::super::logging::mask_credentials(&detail);
    let mut out = error(status, &detail);
    if let Some(retry) = headers.get(header::RETRY_AFTER) {
        out.headers_mut().insert(header::RETRY_AFTER, retry.clone());
    }
    if let Some(capture) = capture {
        let mut upstream = super::super::sse::RawCapture::new(capture.max_body);
        upstream.push(&bytes);
        let mut output = super::super::sse::RawCapture::new(capture.max_body);
        output.push(
            json!({"error": error_object(status, &detail)})
                .to_string()
                .as_bytes(),
        );
        capture.finish(status, &upstream, &output, out.headers());
    }
    out
}

/// The gemini group's own stream, relayed natively: Cloud Code
/// `streamGenerateContent` events (`{"response": GenerateContentResponse,
/// "traceId", …}`) in, public genai frames out — the `response` member
/// unwrapped, every part (thoughts, `thoughtSignature`s, function calls with
/// Google's ids) untouched. Usage is read the way the Messages converter
/// reads it (last numeric `usageMetadata` wins; fresh input = prompt − cached).
/// A stream that ends without a `finishReason` (or a blocked prompt) ends in
/// an error frame.
#[derive(Debug, Default)]
pub(crate) struct NativeStream {
    usage: StreamUsage,
    raw_usage: Option<Value>,
    events: u64,
    terminal: bool,
    error: Option<String>,
}

impl NativeStream {
    pub(crate) fn error_message(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub(crate) fn raw_usage(&self) -> Option<&Value> {
        self.raw_usage.as_ref()
    }

    pub(crate) fn events_seen(&self) -> u64 {
        self.events
    }

    fn fail(&mut self, message: &str, status: StatusCode) -> Vec<u8> {
        self.terminal = true;
        self.error = Some(message.to_string());
        frame(&json!({"error": error_object(status, message)}))
    }
}

impl SseTransform for NativeStream {
    fn on_event(&mut self, event: &str) -> Vec<u8> {
        if self.error.is_some() {
            return Vec::new();
        }
        let Some(data) = event_data(event) else {
            return Vec::new();
        };
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            return Vec::new();
        }
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            tracing::debug!(provider = "gemini", "unparseable upstream SSE data dropped");
            return Vec::new();
        };
        self.events += 1;
        if let Some(error) = value.get("error") {
            let message = error["message"]
                .as_str()
                .or_else(|| error.as_str())
                .unwrap_or("gemini upstream error")
                .to_string();
            let status = error["code"]
                .as_u64()
                .and_then(|code| u16::try_from(code).ok())
                .and_then(|code| StatusCode::from_u16(code).ok())
                .filter(|status| !status.is_success())
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            return self.fail(&message, status);
        }
        let response = value.get("response").unwrap_or(&value);
        self.usage.observe_gemini(response, &mut self.raw_usage);
        self.terminal |= is_terminal(response);
        frame(response)
    }

    fn on_unconfirmed(&mut self, event: &str, reason: Unconfirmed) -> Vec<u8> {
        if self.error.is_some() {
            return Vec::new();
        }
        if crate::provider::gemini::accept_cloud_tail(
            event,
            reason,
            &mut self.usage,
            &mut self.raw_usage,
        ) {
            return self.on_event(event);
        }
        self.fail(
            "invalid or interrupted Cloud Code record",
            StatusCode::BAD_GATEWAY,
        )
    }

    fn on_end(&mut self) -> Vec<u8> {
        if self.terminal {
            return Vec::new();
        }
        let message = if self.events == 0 {
            "gemini upstream returned no SSE events"
        } else {
            "gemini upstream stream ended before a finishReason"
        };
        self.fail(message, StatusCode::BAD_GATEWAY)
    }

    fn usage(&self) -> StreamUsage {
        self.usage.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn messages_sse(events: &[Value]) -> Response {
        let body: String = events
            .iter()
            .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
            .collect();
        Response::new(Body::from(body))
    }

    async fn body_of(response: Response) -> String {
        String::from_utf8(
            axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    }

    fn frames(text: &str) -> Vec<Value> {
        assert!(text.ends_with("\r\n\r\n"), "{text:?}");
        text.split("\r\n\r\n")
            .filter(|f| !f.is_empty())
            .map(|f| serde_json::from_str(f.strip_prefix("data: ").unwrap()).unwrap())
            .collect()
    }

    fn turn(stop: &str) -> Vec<Value> {
        vec![
            json!({"type":"message_start","message":{"id":"msg_1","model":"claude-opus-5-5","usage":{"input_tokens":10,"cache_read_input_tokens":80,"cache_creation_input_tokens":10,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"s"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Hel"}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"lo"}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_1","name":"run_command"}}),
            json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"CommandLine\":"}}),
            json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"ls\"}"}}),
            json!({"type":"content_block_stop","index":2}),
            json!({"type":"message_delta","delta":{"stop_reason":stop},"usage":{"output_tokens":42}}),
            json!({"type":"message_stop"}),
        ]
    }

    #[test]
    fn incomplete_messages_usage_does_not_invent_gemini_totals() {
        let mut c = FromMessages::new("m");
        let mut out = Vec::new();
        c.event(
            &json!({"type":"message_start","message":{"usage":{"cache_read_input_tokens":7}}}),
            &mut out,
        );
        assert_eq!(c.usage(), json!({"cachedContentTokenCount":7}));
        c.event(
            &json!({"type":"message_delta","usage":{"output_tokens":0}}),
            &mut out,
        );
        assert_eq!(
            c.usage(),
            json!({"cachedContentTokenCount":7,"candidatesTokenCount":0})
        );
        c.event(
            &json!({"type":"message_delta","usage":{"input_tokens":0,"cache_read_input_tokens":0}}),
            &mut out,
        );
        assert_eq!(
            c.usage(),
            json!({"promptTokenCount":0,"candidatesTokenCount":0,"cachedContentTokenCount":0,"totalTokenCount":0})
        );
    }

    #[tokio::test]
    async fn messages_stream_becomes_genai_frames() {
        let out = adapt(
            messages_sse(&turn("tool_use")),
            "m".into(),
            Method::StreamGenerateContent,
            None,
        )
        .await;
        assert_eq!(out.status(), StatusCode::OK);
        assert_eq!(out.headers()[header::CONTENT_TYPE], "text/event-stream");
        let frames = frames(&body_of(out).await);
        let part = |i: usize| frames[i]["candidates"][0]["content"]["parts"][0].clone();
        assert_eq!(part(0), json!({"text": "hmm", "thought": true}));
        assert_eq!(part(1), json!({"text": "Hel"}));
        assert_eq!(part(2), json!({"text": "lo"}));
        assert_eq!(
            part(3),
            json!({"functionCall": {"name": "run_command", "args": {"CommandLine": "ls"}, "id": "toolu_1"}})
        );
        assert_eq!(frames[0]["candidates"][0]["content"]["role"], "model");
        assert_eq!(frames[0]["modelVersion"], "claude-opus-5-5");
        assert_eq!(frames[0]["responseId"], "msg_1");
        let last = frames.last().unwrap();
        assert_eq!(last["candidates"][0]["finishReason"], "STOP");
        assert_eq!(
            last["usageMetadata"],
            json!({"promptTokenCount": 100, "cachedContentTokenCount": 80,
                   "candidatesTokenCount": 42, "totalTokenCount": 142})
        );
        assert_eq!(frames.len(), 5);
    }

    #[tokio::test]
    async fn damaged_argument_record_cannot_turn_into_an_empty_function_call() {
        let begin = json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"cut","name":"inspect","input":{}}});
        let stop = json!({"type":"content_block_stop","index":1});
        let end = json!({"type":"message_stop"});
        for damaged in [b"data: {".as_slice(), b"data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\xff\"}}"] {
            for method in [Method::GenerateContent, Method::StreamGenerateContent] {
                let wire = [format!("data: {begin}\n\n").as_bytes(), damaged, format!("\n\ndata: {stop}\n\ndata: {end}\n\n").as_bytes()].concat();
                let reply = adapt(Response::new(Body::from(wire)), "m".into(), method, None).await;
                let body = body_of(reply).await;
                assert!(!body.contains("functionCall") && body.contains("\"error\""), "{body}");
            }
        }
    }

    #[tokio::test]
    async fn capped_tool_preserves_partial_text_without_a_call_or_error() {
        let mut events = turn("max_tokens");
        // An interrupted JSON object, e.g. the invalidated suffix from a capped Responses turn.
        events[11]["delta"]["partial_json"] = json!("\"ls\"}{");
        for method in [Method::StreamGenerateContent, Method::GenerateContent] {
            let out = adapt(messages_sse(&events), "m".into(), method, None).await;
            assert_eq!(out.status(), StatusCode::OK);
            let body = body_of(out).await;
            assert!(
                !body.contains("functionCall") && !body.contains("\"error\""),
                "{body}"
            );
            assert!(body.contains("Hel") && body.contains("MAX_TOKENS"));
            assert!(body.contains("\"totalTokenCount\":142"));
        }
    }

    fn sibling_events() -> Vec<Value> {
        let mut events = Vec::new();
        for (index, id, args) in [
            (0, "bad", "{"),
            (1, "b", r#"{"n":1}"#),
            (2, "c", r#"{"n":2}"#),
        ] {
            events.extend([
                json!({"type":"content_block_start","index":index,"content_block":{"type":"tool_use","name":"f","id":id}}),
                json!({"type":"content_block_delta","index":index,"delta":{"type":"input_json_delta","partial_json":args}}),
                json!({"type":"content_block_stop","index":index}),
            ]);
        }
        events
    }

    fn held_siblings() -> FromMessages {
        let mut converter = FromMessages::new("m");
        let mut out = Vec::new();
        for event in sibling_events() {
            converter.event(&event, &mut out);
            assert!(out.is_empty(), "premature release at {event}");
        }
        converter
    }

    fn assert_held_failure(converter: &mut FromMessages, out: &[Value]) {
        assert!(out.last().is_some_and(|v| v["error"].is_object()));
        for frame in out {
            if let Some(parts) = frame["candidates"][0]["content"]["parts"].as_array() {
                assert!(parts.iter().all(|part| part.get("functionCall").is_none()));
            }
        }
        assert!(converter.held_parts.is_empty());
        let mut late = Vec::new();
        converter.event(
            &json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"}}),
            &mut late,
        );
        converter.event(&json!({"type":"message_stop"}), &mut late);
        assert!(late.is_empty());
    }

    #[test]
    fn held_siblings_require_message_stop_after_a_cap() {
        for (reason, fail) in [
            ("max_tokens", false),
            ("model_context_window_exceeded", false),
            ("max_tokens", true),
            ("end_turn", false),
        ] {
            let mut converter = held_siblings();
            let mut out = Vec::new();
            for event in [
                json!({"type":"content_block_delta","delta":{"type":"text_delta","text":"tail"}}),
                json!({"type":"message_delta","delta":{"stop_reason":reason}}),
            ] {
                converter.event(&event, &mut out);
                assert!(out.is_empty(), "premature release at {event}");
            }
            if fail {
                converter.event(
                    &json!({"type":"error","error":{"message":"failed"}}),
                    &mut out,
                );
            } else {
                converter.event(&json!({"type":"message_stop"}), &mut out);
            }
            if fail || reason == "end_turn" {
                assert_held_failure(&mut converter, &out);
                assert_eq!(
                    out[0]["candidates"][0]["content"]["parts"][0]["text"],
                    "tail"
                );
            } else {
                let part = |i: usize| &out[i]["candidates"][0]["content"]["parts"][0];
                assert_eq!(out.len(), 4);
                assert_eq!(
                    part(0),
                    &json!({"functionCall":{"name":"f","id":"b","args":{"n":1}}})
                );
                assert_eq!(
                    part(1),
                    &json!({"functionCall":{"name":"f","id":"c","args":{"n":2}}})
                );
                assert_eq!(part(2), &json!({"text":"tail"}));
                assert_eq!(out[3]["candidates"][0]["finishReason"], "MAX_TOKENS");
            }
        }
    }

    #[test]
    fn held_parts_limit_counts_calls_and_tiny_thoughts() {
        let mut converter = held_siblings();
        let mut out = Vec::new();
        let thought =
            json!({"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"x"}});
        for _ in 2..MAX_HELD_PARTS {
            converter.event(&thought, &mut out);
        }
        assert!(out.is_empty());
        converter.event(&thought, &mut out);
        assert_held_failure(&mut converter, &out);
    }

    #[test]
    fn held_bytes_limit_includes_calls_and_escaped_text() {
        let call_bytes = r#"{"functionCall":{"name":"f","id":"b","args":{"n":1}}}"#.len();
        let remaining = MAX_HELD_BYTES - 2 * call_bytes - r#"{"text":"\n"}"#.len();
        for extra in [0, 1] {
            let mut converter = held_siblings();
            let mut out = Vec::new();
            let text = "x".repeat(remaining + extra) + "\n";
            converter.event(
                &json!({"type":"content_block_delta","delta":{"type":"text_delta","text":text}}),
                &mut out,
            );
            if extra == 0 {
                assert!(out.is_empty());
            } else {
                assert_held_failure(&mut converter, &out);
            }
        }
    }

    #[tokio::test]
    async fn held_overflow_stops_polling_upstream_without_message_stop() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        let mut events = sibling_events();
        events.push(json!({"type":"content_block_delta","delta":{"type":"text_delta","text":"x".repeat(MAX_HELD_BYTES)}}));
        let polled = Arc::new(AtomicBool::new(false));
        let flag = polled.clone();
        let next = tokio_stream::once(Ok(Bytes::new())).map(move |chunk| {
            flag.store(true, Ordering::Relaxed);
            chunk
        });
        let stream = messages_sse(&events)
            .into_body()
            .into_data_stream()
            .chain(next);
        let response = Response::new(Body::from_stream(stream));
        let out = adapt(response, "m".into(), Method::GenerateContent, None).await;
        assert!(!polled.load(Ordering::Relaxed));
        assert_eq!(out.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body: Value = serde_json::from_str(&body_of(out).await).unwrap();
        assert!(body["error"].is_object());
    }

    #[tokio::test]
    async fn blank_and_refused_calls_follow_the_stop_reason() {
        for (arguments, reason, runs, finish) in [
            ("", "tool_use", true, "STOP"),
            ("", "max_tokens", false, "MAX_TOKENS"),
            ("", "refusal", false, "SAFETY"),
            ("{\"path\":", "refusal", false, "SAFETY"),
        ] {
            let events = [
                json!({"type":"message_start","message":{"usage":{"input_tokens":3}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t","name":"list_tasks","input":{}}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":arguments}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":"after"}}),
                json!({"type":"content_block_stop","index":1}),
                json!({"type":"message_delta","delta":{"stop_reason":reason},"usage":{"output_tokens":4}}),
                json!({"type":"message_stop"}),
            ];
            for method in [Method::GenerateContent, Method::StreamGenerateContent] {
                let body =
                    body_of(adapt(messages_sse(&events), "m".into(), method, None).await).await;
                let desc = format!("{arguments:?} {reason}: {body}");
                assert!(!body.contains("\"error\""), "{desc}");
                assert_eq!(body.contains("functionCall"), runs, "{desc}");
                assert!(body.contains("after") && body.contains(finish), "{desc}");
                assert!(body.contains("\"totalTokenCount\":7"), "{desc}");
                if runs {
                    assert!(body.contains("\"args\":{}"), "{desc}");
                    assert!(body.find("functionCall") < body.find("after"), "{desc}");
                }
            }
        }
    }

    #[tokio::test]
    async fn stop_reasons_map_to_finish_reasons() {
        for (stop, finish) in [
            ("end_turn", "STOP"),
            ("tool_use", "STOP"),
            ("max_tokens", "MAX_TOKENS"),
            ("refusal", "SAFETY"),
        ] {
            let out = adapt(
                messages_sse(&turn(stop)),
                "m".into(),
                Method::StreamGenerateContent,
                None,
            )
            .await;
            let frames = frames(&body_of(out).await);
            assert_eq!(
                frames.last().unwrap()["candidates"][0]["finishReason"],
                finish,
                "{stop}"
            );
        }
    }

    #[tokio::test]
    async fn generate_content_aggregates_one_response() {
        let out = adapt(
            messages_sse(&turn("end_turn")),
            "m".into(),
            Method::GenerateContent,
            None,
        )
        .await;
        assert_eq!(out.status(), StatusCode::OK);
        assert_eq!(out.headers()[header::CONTENT_TYPE], "application/json");
        let body: Value = serde_json::from_str(&body_of(out).await).unwrap();
        assert_eq!(
            body["candidates"][0]["content"]["parts"],
            json!([
                {"text": "hmm", "thought": true},
                {"text": "Hello"},
                {"functionCall": {"name": "run_command", "args": {"CommandLine": "ls"}, "id": "toolu_1"}},
            ])
        );
        assert_eq!(body["candidates"][0]["finishReason"], "STOP");
        assert_eq!(body["usageMetadata"]["totalTokenCount"], 142);
        assert_eq!(body["modelVersion"], "claude-opus-5-5");
    }

    #[tokio::test]
    async fn failures_end_in_a_google_error() {
        // A mid-stream Anthropic error → an error frame, then nothing.
        let events = vec![
            json!({"type":"message_start","message":{"usage":{"input_tokens":1}}}),
            json!({"type":"error","error":{"type":"overloaded_error","message":"busy"}}),
        ];
        let out = adapt(
            messages_sse(&events),
            "m".into(),
            Method::StreamGenerateContent,
            None,
        )
        .await;
        assert_eq!(
            frames(&body_of(out).await),
            vec![json!({"error": {"code": 503, "message": "busy", "status": "UNAVAILABLE"}})]
        );
        // A stream that just stops: streamed → error frame; aggregated → 502.
        let events = vec![json!({"type":"message_start","message":{"usage":{"input_tokens":1}}})];
        let out = adapt(
            messages_sse(&events),
            "m".into(),
            Method::StreamGenerateContent,
            None,
        )
        .await;
        assert_eq!(
            frames(&body_of(out).await)[0]["error"]["status"],
            "UNAVAILABLE"
        );
        let out = adapt(
            messages_sse(&events),
            "m".into(),
            Method::GenerateContent,
            None,
        )
        .await;
        assert_eq!(out.status(), StatusCode::BAD_GATEWAY);
        // Malformed tool arguments never reach the client as a call.
        let events = vec![
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t","name":"f"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_stop"}),
        ];
        let out = adapt(
            messages_sse(&events),
            "m".into(),
            Method::GenerateContent,
            None,
        )
        .await;
        assert_eq!(out.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body: Value = serde_json::from_str(&body_of(out).await).unwrap();
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("malformed"));
    }

    #[tokio::test]
    async fn non_2xx_becomes_a_google_error_with_retry_after() {
        let mut response = Response::new(Body::from(
            json!({"type":"error","error":{"type":"rate_limit_error","message":"slow down"}})
                .to_string(),
        ));
        *response.status_mut() = StatusCode::TOO_MANY_REQUESTS;
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, http::HeaderValue::from_static("7"));
        let out = adapt(response, "m".into(), Method::StreamGenerateContent, None).await;
        assert_eq!(out.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(out.headers()[header::RETRY_AFTER], "7");
        let body: Value = serde_json::from_str(&body_of(out).await).unwrap();
        assert_eq!(
            body,
            json!({"error": {"code": 429, "message": "slow down", "status": "RESOURCE_EXHAUSTED"}})
        );
    }

    /// Native gemini frames (already unwrapped by `NativeStream`) are relayed
    /// as they are — signatures included — and aggregate the same way.
    #[tokio::test]
    async fn native_gemini_late_usage_survives_without_reopening_content() {
        let usage = json!({"promptTokenCount":12,"cachedContentTokenCount":2,"candidatesTokenCount":3,"thoughtsTokenCount":4});
        let stop = json!({"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":8}});
        let late = json!({"usageMetadata":usage});
        let invalid = json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"late","args":{}}}]}}]});
        let empty = json!({"usageMetadata":{}});
        let error = json!({"error":{"code":500,"message":"late"}});
        let text = [&stop, &late, &invalid, &empty, &error]
            .map(|v| format!("data: {v}\n\n"))
            .concat()
            + "data: [DONE]\n\n";
        for method in [Method::GenerateContent, Method::StreamGenerateContent] {
            let mut response = Response::new(Body::from(text.clone()));
            response
                .extensions_mut()
                .insert(crate::routing::BackendGroup::Gemini);
            let output = body_of(adapt(response, "m".into(), method, None).await).await;
            assert!(!output.contains("functionCall") && !output.contains("\"error\""));
            if method.streams() {
                assert_eq!(frames(&output), [stop.clone(), late.clone()]);
            } else {
                let json: Value = serde_json::from_str(&output).unwrap();
                assert_eq!(json["usageMetadata"], usage);
                assert_eq!(json["candidates"][0]["finishReason"], "STOP");
            }
        }
    }

    #[tokio::test]
    async fn native_frames_pass_through_and_aggregate() {
        let native = [
            json!({"candidates":[{"content":{"role":"model","parts":[{"text":"pl","thought":true}]},"index":0}],"responseId":"r"}),
            json!({"candidates":[{"content":{"role":"model","parts":[{"text":"an","thought":true}]},"index":0}],"responseId":"r"}),
            json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"f","args":{},"id":"call_1"},"thoughtSignature":"SIG"}]},"finishReason":"STOP","index":0}],"usageMetadata":{"promptTokenCount":5},"modelVersion":"gemini-3.8-flash-high","responseId":"r"}),
        ];
        let body: String = native
            .iter()
            .map(|v| format!("data: {v}\r\n\r\n"))
            .collect();
        let provider_stream = || {
            let mut response = Response::new(Body::from(body.clone()));
            response
                .extensions_mut()
                .insert(crate::routing::BackendGroup::Gemini);
            response
        };
        let out = adapt(
            provider_stream(),
            "m".into(),
            Method::StreamGenerateContent,
            None,
        )
        .await;
        assert_eq!(frames(&body_of(out).await), native.to_vec());
        let out = adapt(provider_stream(), "m".into(), Method::GenerateContent, None).await;
        let value: Value = serde_json::from_str(&body_of(out).await).unwrap();
        assert_eq!(
            value["candidates"][0]["content"]["parts"],
            json!([
                {"text": "plan", "thought": true},
                {"functionCall": {"name": "f", "args": {}, "id": "call_1"}, "thoughtSignature": "SIG"},
            ])
        );
        assert_eq!(value["modelVersion"], "gemini-3.8-flash-high");
        assert_eq!(value["usageMetadata"]["promptTokenCount"], 5);
    }

    #[test]
    fn wire_accounting_gemini_requires_a_numeric_counter_on_both_paths() {
        use crate::provider::gemini::GeminiSseConverter;
        for (metadata, output) in [
            (Value::Null, None),
            (json!({}), None),
            (json!({"promptTokenCount":null}), None),
            (
                json!({"promptTokenCount":0,"candidatesTokenCount":0}),
                Some(0),
            ),
            (json!({"thoughtsTokenCount":3}), Some(3)),
        ] {
            let frame = format!(
                "data: {}",
                json!({"response":{"usageMetadata":metadata,"candidates":[{"finishReason":"STOP"}]}})
            );
            let mut native = NativeStream::default();
            let mut translated = GeminiSseConverter::with_model("m".into());
            native.on_event(&frame);
            translated.on_event(&frame);
            let usage = native.usage();
            assert_eq!(usage, translated.usage(), "{metadata}");
            assert_eq!(usage.input_tokens, output.map(|_| 0), "{metadata}");
            assert_eq!(usage.output_tokens, output, "{metadata}");
            assert_eq!(
                usage.cache_read_input_tokens,
                output.map(|_| 0),
                "{metadata}"
            );
        }
    }

    #[test]
    fn native_stream_unwraps_cloud_code_frames_and_reads_usage() {
        let mut stream = NativeStream::default();
        let inner = json!({"candidates":[{"content":{"role":"model","parts":[{"text":"hi","thoughtSignature":"S"}]},"finishReason":"STOP"}],
            "usageMetadata":{"promptTokenCount":100,"cachedContentTokenCount":60,"candidatesTokenCount":5,"thoughtsTokenCount":3}});
        let out = stream.on_event(&format!(
            "data: {}",
            json!({"response": inner, "traceId": "t"})
        ));
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("data: {inner}\r\n\r\n")
        );
        assert!(stream.on_end().is_empty(), "finishReason seen");
        let usage = stream.usage();
        assert_eq!(usage.input_tokens, Some(40));
        assert_eq!(usage.cache_read_input_tokens, Some(60));
        assert_eq!(usage.output_tokens, Some(8));
        assert_eq!(stream.events_seen(), 1);
        assert!(stream.raw_usage().is_some());
        stream.on_event(r#"data: {"response":{"usageMetadata":{}}}"#);
        assert_eq!(stream.usage(), usage);
        assert_eq!(stream.raw_usage(), inner.get("usageMetadata"));

        let mut cut = NativeStream::default();
        cut.on_event(r#"data: {"response":{"candidates":[{"content":{"parts":[{"text":"x"}]}}]}}"#);
        let tail: Value = serde_json::from_str(
            String::from_utf8(cut.on_end())
                .unwrap()
                .trim()
                .strip_prefix("data: ")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(tail["error"]["status"], "UNAVAILABLE");
        assert!(cut.error_message().unwrap().contains("finishReason"));

        let mut failed = NativeStream::default();
        let out = failed.on_event(
            r#"data: {"error":{"code":429,"message":"quota","status":"RESOURCE_EXHAUSTED"}}"#,
        );
        let value: Value = serde_json::from_str(
            String::from_utf8(out)
                .unwrap()
                .trim()
                .strip_prefix("data: ")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(value["error"]["code"], 429);
        assert!(failed.on_end().is_empty());
    }
}
