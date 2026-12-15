use super::super::tests::row;
use super::*;
use serde_json::{json, Value};

fn check(doc: &Value, slug: &str, window: u64, max: u64) {
    let models = doc["models"].as_array().unwrap();
    let m = models.iter().find(|m| m["slug"] == slug).unwrap();
    assert_eq!(m["context_window"], window, "{slug}");
    assert_eq!(m["max_context_window"], max, "{slug}");
    assert!(m["description"]
        .as_str()
        .unwrap()
        .contains(&format!("ctx {window}")));
}

#[test]
fn codex_windows_without_cache_distinguish_native_defaults_maxima_and_aliases() {
    let entries = crate::catalog::catalog("grok-4.7", "", crate::catalog::OPENROUTER_DEFAULT_PIN);
    let rows: Vec<CatalogRow> = serde_json::from_value(json!(entries)).unwrap();
    let out = codex_catalog(&rows, None);
    for row in rows.iter().filter(|r| r.group == "codex") {
        check(&out, &row.id, row.max_context.unwrap().min(872000), 872000);
    }
    check(&out, "astra", 872000, 872000);
    check(&out, "sol", 500000, 872000);
    check(&out, "grok-4.7[1m]", 500000, 500000);
}

#[test]
fn codex_windows_respect_smaller_caps_and_ignore_unrelated_templates() {
    let cached = json!({"models":[
        {"slug":"gpt-6.3-astra","context_window":272000,"max_context_window":600000,"auto_compact_token_limit":123456},
        {"slug":"gpt-6.2-sol","context_window":500000,"max_context_window":1000000}
    ]});
    for (id, group, cap, expected) in [
        ("gpt-6.3-astra[1m]", "codex", 1000000, 600000),
        ("gpt-6.2-sol[1m]", "codex", 1000000, 872000),
        ("gpt-6.1-terra", "codex", 128000, 128000),
        ("gpt-6-luna[1m]", "codex", 420000, 420000),
        ("gpt-6.3-astral", "codex", 990000, 990000),
        ("gpt-6.3-astra", "openrouter", 900000, 900000),
    ] {
        let out = codex_catalog(&[row(id, id, &[], Some(cap), group)], Some(&cached));
        check(&out, id, expected, expected);
    }
    let out = codex_catalog(
        &[row("grok-pinned", "Unknown", &[], None, "grok")],
        Some(&cached),
    );
    for key in [
        "context_window",
        "max_context_window",
        "auto_compact_token_limit",
    ] {
        assert!(out["models"][0][key].is_null());
    }
}
