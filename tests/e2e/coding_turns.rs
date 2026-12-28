//! A shared coding task at both HTTP boundaries. Fixtures contain no private
//! prompts or credentials. The client, not the proxy, produces the tool results.
use super::*;
use serde_json::{json, Value};

const TASK: &str = "Read both samples and compare the values.";
const RULE: &str = "Use read-only tools.";
const UPDATE: &str = "Use the current directory.";
const MODELS: [&str; 2] = ["gpt-6.3-astra", "grok-4.7"];

fn read_schema() -> Value {
    json!({"type":"object","properties":{"file_path":{"type":"string"}},
        "required":["file_path"],"additionalProperties":false})
}

fn call(index: usize) -> Value {
    json!({"id":format!("fc_{index}"),"type":"function_call","call_id":format!("call_{index}"),
        "name":"Read","arguments":json!({"file_path":format!("sample{index}.txt")}).to_string()})
}

/// Split the SSE at unfriendly byte boundaries — not at JSON field boundaries.
fn first_turn() -> ScriptedResponse {
    let reasoning =
        json!({"id":"rs_1","type":"reasoning","encrypted_content":"fixture-only","summary":[]});
    let mut events = vec![
        json!({"type":"response.created","response":{"id":"r1","output":[]}}),
        json!({"type":"response.output_item.added","output_index":0,"item":reasoning}),
        json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
    ];
    for i in [1, 2] {
        let mut start = call(i);
        start["arguments"] = json!("");
        events.push(json!({"type":"response.output_item.added","output_index":i,"item":start}));
    }
    for i in [2, 1] {
        let item = call(i);
        events.push(
            json!({"type":"response.function_call_arguments.delta","item_id":item["id"],
            "output_index":i,"delta":item["arguments"]}),
        );
        events.push(json!({"type":"response.output_item.done","output_index":i,"item":item}));
    }
    events.push(
        json!({"type":"response.completed","response":{"id":"r1","status":"completed",
        "output":[reasoning,call(1),call(2)],"usage":{"input_tokens":12001,"output_tokens":20,
        "input_tokens_details":{"cached_tokens":4000,"cache_write_tokens":3000},
        "output_tokens_details":{"reasoning_tokens":8}}}}),
    );
    let mut sse = String::new();
    for event in events {
        sse.push_str(&format!(
            "event: {}\ndata: {event}\n\n",
            event["type"].as_str().unwrap()
        ));
    }
    ScriptedResponse::sse_plain(&sse, 17)
}

fn assert_controls(wire: &Value) {
    assert_eq!(wire["instructions"], RULE);
    assert_eq!(wire["input"][0]["content"][0]["text"], TASK);
    assert_eq!(wire["input"][1]["role"], "developer");
    assert_eq!(wire["input"][1]["content"][0]["text"], UPDATE);
    assert_eq!(wire["tools"][0]["parameters"], read_schema());
    assert_eq!(wire["tool_choice"], "auto");
    assert_eq!(wire["parallel_tool_calls"], true);
    assert_eq!(wire["reasoning"]["effort"], "high");
    assert_eq!(wire["store"], false);
    assert_eq!(wire["stream"], true);
}

#[tokio::test]
async fn native_responses_keeps_operator_position_and_opaque_items() {
    let mock = MockUpstream::spawn().await;
    mock.push(first_turn());
    let proxy = Proxy::spawn_config(CompatFlavor::Codex.config(&mock)).await;
    let body = json!({"model":MODELS[0],"instructions":RULE,"store":false,"stream":false,
        "input":[{"role":"user","content":[{"type":"input_text","text":TASK}]},
            {"role":"developer","content":[{"type":"input_text","text":UPDATE}]},
            {"type":"message","role":"assistant","phase":"commentary",
            "content":[{"type":"output_text","text":"Checking."}]}],
        "tools":[{"type":"function","name":"Read","parameters":read_schema()}],
        "tool_choice":"auto","parallel_tool_calls":true,"reasoning":{"effort":"high"},
        "text":{"verbosity":"low"},"prompt_cache_key":"client-owned"});
    let reply: Value = reqwest::Client::new()
        .post(proxy.url("/v1/responses"))
        .bearer_auth(E2E_ADMIN_KEY)
        .json(&body)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let wire: Value = serde_json::from_slice(&mock.seen()[0].body).unwrap();
    assert_controls(&wire);
    for key in ["input", "text", "tools", "prompt_cache_key"] {
        assert_eq!(wire[key], body[key], "{key}");
    }
    assert_eq!(reply["output"][0]["encrypted_content"], "fixture-only");
    assert_eq!(reply["output"][1], call(1));
    assert_eq!(reply["output"][2], call(2));
    assert_eq!(reply["usage"]["input_tokens"], 12001);
    assert_eq!(reply["usage"]["output_tokens"], 20);
}

#[tokio::test]
async fn messages_replays_results_in_order_but_never_crosses_reasoning_between_providers() {
    for (index, model) in MODELS.iter().enumerate() {
        let mock = MockUpstream::spawn().await;
        mock.push(first_turn());
        for _ in 0..2 {
            mock.push(ScriptedResponse::sse_plain(COMPAT_RESPONSES_SSE, 11));
        }
        let mut config = routing_config(
            &mock,
            vec![
                CompatFlavor::Codex.account(&mock),
                CompatFlavor::Grok.account(&mock),
            ],
            "error",
        );
        config.grok.upstream = mock.base_url();
        let proxy = Proxy::spawn_config(config).await;
        let client = reqwest::Client::new();
        let mut body = json!({"model":model,"system":RULE,"stream":false,"max_tokens":2000,
            "messages":[{"role":"user","content":TASK},{"role":"system","content":UPDATE}],
            "tools":[{"name":"Read","input_schema":read_schema()}],
            "tool_choice":{"type":"auto"},"thinking":{"type":"adaptive"},"output_config":{"effort":"high"}});
        let first: Value = post_compat(&client, &proxy, &body.to_string(), None)
            .await
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(first["stop_reason"], "tool_use");
        assert_eq!(first["usage"]["input_tokens"], 5001);
        assert_eq!(first["usage"]["cache_read_input_tokens"], 4000);
        assert_eq!(first["usage"]["cache_creation_input_tokens"], 3000);
        assert_eq!(first["usage"]["output_tokens"], 20);
        let blocks = &first["content"];
        assert_eq!(blocks[0]["type"], "thinking");
        let mut results = vec![];
        for i in [1, 2] {
            let b = &blocks[i];
            assert_eq!(b["id"], call(i)["call_id"]);
            assert_eq!(b["input"]["file_path"], format!("sample{i}.txt"));
            results.push(json!({"type":"tool_result","tool_use_id":b["id"],"content":format!("VALUE_{i}"),"is_error":i==2}));
        }
        body["messages"].as_array_mut().unwrap().extend([
            json!({"role":"assistant","content":blocks}),
            json!({"role":"user","content":results}),
        ]);
        for (same, target) in [(true, *model), (false, MODELS[1 - index])] {
            body["model"] = json!(target);
            let reply = post_compat(&client, &proxy, &body.to_string(), None)
                .await
                .error_for_status()
                .unwrap();
            let omitted = header_value(&reply, "x-llmux-omitted-fields").unwrap_or_default();
            assert_eq!(omitted.split(',').any(|s| s.trim() == "thinking"), !same);
            let _: Value = reply.json().await.unwrap();
            let wire: Value = serde_json::from_slice(&mock.seen().last().unwrap().body).unwrap();
            assert_controls(&wire);
            assert_eq!(wire["model"], target);
            // Same default as the native client. Grok documents no such control.
            let verbosity = (target == MODELS[0]).then_some("low");
            assert_eq!(wire["text"]["verbosity"].as_str(), verbosity);
            assert_eq!(wire.to_string().contains("fixture-only"), same);
            if same {
                assert_eq!(wire["input"][2]["encrypted_content"], "fixture-only");
            }
            let start = if same { 3 } else { 2 };
            for i in [1, 2] {
                let previous = &wire["input"][start + i - 1];
                let output = &wire["input"][start + i + 1];
                assert_eq!(previous["arguments"], call(i)["arguments"]);
                assert_eq!(previous["call_id"], call(i)["call_id"]);
                assert_eq!(output["call_id"], previous["call_id"]);
                let text = output["output"].as_str().unwrap();
                assert!(text.ends_with(&format!("VALUE_{i}")));
                assert_eq!(text.contains("[llmux:tool-result-error]"), i == 2);
            }
        }
        assert_eq!(mock.seen().len(), 3);
        assert_eq!(mock.token_hits(), 0);
    }
}

/// A backend says only at the end of a message whether it was a comment on the way
/// or the final answer. By then the text is with Claude Code. The label it got at
/// the start is enough for the backend to have the phase back on the next turn.
#[tokio::test]
async fn a_phase_that_comes_after_the_text_is_back_on_the_next_turn() {
    const TEXT: &str = "Reading the samples.";
    let message = |more: Value| {
        let mut item = json!({"id":"msg_1","type":"message","role":"assistant","content":[]});
        item.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        item
    };
    let whole = message(json!({"phase":"commentary","status":"completed",
        "content":[{"type":"output_text","text":TEXT}]}));
    let turn: String = [
        json!({"type":"response.created","response":{"id":"r1","output":[]}}),
        json!({"type":"response.output_item.added","output_index":0,"item":message(json!({}))}),
        json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":0,
            "content_index":0,"delta":TEXT}),
        json!({"type":"response.output_item.done","output_index":0,"item":whole}),
        json!({"type":"response.completed","response":{"id":"r1","status":"completed",
            "output":[whole],"usage":{"input_tokens":9,"output_tokens":4}}}),
    ]
    .iter()
    .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
    .collect();
    for model in MODELS {
        let mock = MockUpstream::spawn().await;
        mock.push(ScriptedResponse::sse_plain(&turn, 32));
        mock.push(ScriptedResponse::sse_plain(&turn, 32));
        let accounts = vec![codex_account("cx", "at-codex"), grok_routing_account(&mock)];
        let mut config = routing_config(&mock, accounts, "error");
        config.grok.upstream = mock.base_url();
        let proxy = Proxy::spawn_config(config).await;
        let client = reqwest::Client::new();
        let mut messages = json!([{"role":"user","content":TASK}]);
        let ask = |messages: &Value| {
            let body = json!({"model":model,"stream":true,"max_tokens":64,"messages":messages,
                "tools":[{"name":"Read","input_schema":read_schema()}],
                "metadata":{"user_id":r#"{"device_id":"d","session_id":"s"}"#}});
            client
                .post(proxy.url("/v1/messages"))
                .header("x-api-key", E2E_ADMIN_KEY)
                .header("user-agent", "claude-cli/2.1.358 (external, cli)")
                .json(&body)
                .send()
        };
        let first = ask(&messages).await.unwrap().text().await.unwrap();
        let events = parse_anthropic_sse(&first);
        let (_, start) = events
            .iter()
            .find(|(kind, _)| kind == "content_block_start")
            .expect("a text block");
        let mut block = start["content_block"].clone();
        assert!(block["llmux_phase"].as_str().unwrap().starts_with("ref:"));
        block["text"] = json!(TEXT);
        messages.as_array_mut().unwrap().extend([
            json!({"role":"assistant","content":[block]}),
            json!({"role":"user","content":"Go on."}),
        ]);
        ask(&messages).await.unwrap().bytes().await.unwrap();
        let wire: Value = serde_json::from_slice(&mock.seen()[1].body).unwrap();
        let answer = &wire["input"][1];
        assert_eq!(answer["content"][0]["text"], TEXT, "{model}: {wire}");
        assert_eq!(answer["phase"], "commentary", "{model}: {wire}");
        assert!(!wire.to_string().contains("ref:"));
    }
}
