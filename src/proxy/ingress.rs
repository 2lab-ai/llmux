//! Client ingress: which client protocol a request speaks, and what that
//! protocol needs from the shared forward path.
//!
//! llmux serves three client frontends on one scheduler/lease/retry loop:
//! Claude Code on the Anthropic Messages ingress (`/v1/messages`), Codex on
//! the OpenAI Responses ingress (`/v1/responses`) and the Antigravity CLI
//! (`agy`) on the Google Gemini API ingress (`/v1beta/models/…`). The Messages ingress is the
//! proxy's own wire format, so its body flows through untouched. Every other
//! ingress carries a [`NativeInput`]: the client's body as it arrived, which
//! is served natively on its [`native_group`] and translated to a Messages
//! body ([`messages_request`]) for every other backend, while
//! [`decode`]'s metadata summary feeds the shared routing/activity paths.
//! [`adapt`] converts the shared loop's response back to the client protocol.
//!
//! A new client protocol is one more [`Endpoint`] case in [`origin`], one more
//! [`NativeInput`] variant, and one more arm in each function here; the
//! compiler flags those arms and `Outgoing::shape` in `forward/outgoing.rs`. A
//! translated request needs nothing more: it is served like a Messages one.
//! The compiler does NOT flag these, which a new protocol must check by hand
//! (what the Gemini API did at each, in brackets):
//!
//! - the Responses-only checks behind `responses_input()` [none: the Gemini
//!   API validates in [`decode`], and drops what a backend refuses in
//!   [`messages_request`]];
//! - the native Responses relay in `sse.rs`, selected by the leased group
//!   on the native upstream response [the native Gemini answer goes through
//!   the transform relay and its `NativeStream` reads usage and ends];
//! - the `client_auth` key extraction [Bearer, `x-api-key` or
//!   `x-goog-api-key`, refusals in the Google envelope];
//! - the count-tokens path test [`:countTokens` has its own route in
//!   `server.rs`, answered locally];
//! - `translate_converter` reading `ctx.body` [the native gemini answer takes
//!   `TranslateConverter::GenAi` before that body is read].

use axum::response::{IntoResponse as _, Response};
use bytes::Bytes;
use http::{header, HeaderMap, Method, StatusCode};
use serde_json::Value;

use super::raw_io::Exchange;
use super::{genai, responses};
use crate::provider::responses::{validate_request, CompatibilityReport, ResponsesFlavor};
use crate::routing::BackendGroup;
use crate::tui::Endpoint;

/// Validate Messages tool identity and input once per block. Each adapter owns
/// its argument buffer so a streaming function need not copy every fragment.
#[derive(Debug, Default)]
pub(super) struct MessageTools {
    open: std::collections::HashMap<u64, ToolInput>,
    ids: std::collections::HashSet<String>,
    seen: std::collections::HashSet<u64>,
    server: std::collections::HashSet<u64>,
}

#[derive(Debug)]
pub(super) struct ToolInput {
    snapshot: Option<Value>,
    fragmented: bool,
}

impl ToolInput {
    /// Claude opens every call with `{}` and an empty fragment. Until the stop
    /// reason arrives, a call without arguments looks like one cut short.
    pub fn is_blank(&self, bytes: &str) -> bool {
        bytes.is_empty()
            && self
                .snapshot
                .as_ref()
                .and_then(Value::as_object)
                .is_some_and(serde_json::Map::is_empty)
    }

    /// An empty object at start is a placeholder until the block stops. A
    /// nonempty snapshot and streamed arguments must describe the same call.
    pub fn finish(self, bytes: &str) -> Option<Value> {
        if !self.fragmented {
            return self.snapshot;
        }
        let args: Value = serde_json::from_str(bytes).ok()?;
        let object = args.as_object()?;
        if let Some(initial) = self.snapshot.as_ref().and_then(Value::as_object) {
            if !initial.is_empty() && initial != object {
                return None;
            }
        }
        Some(args)
    }
}

pub(super) enum ToolUpdate<'a> {
    Other,
    Fragment(&'a str),
    Stop(ToolInput),
}

impl MessageTools {
    pub fn unfinished(&self) -> bool {
        !self.open.is_empty()
    }

    pub fn observe<'a>(&mut self, v: &'a Value) -> Result<ToolUpdate<'a>, &'static str> {
        let index = v["index"].as_u64();
        match v["type"].as_str() {
            Some("content_block_start") => {
                let block = &v["content_block"];
                let index = index.ok_or("missing Messages block index")?;
                if !self.seen.insert(index) {
                    return Err("repeated Messages block index");
                }
                if block["type"] == "server_tool_use" {
                    self.server.insert(index);
                } else if block["type"] == "tool_use" {
                    let id = block["id"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .ok_or("missing tool id")?;
                    if block["name"].as_str().is_none_or(|s| s.trim().is_empty())
                        || !self.ids.insert(id.to_owned())
                    {
                        return Err("missing tool name or repeated tool id");
                    }
                    let snapshot = block.get("input");
                    if snapshot.is_some_and(|v| !v.is_object()) {
                        return Err("invalid tool input snapshot");
                    }
                    self.open.insert(
                        index,
                        ToolInput {
                            snapshot: snapshot.cloned(),
                            fragmented: false,
                        },
                    );
                }
            }
            Some("content_block_delta") => {
                let delta = &v["delta"];
                let argument = delta["type"] == "input_json_delta";
                if let Some(input) = index.and_then(|i| self.open.get_mut(&i)) {
                    if !argument {
                        return Err("unexpected delta inside tool input");
                    }
                    input.fragmented = true;
                    return delta["partial_json"]
                        .as_str()
                        .map(ToolUpdate::Fragment)
                        .ok_or("invalid tool input fragment");
                }
                if (argument || delta.get("partial_json").is_some())
                    && !index.is_some_and(|i| self.server.contains(&i))
                {
                    return Err("tool input without an open tool block");
                }
            }
            Some("content_block_stop") => {
                let index = index.ok_or("missing Messages stop index")?;
                self.server.remove(&index);
                if let Some(input) = self.open.remove(&index) {
                    return Ok(ToolUpdate::Stop(input));
                }
            }
            Some(_) => {}
            None => return Err("missing Messages event type"),
        }
        Ok(ToolUpdate::Other)
    }
}

/// Cumulative Messages counters shared by both return adapters. A partial
/// observation cannot establish a prompt total, even with measured cache use.
#[derive(Default, Debug)]
pub(crate) struct MessageUsage {
    input: Option<u64>,
    pub output: Option<u64>,
    pub read: Option<u64>,
    pub write: Option<u64>,
}

impl MessageUsage {
    pub fn update(&mut self, usage: &Value) {
        for (field, target) in [
            ("input_tokens", &mut self.input),
            ("output_tokens", &mut self.output),
            ("cache_read_input_tokens", &mut self.read),
            ("cache_creation_input_tokens", &mut self.write),
        ] {
            if let Some(count) = usage[field].as_u64() {
                *target = Some(count);
            }
        }
    }

    pub fn prompt(&self) -> Option<u64> {
        Some(crate::pricing::prompt_tokens(&crate::tui::TokenCounts {
            input: self.input?,
            cache_read: self.read,
            cache_creation: self.write,
            ..Default::default()
        }))
    }
}

/// The client protocol a request path speaks. Recorded on every activity row
/// as the endpoint origin, independently of the model and the backend that
/// serves it.
pub(crate) fn origin(path: &str) -> Endpoint {
    if responses::is_responses_path(path) {
        Endpoint::OpenAi
    } else if genai::is_genai_path(path) {
        Endpoint::Google
    } else {
        Endpoint::Anthropic
    }
}

/// Does the client-auth gate read this path's client key the OpenAI way
/// (`Authorization: Bearer`, or a matching `x-api-key`)? True for the
/// Responses ingress, the OpenAI model list and the Gemini API ingress (agy
/// sends `Authorization: Bearer <AGY_LLM_GATEWAY_API_KEY>`; `x-goog-api-key`
/// is read there too); every other path presents `x-api-key` only.
pub(crate) fn accepts_bearer_client_key(path: &str) -> bool {
    responses::is_responses_path(path) || path == "/v1/models" || genai::is_genai_path(path)
}

/// A non-Messages client body, kept exactly as the client sent it (after
/// validation) for its native backend and the return conversion.
#[derive(Debug, Clone)]
pub(crate) enum NativeInput {
    /// An OpenAI Responses request (a JSON object).
    Responses(Value),
    /// A Gemini API request: the model and method from the URL path, the
    /// `GenerateContentRequest` body.
    GenAi {
        /// The model the request is routed and served as
        /// ([`genai::served_model`] of the path's model).
        model: String,
        method: genai::Method,
        body: Value,
    },
}

impl NativeInput {
    /// The Responses request body, when this is the Responses ingress.
    pub(crate) fn responses(&self) -> Option<&Value> {
        match self {
            NativeInput::Responses(input) => Some(input),
            NativeInput::GenAi { .. } => None,
        }
    }
}

/// Decode the buffered ingress body for `origin`: the Messages-shaped body the
/// shared routing/metering/activity paths read, plus the native input when the
/// client did not speak Messages. `Err` is the `(status, detail)` of a request
/// refused before anything else runs (wrong method, not a JSON object).
///
/// - Messages: the body as-is, no native input.
/// - Responses: POST only; the body must be a JSON object; the metadata body
///   is [`responses::metadata_request`]'s summary (model, effort, service tier,
///   instructions, last user text) — never forwarded upstream.
/// - Gemini API: the model and method come from `path`
///   (`/v1beta/models/{model}:{method}`; anything else is a 404); POST only;
///   `streamGenerateContent` / `generateContent` only (`countTokens` is
///   answered before the forward path); the body must be a
///   `GenerateContentRequest`; the metadata body is
///   [`genai::metadata_request`]'s summary.
pub(crate) fn decode(
    origin: Endpoint,
    method: &Method,
    path: &str,
    body: &Bytes,
) -> Result<(Bytes, Option<NativeInput>), (StatusCode, String)> {
    match origin {
        Endpoint::Anthropic => Ok((body.clone(), None)),
        Endpoint::OpenAi => {
            if method != Method::POST {
                return Err((
                    StatusCode::METHOD_NOT_ALLOWED,
                    "Responses requires POST".to_string(),
                ));
            }
            let input =
                responses::validate(body).map_err(|detail| (StatusCode::BAD_REQUEST, detail))?;
            Ok((
                responses::metadata_request(&input),
                Some(NativeInput::Responses(input)),
            ))
        }
        Endpoint::Google => {
            let (model, genai_method) = genai::parse_target(path)?;
            if method != Method::POST {
                return Err((
                    StatusCode::METHOD_NOT_ALLOWED,
                    format!("models/{model} requires POST"),
                ));
            }
            if genai_method == genai::Method::CountTokens {
                return Err((
                    StatusCode::NOT_FOUND,
                    format!("models/{model}:countTokens is answered by its own route"),
                ));
            }
            let body = genai::validate(body).map_err(|detail| (StatusCode::BAD_REQUEST, detail))?;
            let model = genai::served_model(&model);
            Ok((
                genai::metadata_request(&model, &body),
                Some(NativeInput::GenAi {
                    model,
                    method: genai_method,
                    body,
                }),
            ))
        }
    }
}

/// A local `invalid_request_error` in the error envelope `origin`'s clients
/// read: the OpenAI `{"error":{…,"code":null,"param":null}}` shape on the
/// Responses ingress, the Google `{"error":{"code","message","status"}}`
/// shape on the Gemini API ingress, the Anthropic `{"type":"error",…}` shape
/// on Messages.
///
/// The client-auth gate's key-registry refusals (denied / suspended / revoked)
/// keep the Anthropic `authentication_error` shape on the Messages and
/// Responses paths, as they always have; on the Gemini API paths the gate
/// answers through here with the Google envelope.
pub(crate) fn error(origin: Endpoint, status: StatusCode, detail: &str) -> Response {
    match origin {
        Endpoint::OpenAi => responses::error(status, detail),
        Endpoint::Google => genai::error(status, detail),
        Endpoint::Anthropic => {
            super::forward::error_response(status, "invalid_request_error", detail)
        }
    }
}

/// The backend group that serves this input natively (its own wire format,
/// no Messages round trip): Codex for Responses, gemini for the Gemini API.
/// Every other group gets [`messages_request`].
pub(crate) fn native_group(native: &NativeInput) -> Option<BackendGroup> {
    match native {
        NativeInput::Responses(_) => Some(BackendGroup::Codex),
        NativeInput::GenAi { .. } => Some(BackendGroup::Gemini),
    }
}

/// One translation for the leased backend, not a cache on the client request.
/// Dispatch consumes the same body that passed preflight before refresh.
pub(crate) struct Translated {
    pub body: Value,
    pub report: CompatibilityReport,
}

pub(crate) fn messages_request(
    native: &NativeInput,
    served: BackendGroup,
    gemini: &crate::provider::gemini::GeminiProvider,
) -> Result<Translated, String> {
    let input = match native {
        NativeInput::Responses(input) => input,
        NativeInput::GenAi { model, body, .. } => {
            return Ok(Translated {
                body: genai::request::messages_request(model, body, served)?,
                report: CompatibilityReport::default(),
            })
        }
    };
    let mut translated = responses::translate(input, served)?;
    // Report the second leg's losses under the client's field names, not
    // those of the intermediate Messages request.
    let adapter = match served {
        BackendGroup::Grok => validate_request(&translated.body, ResponsesFlavor::Grok, false),
        BackendGroup::Gemini => gemini.validate_request(&translated.body),
        _ => return Ok(translated),
    }
    .map_err(|e| {
        e.to_string()
            .replacen("output_config.format", "text.format", 1)
    })?;
    let field = |name| match name {
        "max_tokens" => "max_output_tokens",
        "max_tokens_semantics" => "max_output_tokens_semantics",
        "disable_parallel_tool_use" => "parallel_tool_calls",
        other => other,
    };
    translated
        .report
        .omitted_fields
        .extend(adapter.omitted_fields.into_iter().map(field));
    translated
        .report
        .warnings
        .extend(adapter.warnings.into_iter().map(field));
    Ok(translated)
}

/// Convert the shared loop's answer back to the client protocol of `native`, and
/// store the raw record of both sides, here where that protocol is spoken.
/// Messages requests have no native input and are relayed as they are.
pub(crate) async fn adapt(
    response: Response,
    native: NativeInput,
    exchange: Option<Exchange>,
) -> Response {
    if !response.status().is_success() {
        return adapt_error(response, &native, exchange).await;
    }
    match native {
        NativeInput::Responses(input) => responses::adapt(response, input, exchange).await,
        NativeInput::GenAi { model, method, .. } => {
            genai::response::adapt(response, model, method, exchange).await
        }
    }
}

/// An answer that is an error, in the envelope of the client's protocol: what the
/// upstream said (credentials masked), the same status, `retry-after` kept. A page
/// for people is quoted, as a Messages client gets to read it too. Data without a
/// message, or that cannot be parsed, is not: it can be anything.
async fn adapt_error(
    response: Response,
    native: &NativeInput,
    exchange: Option<Exchange>,
) -> Response {
    let status = response.status();
    let retry = response.headers().get(header::RETRY_AFTER).cloned();
    let page_for_people = is_for_people(response.headers());
    let received = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let page = serde_json::from_slice::<Value>(&received).map_err(|_| {
        let page = String::from_utf8_lossy(&received);
        let quoted = if page_for_people { 2000 } else { 0 };
        page.trim().chars().take(quoted).collect::<String>()
    });
    let detail = match &page {
        Ok(value) => error_message(value).unwrap_or_default(),
        Err(text) => text,
    };
    let detail = match detail {
        "" => format!("llmux upstream failure ({status})"),
        detail => super::logging::mask_credentials(detail),
    };
    let body = match native {
        NativeInput::Responses(_) => {
            let value = page.as_ref().ok();
            responses::error_body(&detail, value.and_then(|v| v["error"]["code"].as_str()))
        }
        NativeInput::GenAi { .. } => {
            serde_json::json!({"error": genai::error_object(status, &detail)})
        }
    };
    let mut out = (status, axum::Json(&body)).into_response();
    if let Some(retry) = retry {
        out.headers_mut().insert(header::RETRY_AFTER, retry);
    }
    if let Some(exchange) = exchange {
        let sent = super::forward::redacted_header_pairs(out.headers());
        exchange.finish(status, sent, body.to_string().as_bytes(), &received[..]);
    }
    out
}

/// Whether a body is plain text or HTML by its `content-type`, or says nothing. All
/// the rest is data for programs.
fn is_for_people(headers: &HeaderMap) -> bool {
    let Some(kind) = headers.get(header::CONTENT_TYPE) else {
        return true;
    };
    let kind = kind.as_bytes().split(|byte| *byte == b';').next();
    let kind = kind.unwrap_or_default().trim_ascii();
    kind.eq_ignore_ascii_case(b"text/plain") || kind.eq_ignore_ascii_case(b"text/html")
}

#[cfg(test)]
mod sibling_calls {
    use super::*;
    use axum::body::Body;
    use serde_json::json;
    use tokio_stream::StreamExt;

    // Check the complete public wire here. Per-event release timing belongs
    // to the two converter tests, independently of HTTP chunk boundaries.
    async fn turn(responses: bool, stream: bool, end: &str) -> (StatusCode, Vec<Vec<Value>>) {
        let mut events = vec![
            json!({"type":"message_start","message":{"id":"msg","usage":{"input_tokens":7}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"partial"}}),
            json!({"type":"content_block_stop","index":0}),
        ];
        for (index, id, name, args) in [
            (1, "broken", "bad", "{"),
            (2, "b", "files__read", r#"{"path":"p"}"#),
            (3, "c", "files__edit", r#"{"input":"change"}"#),
            (4, "d", "tool_search", r#"{"query":"x"}"#),
        ] {
            if end == "clean" && index == 1 {
                continue;
            }
            let name = if end == "custom_cap" && index == 1 {
                "files__edit"
            } else {
                name
            };
            events.extend([
                json!({"type":"content_block_start","index":index,"content_block":{"type":"tool_use","name":name,"id":id}}),
                json!({"type":"content_block_delta","index":index,"delta":{"type":"input_json_delta","partial_json":args}}),
            ]);
            if end != "open_cap" || index != 1 {
                events.push(json!({"type":"content_block_stop","index":index}));
            }
        }
        if end == "missing_stop" {
            // Even complete JSON is not confirmation without a block stop.
            events.extend([
                json!({"type":"content_block_start","index":9,"content_block":{"type":"tool_use","name":"files__read","id":"open"}}),
                json!({"type":"content_block_delta","index":9,"delta":{"type":"input_json_delta","partial_json":r#"{"path":"unconfirmed"}"#}}),
            ]);
        }
        events.extend([
            json!({"type":"content_block_start","index":5,"content_block":{"type":"text","text":"tail"}}),
            json!({"type":"content_block_stop","index":5}),
            json!({"type":"message_delta","delta":{"stop_reason":match end {
                "clean" | "tool_use" => "tool_use", "end_turn" => "end_turn", _ => "max_tokens"
            }},"usage":{"output_tokens":9}}),
        ]);
        match end {
            "error" => events.push(json!({"type":"error","error":{"message":"failed"}})),
            "eof" | "abort" => (),
            _ => events.push(json!({"type":"message_stop"})),
        }
        let mut chunks: Vec<_> = events
            .iter()
            .map(|e| Ok(Bytes::from(format!("data: {e}\n\n"))))
            .collect();
        if end == "abort" {
            chunks.push(Err(std::io::Error::other("aborted")));
        }
        let response = Response::new(Body::from_stream(tokio_stream::iter(chunks)));
        let client = if responses {
            NativeInput::Responses(
                json!({"model":"m","stream":stream,"tools":[{"type":"tool_search"},
                {"type":"namespace","name":"files","tools":[{"type":"function","name":"read"},{"type":"custom","name":"edit"}]}]}),
            )
        } else {
            NativeInput::GenAi {
                model: "m".into(),
                method: if stream {
                    genai::Method::StreamGenerateContent
                } else {
                    genai::Method::GenerateContent
                },
                body: json!({}),
            }
        };
        let out = adapt(response, client, None).await;
        let status = out.status();
        if !stream {
            let bytes = axum::body::to_bytes(out.into_body(), 1 << 20)
                .await
                .unwrap();
            return (status, vec![vec![serde_json::from_slice(&bytes).unwrap()]]);
        }
        let mut chunks = out.into_body().into_data_stream();
        let mut result = Vec::new();
        while let Some(chunk) = chunks.next().await {
            result.push(
                std::str::from_utf8(&chunk.unwrap())
                    .unwrap()
                    .lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .map(|v| serde_json::from_str(v).unwrap())
                    .collect(),
            );
        }
        (status, result)
    }

    fn check_output_indices(chunks: &[Vec<Value>]) {
        let events = chunks.iter().flatten().collect::<Vec<_>>();
        let items = events.last().unwrap()["response"]["output"]
            .as_array()
            .unwrap();
        let mut added = 0;
        for (sequence, e) in events.iter().enumerate() {
            assert_eq!(e["sequence_number"], sequence);
            let Some(index) = e["output_index"].as_u64() else {
                continue;
            };
            if e["type"] == "response.output_item.added" {
                assert_eq!(index, added);
                added += 1;
            }
            assert!(index < added, "event before item start: {e}");
            let id = e.get("item_id").unwrap_or(&e["item"]["id"]);
            assert_eq!(*id, items[index as usize]["id"], "{e}");
        }
        assert_eq!(added as usize, items.len());
    }

    async fn fails_closed(responses: bool) {
        for end in ["tool_use", "end_turn", "error", "eof", "abort"] {
            for stream in [true, false] {
                let (status, chunks) = turn(responses, stream, end).await;
                assert_eq!(status.is_success(), stream);
                let last = chunks.last().unwrap().last().unwrap();
                if responses && stream {
                    assert_eq!(last["type"], "response.failed");
                    check_output_indices(&chunks);
                } else {
                    assert!(last["error"].is_object(), "{last}");
                }
                let body = json!(chunks).to_string();
                assert!(
                    !body.contains("functionCall")
                        && !body.contains("arguments.done")
                        && !body.contains("\"call_id\":\"b\"")
                        && !body.contains("custom_tool_call")
                        && !body.contains("tool_search_call"),
                    "{end} stream={stream}: {body}"
                );
                if stream {
                    assert!(body.contains("partial") && body.contains("tail"));
                }
            }
        }
    }

    #[tokio::test]
    async fn responses_discard_siblings_on_failure() {
        fails_closed(true).await;
    }

    #[tokio::test]
    async fn gemini_discards_siblings_on_failure() {
        fails_closed(false).await;
    }

    #[tokio::test]
    async fn responses_release_siblings_only_at_confirmed_cap() {
        for end in [
            "custom_cap",
            "max_tokens",
            "open_cap",
            "missing_stop",
            "clean",
        ] {
            for stream in [true, false] {
                let (status, chunks) = turn(true, stream, end).await;
                assert_eq!(status, StatusCode::OK);
                let last = chunks.last().unwrap();
                let terminal = last.last().unwrap();
                let response = if stream {
                    &terminal["response"]
                } else {
                    terminal
                };
                assert_eq!(
                    response["status"],
                    if end == "clean" {
                        "completed"
                    } else {
                        "incomplete"
                    }
                );
                assert_eq!(response["usage"]["total_tokens"], 16);
                let items = response["output"].as_array().unwrap();
                assert_eq!(items.len(), 5);
                assert_eq!(items[0]["content"][0]["text"], "partial");
                assert_eq!(items[1]["arguments"], r#"{"path":"p"}"#);
                assert_eq!(items[1]["namespace"], "files");
                assert_eq!(items[2]["type"], "custom_tool_call");
                assert_eq!(items[2]["namespace"], "files");
                assert_eq!(items[2]["name"], "edit");
                assert_eq!(items[2]["input"], "change");
                assert_eq!(items[3]["type"], "tool_search_call");
                assert_eq!(items[4]["content"][0]["text"], "tail");
                if stream {
                    let events: Vec<_> = chunks.iter().flatten().collect();
                    check_output_indices(&chunks);
                    assert!(events.iter().all(|e| !matches!(
                        e["item"]["call_id"].as_str(),
                        Some("broken" | "open")
                    )));
                    let deltas: String = events
                        .iter()
                        .filter(|e| e["type"] == "response.function_call_arguments.delta")
                        .map(|e| e["delta"].as_str().unwrap())
                        .collect();
                    assert_eq!(deltas, items[1]["arguments"]);
                    let done: Vec<_> = events
                        .iter()
                        .filter(|e| e["type"] == "response.output_item.done")
                        .map(|e| e["item"].clone())
                        .collect();
                    assert_eq!(&done, items);
                    let args = events
                        .iter()
                        .find(|e| e["type"] == "response.function_call_arguments.done")
                        .unwrap();
                    assert_eq!(args["item_id"], items[1]["id"]);
                    assert_eq!(args["output_index"], 1);
                }
            }
        }
    }

    #[tokio::test]
    async fn gemini_releases_siblings_only_at_confirmed_cap() {
        for end in ["max_tokens", "clean"] {
            for stream in [true, false] {
                let (status, chunks) = turn(false, stream, end).await;
                assert_eq!(status, StatusCode::OK);
                let last = chunks.last().unwrap();
                let terminal = last.last().unwrap();
                assert_eq!(terminal["usageMetadata"]["totalTokenCount"], 16);
                assert_eq!(
                    terminal["candidates"][0]["finishReason"],
                    if end == "clean" { "STOP" } else { "MAX_TOKENS" }
                );
                let parts: Vec<_> = chunks
                    .iter()
                    .flatten()
                    .flat_map(|v| v["candidates"][0]["content"]["parts"].as_array().unwrap())
                    .collect();
                assert_eq!(parts[0]["text"], "partial");
                assert_eq!(
                    parts[1]["functionCall"],
                    json!({"name":"files__read","id":"b","args":{"path":"p"}})
                );
                assert_eq!(parts[2]["functionCall"]["id"], "c");
                assert_eq!(parts[3]["functionCall"]["id"], "d");
                assert_eq!(parts[4]["text"], "tail");
            }
        }
    }
}

/// The reason in an upstream's error body, wherever that backend puts it.
pub(super) fn error_message(body: &serde_json::Value) -> Option<&str> {
    ["/error/message", "/detail", "/message"]
        .iter()
        .find_map(|at| body.pointer(at)?.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_follows_the_responses_paths() {
        for path in ["/v1/responses", "/responses", "/v1/responses?x=1"] {
            assert_eq!(origin(path), Endpoint::OpenAi, "{path}");
        }
        for path in [
            "/v1beta/models",
            "/v1beta/models/gpt-6.2-sol:streamGenerateContent?alt=sse",
            "/v1beta:fetchDefaultConfig",
        ] {
            assert_eq!(origin(path), Endpoint::Google, "{path}");
        }
        for path in [
            "/v1/messages",
            "/v1/messages/count_tokens",
            "/v1/models",
            "/",
        ] {
            assert_eq!(origin(path), Endpoint::Anthropic, "{path}");
        }
    }

    #[test]
    fn bearer_client_keys_are_read_on_the_openai_paths_only() {
        assert!(accepts_bearer_client_key("/v1/responses"));
        assert!(accepts_bearer_client_key("/responses"));
        assert!(accepts_bearer_client_key("/v1/models"));
        assert!(accepts_bearer_client_key("/v1beta/models"));
        assert!(accepts_bearer_client_key(
            "/v1beta/models/x:streamGenerateContent"
        ));
        assert!(!accepts_bearer_client_key("/v1/messages"));
        assert!(!accepts_bearer_client_key("/models"));
    }

    #[test]
    fn decode_passes_messages_through_and_summarizes_responses() {
        let messages = Bytes::from_static(br#"{"model":"opus","messages":[]}"#);
        let (body, native) = decode(
            Endpoint::Anthropic,
            &Method::POST,
            "/v1/messages",
            &messages,
        )
        .unwrap();
        assert_eq!(body, messages);
        assert!(native.is_none());

        let input = Bytes::from_static(br#"{"model":"gpt-x","input":"hi"}"#);
        let (body, native) =
            decode(Endpoint::OpenAi, &Method::POST, "/v1/responses", &input).unwrap();
        let native = native.expect("Responses carries its native input");
        assert_eq!(native.responses().unwrap()["input"], "hi");
        assert_eq!(native_group(&native), Some(BackendGroup::Codex));
        let summary: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(summary["model"], "gpt-x");
        assert_eq!(summary["_llmux_native_responses"], true);

        assert_eq!(
            decode(Endpoint::OpenAi, &Method::GET, "/v1/responses", &input).unwrap_err(),
            (
                StatusCode::METHOD_NOT_ALLOWED,
                "Responses requires POST".to_string()
            )
        );
        assert_eq!(
            decode(
                Endpoint::OpenAi,
                &Method::POST,
                "/v1/responses",
                &Bytes::from_static(b"[]")
            )
            .unwrap_err(),
            (
                StatusCode::BAD_REQUEST,
                "body must be a JSON object".to_string()
            )
        );
    }

    #[test]
    fn decode_reads_the_gemini_model_and_method_from_the_path() {
        let body = Bytes::from_static(
            br#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}],"generationConfig":{"thinkingConfig":{"thinkingLevel":"LOW"}}}"#,
        );
        let path = "/v1beta/models/claude-opus-4-8:streamGenerateContent?alt=sse";
        let (summary, native) = decode(Endpoint::Google, &Method::POST, path, &body).unwrap();
        let native = native.expect("the Gemini API carries its native input");
        let NativeInput::GenAi {
            model,
            method,
            body: input,
        } = &native
        else {
            panic!("{native:?}");
        };
        assert_eq!(model, "claude-opus-4-8[1m]", "served as its catalog row");
        assert_eq!(*method, genai::Method::StreamGenerateContent);
        assert_eq!(input["contents"][0]["parts"][0]["text"], "hi");
        assert!(native.responses().is_none());
        assert_eq!(native_group(&native), Some(BackendGroup::Gemini));
        let summary: Value = serde_json::from_slice(&summary).unwrap();
        assert_eq!(summary["model"], "claude-opus-4-8[1m]");
        assert_eq!(summary["output_config"]["effort"], "low");
        let gemini = crate::provider::gemini::GeminiProvider::new("");
        let messages = messages_request(&native, BackendGroup::Claude, &gemini)
            .unwrap()
            .body;
        assert_eq!(messages["model"], "claude-opus-4-8[1m]");
        assert_eq!(messages["messages"][0]["content"][0]["text"], "hi");

        assert_eq!(
            decode(Endpoint::Google, &Method::GET, path, &body)
                .unwrap_err()
                .0,
            StatusCode::METHOD_NOT_ALLOWED
        );
        for bad in ["/v1beta:fetchDefaultConfig", "/v1beta/models/x:countTokens"] {
            assert_eq!(
                decode(Endpoint::Google, &Method::POST, bad, &body)
                    .unwrap_err()
                    .0,
                StatusCode::NOT_FOUND,
                "{bad}"
            );
        }
        assert_eq!(
            decode(
                Endpoint::Google,
                &Method::POST,
                path,
                &Bytes::from_static(b"{}")
            )
            .unwrap_err(),
            (
                StatusCode::BAD_REQUEST,
                "contents must be an array".to_string()
            )
        );
    }

    #[tokio::test]
    async fn error_picks_the_envelope_of_the_client_protocol() {
        let body = |response: Response| async move {
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 16)
                .await
                .unwrap();
            serde_json::from_slice::<Value>(&bytes).unwrap()
        };
        let openai = error(Endpoint::OpenAi, StatusCode::BAD_REQUEST, "nope");
        assert_eq!(openai.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            body(openai).await,
            serde_json::json!({"error":{"type":"invalid_request_error","message":"nope","code":null,"param":null}})
        );
        let google = error(Endpoint::Google, StatusCode::BAD_REQUEST, "nope");
        assert_eq!(google.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            body(google).await,
            serde_json::json!({"error":{"code":400,"message":"nope","status":"INVALID_ARGUMENT"}})
        );
        let anthropic = error(Endpoint::Anthropic, StatusCode::BAD_REQUEST, "nope");
        assert_eq!(anthropic.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            body(anthropic).await,
            serde_json::json!({"type":"error","error":{"type":"invalid_request_error","message":"nope"}})
        );
    }

    #[test]
    fn the_reason_of_an_upstream_error_is_found_in_every_shape() {
        use serde_json::json;
        for (body, reason) in [
            (json!({"error": {"message": "a"}, "detail": "b"}), Some("a")),
            (json!({"detail": "b", "message": "c"}), Some("b")),
            (json!({"message": "c"}), Some("c")),
            (json!({"error": "text"}), None),
        ] {
            assert_eq!(error_message(&body), reason, "{body}");
        }
    }

    /// What went wrong, the status and `retry-after` stay, credentials do not. The
    /// raw record has what the client got next to what the upstream said.
    #[tokio::test]
    async fn an_upstream_error_comes_in_the_envelope_of_the_client() {
        use serde_json::json;
        let dir = std::env::temp_dir().join(format!("llmux-adapt-error-{}", ulid::Ulid::new()));
        let path = dir.join("raw-io.jsonl");
        let too_long = json!("context_length_exceeded");
        let coded = json!({"error":{"code":"context_length_exceeded","message":"Too big."}});
        let key = "sk-ant-api03-AAAABBBBCCCC";
        let nothing = || crate::proxy::raw_io::KeptBody::of(&Bytes::new(), 0);
        let config = crate::config::Config::default();
        let live = std::sync::Arc::new(crate::proxy::server::SettingsLive::from_config(&config));
        let nameless = "llmux upstream failure (429 Too Many Requests)";
        let as_json = Some("application/json; charset=utf-8");
        let as_text = Some("text/plain; name=\"réponse.json\"");
        for (id, (kind, said, message, code)) in [
            (
                Some("Application/Problem+JSON"),
                coded.to_string(),
                "Too big.",
                too_long.clone(),
            ),
            (
                as_json,
                json!({"error":{"message":"Prompt is too long."}}).to_string(),
                "Prompt is too long.",
                too_long,
            ),
            (
                as_json,
                json!({"detail":format!("Bad key {key}")}).to_string(),
                "Bad key sk-ant-api03-AA...",
                Value::Null,
            ),
            (
                Some("Text/HTML; charset=UTF-8"),
                format!(" <h1>blocked</h1> {key}\n"),
                "<h1>blocked</h1> sk-ant-api03-AA...",
                Value::Null,
            ),
            (
                as_text,
                "[quota] resets at 18:00".into(),
                "[quota] resets at 18:00",
                Value::Null,
            ),
            (as_text, String::new(), nameless, Value::Null),
            (None, "try later".into(), "try later", Value::Null),
            (
                Some("text/x-json"),
                r#"{"debug":{"host":"internal""#.into(),
                nameless,
                Value::Null,
            ),
            (
                as_json,
                format!(r#"["internal",{}1{}]"#, "[".repeat(130), "]".repeat(130)),
                nameless,
                Value::Null,
            ),
            (
                Some("application/xml"),
                "<debug>internal</debug>".into(),
                nameless,
                Value::Null,
            ),
            (
                as_json,
                json!({"error":{"code":"rate_limited","debug":{"host":"internal"}}}).to_string(),
                nameless,
                json!("rate_limited"),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            for openai in [true, false] {
                let id = id as u64 * 2 + u64::from(openai);
                let native = if openai {
                    NativeInput::Responses(json!({"model":"m","stream":true}))
                } else {
                    NativeInput::GenAi {
                        model: "m".into(),
                        method: genai::Method::StreamGenerateContent,
                        body: json!({}),
                    }
                };
                let exchange = Exchange {
                    path: path.clone(),
                    id,
                    group: None,
                    model: None,
                    account: None,
                    pool: None,
                    started: std::time::Instant::now(),
                    request: nothing(),
                    request_headers: Vec::new(),
                    max_body: 1024,
                    upstream: Some(crate::proxy::raw_io::UpstreamLeg {
                        url: "https://api.example.com".into(),
                        request_headers: Vec::new(),
                        request: nothing(),
                        reply: crate::proxy::raw_io::Reply::Converted,
                    }),
                    live: live.clone(),
                };
                let mut refusal = Response::builder()
                    .status(StatusCode::TOO_MANY_REQUESTS)
                    .header(header::RETRY_AFTER, "7")
                    .body(axum::body::Body::from(said.clone()))
                    .unwrap();
                if let Some(kind) = kind {
                    let kind = kind.as_bytes().try_into().unwrap();
                    refusal.headers_mut().insert(header::CONTENT_TYPE, kind);
                }
                let out = adapt(refusal, native, Some(exchange)).await;
                assert_eq!(out.status(), StatusCode::TOO_MANY_REQUESTS);
                assert_eq!(out.headers()[header::RETRY_AFTER], "7");
                assert_eq!(out.headers()[header::CONTENT_TYPE], "application/json");
                let body = axum::body::to_bytes(out.into_body(), 4096).await.unwrap();
                let expected = if openai {
                    json!({"type":"invalid_request_error","message":message,"code":code,"param":null})
                } else {
                    json!({"code":429,"message":message,"status":"RESOURCE_EXHAUSTED"})
                };
                let shown: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(shown, json!({ "error": expected }), "{said}");

                let records = crate::proxy::raw_io::load_all(&path);
                let record = records.iter().find(|r| r.id == id).expect("stored");
                assert_eq!(record.status, Some(429));
                assert_eq!(record.response_body.as_bytes(), body);
                let sent = record.response_headers.as_ref().expect("captured");
                assert!(sent.contains(&("retry-after".into(), "7".into())));
                let upstream = record.upstream.as_ref().expect("both sides");
                assert_eq!(upstream.response_body.as_deref(), Some(said.as_str()));
            }
        }
    }
}
