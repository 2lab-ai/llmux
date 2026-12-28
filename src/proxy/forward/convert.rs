//! Which converter turns a backend's stream into the client's protocol.

use super::*;

/// The stream converter behind [`relay_translate`]: one per request, picked
/// by the served group. Codex, grok and the auto classifier speak Responses
/// SSE; gemini speaks Cloud Code `streamGenerateContent` SSE. Both arms emit
/// Anthropic SSE and expose the same accessor set, so the relay reads them
/// through this one type.
#[derive(Debug)]
pub(super) enum TranslateConverter {
    Responses(Box<responses::ResponsesSseConverter>),
    Gemini(Box<gemini::GeminiSseConverter>),
    /// The Gemini API ingress served natively by the gemini group: Cloud
    /// Code frames in, public genai frames out (not Anthropic SSE — the
    /// ingress's `adapt` relays them as they are). Always streamed, so the
    /// aggregate path never sees it.
    GenAi(Box<super::super::genai::response::NativeStream>),
}

impl From<responses::ResponsesSseConverter> for TranslateConverter {
    fn from(converter: responses::ResponsesSseConverter) -> Self {
        Self::Responses(Box::new(converter))
    }
}

impl From<gemini::GeminiSseConverter> for TranslateConverter {
    fn from(converter: gemini::GeminiSseConverter) -> Self {
        Self::Gemini(Box::new(converter))
    }
}

impl TranslateConverter {
    pub(super) fn for_client(self, endpoint: crate::tui::Endpoint, safeguards: bool) -> Self {
        match self {
            Self::Responses(mut c) => {
                c.endpoint = endpoint;
                Self::Responses(Box::new(c.with_safeguards_requested(safeguards)))
            }
            Self::Gemini(mut c) => {
                c.endpoint = endpoint;
                Self::Gemini(Box::new(c.with_safeguards_requested(safeguards)))
            }
            Self::GenAi(c) => Self::GenAi(c),
        }
    }

    /// The aggregated Messages JSON for a non-streaming client. `None` for
    /// the native genai relay, which is never aggregated here.
    pub(super) fn into_message_json(self) -> Option<serde_json::Value> {
        match self {
            Self::Responses(c) => c.into_message_json(),
            Self::Gemini(c) => c.into_message_json(),
            Self::GenAi(_) => None,
        }
    }

    /// Upstream error message, when the stream ended in an error.
    pub(super) fn error_message(&self) -> Option<&str> {
        match self {
            Self::Responses(c) => c.error_message(),
            Self::Gemini(c) => c.error_message(),
            Self::GenAi(c) => c.error_message(),
        }
    }

    /// The provider refused the request itself, so a resend cannot help.
    pub(super) fn rejected(&self) -> bool {
        matches!(self, Self::Responses(c) if c.rejected())
    }

    /// Verbatim upstream usage object, for the trace.
    pub(super) fn raw_usage(&self) -> Option<&serde_json::Value> {
        match self {
            Self::Responses(c) => c.raw_usage(),
            Self::Gemini(c) => c.raw_usage(),
            Self::GenAi(c) => c.raw_usage(),
        }
    }

    /// Count of real upstream SSE events parsed so far.
    pub(super) fn events_seen(&self) -> u64 {
        match self {
            Self::Responses(c) => c.events_seen(),
            Self::Gemini(c) => c.events_seen(),
            Self::GenAi(c) => c.events_seen(),
        }
    }
}

impl sse::SseTransform for TranslateConverter {
    fn on_event(&mut self, event: &str) -> Vec<u8> {
        match self {
            Self::Responses(c) => c.on_event(event),
            Self::Gemini(c) => c.on_event(event),
            Self::GenAi(c) => c.on_event(event),
        }
    }

    fn on_unconfirmed(&mut self, event: &str, reason: sse::Unconfirmed) -> Vec<u8> {
        match self {
            Self::Responses(c) => c.on_unconfirmed(event, reason),
            Self::Gemini(c) => c.on_unconfirmed(event, reason),
            Self::GenAi(c) => c.on_unconfirmed(event, reason),
        }
    }

    fn done(&self) -> bool {
        match self {
            Self::Responses(c) => c.done(),
            Self::Gemini(c) => c.done(),
            Self::GenAi(c) => c.done(),
        }
    }

    fn on_end(&mut self) -> Vec<u8> {
        match self {
            Self::Responses(c) => c.on_end(),
            Self::Gemini(c) => c.on_end(),
            Self::GenAi(c) => c.on_end(),
        }
    }

    fn usage(&self) -> sse::StreamUsage {
        match self {
            Self::Responses(c) => c.usage(),
            Self::Gemini(c) => c.usage(),
            Self::GenAi(c) => c.usage(),
        }
    }
}

fn phase_session(
    state: &AppState,
    tenant: Option<&str>,
    body: &serde_json::Value,
) -> Option<responses::PhaseSession> {
    let identity = super::super::auto_classifier::identity(tenant, body)?;
    Some(responses::PhaseSession::new(
        state.late_phases.clone(),
        identity,
    ))
}

pub(super) fn restore_late_phases(state: &AppState, tenant: Option<&str>, body: Bytes) -> Bytes {
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return body;
    };
    if phase_session(state, tenant, &value).is_some_and(|session| session.restore(&mut value)) {
        return Bytes::from(value.to_string());
    }
    body
}

/// The converter for one translate-path response, by served group: grok and
/// gemini from their providers, codex (or the auto classifier's pinned
/// model) otherwise. Gemini reuses the `(stamp, sessionId)` recorded at
/// dispatch so streamed signatures land under the key the next turn reads.
pub(super) fn translate_converter(
    state: &AppState,
    ctx: &ForwardContext,
    served: BackendGroup,
) -> TranslateConverter {
    // The Gemini API ingress on its native backend relays Cloud Code's own
    // frames (unwrapped), never a Messages conversion.
    if served == BackendGroup::Gemini
        && matches!(ctx.native, Some(ingress::NativeInput::GenAi { .. }))
    {
        return TranslateConverter::GenAi(Box::default());
    }
    // Parsed once for every per-request knob below.
    let body =
        serde_json::from_slice::<serde_json::Value>(&ctx.body).unwrap_or(serde_json::Value::Null);
    let converter = if served == BackendGroup::Gemini {
        let (stamp, session_id) = ctx
            .gemini_converter
            .clone()
            .unwrap_or_else(|| gemini_converter_keys(state, &body));
        TranslateConverter::from(state.gemini.converter(stamp, session_id))
    } else {
        // A routed coding helper still uses its caller's tools. Only the
        // monitor and tool-free utility prompts skip conversation replay.
        let flavor = if served == BackendGroup::Grok {
            responses::ResponsesFlavor::Grok
        } else {
            responses::ResponsesFlavor::Codex
        };
        let converter = match &ctx.auto_classifier {
            Some(route) => responses::ResponsesSseConverter::with_model(route.meta().0)
                .with_tag(flavor.label()),
            None if served == BackendGroup::Grok => state.grok.converter(),
            None => state.codex.converter(),
        };
        let claude_code = ctx.native.is_none() && claude_cli(&ctx.headers);
        let replay = ctx.auto_classifier.is_none()
            || body["tools"].as_array().is_some_and(|t| !t.is_empty());
        let phase = replay && (claude_code || ctx.responses_input().is_some());
        let session = if claude_code && phase && body["stream"] == true {
            phase_session(state, ctx.tenant.as_deref(), &body)
        } else {
            None
        };
        let converter = if ctx.responses_input().is_some() {
            converter.with_indexed_return()
        } else {
            converter.with_client_delivery(claude_code, session)
        };
        TranslateConverter::from(
            converter
                .with_reasoning_replay(
                    (replay && responses::requests_thinking(&body)).then_some(flavor),
                )
                .with_phase_replay(phase.then_some(flavor)),
        )
    };
    converter.for_client(
        ctx.endpoint_origin,
        responses::requests_tool_use_review(&body),
    )
}

/// `(client model stamp, sessionId)` for the gemini converter answering a
/// request built from the Anthropic Messages `body`.
pub(super) fn gemini_converter_keys(
    state: &AppState,
    body: &serde_json::Value,
) -> (String, String) {
    (
        state.gemini.client_model_stamp(body),
        gemini::session_id_for(body),
    )
}
