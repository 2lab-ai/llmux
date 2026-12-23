//! Responses ingress, including the actual provider wire and pre-refresh gate.
use super::*;
use serde_json::{json, Value};

const OMIT: &str = "x-llmux-omitted-fields";
const WARN: &str = "x-llmux-compatibility-warnings";

pub(super) async fn post(proxy: &Proxy, body: &Value, mode: &str) -> reqwest::Response {
    reqwest::Client::new()
        .post(proxy.url("/v1/responses"))
        .bearer_auth(E2E_ADMIN_KEY)
        .header("x-llmux-compatibility", mode)
        .json(body)
        .send()
        .await
        .unwrap()
}

async fn refused(proxy: &Proxy, body: &Value, mode: &str, issue: &str) {
    let r = post(proxy, body, mode).await;
    assert_eq!(r.status(), 400, "{issue}");
    let error: Value = r.json().await.unwrap();
    assert_eq!(error["error"]["type"], "invalid_request_error");
    assert!(
        error["error"]["message"].as_str().unwrap().contains(issue),
        "{error}"
    );
}

fn request() -> Value {
    json!({"model":"grok-4.7", "instructions":"base", "input":[
        {"role":"user","content":"first"}, {"role":"assistant","content":"answer"},
        {"role":"developer","content":"next"}, {"role":"system","content":"now"},
        {"role":"user","content":"last"}],
        "tools":[{"type":"function","name":"lookup","parameters":{"type":"object"}}],
        "parallel_tool_calls":false,
        "text":{"format":{"type":"json_schema","name":"answer","strict":true,
            "description":"Result", "schema":{"type":"object","properties":{}}}}})
}

#[tokio::test]
async fn json_object_is_native_or_reported_before_refresh() {
    let mock = MockUpstream::spawn().await;
    let mut body =
        json!({"model":"grok-4.7","input":"Return JSON","text":{"format":{"type":"json_object"}}});
    let expiring = Proxy::spawn_config(CompatFlavor::Grok.config_expiring(&mock)).await;
    refused(&expiring, &body, "strict", "cannot preserve: text.format").await;
    let mut bad = body.clone();
    bad["text"]["format"]["type"] = json!("unknown");
    refused(&expiring, &bad, "compat", "text.format").await;
    assert_eq!(mock.token_hits(), 0);
    assert!(mock.seen().is_empty());

    let proxy = Proxy::spawn_config(CompatFlavor::Grok.config(&mock)).await;
    for stream in [false, true] {
        body["stream"] = json!(stream);
        mock.push(ScriptedResponse::sse_plain(COMPAT_RESPONSES_SSE, 97));
        let r = reqwest::Client::new()
            .post(proxy.url("/v1/responses"))
            .bearer_auth(E2E_ADMIN_KEY)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(r.headers()[OMIT], "text.format");
        assert_eq!(r.headers()[WARN], "text.format");
        let wire: Value = serde_json::from_slice(&mock.seen().last().unwrap().body).unwrap();
        assert!(wire.pointer("/text/format").is_none());
    }
    body["model"] = json!("sol");
    let native = Proxy::spawn_config(CompatFlavor::Codex.config(&mock)).await;
    mock.push(ScriptedResponse::sse_plain(COMPAT_RESPONSES_SSE, 97));
    let r = post(&native, &body, "strict").await;
    assert_eq!(r.status(), 200);
    assert!(!r.headers().contains_key(WARN));
    assert_eq!(r.text().await.unwrap(), COMPAT_RESPONSES_SSE);
    let wire: Value = serde_json::from_slice(&mock.seen().last().unwrap().body).unwrap();
    assert_eq!(wire["text"], body["text"]);
}

#[cfg(unix)]
#[tokio::test]
async fn sdk_reports_json_object_even_with_a_cap_but_text_is_lossless() {
    let _lock = ENV_LOCK.lock().await;
    let fixture = SdkProcessFixture::new();
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "at-sdk")]).await;
    let mut body = json!({"model":"opus","input":"Return JSON","max_output_tokens":32,
        "text":{"format":{"type":"json_object"}}});
    refused(&proxy, &body, "strict", "cannot preserve: text.format").await;
    let r = post(&proxy, &body, "compat").await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()[OMIT], "text.format");
    assert_eq!(r.headers()[WARN], "text.format");
    body["text"]["format"]["type"] = json!("text");
    let r = post(&proxy, &body, "strict").await;
    assert_eq!(r.status(), 200);
    assert!(!r.headers().contains_key(WARN));
    assert!(!r.headers().contains_key(OMIT));
    assert_eq!(fixture.calls(), "healthy\nhealthy\n");
}

#[tokio::test]
async fn grok_keeps_controls_and_operator_positions_even_with_default_choice() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(CompatFlavor::Grok.config(&mock)).await;
    for choice in [json!("auto"), json!({"type":"function","name":"lookup"})] {
        mock.push(ScriptedResponse::sse_plain(COMPAT_RESPONSES_SSE, 13));
        let mut body = request();
        body["tools"][0]["strict"] = json!(true);
        if choice != "auto" {
            body["tool_choice"] = choice.clone();
            body["text"]["format"]["strict"] = json!(false);
        }
        let r = post(&proxy, &body, "strict").await;
        assert_eq!(r.status(), 200);
        assert!(!r.headers().contains_key(WARN));
        let wire: Value = serde_json::from_slice(&mock.seen().last().unwrap().body).unwrap();
        assert_eq!(wire["tools"][0]["strict"], true);
        assert_eq!(wire["parallel_tool_calls"], false);
        assert_eq!(wire["tool_choice"], choice);
        assert_eq!(wire["text"], body["text"]);
        assert_eq!(wire["instructions"], "base");
        assert_eq!(wire["input"][2]["role"], "developer");
        assert_eq!(wire["input"][2]["content"][0]["text"], "next");
        assert_eq!(wire["input"][3]["role"], "developer");
        assert_eq!(wire["input"][3]["content"][0]["text"], "now");
        assert_eq!(wire["input"][4]["content"][0]["text"], "last");
    }
}

#[tokio::test]
async fn grok_named_choice_uses_the_declared_namespace_and_reports_unknown_phases() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(CompatFlavor::Grok.config(&mock)).await;
    let mut body = request();
    body["tools"] = json!([{"type":"namespace", "name":"files", "tools":body["tools"]}]);
    body["tool_choice"] = json!({"type":"function", "namespace":"files", "name":"lookup"});
    body["input"][1]["phase"] = json!("unknown");
    refused(&proxy, &body, "strict", "input.phase").await;
    assert!(mock.seen().is_empty());
    mock.push(ScriptedResponse::sse_plain(COMPAT_RESPONSES_SSE, 17));
    let r = post(&proxy, &body, "compat").await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()[OMIT], "input.phase");
    let wire: Value = serde_json::from_slice(&mock.seen()[0].body).unwrap();
    assert_eq!(wire["tools"][0]["name"], "files__lookup");
    assert_eq!(wire["tool_choice"]["name"], wire["tools"][0]["name"]);
    assert!(wire["input"][1].get("phase").is_none());
}

#[tokio::test]
async fn grok_assistant_phase_round_trips_without_exposing_the_messages_extension() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(CompatFlavor::Grok.config(&mock)).await;
    let mut body = request();
    body["input"][1]["phase"] = json!("commentary");
    let sse = COMPAT_RESPONSES_SSE.replace(
        r#""role":"assistant""#,
        r#""role":"assistant","phase":"final_answer""#,
    );
    mock.push(ScriptedResponse::sse_plain(&sse, 11));
    let r = post(&proxy, &body, "strict").await;
    assert_eq!(r.status(), 200);
    let response: Value = r.json().await.unwrap();
    let wire: Value = serde_json::from_slice(&mock.seen()[0].body).unwrap();
    assert_eq!(wire["input"][1]["phase"], "commentary");
    assert_eq!(response["output"][0]["phase"], "final_answer");
    assert!(!wire.to_string().contains("llmux_phase"));
    assert!(!response.to_string().contains("llmux_phase"));
}

#[tokio::test]
async fn grok_stream_preserves_a_terminal_only_phase_without_holding_the_first_delta() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(CompatFlavor::Grok.config(&mock)).await;
    let mut body = request();
    body["stream"] = json!(true);
    let text = json!({"type":"output_text","text":"hello"});
    let item =
        json!({"type":"message","role":"assistant","id":"m","content":[text],"phase":"commentary"});
    let frames = [
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"m","type":"message","role":"assistant"}}),
        json!({"type":"response.output_text.delta","item_id":"m","delta":"hel"}),
        json!({"type":"response.content_part.done","item_id":"m","part":text}),
        json!({"type":"response.output_item.done","item":{"id":"m","type":"message"}}),
        json!({"type":"response.completed","response":{"status":"completed","output":[item]}}),
    ];
    let sse = sse_frames(&frames);
    mock.push(ScriptedResponse::sse_plain(&sse, 13));
    let res = post(&proxy, &body, "strict").await;
    assert_eq!(res.status(), 200);
    let data = res.text().await.unwrap();
    assert!(!data.contains("llmux_phase"));
    let events = parse_anthropic_sse(&data);
    let deltas: Vec<_> = events
        .iter()
        .filter(|(ty, _)| ty == "response.output_text.delta")
        .map(|(_, v)| v["delta"].as_str().unwrap())
        .collect();
    assert_eq!(deltas, ["hel", "lo"]);
    let item = &events
        .iter()
        .find(|(ty, _)| ty == "response.output_item.done")
        .unwrap()
        .1["item"];
    assert_eq!(item["phase"], "commentary");
    assert_eq!(item["content"][0]["text"], "hello");
    assert_eq!(item, &events.last().unwrap().1["response"]["output"][0]);
}

fn sse_frames(events: &[Value]) -> String {
    events.iter().map(|v| format!("data: {v}\n\n")).collect()
}

// Withhold the next upstream frame until the client sees each expected event.
async fn paused_upstream(
    mut config: Config,
) -> (
    Proxy,
    tokio::sync::mpsc::Sender<Result<String, std::io::Error>>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}", listener.local_addr().unwrap());
    config.grok.upstream = addr.clone();
    config.openrouter.upstream = addr;
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<String, std::io::Error>>(4);
    let rx = std::sync::Arc::new(std::sync::Mutex::new(Some(rx)));
    let app = axum::Router::new().fallback(move || async move {
        let stream =
            tokio_stream::wrappers::ReceiverStream::new(rx.lock().unwrap().take().unwrap());
        (
            [("content-type", "text/event-stream")],
            axum::body::Body::from_stream(stream),
        )
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (Proxy::spawn_config(config).await, tx)
}

async fn live_post(proxy: &Proxy, body: &Value) -> reqwest::Response {
    tokio::time::timeout(Duration::from_secs(5), post(proxy, body, "strict"))
        .await
        .expect("stalled waiting for response headers")
}

async fn read_until(r: &mut reqwest::Response, data: &mut Vec<u8>, marker: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !data.ends_with(b"\n\n") || !String::from_utf8_lossy(data).contains(marker) {
            data.extend_from_slice(&r.chunk().await.unwrap().expect("live stream"));
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "stalled waiting for {marker}: {}",
            String::from_utf8_lossy(data)
        )
    });
}

#[tokio::test]
async fn live_messages_streams_arguments_before_stop_but_never_completes_a_cut_call() {
    let mock = MockUpstream::spawn().await;
    for end in ["ok", "open", "malformed", "failure"] {
        let (proxy, tx) = paused_upstream(openrouter_config(
            &mock,
            vec![openrouter_account("or", "or-test")],
        ))
        .await;
        let body = json!({"model":"or-nemotron-3-ultra", "input":"read", "stream":true,
            "tools":[{"type":"namespace","name":"files","tools":[{"type":"function","name":"read","parameters":{"type":"object"}}]}]});
        let part = |bytes: &str| json!({"type":"content_block_delta","index":8,"delta":{"type":"input_json_delta","partial_json":bytes}});
        tx.send(Ok(sse_frames(&[
            json!({"type":"message_start","message":{"usage":{"input_tokens":9}}}),
            json!({"type":"content_block_start","index":8,"content_block":{"type":"tool_use","id":"a","name":"files__read","input":{}}}),
            part(r#"{"path":"#),
        ]))).await.unwrap();
        let mut response = live_post(&proxy, &body).await;
        assert_eq!(response.status(), 200);
        let mut data = Vec::new();
        read_until(
            &mut response,
            &mut data,
            "response.function_call_arguments.delta",
        )
        .await;
        let suffix = if matches!(end, "malformed" | "failure") {
            r#""sample""#
        } else {
            r#""sample"}"#
        };
        tx.send(Ok(sse_frames(&[part(suffix)]))).await.unwrap();
        read_until(&mut response, &mut data, "sample").await;
        let events = parse_anthropic_sse(std::str::from_utf8(&data).unwrap());
        let kinds: Vec<_> = events.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            kinds,
            [
                "response.created",
                "response.output_item.added",
                "response.function_call_arguments.delta",
                "response.function_call_arguments.delta"
            ]
        );
        let added = &events[1].1["item"];
        assert_eq!(added["status"], "in_progress");
        assert_eq!(added["name"], "read");
        assert_eq!(added["namespace"], "files");
        assert_eq!(added["call_id"], "a");
        assert_eq!(added["arguments"], "");
        assert_eq!(events[2].1["delta"], r#"{"path":"#);
        assert_eq!(events[3].1["delta"], suffix);
        if end != "open" {
            tx.send(Ok(sse_frames(&[
                json!({"type":"content_block_stop","index":8}),
            ])))
            .await
            .unwrap();
        }
        if end == "ok" {
            read_until(&mut response, &mut data, "response.output_item.done").await;
        }
        tx.send(Ok(sse_frames(&[
            json!({"type":"content_block_start","index":3,"content_block":{"type":"tool_use","id":"b","name":"files__read"}}),
            json!({"type":"content_block_delta","index":3,"delta":{"type":"input_json_delta","partial_json":"{}"}}),
            json!({"type":"content_block_stop","index":3}),
            json!({"type":"message_delta","delta":{"stop_reason":if end=="ok" {"tool_use"}else{"max_tokens"}},"usage":{"output_tokens":7}}),
            if end=="failure" {json!({"type":"error","error":{"message":"closed"}})} else {json!({"type":"message_stop"})},
        ]))).await.unwrap();
        drop(tx);
        data.extend_from_slice(&response.bytes().await.unwrap());
        let events = parse_anthropic_sse(std::str::from_utf8(&data).unwrap());
        let response = &events.last().unwrap().1["response"];
        let items = response["output"].as_array().unwrap();
        assert_eq!(response["usage"]["total_tokens"], 16);
        assert_eq!(
            response["status"],
            match end {
                "ok" => "completed",
                "failure" => "failed",
                _ => "incomplete",
            }
        );
        assert_eq!(items[0]["id"], added["id"]);
        let mut completed = Vec::new();
        let mut args = Vec::new();
        for (n, (ty, e)) in events.iter().enumerate() {
            assert_eq!(e["sequence_number"], n);
            if let Some(ix) = e["output_index"].as_u64() {
                let item = &items[ix as usize];
                assert_eq!(e.get("item_id").unwrap_or(&e["item"]["id"]), &item["id"]);
                if ty == "response.output_item.done" {
                    assert_eq!(&e["item"], item);
                    completed.push(item["call_id"].as_str().unwrap());
                }
                if ty == "response.function_call_arguments.done" {
                    assert_eq!(e["arguments"], item["arguments"]);
                    args.push(item["call_id"].as_str().unwrap());
                }
            }
        }
        let expected: &[&str] = match end {
            "ok" => &["a", "b"],
            "failure" => &[],
            _ => &["b"],
        };
        assert_eq!(completed, expected);
        assert_eq!(args, expected);
        assert_eq!(items.len(), if end == "failure" { 1 } else { 2 });
        if end == "ok" {
            assert_eq!(items[0]["arguments"], r#"{"path":"sample"}"#);
        } else {
            assert_eq!(items[0]["status"], "incomplete");
            assert!(
                serde_json::from_str::<Value>(items[0]["arguments"].as_str().unwrap()).is_err()
            );
        }
    }
}

// Return-adapter test: a JSON-valid event can still be a damaged tool delta.
async fn check_messages_call(responses: bool, stream: bool, case: &str) {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(openrouter_config(
        &mock,
        vec![openrouter_account("or", "or-test")],
    ))
    .await;
    let snapshot = json!({"note":"한글"});
    let mut block = json!({"type":"tool_use","name":"inspect","id":"a","input":{}});
    let part = |v: Value| json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":v}});
    let mut middle = vec![];
    let expected = match case {
        "empty" => Some(json!({})),
        "snapshot" | "matching" | "conflict" => {
            block["input"] = snapshot.clone();
            if case != "snapshot" {
                middle.push(part(json!(if case == "matching" {
                    snapshot.to_string()
                } else {
                    "{}".into()
                })));
            }
            (case != "conflict").then_some(snapshot)
        }
        "missing" => {
            block.as_object_mut().unwrap().remove("input");
            None
        }
        "non-string" => {
            middle.extend([part(json!("{")), part(json!(42)), part(json!("}"))]);
            None
        }
        "misplaced" | "missing-index" | "mismatched-type" => {
            let mut broken = part(json!("{}"));
            match case {
                "misplaced" => broken["index"] = json!(1),
                "missing-index" => broken["index"] = Value::Null,
                _ => broken["delta"]["type"] = json!("text_delta"),
            }
            middle.push(broken);
            None
        }
        "repeated" | "same-id" => {
            let other = u8::from(case == "same-id");
            middle.push(json!({"type":"content_block_start","index":other,"content_block":block}));
            None
        }
        "wrong-protocol" => {
            middle.push(json!({"candidates":[{"content":{"parts":[{"functionCall":{"id":"foreign","name":"inspect","args":{}}}]},"finishReason":"STOP"}]}));
            None
        }
        "null-input" => {
            block["input"] = Value::Null;
            middle.push(part(json!("{}")));
            None
        }
        "empty-fragment" => {
            middle.push(part(json!("")));
            Some(json!({}))
        }
        "wrong-stop" | "missing-stop" => {
            middle.push(part(json!("{}")));
            None
        }
        "missing-name" => {
            block["name"] = Value::Null;
            middle.push(part(json!("{}")));
            None
        }
        _ => unreachable!(),
    };
    let mut turn = vec![
        json!({"type":"message_start","message":{"usage":{"input_tokens":7}}}),
        json!({"type":"content_block_start","index":0,"content_block":block}),
    ];
    turn.extend(middle);
    if case != "missing-stop" {
        turn.push(json!({"type":"content_block_stop","index":u8::from(case == "wrong-stop")}));
    }
    turn.extend([
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}),
        json!({"type":"message_stop"}),
    ]);
    let mut upstream = ScriptedResponse::sse_plain(&sse_frames(&turn), 17);
    if case == "matching" {
        // Only the leased route can select the protocol, not an upstream header.
        if let ScriptedResponse::Sse { extra_headers, .. } = &mut upstream {
            extra_headers.push(("x-llmux-native-responses".into(), "1".into()));
        }
    }
    mock.push(upstream);
    let model = "or-nemotron-3-ultra";
    let reply = if responses {
        post(&proxy, &json!({"model":model,"input":"test","stream":stream,"tools":[{"type":"function","name":"inspect","parameters":{"type":"object"}}]}), "strict").await
    } else {
        let method = if stream {
            "streamGenerateContent"
        } else {
            "generateContent"
        };
        post_agy(&proxy,model,method,&json!({"contents":[agy_user("test")],"tools":[{"functionDeclarations":[{"name":"inspect","parameters":{"type":"object"}}]}]})).await
    };
    let desc = format!("{case}, responses={responses}, stream={stream}");
    let status = reply.status();
    let body = reply.text().await.unwrap();
    assert_eq!(mock.seen().len(), 1, "{desc}: {body}");
    let events: Vec<Value> = if stream {
        body.lines()
            .filter_map(|s| s.strip_prefix("data: "))
            .map(|s| serde_json::from_str(s).unwrap())
            .collect()
    } else {
        vec![serde_json::from_str(&body).unwrap()]
    };
    let last = events.last().unwrap();
    let public = if responses && stream {
        &last["response"]
    } else {
        last
    };
    let row = accounting_row(&proxy).await;
    let failed = expected.is_none();
    if let Some(args) = expected {
        assert_eq!(status, 200, "{desc}: {body}");
        if responses {
            let item = &public["output"][0];
            assert_eq!(item["call_id"], "a", "{desc}: {body}");
            assert_eq!(
                serde_json::from_str::<Value>(item["arguments"].as_str().unwrap()).unwrap(),
                args,
                "{desc}"
            );
            if stream {
                let combined: String = events
                    .iter()
                    .filter(|e| e["type"] == "response.function_call_arguments.delta")
                    .map(|e| e["delta"].as_str().unwrap())
                    .collect();
                assert_eq!(combined, item["arguments"], "{desc}");
                assert_eq!(
                    events
                        .iter()
                        .filter(|e| e["type"] == "response.function_call_arguments.done")
                        .count(),
                    1
                );
            }
        } else {
            let calls: Vec<_> = genai_parts(&events)
                .into_iter()
                .filter_map(|mut p| p.get_mut("functionCall").map(Value::take))
                .collect();
            assert_eq!(
                calls,
                [json!({"name":"inspect","id":"a","args":args})],
                "{desc}"
            );
        }
    } else {
        assert!(
            public["error"].is_object()
                && !body.contains("arguments.done")
                && !body.contains("functionCall")
                && !body.contains("output_item.done"),
            "{desc}: {body}"
        );
        assert_eq!(status.is_success(), stream, "{desc}");
    }
    assert_eq!(row["tokens"]["input"], 7, "{desc}: {row}");
    assert_eq!(row["tokens"]["output"], 5, "{desc}: {row}");
    assert_eq!(
        row["aborted"].as_bool().unwrap_or(false),
        failed,
        "{desc}: {row}"
    );
}

#[tokio::test]
async fn messages_calls_cannot_switch_to_native_frames_on_a_leased_messages_route() {
    for responses in [false, true] {
        for stream in [false, true] {
            check_messages_call(responses, stream, "wrong-protocol").await;
        }
    }
}

#[tokio::test]
async fn messages_calls_preserve_confirmed_snapshots() {
    for case in ["snapshot", "empty", "empty-fragment", "matching"] {
        for responses in [false, true] {
            for stream in [false, true] {
                check_messages_call(responses, stream, case).await;
            }
        }
    }
}

#[tokio::test]
async fn messages_calls_refuse_damaged_arguments_and_keep_usage() {
    for case in [
        "non-string",
        "conflict",
        "missing",
        "misplaced",
        "missing-index",
        "mismatched-type",
        "repeated",
        "same-id",
        "null-input",
        "missing-stop",
        "wrong-stop",
        "missing-name",
    ] {
        for responses in [true, false] {
            for stream in [true, false] {
                check_messages_call(responses, stream, case).await;
            }
        }
    }
}

#[tokio::test]
async fn grok_rejects_an_operator_only_transcript_before_refresh() {
    let mock = MockUpstream::spawn().await;
    let p = Proxy::spawn_config(CompatFlavor::Grok.config_expiring(&mock)).await;
    for role in ["developer", "system"] {
        let body = json!({"model":"grok-4.7","input":[{"role":role,"content":"rule"}]});
        refused(
            &p,
            &body,
            "compat",
            "input must contain a user conversation",
        )
        .await;
    }
    assert!(mock.seen().is_empty());
    assert_eq!(mock.token_hits(), 0);
}

#[tokio::test]
async fn messages_none_is_not_a_parallel_tool_choice() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(openrouter_config(
        &mock,
        vec![openrouter_account("or", "or-test")],
    ))
    .await;
    let body = json!({"model":"or-nemotron-3-ultra","input":"hi","tool_choice":"none","parallel_tool_calls":false,"tools":request()["tools"]});
    mock.push(ScriptedResponse::sse_plain(SSE_BODY, 13));
    let response = post(&proxy, &body, "strict").await;
    assert_eq!(response.status(), 200);
    let wire: Value = serde_json::from_slice(&mock.seen()[0].body).unwrap();
    assert_eq!(wire["tool_choice"], json!({"type":"none"}));
}

#[tokio::test]
async fn grok_streams_past_unphased_items_before_the_terminal_snapshot() {
    let mock = MockUpstream::spawn().await;
    let (proxy, tx) = paused_upstream(CompatFlavor::Grok.config(&mock)).await;
    let mut body = request();
    body["stream"] = json!(true);
    let mut first = json!({"id":"a","type":"message","role":"assistant","content":[{"type":"output_text","text":"first"}]});
    let mut second = json!({"id":"b","type":"message","role":"assistant","content":[{"type":"output_text","text":"second"}]});
    let tool = json!({"id":"f","type":"function_call","call_id":"call","name":"lookup","arguments":"{}","status":"completed"});
    tx.send(Ok(sse_frames(&[
        json!({"type":"response.output_item.done","output_index":0,"item":first}),
        json!({"type":"response.output_item.added","output_index":1,"item":{"id":"b","type":"message"}}),
        json!({"type":"response.output_text.delta","item_id":"b","delta":"sec"}),
    ]))).await.unwrap();
    let mut response = live_post(&proxy, &body).await;
    assert_eq!(response.status(), 200);
    let mut data = Vec::new();
    read_until(&mut response, &mut data, r#""delta":"sec""#).await;
    tx.send(Ok(sse_frames(&[
        json!({"type":"response.output_item.done","output_index":1,"item":second}),
        json!({"type":"response.output_item.done","output_index":2,"item":tool}),
    ])))
    .await
    .unwrap();
    read_until(
        &mut response,
        &mut data,
        "response.function_call_arguments.done",
    )
    .await;
    assert!(String::from_utf8_lossy(&data).contains(r#""delta":"ond""#));
    first["phase"] = json!("commentary");
    second["phase"] = json!("final_answer");
    tx.send(Ok(sse_frames(&[
        json!({"type":"response.completed","response":{"status":"completed",
        "output":[first,second,tool],"usage":{"input_tokens":19,"output_tokens":7}}}),
    ])))
    .await
    .unwrap();
    drop(tx);
    data.extend_from_slice(&response.bytes().await.unwrap());
    let data = String::from_utf8(data).unwrap();
    assert!(!data.contains("llmux_phase"));
    let events = parse_anthropic_sse(&data);
    let (kind, last) = events.last().unwrap();
    assert_eq!(kind, "response.completed");
    assert_eq!(last["response"]["usage"]["total_tokens"], 26);
    let output = last["response"]["output"].as_array().unwrap();
    let done: Vec<_> = events
        .iter()
        .filter(|(k, _)| k == "response.output_item.done")
        .map(|(_, v)| v["item"].clone())
        .collect();
    assert_eq!(&done, output);
    assert_eq!(done.len(), 3);
    assert_eq!(done[0]["phase"], "commentary");
    assert_eq!(done[1]["phase"], "final_answer");
    assert_eq!(done[1]["content"][0]["text"], "second");
    assert_eq!(done[2]["call_id"], "call");
    for (n, (_, event)) in events.iter().enumerate() {
        assert_eq!(event["sequence_number"], n);
        if let Some(i) = event["output_index"].as_u64() {
            assert_eq!(
                event.get("item_id").unwrap_or(&event["item"]["id"]),
                &output[i as usize]["id"]
            );
        }
    }
}

#[tokio::test]
async fn grok_checks_the_actual_effort_before_refresh() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(CompatFlavor::Grok.config_expiring(&mock)).await;
    let mut body = json!({"model":"grok-4.7","input":"hi","reasoning":{"effort":"none"}});
    refused(&proxy, &body, "strict", "reasoning.effort").await;
    assert_eq!(mock.token_hits(), 0);
    assert!(mock.seen().is_empty());
    for (model, effort, pinned, wanted) in [
        ("grok-4.7", "none", None, "low"),
        ("grok-4.5", "xhigh", None, "high"),
        ("grok-4.7", "high", Some("medium"), "medium"),
        ("grok-4.7", "xhigh", None, "xhigh"),
    ] {
        let mut cfg = CompatFlavor::Grok.config(&mock);
        cfg.grok.reasoning_effort = pinned.map(str::to_owned);
        let p = Proxy::spawn_config(cfg).await;
        body["model"] = json!(model);
        body["reasoning"]["effort"] = json!(effort);
        mock.push(ScriptedResponse::sse_plain(COMPAT_RESPONSES_SSE, 17));
        let r = post(
            &p,
            &body,
            if wanted == effort { "strict" } else { "compat" },
        )
        .await;
        assert_eq!(r.status(), 200);
        assert_eq!(
            r.headers().get(WARN).map(|s| s.to_str().unwrap()),
            (wanted != effort).then_some("reasoning.effort")
        );
        let wire: Value = serde_json::from_slice(&mock.seen().last().unwrap().body).unwrap();
        assert_eq!(wire["reasoning"]["effort"], wanted);
    }
}

#[tokio::test]
async fn grok_dispatch_uses_the_effort_checked_before_refresh() {
    let mock = MockUpstream::spawn().await;
    let mut config = CompatFlavor::Grok.config_expiring(&mock);
    config.grok.reasoning_effort = Some("high".into());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let AccountCredential::Grok { token_endpoint, .. } = &mut config.accounts[0].credential else {
        panic!("expected a Grok fixture");
    };
    *token_endpoint = format!("http://{}/token", listener.local_addr().unwrap());
    let paused = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let gates = (paused.clone(), release.clone());
    let app = axum::Router::new().fallback(move || {
        let (paused, release) = gates.clone();
        async move {
            paused.notify_one();
            release.notified().await;
            axum::Json(json!({"access_token":"fixture-refreshed","expires_in":3600}))
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let proxy = Proxy::spawn_config(config).await;
    let body = json!({"model":"grok-4.7","input":"hi","reasoning":{"effort":"high"}});
    mock.push(ScriptedResponse::sse_plain(COMPAT_RESPONSES_SSE, 17));
    let change_pin = async {
        paused.notified().await;
        assert!(mock.seen().is_empty());
        let r = reqwest::Client::new()
            .post(proxy.url("/llmux/grok"))
            .header("x-api-key", E2E_ADMIN_KEY)
            .json(&json!({"reasoning_effort":"medium"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        release.notify_one();
    };
    let r = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(post(&proxy, &body, "strict"), change_pin).0
    })
    .await
    .expect("refresh or dispatch stalled");
    assert_eq!(r.status(), 200);
    assert!(!r.headers().contains_key(WARN));
    let wire: Value = serde_json::from_slice(&mock.seen()[0].body).unwrap();
    assert_eq!(wire["reasoning"]["effort"], "high");
    // The next request sees the changed pin, so a successful config POST alone isn't enough.
    refused(&proxy, &body, "strict", "reasoning.effort").await;
    assert_eq!(mock.seen().len(), 1);
}

#[tokio::test]
async fn grok_confirmed_no_argument_call_survives_both_conversions() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(CompatFlavor::Grok.config(&mock)).await;
    let item = json!({"id":"f","type":"function_call","name":"lookup","call_id":"c","arguments":"","status":"completed"});
    let sse = format!(
        "data: {}\n\n",
        json!({"type":"response.completed","response":{"status":"completed","output":[item]}})
    );
    mock.push(ScriptedResponse::sse_plain(&sse, 17));
    let r = post(&proxy, &request(), "compat").await;
    assert_eq!(r.status(), 200);
    let response: Value = r.json().await.unwrap();
    assert_eq!(response["output"][0]["arguments"], "{}");
    assert_eq!(response["output"][0]["call_id"], "c");
}

#[tokio::test]
async fn grok_capped_tool_keeps_partial_text_and_usage_without_a_runnable_call() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(CompatFlavor::Grok.config(&mock)).await;
    let sse = sse_frames(&[
        json!({"type":"response.created","response":{"id":"r"}}),
        json!({"type":"response.output_text.delta","item_id":"m","delta":"partial"}),
        json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","id":"f","name":"lookup","call_id":"c","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","item_id":"f","delta":r#"{"x":1}"#}),
        json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"usage":{"input_tokens":100,"output_tokens":20}}}),
    ]);
    for stream in [false, true] {
        let mut body = request();
        body["stream"] = json!(stream);
        mock.push(ScriptedResponse::sse_plain(&sse, 17));
        let r = post(&proxy, &body, "compat").await;
        assert_eq!(r.status(), 200);
        let response: Value = if stream {
            let events = parse_anthropic_sse(&r.text().await.unwrap());
            assert!(events.iter().all(|(kind, v)| kind != "response.failed"
                && kind != "response.function_call_arguments.done"
                && !(kind == "response.output_item.done" && v["item"]["type"] == "function_call")));
            let (kind, last) = events.last().unwrap();
            assert_eq!(kind, "response.incomplete");
            last["response"].clone()
        } else {
            r.json().await.unwrap()
        };
        assert_eq!(response["status"], "incomplete");
        assert_eq!(response["usage"]["total_tokens"], 120);
        assert_eq!(response["output"].as_array().unwrap().len(), 1);
        assert_eq!(response["output"][0]["content"][0]["text"], "partial");
    }
}

#[tokio::test]
async fn grok_reports_real_losses_and_rejects_before_refresh() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(CompatFlavor::Grok.config_expiring(&mock)).await;
    let mut body = request();
    body["input"][1] = json!({"type":"reasoning","encrypted_content":"foreign"});
    body["input"][2] = json!({"type":"additional_tools","tools":[{"type":"web_search_preview"}]});
    body["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"web_search"}));
    body["text"]["verbosity"] = json!("low");
    body["service_tier"] = json!("priority");
    body["reasoning"] = json!({"effort":"disabled"});
    let omissions = "reasoning_history,service_tier,text.verbosity,tools.web_search";
    let warnings = format!("reasoning.effort,{omissions}");
    refused(&proxy, &body, "strict", &warnings).await;
    let mut transcript_only = body.clone();
    transcript_only["tools"].as_array_mut().unwrap().pop();
    refused(&proxy, &transcript_only, "strict", &warnings).await;
    for (field, value) in [("strict", json!("true")), ("name", json!(""))] {
        let mut bad = request();
        bad["text"]["format"][field] = value;
        refused(&proxy, &bad, "compat", "text.format").await;
    }
    assert!(mock.seen().is_empty());
    assert_eq!(mock.token_hits(), 0);
    mock.push(ScriptedResponse::sse_plain(COMPAT_RESPONSES_SSE, 17));
    let proxy = Proxy::spawn_config(CompatFlavor::Grok.config(&mock)).await;
    body["stream"] = json!(true);
    let r = post(&proxy, &body, "compat").await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()[OMIT], omissions);
    assert_eq!(r.headers()[WARN], warnings);
    let wire: Value = serde_json::from_slice(&mock.seen()[0].body).unwrap();
    assert_eq!(wire["text"]["format"], body["text"]["format"]);
    assert!(wire["text"].get("verbosity").is_none());
    assert!(!wire.to_string().contains("foreign"));
    assert_eq!(wire["tools"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn gemini_merges_adapter_losses_before_refresh_and_project_lookup() {
    let mock = MockUpstream::spawn().await;
    let mut cfg = gemini_config_with(&mock, gemini_account("", 0));
    cfg.scheduler.refresh_ahead_secs = 0;
    let proxy = Proxy::spawn_config(cfg).await;
    let mut body = request();
    body["model"] = json!("gemini");
    body["input"] = json!("hi");
    body["max_output_tokens"] = json!(20);
    body["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"web_search"}));
    let losses = "max_output_tokens,parallel_tool_calls,text.format,tools.web_search";
    refused(&proxy, &body, "strict", losses).await;
    assert_eq!(mock.token_hits(), 0);
    assert!(gemini_requests(&mock).is_empty());
    let proxy = Proxy::spawn_config(gemini_only_config(&mock)).await;
    // Queue inference only after startup's quota probe.
    mock.push(ScriptedResponse::sse_plain(&gemini_text_turn("ok"), 11));
    let r = post(&proxy, &body, "compat").await;
    assert_eq!(
        r.status(),
        200,
        "{:?}",
        mock.seen().iter().map(|r| &r.path).collect::<Vec<_>>()
    );
    assert_eq!(r.headers()[OMIT], losses);
    assert_eq!(r.headers()[WARN], losses);
}

#[tokio::test]
async fn openrouter_to_grok_retry_rebuilds_body_and_report_for_the_lease() {
    let mock = MockUpstream::spawn().await;
    let mut cfg = CompatFlavor::Grok.config(&mock);
    cfg.openrouter.upstream = mock.base_url();
    cfg.accounts.push(openrouter_account("a", "or-test"));
    let proxy = Proxy::spawn_config(cfg).await;
    let mut body = request();
    body["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"web_search"}));
    mock.push(ScriptedResponse::sse_plain(SSE_BODY, 13));
    let r = post(&proxy, &body, "compat").await;
    assert_eq!(r.status(), 200);
    assert_eq!(mock.seen()[0].path, "/v1/messages");
    let sent: Value = serde_json::from_slice(&mock.seen()[0].body).unwrap();
    assert!(!sent.to_string().contains("_llmux_"));
    assert_eq!(r.headers()[OMIT], "text.format,tools.web_search");
    assert_eq!(
        r.headers()[WARN],
        "operator_position,text.format,tools.web_search"
    );
    mock.push(ScriptedResponse::RateLimited {
        retry_after: Some(180),
    });
    mock.push(ScriptedResponse::sse_plain(COMPAT_RESPONSES_SSE, 9));
    let r = post(&proxy, &body, "compat").await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()[WARN], "tools.web_search");
    let retried: Value = serde_json::from_slice(&mock.seen()[2].body).unwrap();
    assert_eq!(retried["text"], body["text"]);
    assert_eq!(retried["instructions"], "base");

    // The first attempt still loses the schema and operator position. The retry loses nothing.
    let mut cfg = CompatFlavor::Grok.config(&mock);
    cfg.openrouter.upstream = mock.base_url();
    cfg.accounts.push(openrouter_account("a", "or-test"));
    let proxy = Proxy::spawn_config(cfg).await;
    mock.push(ScriptedResponse::RateLimited {
        retry_after: Some(180),
    });
    mock.push(ScriptedResponse::sse_plain(COMPAT_RESPONSES_SSE, 9));
    let response = post(&proxy, &request(), "compat").await;
    assert_eq!(response.status(), 200);
    assert!(!response.headers().contains_key(OMIT));
    assert!(!response.headers().contains_key(WARN));
    assert_eq!(mock.seen()[3].path, "/v1/messages");
    let retried: Value = serde_json::from_slice(&mock.seen()[4].body).unwrap();
    assert_eq!(retried["text"], request()["text"]);
}

#[cfg(unix)]
#[tokio::test]
async fn sdk_still_refuses_unsupported_controls_and_owns_search_and_schema() {
    let _lock = ENV_LOCK.lock().await;
    let fixture = SdkProcessFixture::new();
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "at-sdk")]).await;
    let mut body = request();
    body["model"] = json!("opus");
    refused(&proxy, &body, "compat", "parallel_tool_calls").await;
    body["parallel_tool_calls"] = json!(true);
    body["tools"][0]["strict"] = json!(true);
    refused(&proxy, &body, "strict", "tools.strict").await;
    body["tools"][0]["strict"] = json!(false);
    for (key, value) in [
        ("service_tier", json!("priority")),
        ("tool_choice", json!("required")),
        ("temperature", json!(0)),
        ("top_p", json!(0.5)),
    ] {
        let mut bad = body.clone();
        bad[key] = value;
        refused(&proxy, &bad, "compat", key).await;
    }
    body["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"web_search"}));
    body["max_output_tokens"] = json!(32);
    let r = post(&proxy, &body, "compat").await;
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.headers()[WARN],
        "max_output_tokens_semantics,operator_position"
    );
    assert!(!r.headers().contains_key(OMIT));
    assert_eq!(fixture.calls(), "healthy\n");
}

/// Claude Code compacts when the request is refused in the provider's words,
/// the codex client when the code says so. A server error is only resent.
#[tokio::test]
async fn an_oversized_prompt_tells_each_client_to_compact() {
    let codex = json!({"type":"response.failed","sequence_number":1,"response":{"id":"r",
        "status":"failed","error":{"code":"context_length_exceeded",
        "message":"Your input exceeds the context window of this model."}}});
    let codex = format!(
        "data: {}\n\ndata: {codex}\n\n",
        json!({"type":"response.created","sequence_number":0,"response":{"id":"r"}})
    );
    let grok = json!({"code":"Client specified an invalid argument",
        "error":"This model's maximum prompt length is 500000 but the request contains 512345 tokens."});
    // Codex can also refuse before it streams.
    let early = json!({"error":{"type":"invalid_request_error","param":"input",
        "code":"context_length_exceeded",
        "message":"Your input exceeds the context window of this model."}});
    for (flavor, model, refusal) in [
        (CompatFlavor::Codex, "gpt-6.3-astra", None),
        (CompatFlavor::Codex, "gpt-6.3-astra", Some(&early)),
        (CompatFlavor::Grok, "grok-4.7", Some(&grok)),
    ] {
        for stream in [false, true] {
            for messages in [true, false] {
                let mock = MockUpstream::spawn().await;
                mock.push(match refusal {
                    None => ScriptedResponse::sse_plain(&codex, 17),
                    Some(body) => ScriptedResponse::ClientError {
                        status: 400,
                        body: body.to_string(),
                    },
                });
                let mut config = flavor.config(&mock);
                config.routing.enabled = true;
                let proxy = Proxy::spawn_config(config).await;
                let client = reqwest::Client::new();
                let reply = if messages {
                    let body = json!({"model":model,"stream":stream,"max_tokens":64,
                        "messages":[{"role":"user","content":"hi"}]});
                    post_claude_code(&client, &proxy, &body.to_string()).await
                } else {
                    client
                        .post(proxy.url("/v1/responses"))
                        .bearer_auth(E2E_ADMIN_KEY)
                        .json(&json!({"model":model,"input":"hi","stream":stream}))
                        .send()
                        .await
                        .unwrap()
                };
                // A stream has already answered 200 when it fails. The native
                // JSON reply keeps its status: the code is in the body.
                let status = match refusal {
                    None if stream => 200,
                    None if !messages => 502,
                    _ => 400,
                };
                let desc = format!("{model} stream={stream} messages={messages} {refusal:?}");
                assert_eq!(reply.status(), status, "{desc}");
                let body = reply.text().await.unwrap();
                if messages {
                    assert!(body.contains("invalid_request_error"), "{desc}: {body}");
                    assert!(
                        body.contains("exceeds the context window")
                            || body.contains("maximum prompt length is"),
                        "{desc}: {body}"
                    );
                } else {
                    assert!(body.contains("context_length_exceeded"), "{desc}: {body}");
                }
            }
        }
    }
}
