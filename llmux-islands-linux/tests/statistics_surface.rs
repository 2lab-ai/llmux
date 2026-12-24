use std::{fs, path::PathBuf};

fn crate_path(relative: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(relative)
}

fn read(relative: &str) -> String {
    fs::read_to_string(crate_path(relative))
        .unwrap_or_else(|error| panic!("missing statistics contract resource {relative}: {error}"))
}

#[test]
fn renderer_consumes_the_canonical_statistics_contract() {
    let qml = read("qml/Statistics.qml");

    for field in [
        "uiState.statistics",
        "statistics.overview",
        "statistics.models",
        "statistics.clients",
        "statistics.health",
        "statistics.heatmaps",
        "statistics.activity_receipts",
        "uiState.verification_receipts",
        "statistics.data_quality",
    ] {
        assert!(qml.contains(field), "renderer must consume {field}");
    }

    for legacy_field in ["statistics.summary", "statistics.receipts"] {
        assert!(
            !qml.contains(legacy_field),
            "renderer must not depend on POC field {legacy_field}"
        );
    }
}

#[test]
fn every_statistics_surface_has_an_explicit_renderer() {
    let qml = read("qml/Statistics.qml");

    for object_name in [
        "statistics-overview",
        "statistics-heatmaps",
        "statistics-models",
        "statistics-clients",
        "statistics-activity-receipts",
    ] {
        assert!(
            qml.contains(&format!("objectName: \"{object_name}\"")),
            "missing surface {object_name}"
        );
    }

    for quality_key in ["model_usage", "windowed", "cost", "cache"] {
        assert!(qml.contains(quality_key), "missing qualifier {quality_key}");
    }

    for marker in [
        "property alias snapshotReceiptTarget: receiptEvidenceSection",
        "function renderedVerificationReceiptCount()",
        "Verification receipts",
    ] {
        assert!(
            qml.contains(marker),
            "missing receipt evidence marker {marker}"
        );
    }
}

#[test]
fn overview_heatmap_model_client_and_health_rows_cover_the_inventory() {
    let qml = read("qml/Statistics.qml");

    for marker in [
        "overview.requests",
        "overview.tokens_in",
        "overview.tokens_out",
        "overview.errors",
        "overview.cost_usd",
        "topModels",
        "Math.max(1, Number(overview.requests))",
        "heatmap.window",
        "heatmap.cells",
        "cell.account_display",
        "cell.requests",
        "cell.errors",
        "row.requests",
        "row.ok",
        "row.errors",
        "row.in_flight",
        "row.last_used_ms",
        "row.cache_read",
        "row.cache_creation",
        "row.cost_usd",
        "row.accounts",
        "statisticsPage.clientLabel(row.client)",
        "clientCard.row.requests",
        "clientCard.row.errors",
        "clientCard.row.cost_usd",
        "clientCard.row.last_seen_ms",
        "credential_type",
        "cooldown_until_ms",
        "blocked_reason",
        "token_expires_at_ms",
        "last_refresh_ms",
    ] {
        assert!(
            qml.contains(marker),
            "missing inventory renderer marker {marker}"
        );
    }
}

#[test]
fn request_receipts_cover_all_metadata_without_rendering_bodies_or_secrets() {
    let qml = read("qml/Statistics.qml");

    for field in [
        "receipt_id",
        "kind",
        "occurred_at_ms",
        "status",
        "method",
        "path",
        "account_display",
        "provider",
        "model",
        "effort",
        "fast",
        "tokens.input",
        "tokens.output",
        "cache.read",
        "cache.creation",
        "cost_usd",
        "duration_ms",
        "elapsed_ms",
        "message",
        "error",
    ] {
        assert!(qml.contains(field), "receipt renderer must consume {field}");
    }

    for forbidden in [
        "request_body",
        "response_body",
        "prompt_content",
        "authorization",
        "api_key",
        "provider_token",
    ] {
        assert!(
            !qml.to_ascii_lowercase().contains(forbidden),
            "renderer must never reference secret-bearing field {forbidden}"
        );
    }
}

#[test]
fn optional_and_additive_values_render_as_unavailable_instead_of_zero() {
    let qml = read("qml/Statistics.qml");

    for helper in [
        "IslandValues.arrayOrEmpty(",
        "IslandValues.objectOrEmpty(",
        "function hasValue",
        "function optionalNumber",
        "function optionalTime",
    ] {
        assert!(qml.contains(helper), "missing tolerant helper {helper}");
    }

    assert!(
        qml.contains("qsTr(\"Unavailable\")"),
        "missing values need an explicit unavailable label"
    );
    assert!(
        !qml.contains("|| 0"),
        "optional telemetry must not silently become a misleading zero"
    );
}

#[test]
fn common_statistics_path_has_summary_and_accounts_with_local_advanced_details() {
    let qml = read("qml/Statistics.qml");

    for marker in [
        "property bool advancedVisible: false",
        "property bool receiptSnapshotMode: false",
        "advancedVisible || receiptSnapshotMode",
        "objectName: \"statistics-advanced-disclosure\"",
        "onClicked: statisticsPage.advancedVisible = checked",
        "objectName: \"statistics-overview\"",
        "objectName: detailed ? \"statistics-health\" : \"statistics-account-overview\"",
        "function healthSummaryReason(row)",
        "statisticsPage.effectiveAdvancedVisible",
        "objectName: \"statistics-section-picker\"",
        "objectName: \"statistics-refresh\"",
        "statisticsPage.dispatchRequested(\"refresh\",",
        "Behavior on x",
        "statisticsPage.selectedSection",
        "qsTr(\"Overview\")",
        "qsTr(\"Models\")",
        "qsTr(\"Clients\")",
        "qsTr(\"Health\")",
        "qsTr(\"Token heat\")",
        "qsTr(\"Recent activity\")",
        "qsTr(\"Top models\")",
        "qsTr(\"Account health\")",
        "!statisticsPage.receiptSnapshotMode",
    ] {
        assert!(
            qml.contains(marker),
            "missing Statistics T6 marker {marker}"
        );
    }

    let disclosure = qml
        .split("objectName: \"statistics-advanced-disclosure\"")
        .nth(1)
        .and_then(|tail| tail.split("            }").next())
        .expect("statistics disclosure block");
    assert!(!disclosure.contains("dispatchRequested"));
    assert!(disclosure.contains("checked: statisticsPage.effectiveAdvancedVisible"));
    assert!(
        !disclosure.contains("enabled: !statisticsPage.receiptSnapshotMode"),
        "receipt evidence must render the selected Advanced disclosure at normal contrast"
    );
}

#[test]
fn receipt_metadata_flow_does_not_bind_layout_height_to_visibility() {
    let qml = read("qml/Statistics.qml");

    assert!(qml.contains("Layout.preferredHeight: childrenRect.height"));
    assert!(
        !qml.contains("Layout.preferredHeight: visible ? childrenRect.height : 0"),
        "visibility-dependent preferredHeight creates a QQuickLayoutAttached binding loop"
    );
}

#[test]
fn test_contract_tracks_the_checked_in_schema_names() {
    let schema = read("../llmux-islands-core/contract/ui-contract.schema.json");
    for field in [
        "overview",
        "models",
        "clients",
        "health",
        "heatmaps",
        "activity_receipts",
        "data_quality",
    ] {
        assert!(
            schema.contains(&format!("\"{field}\"")),
            "schema must still expose {field}"
        );
    }
}

#[test]
fn activity_endpoint_background_is_independent_of_backend_provider() {
    let qml = read("qml/Statistics.qml");
    assert!(qml.contains("receipt.kind !== \"note\" && receipt.endpoint === \"open_ai\""));
    assert!(qml.contains("? \"#282828\""));
    assert!(qml.contains("receipt.kind !== \"note\" && receipt.endpoint === \"google\""));
    assert!(qml.contains("? \"#1c2434\" : \"transparent\""));
}

#[test]
fn stats_details_keep_actions_bound_to_the_selected_account_and_render_only_plain_text() {
    let qml = read("qml/Statistics.qml");
    for marker in [
        "function clientLabel",
        "function modelIdentity",
        "function renderedHeatmapCellCount()",
        "function renderedServingAccountCount()",
        "textFormat: Text.PlainText",
        "statisticsPage.dispatchRequested(\"pause_account_requested\"",
        "objectName: \"statistics-remove-confirmation\"",
        "statisticsPage.pendingAccount",
        "statisticsPage.accountActionEnabled",
        "standardButtons: Dialog.Cancel | Dialog.Ok",
        "receipt.client_name",
        "receipt.account_display",
        "receipt.receipt_id",
        "show_fable_weekly",
        "fable_weekly",
        "seven_day",
        "used_fraction",
        "gauge.constraining",
    ] {
        assert!(
            qml.contains(marker),
            "missing Statistics action/detail {marker}"
        );
    }
    let (before, accepted) = qml.split_once("onAccepted:").unwrap();
    assert!(!before.contains("remove_account_confirmed"));
    assert!(accepted.contains("remove_account_confirmed"));
    assert!(!qml.contains("Text.RichText"));
    assert!(!qml.contains("Text.AutoText"));
    assert!(!qml.contains("text: account.id"));
}

#[test]
fn initial_zeroes_are_never_a_dashboard_and_names_follow_anonymity() {
    let qml = read("qml/Statistics.qml");
    assert!(qml.contains("hasDashboard: online || (isNumber(connection.last_success_ms)"));
    for area in ["statistics-overview", "statistics-last-dashboard"] {
        let (_, tail) = qml.split_once(&format!("objectName: \"{area}\"")).unwrap();
        let visible = tail.lines().find(|line| line.contains("visible:")).unwrap();
        assert!(visible.contains("statisticsPage.hasDashboard"));
    }
    assert!(qml.contains("visible: !statisticsPage.hasDashboard"));
    assert!(qml.contains("settings.email_anonymous === true"));
    assert!(qml.contains("return qsTr(\"Anonymous account\")"));
    assert!(qml.contains("statisticsPage.accountLabel(cell.account_display)"));
    assert!(qml.contains("statisticsPage.accountLabel(statisticsPage.pendingAccount.display_name)"));
    assert!(!qml.contains("text: account.row.display_name"));
}

#[test]
fn privacy_switch_discards_account_identity_before_a_removal_can_be_accepted() {
    let qml = read("qml/Statistics.qml");
    let (_, changed) = qml.split_once("onAnonymousChanged: {").unwrap();
    let (changed, _) = changed.split_once("\n    }").unwrap();
    assert!(changed.contains(r#"expandedAccount = """#));
    let (clear, _) = changed.split_once("removeDialog.reject()").unwrap();
    assert!(clear.contains(r#"removalId = """#));
    let (before_open, _) = qml.split_once("removeDialog.open()").unwrap();
    assert!(before_open.contains("statisticsPage.removalAnonymous = statisticsPage.anonymous"));
    assert!(qml.contains("removalId && anonymous === removalAnonymous"));
    let (_, accepted) = qml.split_once("onAccepted:").unwrap();
    let (guard, _) = accepted.split_once("remove_account_confirmed").unwrap();
    assert!(guard.contains("accountActionEnabled(statisticsPage.pendingAccount)"));
}
