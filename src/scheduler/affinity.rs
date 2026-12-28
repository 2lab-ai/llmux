//! Which account produced which block of private reasoning.
//!
//! Some reasoning is readable only on the account that produced it. On any
//! other account the API drops it with no error, and the model answers without
//! its earlier reasoning; back on the producing account it is read again. That
//! holds for the thinking blocks of Claude Opus 5.6 and Sonnet 5.6
//! (https://platform.claude.com/docs/en/build-with-claude/preserved-thinking#account-bound-thinking,
//! read 2026-12-22) and for the `encrypted_content` of every Codex model
//! (docs/responses-compatibility/spec.md §R4, probes of 2026-11-10). A client
//! sends every block back with each request, so the blocks themselves say where
//! a conversation's reasoning lives: no session id is needed, a subagent or a
//! fork is placed on its own history, and a compacted conversation, whose old
//! blocks are gone, is free to move. Of Claude, only blocks of the models in
//! [`crate::catalog::claude_reasoning_kept_on_account`] are noted. A request
//! counts only the blocks its own model can read.
//!
//! This module only remembers. Whether an account may still serve is
//! [`super::select::kept_account`]'s decision, over a pool snapshot. Bounded
//! and in memory only: after a daemon restart nothing is known about the
//! blocks produced before it.

use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};

use serde_json::Value;

use super::AccountId;
use crate::provider::responses::ResponsesFlavor;
use crate::provider::responses_request::replayable_reasoning;
use crate::proxy::sse::{event_json, FallbackHop};

/// The producer of all Codex reasoning. It is tied to its account but not to a
/// model: another Codex model on the same account read it (§R4).
const CODEX: &str = "codex";

/// Blocks remembered; past it the oldest is forgotten first. A conversation
/// then goes by its newer blocks.
const CAPACITY: usize = 65_536;

/// One block of reasoning, by a hash of its ciphertext: a thinking block's
/// `signature`, a `redacted_thinking` block's `data`, a Codex item's
/// `encrypted_content`. The ciphertext itself is never kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BlockId(u64);

impl BlockId {
    /// The id of a Messages API content block, when it is signed reasoning.
    fn of_block(block: &Value) -> Option<Self> {
        let key = match block.get("type")?.as_str()? {
            "thinking" => "signature",
            "redacted_thinking" => "data",
            _ => return None,
        };
        Self::of_ciphertext(block.get(key)?.as_str()?)
    }

    /// The id of a Codex item that carries private state.
    fn of_item(item: &Value) -> Option<Self> {
        Self::of_ciphertext(item.get("encrypted_content")?.as_str()?)
    }

    fn of_ciphertext(ciphertext: &str) -> Option<Self> {
        if ciphertext.is_empty() {
            return None;
        }
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        ciphertext.hash(&mut hasher);
        Some(Self(hasher.finish()))
    }
}

/// The content blocks of a Messages body, in order.
fn blocks_of(body: &Value) -> impl Iterator<Item = &Value> {
    let messages = body["messages"].as_array();
    messages
        .into_iter()
        .flatten()
        .filter_map(|message| message.get("content")?.as_array())
        .flatten()
}

/// The reasoning one request sends back, for a model that can read it only on
/// the account that produced it.
#[derive(Debug, Clone)]
pub struct SentBack {
    /// The requested model's id, [`CODEX`] for every Codex model.
    pub model: &'static str,
    /// The models whose blocks it can read.
    reads: &'static [&'static str],
    /// Every signed block of the request, in order.
    blocks: Vec<BlockId>,
}

impl SentBack {
    /// Of a Messages request for a Claude model. `None` when that model's
    /// reasoning is not kept on its account. A body that is not a Messages
    /// request sends nothing back.
    pub fn to_claude(model: &str, body: &[u8]) -> Option<Self> {
        let (model, reads) = crate::catalog::claude_reasoning_kept_on_account(model)?;
        let body = serde_json::from_slice(body).unwrap_or_default();
        Some(Self {
            model,
            reads,
            blocks: blocks_of(&body).filter_map(BlockId::of_block).collect(),
        })
    }

    /// Of a request served by Codex. The Codex CLI returns the items as Codex
    /// sent them. A Messages client returns the thinking blocks llmux made of
    /// them, with the same ciphertext in the signature.
    pub fn to_codex(body: &Value) -> Self {
        let items = body["input"].as_array().into_iter().flatten();
        let signed = blocks_of(body).filter_map(|block| {
            let signature = block["signature"].as_str()?;
            BlockId::of_ciphertext(replayable_reasoning(signature, ResponsesFlavor::Codex)?)
        });
        Self {
            model: CODEX,
            reads: &[CODEX],
            blocks: items.filter_map(BlockId::of_item).chain(signed).collect(),
        }
    }
}

/// A block and the model that produced it.
pub type Produced = (BlockId, &'static str);

/// Reads the blocks worth remembering out of ONE answer, as its provider sent
/// it. The producing model is the answer's own until a Claude `fallback` block
/// hands the turn to another one; blocks of a model that is not kept on its
/// account are skipped.
#[derive(Debug)]
pub struct Answer {
    model: Option<&'static str>,
}

impl Answer {
    pub fn to(request: &SentBack) -> Self {
        Self {
            model: Some(request.model),
        }
    }

    fn answered_by(&mut self, model: Option<&str>) {
        if let Some(model) = model {
            self.model = crate::catalog::claude_reasoning_kept_on_account(model).map(|(id, _)| id);
        }
    }

    fn block(&mut self, block: &Value) -> Option<Produced> {
        if let Some(hop) = FallbackHop::from_block(block) {
            self.model = None; // unless the hop names a kept model
            self.answered_by(hop.to_model.as_deref());
            return None;
        }
        Some((BlockId::of_block(block)?, self.model?))
    }

    /// The blocks one SSE event completes. Claude: a `signature_delta` carries
    /// the whole signature, and a `redacted_thinking` block starts whole.
    /// Codex: each item when it is done, and once more in the finished answer,
    /// the only place a sparse gateway sends it.
    pub fn on_event(&mut self, event: &str) -> Vec<Produced> {
        const WANTED: [&str; 5] = [
            "signature_delta",
            "redacted_thinking",
            "message_start",
            "fallback",
            "encrypted_content",
        ];
        let wanted = WANTED.iter().any(|kind| event.contains(kind));
        let Some(value) = wanted.then(|| event_json(event)).flatten() else {
            return Vec::new();
        };
        let model = self.model;
        let codex = |item| Some((BlockId::of_item(item)?, model.filter(|m| *m == CODEX)?));
        let one = match value["type"].as_str().unwrap_or_default() {
            "message_start" => {
                self.answered_by(value["message"]["model"].as_str());
                None
            }
            "content_block_start" => self.block(&value["content_block"]),
            "content_block_delta" if value["delta"]["type"] == "signature_delta" => {
                let signature = value["delta"]["signature"].as_str();
                signature.and_then(BlockId::of_ciphertext).zip(model)
            }
            "response.output_item.done" => codex(&value["item"]),
            "response.completed" | "response.incomplete" => {
                let output = value["response"]["output"].as_array();
                return output.into_iter().flatten().filter_map(codex).collect();
            }
            _ => None,
        };
        one.into_iter().collect()
    }

    /// The blocks of a whole (non-streamed) Claude answer. Its `model` is the
    /// one that finished the turn; a fallback turn began with the first hop's
    /// `from`. Codex always streams, also for a client that asked for JSON.
    pub fn whole(mut self, message: &Value) -> Vec<Produced> {
        let content = message.get("content").and_then(Value::as_array);
        let blocks = || content.into_iter().flatten();
        match blocks().find_map(FallbackHop::from_block) {
            Some(hop) => self.answered_by(hop.from_model.as_deref()),
            None => self.answered_by(message["model"].as_str()),
        }
        blocks().filter_map(|block| self.block(block)).collect()
    }
}

/// Why Codex did not read reasoning that a request sent back, one reason per
/// item it left out. It answers 200 all the same and says so only here.
pub fn left_out(response: &Value) -> Vec<&str> {
    let changes = response["input_transformations"].as_array();
    changes
        .into_iter()
        .flatten()
        .filter(|change| change["type"] == "reasoning" && change["action"] == "removed")
        .map(|change| change["reason"].as_str().unwrap_or("unknown"))
        .collect()
}

#[derive(Debug)]
struct Producer {
    account: AccountId,
    model: &'static str,
}

/// The producer of each remembered block.
#[derive(Debug, Default)]
pub struct Reasoning {
    producers: HashMap<BlockId, Producer>,
    oldest_first: VecDeque<BlockId>,
}

impl Reasoning {
    pub fn note(&mut self, produced: Vec<Produced>, account: &AccountId) {
        for (block, model) in produced {
            self.produced(block, model, account);
        }
    }

    fn produced(&mut self, block: BlockId, model: &'static str, account: &AccountId) {
        let producer = Producer {
            account: account.clone(),
            model,
        };
        if self.producers.insert(block, producer).is_some() {
            return;
        }
        self.oldest_first.push_back(block);
        if self.oldest_first.len() > CAPACITY {
            if let Some(oldest) = self.oldest_first.pop_front() {
                self.producers.remove(&oldest);
            }
        }
    }

    /// The accounts that produced the blocks `request` sends back and its
    /// model can read, the one with the most first; on a tie, the one with
    /// the latest. Empty when none is known.
    pub fn holders(&self, request: &SentBack) -> Vec<AccountId> {
        let mut held: Vec<(&AccountId, usize)> = Vec::new();
        for block in request.blocks.iter().rev() {
            let Some(producer) = self.producers.get(block) else {
                continue;
            };
            if !request.reads.contains(&producer.model) {
                continue;
            }
            match held.iter_mut().find(|(id, _)| *id == &producer.account) {
                Some((_, count)) => *count += 1,
                None => held.push((&producer.account, 1)),
            }
        }
        // Stable: equal counts keep the latest-block-first order.
        held.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        held.into_iter().map(|(id, _)| id.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const OPUS: &str = "claude-opus-5-6";
    const SONNET: &str = "claude-sonnet-5-6";

    fn id(name: &str) -> AccountId {
        AccountId(name.into())
    }

    fn block(ciphertext: &str) -> BlockId {
        BlockId::of_ciphertext(ciphertext).expect("not empty")
    }

    /// A request for `model` that sends back one block per signature.
    fn request(model: &str, signatures: &[&str]) -> SentBack {
        let content: Vec<_> = signatures
            .iter()
            .map(|s| json!({"type": "thinking", "thinking": "", "signature": s}))
            .collect();
        let body = json!({"messages": [{"role": "assistant", "content": content}]});
        SentBack::to_claude(model, body.to_string().as_bytes()).expect("a kept model")
    }

    #[test]
    fn a_request_names_its_signed_blocks_in_order() {
        let body = json!({"messages": [
            {"role": "user", "content": "q"},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "", "signature": "s1"},
                {"type": "text", "text": "a", "signature": "not reasoning"},
                {"type": "redacted_thinking", "data": "s2"},
            ]},
            {"role": "user", "content": [{"type": "tool_result", "content": "r"}]},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "unsigned"},
                {"type": "thinking", "thinking": "blank", "signature": ""},
                {"type": "thinking", "thinking": "t", "signature": "s3"},
            ]},
        ]})
        .to_string();
        let sent = SentBack::to_claude("opus[1m]", body.as_bytes()).expect("opus");
        assert_eq!(sent.blocks, [block("s1"), block("s2"), block("s3")]);
        assert_eq!(sent.model, OPUS);
        assert!(SentBack::to_claude("claude-opus-5-5", body.as_bytes()).is_none());
        let not_json = SentBack::to_claude("opus", b"nope").expect("opus");
        assert!(not_json.blocks.is_empty());
    }

    fn start(content_block: serde_json::Value) -> String {
        let event =
            json!({"type": "content_block_start", "index": 0, "content_block": content_block});
        format!("event: content_block_start\ndata: {event}")
    }

    fn signed(signature: &str) -> String {
        let delta = json!({"type": "signature_delta", "signature": signature});
        let event = json!({"type": "content_block_delta", "index": 0, "delta": delta});
        format!("event: content_block_delta\ndata: {event}")
    }

    /// The stream and the request that sends the block back name the same one.
    #[test]
    fn a_stream_names_the_blocks_it_completes() {
        let mut answer = Answer::to(&request("opus", &[]));
        for silent in [
            r#"data: {"type":"message_start","message":{"model":"claude-opus-5-6-20261221"}}"#
                .to_string(),
            start(json!({"type": "thinking", "thinking": "", "signature": ""})),
            r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"signature_delta"}}"#
                .to_string(),
            "data: signature_delta".to_string(),
            "event: ping".to_string(),
        ] {
            assert!(answer.on_event(&silent).is_empty(), "{silent}");
        }
        assert_eq!(answer.on_event(&signed("s1")), [(block("s1"), OPUS)]);
        let redacted = start(json!({"type": "redacted_thinking", "data": "s2"}));
        assert_eq!(answer.on_event(&redacted), [(block("s2"), OPUS)]);
        // The model that answered counts, not the one that was asked.
        let served = r#"data: {"type":"message_start","message":{"model":"claude-sonnet-5-6"}}"#;
        assert!(answer.on_event(served).is_empty());
        assert_eq!(answer.on_event(&signed("s3")), [(block("s3"), SONNET)]);
        let older = r#"data: {"type":"message_start","message":{"model":"claude-opus-5-5"}}"#;
        assert!(answer.on_event(older).is_empty());
        assert!(answer.on_event(&signed("s4")).is_empty());
    }

    /// The Codex CLI sends the item back, Claude Code the thinking block llmux
    /// made of it: both name the block the stream completed.
    #[test]
    fn codex_reasoning_is_one_block_on_either_wire() {
        let reasoning = |c: &str| json!({"type": "reasoning", "id": "rs", "encrypted_content": c});
        let event = |v: Value| format!("event: x\ndata: {v}\n\n");
        let native = SentBack::to_codex(&json!({"input": [
            {"role": "user", "content": [{"type": "input_text", "text": "q"}]},
            reasoning("c1"),
            {"type": "function_call", "call_id": "call", "name": "f", "arguments": "{}"},
            {"type": "reasoning", "summary": []},
            {"type": "compaction", "encrypted_content": "c2"},
        ]}));
        let thinking = |s: &str| json!({"type": "thinking", "thinking": "", "signature": s});
        let translated = SentBack::to_codex(&json!({"messages": [
            {"role": "user", "content": "q"},
            {"role": "assistant", "content": [
                thinking("llmux-rs1:codex:c1"),
                thinking("llmux-rs1:grok:other"),
                thinking("an anthropic signature"),
                {"type": "tool_use", "id": "t", "name": "f", "input": {}},
                thinking("llmux-rs1:codex:c2"),
            ]},
        ]}));
        assert_eq!(native.blocks, [block("c1"), block("c2")]);
        assert_eq!(translated.blocks, native.blocks);
        assert!(SentBack::to_codex(&json!({"input": "text"}))
            .blocks
            .is_empty());

        let mut answer = Answer::to(&native);
        for silent in [
            json!({"type": "response.output_item.added", "item": reasoning("early")}),
            json!({"type": "response.output_item.done", "item": reasoning("")}),
            json!({"type": "response.output_text.delta", "delta": "encrypted_content"}),
            json!({"type": "response.completed", "response": {"output": [{"type": "message"}]}}),
        ] {
            assert!(
                answer.on_event(&event(silent.clone())).is_empty(),
                "{silent}"
            );
        }
        let done = json!({"type": "response.output_item.done", "item": reasoning("c1")});
        assert_eq!(answer.on_event(&event(done)), [(block("c1"), CODEX)]);
        let output = [reasoning("c1"), json!({"type": "message"}), reasoning("c3")];
        let whole = json!({"type": "response.completed", "response": {"output": output}});
        let both = [(block("c1"), CODEX), (block("c3"), CODEX)];
        assert_eq!(answer.on_event(&event(whole)), both);
    }

    /// The shape of a live answer (gpt-6.2-sol, 2026-12-28).
    #[test]
    fn an_answer_names_the_reasoning_it_left_out() {
        let change = |ty: &str, action: &str, reason: &str| json!({"type": ty, "id": "rs_1", "action": action, "reason": reason});
        let answer = json!({"status": "completed", "input_transformations": [
            change("reasoning", "removed", "prefix_mismatch"),
            change("reasoning", "kept", "other"),
            change("message", "removed", "other"),
            change("reasoning", "removed", "organization_mismatch"),
            {"type": "reasoning", "action": "removed"},
        ]});
        let reasons = ["prefix_mismatch", "organization_mismatch", "unknown"];
        assert_eq!(left_out(&answer), reasons);
        for nothing in [json!({"input_transformations": []}), json!({}), Value::Null] {
            assert!(left_out(&nothing).is_empty(), "{nothing}");
        }
    }

    /// Claude and Codex conversations never place each other.
    #[test]
    fn a_codex_block_counts_for_codex_only() {
        let mut r = Reasoning::default();
        r.note(vec![(block("same"), CODEX)], &id("codex:a"));
        let codex = |c: &str| SentBack::to_codex(&json!({"input": [{"encrypted_content": c}]}));
        assert_eq!(r.holders(&codex("same")), [id("codex:a")]);
        assert!(r.holders(&request("opus", &["same"])).is_empty());
        r.note(vec![(block("same"), OPUS)], &id("claude:a"));
        assert!(r.holders(&codex("same")).is_empty());
    }

    /// A refused turn finished by an older model: its blocks are not tied to
    /// an account and must not count for one.
    #[test]
    fn blocks_after_a_fallback_belong_to_the_model_that_took_over() {
        let hop =
            |to: &str| json!({"type": "fallback", "from": {"model": OPUS}, "to": {"model": to}});
        let thinking = |s: &str| json!({"type": "thinking", "thinking": "", "signature": s});
        let mut answer = Answer::to(&request("opus", &[]));
        assert_eq!(answer.on_event(&signed("s1")), [(block("s1"), OPUS)]);
        assert!(answer.on_event(&start(hop("claude-opus-5-5"))).is_empty());
        assert!(answer.on_event(&signed("s2")).is_empty());

        let whole = |to: &str| {
            Answer::to(&request("opus", &[])).whole(&json!({
                "model": to,
                "content": [thinking("s1"), hop(to), thinking("s2")],
            }))
        };
        assert_eq!(whole("claude-opus-5-5"), [(block("s1"), OPUS)]);
        assert_eq!(whole(SONNET), [(block("s1"), OPUS), (block("s2"), SONNET)]);
        let plain = json!({"model": SONNET, "content": [thinking("s3")]});
        let plain = Answer::to(&request("sonnet", &[])).whole(&plain);
        assert_eq!(plain, [(block("s3"), SONNET)]);
    }

    #[test]
    fn the_account_that_produced_most_blocks_comes_first() {
        let mut r = Reasoning::default();
        let (a, b) = (id("a"), id("b"));
        for (signature, account) in [("1", &a), ("2", &a), ("3", &b)] {
            r.produced(block(signature), OPUS, account);
        }
        let holders = |signatures: &[&str]| r.holders(&request("opus", signatures));
        assert_eq!(holders(&["1", "2", "3"]), [a.clone(), b.clone()]);
        let tie = "a tie goes to the latest block";
        assert_eq!(holders(&["1", "3"]), [b.clone(), a.clone()], "{tie}");
        let compacted = "a compacted conversation goes by the blocks it still has";
        assert_eq!(holders(&["3", "new"]), [b], "{compacted}");
        assert!(holders(&["new"]).is_empty());
        assert!(holders(&[]).is_empty());
    }

    /// Opus 5.6 reads Sonnet 5.6 blocks; Sonnet 5.6 reads no Opus 5.6 block
    /// on any account, so those never decide where a Sonnet request goes.
    #[test]
    fn blocks_the_requested_model_cannot_read_do_not_count() {
        let mut r = Reasoning::default();
        let (a, b) = (id("a"), id("b"));
        for (signature, model, account) in [
            ("o1", OPUS, &a),
            ("o2", OPUS, &a),
            ("o3", OPUS, &a),
            ("s1", SONNET, &b),
        ] {
            r.produced(block(signature), model, account);
        }
        let all = ["o1", "o2", "o3", "s1"];
        assert_eq!(r.holders(&request("opus", &all)), [a, b.clone()]);
        assert_eq!(r.holders(&request("sonnet", &all)), [b]);
        assert!(r.holders(&request("sonnet", &["o1"])).is_empty());
    }

    #[test]
    fn the_oldest_block_is_forgotten_past_the_capacity() {
        let mut r = Reasoning::default();
        for i in 0..CAPACITY {
            r.produced(block(&i.to_string()), OPUS, &id("a"));
        }
        r.produced(block("0"), OPUS, &id("a")); // known: not counted twice
        r.produced(block("new"), OPUS, &id("b"));
        assert_eq!(r.producers.len(), CAPACITY);
        assert_eq!(r.oldest_first.len(), CAPACITY);
        assert!(r.holders(&request("opus", &["0"])).is_empty());
        assert_eq!(r.holders(&request("opus", &["1"])), [id("a")]);
        assert_eq!(r.holders(&request("opus", &["new"])), [id("b")]);
    }
}
