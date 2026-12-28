//! The way back: an answer the client may have goes to it, byte for byte or
//! converted, and its end is booked once, the same way for every stream
//! ([`RelayCapture::finish`]).

use tokio_stream::StreamExt as _;

use super::super::auto_classifier;
use super::super::codex_trace::CodexTrace;
use super::super::raw_io::{Body, Exchange, HeaderPairs};
use super::super::sse::{RawCapture, StreamTiming, StreamUsage};
use super::*;

/// What the end of a streamed answer needs. It moves into the pump of the stream:
/// the handler that read the request has returned by then.
pub(super) struct RelayCapture {
    /// The status the client got.
    status: StatusCode,
    totals: Arc<super::super::server::UsageTotals>,
    logger: Option<Arc<super::super::logging::RequestLogger>>,
    pub request_id: u64,
    pub sections: Vec<String>,
    pub log_enabled: bool,
    pub activity: RequestActivity,
    /// The raw record, and the headers the client got.
    pub raw: Option<(Exchange, HeaderPairs)>,
}

/// How a stream ended, as its pump saw it.
pub(super) struct StreamEnd {
    pub usage: StreamUsage,
    pub timing: StreamTiming,
    /// The transport broke, or the stream stopped before its last event.
    pub error: Option<String>,
    /// The converter could not make a whole message of it.
    pub unconverted: bool,
    /// The first bytes the client got, for the request log, with a word on what
    /// they are.
    pub excerpt: (&'static str, Vec<u8>),
    /// What the client got, for the raw record.
    pub delivered: RawCapture,
    /// What the upstream sent, where that is not the same.
    pub received: Option<RawCapture>,
}

impl StreamEnd {
    /// Whether the PROVIDER failed: a transport break, a message the converter
    /// could not finish, or an SSE `error` event, which comes under a clean 200.
    /// Never after the client hung up: everything seen then describes our own
    /// cancellation.
    pub fn provider_failed(&self) -> bool {
        !self.timing.client_gone
            && (self.error.is_some() || self.unconverted || self.timing.saw_error_event)
    }
}

impl ForwardContext {
    /// Take the log sections but leave the request intact for `ingress::adapt`.
    pub(super) fn take_relay_capture(
        &mut self,
        state: &AppState,
        account: &AccountId,
        status: StatusCode,
        headers: &HeaderMap,
    ) -> RelayCapture {
        let mut activity = self.activity(state, Some(account));
        // A native ingress converts once more. Its row waits for that.
        activity.delivery =
            (self.native.is_some() && status.is_success() && state.events.is_some())
                .then(ReturnActivity::default);
        RelayCapture {
            status,
            totals: state.totals.clone(),
            logger: state.logger.clone(),
            request_id: self.request_id,
            sections: std::mem::take(&mut self.sections),
            log_enabled: self.log_enabled,
            activity,
            raw: self
                .relay_exchange(state)
                .map(|raw| (raw, redacted_header_pairs(headers))),
        }
    }

    /// The raw record of an answer the client got in one piece.
    fn store_raw(
        &mut self,
        state: &AppState,
        status: StatusCode,
        headers: &HeaderMap,
        delivered: &[u8],
        received: Body<'_>,
    ) {
        if let Some(raw) = self.relay_exchange(state) {
            raw.finish(status, redacted_header_pairs(headers), delivered, received);
        }
    }
}

impl RelayCapture {
    /// How much of a stream to keep for the raw record: nothing without one, so
    /// that no relay pins megabytes only to drop them.
    fn kept(&self) -> usize {
        self.raw.as_ref().map_or(0, |(raw, _)| raw.max_body)
    }

    /// The end of every streamed answer: count the usage, store the raw record,
    /// write the request log, publish the row, and let go of the account last. It
    /// stays leased for as long as the stream runs, so an account is never
    /// switched in the middle of an answer.
    fn finish(mut self, lease: AccountLease, end: StreamEnd) {
        let account = lease.account_id();
        let failed = end.provider_failed();
        if let Some(error) = end.error.as_ref().filter(|_| failed) {
            tracing::warn!(id = self.activity.activity_id, %account, %error, "upstream broke off in the middle of an answer");
        }
        self.totals.record_usage(account, &end.usage);
        if let Some((raw, headers)) = self.raw {
            let received = end.received.as_ref().unwrap_or(&end.delivered);
            raw.finish(self.status, headers, &end.delivered, received);
        }
        if self.log_enabled {
            let (what, excerpt) = end.excerpt;
            self.sections.push(format!(
                "=== RESPONSE BODY ({what}, first {} bytes) ===\n{}",
                excerpt.len(),
                String::from_utf8_lossy(&excerpt)
            ));
            if let Some(error) = end.error {
                self.sections
                    .push(format!("=== ERROR ===\nstream aborted: {error}"));
            }
            if let Some(logger) = self.logger {
                logger.write(self.request_id, self.sections);
            }
        }
        let class = served_class(end.usage.unbilled_refusal, end.usage.us_inference);
        self.activity
            .finish(self.status, end.usage, class, end.timing, failed);
        drop(lease);
    }
}

/// Headers stripped from the upstream response before relaying. We never
/// decompress (accept-encoding was dropped on the way up), so
/// `content-encoding` passes through untouched; `content-length` is
/// recomputed by hyper from the (byte-identical) relayed body.
pub(super) fn sanitize_response_headers(headers: &HeaderMap) -> HeaderMap {
    let mut out = headers.clone();
    for name in [
        "transfer-encoding",
        "connection",
        "keep-alive",
        "trailer",
        "upgrade",
        "proxy-authenticate",
        "content-length",
    ] {
        out.remove(name);
    }
    out
}

/// Relay an answer as it came: a stream byte for byte, anything else in one piece.
pub(super) async fn relay(
    state: &AppState,
    ctx: &mut ForwardContext,
    lease: AccountLease,
    response: reqwest::Response,
    threaded: Option<Threaded>,
) -> Response {
    let headers = sanitize_response_headers(response.headers());
    ctx.log(format!(
        "=== RESPONSE {} ===\n{}",
        response.status(),
        format_headers(response.headers())
    ));
    let is_sse = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.contains("text/event-stream"));
    if is_sse {
        relay_stream(state, ctx, lease, response, headers, threaded)
    } else {
        relay_whole(state, ctx, lease, response, headers, threaded).await
    }
}

/// The usage is read on the side, from the bytes the client already has.
fn relay_stream(
    state: &AppState,
    ctx: &mut ForwardContext,
    lease: AccountLease,
    response: reqwest::Response,
    headers: HeaderMap,
    threaded: Option<Threaded>,
) -> Response {
    let account = lease.account_id().clone();
    let status = response.status();
    let relay = ctx.take_relay_capture(state, &account, status, &headers);
    let delivery = relay.activity.delivery.clone();
    // A thread goes on only from an answer that was read to its end.
    let kept = match &threaded {
        Some(_) => relay.kept().max(threads::ANSWER_BYTES),
        None => relay.kept(),
    };
    // The speed the request asked for each attempt, for the sub-usages a
    // fallback turn or an advisor call reports (#278).
    let requested_speed = sse::RequestedSpeed::from_body(&ctx.body);
    let body = sse::passthrough_body(
        response,
        BODY_LOG_LIMIT,
        kept,
        Duration::from_secs(state.config.proxy.forward_idle_timeout_secs),
        ctx.note_reasoning(state, &account),
        move |mut usage, excerpt, delivered, error, timing| {
            // First: the client may already be sending its next turn.
            if let Some(threaded) = threaded {
                let whole = delivered.total() == delivered.bytes().len();
                if status.is_success() && error.is_none() && whole {
                    threaded.record(&account, delivered.bytes(), true);
                }
            }
            usage.mark_sub_speeds(&requested_speed);
            let end = StreamEnd {
                usage,
                timing,
                error,
                unconverted: false,
                excerpt: ("streamed", excerpt),
                delivered,
                received: None,
            };
            relay.finish(lease, end);
        },
    );
    answer(status, headers, body, delivery)
}

/// Read to its end before the client gets any of it, so that the log, the usage
/// and the raw record have all of it.
async fn relay_whole(
    state: &AppState,
    ctx: &mut ForwardContext,
    lease: AccountLease,
    response: reqwest::Response,
    headers: HeaderMap,
    threaded: Option<Threaded>,
) -> Response {
    let account = lease.account_id();
    let status = response.status();
    let bytes = match response.bytes().await {
        Ok(bytes) => bytes,
        Err(err) => {
            // Nothing was sent yet, so the client can send its request again.
            let err = error_chain(&err);
            tracing::warn!(id = ctx.activity_id, %account, error = %err, "upstream body read failed");
            ctx.log(format!("=== ERROR ===\nbody read failed: {err}"));
            ctx.flush_log(state);
            ctx.emit_finished(state, Some(account), StatusCode::BAD_GATEWAY, None);
            return transient_response(&format!("upstream body read failed: {err}"));
        }
    };
    if let Some(threaded) = threaded.filter(|_| status.is_success()) {
        threaded.record(account, &bytes, false);
    }
    if let Some(sent_back) = &ctx.reasoning {
        let message = serde_json::from_slice(&bytes).unwrap_or_default();
        state
            .reasoning
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .note(affinity::Answer::to(sent_back).whole(&message), account);
    }
    let usage = usage_from_json_body(&bytes);
    state.totals.record_usage(account, &usage);
    ctx.log(format!(
        "=== RESPONSE BODY ({} bytes) ===\n{}",
        bytes.len(),
        body_excerpt(&bytes)
    ));
    ctx.flush_log(state);
    ctx.store_raw(state, status, &headers, &bytes, bytes.as_ref().into());
    ctx.emit_finished(state, Some(account), status, Some(usage));
    drop(lease);
    answer(status, headers, axum::body::Body::from(bytes), None)
}

/// `delivery` goes to `ingress::adapt` with the answer.
fn answer(
    status: StatusCode,
    headers: HeaderMap,
    body: axum::body::Body,
    delivery: Option<ReturnActivity>,
) -> Response {
    let mut out = Response::new(body);
    if let Some(delivery) = delivery {
        out.extensions_mut().insert(delivery);
    }
    *out.status_mut() = status;
    *out.headers_mut() = headers;
    out
}

/// An answer in another protocol than the client's, with what its three ways back
/// share.
struct Conversion<'a> {
    state: &'a AppState,
    ctx: &'a mut ForwardContext,
    lease: AccountLease,
    served: BackendGroup,
    trace: CodexTrace,
    /// What the client gets on top of the answer's own headers.
    headers: HeaderMap,
}

/// Terminal relay for a translate-path (codex/grok/gemini) upstream response.
/// Every request goes upstream streaming, so a 2xx IS an SSE stream by
/// contract (Responses events for codex/grok, Cloud Code
/// `streamGenerateContent` events for gemini) — the real chatgpt.com backend sends
/// streaming 200s with NO `content-type` header at all (live capture
/// 2026-06-12), so sniffing the header would misclassify good streams. 2xx
/// therefore always enters the transform path: converted to Anthropic SSE on
/// the fly (streaming clients) or aggregated into one Messages JSON document
/// (non-streaming clients); a 2xx body that is not actually SSE terminates
/// with a clean Anthropic `error` event from the converter. Non-2xx bodies
/// are wrapped into Anthropic error shapes — upstream bytes are NEVER relayed
/// verbatim (the client speaks the Anthropic wire format only).
pub(super) async fn relay_translate(
    state: &AppState,
    ctx: &mut ForwardContext,
    lease: AccountLease,
    response: reqwest::Response,
    client_stream: bool,
    served: BackendGroup,
) -> Response {
    // What the request is served as; the model tells the providers apart in the
    // one trace file.
    let (traced, model) = match served {
        BackendGroup::Grok => (state.config.grok.trace, ctx.grok_meta(state).0),
        BackendGroup::Gemini => (
            state.config.gemini.trace,
            state.gemini.request_meta(&ctx.body).0,
        ),
        _ => (state.config.codex.trace, ctx.codex_meta(state).0),
    };
    let trace = CodexTrace::from_request(
        traced,
        ctx.activity_id,
        &ctx.path_query,
        Some(model),
        &ctx.body,
    );
    let status = response.status();
    ctx.log(format!(
        "=== RESPONSE {status} ({served}) ===\n{}",
        format_headers(response.headers())
    ));
    let monitor = ctx.auto_classifier.as_ref().is_some_and(|r| r.is_monitor());
    // What this request lost in translation.
    let mut headers = HeaderMap::new();
    apply_compatibility_headers(&mut headers, ctx.compatibility.as_ref());
    headers.extend(quota_headers(ctx, response.headers()));
    let conversion = Conversion {
        state,
        ctx,
        lease,
        served,
        trace,
        headers,
    };
    if !status.is_success() {
        conversion.refusal(response).await
    } else if client_stream && !monitor {
        conversion.stream(response)
    } else {
        conversion.document(response, client_stream).await
    }
}

/// The limits a codex answer to a quota ping came with, for the client that asked.
fn quota_headers(ctx: &ForwardContext, upstream: &HeaderMap) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let codex = ctx
        .auto_classifier
        .as_ref()
        .is_some_and(|r| r.group() == BackendGroup::Codex);
    if codex && ctx.kind.as_deref() == Some("quota") {
        for (name, value) in upstream {
            if name.as_str().starts_with("x-codex-") {
                headers.insert(name.clone(), value.clone());
            }
        }
        headers.insert("x-llmux-quota-source", HeaderValue::from_static("codex"));
        headers.insert(
            "x-llmux-quota-mode",
            HeaderValue::from_static("availability"),
        );
    }
    headers
}

impl Conversion<'_> {
    /// `classify()` already diverted 401/429/5xx; what lands here is a 4xx. The
    /// client gets it in its own envelope, the raw record has the provider's words.
    async fn refusal(self, response: reqwest::Response) -> Response {
        let Self {
            state,
            ctx,
            lease,
            served,
            trace,
            ..
        } = self;
        let account = lease.account_id();
        let status = response.status();
        let bytes = response.bytes().await.unwrap_or_default();
        let excerpt = body_excerpt(&bytes);
        ctx.log(format!(
            "=== RESPONSE BODY ({} bytes) ===\n{excerpt}",
            bytes.len(),
        ));
        ctx.flush_log(state);
        // A Google ToS suspension is an ACCOUNT verdict, not a request one:
        // bench it (guarded — a re-login since the lease keeps its health) so
        // the scheduler stops sending traffic to it, and tell the operator
        // why. The client still gets the wrapped error below.
        if served == BackendGroup::Gemini
            && status == StatusCode::FORBIDDEN
            && gemini_tos_suspended(&bytes)
        {
            tracing::warn!(id = ctx.activity_id, account = %account, "gemini 403: Google suspended Antigravity access (ToS); benching");
            state.record_auth_failure(
                account,
                lease.fingerprint(),
                Some(status),
                "provider access suspended",
                crate::auth_cause::AuthCause::AccessSuspended,
            );
            state.emit(ActivityEvent::Error {
                context: Some("upstream".into()),
                message: format!("{account}: {GEMINI_TOS_MESSAGE}"),
            });
        }
        trace.write_error(
            &format!("{served} upstream {status}: {excerpt}"),
            0,
            ctx.started.elapsed().as_millis(),
        );
        let kind = if status == StatusCode::BAD_REQUEST {
            "invalid_request_error"
        } else {
            "api_error"
        };
        let body = error_body(kind, &format!("{served} upstream: {excerpt}"));
        let out = (status, axum::Json(&body)).into_response();
        ctx.store_raw(
            state,
            status,
            out.headers(),
            body.to_string().as_bytes(),
            bytes.as_ref().into(),
        );
        ctx.emit_finished(state, Some(account), status, None);
        out
    }

    /// Converted on the fly. Accounted from the converter's measurements, never
    /// from the public Messages counters, which may include schema-required
    /// placeholders.
    fn stream(self, response: reqwest::Response) -> Response {
        let Self {
            state,
            ctx,
            lease,
            served,
            trace,
            headers: extra,
        } = self;
        let account = lease.account_id();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        );
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        headers.extend(extra);
        let relay = ctx.take_relay_capture(state, account, StatusCode::OK, &headers);
        let delivery = relay.activity.delivery.clone();
        let body = sse::transform_body(
            response,
            translate_converter(state, ctx, served),
            BODY_LOG_LIMIT,
            relay.kept(),
            ctx.note_reasoning(state, account),
            move |usage, excerpt, delivered, received, error, converter, timing| {
                let took = relay.activity.started.elapsed().as_millis();
                let seen = converter.events_seen();
                if timing.client_gone {
                    trace.write_client_disconnect(seen, took);
                } else if let Some(error) = &error {
                    trace.write_error(&format!("stream aborted: {error}"), seen, took);
                } else {
                    trace.write_completed(converter.raw_usage(), seen, took);
                }
                let end = StreamEnd {
                    usage,
                    timing,
                    error,
                    unconverted: converter.error_message().is_some(),
                    excerpt: ("translate→anthropic", excerpt),
                    delivered,
                    received: Some(received),
                };
                relay.finish(lease, end);
            },
        );
        answer(StatusCode::OK, headers, body, delivery)
    }

    /// The whole upstream stream through the converter, then one Messages JSON.
    async fn document(self, response: reqwest::Response, client_stream: bool) -> Response {
        let Self {
            state,
            ctx,
            lease,
            served,
            trace,
            headers: extra,
        } = self;
        let account = lease.account_id();
        let monitor = ctx.auto_classifier.as_ref().is_some_and(|r| r.is_monitor());
        let mut converter = translate_converter(state, ctx, served);
        let mut note_reasoning = ctx.note_reasoning(state, account);
        let raw = ctx.relay_exchange(state);
        let mut received = RawCapture::new(raw.as_ref().map_or(0, |raw| raw.max_body));
        let mut events = sse::EventBuffer::new();
        let mut timing = StreamTiming::default();
        let mut stream = Box::pin(response.bytes_stream());
        let mut transport_error = None;
        while let Some(item) = stream.next().await {
            let chunk = match item {
                Ok(chunk) => chunk,
                Err(err) => {
                    let err = error_chain(&err);
                    tracing::warn!(id = ctx.activity_id, %account, error = %err, "{served} upstream stream failed");
                    transport_error = Some(err);
                    break;
                }
            };
            received.push(&chunk);
            if monitor && received.total() > auto_classifier::RESPONSE_LIMIT {
                ctx.emit_finished(state, Some(account), StatusCode::BAD_GATEWAY, None);
                return error_response(
                    StatusCode::BAD_GATEWAY,
                    "api_error",
                    "auto classifier response exceeded its buffer limit",
                );
            }
            timing.on_chunk();
            for frame in events.frames(&chunk, false) {
                frame.show(&mut note_reasoning);
                timing.on_payload(&frame.transform(&mut converter, false));
            }
        }
        timing.on_stream_end();
        for frame in events.frames(&[], true) {
            timing.on_payload(&frame.transform(&mut converter, transport_error.is_some()));
        }
        timing.on_payload(&converter.on_end());
        let usage = converter.usage();
        state.totals.record_usage(account, &usage);
        let class = served_class(usage.unbilled_refusal, usage.us_inference);
        let seen = converter.events_seen();
        let took = ctx.started.elapsed().as_millis();
        if let Some(err) = transport_error {
            // No body has gone to the client, but the provider may already have
            // reported billable usage. Keep the transient HTTP failure either way.
            let message = format!("{served} upstream stream failed: {err}");
            ctx.log(format!("=== ERROR ===\n{message}"));
            ctx.flush_log(state);
            trace.write_error(&message, seen, took);
            ctx.activity(state, Some(account)).finish(
                StatusCode::BAD_GATEWAY,
                usage,
                class,
                timing,
                true,
            );
            return transient_response(&message);
        }
        // Read before `into_message_json` consumes the converter.
        let raw_usage = converter.raw_usage().cloned();
        let error_message = converter.error_message().map(str::to_string);
        let rejected = converter.rejected();
        let result = match converter.into_message_json() {
            Some(mut message) => {
                if let Some(route) = &ctx.auto_classifier {
                    if let Err(detail) = route.finish(&mut message) {
                        trace.write_error(detail, seen, took);
                        ctx.emit_finished(
                            state,
                            Some(account),
                            StatusCode::BAD_GATEWAY,
                            Some(usage),
                        );
                        return error_response(StatusCode::BAD_GATEWAY, "api_error", detail);
                    }
                }
                ctx.log(format!(
                    "=== RESPONSE BODY ({served} aggregate) ===\n{message}"
                ));
                trace.write_completed(raw_usage.as_ref(), seen, took);
                // Only the monitor's verdict is read whole for a client that
                // streams.
                let (content_type, body) = if client_stream {
                    ("text/event-stream", auto_classifier::message_sse(&message))
                } else {
                    ("application/json", message.to_string())
                };
                let mut headers = HeaderMap::new();
                headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
                headers.extend(extra);
                if let Some(raw) = raw {
                    let sent = redacted_header_pairs(&headers);
                    raw.finish(StatusCode::OK, sent, body.as_bytes(), &received);
                }
                answer(StatusCode::OK, headers, axum::body::Body::from(body), None)
            }
            None => {
                let message = error_message
                    .unwrap_or_else(|| format!("{served} upstream produced no response"));
                ctx.log(format!("=== ERROR ===\n{message}"));
                trace.write_error(&message, seen, took);
                // A failed or cut-short turn still bills the usage it reported.
                // on_end can also detect a failure after the final upstream chunk.
                timing.saw_error_event = true;
                let (status, kind) = if rejected {
                    (StatusCode::BAD_REQUEST, "invalid_request_error")
                } else {
                    (StatusCode::BAD_GATEWAY, "api_error")
                };
                error_response(status, kind, &message)
            }
        };
        let aborted = timing.saw_error_event;
        ctx.activity(state, Some(account))
            .finish(result.status(), usage, class, timing, aborted);
        ctx.flush_log(state);
        result
    }
}
