//! Which account produced which Claude thinking block.
//!
//! Claude Opus 5.6 and Sonnet 5.6 thinking blocks are readable only on the
//! account that produced them. On any other account the API drops them with no
//! error, and the model answers without its earlier reasoning; back on the
//! producing account they are read again
//! (https://platform.claude.com/docs/en/build-with-claude/preserved-thinking#account-bound-thinking,
//! read 2026-12-22). A client sends every block back with each request, so the
//! blocks themselves say where a conversation's reasoning lives: no session id
//! is needed, a subagent or a fork is placed on its own history, and a
//! compacted conversation, whose old blocks are gone, is free to move. Only
//! blocks of the models in [`crate::catalog::claude_reasoning_kept_on_account`]
//! are noted, and a request counts only those its own model can read.
//!
//! This module only remembers. Whether an account may still serve is
//! [`super::select::kept_account`]'s decision, over a pool snapshot. Bounded
//! and in memory only: after a daemon restart nothing is known about the
//! blocks produced before it.

use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};

use super::AccountId;
use crate::proxy::sse::FallbackHop;

/// Blocks remembered; past it the oldest is forgotten first. A conversation
/// then goes by its newer blocks.
const CAPACITY: usize = 65_536;

/// One thinking block, by a hash of its signature (a `redacted_thinking`
/// block's `data`). The signature itself is never kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BlockId(u64);

impl BlockId {
    /// The id of a Messages API content block, when it is signed reasoning.
    fn of_block(block: &serde_json::Value) -> Option<Self> {
        let key = match block.get("type")?.as_str()? {
            "thinking" => "signature",
            "redacted_thinking" => "data",
            _ => return None,
        };
        Self::of_signature(block.get(key)?.as_str()?)
    }

    fn of_signature(signature: &str) -> Option<Self> {
        if signature.is_empty() {
            return None;
        }
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        signature.hash(&mut hasher);
        Some(Self(hasher.finish()))
    }
}

/// The reasoning one request sends back, for a model that can read it only on
/// the account that produced it.
#[derive(Debug, Clone)]
pub struct SentBack {
    /// The requested model's id.
    pub model: &'static str,
    /// The models whose blocks it can read.
    reads: &'static [&'static str],
    /// Every signed block of the request, in order.
    blocks: Vec<BlockId>,
}

impl SentBack {
    /// `None` when `model`'s reasoning is not kept on its account. A body that
    /// is not a Messages request sends nothing back.
    pub fn of_request(model: &str, body: &[u8]) -> Option<Self> {
        let (model, reads) = crate::catalog::claude_reasoning_kept_on_account(model)?;
        let body: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        let messages = body.get("messages").and_then(serde_json::Value::as_array);
        let blocks = messages
            .into_iter()
            .flatten()
            .filter_map(|message| message.get("content")?.as_array())
            .flatten()
            .filter_map(BlockId::of_block)
            .collect();
        Some(Self {
            model,
            reads,
            blocks,
        })
    }
}

/// Reads the blocks worth remembering out of ONE answer, each with the model
/// that produced it. That is the answer's own model until a `fallback` block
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

    fn block(&mut self, block: &serde_json::Value) -> Option<(BlockId, &'static str)> {
        if let Some(hop) = FallbackHop::from_block(block) {
            self.model = None; // unless the hop names a kept model
            self.answered_by(hop.to_model.as_deref());
            return None;
        }
        Some((BlockId::of_block(block)?, self.model?))
    }

    /// The block one SSE event completes: a `signature_delta` carries the
    /// whole signature, and a `redacted_thinking` block starts whole.
    pub fn on_event(&mut self, event: &str) -> Option<(BlockId, &'static str)> {
        const WANTED: [&str; 4] = [
            "signature_delta",
            "redacted_thinking",
            "message_start",
            "fallback",
        ];
        if !WANTED.iter().any(|kind| event.contains(kind)) {
            return None;
        }
        let data = event.lines().find_map(|line| line.strip_prefix("data:"))?;
        let value: serde_json::Value = serde_json::from_str(data.trim()).ok()?;
        match value.get("type")?.as_str()? {
            "message_start" => {
                self.answered_by(value["message"]["model"].as_str());
                None
            }
            "content_block_start" => self.block(value.get("content_block")?),
            "content_block_delta" if value["delta"]["type"] == "signature_delta" => Some((
                BlockId::of_signature(value["delta"]["signature"].as_str()?)?,
                self.model?,
            )),
            _ => None,
        }
    }

    /// The blocks of a whole (non-streamed) answer. Its `model` is the one
    /// that finished the turn; a fallback turn began with the first hop's
    /// `from`.
    pub fn whole(mut self, message: &serde_json::Value) -> Vec<(BlockId, &'static str)> {
        let content = message.get("content").and_then(serde_json::Value::as_array);
        let blocks = || content.into_iter().flatten();
        match blocks().find_map(FallbackHop::from_block) {
            Some(hop) => self.answered_by(hop.from_model.as_deref()),
            None => self.answered_by(message["model"].as_str()),
        }
        blocks().filter_map(|block| self.block(block)).collect()
    }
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
    pub fn produced(&mut self, block: BlockId, model: &'static str, account: &AccountId) {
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

    fn block(signature: &str) -> BlockId {
        BlockId::of_signature(signature).expect("signed")
    }

    /// A request for `model` that sends back one block per signature.
    fn request(model: &str, signatures: &[&str]) -> SentBack {
        let content: Vec<_> = signatures
            .iter()
            .map(|s| json!({"type": "thinking", "thinking": "", "signature": s}))
            .collect();
        let body = json!({"messages": [{"role": "assistant", "content": content}]});
        SentBack::of_request(model, body.to_string().as_bytes()).expect("a kept model")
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
        let sent = SentBack::of_request("opus[1m]", body.as_bytes()).expect("opus");
        assert_eq!(sent.blocks, [block("s1"), block("s2"), block("s3")]);
        assert_eq!(sent.model, OPUS);
        assert!(SentBack::of_request("claude-opus-5-5", body.as_bytes()).is_none());
        let not_json = SentBack::of_request("opus", b"nope").expect("opus");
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
            assert_eq!(answer.on_event(&silent), None, "{silent}");
        }
        assert_eq!(answer.on_event(&signed("s1")), Some((block("s1"), OPUS)));
        let redacted = start(json!({"type": "redacted_thinking", "data": "s2"}));
        assert_eq!(answer.on_event(&redacted), Some((block("s2"), OPUS)));
    }

    /// A refused turn finished by an older model: its blocks are not tied to
    /// an account and must not count for one.
    #[test]
    fn blocks_after_a_fallback_belong_to_the_model_that_took_over() {
        let hop =
            |to: &str| json!({"type": "fallback", "from": {"model": OPUS}, "to": {"model": to}});
        let thinking = |s: &str| json!({"type": "thinking", "thinking": "", "signature": s});
        let mut answer = Answer::to(&request("opus", &[]));
        assert_eq!(answer.on_event(&signed("s1")), Some((block("s1"), OPUS)));
        assert_eq!(answer.on_event(&start(hop("claude-opus-5-5"))), None);
        assert_eq!(answer.on_event(&signed("s2")), None);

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
