//! One lease of an account: who hears about it, what is renewed before the
//! request goes out on it, and what an answer says about the account itself.

use super::*;

/// The client's answer when the leased account is none of the request's lanes'
/// ([`lease_mismatch`]).
pub(super) fn misrouted(
    state: &AppState,
    ctx: &mut ForwardContext,
    walk: &Walk<'_>,
    lease: &AccountLease,
) -> Option<Response> {
    let (account, lane, group) = (lease.account_id(), lease.lane(), walk.group);
    let leased = BackendGroup::from_kind(lease.credential().kind());
    let pool = lease.account_pool();
    let mismatch = lease_mismatch(account, lane, pool, leased, group, walk.order)?;
    tracing::error!(
        id = ctx.activity_id,
        %account, ?group, leased_group = ?leased, ?lane,
        "routing bug: leased account does not match the request's lanes"
    );
    ctx.log(format!("routing bug: {mismatch}"));
    Some(own_error(
        state,
        ctx,
        account,
        (StatusCode::INTERNAL_SERVER_ERROR, "proxy_error"),
        "internal routing error: account/group mismatch",
    ))
}

/// Tell the log and the activity feed who serves the request (req11: the served
/// group, model, effort and speed, [`ForwardContext::routed_meta`]). `home`
/// holds the reasoning that the request sends back.
pub(super) fn announce(
    state: &AppState,
    ctx: &ForwardContext,
    group: Option<BackendGroup>,
    lease: &AccountLease,
    home: Option<&AccountId>,
) {
    let (account, pool) = (lease.account_id(), &lease.lane().pool);
    if let Some(home) = home.filter(|home| *home != account) {
        tracing::info!(
            id = ctx.activity_id, %home, %account, %pool,
            "request served away from the account that holds its reasoning; that reasoning is not read"
        );
    }
    // One-line routing trace: model → group → pool → account.
    let model = ctx.model.as_deref().unwrap_or("<none>");
    let group = group.map(|g| g.as_str()).unwrap_or("legacy");
    tracing::info!(
        id = ctx.activity_id,
        model,
        group,
        %pool,
        %account,
        "routing: model={model} -> group={group} -> pool={pool} -> account={account}",
    );
    let FinishedMeta {
        group,
        model,
        effort,
        fast,
    } = ctx.routed_meta(state, BackendGroup::from_kind(lease.credential().kind()));
    state.emit(ActivityEvent::RequestRouted {
        id: ctx.activity_id,
        account: account.0.clone(),
        group,
        model,
        effort,
        fast,
        pool: Some(pool.0.clone()),
    });
}

/// Whether the leased account can take the request.
pub(super) enum Ready {
    Go(AccountCredential),
    /// The pool holds another credential for the account by now, or benched it:
    /// lease again, counted like any other retry so the loop stays bounded. The
    /// text is the client's when no account is left.
    LeaseAgain(&'static str),
}

/// Renew a login that is about to expire, and look up the Cloud Code project an
/// imported gemini login still lacks. `Err` is the client's answer.
pub(super) async fn ready(
    state: &AppState,
    ctx: &mut ForwardContext,
    lease: &AccountLease,
    goes_upstream: bool,
) -> Result<Ready, Box<Response>> {
    let account = lease.account_id();
    let mut credential = lease.credential().clone();
    let expiring = refreshable_expiry(&credential).filter(|at| expiring_soon(*at));
    if let Some(expires_at_ms) = expiring {
        let reason = "request_expiry_refresh";
        match refresh_credential(state, account, &credential, lease.fingerprint(), reason).await {
            RefreshOutcome::Refreshed(fresh) => credential = fresh,
            // A re-login replaced this account's credential mid-refresh
            // (relogin-trace B2): the request goes out with what the pool holds
            // NOW.
            RefreshOutcome::Superseded => {
                return Ok(Ready::LeaseAgain(
                    "account retries exhausted (credential replaced during refresh)",
                ))
            }
            // No OAuth client configured: nothing was sent and the account is
            // fine. Still-valid token → serve with it; already expired → answer
            // with the fix, never bench.
            RefreshOutcome::Misconfigured { message } => {
                state.emit(ActivityEvent::Error {
                    context: Some("refresh".into()),
                    message: format!("{account}: {message}"),
                });
                if expires_at_ms <= now_epoch_ms() {
                    return Err(Box::new(bad_gateway(state, ctx, account, &message)));
                }
            }
            RefreshOutcome::Permanent {
                detail,
                status,
                cause,
            } => {
                // Only bench if the dead refresh token is still the account's
                // live credential (relogin-trace B1).
                state.record_auth_failure(
                    account,
                    lease.fingerprint(),
                    Some(status),
                    "proactive refresh permanently rejected",
                    cause,
                );
                state.emit(ActivityEvent::Error {
                    context: Some("refresh".into()),
                    message: format!("{account}: refresh token dead ({detail}); re-login required"),
                });
                return Ok(Ready::LeaseAgain(
                    "account retries exhausted (token refresh failed)",
                ));
            }
            // Transient refresh failure: try the old token; a 401 lands in the
            // forced refresh.
            RefreshOutcome::Failed { .. } => {}
        }
    }
    // Lazy gemini project (docs/gemini/spec.md §R5): an imported account has no
    // Cloud Code project until its first request resolves one via
    // `loadCodeAssist`. AFTER the refresh, so the lookup carries a live access
    // token, and only for a request that goes upstream (count_tokens is a local
    // estimate, other paths are 501s).
    if !goes_upstream {
        return Ok(Ready::Go(credential));
    }
    let lookup = gemini_project::ProjectLookup {
        client: &state.client,
        upstream: &state.config.gemini.upstream,
        user_agent: &state.config.gemini.user_agent,
        pool: &state.pool,
        config_path: state.config_path.as_deref(),
    };
    match gemini_project::ensure_project(&lookup, account, &credential).await {
        GeminiProject::Ready => Ok(Ready::Go(credential)),
        GeminiProject::Resolved { credential, .. } => Ok(Ready::Go(credential)),
        GeminiProject::Superseded => Ok(Ready::LeaseAgain(
            "account retries exhausted (credential replaced during project lookup)",
        )),
        // Never benched: the account may be fine and the lookup a blip.
        GeminiProject::Failed(err) => {
            let message = gemini_project::failure_message(&err);
            state.emit(ActivityEvent::Error {
                context: Some("upstream".into()),
                message: format!("{account}: {message}"),
            });
            Err(Box::new(bad_gateway(state, ctx, account, &message)))
        }
    }
}

/// The backend had a problem of its own (5xx). No verdict on the account, and no
/// second try here: the client sends the request again.
pub(super) async fn upstream_failed(
    state: &AppState,
    ctx: &mut ForwardContext,
    account: &AccountId,
    response: reqwest::Response,
) -> Response {
    let status = response.status();
    let headers_log = format_headers(response.headers());
    let detail = upstream_error_detail(response).await;
    tracing::warn!(id = ctx.activity_id, %account, %status, "upstream 5xx; closing client connection");
    ctx.log(format!(
        "=== RESPONSE {status} (transient) ===\n{headers_log}\n{detail}"
    ));
    state.emit(ActivityEvent::Error {
        context: Some("upstream".into()),
        message: format!("{} from {account}: {detail}", status.as_u16()),
    });
    ctx.flush_log(state);
    ctx.emit_finished(state, Some(account), StatusCode::BAD_GATEWAY, None);
    transient_response(&format!("upstream returned {status}"))
}

/// The backend refuses the account itself: bench it.
pub(super) async fn account_refused(
    state: &AppState,
    ctx: &mut ForwardContext,
    lease: &AccountLease,
    response: reqwest::Response,
) {
    let account = lease.account_id();
    let status = response.status();
    let detail = upstream_error_detail(response).await;
    tracing::warn!(id = ctx.activity_id, %account, %status, "SDK account rejected; switching");
    ctx.log(format!(
        "=== RESPONSE {status} (account rejected) ===\n{detail}"
    ));
    state.emit(ActivityEvent::Error {
        context: Some("upstream".into()),
        message: format!("{status} from {account}: {detail}; switching account"),
    });
    state.record_auth_failure(
        account,
        lease.fingerprint(),
        Some(status),
        "persistent provider account rejection",
        crate::auth_cause::AuthCause::AccountRejected,
    );
}
