//! What one attempt sends, and what came back.
//!
//! Clients speak Messages (Claude Code), Responses (Codex) or the Gemini API
//! (agy), and five backends answer. A request goes out as it came only to the
//! backend of its own protocol. Every other pair meets in ONE Messages body: the
//! client's own, or the one its Responses or Gemini request is translated to
//! ([`messages_of`]). So a backend has one place that shapes a request for it
//! ([`Outgoing::shape`]), whoever asked.

use std::borrow::Cow;

use serde_json::Value;

use super::*;
use crate::provider::grok::GrokShape;

/// In place of an address: the official Agent SDK sends the request.
const SDK: &str = "claude-agent-sdk";

/// The Messages body of a Responses or Gemini request that another backend than
/// its own serves. `None`: the request goes out as it came. What a translation
/// loses is reported in `ctx.compatibility`; `Err` is the client's 400.
pub(super) fn messages_of(
    state: &AppState,
    ctx: &mut ForwardContext,
    served: BackendGroup,
    account: &AccountId,
    grok_shape: Option<&GrokShape>,
) -> Result<Option<Value>, Box<Response>> {
    if ctx.native.is_none() {
        return Ok(None);
    }
    // A legacy retry can switch providers. Only this lease's translation,
    // report and capture hints belong to the attempt we are about to send.
    ctx.served_by = Some(served);
    ctx.sent_to = None;
    ctx.upstream = None;
    ctx.gemini_converter = None;
    ctx.compatibility = None;
    match translate(state, ctx, served, grok_shape) {
        Ok((body, report)) => {
            if let Some(report) = &report {
                log_loss(ctx, served, report);
            }
            ctx.compatibility = report;
            Ok(body)
        }
        Err(detail) => Err(Box::new(invalid_request_response(
            state, ctx, account, &detail,
        ))),
    }
}

type Loss = Option<responses_request::CompatibilityReport>;

fn translate(
    state: &AppState,
    ctx: &ForwardContext,
    served: BackendGroup,
    grok_shape: Option<&GrokShape>,
) -> Result<(Option<Value>, Loss), String> {
    let Some(native) = &ctx.native else {
        return Ok((None, None));
    };
    let mode = match native.responses() {
        Some(_) => compatibility_mode(&ctx.headers)?,
        None => CompatibilityMode::Compat,
    };
    let mut report = responses_request::CompatibilityReport::default();
    let mut body = None;
    if ingress::native_group(native) != Some(served) {
        let prepared = ingress::messages_request(native, served, &state.gemini)?;
        report = prepared.report;
        let asked = native
            .responses()
            .and_then(|input| input.pointer("/reasoning/effort"))
            .and_then(Value::as_str);
        if let (Some(shape), Some(asked)) = (grok_shape, asked) {
            let (_, effective) =
                crate::provider::grok::effective_request_meta(&prepared.body, shape);
            if effective.as_deref().unwrap_or("none") != asked {
                report.warn("reasoning.effort");
            }
        }
        body = Some(prepared.body);
    } else if native
        .responses()
        .is_some_and(|input| !input["max_output_tokens"].is_null())
    {
        // Already validated by Responses decode; native Codex omits it.
        report.omit("max_output_tokens");
    }
    if report.is_empty() {
        return Ok((body, None));
    }
    let report = report.finish();
    if mode == CompatibilityMode::Strict {
        return Err(format!(
            "backend cannot preserve: {}",
            report.warnings.join(",")
        ));
    }
    Ok((body, Some(report)))
}

/// One attempt's upstream request.
pub(super) struct Outgoing {
    served: BackendGroup,
    endpoint: String,
    req: ProviderRequest,
    /// `Some(client_stream)`: the answer goes through a converter
    /// ([`relay_translate`]). `None`: it is relayed byte for byte ([`relay`]).
    converts: Option<bool>,
    /// `Some` when a Claude conversation goes out as a message thread.
    threaded: Option<Threaded>,
    shortened: Option<Shortened>,
}

impl Outgoing {
    /// `translated` is the body [`messages_of`] made for this attempt. `Err` is
    /// the client's answer: 400 when its request is at fault, else 502.
    pub(super) fn build(
        state: &AppState,
        ctx: &mut ForwardContext,
        served: BackendGroup,
        account: &AccountId,
        credential: &AccountCredential,
        translated: Option<Value>,
        grok_shape: Option<&GrokShape>,
    ) -> Result<Self, Box<Response>> {
        Self::shape(
            state, ctx, served, account, credential, translated, grok_shape,
        )
        .map_err(|err| {
            Box::new(match err {
                ProviderError::InvalidRequest(detail) => {
                    invalid_request_response(state, ctx, account, &detail)
                }
                err => {
                    ctx.log(format!("=== ERROR ===\nprovider rewrite failed: {err}"));
                    ctx.flush_log(state);
                    ctx.emit_finished(state, Some(account), StatusCode::BAD_GATEWAY, None);
                    error_response(
                        StatusCode::BAD_GATEWAY,
                        "proxy_error",
                        &format!("request rewrite failed: {err}"),
                    )
                }
            })
        })
    }

    fn shape(
        state: &AppState,
        ctx: &mut ForwardContext,
        served: BackendGroup,
        account: &AccountId,
        credential: &AccountCredential,
        translated: Option<Value>,
        grok_shape: Option<&GrokShape>,
    ) -> Result<Self, ProviderError> {
        if let (Some(native), None) = (&ctx.native, &translated) {
            let (req, endpoint, converts) = native_request(state, native, credential)?;
            return Ok(Self {
                converts,
                ..Self::plain(served, &endpoint, req)
            });
        }
        // The auto-mode check brings its own body and model settings.
        let route = ctx
            .auto_classifier
            .as_ref()
            .filter(|route| translated.is_none() && route.group() == served);
        let messages: Cow<'_, [u8]> = match (&translated, route) {
            (Some(body), _) => Cow::Owned(body.to_string().into_bytes()),
            (None, Some(route)) => Cow::Borrowed(&route.body),
            (None, None) if served == BackendGroup::Codex => Cow::Borrowed(ctx.codex_body()),
            (None, None) => Cow::Borrowed(&ctx.body),
        };
        let target = route.map(|route| &route.target);
        match served {
            BackendGroup::Codex => {
                let built = match target {
                    Some(Target::Codex(shape)) => state
                        .codex
                        .build_request_with_shape(&messages, credential, shape),
                    _ => state.codex.build_request(&messages, credential),
                }?;
                Ok(Self::converted(served, state.codex.endpoint(), built))
            }
            BackendGroup::Grok => {
                let built = match (target, grok_shape) {
                    (Some(Target::Grok(shape)), _) | (_, Some(shape)) => state
                        .grok
                        .build_request_with_shape(&messages, credential, shape),
                    _ => state.grok.build_request(&messages, credential),
                }?;
                Ok(Self::converted(served, state.grok.endpoint(), built))
            }
            BackendGroup::Gemini => {
                let built = state.gemini.build_request(&messages, credential)?;
                let sent = translated
                    .unwrap_or_else(|| serde_json::from_slice(&messages).unwrap_or(Value::Null));
                ctx.gemini_converter = Some(gemini_converter_keys(state, &sent));
                Ok(Self::converted(served, state.gemini.endpoint(), built))
            }
            // Takes Messages natively: another address, credential and `model`,
            // no converter.
            BackendGroup::OpenRouter => {
                let req = translated.map_or_else(|| ctx.as_sent(), own_messages);
                let req = messages_request(&*state.openrouter, req, credential)?;
                Ok(Self::plain(served, state.openrouter.endpoint(), req))
            }
            BackendGroup::Claude => {
                if let Some(mut body) = translated {
                    shape_claude_sdk_body(&mut body);
                    let req = ProviderRequest {
                        headers: HeaderMap::new(),
                        ..own_messages(body)
                    };
                    return Ok(Self::plain(served, SDK, req));
                }
                let mut req = messages_request(&*state.provider, ctx.as_sent(), credential)?;
                let threaded = Threaded::new(state, ctx, account, credential, &mut req);
                let shortened = Shortened::new(state, ctx, &mut req);
                Ok(Self {
                    threaded,
                    shortened,
                    ..Self::plain(served, state.provider.endpoint(), req)
                })
            }
        }
    }

    fn plain(served: BackendGroup, endpoint: &str, req: ProviderRequest) -> Self {
        Self {
            served,
            endpoint: endpoint.to_string(),
            req,
            converts: None,
            threaded: None,
            shortened: None,
        }
    }

    fn converted(
        served: BackendGroup,
        endpoint: &str,
        (req, client_stream): (ProviderRequest, bool),
    ) -> Self {
        Self {
            converts: Some(client_stream),
            ..Self::plain(served, endpoint, req)
        }
    }

    /// Whether the upstream request differs from the client's, so that the raw
    /// viewer needs both (UI-8, 4 payloads). True of every translation AND of
    /// openrouter — which is not a translator but still swaps the `model` field,
    /// drops the anthropic-only betas, and targets a different host with a
    /// different credential: rendering that as the 2-payload byte-identity view
    /// would hide what actually went on the wire, which is exactly the evidence a
    /// model-routing incident needs. The anthropic passthrough stays 2-payload (its
    /// `normalize_body` is a client-annotation strip, not a routing decision),
    /// except on a message thread and for a shortened progress request, where most
    /// of the conversation stays behind.
    fn is_rewritten(&self) -> bool {
        self.served.needs_body_translation()
            || self.served == BackendGroup::OpenRouter
            || self.threaded.is_some()
            || self.shortened.is_some()
    }

    /// `Err` is the client's answer when none came from the backend.
    pub(super) async fn send(
        self,
        state: &AppState,
        ctx: &mut ForwardContext,
        account: &AccountId,
        credential: &AccountCredential,
        switches: usize,
    ) -> Result<Answered, Box<Response>> {
        let kept =
            ctx.raw_io_path(state).is_some() && (ctx.native.is_some() || self.is_rewritten());
        let Self {
            endpoint,
            req,
            converts,
            mut threaded,
            shortened,
            ..
        } = self;
        if ctx.log_enabled {
            ctx.log(format!(
                "=== REQUEST (account: {account}, switches: {switches}) ===\n{} {}{}\n{}",
                req.method,
                endpoint.trim_end_matches('/'),
                req.path,
                format_headers(&req.headers)
            ));
        }
        ctx.sent_to = Some(account.clone());
        ctx.upstream = kept.then(|| upstream_leg(&endpoint, &req));
        ctx.dispatched = Some(std::time::Instant::now());
        let mut account_rejected = false;
        // The answer, and the request that got it when that is not `req`.
        let sent = if endpoint == SDK {
            let base = state.provider.endpoint();
            match crate::provider::claude_sdk::send(&req.body, credential, base).await {
                Ok(sdk) => {
                    account_rejected = sdk.account_rejected;
                    Ok((sdk.response, None))
                }
                Err(detail) => {
                    ctx.emit_finished(state, Some(account), StatusCode::BAD_GATEWAY, None);
                    return Err(Box::new(error_response(
                        StatusCode::BAD_GATEWAY,
                        "proxy_error",
                        &detail,
                    )));
                }
            }
        } else if let Some(threaded) = &mut threaded {
            let sent = threaded.send(state, ctx, &endpoint, req, account).await;
            sent.map(|(response, req)| (response, Some(req)))
        } else if let Some(shortened) = shortened {
            let sent = shortened.send(state, ctx, &endpoint, req).await;
            sent.map(|(response, req)| (response, Some(req)))
        } else {
            let priority = ctx.priority();
            let sent = state
                .uplinks
                .send(&endpoint, &req, priority, &mut ctx.dispatched)
                .await;
            sent.map(|response| (response, None))
        };
        match sent {
            Ok((response, resent)) => {
                if let Some(req) = resent.filter(|_| kept) {
                    ctx.upstream = Some(upstream_leg(&endpoint, &req));
                }
                if let Some(leg) = &mut ctx.upstream {
                    leg.response_headers = Some(redacted_header_pairs(response.headers()));
                }
                Ok(Answered {
                    response,
                    account_rejected,
                    converts,
                    threaded,
                })
            }
            // No answer is no verdict on the account: it stays in the pool, and
            // the client sends the request again.
            Err(err) => {
                tracing::warn!(id = ctx.activity_id, %account, error = %err, "transient upstream error");
                ctx.log(format!("=== ERROR ===\ntransient: {err}"));
                ctx.flush_log(state);
                state.emit(ActivityEvent::Error {
                    context: Some("upstream".into()),
                    message: format!("{NO_ANSWER} {account}: {err}"),
                });
                ctx.emit_finished(state, Some(account), StatusCode::BAD_GATEWAY, None);
                Err(Box::new(transient_response(&err.to_string())))
            }
        }
    }
}

/// An upstream answer, whatever its status, and what its relay needs.
pub(super) struct Answered {
    pub response: reqwest::Response,
    /// The SDK's verdict on the account itself.
    pub account_rejected: bool,
    pub converts: Option<bool>,
    pub threaded: Option<Threaded>,
}

/// `req` for the raw record, its credentials hidden.
fn upstream_leg(endpoint: &str, req: &ProviderRequest) -> UpstreamLeg {
    UpstreamLeg {
        url: format!("{}{}", endpoint.trim_end_matches('/'), req.path),
        request_headers: redacted_header_pairs(&req.headers),
        request: req.body.clone(),
        response_headers: None,
    }
}

/// A Messages request of llmux's own making: never at the client's own path
/// (`/v1/responses`, `/v1beta/models/…`), never with the client's headers.
fn own_messages(body: Value) -> ProviderRequest {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    ProviderRequest {
        method: Method::POST,
        path: "/v1/messages".into(),
        headers,
        body: Bytes::from(body.to_string()),
    }
}

/// The upstream request for a native-ingress body on the backend that serves
/// it natively ([`ingress::native_group`]), with the endpoint it goes to and
/// how its answer is relayed (`translate_stream`): Responses goes to the
/// Codex subscription gateway as Responses and is relayed byte for byte
/// (`None`); a Gemini API body goes to Cloud Code in its envelope and is
/// relayed through the transform relay (`Some(true)`), whose
/// [`TranslateConverter::GenAi`] unwraps the Cloud Code frames and reads the
/// usage on the way.
fn native_request(
    state: &AppState,
    native: &ingress::NativeInput,
    credential: &AccountCredential,
) -> Result<(ProviderRequest, String, Option<bool>), ProviderError> {
    match native {
        ingress::NativeInput::Responses(input) => state
            .codex
            .build_responses_request(input, credential)
            .map(|req| (req, state.codex.endpoint().to_string(), None)),
        ingress::NativeInput::GenAi { model, body, .. } => state
            .gemini
            .build_native_request(model, crate::proxy::genai::effort(body), body, credential)
            .map(|req| (req, state.gemini.endpoint().to_string(), Some(true))),
    }
}

/// A request for a backend that takes Messages as they are: what the backend
/// cannot take is changed, and the client's credential replaced.
pub(super) fn messages_request(
    provider: &impl Provider,
    mut req: ProviderRequest,
    credential: &AccountCredential,
) -> Result<ProviderRequest, ProviderError> {
    provider.prepare(&mut req);
    strip_hop_by_hop(&mut req.headers);
    provider.auth(&mut req, credential)?;
    Ok(req)
}
