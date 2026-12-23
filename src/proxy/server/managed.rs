//! Subscription management for an explicitly delegated key. Keep the operation
//! list separate from the administrator router: a new admin route stays closed.
//! Authentication uses the original x-api-key, never a browser login or email.
use super::{key_admin_error_response, pool_admin, AccountGuard, AppState, KeyAdminError};
use crate::{
    config::{self, ClientKey, ClientKeyKind, Config, ConfigError},
    dashboard,
    proxy::keys::Tenant,
};
use axum::{
    body::to_bytes,
    extract::{Request, State},
    response::{IntoResponse, Response},
    Json,
};
use http::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::SystemTime;

mod login;
pub(super) use login::Logins;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RoleChange {
    id: String,
    role: String,
    expected_role: Option<String>,
}

pub(super) async fn change_role(
    State(app): State<AppState>,
    Json(change): Json<RoleChange>,
) -> Response {
    if !matches!(change.role.as_str(), "default" | "account_manager")
        || change.id.trim().is_empty()
        || change
            .expected_role
            .as_deref()
            .is_some_and(|r| !matches!(r, "default" | "account_manager"))
    {
        return failure(StatusCode::BAD_REQUEST);
    }
    let result = app.mutate_client_keys(|cfg| {
        let key = cfg
            .client_keys
            .iter_mut()
            .find(|k| k.id == change.id && k.revoked_at_ms.is_none())
            .ok_or(KeyAdminError::NotFound)?;
        let grant = change.role == "account_manager";
        if key.kind == ClientKeyKind::Admin
            || (key.suspended && grant)
            || change
                .expected_role
                .as_deref()
                .is_some_and(|r| r != key.role())
        {
            return Err(KeyAdminError::Config(ConfigError::AccountConflict));
        }
        if key.role() != change.role {
            key.account_manager_grant = grant.then(|| ulid::Ulid::new().to_string());
        }
        Ok(json!({"ok":true,"id":key.id,"role":key.role()}))
    });
    match result {
        Ok(reply) => Json(reply).into_response(),
        Err(KeyAdminError::Config(ConfigError::AccountConflict)) => failure(StatusCode::CONFLICT),
        Err(e) => key_admin_error_response(e),
    }
}

// Bind to the exact key generation + delegation. A regrant or rotated secret
// cannot finish another authorization. This value is never serialized.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Permit {
    id: String,
    digest: String,
    grant: Option<String>,
}
impl Permit {
    pub(super) fn resolve(
        app: &AppState,
        tenant: &Tenant,
        presented: Option<&str>,
    ) -> Option<Self> {
        let digest = config::client_key_digest(presented?);
        if tenant.retired_secret {
            return None;
        }
        let key = app
            .keys
            .list()
            .into_iter()
            .find(|k| k.id == tenant.id && k.key_digest == digest)?;
        let permit = Self {
            id: key.id.clone(),
            digest,
            grant: key.account_manager_grant.clone(),
        };
        permit.matches(&key).then_some(permit)
    }
    fn matches(&self, k: &ClientKey) -> bool {
        k.id == self.id
            && k.key_digest == self.digest
            && !k.suspended
            && k.revoked_at_ms.is_none()
            && k.account_manager_grant == self.grant
            && matches!(k.role(), "account_manager" | "admin")
    }
    fn active(&self, app: &AppState) -> bool {
        app.keys.list().iter().any(|k| self.matches(k))
    }
    // Checked on the fresh config inside the existing write lock, even after
    // reading a slow request body or waiting on a provider.
    pub(super) fn authorize(&self, cfg: &Config, target: Option<&str>) -> Result<(), ConfigError> {
        if !cfg.client_keys.iter().any(|k| self.matches(k))
            || target.is_some_and(|name| {
                !cfg.accounts
                    .iter()
                    .any(|a| a.name == name && subscription(a.credential.kind()))
            })
        {
            return Err(ConfigError::AccountConflict);
        }
        Ok(())
    }
}
pub(super) fn subscription(kind: &str) -> bool {
    matches!(kind, "oauth" | "codex" | "grok" | "gemini")
}

// An explicit allowlist; never pass an administrator dashboard through
// and then try to delete today's set of private fields from it. Empty legacy
// fields allow the same Islands Rust core to decode both dashboard shapes.
fn projection(d: &dashboard::DashboardDoc) -> Value {
    let rows: Vec<_> = d
        .accounts
        .iter()
        .filter(|a| subscription(&a.kind))
        .map(|a| {
            json!({
                "name":a.name,"revision":a.revision,"type":a.kind,"status":a.status,"order":a.order,"healthy":a.healthy,
                "paused":a.paused,"seven_day":a.seven_day,"fable_weekly":a.fable_weekly,
                "cooldown_until":a.cooldown_until,"in_flight":a.in_flight,
                "pool":a.pool,"pool_label":a.pool_label,"pool_until":a.pool_until,
                "totals":{"requests":0,"input_tokens":0,"output_tokens":0},
                "session":{"requests":0,"ok":0,"errors":0,"tokens_in":0,"tokens_out":0}
            })
        })
        .collect();
    let visible = |name: &str| rows.iter().any(|r| r["name"] == name);
    let current: serde_json::Map<_, _> = d
        .current_by_group
        .iter()
        .filter(|(_, name)| visible(name))
        .map(|(group, name)| (group.clone(), json!(name)))
        .collect();
    let keys: Vec<_> = d
        .client_keys
        .iter()
        .filter(|k| k.revoked_at_ms.is_none())
        .map(|k| {
            json!({
                "id":k.id,"name":k.name,"kind":"default","suspended":k.suspended,"created_at_ms":0
            })
        })
        .collect();
    let pools: Vec<_> = d
        .pools
        .iter()
        .map(|pool| {
            json!({"name":pool.name,"mode":pool.mode,
        "members":pool.members.iter().filter(|name|visible(name)).collect::<Vec<_>>()})
        })
        .collect();
    json!({"access_role":"account_manager","version":d.version,"port":d.port,
        "current":d.current.as_deref().filter(|s|visible(s)),"current_by_group":current,
        "accounts":rows,"client_keys":keys,"pools":pools,
        "email_anonymous":d.email_anonymous,"show_fable_weekly":d.show_fable_weekly,
        "quota_display":d.quota_display,"tui_theme":d.tui_theme,
        "pid":0,"uptime_secs":0,"upstream":"","refresh_ahead_secs":0,"evaluate_tick_secs":0,
        "select_params":{"seven_day_max":d.select_params.seven_day_max,"usage_max_age_secs":0},
        "scheduler":{"next_eval_in_secs":0},"poller":[],"logs":[],
        "totals":{"requests":0,"ok":0,"errors":0,"tokens_in":0,"tokens_out":0,"rpm_5m":0.0,"in_flight":0},
        "activity":{"in_flight":[],"completed":[]}
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pause {
    expected_revision: Option<String>,
    account: String,
    paused: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Remove {
    expected_revision: Option<String>,
    name: String,
    confirm: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Assign {
    expected_revision: Option<String>,
    account: String,
    pool: String,
    until: Option<Value>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Order {
    id: String,
    pools: Value,
}

fn failure(code: StatusCode) -> Response {
    let message = match code {
        StatusCode::FORBIDDEN => "subscription management is not allowed",
        StatusCode::CONFLICT => "account or login has changed",
        StatusCode::NOT_FOUND => "account or login not found",
        StatusCode::BAD_GATEWAY => "provider sign-in failed",
        StatusCode::SERVICE_UNAVAILABLE => "subscription management is unavailable",
        _ => "invalid subscription operation",
    };
    super::relay_error(code, message)
}
fn mutation_error(error: ConfigError) -> StatusCode {
    if matches!(error, ConfigError::AccountConflict) {
        StatusCode::CONFLICT
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}
fn pool_error(error: pool_admin::PoolAdminError) -> StatusCode {
    match error {
        pool_admin::PoolAdminError::Config(e) => mutation_error(e),
        _ => StatusCode::BAD_REQUEST,
    }
}

pub(super) async fn handle(app: &AppState, permit: Permit, req: Request) -> Response {
    let result = dispatch(app, &permit, req).await;
    if !permit.active(app) {
        return failure(StatusCode::FORBIDDEN);
    }
    let mut res = match result {
        Ok(body) => Json(body).into_response(),
        Err(code) => failure(code),
    };
    // Lets the TLS adapter distinguish this projection from a legacy
    // daemon or an unexpected upstream response, including on failures.
    res.headers_mut().insert(
        "x-llmux-islands",
        http::HeaderValue::from_static("subscriptions-v1"),
    );
    res
}

async fn dispatch(app: &AppState, permit: &Permit, req: Request) -> Result<Value, StatusCode> {
    let path = req.uri().path();
    let path = path
        .strip_prefix("/llmux/islands/")
        .or_else(|| path.strip_prefix("/llmux/"))
        .ok_or(StatusCode::FORBIDDEN)?
        .to_owned();
    if req.headers().get_all("x-api-key").iter().count() != 1
        || req.headers().contains_key("authorization")
    {
        return Err(StatusCode::FORBIDDEN);
    }
    if req.method() == Method::GET {
        return match path.as_str() {
            "dashboard" if req.uri().query().is_none() => {
                Ok(projection(&dashboard::build_doc(app, SystemTime::now())))
            }
            "login/status" => login::status(app, permit, req.uri()).await,
            _ => Err(StatusCode::FORBIDDEN),
        };
    }
    if req.method() != Method::POST
        || !matches!(
            path.as_str(),
            "pause-account"
                | "remove-account"
                | "pools/assign"
                | "keys/pools"
                | "login/start"
                | "login/cancel"
                | "login/complete"
        )
    {
        return Err(StatusCode::FORBIDDEN);
    }
    if req.uri().query().is_some()
        || !req
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(';')
                    .next()
                    .is_some_and(|s| s.trim().eq_ignore_ascii_case("application/json"))
            })
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let bytes = to_bytes(req.into_body(), 16 * 1024)
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if !permit.active(app) {
        return Err(StatusCode::FORBIDDEN);
    }
    macro_rules! parse {
        ($type:ty) => {
            serde_json::from_slice::<$type>(&bytes).map_err(|_| StatusCode::BAD_REQUEST)?
        };
    }
    let check_target = |name: &str| {
        let target = app
            .pool
            .credential(&crate::scheduler::AccountId(name.into()));
        if target.is_some_and(|c| subscription(c.kind())) {
            Ok(())
        } else {
            Err(StatusCode::FORBIDDEN)
        }
    };
    match path.as_str() {
        "pause-account" => {
            let b = parse!(Pause);
            check_target(&b.account)?;
            if !app
                .set_account_paused_checked(
                    &b.account,
                    b.paused,
                    &AccountGuard::revision(b.expected_revision),
                    Some(permit),
                )
                .map_err(mutation_error)?
            {
                return Err(StatusCode::NOT_FOUND);
            }
            Ok(json!({"ok":true,"account":b.account,"paused":b.paused}))
        }
        "remove-account" => {
            let b = parse!(Remove);
            check_target(&b.name)?;
            if !b.confirm {
                return Err(StatusCode::BAD_REQUEST);
            }
            if !app
                .remove_account_checked(
                    &b.name,
                    &AccountGuard::revision(b.expected_revision),
                    Some(permit),
                )
                .map_err(mutation_error)?
            {
                return Err(StatusCode::NOT_FOUND);
            }
            Ok(json!({"ok":true,"name":b.name,"removed":true}))
        }
        "pools/assign" => {
            let b = parse!(Assign);
            check_target(&b.account)?;
            let until =
                pool_admin::parse_until(b.until.as_ref()).map_err(|_| StatusCode::BAD_REQUEST)?;
            let entry = app
                .assign_pool_checked(
                    &b.account,
                    &b.pool,
                    until,
                    &AccountGuard::revision(b.expected_revision),
                    Some(permit),
                )
                .map_err(pool_error)?;
            Ok(json!({"ok":true,"entry":entry.to_json()}))
        }
        "keys/pools" => {
            let b = parse!(Order);
            let pools: Option<Vec<String>> =
                serde_json::from_value(b.pools).map_err(|_| StatusCode::BAD_REQUEST)?;
            let entry = app
                .mutate_pool_config(|cfg| {
                    permit
                        .authorize(cfg, None)
                        .map_err(pool_admin::PoolAdminError::Config)?;
                    pool_admin::set_key_pools(cfg, &b.id, pools.as_deref())
                })
                .map_err(pool_error)?;
            Ok(json!({"ok":true,"entry":{"id":b.id,"pools":entry}}))
        }
        "login/start" => login::start(app, permit, parse!(login::Start)).await,
        "login/complete" => login::complete(app, permit, parse!(login::Complete)).await,
        "login/cancel" => login::cancel(app, permit, parse!(login::Cancel)),
        _ => Err(StatusCode::FORBIDDEN),
    }
}
