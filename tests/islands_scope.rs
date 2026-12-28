//! End-to-end checks over the real router, with a temporary roster and no upstream.
use llmux::{
    config::{self, ClientKeyKind, Config},
    proxy::server::{router, AppState},
    scheduler::AccountPool,
};
use serde_json::{json, Value};
use std::{net::SocketAddr, path::PathBuf};
struct Fixture {
    root: PathBuf,
    url: String,
    app: AppState,
    server: tokio::task::JoinHandle<()>,
}
const ROOT_KEY: &str = "root-fixture";
impl Fixture {
    async fn new() -> Self {
        let root = std::env::temp_dir().join(format!("llmux-delegation-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&root).unwrap();
        let config:Config=serde_json::from_value(json!({
  "version":1,"proxy":{"api_key":ROOT_KEY},
  "accounts":[{"type":"oauth","name":"claude:sample","account_uuid":"one","access_token":"PRIVATE_TOKEN","refresh_token":"PRIVATE_REFRESH","expires_at_ms":9200000000000u64},
              {"type":"codex","name":"codex:two","account_id":"two","access_token":"PRIVATE_TOKEN","refresh_token":"PRIVATE_REFRESH","expires_at_ms":9200000000000u64},
              {"type":"apikey","name":"reserved","api_key":"PRIVATE_CREDENTIAL"}],
  "pools":{"design":{}}
 })).unwrap();
        let path = root.join("llmux.json");
        config::save_path(&path, &config).unwrap();
        let pool = AccountPool::new(&config.accounts);
        let mut app = AppState::new(config, pool, None, None).unwrap();
        app.config_path = Some(path);
        app.usage_control_state_path = None;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let service = router(app.clone()).into_make_service_with_connect_info::<SocketAddr>();
        let server = tokio::spawn(async move { axum::serve(listener, service).await.unwrap() });
        Self {
            root,
            url,
            app,
            server,
        }
    }
    async fn call(&self, key: &str, path: &str, payload: Option<Value>) -> (u16, Value) {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let target = format!("{}/llmux/{}", self.url, path);
        let req = match payload {
            Some(body) => client.post(&target).json(&body),
            None => client.get(&target),
        };
        let r = req.header("x-api-key", key).send().await.unwrap();
        let code = r.status().as_u16();
        (code, r.json().await.unwrap_or(Value::Null))
    }
    async fn role(&self, id: &str, role: &str) -> u16 {
        self.call(ROOT_KEY, "keys/role", Some(json!({"id":id,"role":role})))
            .await
            .0
    }
    fn key(&self, name: &str) -> (String, String) {
        let (k, s) = self
            .app
            .issue_client_key(name, None, ClientKeyKind::Default, false)
            .unwrap();
        (k.id, s)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn manager_is_explicit_per_key_and_demotion_keeps_model_access() {
    let f = Fixture::new().await;
    let (id, one) = f.key("one");
    let (other, two) = f.key("two");
    assert_eq!(f.call(&one, "dashboard", None).await.0, 403);
    assert_eq!(f.role(&id, "account_manager").await, 200);
    let (code, d) = f.call(&one, "dashboard", None).await;
    assert_eq!(code, 200);
    assert_eq!(d["access_role"], "account_manager");
    let _: llmux::dashboard::DashboardDoc = serde_json::from_value(d.clone()).unwrap();
    assert_eq!(d["accounts"].as_array().unwrap().len(), 2);
    for forbidden in [
        "PRIVATE_",
        "reserved",
        "example-secret",
        "llmux.json",
        "key_digest",
        "account_manager_grant",
        one.as_str(),
    ] {
        assert!(!d.to_string().contains(forbidden));
    }
    assert_eq!(d["activity"]["completed"], json!([]));
    assert_eq!(d["activity"]["in_flight"], json!([]));
    assert_eq!(d["logs"], json!([]));
    assert_eq!(f.call(&two, "dashboard", None).await.0, 403);
    for path in [
        "raw-io?id=0&at_ms=0",
        "keys",
        "keys/usage",
        "status",
        "raw-io/status",
        "reset-credits?account=test",
    ] {
        assert_eq!(f.call(&one, path, None).await.0, 403, "{path}");
    }
    for path in [
        "keys/role",
        "keys/new",
        "keys/rotate",
        "keys/remove",
        "inject-account",
        "add-account",
        "shutdown",
        "switch",
        "settings",
        "pools",
        "pools/remove",
        "pools/default",
        "reset-usage",
    ] {
        assert_eq!(
            f.call(
                &one,
                path,
                Some(json!({"id":other,"role":"account_manager"}))
            )
            .await
            .0,
            403,
            "{path}"
        );
    }
    let op = Some(json!({"account":"claude:sample","paused":true}));
    assert_eq!(f.call(&two, "pause-account", op.clone()).await.0, 403);
    assert_eq!(f.call(&one, "pause-account", op).await.0, 200);
    assert_eq!(
        f.call(
            &one,
            "pause-account",
            Some(json!({"account":"reserved","paused":true}))
        )
        .await
        .0,
        403
    );
    assert_eq!(
        f.call(
            &one,
            "remove-account",
            Some(json!({"name":"reserved","confirm":true}))
        )
        .await
        .0,
        403
    );
    assert_eq!(
        f.call(
            &one,
            "pools/assign",
            Some(json!({"account":"reserved","pool":"design"}))
        )
        .await
        .0,
        403
    );
    assert_eq!(
        f.call(
            &one,
            "pause-account",
            Some(json!({"account":"claude:sample","paused":false}))
        )
        .await
        .0,
        200
    );
    assert_eq!(
        f.call(
            &one,
            "pools/assign",
            Some(json!({"account":"claude:sample","pool":format!("key:{other}")}))
        )
        .await
        .0,
        200
    );
    assert_eq!(
        f.call(
            &one,
            "keys/pools",
            Some(json!({"id":other,"pools":["design"]}))
        )
        .await
        .0,
        200
    );
    assert_eq!(
        f.call(
            &one,
            "remove-account",
            Some(json!({"name":"codex:two","confirm":true}))
        )
        .await
        .0,
        200
    );
    let stored = config::load_path(&f.root.join("llmux.json")).unwrap();
    assert_eq!(stored.accounts.len(), 2);
    assert_eq!(
        stored.account_pools["claude:sample"].pool,
        format!("key:{other}")
    );
    assert_eq!(f.role(&id, "default").await, 200);
    assert_eq!(f.call(&one, "dashboard", None).await.0, 403);
    let allowed = f.app.keys.resolve(Some(&one), false);
    assert!(
        matches!(allowed,llmux::proxy::keys::Resolution::Allowed(ref t) if t.id==id && !t.admin)
    );
    assert_eq!(f.call(ROOT_KEY, "dashboard", None).await.0, 200);
}
#[tokio::test]
async fn native_sign_in_is_confined_to_a_single_live_key() {
    let f = Fixture::new().await;
    let (code, issued) = f
        .call(
            ROOT_KEY,
            "keys/new",
            Some(json!({"kind":"account_manager","name":"laptop"})),
        )
        .await;
    assert_eq!(code, 200);
    assert_eq!(issued["kind"], "account_manager");
    let key = issued["key"].as_str().unwrap();
    let id = issued["id"].as_str().unwrap();
    let (other_id, other) = f.key("other");
    assert_eq!(f.role(&other_id, "account_manager").await, 200);
    let (status, d) = f.call(key, "islands/dashboard", None).await;
    assert_eq!(status, 200);
    assert_eq!(d["access_role"], "account_manager");
    assert_eq!(
        f.call(key, "login/start", Some(json!({"provider":"openrouter"})))
            .await
            .0,
        403
    );
    let (started, attempt) = f
        .call(
            key,
            "login/start",
            Some(json!({"provider":"codex","client_callback":true})),
        )
        .await;
    assert_eq!(started, 200);
    let state = attempt["state"].as_str().unwrap();
    assert!(attempt["authorize_url"]
        .as_str()
        .unwrap()
        .starts_with("https://auth.openai.com/oauth/authorize?"));
    let status_path = format!("login/status?state={state}");
    assert_eq!(f.call(&other, &status_path, None).await.0, 404);
    assert_eq!(
        f.call(&other, "login/cancel", Some(json!({"state":state})))
            .await
            .0,
        404
    );
    assert_eq!(f.call(key, &status_path, None).await.1["phase"], "pending");
    assert_eq!(f.role(id, "default").await, 200);
    assert_eq!(f.call(key, &status_path, None).await.0, 403);
    assert_eq!(f.role(id, "account_manager").await, 200);
    assert_eq!(f.call(key, &status_path, None).await.0, 404);
    let (_, s) = f
        .call(
            key,
            "login/start",
            Some(json!({"provider":"claude","client_callback":true})),
        )
        .await;
    let handle = s["state"].as_str().unwrap();
    assert_eq!(
        f.call(
            key,
            "login/complete",
            Some(json!({"state":handle,"callback":"http://localhost:2/bad?state=x&code=fixture"}))
        )
        .await
        .0,
        400
    );
    assert_eq!(
        f.call(key, &format!("login/status?state={handle}"), None)
            .await
            .0,
        404
    );
    f.app.set_client_key_suspended(id, true).unwrap();
    assert_eq!(f.call(key, "dashboard", None).await.0, 401);
    f.app.set_client_key_suspended(id, false).unwrap();
    assert_eq!(f.call(key, "dashboard", None).await.0, 200);
    f.app.revoke_client_key(id).unwrap();
    assert_eq!(f.call(key, "dashboard", None).await.0, 401);
}

#[tokio::test]
async fn native_login_uses_the_port_reserved_on_the_viewing_mac() {
    let f = Fixture::new().await;
    let (id, key) = f.key("mac");
    assert_eq!(f.role(&id, "account_manager").await, 200);
    for (provider, port) in [
        ("codex", 1456),
        ("claude", 80),
        ("gemini", 1455),
        ("grok", 51121),
    ] {
        assert_eq!(
            f.call(
                &key,
                "islands/login/start",
                Some(json!({"provider":provider,"client_callback":true,"callback_port":port}))
            )
            .await
            .0,
            400
        );
    }
    for (provider, port, route) in [
        ("codex", 1457, "/auth/callback"),
        ("claude", 49891, "/callback"),
    ] {
        let (status, job) = f
            .call(
                &key,
                "islands/login/start",
                Some(json!({"provider":provider,"client_callback":true,"callback_port":port})),
            )
            .await;
        assert_eq!(status, 200);
        let url = reqwest::Url::parse(job["authorize_url"].as_str().unwrap()).unwrap();
        assert!(url
            .query_pairs()
            .any(|(k, v)| k == "redirect_uri" && v == format!("http://localhost:{port}{route}")));
        assert_eq!(
            f.call(
                &key,
                "islands/login/cancel",
                Some(json!({"state":job["state"]}))
            )
            .await
            .0,
            200
        );
    }
}

#[tokio::test]
async fn saved_manager_grants_survive_restart_but_not_old_secrets_or_abandoned_attempts() {
    let f = Fixture::new().await;
    let (id, key) = f.key("office");
    assert_eq!(f.role(&id, "account_manager").await, 200);
    let config = config::load_path(&f.root.join("llmux.json")).unwrap();
    let pool = AccountPool::new(&config.accounts);
    let reloaded = AppState::new(config, pool, None, None).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let service = router(reloaded).into_make_service_with_connect_info::<SocketAddr>();
    let worker = tokio::spawn(async move { axum::serve(listener, service).await.unwrap() });
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let res = http
        .get(format!("http://{address}/llmux/dashboard"))
        .header("x-api-key", &key)
        .send()
        .await
        .unwrap();
    assert_eq!(
        res.json::<Value>().await.unwrap()["access_role"],
        "account_manager"
    );
    worker.abort();
    let start = Some(json!({"provider":"claude","client_callback":true}));
    let (_, attempt) = f.call(&key, "login/start", start.clone()).await;
    let status = format!("login/status?state={}", attempt["state"].as_str().unwrap());
    let (_, rotated) = f.app.rotate_client_key(&id).unwrap();
    assert_eq!(f.call(&key, "dashboard", None).await.0, 401);
    assert_eq!(f.call(&rotated, &status, None).await.0, 404);
    let (_, next) = f.call(&rotated, "login/start", start).await;
    let status = format!("login/status?state={}", next["state"].as_str().unwrap());
    f.app.set_client_key_suspended(&id, true).unwrap();
    f.app.set_client_key_suspended(&id, false).unwrap();
    assert_eq!(f.call(&rotated, &status, None).await.0, 404);
    assert_eq!(f.role(&id, "default").await, 200);
    assert_eq!(f.call(&rotated, "islands/dashboard", None).await.0, 403);
    assert_eq!(
        http.get(format!("{}/v1/models", f.url))
            .header("x-api-key", &rotated)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
}

#[tokio::test]
async fn stale_subscription_replacement_of_the_same_type_is_rejected_on_both_routes() {
    let f = Fixture::new().await;
    let (id, key) = f.key("laptop");
    assert_eq!(f.role(&id, "account_manager").await, 200);
    let (_, doc) = f.call(ROOT_KEY, "dashboard", None).await;
    assert_eq!(doc["guarded_writes"], true);
    let revision = doc["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "codex:two")
        .unwrap()["revision"]
        .clone();
    assert!(revision.is_string());
    let (_, scoped) = f.call(&key, "dashboard", None).await;
    assert!(scoped["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["revision"] == revision));
    for (operation, mut body) in [
        (
            "pause-account",
            json!({"account":"codex:two","paused":true}),
        ),
        (
            "pools/assign",
            json!({"account":"codex:two","pool":"design"}),
        ),
        ("remove-account", json!({"name":"codex:two","confirm":true})),
    ] {
        let path = f.root.join("llmux.json");
        body["expected_revision"] = revision.clone();
        let original = std::fs::read(&path).unwrap();
        let mut other: Value = serde_json::from_slice(&original).unwrap();
        other["accounts"][1]["account_id"] = json!("different-codex");
        let other = serde_json::to_vec(&other).unwrap();
        std::fs::write(&path, &other).unwrap();
        for credential in [ROOT_KEY, &key] {
            let mut guarded = body.clone();
            if credential == ROOT_KEY {
                guarded["expected_type"] = json!("codex");
            }
            assert_eq!(
                f.call(credential, operation, Some(guarded)).await.0,
                409,
                "{operation}"
            );
            assert_eq!(std::fs::read(&path).unwrap(), other);
        }
        std::fs::write(&path, &original).unwrap();
        body["expected_type"] = json!("codex");
        assert_eq!(
            f.call(ROOT_KEY, operation, Some(body)).await.0,
            200,
            "{operation}"
        );
    }
}

#[tokio::test]
async fn a_disk_only_token_replacement_does_not_inherit_an_old_confirmation() {
    let f = Fixture::new().await;
    let (_, doc) = f.call(ROOT_KEY, "dashboard", None).await;
    let revision = doc["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "codex:two")
        .unwrap()["revision"]
        .clone();
    let path = f.root.join("llmux.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["accounts"][1]["access_token"] = json!("rotated-access");
    config["accounts"][1]["refresh_token"] = json!("rotated-refresh");
    let bytes = serde_json::to_vec(&config).unwrap();
    std::fs::write(&path, &bytes).unwrap();
    let (status, result) = f
        .call(
            ROOT_KEY,
            "remove-account",
            Some(json!({"name":"codex:two","expected_revision":revision,"confirm":true})),
        )
        .await;
    assert_eq!(status, 409);
    assert_eq!(result["error"]["type"], "stale");
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

#[tokio::test]
async fn a_lost_start_can_be_cancelled_without_the_reply_and_only_by_the_same_key() {
    let f = Fixture::new().await;
    let (id, key) = f.key("laptop");
    let (id2, other) = f.key("second");
    assert_eq!(f.role(&id, "account_manager").await, 200);
    assert_eq!(f.role(&id2, "account_manager").await, 200);
    let attempt = "00000000-aaaa-4bbb-8444-eeeeeeeeeeee";
    let body = json!({"provider":"claude","client_callback":true,"attempt_id":attempt});
    let cancel = json!({"attempt_id":attempt});
    assert_eq!(f.call(&key, "login/start", Some(body.clone())).await.0, 200);
    assert_eq!(
        f.call(&other, "login/cancel", Some(cancel.clone())).await.0,
        404
    );
    assert_eq!(f.call(&key, "login/start", Some(body.clone())).await.0, 409);
    assert_eq!(
        f.call(&key, "login/cancel", Some(cancel.clone())).await.1["cancelled"],
        true
    );
    let (_, next) = f
        .call(
            &key,
            "login/start",
            Some(json!({"provider":"claude","client_callback":true,
        "attempt_id":"ffff0000-aaaa-4bbb-8444-eeeeeeeeeeee"})),
        )
        .await;
    assert_eq!(f.call(&key, "login/cancel", Some(cancel)).await.0, 404);
    assert_eq!(
        f.call(&key, "login/cancel", Some(json!({"state":next["state"]})))
            .await
            .1["cancelled"],
        true
    );
}
