//! Subscription pools in the shared core (`.prd/28` scenarios 12-13): the
//! `assign_pool` operation, the per-tile pool fields, the key list the menus
//! offer, and lane currents.

use llmux::dashboard::DashboardDoc;
use llmux_islands_core::{
    derive_ui_state, Action, Core, DeriveOptions, Effect, KeyOption, OperationOutcome,
    OperationRequest, RefreshSource, VerificationOperation,
};
use serde_json::{json, Value};

fn fixture_value() -> Value {
    serde_json::from_str(include_str!("../fixtures/dashboard-current.json")).expect("fixture")
}

/// The anonymous fixture plus two lent subscriptions (`bob` serving its key's
/// lane, `carol` in a named pool with an end time) and three client keys.
fn pooled_value() -> Value {
    let mut value = fixture_value();
    let mut bob = value["accounts"][0].clone();
    bob["name"] = json!("bob@example.com");
    bob["pool"] = json!("key:k-0000000z");
    bob["pool_label"] = json!("Z");
    bob["pool_until"] = json!(1_797_033_600_u64);
    let mut carol = value["accounts"][0].clone();
    carol["name"] = json!("carol@example.com");
    carol["pool"] = json!("lent");
    carol["pool_label"] = json!("lent");
    value["accounts"][0]["pool"] = json!("shared");
    value["accounts"][0]["pool_label"] = json!("global");
    let accounts = value["accounts"].as_array_mut().expect("accounts");
    accounts.push(bob);
    accounts.push(carol);
    value["current_by_lane"] = json!({
        "claude/shared": "alice@example.com",
        "claude/key:k-0000000z": "bob@example.com",
    });
    value["client_keys"] = json!([
        key_row("k-0000000z", "Zed", "zed@example.com", None, false),
        key_row("k-0000000a", "alpha", "alpha@example.com", None, true),
        key_row(
            "k-0000000r",
            "retired",
            "retired@example.com",
            Some(5),
            false
        ),
    ]);
    value
}

fn key_row(
    id: &str,
    name: &str,
    email: &str,
    revoked_at_ms: Option<u64>,
    suspended: bool,
) -> Value {
    json!({
        "id": id,
        "name": name,
        "email": email,
        "kind": "default",
        "key_prefix": "ta-0000",
        "suspended": suspended,
        "created_at_ms": 1,
        "revoked_at_ms": revoked_at_ms,
    })
}

fn doc(value: Value) -> DashboardDoc {
    serde_json::from_value(value).expect("dashboard doc")
}

fn hydrated(value: Value) -> Core {
    let mut core = Core::new(DeriveOptions::default());
    let request_id = match core
        .reduce(Action::RefreshRequested {
            source: RefreshSource::Startup,
        })
        .as_slice()
    {
        [Effect::FetchDashboard { request_id }] => request_id.clone(),
        other => panic!("expected one dashboard effect, got {other:?}"),
    };
    core.reduce(Action::DashboardReceived {
        request_id,
        document: Box::new(doc(value)),
        received_at_ms: 1_700_000_003_000,
    });
    core
}

fn handle_of(core: &Core, display_prefix: char, index: usize) -> String {
    let tile = &core.state().usage.accounts[index];
    assert!(tile.display_name.starts_with(display_prefix), "{tile:?}");
    tile.id.clone()
}

#[test]
fn tiles_expose_pool_id_label_and_end_time_in_ms() {
    let state = derive_ui_state(&doc(pooled_value()), &DeriveOptions::default(), 1);
    let pools: Vec<_> = state
        .usage
        .accounts
        .iter()
        .map(|tile| {
            (
                tile.pool.as_deref(),
                tile.pool_label.as_deref(),
                tile.pool_until_ms,
            )
        })
        .collect();
    assert_eq!(
        pools,
        [
            (Some("shared"), Some("global"), None),
            (None, None, None),
            (Some("key:k-0000000z"), Some("Z"), Some(1_797_033_600_000)),
            (Some("lent"), Some("lent"), None),
        ]
    );
}

#[test]
fn a_daemon_without_pools_leaves_every_pool_field_empty() {
    let state = derive_ui_state(&doc(fixture_value()), &DeriveOptions::default(), 1);
    assert!(state.usage.accounts.iter().all(|tile| tile.pool.is_none()
        && tile.pool_label.is_none()
        && tile.pool_until_ms.is_none()));
    assert!(state.usage.keys.is_empty());
}

#[test]
fn key_list_offers_live_keys_sorted_by_name_without_email() {
    let state = derive_ui_state(&doc(pooled_value()), &DeriveOptions::default(), 1);
    assert_eq!(
        state.usage.keys,
        [
            KeyOption {
                id: "k-0000000a".into(),
                name: "alpha".into(),
            },
            KeyOption {
                id: "k-0000000z".into(),
                name: "Zed".into(),
            },
        ],
        "revoked keys are dropped, suspended keys stay, names sort case-insensitively"
    );
    let serialized = serde_json::to_string(&state).expect("state JSON");
    for email in [
        "zed@example.com",
        "alpha@example.com",
        "retired@example.com",
    ] {
        assert!(!serialized.contains(email), "leaked key email {email}");
    }
}

#[test]
fn anonymous_mode_masks_emails_in_pool_labels_and_key_names() {
    let mut value = pooled_value();
    value["accounts"][2]["pool_label"] = json!("bob@example.com laptop");
    value["client_keys"][0]["name"] = json!("zed@example.com");
    let state = derive_ui_state(&doc(value), &DeriveOptions::default(), 1);
    let serialized = serde_json::to_string(&state).expect("state JSON");
    assert!(!serialized.contains("bob@example.com"));
    assert!(!serialized.contains("zed@example.com"));
    assert_eq!(
        state.usage.accounts[2].pool.as_deref(),
        Some("key:k-0000000z"),
        "the pool id is posted back verbatim"
    );
}

#[test]
fn a_lane_current_marks_its_tile_current() {
    let state = derive_ui_state(&doc(pooled_value()), &DeriveOptions::default(), 1);
    let current: Vec<_> = state
        .usage
        .accounts
        .iter()
        .map(|tile| tile.current)
        .collect();
    // alice (shared lane + current_by_group), codex (current_by_group), bob
    // (its key's lane); carol is in a pool with no current.
    assert_eq!(current, [true, true, true, false]);
    assert_eq!(
        state.usage.current_by_group.len(),
        2,
        "current_by_group stays the shared lane"
    );
}

#[test]
fn assign_pool_maps_the_opaque_handle_to_the_raw_account_and_marks_the_tile_busy() {
    let mut core = hydrated(pooled_value());
    let handle = handle_of(&core, 'a', 0);
    assert!(
        handle.starts_with("account-"),
        "anonymous fixture: {handle}"
    );

    let effects = core.reduce(Action::OperationStarted {
        id: "pool-1".into(),
        request: OperationRequest::AssignPool {
            account_id: handle.clone(),
            pool: "key:k-0000000z".into(),
            until: Some("reset".into()),
        },
        target_display: Some("opaque selection".into()),
        started_at_ms: 10,
    });
    assert!(
        matches!(
            effects.as_slice(),
            [Effect::RunOperation {
                operation_id,
                request: OperationRequest::AssignPool { account_id, pool, until },
            }] if operation_id == "pool-1"
                && account_id == "alice@example.com"
                && pool == "key:k-0000000z"
                && until.as_deref() == Some("reset")
        ),
        "{effects:?}"
    );
    assert_eq!(
        core.state().operation.as_ref().map(|op| op.kind.as_str()),
        Some("assign_pool")
    );
    assert_eq!(
        core.state().usage.accounts[0].busy_action.as_deref(),
        Some("assign_pool")
    );
    assert!(!serde_json::to_string(core.state())
        .expect("state JSON")
        .contains("alice@example.com"));

    let refresh = core.reduce(Action::OperationFinished {
        id: "pool-1".into(),
        outcome: OperationOutcome::Succeeded,
        message: "subscription moved to the pool until the next reset".into(),
        finished_at_ms: 20,
    });
    assert!(matches!(
        refresh.as_slice(),
        [Effect::FetchDashboard { .. }]
    ));
    let receipt = core.state().verification_receipts.last().expect("receipt");
    assert_eq!(receipt.operation, VerificationOperation::AssignPool);
    assert_eq!(receipt.outcome, OperationOutcome::Succeeded);
    assert!(core.state().usage.accounts[0].busy_action.is_none());
    let receipt_json = serde_json::to_value(receipt).expect("receipt JSON");
    assert_eq!(receipt_json["operation"], "assign_pool");
}

#[test]
fn a_refusal_that_echoes_the_raw_account_is_receipted_with_the_handle() {
    let mut core = hydrated(pooled_value());
    let handle = handle_of(&core, 'a', 0);
    core.reduce(Action::OperationStarted {
        id: "pool-refused".into(),
        request: OperationRequest::AssignPool {
            account_id: handle.clone(),
            pool: "key:k-0000000z".into(),
            until: Some("reset".into()),
        },
        target_display: None,
        started_at_ms: 10,
    });
    core.reduce(Action::OperationFinished {
        id: "pool-refused".into(),
        outcome: OperationOutcome::Failed,
        message: "the weekly reset of \"alice@example.com\" is less than an hour away, so a loan until reset would end at once".into(),
        finished_at_ms: 20,
    });
    let receipt = core.state().verification_receipts.last().expect("receipt");
    assert_eq!(receipt.outcome, OperationOutcome::Failed);
    assert_eq!(
        receipt.message,
        format!("the weekly reset of \"{handle}\" is less than an hour away, so a loan until reset would end at once")
    );
    assert!(!serde_json::to_string(core.state())
        .expect("state JSON")
        .contains("alice@example.com"));
}

#[test]
fn with_anonymity_off_a_refusal_receipt_still_masks_the_raw_account_like_its_target() {
    // Receipts outlive a view frame, so they are privacy-safe whatever the
    // display preference (privacy::display_receipt_target); the daemon's
    // refusal reason is the one daemon body that reaches a receipt.
    let mut value = pooled_value();
    value["email_anonymous"] = json!(false);
    let mut core = hydrated(value);
    let handle = core.state().usage.accounts[0].id.clone();
    assert_eq!(
        handle, "alice@example.com",
        "handles are raw ids with anonymity off"
    );
    core.reduce(Action::OperationStarted {
        id: "pool-refused".into(),
        request: OperationRequest::AssignPool {
            account_id: handle,
            pool: "key:k-0000000z".into(),
            until: Some("reset".into()),
        },
        target_display: None,
        started_at_ms: 10,
    });
    core.reduce(Action::OperationFinished {
        id: "pool-refused".into(),
        outcome: OperationOutcome::Failed,
        message: "the weekly reset of \"alice@example.com\" is less than an hour away, so a loan until reset would end at once".into(),
        finished_at_ms: 20,
    });
    let receipt = core.state().verification_receipts.last().expect("receipt");
    assert_eq!(receipt.target_display.as_deref(), Some("a***@example.com"));
    assert_eq!(
        receipt.message,
        "the weekly reset of \"a***@example.com\" is less than an hour away, so a loan until reset would end at once"
    );
}

#[test]
fn assign_pool_rejects_unknown_handles_and_invalid_requests_before_http() {
    let mut core = hydrated(pooled_value());
    let handle = handle_of(&core, 'a', 0);
    let cases = [
        (
            "alice@example.com",
            "key:k-0000000z",
            None,
            "unknown account handle",
        ),
        (handle.as_str(), " ", None, "pool is required"),
        (
            handle.as_str(),
            "key:k-0000000z",
            Some("tomorrow"),
            "until must be \"reset\"",
        ),
        (
            handle.as_str(),
            "shared",
            Some("reset"),
            "until needs a key or named pool",
        ),
    ];
    for (index, (account_id, pool, until, expected)) in cases.into_iter().enumerate() {
        let effects = core.reduce(Action::OperationStarted {
            id: format!("pool-bad-{index}"),
            request: OperationRequest::AssignPool {
                account_id: account_id.into(),
                pool: pool.into(),
                until: until.map(Into::into),
            },
            target_display: None,
            started_at_ms: 100 + index as u64,
        });
        assert!(effects.is_empty(), "case {index} must not reach HTTP");
        let receipt = core
            .state()
            .verification_receipts
            .last()
            .expect("rejection receipt");
        assert_eq!(receipt.operation, VerificationOperation::AssignPool);
        assert_eq!(receipt.outcome, OperationOutcome::Failed);
        assert!(
            receipt.message.contains(expected),
            "case {index}: {}",
            receipt.message
        );
        assert!(core.state().operation.is_none());
    }
}

#[test]
fn account_edit_version_tracks_the_displayed_row_without_storing_raw_identity() {
    let mut value = pooled_value();
    value["accounts"][0]["revision"] = json!("x".repeat(43));
    value["accounts"][1]["revision"] = json!("invalid@example.test");
    let state = derive_ui_state(&doc(value), &DeriveOptions::default(), 1);
    assert_eq!(state.usage.accounts[0].revision, Some("x".repeat(43)));
    assert_eq!(state.usage.accounts[1].revision, None);
    assert_ne!(state.usage.accounts[0].id, "alice@example.com");
}
