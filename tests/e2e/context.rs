use super::*;
use serde_json::{json, Value};

#[tokio::test]
async fn codex_context_variant_survives_activity_without_splitting_the_wire_model() {
    let (base, twin) = ("gpt-6.3-astra", "gpt-6.3-astra[1m]");
    let mock = MockUpstream::spawn().await;
    let mut config = codex_config(&mock, vec![codex_account("cx", "at-cx")]);
    config.codex.default_model = base.into();
    let proxy = Proxy::spawn_config(config).await;
    let client = reqwest::Client::new();
    // base, explicit twin, implicit twin, unknown falling back to the base pin, native twin
    for model in [base, twin, "astra", "gpt-unknown[1m]", "gpt-6.3[1m]"] {
        mock.push(ScriptedResponse::sse_codex(CODEX_RESPONSES_SSE, 32, &[]));
        let req = if model == "gpt-6.3[1m]" {
            client
                .post(proxy.url("/v1/responses"))
                .json(&json!({"model":model, "input":"hi", "stream":true}))
        } else {
            client.post(proxy.url("/v1/messages")).json(&json!({"model":model, "stream":model == twin, "messages":[{"role":"user","content":"hi"}]}))
        };
        let res = req.header("x-api-key", E2E_ADMIN_KEY).send().await.unwrap();
        res.error_for_status().unwrap().bytes().await.unwrap();
    }
    for req in mock.seen() {
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(body["model"], base);
    }
    for requests in records(&proxy, base, 5).await {
        let hints = requests
            .iter()
            .map(|r| r["context_model"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(hints, [None, Some(twin), Some(twin), None, Some(twin)]);
    }
}

async fn records(proxy: &Proxy, model: &str, count: usize) -> [Vec<Value>; 2] {
    let doc = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let res = get_dashboard(proxy, Some(E2E_ADMIN_KEY)).await;
            let doc: Value = res.json().await.unwrap();
            if doc["model_usage"][0]["requests"] == count {
                break doc;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let history = std::fs::read_to_string(proxy._tmp.path().join("activity.jsonl")).unwrap();
    let persisted = history
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    [
        doc["activity"]["completed"].as_array().unwrap().clone(),
        persisted,
    ]
    .map(|mut rows| {
        rows.retain(|r| r["model"] == model);
        assert_eq!(rows.len(), count);
        rows.sort_by_key(|r| r["id"].as_u64());
        rows
    })
}

/// A client that only prints its arguments, one to a line.
#[cfg(unix)]
fn stub_client(dir: &std::path::Path, name: &str) {
    use std::os::unix::fs::PermissionsExt;
    let stub = dir.join(name);
    std::fs::write(&stub, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn picker_window_travels_from_launch_to_activity_but_not_to_raw_clients() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-cx")])).await;
    let dir = proxy._tmp.path();
    stub_client(dir, "codex");
    let cache = json!({"models":[{"slug":"gpt-6.3-astra", "context_window":272000, "max_context_window":600000}]});
    std::fs::write(dir.join("models_cache.json"), cache.to_string()).unwrap();
    let launch = |args: &[&str]| {
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_llmux"));
        cmd.env_clear()
            .env("PATH", dir)
            .env("HOME", dir)
            .env("TMPDIR", dir)
            .env("LLMUX_CONFIG", &proxy.config_path)
            .env("CODEX_HOME", dir)
            .arg("--remote")
            .arg(proxy.addr.to_string())
            .args(["run", "--codex"])
            .args(args);
        cmd.output()
    };
    let header = "x-llmux-codex-windows";
    let mut windows = None;
    for args in [
        &["--no-model-picker"][..],
        &["--", "exec", "-c", "model_catalog_json=custom"],
        &["--", "exec"],
    ] {
        let out = launch(args).await.unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).unwrap();
        let value = stdout.lines().find_map(|line| {
            line.strip_prefix(&format!("model_providers.llmux.http_headers.{header}="))
        });
        if args == ["--", "exec"] {
            windows = Some(
                serde_json::from_str::<String>(value.expect("managed picker header")).unwrap(),
            );
        } else {
            assert!(value.is_none());
        }
    }
    let windows = windows.unwrap();
    let out = launch(&["--", "exec", "-c", "model_context_window=500000"])
        .await
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let value = stdout
        .lines()
        .find_map(|line| {
            line.strip_prefix(&format!("model_providers.llmux.http_headers.{header}="))
        })
        .unwrap();
    let overridden: String = serde_json::from_str(value).unwrap();
    let client = reqwest::Client::new();
    let uid = json!({"session_id":"12345678-1234-5678-1234-567812345678"}).to_string();
    for (id, hint) in [
        ("astra", Some(windows.as_str())),
        ("gpt-6.3-astra", Some(windows.as_str())),
        ("gpt-6.3-astra", Some(overridden.as_str())),
        ("gpt-6.3-astra", Some("gpt-6.3-astra=?")),
        ("gpt-6.3[1m]", Some(windows.as_str())),
        ("gpt-6.3-astra[1m]", None),
        ("astra", Some("gpt-6.3-astra[1m]=9999999")),
        ("gpt-6.3-astra", Some("gpt-6.3-astra=999999")),
    ] {
        mock.push(ScriptedResponse::sse_codex(CODEX_RESPONSES_SSE, 2048, &[]));
        let mut req = client
            .post(proxy.url("/v1/responses"))
            .bearer_auth(E2E_ADMIN_KEY)
            .json(&json!({"model":id,"input":"hi","stream":true,"metadata":{"user_id":uid}}));
        if let Some(w) = hint {
            req = req.header(header, w);
        }
        req.send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .bytes()
            .await
            .unwrap();
    }
    for rows in records(&proxy, "gpt-6.3-astra", 8).await {
        assert!(rows.iter().all(|r| r["user_id"] == uid));
        assert_eq!(rows[0]["codex_context_window"], 600000);
        assert_eq!(rows[1]["codex_context_window"], 272000);
        assert_eq!(rows[2]["codex_context_window"], 500000);
        assert_eq!(rows[3]["codex_context_window"], 0);
        assert_eq!(rows[4]["context_model"], "gpt-6.3-astra[1m]");
        assert_eq!(rows[4]["codex_context_window"], 600000);
        assert_eq!(rows[5]["context_model"], "gpt-6.3-astra[1m]");
        assert!(rows[5..]
            .iter()
            .all(|r| r.get("codex_context_window").is_none()));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn picker_reads_user_and_profile_windows_without_forwarding_config() {
    use std::os::unix::fs::symlink;
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-cx")])).await;
    let dir = proxy._tmp.path();
    let home = dir.join("codex-home");
    std::fs::create_dir(&home).unwrap();
    stub_client(dir, "codex");
    std::fs::write(
        home.join("config.toml"),
        "model_context_window = 500_000\n[other]\nprivate = 'fixture-only'",
    )
    .unwrap();
    std::fs::write(
        home.join("wide.config.toml"),
        "model_context_window = 400000",
    )
    .unwrap();
    std::fs::write(
        dir.join("escape.config.toml"),
        "model_context_window = 300000",
    )
    .unwrap();
    symlink(
        dir.join("escape.config.toml"),
        home.join("link.config.toml"),
    )
    .unwrap();
    let project = dir.join("project");
    let nested = project.join("a/b");
    let other = dir.join("unrelated");
    for root in [&project, &other] {
        std::fs::create_dir_all(root.join(".codex")).unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
    }
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(
        project.join(".codex/config.toml"),
        "model_context_window = 456789",
    )
    .unwrap();
    std::fs::write(
        other.join(".codex/config.toml"),
        "[other]\nmodel_context_window = 123456",
    )
    .unwrap();
    let linked = other.join("link");
    std::fs::create_dir(&linked).unwrap();
    symlink(project.join(".codex"), linked.join(".codex")).unwrap();
    let linked_file = other.join("link-file/.codex");
    std::fs::create_dir_all(&linked_file).unwrap();
    symlink(
        project.join(".codex/config.toml"),
        linked_file.join("config.toml"),
    )
    .unwrap();
    let bad = other.join("malformed/.codex");
    std::fs::create_dir_all(&bad).unwrap();
    std::fs::write(bad.join("config.toml"), "[invalid").unwrap();
    for (args, expected) in [
        (&[][..], "500000"),
        (&["-C", "../project"], "?"),
        (&["--cd=../project/a/b", "-p", "wide"], "?"),
        (&["--cd", "../project/a/b", "--ignore-rules"], "?"),
        (&["-C../project", "--ignore-user-config"], "?"),
        (
            &["-C", "../project", "-c", "model_context_window=350000"],
            "350000",
        ),
        (&["--cd", "link"], "?"),
        (&["--cd", "link-file"], "?"),
        (&["--cd", "malformed"], "?"),
        (&["--", "--cd", "../project"], "500000"),
        (&["-p", "wide"], "400000"),
        (
            &["--profile=wide", "-c", "model_context_window=0x7a120"],
            "500000",
        ),
        (&["--ignore-user-config", "--profile", "wide"], "272000"),
        (&["-p", "../escape"], "?"),
        (&["-p", "link"], "?"),
        (&["-c", "model_catalog_json = \"custom.json\""], ""),
    ] {
        let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_llmux"))
            .current_dir(&other)
            .env_clear()
            .env("PATH", dir)
            .env("HOME", dir)
            .env("TMPDIR", dir)
            .env("LLMUX_CONFIG", &proxy.config_path)
            .env("CODEX_HOME", &home)
            .arg("--remote")
            .arg(proxy.addr.to_string())
            .args(["run", "--codex", "--", "exec"])
            .args(args)
            .output()
            .await
            .unwrap();
        assert!(out.status.success());
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(!stdout.contains("fixture-only"));
        let header = stdout.lines().find(|line| {
            line.starts_with("model_providers.llmux.http_headers.x-llmux-codex-windows=")
        });
        assert!(
            !header.unwrap_or_default().contains("456789"),
            "never send the project value"
        );
        if expected.is_empty() {
            assert!(header.is_none());
        } else {
            assert!(
                header
                    .unwrap()
                    .contains(&format!("gpt-6.3-astra={expected},")),
                "{args:?}"
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn claude_code_learns_where_each_model_ends() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-cx")])).await;
    let dir = proxy._tmp.path();
    stub_client(dir, "claude");
    let (home, project) = (dir.join("home"), dir.join("project"));
    for sub in [
        home.join(".claude"),
        project.join(".claude"),
        project.join(".git"),
        project.join("src"),
    ] {
        std::fs::create_dir_all(sub).unwrap();
    }
    const ALL: [Option<u64>; 3] = [Some(872_000), Some(500_000), Some(500_000)];
    let user =
        r#"{"autoCompactWindow":800000,"modelSettings":{"grok":{"autoCompactWindow":450000}}}"#;
    let project_file = r#"{"modelSettings":{"grok":{"autoCompactWindow":600000}}}"#;
    let local = r#"{"modelSettings":{"grok":{"autoCompactWindow":400000}}}"#;
    let (none, small, broken) = ("", r#"{"autoCompactWindow":250000}"#, "{broken");
    for (files, args, windows) in [
        ([none; 3], "", ALL),
        ([small, none, none], "", [None; 3]),
        // The user's own windows stay, except where the provider ends before. The
        // nearest file decides: its 600k are more than Grok has, its 400k less.
        (
            [user, project_file, none],
            "",
            [None, Some(500_000), Some(500_000)],
        ),
        ([user, project_file, local], "", [None, None, Some(500_000)]),
        // Only the files that this launch loads.
        (
            [user, project_file, broken],
            "--setting-sources=user",
            [None, None, Some(500_000)],
        ),
        (
            [user, project_file, local],
            "--setting-sources=project, local",
            [Some(872_000), None, Some(500_000)],
        ),
        // What cannot be read could say anything.
        ([broken, none, none], "", [None; 3]),
        ([broken, none, none], "--setting-sources=project", ALL),
    ] {
        for (path, text) in [
            (home.join(".claude/settings.json"), files[0]),
            (project.join(".claude/settings.json"), files[1]),
            (project.join(".claude/settings.local.json"), files[2]),
        ] {
            let _ = std::fs::remove_file(&path);
            if text != none {
                std::fs::write(path, text).unwrap();
            }
        }
        let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_llmux"))
            .current_dir(project.join("src"))
            .env_clear()
            .env("PATH", dir)
            .env("HOME", &home)
            .env("TMPDIR", dir)
            .env("LLMUX_CONFIG", &proxy.config_path)
            .arg("--remote")
            .arg(proxy.addr.to_string())
            .args(["run", "--", "-p"])
            .args((!args.is_empty()).then_some(args))
            .output()
            .await
            .unwrap();
        let stdout = String::from_utf8(out.stdout).unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        let mut handed = stdout.lines().skip_while(|arg| *arg != "--settings");
        let document: Value = handed
            .nth(1)
            .and_then(|settings| serde_json::from_str(settings).ok())
            .unwrap_or_else(|| panic!("{stdout}{stderr}"));
        assert_ne!(document["modelPicker"]["options"][0]["model"], Value::Null);
        let unread = files[0] == broken && args.is_empty();
        assert_eq!(stderr.contains("windows not injected"), unread, "{stderr}");
        let window = |model: &str| document["modelSettings"][model]["autoCompactWindow"].as_u64();
        assert_eq!(
            ["gpt-6.3-astra", "grok", "grok-4.7"].map(window),
            windows,
            "{files:?} {args}"
        );
        assert_eq!(window("claude-opus-5-6"), None);
    }
}

#[tokio::test]
async fn managed_codex_without_user_metadata_keeps_a_separate_dashboard_session() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-cx")])).await;
    let client = reqwest::Client::new();
    let thread = "12345678-1234-5678-9234-567812345678";
    let model = "gpt-6.3-astra";
    for (id, picker, user) in [
        (thread, true, false),
        (thread, true, false),
        ("12345678-1234-5678-9234-567812345679", true, false),
        (thread, false, false),
        ("not-a-thread", true, false),
        (thread, true, true),
    ] {
        mock.push(ScriptedResponse::sse_codex(CODEX_RESPONSES_SSE, 2048, &[]));
        let mut req = client
            .post(proxy.url("/v1/responses"))
            .bearer_auth(E2E_ADMIN_KEY)
            .header("thread-id", id);
        if picker {
            req = req.header("x-llmux-codex-windows", "gpt-6.3-astra[1m]=600000");
        }
        let mut input = json!({"model":"gpt-6.3-astra[1m]","input":"hi","stream":true,"prompt_cache_key":"shared"});
        if user {
            input["metadata"] = json!({"user_id":"already-attributed"});
        }
        req.json(&input)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .bytes()
            .await
            .unwrap();
    }
    let [live, history] = records(&proxy, model, 6).await;
    for rows in [&live, &history] {
        let key = rows[0]["codex_session_id"]
            .as_str()
            .expect("managed Codex needs a card");
        assert_eq!(key.len(), 36);
        assert_ne!(key, thread);
        assert_eq!(rows[1]["codex_session_id"], key);
        let other = rows[2]["codex_session_id"]
            .as_str()
            .expect("second thread has a card");
        assert_eq!(other.len(), 36);
        assert_ne!(other, key);
        assert!(rows[..5].iter().all(|r| r["user_id"].is_null()));
        assert!(rows[3..].iter().all(|r| r["codex_session_id"].is_null()));
        assert_eq!(rows[5]["user_id"], "already-attributed");
    }
    assert_eq!(live[0]["codex_session_id"], history[0]["codex_session_id"]);
    for req in mock.seen() {
        let sent: Value = serde_json::from_slice(&req.body).unwrap();
        assert!(sent.get("codex_session_id").is_none());
        assert_eq!(sent["prompt_cache_key"], "shared");
    }
}

#[tokio::test]
async fn switch_context_keeps_only_the_selected_grok_window() {
    let client = reqwest::Client::new();
    let base = "grok-4.7";
    let fast = "grok-4.7-build-fast";
    for (request, created, terminal, served, hint, expected) in [
        (base, base, Some("grok-4.5"), "grok-4.5", "200000", None),
        ("grok", base, Some("grok-4.5"), "grok-4.5", "?", None),
        (base, "grok-4.3", None, "grok-4.3", "200000", None),
        (base, "grok-4.5", Some(base), base, "200000", Some(200000)),
        (base, base, Some(fast), fast, "200000", Some(200000)),
        (base, "grok-4.7-build", None, "grok-4.7-build", "?", Some(0)),
    ] {
        let mock = MockUpstream::spawn().await;
        let mut config = routing_config(&mock, vec![grok_routing_account(&mock)], "error");
        config.grok.upstream = mock.base_url();
        let proxy = Proxy::spawn_config(config).await;
        let start = json!({"type":"response.created","response":{"model":created}});
        let end = json!({"type":"response.completed","response":{"model":terminal,
            "status":"completed","output":[],"usage":{"input_tokens":200000,"output_tokens":1000}}});
        for stream in [false, true] {
            mock.push(ScriptedResponse::sse_plain(
                &format!("data: {start}\n\ndata: {end}\n\n"),
                64,
            ));
            client
                .post(proxy.url("/v1/responses"))
                .bearer_auth(E2E_ADMIN_KEY)
                .header("thread-id", "12345678-1234-5678-9234-567812345678")
                .header(
                    "x-llmux-codex-windows",
                    format!("gpt-6.3-astra=272000,{base}={hint},grok-4.5=100000"),
                )
                .json(&json!({"model":request,"input":"hi","stream":stream}))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .bytes()
                .await
                .unwrap();
        }
        for rows in records(&proxy, served, 2).await {
            assert!(rows[0]["codex_session_id"].is_string());
            assert_eq!(rows[0]["codex_session_id"], rows[1]["codex_session_id"]);
            for r in rows {
                assert_eq!(
                    r["codex_context_window"],
                    json!(expected),
                    "{request} → {served}"
                );
            }
        }
    }
}

#[tokio::test]
async fn switch_context_codex_prices_the_served_model_not_the_stamp_or_picker() {
    let client = reqwest::Client::new();
    let astra = "gpt-6.3-astra";
    let sol = "gpt-6.2-sol";
    for (created, reported, served, cost) in [
        (astra, Some(sol), sol, 0.311),
        (sol, None, sol, 0.311),
        (sol, Some("grok-4.3"), sol, 0.311),
        (sol, Some(astra), astra, 1.244),
        (astra, Some("gpt-6.2-sold"), astra, 1.244),
    ] {
        let start = json!({"type":"response.created","response":{"id":"r","model":created}});
        let end = json!({"type":"response.completed","response":{"id":"r","status":"completed",
            "model":reported,"output":[],"usage":{"input_tokens":200000,"output_tokens":1000,
            "input_tokens_details":{"cached_tokens":60000,"cache_write_tokens":30000}}}});
        let late =
            json!({"type":"response.failed","response":{"model":astra,"usage":{"input_tokens":2}}});
        let wire = format!("data: {start}\n\ndata: {end}\n\ndata: {late}\n\n");
        for native in [true, false] {
            for stream in [false, true] {
                let mock = MockUpstream::spawn().await;
                mock.push(ScriptedResponse::sse_codex(&wire, 64, &[]));
                let mut config = codex_config(&mock, vec![codex_account("cx", "at-cx")]);
                config.codex.client_model = Some("display-only".into());
                let proxy = Proxy::spawn_config(config).await;
                let request = if native {
                    client
                        .post(proxy.url("/v1/responses"))
                        .header(
                            "x-llmux-codex-windows",
                            "gpt-6.3-astra[1m]=200000,gpt-6.2-sol=220000",
                        )
                        .json(&json!({"model":"astra","input":"hi","stream":stream}))
                } else {
                    client.post(proxy.url("/v1/messages"))
                        .json(&json!({"model":"astra","messages":[{"role":"user","content":"hi"}],"stream":stream}))
                };
                let body = request
                    .bearer_auth(E2E_ADMIN_KEY)
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .text()
                    .await
                    .unwrap();
                if native && stream {
                    assert_eq!(body, wire);
                }
                if !native {
                    assert!(body.contains("display-only"));
                }
                let row = accounting_row(&proxy).await;
                assert_eq!(row["model"], served, "native={native} stream={stream}");
                assert!((row["cost_usd"].as_f64().unwrap() - cost).abs() < 1e-9);
                assert_eq!(
                    row["context_model"],
                    json!((served == astra).then_some("gpt-6.3-astra[1m]"))
                );
                assert_eq!(
                    row["codex_context_window"],
                    json!((native && served == astra).then_some(200000))
                );
            }
        }
    }
}

#[tokio::test]
async fn switch_context_applies_the_messages_beta_to_the_fallback_model() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "at-a")]).await;
    let client = reqwest::Client::new();
    let model = "claude-sonnet-5-5";
    let served = "claude-opus-4-6";
    let start = json!({"type":"message_start","message":{"model":model}});
    let delta = json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},
        "usage":{"iterations":[{"type":"fallback_message","model":served,"input_tokens":10,"output_tokens":5}]}});
    for beta in [
        "context-1m-2025-08-07-extra",
        "other, context-1m-2025-08-07",
    ] {
        mock.push(ScriptedResponse::sse_plain(
            &format!("event: message_start\ndata: {start}\n\nevent: message_delta\ndata: {delta}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"),
            64,
        ));
        client
            .post(proxy.url("/v1/messages"))
            .header("anthropic-beta", beta)
            .json(&json!({"model":model,"messages":[{"role":"user","content":"hi"}],"stream":true}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .bytes()
            .await
            .unwrap();
    }
    for rows in records(&proxy, served, 2).await {
        assert!(rows[0]["context_model"].is_null());
        assert_eq!(rows[1]["context_model"], "claude-opus-4-6[1m]");
    }
}

#[tokio::test]
async fn claude_context_beta_is_an_exact_messages_opt_in_not_a_billing_model() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "at-a")]).await;
    let client = reqwest::Client::new();
    let model = "claude-opus-4-6";
    for (beta, stream) in [
        ("context-1m-2025-08-07-extra", false),
        ("other, context-1m-2025-08-07", false),
        ("context-1m-2025-08-07", true),
    ] {
        mock.push(if stream {
            ScriptedResponse::sse_plain(
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                256,
            )
        } else {
            ScriptedResponse::ok("{}")
        });
        client
            .post(proxy.url("/v1/messages"))
            .header("anthropic-beta", "other")
            .header("anthropic-beta", beta)
            .header("x-llmux-codex-windows", "gpt-6.3-astra=123")
            .json(
                &json!({"model":model,"messages":[{"role":"user","content":"hi"}],"stream":stream}),
            )
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .bytes()
            .await
            .unwrap();
    }
    for rows in records(&proxy, model, 3).await {
        assert!(rows[0].get("context_model").is_none());
        for r in &rows[1..] {
            assert_eq!(r["context_model"], "claude-opus-4-6[1m]");
        }
        assert!(rows.iter().all(|r| r.get("codex_context_window").is_none()));
    }
}
