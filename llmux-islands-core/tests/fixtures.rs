use llmux::dashboard::DashboardDoc;
use llmux_islands_core::{derive_ui_state, DeriveOptions, GaugeKind, Presentation, Provider};
use std::collections::BTreeSet;

fn read_fixture(name: &str) -> DashboardDoc {
    let raw = match name {
        "current" => include_str!("../fixtures/dashboard-current.json"),
        "legacy" => include_str!("../fixtures/dashboard-legacy.json"),
        other => panic!("unknown fixture {other}"),
    };
    serde_json::from_str(raw).expect("fixture must deserialize as the root llmux DashboardDoc")
}

fn options() -> DeriveOptions {
    DeriveOptions {
        endpoint_display: "http://127.0.0.1:3456".into(),
        remote: false,
        authenticated: true,
        api_key_configured: true,
        selected_screen_id: "primary".into(),
        presentation: Presentation::LayerShell,
    }
}

#[test]
fn current_fixture_derives_accounts_gauges_and_activity_without_reordering() {
    let mut doc = read_fixture("current");
    doc.accounts[0].cooldown_until = Some(2_000_000_123);
    doc.accounts[0].cooldown_source = Some("retry_after".into());
    let state = derive_ui_state(&doc, &options(), 1_700_000_003_000);

    assert_eq!(state.usage.accounts.len(), 2);
    assert_eq!(state.usage.accounts[0].display_name, "a***@example.com");
    assert_eq!(state.usage.accounts[0].provider, Provider::Claude);
    assert!(state.usage.accounts[0].current);
    assert_eq!(state.usage.accounts[0].gauges.len(), 2);
    assert_eq!(state.usage.accounts[0].gauges[0].kind, GaugeKind::SevenDay);
    assert_eq!(
        state.usage.accounts[0].gauges[0].resets_at,
        Some(1_700_277_200_000),
        "semantic UI timestamps use epoch milliseconds"
    );
    assert_eq!(state.window.provider_in_flight.get("claude"), Some(&2));
    assert_eq!(state.window.provider_in_flight.get("codex"), Some(&1));
    assert_eq!(state.statistics.health[0]["kind"], "oauth");
    assert_eq!(
        state.statistics.health[0]["cooldown_until_ms"],
        2_000_000_123_000_u64
    );
    assert_eq!(state.statistics.health[0]["cooldown_source"], "retry_after");

    let receipts = &state.statistics.activity_receipts;
    assert_eq!(receipts.len(), 3);
    assert_eq!(receipts[0].receipt_id, "in_flight:99");
    assert_eq!(receipts[1].status, Some(200));
    assert!(receipts[2].error);
    assert_eq!(receipts[0].path.as_deref(), Some("/v1/messages"));
    assert_eq!(receipts[1].path.as_deref(), Some("/v1/messages"));
    assert_eq!(
        receipts[2].message.as_deref(),
        Some("account account-1 failed with HTTP 503")
    );
    assert!(!serde_json::to_string(receipts)
        .expect("activity receipts JSON")
        .contains("alice@example.com"));
}

#[test]
fn fable_visibility_does_not_remove_the_semantic_gauge_data() {
    let mut doc = read_fixture("current");
    doc.show_fable_weekly = false;

    let state = derive_ui_state(&doc, &options(), 1_700_000_003_000);
    let gauge = state.usage.accounts[0]
        .gauges
        .iter()
        .find(|gauge| gauge.kind == GaugeKind::FableWeekly)
        .expect("Fable gauge remains available to platform renderers");

    assert!(!state.settings.show_fable_weekly);
    assert!(gauge.available);
    assert_eq!(gauge.used_fraction, 0.97);
    assert!(gauge.constraining);
}

#[test]
fn account_badges_use_only_known_plan_words_and_verified_lifetimes() {
    let mut doc = read_fixture("current");
    doc.accounts[1].plan = None;
    let account = &mut doc.accounts[0];
    account.plan = Some(
        serde_json::from_value(serde_json::json!({
            "label": "max20",
            "account_type": "team",
            "plan_name": "never-project-this",
            "rate_limit_tier": "do-not-expose",
        }))
        .expect("team fixture"),
    );
    account.last_refresh_ms = Some(1_700_000_000_000);
    account.token_expires_at_ms = Some(1_700_003_600_000);
    let tiles = |doc: &DashboardDoc| {
        serde_json::to_value(
            derive_ui_state(doc, &options(), 1_700_000_003_000)
                .usage
                .accounts,
        )
        .expect("account tiles")
    };
    let projected = tiles(&doc);
    assert_eq!(projected[0]["plan_label"], "max20");
    assert_eq!(projected[0]["account_type"], "team");
    assert_eq!(projected[0]["token_expiry"]["lifetime_ms"], 3_600_000);
    assert!(!projected.to_string().contains("never-project-this"));
    assert!(!projected.to_string().contains("do-not-expose"));
    assert!(projected[1].get("plan_label").is_none());
    doc.accounts[0].plan.as_mut().unwrap().label = Some("person@example.com".into());
    doc.accounts[0].last_refresh_ms = Some(1_700_003_600_001);
    let projected = tiles(&doc);
    assert!(projected[0].get("plan_label").is_none());
    assert!(projected[0]["token_expiry"].get("lifetime_ms").is_none());
}

#[test]
fn anonymous_activity_notes_replace_non_email_account_ids_with_opaque_handles() {
    let mut doc = read_fixture("current");
    let raw_account_id = "daemon-account-id-42";
    doc.accounts[0].name = raw_account_id.to_string();
    let note = doc
        .activity
        .completed
        .iter_mut()
        .find_map(|row| match row {
            llmux::dashboard::CompletedDoc::Note { text, .. } => Some(text),
            llmux::dashboard::CompletedDoc::Request { .. } => None,
        })
        .expect("activity note fixture");
    *note = format!("account {raw_account_id} failed with HTTP 429");

    let state = derive_ui_state(&doc, &options(), 1_700_000_003_000);
    let note = state
        .statistics
        .activity_receipts
        .iter()
        .find(|receipt| receipt.message.is_some())
        .expect("projected note");

    assert_eq!(
        note.message.as_deref(),
        Some("account account-1 failed with HTTP 429")
    );
    assert!(!serde_json::to_string(&state)
        .expect("anonymous state JSON")
        .contains(raw_account_id));
}

#[test]
fn anonymous_activity_notes_mask_unseen_daemon_account_slots_without_flat_redaction() {
    let mut doc = read_fixture("current");
    let retired = "retired-daemon-account-42";
    let note = doc
        .activity
        .completed
        .iter_mut()
        .find_map(|row| match row {
            llmux::dashboard::CompletedDoc::Note { text, .. } => Some(text),
            llmux::dashboard::CompletedDoc::Request { .. } => None,
        })
        .expect("activity note fixture");
    *note = format!("switch {retired} → alice@example.com (manual)");
    doc.activity
        .completed
        .push(llmux::dashboard::CompletedDoc::Note {
            at_ms: 1_700_000_003_000,
            text: format!("token refreshed: {retired} (expires 1h 5m)"),
            error: false,
        });
    doc.activity
        .completed
        .push(llmux::dashboard::CompletedDoc::Note {
            at_ms: 1_700_000_004_000,
            text: format!(
                "upstream: 429 from {retired}: provider echoed another-retired-id · retry-after 30s"
            ),
            error: true,
        });
    doc.activity
        .completed
        .push(llmux::dashboard::CompletedDoc::Note {
            at_ms: 1_700_000_005_000,
            text: "history loaded: 4 persisted requests resumed".into(),
            error: false,
        });

    let state = derive_ui_state(&doc, &options(), 1_700_000_006_000);
    let messages: Vec<_> = state
        .statistics
        .activity_receipts
        .iter()
        .filter_map(|receipt| receipt.message.as_deref())
        .collect();

    assert!(messages.contains(&"switch anonymous → account-1 (manual)"));
    assert!(messages.contains(&"token refreshed: anonymous (expires 1h 5m)"));
    assert!(messages.contains(&"upstream: 429 from anonymous · retry-after 30s"));
    assert!(messages.contains(&"history loaded: 4 persisted requests resumed"));
    let serialized = serde_json::to_string(&state).expect("anonymous state JSON");
    assert!(!serialized.contains(retired));
    assert!(!serialized.contains("another-retired-id"));
}

#[test]
fn legacy_fixture_uses_additive_defaults_instead_of_failing_or_faking_data() {
    let doc = read_fixture("legacy");
    assert!(doc.model_usage.is_empty());
    assert!(doc.client_usage.is_empty());
    assert!(doc.windowed.is_empty());
    assert!(doc.current_by_group.is_empty());

    let state = derive_ui_state(&doc, &options(), 1_700_000_003_000);
    assert!(state.usage.accounts.is_empty());
    assert!(state.statistics.models.is_empty());
    assert!(state.statistics.heatmaps.is_empty());
    assert_eq!(
        state.statistics.data_quality["cache"],
        "missing fields shown as unavailable"
    );
}

#[test]
fn identical_completed_requests_receive_distinct_stable_receipt_ids() {
    let mut doc = read_fixture("current");
    let duplicate = doc.activity.completed[0].clone();
    doc.activity.completed.insert(1, duplicate);

    let state = derive_ui_state(&doc, &options(), 1_700_000_003_000);
    let ids: Vec<_> = state
        .statistics
        .activity_receipts
        .iter()
        .map(|receipt| receipt.receipt_id.as_str())
        .collect();
    let unique: BTreeSet<_> = ids.iter().copied().collect();

    assert_eq!(unique.len(), ids.len());
}

#[test]
fn activity_receipts_carry_tenant_and_client_name() {
    // Activity client-name: the canonical receipt path (the list native
    // shells prefer) must transport the per-row attribution, or names would
    // silently blank there while the dashboard DTO shows them.
    let mut doc = read_fixture("current");
    if let Some(llmux::dashboard::CompletedDoc::Request {
        tenant,
        client_name,
        ..
    }) = doc
        .activity
        .completed
        .iter_mut()
        .find(|row| matches!(row, llmux::dashboard::CompletedDoc::Request { .. }))
    {
        *tenant = Some("k-t1".into());
        *client_name = Some("Z (U0TESTUSER1)".into());
    }

    let state = derive_ui_state(&doc, &options(), 1_700_000_003_000);
    let request = state
        .statistics
        .activity_receipts
        .iter()
        .find(|receipt| receipt.status == Some(200))
        .expect("request receipt");
    assert_eq!(request.tenant.as_deref(), Some("k-t1"));
    assert_eq!(request.client_name.as_deref(), Some("Z (U0TESTUSER1)"));
    // Rows without attribution (in-flight here) stay None — never coerced.
    let in_flight = &state.statistics.activity_receipts[0];
    assert_eq!(in_flight.receipt_id, "in_flight:99");
    assert_eq!(in_flight.tenant, None);
    assert_eq!(in_flight.client_name, None);
}

#[test]
fn anonymous_masks_email_bearing_client_names() {
    // Key names are user-chosen text and may embed an account email; under
    // the anonymity policy the receipt must not leak it (same guard as
    // account displays and notes).
    let mut doc = read_fixture("current");
    if let Some(llmux::dashboard::CompletedDoc::Request { client_name, .. }) = doc
        .activity
        .completed
        .iter_mut()
        .find(|row| matches!(row, llmux::dashboard::CompletedDoc::Request { .. }))
    {
        *client_name = Some("alice@example.com desk".into());
    }

    let state = derive_ui_state(&doc, &options(), 1_700_000_003_000);
    let serialized =
        serde_json::to_string(&state.statistics.activity_receipts).expect("receipts JSON");
    assert!(!serialized.contains("alice@example.com"));
}

#[test]
fn activity_endpoint_origin_reaches_native_receipts_independently_of_provider() {
    use llmux::tui::Endpoint;
    use llmux_islands_core::{ActivityReceipt, ReceiptKind};
    let mut doc = read_fixture("current");
    doc.activity.in_flight[0].endpoint = Endpoint::OpenAi;
    doc.activity.in_flight[0].group = Some("claude".into());
    for row in &mut doc.activity.completed {
        if let llmux::dashboard::CompletedDoc::Request {
            endpoint, group, ..
        } = row
        {
            *endpoint = Endpoint::OpenAi;
            *group = Some("claude".into());
        }
    }
    let state = derive_ui_state(&doc, &options(), 1_700_000_003_000);
    let receipts = &state.statistics.activity_receipts;
    assert_eq!(receipts[0].endpoint, Endpoint::OpenAi);
    assert_eq!(receipts[0].provider, Some(Provider::Claude));
    for row in receipts.iter().filter(|r| r.kind == ReceiptKind::Request) {
        assert_eq!(row.endpoint, Endpoint::OpenAi);
        let mut wire = serde_json::to_value(row).unwrap();
        assert_eq!(wire["endpoint"], "open_ai");
        let decoded: ActivityReceipt = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(decoded.endpoint, Endpoint::OpenAi);
        wire.as_object_mut().unwrap().remove("endpoint");
        let legacy: ActivityReceipt = serde_json::from_value(wire).unwrap();
        assert_eq!(legacy.endpoint, Endpoint::Anthropic);
    }
    assert!(receipts
        .iter()
        .filter(|r| r.kind == ReceiptKind::Note)
        .all(|r| r.endpoint == Endpoint::Anthropic));
}

#[test]
fn activity_google_endpoint_origin_reaches_native_receipts() {
    use llmux::tui::Endpoint;
    use llmux_islands_core::{ActivityReceipt, ReceiptKind};
    let mut doc = read_fixture("current");
    for row in &mut doc.activity.completed {
        if let llmux::dashboard::CompletedDoc::Request {
            endpoint, group, ..
        } = row
        {
            *endpoint = Endpoint::Google;
            *group = Some("codex".into());
        }
    }
    let state = derive_ui_state(&doc, &options(), 1_700_000_003_000);
    let requests: Vec<_> = state
        .statistics
        .activity_receipts
        .iter()
        .filter(|r| r.kind == ReceiptKind::Request && r.endpoint != Endpoint::OpenAi)
        .collect();
    assert!(!requests.is_empty());
    for row in requests {
        assert_eq!(row.endpoint, Endpoint::Google);
        let wire = serde_json::to_value(row).unwrap();
        assert_eq!(wire["endpoint"], "google");
        let decoded: ActivityReceipt = serde_json::from_value(wire).unwrap();
        assert_eq!(decoded.endpoint, Endpoint::Google);
    }
}

#[test]
fn gemini_accounts_and_activity_map_to_the_gemini_provider() {
    // The daemon reports gemini accounts as `type: "gemini"` and their
    // routed requests as group `"gemini"`; both must land on their own
    // provider instead of collapsing into `unknown`.
    let mut doc = read_fixture("current");
    doc.accounts[1].kind = "gemini".into();
    doc.activity.in_flight[0].group = Some("gemini".into());
    for row in &mut doc.activity.completed {
        if let llmux::dashboard::CompletedDoc::Request { group, .. } = row {
            *group = Some("gemini".into());
        }
    }
    let state = derive_ui_state(&doc, &options(), 1_700_000_003_000);

    assert_eq!(state.usage.accounts[1].provider, Provider::Gemini);
    assert_eq!(state.usage.provider_in_flight.get("gemini"), Some(&1));
    assert_eq!(state.window.provider_in_flight.get("gemini"), Some(&1));
    assert_eq!(state.window.provider_in_flight.get("claude"), Some(&2));
    assert!(!state.window.provider_in_flight.contains_key("codex"));
    assert!(!state.window.provider_in_flight.contains_key("unknown"));

    let receipts = &state.statistics.activity_receipts;
    assert_eq!(receipts[0].provider, Some(Provider::Gemini));
    assert!(receipts
        .iter()
        .filter(|receipt| receipt.status.is_some())
        .all(|receipt| receipt.provider == Some(Provider::Gemini)));

    assert_eq!(
        serde_json::to_value(Provider::Gemini).expect("provider JSON"),
        "gemini"
    );
    assert_eq!(
        serde_json::from_value::<Provider>("gemini".into()).expect("provider from JSON"),
        Provider::Gemini
    );
}
