use super::*;

const LONG: usize = MIN_BODY_BYTES;

/// What is changed, and how.
type Change = (&'static str, fn(&mut Value));

fn account(name: &str) -> AccountId {
    AccountId(name.into())
}

fn headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        BETA_HEADER,
        HeaderValue::from_static("oauth-2025-04-20,effort-2025-11-24"),
    );
    headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    headers
}

/// The first turn of a conversation, shaped like Claude Code's.
fn first_turn() -> Value {
    json!({
        "model": "claude-opus-5-6",
        "max_tokens": 64000,
        "stream": true,
        "system": [{ "type": "text", "text": "s".repeat(LONG), "cache_control": { "type": "ephemeral" } }],
        "tools": [{ "name": "Read", "input_schema": { "type": "object" } }],
        "thinking": { "type": "adaptive" },
        "output_config": { "effort": "high" },
        "context_management": { "edits": [{ "type": "clear_thinking_20251015", "keep": "all" }] },
        "messages": [
            { "role": "user", "content": [
                { "type": "text", "text": "read the file", "cache_control": { "type": "ephemeral" } }
            ] }
        ]
    })
}

const ANSWER_EVENTS: &str = concat!(
    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":3}}}\n\n",
    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}\n\n",
    "event: ping\ndata: {\"type\":\"ping\"}\n\n",
    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig\"}}\n\n",
    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"Read\",\"input\":{},\"caller\":{\"type\":\"direct\"}}}\n\n",
    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\"}}\n\n",
    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"a.rs\\\"}\"}}\n\n",
    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":9}}\n\n",
    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
);

/// The second turn as Claude Code sends it: the whole conversation, the cache
/// breakpoint moved to the new message, no `caller` on the tool call.
fn second_turn() -> Value {
    let mut body = first_turn();
    body["messages"] = json!([
        { "role": "user", "content": [{ "type": "text", "text": "read the file" }] },
        { "role": "assistant", "content": [
            { "type": "thinking", "thinking": "", "signature": "sig" },
            { "type": "tool_use", "id": "toolu_1", "name": "Read", "input": { "path": "a.rs" } }
        ] },
        { "role": "user", "content": [
            { "type": "tool_result", "tool_use_id": "toolu_1", "content": "fn main() {}",
              "cache_control": { "type": "ephemeral" } }
        ] }
    ]);
    body
}

fn bytes(body: &Value) -> Bytes {
    Bytes::from(serde_json::to_vec(body).expect("json"))
}

fn read(body: &Value) -> Option<Turn> {
    Turn::read(&bytes(body), &headers(), Some("user"), Some("local"))
}

/// Threads that have seen the first turn answered on `acct`.
fn after_first_turn() -> Threads {
    let threads = Threads::default();
    let now = Instant::now();
    let turn = read(&first_turn()).expect("turn");
    let send = threads.plan(&turn, &account("acct"), now);
    assert_eq!(send, Plan::Create { strikes: 0 });
    let answer = Answer::read(ANSWER_EVENTS.as_bytes(), true).expect("answer");
    threads.record(&turn, &account("acct"), &send, answer, now);
    threads
}

fn plan(threads: &Threads, body: &Value) -> Plan {
    threads.plan(&read(body).expect("turn"), &account("acct"), Instant::now())
}

fn continues() -> Plan {
    Plan::Continue {
        after: "msg_1".into(),
        strikes: 0,
    }
}

#[test]
fn the_second_turn_sends_only_the_tool_result() {
    let threads = after_first_turn();
    let body = second_turn();
    let turn = read(&body).expect("turn");
    let send = threads.plan(&turn, &account("acct"), Instant::now());
    assert_eq!(send, continues());

    let whole = bytes(&body);
    let sent = turn.body(&send, &whole).expect("body");
    assert!(sent.len() * 20 < whole.len(), "{}", sent.len());
    let sent: Value = serde_json::from_slice(&sent).expect("json");
    let mut expected = body.clone();
    let fields = expected.as_object_mut().expect("object");
    fields.remove("system");
    fields.remove("tools");
    let new = body["messages"][2].clone();
    fields.insert("messages".into(), json!([new]));
    fields.insert(
        "thread".into(),
        json!({ "type": "continue", "previous_message_id": "msg_1" }),
    );
    assert_eq!(sent, expected);
}

#[test]
fn a_new_thread_carries_the_request_as_it_came() {
    let body = first_turn();
    let whole = bytes(&body);
    let sent = read(&body)
        .expect("turn")
        .body(&Plan::Create { strikes: 0 }, &whole)
        .expect("body");
    let sent: Value = serde_json::from_slice(&sent).expect("json");
    let mut expected = body;
    expected["thread"] = json!({ "type": "create" });
    assert_eq!(sent, expected);
}

/// An attempt that broke off may not have reached the API, so the client's next
/// one continues the same answer. Only a finished answer ends that.
#[test]
fn an_answer_is_continued_until_there_is_a_next_one() {
    let threads = after_first_turn();
    assert_eq!(plan(&threads, &second_turn()), continues());
    let turn = read(&second_turn()).expect("turn");
    threads.forget(&turn, &account("another"));
    assert_eq!(plan(&threads, &second_turn()), continues());
    let answer = Answer::read(ANSWER_EVENTS.as_bytes(), true).expect("answer");
    threads.record(
        &turn,
        &account("acct"),
        &continues(),
        answer,
        Instant::now(),
    );
    assert_eq!(plan(&threads, &second_turn()), Plan::Create { strikes: 0 });
}

/// Every change to what the model reads, or to what a thread holds fixed,
/// must send the whole conversation again.
#[test]
fn any_other_conversation_is_sent_whole() {
    let changes: Vec<Change> = vec![
        ("model", |b| b["model"] = json!("claude-sonnet-5-6")),
        ("effort", |b| b["output_config"]["effort"] = json!("low")),
        ("thinking", |b| {
            b["thinking"] = json!({ "type": "adaptive", "display": "omitted" })
        }),
        ("system", |b| {
            b["system"][0]["text"] = json!("t".repeat(LONG))
        }),
        ("system cache lifetime", |b| {
            b["system"][0]["cache_control"]["ttl"] = json!("1h")
        }),
        ("tools", |b| b["tools"][0]["name"] = json!("Write")),
        ("tool_choice", |b| {
            b["tool_choice"] = json!({ "type": "auto" })
        }),
        ("an earlier message", |b| {
            b["messages"][0]["content"][0]["text"] = json!("read the files")
        }),
        ("a dropped earlier message", |b| {
            b["messages"].as_array_mut().expect("array").remove(0);
        }),
        ("the answer's tool input", |b| {
            b["messages"][1]["content"][1]["input"]["path"] = json!("b.rs")
        }),
        ("a tool input field named like a cache breakpoint", |b| {
            b["messages"][1]["content"][1]["input"]["cache_control"] = json!(1)
        }),
        ("a dropped thinking block", |b| {
            b["messages"][1]["content"]
                .as_array_mut()
                .expect("array")
                .remove(0);
        }),
        ("another caller", |b| {
            b["messages"][1]["content"][1]["caller"] = json!({ "type": "code" })
        }),
    ];
    for (what, change) in changes {
        let threads = after_first_turn();
        let mut body = second_turn();
        change(&mut body);
        assert_eq!(plan(&threads, &body), Plan::Create { strikes: 0 }, "{what}");
        assert_eq!(
            plan(&threads, &second_turn()),
            continues(),
            "{what}: the thread itself is untouched"
        );
    }
}

#[test]
fn another_account_tenant_or_beta_set_is_sent_whole() {
    let body = bytes(&second_turn());
    let threads = after_first_turn();
    let turn = read(&second_turn()).expect("turn");
    let other = threads.plan(&turn, &account("other"), Instant::now());
    assert_eq!(other, Plan::Create { strikes: 0 });
    assert_eq!(
        plan(&threads, &second_turn()),
        continues(),
        "the thread stays with its own account"
    );

    let threads = after_first_turn();
    let turn = Turn::read(&body, &headers(), Some("user"), Some("k-1")).expect("turn");
    let send = threads.plan(&turn, &account("acct"), Instant::now());
    assert_eq!(send, Plan::Create { strikes: 0 });

    let mut more = headers();
    more.insert(
        BETA_HEADER,
        HeaderValue::from_static("oauth-2025-04-20,effort-2025-11-24,new-2026-12-01"),
    );
    let turn = Turn::read(&body, &more, Some("user"), Some("local")).expect("turn");
    let send = threads.plan(&turn, &account("acct"), Instant::now());
    assert_eq!(send, Plan::Create { strikes: 0 });

    // The same values in another order are the same set.
    let mut reordered = headers();
    reordered.insert(
        BETA_HEADER,
        HeaderValue::from_static("effort-2025-11-24, oauth-2025-04-20"),
    );
    let turn = Turn::read(&body, &reordered, Some("user"), Some("local")).expect("turn");
    assert_eq!(
        threads.plan(&turn, &account("acct"), Instant::now()),
        continues()
    );
}

#[test]
fn an_expired_thread_is_not_tried() {
    let threads = after_first_turn();
    let turn = read(&second_turn()).expect("turn");
    let later = Instant::now() + MAX_AGE;
    let send = threads.plan(&turn, &account("acct"), later);
    assert_eq!(send, Plan::Create { strikes: 0 });
}

/// Claude Code asks for side answers with a copy of a running conversation.
/// Those must not use up the thread the conversation itself needs next.
#[test]
fn side_questions_leave_the_thread_alone() {
    let threads = after_first_turn();
    let body = bytes(&second_turn());
    for kind in ["progress", "suggest", "security", "title", "recap"] {
        assert!(Turn::read(&body, &headers(), Some(kind), Some("local")).is_none());
    }
    assert_eq!(plan(&threads, &second_turn()), continues());
}

#[test]
fn requests_a_thread_cannot_carry_are_left_as_they_are() {
    let changes: Vec<Change> = vec![
        ("a thread of the client's own", |b| {
            b["thread"] = json!({ "type": "create" })
        }),
        ("fallbacks", |b| b["fallbacks"] = json!("default")),
        ("another context edit", |b| {
            b["context_management"]["edits"][0]["type"] = json!("clear_tool_uses_20250919")
        }),
        ("thinking not kept", |b| {
            b["context_management"]["edits"][0]["keep"] =
                json!({ "type": "thinking_turns", "value": 1 })
        }),
        ("a running tool", |b| {
            b["messages"][2]["content"][0]["status"] = json!("running")
        }),
        ("a compaction block", |b| {
            b["messages"][1]["content"][0] = json!({ "type": "compaction", "content": "…" })
        }),
        ("nothing new", |b| {
            b["messages"].as_array_mut().expect("array").pop();
        }),
        ("a small conversation", |b| b["system"] = json!("short")),
    ];
    for (what, change) in changes {
        let mut body = second_turn();
        change(&mut body);
        assert!(read(&body).is_none(), "{what}");
    }
    assert!(Turn::read(b"not json", &headers(), None, None).is_none());
}

/// Claude Code sometimes marks only a message the API already holds. The new
/// messages then take over its mark, or they would never be cached.
#[test]
fn the_new_messages_always_carry_a_cache_breakpoint_when_the_client_set_one() {
    let threads = after_first_turn();
    let mut body = second_turn();
    let mark = json!({ "type": "ephemeral", "ttl": "1h" });
    body["messages"][1]["content"][1]["cache_control"] = mark.clone();
    body["messages"][2] = json!({ "role": "user", "content": "go on" });
    let turn = read(&body).expect("turn");
    let send = threads.plan(&turn, &account("acct"), Instant::now());
    assert_eq!(send, continues());
    let sent = turn.body(&send, &bytes(&body)).expect("body");
    let sent: Value = serde_json::from_slice(&sent).expect("json");
    assert_eq!(
        sent["messages"],
        json!([{ "role": "user", "content": [
            { "type": "text", "text": "go on", "cache_control": mark }
        ] }])
    );

    // A client that caches nothing gets nothing cached.
    let threads = after_first_turn();
    body["messages"][1]["content"][1]
        .as_object_mut()
        .expect("block")
        .remove("cache_control");
    let turn = read(&body).expect("turn");
    let send = threads.plan(&turn, &account("acct"), Instant::now());
    let sent = turn.body(&send, &bytes(&body)).expect("body");
    let sent: Value = serde_json::from_slice(&sent).expect("json");
    assert_eq!(sent["messages"], json!([body["messages"][2]]));
}

fn refusal(code: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "type": "error",
        "error": { "type": "invalid_request_error", "message": "m", "details": { "error_code": code } }
    }))
    .expect("json")
}

#[test]
fn a_thread_that_is_gone_starts_over() {
    for (code, strikes) in [
        ("thread_not_found", 1),
        ("thread_fingerprint_mismatch", 1),
        // The answer to an earlier attempt got lost on the way: no reason to
        // give up on threads, however often it happens.
        ("thread_already_continued", 0),
        ("thread_continue_in_flight", 0),
    ] {
        assert_eq!(
            after_refusal(&continues(), &refusal(code)),
            Plan::Create { strikes },
            "{code}"
        );
    }
}

/// A request that works without llmux must work through it, so any other
/// refusal of a changed request is answered with the client's own.
#[test]
fn any_other_refusal_falls_back_to_the_clients_own_request() {
    let create = Plan::Create { strikes: 0 };
    for body in [
        &refusal("thread_unsupported_request")[..],
        &refusal("thread_of_a_new_kind"),
        br#"{"type":"error","error":{"message":"thread: Extra inputs are not permitted"}}"#,
        br#"{"type":"error","error":{"message":"Unexpected value(s) for the `anthropic-beta` header"}}"#,
        br#"{"type":"error","error":{"message":"prompt is too long"}}"#,
        b"not json",
    ] {
        assert_eq!(after_refusal(&continues(), body), Plan::Whole);
        assert_eq!(after_refusal(&create, body), Plan::Whole);
    }
}

/// A conversation the API cannot store fails on every turn. After two failed
/// continues in a row it goes on without a thread, for good.
#[test]
fn a_conversation_that_cannot_be_stored_stops_using_a_thread() {
    let threads = Threads::default();
    let acct = account("acct");
    let now = Instant::now();
    let turn = read(&first_turn()).expect("turn");
    let answer = || Answer::read(ANSWER_EVENTS.as_bytes(), true).expect("answer");
    // One failed continue already: this answer came from the replay.
    threads.record(&turn, &acct, &Plan::Create { strikes: 1 }, answer(), now);
    let turn = read(&second_turn()).expect("turn");
    let send = threads.plan(&turn, &acct, now);
    let next = after_refusal(&send, &refusal("thread_not_found"));
    assert_eq!(next, Plan::Whole);
    threads.record(&turn, &acct, &Plan::Whole, answer(), now);

    let mut third = second_turn();
    let messages = third["messages"].as_array_mut().expect("array");
    messages.push(json!({ "role": "assistant", "content": [
        { "type": "thinking", "thinking": "", "signature": "sig" },
        { "type": "tool_use", "id": "toolu_1", "name": "Read", "input": { "path": "a.rs" } }
    ] }));
    messages.push(json!({ "role": "user", "content": "next" }));
    assert_eq!(plan(&threads, &third), Plan::Whole);
}

#[test]
fn a_successful_continue_clears_earlier_failures() {
    let threads = after_first_turn();
    let acct = account("acct");
    let now = Instant::now();
    let turn = read(&second_turn()).expect("turn");
    let answer = Answer::read(ANSWER_EVENTS.as_bytes(), true).expect("answer");
    let send = Plan::Continue {
        after: "msg_1".into(),
        strikes: 1,
    };
    threads.record(&turn, &acct, &send, answer, now);
    let entries = threads.entries.lock().expect("lock");
    let newest = entries.values().max_by_key(|e| e.at).expect("entry");
    assert_eq!(newest.strikes, 0);
}

#[test]
fn an_answer_reads_the_same_streamed_or_whole() {
    let streamed = Answer::read(ANSWER_EVENTS.as_bytes(), true).expect("answer");
    let whole = json!({
        "id": "msg_1", "type": "message", "role": "assistant", "stop_reason": "tool_use",
        "content": [
            { "type": "thinking", "thinking": "", "signature": "sig" },
            { "type": "tool_use", "id": "toolu_1", "name": "Read", "input": { "path": "a.rs" },
              "caller": { "type": "direct" } }
        ],
        "usage": { "output_tokens": 9 }
    });
    let whole = Answer::read(&bytes(&whole), false).expect("answer");
    assert_eq!(streamed, whole);
}

#[test]
fn answers_that_must_not_be_continued_are_not_remembered() {
    let last = ANSWER_EVENTS.find("event: message_stop").expect("event");
    for end in [ANSWER_EVENTS.len() - 1, last, last - 10] {
        let cut = &ANSWER_EVENTS.as_bytes()[..end];
        assert!(Answer::read(cut, true).is_none(), "cut short at {end}");
    }
    for reason in ["refusal", "pause_turn", "schema_enforcement_failed", "new"] {
        let events = ANSWER_EVENTS.replace(
            "\"tool_use\"},\"usage\"",
            &format!("\"{reason}\"}},\"usage\""),
        );
        assert_ne!(events, ANSWER_EVENTS);
        assert!(Answer::read(events.as_bytes(), true).is_none(), "{reason}");
    }
    let fallback = ANSWER_EVENTS.replace(
        "\"usage\":{\"output_tokens\":9}",
        "\"usage\":{\"iterations\":[{\"type\":\"fallback_message\"}]}",
    );
    assert!(Answer::read(fallback.as_bytes(), true).is_none());
    let unknown = ANSWER_EVENTS.replace("signature_delta", "new_delta");
    assert!(Answer::read(unknown.as_bytes(), true).is_none());
    let failed = format!("{ANSWER_EVENTS}event: error\ndata: {{\"type\":\"error\"}}\n\n");
    assert!(Answer::read(failed.as_bytes(), true).is_none());
}

#[test]
fn the_beta_value_is_added_to_the_clients_own() {
    let mut sent = headers();
    add_beta(&mut sent);
    assert_eq!(
        sent[BETA_HEADER],
        "oauth-2025-04-20,effort-2025-11-24,message-threads-2026-08-12"
    );
    sent = headers();
    sent.append(BETA_HEADER, HeaderValue::from_static("second-line"));
    add_beta(&mut sent);
    assert_eq!(
        sent.get_all(BETA_HEADER).iter().collect::<Vec<_>>(),
        ["oauth-2025-04-20,effort-2025-11-24,second-line,message-threads-2026-08-12"]
    );
    let mut none = HeaderMap::new();
    add_beta(&mut none);
    assert_eq!(none[BETA_HEADER], BETA);
}

#[test]
fn the_list_of_conversations_stays_bounded() {
    let threads = Threads::default();
    let now = Instant::now();
    let entry = |at| Entry {
        account: account("acct"),
        message_id: Some("m".into()),
        strikes: 0,
        at,
    };
    for i in 0..MAX_ENTRIES + 10 {
        let mut key = [0u8; 32];
        key[..8].copy_from_slice(&(i as u64).to_le_bytes());
        threads.insert(key, entry(now + Duration::from_millis(i as u64)));
    }
    let entries = threads.entries.lock().expect("lock");
    assert_eq!(entries.len(), MAX_ENTRIES);
    assert!(!entries.contains_key(&[0u8; 32]), "the oldest goes first");
}

/// A server that is not Anthropic's may ignore `thread`; the model would then
/// answer without the conversation.
#[test]
fn threads_need_anthropics_own_api_and_a_subscription_by_default() {
    use ClaudeThreads::{All, AnyUpstream, Off, Subscriptions};
    let login = AccountCredential::Oauth {
        account_uuid: String::new(),
        access_token: String::new(),
        refresh_token: String::new(),
        expires_at_ms: 0,
        tier: None,
        last_refresh_ms: None,
        login_expires_at_ms: None,
    };
    let key = AccountCredential::Apikey {
        api_key: String::new(),
    };
    let own = "https://api.anthropic.com";
    let slash = "https://api.anthropic.com/";
    let other = "https://gateway.example.com/anthropic";
    for (setting, credential, upstream, expected) in [
        (Subscriptions, &login, own, true),
        (Subscriptions, &login, slash, true),
        (Subscriptions, &login, other, false),
        (
            Subscriptions,
            &login,
            "https://api.anthropic.com.example.com",
            false,
        ),
        (Subscriptions, &login, "http://api.anthropic.com", false),
        (Subscriptions, &key, own, false),
        (All, &key, own, true),
        (All, &login, other, false),
        (All, &key, other, false),
        (AnyUpstream, &key, other, true),
        (Off, &login, own, false),
    ] {
        assert_eq!(
            wanted(setting, credential, upstream),
            expected,
            "{setting:?} {upstream}"
        );
    }
}

#[test]
fn the_counters_say_what_threads_save() {
    let threads = Threads::default();
    threads.count_answered(&Plan::Create { strikes: 0 }, 1000, 1027);
    threads.count_answered(&continues(), 1100, 40);
    threads.count_refused(33);
    assert_eq!(
        threads.counts(),
        json!({ "continued": 1, "sent_whole": 1, "refused": 1,
                "client_bytes": 2100, "sent_bytes": 1100 })
    );
}
