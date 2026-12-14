//! The key holder's own view: `GET /llmux/me` (`.prd/28-account-lending-and-
//! key-pools.md` "Per-key view", trace T4). The pools a key walks, in walk
//! order, each with its subscriptions, and which one served the key last — a
//! pure function over one pool snapshot, like the `/llmux/status` document.
//!
//! Masking: an admin credential reads account names; any other key reads
//! each subscription as `<group> #<n>`, `n` its 1-based position in that
//! pool's member list as shown (grouped by backend group, config order within
//! a group). Nothing else in the view names an account. A non-admin key also
//! reads no other key's name, a plan only as a known plan word, and nothing of
//! where it was last served once that pool has left its order.

use std::collections::HashMap;
use std::time::SystemTime;

use crate::dashboard::LastServed;
use crate::proxy::keys::Tenant;
use crate::proxy::plans::AccountPlan;
use crate::scheduler::select::{self, IneligibleReason, SelectParams};
use crate::scheduler::{AccountSnapshot, Lane, PoolId, PoolSnapshot};

/// The inputs of [`me_json`], read once by the handler.
pub struct ViewInput<'a> {
    /// The caller (never the keyless `local` tenant: the gate refuses it).
    pub tenant: &'a Tenant,
    /// The tenant's walk order ([`crate::proxy::server::PoolRouting::order_for`]).
    pub order: &'a [PoolId],
    pub snapshot: &'a PoolSnapshot,
    pub params: &'a SelectParams,
    /// Config `routing.enabled`: whether a lane is per backend group.
    pub routing_enabled: bool,
    /// Subscription plans by account name (`AppState::plans`).
    pub plans: &'a HashMap<String, AccountPlan>,
    /// Client key names by key id — the label of a key's own pool. For a
    /// non-admin caller only its own entry is read.
    pub key_names: &'a HashMap<String, String>,
    pub last_served: Option<&'a LastServed>,
    pub now: SystemTime,
}

/// The `GET /llmux/me` document:
/// `{key: {id, name}, order: [{pool, label, mode, members: [{label, group,
/// plan, used, resets_at, state, current, until}]}], last_served: {at, group,
/// pool, pool_label, member} | null}`. Times are epoch seconds and `used` is the
/// weekly used fraction (0–1), as in `/llmux/status`.
///
/// For a non-admin key: member labels are `<group> #<n>`; `plan` is a known
/// plan word or null; only the caller's own key name is resolved; and a
/// `last_served` from a pool no longer in the caller's order keeps `at` and
/// `group` with `pool`, `pool_label` and `member` null. `last_served.pool` is
/// the pool's id, which tells apart two pools whose labels read the same.
pub fn me_json(view: &ViewInput<'_>) -> serde_json::Value {
    let admin = view.tenant.admin;
    // A non-admin caller's labels can name only itself: another key's pool
    // (which its order never holds) would read that key's id, not its name.
    let pool_label = |pool: &PoolId| {
        pool.label(|id| {
            (admin || id == view.tenant.id)
                .then(|| view.key_names.get(id).map(String::as_str))
                .flatten()
        })
    };
    // The headers-only decision is lane-wide: taken once per lane, not once
    // per member (it scans the lane).
    let mut headers_only: HashMap<Lane, bool> = HashMap::new();
    let order: Vec<serde_json::Value> = view
        .order
        .iter()
        .map(|pool| {
            let members: Vec<serde_json::Value> = members_of(view.snapshot, pool)
                .into_iter()
                .enumerate()
                .map(|(i, account)| member_json(view, account, i + 1, &mut headers_only))
                .collect();
            serde_json::json!({
                "pool": pool.0,
                "label": pool_label(pool),
                // The mode the pool's lanes select in: its own, else the
                // scheduler's (`shared` always follows the scheduler).
                "mode": select::lane_mode(view.snapshot, view.params, pool).label(),
                "members": members,
            })
        })
        .collect();
    let last_served = view.last_served.map(|served| {
        let pool = PoolId(served.pool.clone());
        // A non-admin key reads nothing of a pool it no longer walks: its
        // members are no longer its business, and their positions move with
        // no request of its own.
        let walked = admin || view.order.contains(&pool);
        // The member by the same rule as the pool rows. A subscription that
        // has since left that pool has no position in it: `null` for a
        // non-admin key, never its name.
        let member = if admin {
            Some(served.account.clone())
        } else if walked {
            // The account by name AND backend group: a later subscription of
            // another group under the same name never takes the credit.
            members_of(view.snapshot, &pool)
                .into_iter()
                .enumerate()
                .find(|(_, account)| {
                    account.id.0 == served.account
                        && served
                            .group
                            .as_deref()
                            .is_none_or(|group| group == account.group.as_str())
                })
                .map(|(i, account)| masked_label(account, i + 1))
        } else {
            None
        };
        serde_json::json!({
            "at": crate::proxy::server::epoch_secs(served.at),
            "group": served.group,
            "pool": walked.then(|| pool.0.clone()),
            "pool_label": walked.then(|| pool_label(&pool)),
            "member": member,
        })
    });
    serde_json::json!({
        "key": { "id": view.tenant.id, "name": view.tenant.name },
        "order": order,
        "last_served": last_served,
    })
}

/// The members of `pool`: grouped by backend group, config (roster) order
/// within a group.
fn members_of<'a>(snapshot: &'a PoolSnapshot, pool: &PoolId) -> Vec<&'a AccountSnapshot> {
    let mut members: Vec<&AccountSnapshot> = snapshot
        .accounts
        .iter()
        .filter(|account| &account.pool == pool)
        .collect();
    // Stable: roster order survives within each group.
    members.sort_by_key(|account| account.group);
    members
}

/// `<group> #<position>`: a member's label for a non-admin key, `position`
/// 1-based in its pool's member list.
fn masked_label(account: &AccountSnapshot, position: usize) -> String {
    format!("{} #{position}", account.group.as_str())
}

fn member_json(
    view: &ViewInput<'_>,
    account: &AccountSnapshot,
    position: usize,
    headers_only: &mut HashMap<Lane, bool>,
) -> serde_json::Value {
    let now = view.now;
    // The gate this subscription's own lane selects with — headers-only
    // decided over that lane, as the selector does.
    let lane = Lane::new(
        view.routing_enabled.then_some(account.group),
        account.pool.clone(),
    );
    let headers_only = *headers_only.entry(lane).or_insert_with_key(|lane| {
        select::headers_only_mode_in(view.snapshot, view.params, lane, now)
    });
    let gate = select::eligibility(account, view.params, now, headers_only);
    let current = view.snapshot.is_current(&account.id);
    let label = if view.tenant.admin {
        account.id.0.clone()
    } else {
        masked_label(account, position)
    };
    let week = account.seven_day.as_ref();
    serde_json::json!({
        "label": label,
        "group": account.group.as_str(),
        "plan": view
            .plans
            .get(&account.id.0)
            .and_then(|plan| plan.label.as_deref())
            .filter(|label| view.tenant.admin || PLAN_WORDS.contains(label)),
        // Null without a weekly reading; 0 once the window has reset.
        "used": week.map(|w| w.effective_utilization(now)),
        // Null without a reading and once it has passed.
        "resets_at": week
            .filter(|w| !w.is_expired(now))
            .map(|w| crate::proxy::server::epoch_secs(w.resets_at)),
        "state": state_word(gate, current),
        "current": current,
        "until": account.lend_until.map(crate::proxy::server::epoch_secs),
    })
}

/// The plan labels a non-admin key may read: the fixed Claude words
/// ([`crate::auth::plan::claude_plan_label`]) and the ChatGPT plan words
/// ([`crate::auth::plan::codex_account_type`]). A Codex label is the token's
/// plan claim passed through, so any other value reads `null` there.
const PLAN_WORDS: &[&str] = &[
    "max20",
    "max5",
    "max",
    "pro",
    "team",
    "enterprise",
    "free",
    "go",
    "plus",
    "promax",
    "business",
    "edu",
    "k12",
];

/// The member's state in one word, from the selection gate. T4 names six
/// (`ready`, `active`, `paused`, `cooling down`, `loan ended`,
/// `login failed`); a spent weekly window reads `spent` and usage too old to
/// trust reads `stale`, the TUI's words, since none of the six says it.
pub fn state_word(gate: Option<IneligibleReason>, current: bool) -> &'static str {
    match gate {
        None if current => "active",
        None => "ready",
        Some(IneligibleReason::AuthUnhealthy) => "login failed",
        // Save mode holds like a pause; the gate never says `NotInLane`.
        Some(IneligibleReason::Paused | IneligibleReason::Saved | IneligibleReason::NotInLane) => {
            "paused"
        }
        Some(IneligibleReason::LendEnded) => "loan ended",
        Some(IneligibleReason::CoolingDown | IneligibleReason::FableCoolingDown) => "cooling down",
        Some(IneligibleReason::SevenDayOverThreshold | IneligibleReason::FableWeeklyExhausted) => {
            "spent"
        }
        Some(IneligibleReason::UsageStale) => "stale",
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::config::{AccountConfig, AccountCredential, SchedulerMode};
    use crate::routing::BackendGroup;
    use crate::scheduler::window::{QuotaWindow, WindowSource};
    use crate::scheduler::{AccountId, AccountPool, LaneSlot};

    fn oauth(name: &str) -> AccountConfig {
        AccountConfig {
            name: name.to_string(),
            credential: AccountCredential::Oauth {
                account_uuid: format!("uuid-{name}"),
                access_token: format!("at-{name}"),
                refresh_token: format!("rt-{name}"),
                expires_at_ms: 0,
                tier: None,
                last_refresh_ms: None,
                login_expires_at_ms: None,
            },
        }
    }

    fn codex(name: &str) -> AccountConfig {
        AccountConfig {
            name: name.to_string(),
            credential: AccountCredential::Codex {
                account_id: format!("acct-{name}"),
                access_token: format!("at-{name}"),
                refresh_token: format!("rt-{name}"),
                expires_at_ms: 0,
                last_refresh_ms: None,
            },
        }
    }

    fn params() -> SelectParams {
        SelectParams {
            seven_day_max: 0.99,
            fable_weekly_max: 0.98,
            mode: SchedulerMode::Default,
            usage_max_age: Duration::from_secs(600),
            save_until: None,
        }
    }

    fn tenant(admin: bool) -> Tenant {
        Tenant {
            id: "k-1".into(),
            name: "Z".into(),
            admin,
            retired_secret: false,
        }
    }

    fn now() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000)
    }

    fn key_pool() -> PoolId {
        PoolId::for_key("k-1")
    }

    /// In roster order: `a@x` (claude), `cx@x` (codex), `b@x` (claude) in
    /// `key:k-1`; `c@x` in `lent` (round-robin); `d@x` in another key's pool;
    /// `e@x` in `shared`. Every account has a fresh weekly reading (25 %
    /// used, resets in two days); `a@x` is its lane's current and lent until
    /// an hour from now; `b@x` is paused.
    fn snapshot() -> PoolSnapshot {
        let pool = AccountPool::new(&[
            oauth("a@x"),
            codex("cx@x"),
            oauth("b@x"),
            oauth("c@x"),
            oauth("d@x"),
            oauth("e@x"),
        ]);
        let mut snapshot = pool.snapshot();
        for account in &mut snapshot.accounts {
            account.pool = match account.id.0.as_str() {
                "a@x" | "cx@x" | "b@x" => key_pool(),
                "c@x" => PoolId("lent".into()),
                "d@x" => PoolId::for_key("k-2"),
                _ => PoolId::shared(),
            };
            account.seven_day = Some(QuotaWindow {
                utilization: 0.25,
                resets_at: now() + Duration::from_secs(2 * 86_400),
                fetched_at: now(),
                source: WindowSource::UsagePoll,
            });
            match account.id.0.as_str() {
                "a@x" => account.lend_until = Some(now() + Duration::from_secs(3_600)),
                "b@x" => account.paused = true,
                _ => {}
            }
        }
        snapshot.current.insert(
            LaneSlot {
                group: BackendGroup::Claude,
                pool: key_pool(),
            },
            AccountId("a@x".into()),
        );
        snapshot
            .pool_modes
            .insert(PoolId("lent".into()), SchedulerMode::RoundRobin);
        snapshot
    }

    fn view_json(
        admin: bool,
        last_served: Option<&LastServed>,
        snapshot: &PoolSnapshot,
    ) -> serde_json::Value {
        let order = [key_pool(), PoolId("lent".into()), PoolId::shared()];
        view_json_in(admin, last_served, snapshot, &order, None)
    }

    fn plan(label: &str) -> AccountPlan {
        AccountPlan {
            label: Some(label.into()),
            rate_limit_tier: None,
            plan_type: None,
            account_type: None,
            organization_type: None,
            plan_name: None,
            seat_tier: None,
        }
    }

    /// [`view_json`] over `order`; `cx_plan` is the plan label of `cx@x`.
    fn view_json_in(
        admin: bool,
        last_served: Option<&LastServed>,
        snapshot: &PoolSnapshot,
        order: &[PoolId],
        cx_plan: Option<&str>,
    ) -> serde_json::Value {
        let tenant = tenant(admin);
        let mut plans = HashMap::new();
        plans.insert("a@x".to_string(), plan("max20"));
        if let Some(label) = cx_plan {
            plans.insert("cx@x".to_string(), plan(label));
        }
        let key_names: HashMap<String, String> = [
            ("k-1".to_string(), "Z".to_string()),
            ("k-2".to_string(), "Other".to_string()),
        ]
        .into_iter()
        .collect();
        me_json(&ViewInput {
            tenant: &tenant,
            order,
            snapshot,
            params: &params(),
            routing_enabled: true,
            plans: &plans,
            key_names: &key_names,
            last_served,
            now: now(),
        })
    }

    fn served(account: &str) -> LastServed {
        LastServed {
            at: now() - Duration::from_secs(30),
            group: Some("claude".into()),
            pool: key_pool().0,
            account: account.into(),
        }
    }

    /// T4 3c/6 for a default key: its order only, members grouped by backend
    /// group and labelled by position, each with plan, used, reset, state,
    /// current and loan end; nothing that names an account or another key.
    #[test]
    fn a_default_key_reads_its_order_with_masked_members() {
        let snapshot = snapshot();
        let served = served("b@x");
        let doc = view_json(false, Some(&served), &snapshot);
        let text = doc.to_string();
        assert_eq!(doc["key"], serde_json::json!({ "id": "k-1", "name": "Z" }));
        let order = doc["order"].as_array().expect("order");
        let heads: Vec<(&str, &str, &str)> = order
            .iter()
            .map(|pool| {
                (
                    pool["pool"].as_str().expect("pool"),
                    pool["label"].as_str().expect("label"),
                    pool["mode"].as_str().expect("mode"),
                )
            })
            .collect();
        assert_eq!(
            heads,
            [
                ("key:k-1", "Z", "default"),
                ("lent", "lent", "round-robin"),
                ("shared", "global", "default"),
            ]
        );
        let at = |secs: u64| now() + Duration::from_secs(secs);
        let secs = crate::proxy::server::epoch_secs;
        assert_eq!(
            order[0]["members"],
            serde_json::json!([
                {
                    "label": "claude #1", "group": "claude", "plan": "max20", "used": 0.25,
                    "resets_at": secs(at(2 * 86_400)), "state": "active", "current": true,
                    "until": secs(at(3_600)),
                },
                {
                    "label": "claude #2", "group": "claude", "plan": null, "used": 0.25,
                    "resets_at": secs(at(2 * 86_400)), "state": "paused", "current": false,
                    "until": null,
                },
                {
                    "label": "codex #3", "group": "codex", "plan": null, "used": 0.25,
                    "resets_at": secs(at(2 * 86_400)), "state": "ready", "current": false,
                    "until": null,
                },
            ])
        );
        assert_eq!(order[1]["members"][0]["label"], "claude #1");
        assert_eq!(order[2]["members"][0]["label"], "claude #1");
        assert_eq!(order[2]["members"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            doc["last_served"],
            serde_json::json!({
                "at": secs(now() - Duration::from_secs(30)),
                "group": "claude",
                "pool": "key:k-1",
                "pool_label": "Z",
                "member": "claude #2",
            })
        );
        assert!(!text.contains('@'), "{text}");
        assert!(!text.contains("k-2") && !text.contains("Other"), "{text}");
    }

    /// An admin credential reads the account names, in the pool rows and in
    /// `last_served`.
    #[test]
    fn an_admin_key_reads_account_names() {
        let snapshot = snapshot();
        let served = served("b@x");
        let doc = view_json(true, Some(&served), &snapshot);
        let labels: Vec<&str> = doc["order"][0]["members"]
            .as_array()
            .expect("members")
            .iter()
            .map(|member| member["label"].as_str().expect("label"))
            .collect();
        assert_eq!(labels, ["a@x", "b@x", "cx@x"]);
        assert_eq!(doc["order"][2]["members"][0]["label"], "e@x");
        assert_eq!(doc["last_served"]["member"], "b@x");
    }

    /// A subscription that has left the pool it served from has no position
    /// there: a default key reads `member: null`, never its name. No request
    /// yet reads `last_served: null`.
    #[test]
    fn last_served_from_a_member_that_left_reads_null() {
        let mut snapshot = snapshot();
        let served = served("b@x");
        if let Some(b) = snapshot.accounts.iter_mut().find(|a| a.id.0 == "b@x") {
            b.pool = PoolId::shared();
        }
        let doc = view_json(false, Some(&served), &snapshot);
        assert_eq!(doc["last_served"]["member"], serde_json::Value::Null);
        assert_eq!(doc["last_served"]["pool_label"], "Z");
        assert!(!doc.to_string().contains('@'), "{doc}");
        let doc = view_json(false, None, &snapshot);
        assert_eq!(doc["last_served"], serde_json::Value::Null);
    }

    /// No weekly reading: `used` and `resets_at` are null; a window that has
    /// reset reads 0 used and no reset time.
    #[test]
    fn weekly_reading_absent_or_reset() {
        let mut snapshot = snapshot();
        for account in &mut snapshot.accounts {
            match account.id.0.as_str() {
                "a@x" => account.seven_day = None,
                "cx@x" => {
                    if let Some(week) = account.seven_day.as_mut() {
                        week.resets_at = now() - Duration::from_secs(1);
                    }
                }
                _ => {}
            }
        }
        let doc = view_json(false, None, &snapshot);
        let members = &doc["order"][0]["members"];
        assert_eq!(members[0]["used"], serde_json::Value::Null);
        assert_eq!(members[0]["resets_at"], serde_json::Value::Null);
        assert_eq!(members[2]["used"], 0.0);
        assert_eq!(members[2]["resets_at"], serde_json::Value::Null);
    }

    /// Review W12-1: `last_served` from a pool the key no longer walks
    /// names neither the pool nor a member, and later moves in that pool
    /// never change it. Served by `lent`'s 2nd member; `lent` leaves the
    /// order; then `lent`'s 1st member moves out (which would make the server
    /// `claude #1`).
    #[test]
    fn last_served_from_a_pool_no_longer_walked_names_neither() {
        let mut snapshot = snapshot();
        let move_to = |snapshot: &mut PoolSnapshot, name: &str, pool: PoolId| {
            if let Some(account) = snapshot.accounts.iter_mut().find(|a| a.id.0 == name) {
                account.pool = pool;
            }
        };
        move_to(&mut snapshot, "e@x", PoolId("lent".into()));
        let served = LastServed {
            pool: "lent".into(),
            ..served("e@x")
        };
        let walked = [key_pool(), PoolId("lent".into()), PoolId::shared()];
        let doc = view_json_in(false, Some(&served), &snapshot, &walked, None);
        assert_eq!(doc["last_served"]["pool_label"], "lent");
        assert_eq!(doc["last_served"]["member"], "claude #2");

        let unlisted = [key_pool(), PoolId::shared()];
        let before = view_json_in(false, Some(&served), &snapshot, &unlisted, None);
        let secs = crate::proxy::server::epoch_secs;
        assert_eq!(
            before["last_served"],
            serde_json::json!({
                "at": secs(now() - Duration::from_secs(30)),
                "group": "claude",
                "pool": null,
                "pool_label": null,
                "member": null,
            })
        );
        move_to(&mut snapshot, "c@x", PoolId::shared());
        let after = view_json_in(false, Some(&served), &snapshot, &unlisted, None);
        assert_eq!(after["last_served"], before["last_served"]);
        // An admin still reads where it was served, by name.
        let admin = view_json_in(true, Some(&served), &snapshot, &unlisted, None);
        assert_eq!(admin["last_served"]["pool_label"], "lent");
        assert_eq!(admin["last_served"]["member"], "e@x");
    }

    /// Review: a request is never attributed to a different subscription
    /// that took the same name later — a member of another backend group
    /// under that name reads `member: null`.
    #[test]
    fn last_served_is_not_attributed_to_a_replacement_of_another_group() {
        let snapshot = snapshot();
        let other_group = LastServed {
            group: Some("codex".into()),
            ..served("a@x")
        };
        let doc = view_json(false, Some(&other_group), &snapshot);
        assert_eq!(doc["last_served"]["member"], serde_json::Value::Null);
        assert_eq!(doc["last_served"]["pool"], "key:k-1");
        let doc = view_json(false, Some(&served("a@x")), &snapshot);
        assert_eq!(doc["last_served"]["member"], "claude #1");
    }

    /// Review W12-2: a non-admin view never names another key, even when its
    /// order or `last_served` holds that key's pool; an admin view does.
    #[test]
    fn a_default_key_never_reads_another_keys_name() {
        let snapshot = snapshot();
        let other = PoolId::for_key("k-2");
        let served = LastServed {
            pool: other.0.clone(),
            ..served("d@x")
        };
        let order = [key_pool(), other.clone(), PoolId::shared()];
        let doc = view_json_in(false, Some(&served), &snapshot, &order, None);
        let text = doc.to_string();
        assert!(!text.contains("Other"), "{text}");
        assert_eq!(doc["order"][0]["label"], "Z", "its own name stays");
        let admin = view_json_in(true, Some(&served), &snapshot, &order, None);
        assert_eq!(admin["order"][1]["label"], "Other");
        assert_eq!(admin["last_served"]["pool_label"], "Other");
    }

    /// Review W12-3: a non-admin key reads `plan` only as a known plan word;
    /// any other label (a pass-through upstream value) reads null there.
    /// An admin reads the label as is.
    #[test]
    fn a_default_key_reads_only_known_plan_words() {
        let snapshot = snapshot();
        let order = [key_pool()];
        let cx = |doc: &serde_json::Value| doc["order"][0]["members"][2]["plan"].clone();
        let doc = view_json_in(false, None, &snapshot, &order, Some("promax"));
        assert_eq!(doc["order"][0]["members"][0]["plan"], "max20");
        assert_eq!(cx(&doc), "promax");
        let doc = view_json_in(false, None, &snapshot, &order, Some("acmeworkspace"));
        assert_eq!(cx(&doc), serde_json::Value::Null);
        let admin = view_json_in(true, None, &snapshot, &order, Some("acmeworkspace"));
        assert_eq!(cx(&admin), "acmeworkspace");
    }

    /// One word per gate reason: T4's six, plus `spent` and `stale`.
    #[test]
    fn state_words_cover_every_gate_reason() {
        use IneligibleReason as R;
        assert_eq!(state_word(None, false), "ready");
        assert_eq!(state_word(None, true), "active");
        for (reason, word) in [
            (R::AuthUnhealthy, "login failed"),
            (R::Paused, "paused"),
            (R::Saved, "paused"),
            (R::NotInLane, "paused"),
            (R::LendEnded, "loan ended"),
            (R::CoolingDown, "cooling down"),
            (R::FableCoolingDown, "cooling down"),
            (R::SevenDayOverThreshold, "spent"),
            (R::FableWeeklyExhausted, "spent"),
            (R::UsageStale, "stale"),
        ] {
            assert_eq!(state_word(Some(reason), true), word, "{reason:?}");
        }
    }
}
