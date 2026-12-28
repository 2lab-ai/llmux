//! Rate limits within one request: which 429 it waits out, which one sends it
//! to another account, and what the client hears when no account is left.
//! The table is in `.prd/02-architecture.md` (§Attempts of one request).

use super::*;

/// 429s with `retry-after` at or under this wait on the SAME account.
const SAME_ACCOUNT_WAIT_MAX: Duration = Duration::from_secs(5);

/// Bound on same-account 429 waits per request.
const MAX_SAME_ACCOUNT_WAITS: u32 = 2;

/// When the pool is only cooldown-blocked and the soonest park expires within
/// this bound, wait it out inside the request instead of failing (issue #71
/// F5). Bounds each INDIVIDUAL grace park — longer recoveries belong to the
/// client's own retry (the transient 502 tells it to).
const MAX_EXHAUST_PARK: Duration = Duration::from_secs(3);

/// Total in-request grace-park budget (issue #71 F5, extended). A single park
/// proved insufficient under a multi-second org-level 429 burst (2026-07-10
/// incident: one fable-5 request swept all 8 claude accounts in ~5s, the one
/// 3s grace park woke into a still-parked pool, and the client saw 502 pairs).
/// Cooldowns free account by account, so riding out such a burst takes
/// CONSECUTIVE short parks; they accumulate up to this budget before the
/// request falls back to the deliberate transient 502 (unchanged semantics —
/// that 502 stays the terminal answer once waiting stops being cheap).
const EXHAUST_PARK_BUDGET: Duration = Duration::from_secs(20);

/// Grace-park policy for a cooldown-blocked pool (issue #71 F5 + budget):
/// park only while recovery is imminent (`min_expiry` within
/// [`MAX_EXHAUST_PARK`]) AND completing THIS park keeps the request within its
/// [`EXHAUST_PARK_BUDGET`]. The budget is a hard cap on TOTAL parked time, so
/// the check is pre-emptive: `already_parked + min_expiry` must fit. We refuse
/// (rather than clamp to the remaining budget) because `min_expiry` is the
/// soonest a cooldown lifts — a shorter sleep would wake into a still-locked
/// pool, pure waste that only delays the transient 502. Pure, so the budget
/// policy is unit-testable without a 20-second sleep.
fn should_park_exhausted(min_expiry: Duration, already_parked: Duration) -> bool {
    min_expiry <= MAX_EXHAUST_PARK && already_parked + min_expiry <= EXHAUST_PARK_BUDGET
}

/// Grace-park policy for a COMPLETED retry-after-less 429 sweep (2026-07-13T23:01Z
/// incident). A non-Fable burst never reaches the cooldown-blocked path above:
/// `heuristic_degraded_mode_in` keeps leasing through the Heuristic cooldowns the
/// sweep just recorded, so the pool never goes `Exhausted` and `should_park_
/// exhausted`'s trigger never fires — the request instead hammers all in-group
/// accounts 429→switch→429 with no sleep and 502s in seconds, while the upstream
/// burst clears ~20-30s later (measured: 1 opus-4-8 request, 8 accounts, 13 hops
/// in ~8s). Once the forward loop detects the completed sweep it paces for
/// [`sweep_park_duration`]: the full [`DEFAULT_HEURISTIC_COOLDOWN`] (the soonest
/// a heuristic park lifts) plus a clock margin.
/// Same budget philosophy as [`should_park_exhausted`]: park only while the
/// accumulated parked time stays within [`EXHAUST_PARK_BUDGET`], and REFUSE
/// (never clamp) past it — a shorter sleep would just wake into a still-bursting
/// pool. The check adds the full [`sweep_park_duration`] (the park actually
/// taken), not the bare cooldown: the budget is shared with the grace parks
/// above, so `already_parked` can sit anywhere and the cap must hold exactly.
/// Pure, so the budget cutoff is unit-testable without an 8-second sleep.
fn should_park_swept(already_parked: Duration) -> bool {
    already_parked + sweep_park_duration() <= EXHAUST_PARK_BUDGET
}

/// Extra time a completed-sweep park waits past the heuristic cooldown it is
/// pacing on (issue #199). The cooldown is recorded and checked on the WALL
/// clock (`cooldown_until = SystemTime::now() + DEFAULT_HEURISTIC_COOLDOWN`,
/// then `cooldown_until > SystemTime::now()` in the eligibility gate), but the
/// park sleeps on tokio's MONOTONIC clock. The two drift: on the dev Mac
/// (2026-10-14, six 8s windows) the wall clock advanced 107-109us LESS than the
/// monotonic clock per 8s (~13.5 ppm), so a park of exactly the cooldown could
/// wake while the wall clock still read the account as cooling, and the reprobe
/// re-detected the sweep after one hop instead of two. 50ms sits far above
/// that lag and above the NTP slew bound (500 ppm x 8s = 4ms), and is noise
/// against an 8s pace. A wall-clock STEP (manual set, NTP step) is not covered;
/// no finite margin could be.
const SWEEP_PARK_CLOCK_MARGIN: Duration = Duration::from_millis(50);

/// Length of one completed-sweep park: [`DEFAULT_HEURISTIC_COOLDOWN`] plus
/// [`SWEEP_PARK_CLOCK_MARGIN`], so the wall-clock cooldowns the sweep recorded
/// have expired when the monotonic sleep ends. Pure, so the invariant is
/// unit-testable without an 8-second sleep.
pub(super) fn sweep_park_duration() -> Duration {
    DEFAULT_HEURISTIC_COOLDOWN + SWEEP_PARK_CLOCK_MARGIN
}

/// Where one attempt may be served.
pub(super) struct Walk<'a> {
    /// The pools of the request, in order (`.prd/28` rule 2, trace T1 3b).
    pub order: &'a [PoolId],
    /// `None` = legacy path, any group.
    pub group: Option<BackendGroup>,
    pub scope: select::RequestScope,
    /// Read for every attempt: a setting changed while the request waited (save
    /// mode turned on, a ceiling moved) must bind its next lease, as a pause
    /// does through the pool state.
    pub params: select::SelectParams,
}

/// What a request carries from one attempt to the next.
pub(super) struct Tries {
    /// Claude Code's per-session "quota" status ping (classify kind `quota`)
    /// gets ONE attempt, no pool sweep and no grace park (Z 2026-07-15,
    /// startup-set bug): the ratelimit headers it wants are per-account anyway,
    /// so failing over 9 accounts for a status probe only fanned one client
    /// ping into a 429 row per account on every session start.
    status_probe: bool,
    /// Accounts left behind, and how many may be.
    pub switches: usize,
    max_switches: usize,
    same_account_waits: u32,
    /// Time spent and pauses taken in in-request grace parks (issue #71 F5): each
    /// waits out the soonest cooldown (at most [`MAX_EXHAUST_PARK`]) or a
    /// completed sweep, and a request may park REPEATEDLY — an org-level 429
    /// burst frees accounts one by one, so a single park wakes into a
    /// still-parked pool (2026-07-10 incident). [`EXHAUST_PARK_BUDGET`] caps the
    /// time; past it (or when recovery is not imminent) the request takes the
    /// deliberate transient-502 fallback ([`still_limited`]).
    parked: Duration,
    parks: u32,
    /// Accounts this request has hit with a retry-after-LESS 429. When this set
    /// covers every leasable candidate the request has swept the whole pool and
    /// must pace, not hammer (2026-07-13 incident; see [`should_park_swept`]).
    /// Only retry-after-less 429s populate it — retry-after 429s and other
    /// errors are unrelated.
    pub swept: HashSet<AccountId>,
}

impl Tries {
    pub(super) fn new(status_probe: bool, accounts: usize) -> Self {
        Self {
            status_probe,
            switches: 0,
            max_switches: if status_probe { 0 } else { accounts.max(1) },
            same_account_waits: 0,
            parked: Duration::ZERO,
            parks: 0,
            swept: HashSet::new(),
        }
    }

    /// Leave the account behind. `false` when the request may not go on.
    pub(super) fn switch(&mut self) -> bool {
        self.switches += 1;
        self.switches <= self.max_switches
    }

    fn park(&mut self, wait: Duration) {
        self.parked += wait;
        self.parks += 1;
    }

    /// An account serves again. One quiet line per park episode, never one per
    /// park; the episode's count starts over, the time spent does not.
    pub(super) fn leased(&mut self) {
        if self.parks > 0 {
            tracing::debug!(
                parks = self.parks,
                parked_ms = self.parked.as_millis() as u64,
                "pool recovered after in-request exhaustion grace park(s)"
            );
            self.parks = 0;
        }
    }
}

/// No account can serve now. `Ok` is the wait before the next attempt, `Err`
/// the client's answer.
pub(super) fn no_lease(
    state: &AppState,
    ctx: &mut ForwardContext,
    tries: &mut Tries,
    info: ExhaustInfo,
) -> Result<Duration, Box<Response>> {
    let select::ExhaustionKind::CooldownBlocked {
        min_expiry,
        upstream_mandated: false,
    } = info.kind
    else {
        // Real exhaustion (quota windows) or upstream-mandated retry-after
        // parks: a 429 carrying the honest wait — `info.retry_after` is the
        // soonest recovery over the walked lanes ([`combine_exhaustion`]).
        ctx.log("=== ERROR ===\nall accounts exhausted".to_string());
        ctx.flush_log(state);
        state.emit(ActivityEvent::Error {
            context: Some("scheduler".into()),
            message: format!("all {} in-scope account(s) exhausted", info.eligible),
        });
        ctx.emit_finished(state, None, StatusCode::TOO_MANY_REQUESTS, None);
        return Err(Box::new(exhausted_response(
            info.retry_after,
            info.eligible,
        )));
    };
    // Transient park, NOT quota exhaustion: the pool recovers in seconds. Wait
    // it out while recovery is imminent and the budget lasts. A status probe
    // never parks — the harness wants an answer now, not in ~5s, and it retries
    // on its own cadence anyway.
    if !tries.status_probe && should_park_exhausted(min_expiry, tries.parked) {
        tries.park(min_expiry);
        return Ok(min_expiry);
    }
    if tries.parks > 0 {
        tracing::info!(
            id = ctx.activity_id,
            parks = tries.parks,
            parked_ms = tries.parked.as_millis() as u64,
            "exhaustion grace parks did not outlast the burst; answering transient 502"
        );
    }
    let message = format!(
        "{} eligible account(s) transiently rate-limited; recovers in ~{}s",
        info.eligible,
        min_expiry.as_secs().max(1)
    );
    Err(Box::new(still_limited(state, ctx, None, message)))
}

/// Every account is cooling down and waiting stopped being cheap: a 502 that
/// the client repeats promptly, never a "quota used up" with a long wait.
fn still_limited(
    state: &AppState,
    ctx: &mut ForwardContext,
    account: Option<&AccountId>,
    message: String,
) -> Response {
    ctx.log("=== ERROR ===\nall eligible accounts transiently rate-limited".to_string());
    ctx.flush_log(state);
    state.emit(ActivityEvent::Error {
        context: Some("scheduler".into()),
        message,
    });
    ctx.emit_finished(state, account, StatusCode::BAD_GATEWAY, None);
    transient_response(TRANSIENT_LIMIT)
}

const TRANSIENT_LIMIT: &str = "upstream is temporarily rate-limiting (not a usage limit)";

/// The leased account answered 429. `None`: try again. `Some`: the client's
/// answer.
pub(super) async fn rate_limited(
    state: &AppState,
    ctx: &mut ForwardContext,
    walk: &Walk<'_>,
    tries: &mut Tries,
    lease: AccountLease,
    response: reqwest::Response,
    retry_after: Option<Duration>,
) -> Option<Response> {
    let account = lease.account_id().clone();
    let headers_log = format_headers(response.headers());
    // Read ONCE: the condensed detail feeds the log/activity line, the raw body
    // feeds the gemini `details[]` parse (which the condensed form drops). Same
    // detail as `upstream_error_detail`.
    let (detail, raw_body) = match response.bytes().await {
        Ok(body) => (condense_error_body(&body), body),
        Err(err) => (
            format!("<error body unreadable: {}>", error_chain(&err)),
            Bytes::new(),
        ),
    };
    ctx.log(format!(
        "=== RESPONSE 429 (retry-after: {retry_after:?}) ===\n{headers_log}\n{detail}"
    ));
    let served = BackendGroup::from_kind(lease.credential().kind());
    let retry_after =
        retry_after.or_else(|| wait_in_body(ctx, &account, served, &detail, &raw_body));
    let retry_note = match retry_after {
        Some(d) => format!(" · retry-after {}s", d.as_secs()),
        None => String::new(),
    };
    state.emit(ActivityEvent::Error {
        context: Some("upstream".into()),
        message: format!("429 from {account}: {detail}{retry_note}"),
    });
    let Some(wait) = retry_after else {
        return limited_without_a_time(state, ctx, walk, tries, lease).await;
    };
    if wait <= SAME_ACCOUNT_WAIT_MAX && tries.same_account_waits < MAX_SAME_ACCOUNT_WAITS {
        // Short park: wait it out on the same account.
        tries.same_account_waits += 1;
        drop(lease);
        tokio::time::sleep(wait).await;
        return None;
    }
    // Real rate limit with explicit timing: park exactly that long, switch. A
    // retry-after 429 parks account-wide (W2), whether or not the request was
    // Fable.
    let lane = lease.lane().clone();
    state.pool.record_429_classified(
        &account,
        Some(wait),
        ctx.model.as_deref(),
        SystemTime::now(),
    );
    drop(lease);
    if tries.switch() {
        return None;
    }
    // Exhaustion here is a genuine "no quota" 429: the client hears the served
    // lane's own soonest recovery (trace T1 3d), not the whole pool's, and the
    // in-scope account count, not the whole multi-group pool's.
    let snapshot = state.pool.snapshot();
    let now = SystemTime::now();
    let retry = select::soonest_reset_in(&snapshot, &lane, now);
    let (_, eligible) =
        select::classify_exhaustion_in(&snapshot, &walk.params, &lane, walk.scope, now);
    ctx.flush_log(state);
    ctx.emit_finished(state, Some(&account), StatusCode::TOO_MANY_REQUESTS, None);
    Some(exhausted_response(retry, eligible.max(1)))
}

/// The wait a 429 without a `retry-after` header names in its body.
fn wait_in_body(
    ctx: &ForwardContext,
    account: &AccountId,
    served: BackendGroup,
    detail: &str,
    body: &[u8],
) -> Option<Duration> {
    // Grok free-tier exhaustion (docs/grok/spec.md §R1, C9): the body names the
    // rolling 24h window. An ESTIMATED probe-not-before — the true reset time is
    // unknowable from the 429.
    if served == BackendGroup::Grok && grok_free_usage_exhausted(detail) {
        tracing::info!(
            id = ctx.activity_id,
            %account,
            "grok free usage exhausted; parking ~24h (estimated rolling window)"
        );
        return Some(GROK_FREE_USAGE_COOLDOWN);
    }
    if served != BackendGroup::Gemini {
        return None;
    }
    // Gemini states its wait in the BODY (RetryInfo), never in a header; quota
    // exhaustion without one parks ~1h (ESTIMATED — the real reset is the
    // model's quota resetTime). docs/gemini/spec.md §R6.
    let body = String::from_utf8_lossy(body);
    let wait = gemini_retry_after(&body);
    if wait.is_some() && gemini_stated_delay(&body).is_none() {
        tracing::info!(
            id = ctx.activity_id,
            %account,
            "gemini quota exhausted; parking ~1h (estimated, no retry delay)"
        );
    }
    wait
}

/// A 429 that names no time = transient/scope-blind limit (not necessarily the
/// account's whole quota). Scope-aware classification (W2): a Fable request
/// parks ONLY the Fable scope (the account keeps serving non-Fable) unless the
/// 7d window corroborates; a non-Fable request parks account-wide. If EVERY
/// account is momentarily limited the answer is a transient 502, so the client
/// retries promptly — never a long "quota exhausted" park on a server-side blip.
async fn limited_without_a_time(
    state: &AppState,
    ctx: &mut ForwardContext,
    walk: &Walk<'_>,
    tries: &mut Tries,
    lease: AccountLease,
) -> Option<Response> {
    let account = lease.account_id().clone();
    let reason =
        state
            .pool
            .record_429_classified(&account, None, ctx.model.as_deref(), SystemTime::now());
    tracing::debug!(
        %account,
        model = ctx.model.as_deref().unwrap_or("<none>"),
        ?reason,
        "recorded scope-aware 429 cooldown"
    );
    drop(lease);
    tries.swept.insert(account.clone());
    let (locked_out, candidates) = sweep_state(state, walk);
    // Deliberately a CARDINALITY compare (`swept.len() >= candidates`), not a
    // set-inclusion check that `swept` ⊇ the exact candidate ids. When the guard
    // holds, heuristic-degraded mode is active, which by its own definition means
    // every in-scope candidate is CURRENTLY heuristic-parked — evidence the burst
    // is org-level, not one bad account. At that point WHO did the parking is
    // irrelevant to the decision (this request or a sibling under the same burst);
    // all that matters is that the whole candidate pool is transiently down. The
    // only way cardinality and true membership disagree is if a candidate churned
    // in/out between the per-429 snapshots (a sibling recovers/parks an account
    // mid-sweep); the worst case is one unnecessary park (~8s) — strictly the safe
    // side (pace, never hammer), and self-correcting on the next probe. A
    // membership check would instead risk MISSING completion under churn and
    // resume hammering.
    if locked_out && tries.swept.len() >= candidates.max(1) {
        if should_park_swept(tries.parked) {
            let park = sweep_park_duration();
            tries.park(park);
            // The post-park reprobe is a fresh attempt at a (hopefully) recovered
            // pool, not another hop in the sweep. Without this the reprobe has no
            // switch left and 502s the very request we parked to rescue.
            tries.switches = 0;
            tracing::info!(
                id = ctx.activity_id,
                parks = tries.parks,
                parked_ms = tries.parked.as_millis() as u64,
                candidates,
                "429 burst swept every in-scope account; pacing on heuristic cooldown before reprobe"
            );
            tokio::time::sleep(park).await;
            // `swept` stays: if the reprobe 429s again the burst is still on, and
            // the completed sweep is seen immediately (re-park within budget, else
            // the 502 below).
            return None;
        }
        tracing::info!(
            id = ctx.activity_id,
            parks = tries.parks,
            parked_ms = tries.parked.as_millis() as u64,
            "429-burst sweep parks did not outlast the burst; answering transient 502"
        );
        let message = format!(
            "{} eligible account(s) transiently rate-limited",
            candidates.max(1)
        );
        return Some(still_limited(state, ctx, Some(&account), message));
    }
    if tries.switch() {
        return None;
    }
    ctx.flush_log(state);
    ctx.emit_finished(state, Some(&account), StatusCode::BAD_GATEWAY, None);
    Some(transient_response(TRANSIENT_LIMIT))
}

/// Whether the request is locked out by the cooldowns it records, and how many
/// accounts it could still lease through them (2026-07-13T23:01Z incident).
///
/// A retry-after-less 429 records a Heuristic cooldown, but
/// `heuristic_degraded_mode_in` leases straight through it, so the pool never goes
/// Exhausted and [`no_lease`]'s grace park is unreachable for a non-Fable burst —
/// the request would hammer every account with no sleep.
///
/// Only an ACCOUNT-WIDE lockout does that. A Fable request records a MODEL-SCOPED
/// cooldown and leaves the account-wide state eligible (`record_429_classified`), so
/// it is not in degraded mode and [`no_lease`] handles it. An account another
/// request already parked is still leasable in degraded mode, so it counts. Both
/// answers span the request's WALK (`.prd/28` T1 3c): pass 1 serves from any lane
/// that can serve normally, so only a walk with no such lane is locked out.
fn sweep_state(state: &AppState, walk: &Walk<'_>) -> (bool, usize) {
    let snapshot = state.pool.snapshot();
    let lanes = walk_lanes(&snapshot, walk.order, walk.group);
    walk_sweep_state(
        &snapshot,
        &walk.params,
        &lanes,
        walk.scope,
        SystemTime::now(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exhaust_park_policy_parks_within_budget_only() {
        // Imminent recovery, budget untouched → park (issue #71 F5).
        assert!(should_park_exhausted(
            Duration::from_secs(2),
            Duration::ZERO
        ));
        // Consecutive parks keep going while the accumulated time stays under
        // the budget — this is the 2026-07-10 incident fix (one park is not
        // enough when a burst frees accounts one by one). Boundary: a park that
        // lands the accumulated total EXACTLY on the budget is still allowed
        // (17s + 3s == 20s).
        assert!(should_park_exhausted(
            MAX_EXHAUST_PARK,
            EXHAUST_PARK_BUDGET - MAX_EXHAUST_PARK
        ));
        // But 1ms of overshoot is refused — the budget is a hard cap on TOTAL
        // parked time, checked BEFORE the sleep (MUST-FIX ①): starting this 3s
        // park would push the total to 20s + 1ms.
        assert!(!should_park_exhausted(
            MAX_EXHAUST_PARK,
            EXHAUST_PARK_BUDGET - MAX_EXHAUST_PARK + Duration::from_millis(1)
        ));
        // With only 1ms of budget left, a full 3s park overshoots and is
        // refused (this assertion was TRUE under the pre-check-order bug, which
        // let the worst-case total reach ~23s).
        assert!(!should_park_exhausted(
            MAX_EXHAUST_PARK,
            EXHAUST_PARK_BUDGET - Duration::from_millis(1)
        ));
        // Budget spent → the transient 502 fallback, exactly as before.
        assert!(!should_park_exhausted(
            Duration::from_secs(1),
            EXHAUST_PARK_BUDGET
        ));
        assert!(!should_park_exhausted(
            Duration::from_millis(100),
            EXHAUST_PARK_BUDGET + Duration::from_secs(5)
        ));
        // Recovery not imminent → 502 regardless of remaining budget.
        assert!(!should_park_exhausted(
            MAX_EXHAUST_PARK + Duration::from_millis(1),
            Duration::ZERO
        ));
    }

    #[test]
    fn swept_park_policy_paces_within_budget_then_refuses() {
        // 2026-07-13T23:01Z incident: a completed retry-after-less 429 sweep
        // paces for `sweep_park_duration()` — the 8s DEFAULT_HEURISTIC_COOLDOWN
        // plus the 50ms SWEEP_PARK_CLOCK_MARGIN (issue #199) = 8.05s. The budget
        // cutoff is unit-tested here so the 20s EXHAUST_PARK_BUDGET reject is
        // proven WITHOUT three real 8s sleeps in an e2e test.
        // First two parks fit (0+8.05 = 8.05, 8.05+8.05 = 16.1 ≤ 20).
        assert!(should_park_swept(Duration::ZERO));
        assert!(should_park_swept(sweep_park_duration()));
        // Boundary: a park landing the total EXACTLY on the budget is allowed
        // (11.95s + 8.05s == 20s).
        assert!(should_park_swept(
            EXHAUST_PARK_BUDGET - sweep_park_duration()
        ));
        // 1ms of overshoot is refused — the budget is a hard, pre-checked cap
        // on TOTAL parked time (not clamped): starting this park would push the
        // total past 20s.
        assert!(!should_park_swept(
            EXHAUST_PARK_BUDGET - sweep_park_duration() + Duration::from_millis(1)
        ));
        // A third park (16.1s already parked → 24.15s) overshoots → transient 502.
        assert!(!should_park_swept(sweep_park_duration() * 2));
        assert!(!should_park_swept(EXHAUST_PARK_BUDGET));
    }

    #[test]
    fn swept_park_refuses_when_mixed_parks_leave_less_than_a_full_sweep_park() {
        // Issue #199 follow-up: `exhaust_parked` is SHARED by the cooldown-blocked
        // grace parks (`should_park_exhausted`, any length up to MAX_EXHAUST_PARK)
        // and the completed-sweep parks, so `already` can land anywhere — here
        // in (11.95s, 12s]. A sweep park lasts `sweep_park_duration()` (8.05s),
        // so starting one from there would end at 20.001s-20.05s, past the 20s
        // hard cap. A check against the bare 8s cooldown admitted it.
        //   sweep park (8.05s) + grace park (3s) + grace park (0.901s) = 11.951s
        let just_inside = sweep_park_duration() + MAX_EXHAUST_PARK + Duration::from_millis(901);
        assert!(
            just_inside + sweep_park_duration() > EXHAUST_PARK_BUDGET,
            "precondition: this park would overshoot the budget"
        );
        assert!(
            !should_park_swept(just_inside),
            "already={just_inside:?}: a {:?} park would end past the {EXHAUST_PARK_BUDGET:?} cap",
            sweep_park_duration()
        );
        //   sweep park (8.05s) + grace park (3s) + grace park (0.95s) = 12s
        let upper_edge = sweep_park_duration() + MAX_EXHAUST_PARK + Duration::from_millis(950);
        assert_eq!(upper_edge, Duration::from_secs(12));
        assert!(
            !should_park_swept(upper_edge),
            "already={upper_edge:?}: a {:?} park would end past the {EXHAUST_PARK_BUDGET:?} cap",
            sweep_park_duration()
        );
    }
}
