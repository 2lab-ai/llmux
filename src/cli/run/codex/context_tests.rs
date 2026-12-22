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
    for requested in [Ok(Some(500000)), Ok(Some(u64::MAX)), Err(())] {
        let table = picker_windows(&out, requested);
        eprintln!(
            "picker {requested:?}: {} bytes, {} curated ids",
            table.len(),
            table.split(',').count()
        );
        assert!(table.len() <= 2048);
        assert_eq!(table.split(',').count(), rows.len());
        for row in &rows {
            let max = if row.group == "codex" {
                872000
            } else {
                row.max_context.unwrap()
            };
            let expected = match requested {
                Ok(Some(n)) => n.min(max).to_string(),
                _ => "?".to_string(),
            };
            let entry = format!("{}={expected}", row.id);
            assert!(table.split(',').any(|s| s == entry), "missing {entry}");
        }
    }
}

#[test]
fn explicit_picker_windows_follow_codex_precedence_and_the_actual_row_maximum() {
    let cached = json!({"models":[{"slug":"gpt-6.3-astra","context_window":272000,"max_context_window":600000}]});
    let rows = [
        row("gpt-6.3-astra", "Astra", &[], Some(272000), "codex"),
        row("gpt-6.3-astra[1m]", "Astra", &[], Some(1000000), "codex"),
        row("gpt-6.1-terra", "Terra", &[], Some(128000), "codex"),
    ];
    let catalog = codex_catalog(&rows, Some(&cached));
    let table = |args: &[&str]| {
        let mut args: Vec<_> = args.iter().map(|a| a.to_string()).collect();
        args.insert(0, "--ignore-user-config".into());
        picker_windows(&catalog, PickerSettings::parse(&args).window(None))
    };
    let expected = |n| format!("gpt-6.3-astra={n},gpt-6.3-astra[1m]={n},gpt-6.1-terra=128000");
    assert_eq!(
        table(&["-c", "model_context_window=500000"]),
        expected(500000)
    );
    for literal in ["0x7a120", "0o1720440", "0b1111010000100100000"] {
        assert_eq!(
            table(&["-c", &format!("model_context_window={literal}")]),
            expected(500000)
        );
    }
    assert_eq!(
        table(&["--config=model_context_window=900000"]),
        expected(600000)
    );
    assert_eq!(
        table(&[
            "-cmodel_context_window=200000",
            "--config",
            "model_context_window = 320_000"
        ]),
        expected(320000)
    );
    assert_eq!(
        table(&[
            "model_context_window=42",
            "-c",
            "profile.model_context_window=12",
            "--",
            "-c",
            "model_context_window=42"
        ]),
        table(&[])
    );
    for val in [
        "0",
        "-1",
        "unresolved",
        "__12",
        "5__0",
        "18446744073709551616",
    ] {
        let arg = format!("model_context_window={val}");
        assert!(table(&["-c", &arg]).starts_with("gpt-6.3-astra=?"));
    }
}

#[test]
fn cached_base_default_is_not_an_override_ceiling() {
    let cached = json!({"models":[{"slug":"gpt-6.3-astra","context_window":200000,"max_context_window":600000}]});
    let rows = [row("gpt-6.3-astra", "Astra", &[], Some(272000), "codex")];
    check(
        &codex_catalog(&rows, Some(&cached)),
        "gpt-6.3-astra",
        200000,
        600000,
    );
    let mut higher = cached;
    higher["models"][0]["context_window"] = json!(400000);
    let doc = codex_catalog(&rows, Some(&higher));
    check(&doc, "gpt-6.3-astra", 400000, 600000);
    assert_eq!(picker_windows(&doc, Ok(None)), "gpt-6.3-astra=400000");
    higher["models"][0]["context_window"] = json!(900000);
    check(
        &codex_catalog(&rows, Some(&higher)),
        "gpt-6.3-astra",
        600000,
        600000,
    );
    let limited = [row("gpt-6.3-astra", "Astra", &[], Some(150000), "codex")];
    check(
        &codex_catalog(&limited, Some(&higher)),
        "gpt-6.3-astra",
        150000,
        150000,
    );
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
