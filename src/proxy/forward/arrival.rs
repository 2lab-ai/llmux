//! What a request is before anyone serves it: its body, and the model that will
//! answer when that is not the one it names. A request that cannot go on is
//! answered here, before it costs an account anything.

use serde_json::Value;

use super::super::auto_classifier::{Route, FIRST_MAIN_WAIT};
use super::super::internal_requests::{self, Task, LAUNCH_MODEL_HEADER, LAUNCH_TIME_HEADER};
use super::*;
use crate::tui::Endpoint;

/// A request whose body is not read yet.
pub(super) struct Arrival {
    pub id: u64,
    pub origin: Endpoint,
    pub started: std::time::Instant,
    pub method: Method,
    pub path_query: String,
    /// Tenant attribution id resolved by the auth gate (multi-tenant #22).
    /// Always there on gated requests; `None` only in unit tests that bypass
    /// the middleware.
    pub tenant: Option<String>,
}

impl Arrival {
    pub(super) fn of(state: &AppState, parts: &http::request::Parts) -> Self {
        let tenant = parts.extensions.get::<crate::proxy::keys::Tenant>();
        Self {
            id: state.next_request_id(),
            origin: ingress::origin(parts.uri.path()),
            started: std::time::Instant::now(),
            method: parts.method.clone(),
            path_query: parts
                .uri
                .path_and_query()
                .map_or(parts.uri.path(), |pq| pq.as_str())
                .to_string(),
            tenant: tenant.map(|t| t.id.clone()),
        }
    }

    /// The answer to a request that cannot go on, in the envelope of its client's
    /// protocol. Its row ends without an account; it never started, so none is
    /// left open. `body` is what could be read, for the model's name.
    pub(super) fn refuse(
        &self,
        state: &AppState,
        status: StatusCode,
        body: &[u8],
        detail: &str,
    ) -> Response {
        state.emit(ActivityEvent::RequestFinished {
            id: self.id,
            endpoint: self.origin,
            method: self.method.to_string(),
            path: self.path_query.clone(),
            account: None,
            pool: None,
            status: status.as_u16(),
            duration: self.started.elapsed(),
            tokens: None,
            group: None,
            model: crate::routing::model_from_body(body),
            context_model: None,
            codex_context_window: None,
            codex_session_id: None,
            effort: None,
            fast: Some(false),
            ttfb_ms: None,
            ttft_ms: None,
            gen_ms: None,
            aborted: false,
            user_id: None,
            kind: None,
            excerpt: None,
            tenant: self.tenant.clone(),
            sub_usage: Vec::new(),
            price_class: crate::pricing::PriceClass::NON_INFERENCE,
        });
        ingress::error(self.origin, status, detail)
    }
}

/// The whole body, or the status and the words to refuse it with: 413 over
/// `limit`, before it pins unbounded heap, 400 when it could not be read.
pub(in crate::proxy) async fn read_body(
    body: axum::body::Body,
    limit: usize,
) -> Result<Bytes, (StatusCode, String)> {
    axum::body::to_bytes(body, limit).await.map_err(|err| {
        if is_length_limit_error(&err) {
            let detail = format!("request body exceeds the {limit}-byte limit");
            (StatusCode::PAYLOAD_TOO_LARGE, detail)
        } else {
            let detail = format!("failed to read request body: {err}");
            (StatusCode::BAD_REQUEST, detail)
        }
    })
}

/// True if an [`axum::body::to_bytes`] error was caused by the body exceeding
/// the supplied length limit (vs. a genuine read/IO failure). axum wraps
/// `http_body_util::LengthLimitError` as the `source()` of the returned error
/// in that case (its documented detection contract); we walk the whole source
/// chain so a future extra wrapper layer doesn't silently turn a 413 into a
/// 400.
fn is_length_limit_error(err: &axum::Error) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(err);
    while let Some(cause) = source {
        if cause.is::<http_body_util::LengthLimitError>() {
            return true;
        }
        source = cause.source();
    }
    false
}

/// One rule (`.prd/27`): in a Codex or Grok main session, a recognized harness
/// request naming a Claude tier (a title, a quota ping, a helper, the auto-mode
/// monitor) is served by the main provider's model for that tier. `Err` is the
/// client's 400.
pub(super) async fn harness_route(
    state: &AppState,
    arrival: &Arrival,
    headers: &HeaderMap,
    request: &Value,
    asked: BackendGroup,
    kind: &str,
) -> Result<Option<Route>, &'static str> {
    let tenant = arrival.tenant.as_deref();
    let header = |name| headers.get(name).and_then(|v| v.to_str().ok());
    let task = internal_requests::task(request, kind);
    let hint = header(LAUNCH_MODEL_HEADER).filter(|_| {
        let launched = header(LAUNCH_TIME_HEADER);
        matches!(task, Some(Task::Quota | Task::Title))
            && internal_requests::fresh_launch(launched, crate::proxy::raw_io::now_ms())
    });
    // A title can start before its session's first main turn, with no
    // warmup (after `/clear`): wait, bounded, for that main turn so the
    // title follows the session's model. The launch hint above was
    // judged at arrival, so the wait cannot expire it.
    if task == Some(Task::Title) {
        wait_for_first_main(state, tenant, request).await;
    }
    let (monitor, main) = state
        .auto_classifier_sessions
        .lock()
        .map(|mut sessions| {
            let monitor = sessions.observe(tenant, request, asked, arrival.started);
            (monitor, sessions.main_group(tenant, request, hint))
        })
        .unwrap_or((None, None));
    let grok_pin = state.grok.model();
    let config = &state.config.claude_code;
    if let Some(main) = monitor {
        return internal_requests::monitor_target(request, main, config, &grok_pin)
            .map(|target| Route::monitor(request, target))
            .transpose();
    }
    let (Some(task), Some(main)) = (task, main) else {
        return Ok(None);
    };
    internal_requests::target(request, task, main, config, &grok_pin)
        .map(|target| internal_requests::route(request, task, target))
        .transpose()
}

/// Poll (25 ms) until the request's session has a recorded main turn or
/// warmup, at most [`FIRST_MAIN_WAIT`]. Requests with
/// no session identity and already-known sessions return at once. The lock is
/// never held across an await.
async fn wait_for_first_main(state: &AppState, tenant: Option<&str>, body: &Value) {
    let deadline = tokio::time::Instant::now() + FIRST_MAIN_WAIT;
    loop {
        let awaiting = state
            .auto_classifier_sessions
            .lock()
            .map(|sessions| sessions.awaiting_first_main(tenant, body))
            .unwrap_or(false);
        if !awaiting || tokio::time::Instant::now() >= deadline {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Audio input (`.prd/29-audio-input.md`): a clip reaches only a model
/// whose catalog row lists `audio`, judged on the model that will serve
/// the request — `route`'s when there is one. `Err` is the client's 400.
pub(super) fn gate_audio(
    state: &AppState,
    kind: &str,
    group: Option<BackendGroup>,
    native: &mut Option<ingress::NativeInput>,
    body: &mut Bytes,
    route: &mut Option<Route>,
) -> Result<(), String> {
    let (served, takes_audio) = audio_target(state, body, group, route.as_ref());
    match native {
        Some(ingress::NativeInput::Responses(input)) => {
            return crate::audio::gate_responses(input, &served, takes_audio)
        }
        // An audio model's clips are checked by the Codex translator (format,
        // size, user role); only a model without audio needs the body parsed
        // here.
        None if !takes_audio => {}
        _ => return Ok(()),
    }
    let Ok(mut request) = serde_json::from_slice::<Value>(body) else {
        return Ok(());
    };
    let helper =
        route.is_some() || internal_requests::task(&request, kind).is_some_and(Task::is_utility);
    if crate::audio::gate_messages(&mut request, &served, helper)? {
        *body = Bytes::from(request.to_string());
        if let Some(route) = route {
            if let Ok(mut request) = serde_json::from_slice::<Value>(&route.body) {
                if crate::audio::strip_audio(&mut request) {
                    route.body = Bytes::from(request.to_string());
                }
            }
        }
    }
    Ok(())
}

/// The model that will serve this request and whether it takes audio
/// (`.prd/29-audio-input.md`): the harness reroute's target, else the
/// requested model's group — on codex the slug actually sent upstream
/// (aliases and `[1m]` resolved). Only codex models take audio.
fn audio_target(
    state: &AppState,
    body: &[u8],
    group: Option<BackendGroup>,
    route: Option<&Route>,
) -> (String, bool) {
    if let Some(route) = route {
        let (served, _, _) = route.meta();
        let takes = route.group() == BackendGroup::Codex && crate::catalog::takes_audio(&served);
        return (served, takes);
    }
    let model = crate::routing::model_from_body(body);
    let group = group.unwrap_or_else(|| state.classifier.classify(model.as_deref()));
    if group == BackendGroup::Codex {
        let (served, _, _) = state.codex.request_meta(body);
        let takes = crate::catalog::takes_audio(&served);
        return (served, takes);
    }
    (model.unwrap_or_else(|| "<none>".into()), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    // PROXY-08: a non-length error (no `LengthLimitError` in its source chain)
    // must NOT be classified as a length-limit hit — pins the 413-vs-400 branch
    // so a generic body-read failure stays a 400, not a 413.
    #[test]
    fn is_length_limit_error_false_for_non_length_error() {
        let io_err = std::io::Error::other("connection reset");
        let err = axum::Error::new(io_err);
        assert!(
            !is_length_limit_error(&err),
            "a plain IO error is not a length-limit error"
        );
    }
}
