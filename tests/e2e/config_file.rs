//! `llmux.json` is shared by llmux versions: a stable daemon and a preview CLI,
//! or one after the other. A version must not delete the settings it does not
//! know when it saves its own.
use super::*;
use serde_json::{json, Value};

fn read(proxy: &Proxy) -> Value {
    let raw = std::fs::read(&proxy.config_path).expect("config file");
    serde_json::from_slice(&raw).expect("json")
}

/// What a newer version could have written, at every depth of the file.
fn add_settings_of_a_newer_version(proxy: &Proxy) {
    let mut file = read(proxy);
    file["new_section"] = json!({"on": true, "list": [1, 2]});
    file["scheduler"]["new_limit"] = json!(0.5);
    file["accounts"][1]["new_note"] = json!("b only");
    std::fs::write(&proxy.config_path, file.to_string()).expect("write config");
}

fn assert_settings_of_the_newer_version(file: &Value) {
    assert_eq!(file["new_section"], json!({"on": true, "list": [1, 2]}));
    assert_eq!(file["scheduler"]["new_limit"], 0.5);
    let accounts = file["accounts"].as_array().expect("accounts");
    let noted: Vec<_> = accounts
        .iter()
        .filter_map(|a| Some((a["name"].as_str()?, a["new_note"].as_str()?)))
        .collect();
    assert_eq!(noted, [("b", "b only")]);
}

#[tokio::test]
async fn a_setting_changed_in_the_daemon_keeps_the_settings_it_does_not_know() {
    let mock = MockUpstream::spawn().await;
    let accounts = vec![oauth_account("a", "at-a"), oauth_account("b", "at-b")];
    let proxy = Proxy::spawn(&mock.base_url(), accounts).await;
    add_settings_of_a_newer_version(&proxy);

    let client = reqwest::Client::new();
    for (path, body) in [
        ("/llmux/scheduler-mode", json!({"mode": "round-robin"})),
        (
            "/llmux/pause-account",
            json!({"account": "a", "paused": true}),
        ),
    ] {
        let reply = client
            .post(proxy.url(path))
            .header("x-api-key", E2E_ADMIN_KEY)
            .json(&body)
            .send()
            .await
            .expect("control endpoint");
        assert_eq!(reply.status(), 200, "{path}");
    }

    let file = read(&proxy);
    assert_eq!(file["scheduler"]["mode"], "round-robin", "the change is in");
    assert_eq!(file["paused_accounts"], json!(["a"]));
    assert_settings_of_the_newer_version(&file);
}

/// The daemon also saves without anybody asking: after every token refresh.
#[tokio::test]
async fn a_token_refresh_keeps_the_settings_it_does_not_know() {
    let mock = MockUpstream::spawn().await;
    let soon = epoch_ms_now() + 60_000;
    let mut config = Config {
        upstream: mock.base_url(),
        accounts: vec![
            oauth_account("a", "at-a"),
            oauth_account_expiring("b", "at-b", soon),
        ],
        ..Default::default()
    };
    config.scheduler.refresh_ahead_secs = 0;
    config.paused_accounts.insert("a".into());
    let proxy = Proxy::spawn_config(config).await;
    add_settings_of_a_newer_version(&proxy);

    let reply = post_messages(&reqwest::Client::new(), &proxy, "{}").await;
    assert_eq!(reply.status(), 200);

    let file = read(&proxy);
    assert_eq!(
        file["accounts"][1]["access_token"],
        MockUpstream::REFRESHED_ACCESS_TOKEN
    );
    assert_settings_of_the_newer_version(&file);
}
