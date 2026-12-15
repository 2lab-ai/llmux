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
    let doc = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let res = get_dashboard(&proxy, Some(E2E_ADMIN_KEY)).await;
            let doc: Value = res.json().await.unwrap();
            if doc["model_usage"][0]["requests"] == 5 {
                break doc;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let history = std::fs::read_to_string(proxy._tmp.path().join("activity.jsonl")).unwrap();
    let persisted: Vec<Value> = history
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    for rows in [doc["activity"]["completed"].as_array().unwrap(), &persisted] {
        let mut requests: Vec<_> = rows.iter().filter(|r| r["model"] == base).collect();
        requests.sort_by_key(|r| r["id"].as_u64());
        let hints = requests
            .iter()
            .map(|r| r["context_model"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(hints, [None, Some(twin), Some(twin), None, Some(twin)]);
    }
}
