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

#[cfg(unix)]
#[tokio::test]
async fn picker_window_travels_from_launch_to_activity_but_not_to_raw_clients() {
    use std::os::unix::fs::PermissionsExt;
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-cx")])).await;
    let dir = proxy._tmp.path();
    let stub = dir.join("codex");
    std::fs::write(&stub, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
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
    use std::os::unix::fs::{symlink, PermissionsExt};
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-cx")])).await;
    let dir = proxy._tmp.path();
    let home = dir.join("codex-home");
    std::fs::create_dir(&home).unwrap();
    let stub = dir.join("codex");
    std::fs::write(&stub, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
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
