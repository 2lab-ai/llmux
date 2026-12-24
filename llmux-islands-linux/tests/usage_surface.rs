use std::{fs, path::PathBuf};

fn crate_path(relative: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(relative)
}

fn read(relative: &str) -> String {
    fs::read_to_string(crate_path(relative))
        .unwrap_or_else(|error| panic!("missing usage contract resource {relative}: {error}"))
}

#[test]
fn workspace_pairs_the_local_launcher_with_native_card_metrics_and_triage() {
    let usage = read("qml/Usage.qml");
    for marker in [
        "Your AI workspace",
        "Connect account",
        "Connect your first account",
        "StartCoding {",
        "UsageGauge {",
        "NEEDS ATTENTION",
        "account.plan_label",
        "account.account_type",
        "Qt.RightButton",
        "qrc:/providers/claude.svg",
        "qrc:/providers/codex.svg",
        "qrc:/providers/gemini.png",
        "Move to the bottom",
        "Dismiss",
        "reset unknown",
        "blocksIslandClose",
    ] {
        assert!(
            usage.contains(marker),
            "missing workspace behavior: {marker}"
        );
    }
    let gauge = read("qml/UsageGauge.qml");
    for marker in [
        "segmentCount: 10",
        "segmentSpacing: 1",
        "fable.constraining",
        "remaining_fraction",
        "resets_at",
        "lifetime_ms",
        "showTokenExpiry",
        "clockMs",
    ] {
        assert!(gauge.contains(marker), "missing gauge behavior: {marker}");
    }
    let launcher = read("qml/StartCoding.qml");
    for marker in [
        "Choose project folder",
        "Open in Terminal",
        "Copy command",
        "Claude Code",
        "Codex",
        "FolderDialog",
        "snapshotMode",
        "remote",
    ] {
        assert!(
            launcher.contains(marker),
            "missing launcher control: {marker}"
        );
    }
    for forbidden in [
        "Qt.openUrlExternally",
        "console.",
        "Settings {",
        "api_key",
        "access_token",
    ] {
        assert!(
            !launcher.contains(forbidden),
            "launcher leaked a side effect: {forbidden}"
        );
    }
}

#[test]
fn notices_and_project_controls_remain_legible_at_narrow_widths() {
    let usage = read("qml/Usage.qml");
    let coding = read("qml/StartCoding.qml");
    // The text depends on the width of the grid. Asking it for a height
    // during grid negotiation causes a binding loop for expired accounts.
    assert!(!usage.contains("accountWarning.implicitHeight"));
    assert!(!usage.contains("height: accountWarning.visible"));
    assert!(usage.contains("accountWarning.truncated"));
    assert!(usage.contains("!nameLabel.masked && nameText.truncated"));
    assert!(usage.contains("Math.max(128, implicitWidth)"));
    assert!(coding.contains("Math.max(126, implicitWidth)"));
    assert!(coding.contains("minimumPixelSize: 11"));
    assert!(coding.contains("columns: launcher.stacked ? 1 : 2"));
}

#[test]
fn changing_account_privacy_invalidates_open_menus_and_pending_removals() {
    let qml = read("qml/Usage.qml");
    assert!(qml.contains("actionAccountId && anonymous === actionAnonymous"));
    let (_, changed) = qml.split_once("onAnonymousChanged:").unwrap();
    let (reset, _) = changed.split_once("signal dispatchRequested").unwrap();
    assert!(reset.contains("actionAccountId = \"\""));
    assert!(reset.contains("accountMenu.dismiss()"));
    assert!(reset.contains("removeDialog.reject()"));
    let (before, _) = qml.split_once("accountMenu.popup(").unwrap();
    assert!(before.contains("actionAnonymous = anonymous"));
    let (_, confirm) = qml
        .split_once("objectName: \"remove-account-confirmation\"")
        .unwrap();
    let (_, accept) = confirm.split_once("onAccepted:").unwrap();
    let (guard, _) = accept.split_once("\"remove_account_confirmed\"").unwrap();
    assert!(guard.contains("if (usagePage.actionEnabled)"));
}

#[test]
fn renderer_consumes_the_canonical_usage_settings_and_receipt_contract() {
    let qml = read("qml/Usage.qml");

    for field in [
        "uiState.usage",
        "uiState.settings",
        "uiState.connection",
        "uiState.verification_receipts",
        "usage.accounts",
        "usage.current_by_group",
        "usage.provider_in_flight",
        "usage.login",
        "settings.show_fable_weekly",
    ] {
        assert!(qml.contains(field), "renderer must consume {field}");
    }

    let legacy = qml.replace("account.account_type", "");
    for legacy_field in [
        "account.account",
        "account.tier",
        "account.five_hour",
        "account.seven_day",
        "usageState",
    ] {
        assert!(
            !legacy.contains(legacy_field),
            "renderer must not depend on POC field {legacy_field}"
        );
    }
}

#[test]
fn offline_empty_and_additive_contract_values_are_tolerated() {
    let qml = read("qml/Usage.qml");

    for helper in [
        "IslandValues.arrayOrEmpty(",
        "IslandValues.objectOrEmpty(",
        "function hasValue",
        "IslandValues.hasOwn(",
        "function clampFraction",
        "function optionalText",
    ] {
        assert!(qml.contains(helper), "missing tolerant helper {helper}");
    }

    for surface in [
        "usage-offline-state",
        "usage-empty-state",
        "usage-connecting-state",
    ] {
        assert!(
            qml.contains(&format!("\"{surface}\"")),
            "missing state surface {surface}"
        );
    }

    assert!(qml.contains("uiState.lifecycle"));
    assert!(qml.contains("connection.error"));
    assert!(qml.contains("qsTr(\"Unavailable\")"));
    assert!(
        !qml.contains("|| 0"),
        "missing telemetry must not silently become a misleading zero"
    );
}

#[test]
fn account_tiles_render_only_the_semantic_privacy_safe_inventory() {
    let qml = read("qml/Usage.qml");

    for marker in [
        "account.display_name",
        "account.provider",
        "account.current",
        "account.paused",
        "account.healthy",
        "account.status",
        "account.blocked_reason",
        "account.in_flight",
        "account.token_expiry",
        "tokenExpiry.state",
        "tokenExpiry.countdown_text",
        "tokenExpiry.expires_at_ms",
        "account.warning_level",
        "account.busy_action",
    ] {
        assert!(
            qml.contains(marker),
            "missing account renderer marker {marker}"
        );
    }

    for forbidden in [
        "account.email",
        "account.name",
        "account.access_token",
        "account.refresh_token",
        "account.authorization",
        "account.provider_token",
    ] {
        assert!(
            !qml.to_ascii_lowercase().contains(forbidden),
            "tile renderer must never reference secret/raw field {forbidden}"
        );
    }
}

#[test]
fn gauges_are_dynamic_and_cover_seven_day_and_fable() {
    let qml = read("qml/Usage.qml");
    let reading = read("qml/UsageGauge.qml");

    for marker in [
        "account.gauges",
        "gauge.kind",
        "gauge.available",
        "gauge.used_fraction",
        "gauge.resets_at",
        "gauge.reset_text",
        "seven_day",
        "fable_weekly",
        "settings.show_fable_weekly",
    ] {
        assert!(qml.contains(marker), "missing gauge marker {marker}");
    }
    for marker in [
        "reading.remaining_fraction",
        "fable.constraining",
        "weekly.resets_at",
        "secondsLeft(fable.resets_at)",
        "Qt.hsva",
        "ColorAnimation",
        "ctx.setLineDash",
    ] {
        assert!(
            reading.contains(marker),
            "missing gauge projection {marker}"
        );
    }
    assert!(
        !qml.contains("five_hour"),
        "no provider has a 5h window any more (2026-11-10): no five_hour gauge kind"
    );

    assert!(
        qml.contains("Repeater") && qml.contains("visibleGauges"),
        "gauge rows must be rendered from the additive gauge array"
    );
}

#[test]
fn account_actions_are_semantic_scoped_and_remove_is_confirmation_gated() {
    let qml = read("qml/Usage.qml");

    assert!(qml.contains("signal dispatchRequested(string action, string payloadJson)"));
    for action in [
        "refresh_requested",
        "pause_account_requested",
        "remove_account_confirmed",
        "login_started",
        "login_cancelled",
        "add_api_key_submitted",
        "open_url_requested",
        "copy_text_requested",
    ] {
        assert!(
            qml.contains(&format!("\"{action}\"")),
            "missing action {action}"
        );
    }

    assert!(qml.contains("objectName: \"remove-account-confirmation\""));
    assert!(qml.contains("onAccepted:"));
    assert!(qml.contains("login.phase === \"cancelling\""));
    assert!(qml.contains("!usagePage.loginCancelling"));
    assert!(
        !qml.contains("\"remove_account_requested\""),
        "removal must not dispatch before confirmation"
    );
}

#[test]
fn account_menu_offers_pool_and_until_next_reset_and_the_card_shows_the_pool() {
    let qml = read("qml/Usage.qml");

    for marker in [
        "\"assign_pool_requested\"",
        "objectName: \"account-pool-menu\"",
        "title: qsTr(\"Pool\")",
        "objectName: \"account-pool-until-reset-menu\"",
        "title: qsTr(\"Until next reset\")",
        "qsTr(\"Global\")",
        "usage.keys",
        "account.pool",
        "account.pool_label",
        "account.pool_until_ms",
        "payload[\"until\"] = \"reset\"",
        "objectName: \"account-pool-label\"",
        "\"assign_pool\": true",
        "case \"assign_pool\":",
    ] {
        assert!(qml.contains(marker), "missing pool marker {marker}");
    }
    // The style draws the check (no icon theme). A click flips `checked`
    // locally, so each menu rebinds it to state before dispatching: the mark
    // moves only when the daemon's next dashboard says so.
    let pool_menu = qml
        .split("objectName: \"account-pool-menu\"")
        .nth(1)
        .and_then(|rest| rest.split("MenuSeparator").next())
        .expect("pool menus precede the remove separator");
    assert_eq!(pool_menu.matches("checkable: true").count(), 2);
    assert_eq!(
        pool_menu
            .matches("checked: modelData.checked === true")
            .count(),
        2
    );
    assert_eq!(pool_menu.matches("checked = Qt.binding(").count(), 2);
    assert!(
        !pool_menu.contains("icon.name"),
        "no theme-dependent check icon"
    );
}

#[test]
fn add_and_device_login_surfaces_do_not_retain_or_echo_secrets() {
    let qml = read("qml/Usage.qml");

    for provider in ["claude", "codex", "grok", "gemini", "api"] {
        assert!(qml.contains(&format!("\"key\": \"{provider}\"")));
    }
    for field in [
        "login.phase",
        "login.provider",
        "login.verification_uri",
        "login.user_code",
        "login.message",
    ] {
        assert!(qml.contains(field), "missing login field {field}");
    }
    for terminal in ["done", "error", "cancelled"] {
        assert!(qml.contains(&format!("\"{terminal}\"")));
    }

    assert!(qml.contains("echoMode: TextInput.Password"));
    assert!(qml.contains("inputMethodHints: Qt.ImhSensitiveData | Qt.ImhNoPredictiveText"));
    assert_eq!(
        qml.matches("apiKeyField.text").count(),
        2,
        "the API key may only be read into the dispatch payload and immediately cleared"
    );
    assert!(qml.contains("apiKeyField.text = \"\""));
    assert!(qml.contains("login.phase === \"pending\""));
    assert!(qml.contains("\"login_cancelled\","));
    assert!(qml.contains("\"{}\""));
    assert!(
        !qml.contains("usagePage.login.state"),
        "the renderer must not read or round-trip daemon OAuth state"
    );
    for forbidden in [
        "property string apiKey",
        "property var apiKey",
        "text: apiKeyField.text",
        "console.",
        "request_body",
        "response_body",
        "authorization",
        "provider_token",
        "XMLHttpRequest",
        "WebSocket",
        "QtNetwork",
        "fetch(",
    ] {
        assert!(
            !qml.contains(forbidden),
            "usage renderer must not retain/render/log secret material via {forbidden}"
        );
    }
}

#[test]
fn terminal_usage_operations_have_a_verification_receipt_region() {
    let qml = read("qml/Usage.qml");

    assert!(qml.contains("objectName: \"usage-verification-receipts\""));
    for operation in ["login", "add_account", "pause_account", "remove_account"] {
        assert!(qml.contains(&format!("\"{operation}\"")));
    }
    for field in [
        "receipt.operation",
        "receipt.target_display",
        "receipt.started_at_ms",
        "receipt.finished_at_ms",
        "receipt.outcome",
        "receiptRow.modelData.message",
    ] {
        assert!(
            qml.contains(field),
            "missing verification receipt field {field}"
        );
    }
}

#[test]
fn common_usage_path_keeps_primary_state_while_advanced_is_local_detail_only() {
    let qml = read("qml/Usage.qml");

    for marker in [
        "property bool advancedVisible: false",
        "objectName: \"usage-advanced-disclosure\"",
        "text: qsTr(\"Advanced\")",
        "onClicked: usagePage.advancedVisible = checked",
        "function namedGauge(account, kind)",
        "usagePage.namedGauge(account, \"seven_day\")",
        "usagePage.namedGauge(account, \"fable_weekly\")",
        "visible: !usagePage.advancedVisible",
        "Number(accountCard.account.in_flight) > 0",
        "text: qsTr(\"Active\")",
        "visible: usagePage.advancedVisible",
        "model: usagePage.advancedVisible",
        "function visibleUsageReceipts()",
        "outcome === \"failed\"",
    ] {
        assert!(qml.contains(marker), "missing Usage T6 marker {marker}");
    }

    for critical_marker in [
        "objectName: usagePage.isOffline ? \"usage-offline-state\"",
        "accountCard.account.warning_level === \"critical\"",
        "accountCard.account.healthy === false",
        "accountCard.tokenExpiry.state === \"expired\"",
        "Authentication required: this credential has expired",
    ] {
        assert!(
            qml.contains(critical_marker),
            "critical state must remain in the common path: {critical_marker}"
        );
    }

    let disclosure = qml
        .split("objectName: \"usage-advanced-disclosure\"")
        .nth(1)
        .and_then(|tail| tail.split("            }").next())
        .expect("usage disclosure block");
    assert!(!disclosure.contains("dispatchRequested"));
}

#[test]
fn test_contract_tracks_the_checked_in_schema_names() {
    let schema = read("../llmux-islands-core/contract/ui-contract.schema.json");
    for field in [
        "accounts",
        "current_by_group",
        "provider_in_flight",
        "login",
        "display_name",
        "token_expiry",
        "gauges",
        "warning_level",
        "busy_action",
        "show_fable_weekly",
        "verification_receipts",
    ] {
        assert!(
            schema.contains(&format!("\"{field}\"")),
            "schema must still expose {field}"
        );
    }
}

#[test]
fn gemini_provider_has_its_own_label_icon_and_browser_login_entry() {
    let usage = read("qml/Usage.qml");
    assert!(usage.contains("case \"gemini\": return qsTr(\"Gemini\")"));
    assert!(usage.contains("case \"gemini\": return \"qrc:/providers/gemini.png\""));
    assert!(
        !usage.contains("case \"gemini\": return \"network-connect\""),
        "gemini must not reuse the grok icon"
    );
    assert!(usage.contains("\"label\": qsTr(\"Gemini (Google)\")"));
    assert!(
        usage.contains(
            "qsTr(\"Sign in in your browser with the Google account that has Antigravity access. \
             Google may suspend accounts that use Antigravity through third-party tools.\")"
        ),
        "the gemini login entry must carry the Terms-of-Service warning"
    );
    assert!(usage.contains("Add Claude, Codex, Grok, Gemini, or an Anthropic API key."));

    let main = read("qml/Main.qml");
    assert!(main.contains("case \"gemini\": return qsTr(\"Gemini\")"));
}
