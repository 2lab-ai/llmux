//! Correlate Responses item, output and call addresses independently of client delivery.

use super::{AggBlock, BlockKind, BlockState};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};

/// Keep the wire type even for ignored items: they occupy addresses but cannot
/// become a different type of output (in particular, an executable call).
#[derive(Debug, Clone, PartialEq, Eq)]
enum ItemType {
    Block(BlockKind),
    Ignored(String),
}

impl ItemType {
    fn parse(value: &Value) -> Result<Self, &'static str> {
        match value.as_str() {
            Some("function_call") => Ok(Self::Block(BlockKind::ToolUse)),
            Some("message") => Ok(Self::Block(BlockKind::Text)),
            Some("reasoning") => Ok(Self::Block(BlockKind::Thinking)),
            Some(ty) if !ty.trim().is_empty() => Ok(Self::Ignored(ty.to_owned())),
            _ => Err("invalid output item type"),
        }
    }
}

#[derive(Debug, Clone)]
struct OutputItem {
    id: Option<String>,
    index: Option<u64>,
    call: Option<String>,
    ty: Option<ItemType>,
}

impl OutputItem {
    fn parse(outer: &Value, item: &Value, kind: Option<BlockKind>) -> Result<Self, &'static str> {
        fn alias<'a>(
            a: Option<&'a Value>,
            b: Option<&'a Value>,
        ) -> Result<Option<&'a Value>, &'static str> {
            match (a, b) {
                (Some(a), Some(b)) if a != b => Err("conflicting output item identity"),
                (a, b) => Ok(a.or(b)),
            }
        }
        fn identifier(v: &Value) -> Result<String, &'static str> {
            v.as_str()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .ok_or("invalid output identifier")
        }
        let id = alias(
            outer.get("item_id"),
            alias(item.get("id"), item.get("item_id"))?,
        )?;
        let index = alias(outer.get("output_index"), item.get("output_index"))?;
        let call = alias(outer.get("call_id"), item.get("call_id"))?;
        let ty = item.get("type").map(ItemType::parse).transpose()?;
        let implied = kind.map(ItemType::Block);
        if ty.is_some() && implied.is_some() && ty != implied {
            return Err("conflicting output item type");
        }
        let ty = ty.or(implied);
        // A nullable call field on a message or summary isn't a tool address.
        let call = call.filter(|v| {
            !v.is_null()
                || !matches!(
                    ty,
                    Some(ItemType::Block(BlockKind::Text | BlockKind::Thinking))
                )
        });
        Ok(Self {
            id: id.map(identifier).transpose()?,
            index: index
                .map(|i| i.as_u64().ok_or("invalid output index"))
                .transpose()?,
            call: call.map(identifier).transpose()?,
            ty,
        })
    }

    fn kind(&self) -> Option<BlockKind> {
        match self.ty {
            Some(ItemType::Block(kind)) => Some(kind),
            _ => None,
        }
    }

    fn anonymous(&self) -> bool {
        self.id.is_none() && self.index.is_none() && self.call.is_none()
    }

    /// Do they share an address? xAI gives all reasoning of an answer one id:
    /// at another place it names another item. A call must not do that.
    fn overlaps(&self, other: &Self) -> bool {
        let apart = (other.ty.is_none() || self.ty == other.ty)
            && self.kind() != Some(BlockKind::ToolUse)
            && self.index.zip(other.index).is_some_and(|(a, b)| a != b);
        (self.id.is_some() && self.id == other.id && !apart)
            || (self.index.is_some() && self.index == other.index)
            || (self.call.is_some() && self.call == other.call)
    }

    fn check(&self, other: &Self) -> Result<(), &'static str> {
        fn conflicts<T: PartialEq>(a: &Option<T>, b: &Option<T>) -> bool {
            a.as_ref().zip(b.as_ref()).is_some_and(|(a, b)| a != b)
        }
        if conflicts(&self.id, &other.id)
            || conflicts(&self.index, &other.index)
            || conflicts(&self.call, &other.call)
        {
            return Err("conflicting output item identity");
        }
        if conflicts(&self.ty, &other.ty) {
            return Err("conflicting output item type");
        }
        Ok(())
    }

    fn merge(&mut self, other: Self) -> Result<(), &'static str> {
        self.check(&other)?;
        self.id = self.id.take().or(other.id);
        self.index = self.index.or(other.index);
        self.call = self.call.take().or(other.call);
        self.ty = self.ty.take().or(other.ty);
        Ok(())
    }
}

/// A delta under a missing alias can precede another delta under a known one.
/// Until the bridge arrives, queue both, in receipt order, including any close.
#[derive(Debug, PartialEq, Eq)]
enum Target {
    Item(usize),
    Alias(usize),
    /// Replay earlier closes before choosing the sole open call. A later
    /// announcement cannot claim bytes that arrived before it existed.
    Sequential {
        slots_at_receipt: usize,
        name: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolData {
    Item { added: bool },
    Delta,
    Snapshot,
}

impl ToolData {
    fn apply(self, block: &mut AggBlock, data: &Value) -> Result<(), &'static str> {
        match self {
            Self::Item { added } => block.apply_tool_item(data, added),
            Self::Delta | Self::Snapshot => block.append(data, self == Self::Snapshot),
        }
    }
}

#[derive(Debug)]
struct MissingAlias {
    address: OutputItem,
    slots_at_receipt: usize,
    name: Option<String>,
}

#[derive(Debug, Default)]
struct PendingArguments {
    aliases: Vec<MissingAlias>,
    writes: Vec<(Target, ToolData, Value)>,
}

impl PendingArguments {
    fn queue(
        &mut self,
        target: Target,
        action: ToolData,
        data: &Value,
    ) -> Result<(), &'static str> {
        if !matches!(action, ToolData::Item { .. }) && !data.is_string() {
            return Err("expected a string output payload");
        }
        if let Some((prev, kind, payload)) = self.writes.last_mut() {
            if *prev == target && *kind == action {
                if let (ToolData::Delta, Value::String(bytes), Value::String(more)) =
                    (action, &mut *payload, data)
                {
                    bytes.push_str(more);
                    return Ok(());
                }
                if payload == data {
                    return Ok(());
                }
            }
        }
        self.writes.push((target, action, data.clone()));
        Ok(())
    }

    fn defer(
        &mut self,
        address: OutputItem,
        slots: &[OutputItem],
        blocks: &[AggBlock],
        value: &Value,
        action: ToolData,
    ) -> Result<(), &'static str> {
        let name = value
            .get("name")
            .map(|n| n.as_str().ok_or("invalid tool name"))
            .transpose()?;
        if address.call.is_some()
            || !blocks.iter().any(|b| {
                b.kind == BlockKind::ToolUse
                    && (b.state == BlockState::Open || action == ToolData::Snapshot)
                    && address.check(&slots[b.item]).is_ok()
                    && name.is_none_or(|n| n == b.tool_name)
            })
        {
            return Err("arguments for unknown tool");
        }
        // One frame can link an independently buffered ID and index. Keep
        // both queue keys stable; from now on either alias resolves both.
        let mut linked = None;
        for (key, alias) in self.aliases.iter_mut().enumerate() {
            if !alias.address.overlaps(&address) {
                continue;
            }
            alias.address.merge(address.clone())?;
            if name.zip(alias.name.as_deref()).is_some_and(|(a, b)| a != b) {
                return Err("conflicting tool identity");
            }
            if alias.name.is_none() {
                alias.name = name.map(str::to_owned);
            }
            linked = Some(key);
        }
        let key = if let Some(key) = linked {
            key
        } else {
            // An announced call can owe at most an ID and an index.
            if self.aliases.len() >= slots.len().saturating_mul(2) {
                return Err("too many unlinked tool addresses");
            }
            self.aliases.push(MissingAlias {
                address,
                slots_at_receipt: slots.len(),
                name: name.map(str::to_owned),
            });
            self.aliases.len() - 1
        };
        let data = if action == ToolData::Delta {
            &value["delta"]
        } else {
            &value["arguments"]
        };
        self.queue(Target::Alias(key), action, data)
    }
}

/// A delta or snapshot under the other half of an address can also be a
/// separate message. Keep its position until a bridge identifies the writer.
#[derive(Debug)]
pub(super) struct TextWrite {
    pub received: u64,
    address: OutputItem,
    pub part: u64,
    pub data: TextData,
}

impl TextWrite {
    fn snapshot(&self) -> Option<&str> {
        self.snapshot_at(self.part)
    }

    fn snapshot_at(&self, part: u64) -> Option<&str> {
        match &self.data {
            TextData::ItemDone(v) => v["content"][part as usize]["text"].as_str(),
            TextData::Snapshot(v) | TextData::PartDone(v) if self.part == part => v.as_str(),
            _ => None,
        }
    }

    /// Check one possible link without changing the slot or copying its body.
    /// Both groups are in receipt order. A late announcement verifies a
    /// prefix, not a second copy of bytes that arrived under the other alias.
    fn fits(
        text: &str,
        block: Option<&AggBlock>,
        part: u64,
        mut left: &[&Self],
        mut right: &[&Self],
    ) -> bool {
        let mut announced = block.and_then(|b| b.announced_bytes);
        let Some(mut suffix) = text.strip_prefix(block.map_or("", |b| b.text.as_str())) else {
            return false;
        };
        loop {
            let write = match (left.split_first(), right.split_first()) {
                (Some((a, tail)), b) if b.is_none_or(|(b, _)| a.received < b.received) => {
                    left = tail;
                    *a
                }
                (_, Some((b, tail))) => {
                    right = tail;
                    *b
                }
                _ => break,
            };
            if write.part != part {
                continue;
            }
            let bytes = match &write.data {
                TextData::Delta(bytes) => bytes.as_str(),
                TextData::Announcement(value) => {
                    let Some(prefix) = value.as_str() else {
                        return false;
                    };
                    let current = &text[..text.len() - suffix.len()];
                    let Ok(seed) = AggBlock::seeds_prefix(current, announced, prefix) else {
                        return false;
                    };
                    announced = Some(prefix.len());
                    if !seed {
                        continue;
                    }
                    prefix
                }
                _ => {
                    if let Some(snapshot) = write.snapshot() {
                        if text != snapshot {
                            return false;
                        }
                        suffix = "";
                    }
                    continue;
                }
            };
            let Some(tail) = suffix.strip_prefix(bytes) else {
                return false;
            };
            suffix = tail;
        }
        true
    }
}

#[derive(Debug)]
pub(super) enum TextData {
    Announcement(Value),
    Delta(String),
    Snapshot(Value),
    PartDone(Value),
    ItemDone(Value),
}

/// Before the last address is bound, the other alias may still supply bytes
/// between known deltas. Rule out impossible matches now; replay validates
/// the exact concatenation after binding. Never use text to match calls.
#[derive(Default)]
struct TextEvidence<'a> {
    prefix: &'a str,
    writes: Vec<&'a TextWrite>,
}

impl TextEvidence<'_> {
    fn matches(&self, part: u64, text: &str) -> bool {
        let Some(mut rest) = text.strip_prefix(self.prefix) else {
            return false;
        };
        for write in &self.writes {
            match &write.data {
                TextData::Announcement(value) => {
                    let Some(tail) = value.as_str().and_then(|p| text.strip_prefix(p)) else {
                        return false;
                    };
                    if tail.len() < rest.len() {
                        rest = tail;
                    }
                }
                TextData::Delta(bytes) => {
                    let Some((_, tail)) = rest.split_once(bytes.as_str()) else {
                        return false;
                    };
                    rest = tail;
                }
                _ if write.snapshot_at(part).is_some_and(|s| s != text) => return false,
                _ => {}
            }
        }
        true
    }
}

#[derive(Default)]
struct TextParts<'a>(HashMap<u64, TextEvidence<'a>>);

impl TextParts<'_> {
    fn matches(&self, snapshot: &Value) -> bool {
        let Some(parts) = snapshot["content"].as_array() else {
            return true;
        };
        // An empty close supplies no new bytes. An explicit empty text
        // snapshot, on the other hand, still has to agree with the prefix.
        parts.is_empty()
            || self.0.iter().all(|(&index, evidence)| {
                parts
                    .get(index as usize)
                    .and_then(|p| p["text"].as_str())
                    .is_some_and(|text| evidence.matches(index, text))
            })
    }
}

#[derive(Debug, Default)]
pub(super) struct OutputItems {
    slots: Vec<OutputItem>,
    /// Unaddressed message text and reasoning can interleave. Neither owns tools.
    active_text: Option<usize>,
    active_summary: Option<usize>,
    last_anonymous_close: Option<[u8; 32]>,
    pending: PendingArguments,
    text: Vec<TextWrite>,
}

impl OutputItems {
    /// An explicit address is authoritative. If several are supplied they
    /// must agree, both with each other and with every previously bound alias.
    fn lookup(&self, address: &OutputItem) -> Result<Option<usize>, &'static str> {
        if address.kind() != Some(BlockKind::Text) {
            for delta in &self.text {
                if delta.address.overlaps(address) {
                    delta.address.check(address)?;
                }
            }
        }
        let mut matches = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.overlaps(address));
        let Some((pos, slot)) = matches.next() else {
            return Ok(None);
        };
        if matches.next().is_some() {
            return Err("conflicting output item identity");
        }
        slot.check(address)?;
        Ok(Some(pos))
    }

    fn bind(&mut self, address: OutputItem, owner: Option<usize>) -> Result<usize, &'static str> {
        if let Some(pos) = owner {
            self.slots[pos].merge(address)?;
            Ok(pos)
        } else {
            self.slots.push(address);
            Ok(self.slots.len() - 1)
        }
    }

    pub(super) fn tool_data(
        &mut self,
        block: &mut AggBlock,
        action: ToolData,
        data: &Value,
    ) -> Result<(), &'static str> {
        if self.has_pending() {
            self.pending.queue(Target::Item(block.item), action, data)
        } else {
            action.apply(block, data)
        }
    }

    /// Only the output cap may drop a queue that cannot affect a completed
    /// call. A missing link must not hide a contradictory retry or claim a
    /// later call. Do not replay any of these bytes into another item.
    pub(super) fn discard_unfinished(&mut self, blocks: &[AggBlock]) -> bool {
        for alias in &self.pending.aliases {
            let Ok(bound) = self.lookup(&alias.address) else {
                return false;
            };
            let mut candidate = false;
            for b in blocks.iter().filter(|b| {
                b.kind == BlockKind::ToolUse
                    && b.item < alias.slots_at_receipt
                    && bound.is_none_or(|id| b.item == id)
                    && alias.address.check(&self.slots[b.item]).is_ok()
                    && alias.name.as_ref().is_none_or(|n| n == &b.tool_name)
            }) {
                if b.state == BlockState::Done {
                    return false;
                }
                candidate = true;
            }
            if !candidate {
                return false;
            }
        }
        for (target, action, data) in &self.pending.writes {
            if let Target::Item(id) = target {
                if blocks
                    .iter()
                    .any(|b| b.item == *id && b.state == BlockState::Done)
                {
                    return false;
                }
            }
            if *action == (ToolData::Item { added: false })
                && data.get("status").is_some_and(|s| s != "incomplete")
            {
                return false;
            }
        }
        self.pending = PendingArguments::default();
        true
    }

    pub(super) fn resolve_pending(&mut self, blocks: &mut [AggBlock]) -> Result<(), &'static str> {
        if !self.has_pending() {
            return Ok(());
        }
        let mut owners = Vec::with_capacity(self.pending.aliases.len());
        for alias in &self.pending.aliases {
            let Some(id) = self.lookup(&alias.address)? else {
                return Ok(());
            };
            // A later announcement cannot claim an earlier call's data.
            if id >= alias.slots_at_receipt
                || !blocks
                    .iter()
                    .any(|b| b.item == id && alias.name.as_ref().is_none_or(|n| n == &b.tool_name))
            {
                return Err("conflicting tool identity");
            }
            owners.push(id);
        }
        for (alias, &owner) in self.pending.aliases.drain(..).zip(&owners) {
            self.slots[owner].merge(alias.address)?;
        }
        for (target, action, data) in self.pending.writes.drain(..) {
            let id = match target {
                Target::Item(id) => id,
                Target::Alias(i) => owners[i],
                Target::Sequential {
                    slots_at_receipt,
                    ref name,
                } => {
                    let owner = Self::unaddressed_tool(blocks, true, slots_at_receipt)?;
                    if name.as_ref().is_some_and(|n| n != &owner.tool_name) {
                        return Err("conflicting tool identity");
                    }
                    owner.item
                }
            };
            let block = blocks
                .iter_mut()
                .find(|b| b.item == id && b.kind == BlockKind::ToolUse)
                .ok_or("arguments for unknown tool")?;
            action.apply(block, &data)?;
        }
        Ok(())
    }

    /// Build the same prefix evidence for both layout checks. An announcement
    /// reserves a slot immediately, even when its bytes must wait for a link.
    fn prefixes<'a>(&'a self, blocks: &'a [AggBlock]) -> Result<Vec<TextParts<'a>>, &'static str> {
        let mut prefixes: Vec<_> = self.slots.iter().map(|_| TextParts::default()).collect();
        for block in blocks {
            if let Some(part) = block.part.filter(|_| !block.text.is_empty()) {
                prefixes[block.item].0.entry(part).or_default().prefix = &block.text;
            }
        }
        for write in &self.text {
            let Some(id) = self.lookup(&write.address)? else {
                continue;
            };
            let parts = &mut prefixes[id].0;
            if let TextData::ItemDone(item) = &write.data {
                // An item close covers the entire message, not just part zero.
                if let Some(content) = item["content"].as_array() {
                    for (i, part) in content.iter().enumerate() {
                        if part["type"] == "output_text" {
                            parts.entry(i as u64).or_default().writes.push(write);
                        }
                    }
                }
            } else {
                parts.entry(write.part).or_default().writes.push(write);
            }
        }
        Ok(prefixes)
    }

    /// A full legacy array may bridge a missing index, but only after verifying
    /// a one-to-one layout against *all* streamed items (including hidden ones).
    /// A new tool identity is never evidence that this layout is full.
    fn full_layout(
        &self,
        batch: &[OutputItem],
        owners: &[Option<usize>],
        output: &[Value],
        prefixes: &[TextParts<'_>],
    ) -> Option<Vec<usize>> {
        if batch.len() != self.slots.len() {
            return None;
        }
        let mut layout = vec![None; batch.len()];
        let mut unmatched_tool = false;
        for (pos, slot) in self.slots.iter().enumerate() {
            let i = slot.index.unwrap_or(pos as u64) as usize;
            let item = batch.get(i)?;
            if layout[i].is_some()
                || item.index.is_some_and(|idx| idx != i as u64)
                || slot.check(item).is_err()
                || owners[i].is_some_and(|owner| owner != pos)
            {
                return None;
            }
            if owners[i].is_none() {
                if item.ty != slot.ty
                    || (slot.kind() == Some(BlockKind::Text) && !prefixes[pos].matches(&output[i]))
                {
                    return None;
                }
                // An indexed, typed legacy entry can fill one remaining hole.
                // Two unaddressed tool snapshots could be permuted silently.
                if slot.kind() == Some(BlockKind::ToolUse) {
                    if unmatched_tool || slot.index.is_none() || !item.anonymous() {
                        return None;
                    }
                    unmatched_tool = true;
                } else if slot.index.is_none() && !slot.anonymous() {
                    return None;
                }
            }
            layout[i] = Some(pos);
        }
        layout.into_iter().collect()
    }

    /// Match a terminal snapshot without relying on its offset. Reserve all
    /// explicit matches first so an anonymous message cannot steal a later one.
    fn legacy_content(
        &self,
        item: &OutputItem,
        snapshot: &Value,
        prefixes: &[TextParts<'_>],
        reserved: &[bool],
    ) -> Result<Option<usize>, &'static str> {
        if !matches!(item.kind(), Some(BlockKind::Text | BlockKind::Thinking)) {
            return Ok(None);
        }
        let mut owner = None;
        let mut compatible = false;
        for (pos, slot) in self.slots.iter().enumerate() {
            if reserved[pos] || slot.ty != item.ty || slot.check(item).is_err() {
                continue;
            }
            compatible = true;
            if !prefixes[pos].matches(snapshot) {
                continue;
            }
            if owner.replace(pos).is_some() {
                return Err("ambiguous output item");
            }
        }
        if compatible && owner.is_none() {
            return Err("conflicting output snapshot");
        }
        Ok(owner)
    }

    /// A compact batch may omit a parallel call altogether. A bare call ID
    /// alone can't corroborate entirely new input for one of two otherwise
    /// indistinguishable indexed calls. Require an item address or prior data.
    fn check_partial_tool(
        &self,
        item: &OutputItem,
        pos: usize,
        blocks: &[AggBlock],
        reserved: &[bool],
    ) -> Result<(), &'static str> {
        if item.id.is_some() || item.index.is_some() || self.slots[pos].index.is_none() {
            return Ok(());
        }
        let needs_input = |b: &&AggBlock| {
            b.kind == BlockKind::ToolUse
                && matches!(b.state, BlockState::Open | BlockState::AwaitingInput)
                && !b.snapshot
                && b.tool_args.is_empty()
        };
        if let Some(tool) = blocks.iter().filter(needs_input).find(|b| b.item == pos) {
            if blocks.iter().filter(needs_input).any(|b| {
                !reserved[b.item]
                    && self.slots[b.item].index.is_some()
                    && b.tool_name == tool.tool_name
            }) {
                return Err("ambiguous tool arguments");
            }
        }
        Ok(())
    }

    pub(super) fn terminal(
        &mut self,
        output: &[Value],
        blocks: &[AggBlock],
        capped: bool,
    ) -> Result<Vec<usize>, &'static str> {
        let mut batch: Vec<_> = output
            .iter()
            .map(|item| OutputItem::parse(&Value::Null, item, None))
            .collect::<Result<_, _>>()?;
        // The last event has no indexes, but lists the items by them. So do
        // the entries with one id.
        let named = |slot: &OutputItem| Some((slot.index?, slot.id.clone()?));
        let mut known: Vec<_> = self.slots.iter().filter_map(named).collect();
        known.sort_unstable();
        let mut places: HashMap<String, VecDeque<u64>> = HashMap::new();
        for (index, id) in known {
            places.entry(id).or_default().push_back(index);
        }
        for entry in &mut batch {
            let same = entry.id.as_ref().and_then(|id| places.get_mut(id));
            entry.index = entry.index.or(same.and_then(VecDeque::pop_front));
        }
        let mut owners: Vec<_> = batch
            .iter()
            .map(|a| self.lookup(a))
            .collect::<Result<_, _>>()?;
        let prefixes = self.prefixes(blocks)?;
        if let Some(layout) = self.full_layout(&batch, &owners, output, &prefixes) {
            for (i, pos) in layout.into_iter().enumerate() {
                // A verified offset can locate a legacy repeat, but cannot
                // authorize new input or finish a prefix without an address.
                if owners[i].is_none() && self.kind(pos) == Some(BlockKind::ToolUse) {
                    let prior = blocks
                        .iter()
                        .find(|b| b.item == pos && b.has_complete_input());
                    if prior.is_none_or(|b| output[i]["arguments"].as_str() != Some(&b.tool_args)) {
                        return Err("unaddressed tool completion");
                    }
                }
                // A compact message batch does not prove that a deferred
                // text index is the array offset. Preserve physical aliases.
                if self.kind(pos) != Some(BlockKind::Text) || self.text.is_empty() {
                    batch[i].index = Some(i as u64);
                }
                owners[i] = Some(pos);
            }
        } else {
            let mut reserved = vec![false; self.slots.len()];
            for &pos in owners.iter().flatten() {
                reserved[pos] = true;
            }
            for ((item, owner), snapshot) in batch.iter().zip(&mut owners).zip(output) {
                if let Some(pos) = *owner {
                    // Only new executable input needs corroboration. Still
                    // validate every identity, including discarded cap entries.
                    if snapshot.get("arguments").is_some()
                        && (!capped || snapshot["status"] == "completed")
                    {
                        self.check_partial_tool(item, pos, blocks, &reserved)?;
                    }
                } else {
                    *owner = self.legacy_content(item, snapshot, &prefixes, &reserved)?;
                    if let Some(pos) = *owner {
                        reserved[pos] = true;
                    }
                }
            }
        }
        let mut result = Vec::with_capacity(batch.len());
        for (item, owner) in batch.into_iter().zip(owners) {
            // Earlier entries can introduce new aliases, including on a
            // terminal-only call. They must not be reused by a sibling.
            if self.lookup(&item)?.is_some_and(|pos| Some(pos) != owner)
                || owner.is_some_and(|pos| result.contains(&pos))
            {
                return Err("duplicate output item identity");
            }
            result.push(self.bind(item, owner)?);
        }
        self.finish_text(blocks, output, &result)?;
        Ok(result)
    }

    /// A full snapshot may be a retry for an earlier, even confirmed, tool.
    /// Only incremental legacy deltas are restricted to the remaining open call.
    fn unaddressed_tool(
        blocks: &[AggBlock],
        delta: bool,
        slots_at_receipt: usize,
    ) -> Result<&AggBlock, &'static str> {
        let mut candidates = blocks.iter().filter(|b| {
            b.item < slots_at_receipt
                && b.kind == BlockKind::ToolUse
                && (!delta || b.state == BlockState::Open)
        });
        let block = candidates.next().ok_or("arguments for unknown tool")?;
        if candidates.next().is_some() {
            return Err("ambiguous tool arguments");
        }
        Ok(block)
    }

    pub(super) fn text_before(&self, received: u64) -> bool {
        self.text.first().is_some_and(|w| w.received < received)
    }

    fn defer_text(
        &mut self,
        received: u64,
        address: OutputItem,
        ty: &str,
        value: &Value,
    ) -> Result<(), &'static str> {
        let part = super::ResponsesSseConverter::part_index(value);
        let data = match ty {
            "response.output_item.done" => TextData::ItemDone(value["item"].clone()),
            "response.content_part.done" => TextData::PartDone(value["part"]["text"].clone()),
            "response.output_text.done" => TextData::Snapshot(value["text"].clone()),
            _ => {
                let bytes = value["delta"]
                    .as_str()
                    .ok_or("expected a string output payload")?;
                if let Some(last) = self.text.last_mut() {
                    if last.part == part && last.address.overlaps(&address) {
                        if let TextData::Delta(s) = &mut last.data {
                            last.address.merge(address)?;
                            s.push_str(bytes);
                            return Ok(());
                        }
                    }
                }
                TextData::Delta(bytes.to_owned())
            }
        };
        self.queue_text(TextWrite {
            received,
            address,
            part,
            data,
        })
    }

    fn queue_text(&mut self, write: TextWrite) -> Result<(), &'static str> {
        if self.text.len() >= 4096 {
            return Err("too many unresolved message fragments");
        }
        self.text.push(write);
        Ok(())
    }

    /// The slot exists, but a write under the complementary address may
    /// precede it. Never seed its prefix or drain its queue ahead of that write.
    fn awaiting_link(&self, id: usize) -> bool {
        let slot = &self.slots[id];
        !slot.anonymous()
            && self
                .text
                .iter()
                .any(|w| !slot.overlaps(&w.address) && slot.check(&w.address).is_ok())
    }

    pub(super) fn announce_text(
        &mut self,
        block: &mut AggBlock,
        received: u64,
        part: u64,
        prefix: &Value,
    ) -> Result<(), &'static str> {
        if !self.awaiting_link(block.item) {
            return block.announce(prefix);
        }
        self.queue_text(TextWrite {
            received,
            address: self.slots[block.item].clone(),
            part,
            data: TextData::Announcement(prefix.clone()),
        })
    }

    /// Without an explicit bridge, the existing prefix plus the queued deltas
    /// must agree with exactly one complete text part. Never use array offsets,
    /// empty announcements or a partial address alone to infer ownership.
    fn finish_text(
        &mut self,
        blocks: &[AggBlock],
        output: &[Value],
        keys: &[usize],
    ) -> Result<(), &'static str> {
        if self.text.is_empty() {
            return Ok(());
        }
        let parts: HashMap<_, _> = blocks.iter().map(|b| ((b.item, b.part), b)).collect();
        let finals: HashMap<_, _> = keys.iter().copied().zip(output).collect();
        // Index queued evidence once. A slot can be known even though its
        // block has not been rendered. Never rescan the queue per slot pair.
        let mut queued = vec![Vec::new(); self.slots.len()];
        for w in &self.text {
            if let Some(id) = self.lookup(&w.address)? {
                self.slots[id].merge(w.address.clone())?;
                queued[id].push(w);
            }
        }
        for write in &self.text {
            if self.lookup(&write.address)?.is_some() {
                continue;
            }
            let part = write.part;
            let address = &write.address;
            let writes: Vec<_> = self
                .text
                .iter()
                .filter(|w| w.address.overlaps(address))
                .collect();
            let reported = writes
                .iter()
                .filter(|w| w.part == part)
                .find_map(|w| w.snapshot());
            let mut owner = None;
            let mut possible = false;
            for (id, slot) in self.slots.iter().enumerate() {
                if address.check(slot).is_err() || slot.kind() != Some(BlockKind::Text) {
                    continue;
                }
                let block = parts.get(&(id, Some(part))).copied();
                let snapshot = finals
                    .get(&id)
                    .and_then(|v| v["content"][part as usize]["text"].as_str())
                    .or_else(|| {
                        queued[id]
                            .iter()
                            .filter(|w| w.part == part)
                            .find_map(|w| w.snapshot())
                    })
                    .or_else(|| block.filter(|b| b.snapshot).map(|b| b.text.as_str()));
                // Two different full snapshots cannot describe the same part.
                if reported.zip(snapshot).is_some_and(|(a, b)| a != b) {
                    continue;
                }
                possible = true;
                let Some(text) = snapshot.or(reported) else {
                    continue;
                };
                if TextWrite::fits(text, block, part, &writes, &queued[id])
                    && owner.replace(id).is_some()
                {
                    return Err("ambiguous output item");
                }
            }
            if let Some(owner) = owner {
                self.slots[owner].merge(address.clone())?;
                continue;
            }
            // A named close can stand beside an empty announcement, but
            // cannot borrow its phase or an unrelated nonempty prefix.
            let standalone = output.is_empty()
                && reported.is_none()
                && address.id.is_some()
                && writes.iter().any(|w| {
                    w.part == part
                        && matches!(&w.data, TextData::ItemDone(item) if item.get("id").is_some())
                })
                && !self.text.iter().any(|w| {
                    matches!(&w.data, TextData::Announcement(v) if v != "")
                        && address.check(&w.address).is_ok()
                })
                && !blocks.iter().any(|b| {
                    b.kind == BlockKind::Text
                        && !b.text.is_empty()
                        && address.check(&self.slots[b.item]).is_ok()
                });
            if possible && !standalone {
                return Err("unlinked text without a matching snapshot");
            }
            self.slots.push(address.clone());
            queued.push(writes);
        }
        Ok(())
    }

    /// A live link drains only that item's writes. The terminal verifies all
    /// remaining aliases first, so replay never invents another output slot.
    pub(super) fn take_text(
        &mut self,
        linked: Option<usize>,
    ) -> Result<Vec<(usize, TextWrite)>, &'static str> {
        let mut ready = Vec::new();
        if linked.is_some_and(|id| self.awaiting_link(id)) {
            return Ok(ready);
        }
        for delta in std::mem::take(&mut self.text) {
            let owner = self.lookup(&delta.address)?;
            if linked.is_some() && owner != linked {
                self.text.push(delta);
                continue;
            }
            let id = owner.ok_or("unlinked text")?;
            // A late start may name just one half of a fully addressed delta.
            // Reserve the other half before a sibling can claim it.
            self.slots[id].merge(delta.address.clone())?;
            ready.push((id, delta));
        }
        Ok(ready)
    }

    /// The first full snapshot can supply a legacy anonymous text item's
    /// address. An existing index and a different stream's ID, however, must
    /// wait for an explicit link, even if their content happens to be equal.
    fn text_owner(
        &self,
        address: &OutputItem,
        blocks: &[AggBlock],
        value: &Value,
    ) -> Result<Option<usize>, &'static str> {
        let part = super::ResponsesSseConverter::part_index(value);
        let Some(snapshot) = value["text"]
            .as_str()
            .or_else(|| value["part"]["text"].as_str())
            .or_else(|| value["item"]["content"][0]["text"].as_str())
        else {
            return Ok(None);
        };
        let mut owners = blocks.iter().filter(|b| {
            b.kind == BlockKind::Text
                && b.part == Some(part)
                && b.state == BlockState::Open
                && self.slots[b.item].anonymous()
                && address.check(&self.slots[b.item]).is_ok()
                && !b.text.is_empty()
                && snapshot.starts_with(&b.text)
        });
        let owner = owners.next().map(|b| b.item);
        if owners.next().is_some() {
            return Err("ambiguous output item");
        }
        Ok(owner)
    }

    pub(super) fn event(
        &mut self,
        blocks: &[AggBlock],
        received: u64,
        ty: &str,
        value: &Value,
        kind: Option<BlockKind>,
    ) -> Result<Option<usize>, &'static str> {
        let item = &value["item"];
        let address = OutputItem::parse(value, item, kind)?;
        let mut owner = self.lookup(&address)?;
        let added = ty == "response.output_item.added";
        let done = ty == "response.output_item.done";
        let ignored = address.ty.is_some() && address.kind().is_none();
        if done && address.anonymous() && address.kind() == Some(BlockKind::Text) {
            // Only consecutive identical, unaddressed item closes are retries.
            // An explicit new start can legitimately repeat the same message.
            use sha2::{Digest as _, Sha256};
            let digest = Sha256::digest(item.to_string()).into();
            if self.last_anonymous_close.replace(digest) == Some(digest) {
                return Ok(None);
            }
        } else {
            self.last_anonymous_close = None;
        }
        if address.anonymous() && !added && !ignored {
            owner = if address.kind() == Some(BlockKind::ToolUse) || item.get("arguments").is_some()
            {
                let delta = ty.ends_with(".delta");
                if delta && self.has_pending() {
                    let name = value
                        .get("name")
                        .map(|n| n.as_str().map(str::to_owned).ok_or("invalid tool name"))
                        .transpose()?;
                    self.pending.queue(
                        Target::Sequential {
                            slots_at_receipt: self.slots.len(),
                            name,
                        },
                        ToolData::Delta,
                        &value["delta"],
                    )?;
                    return Ok(None);
                }
                Some(Self::unaddressed_tool(blocks, delta, self.slots.len())?.item)
            } else {
                match address.kind() {
                    Some(BlockKind::Text) => self.active_text,
                    Some(BlockKind::Thinking) => self.active_summary,
                    _ => match (self.active_text, self.active_summary) {
                        (Some(_), Some(_)) => return Err("ambiguous output item"),
                        (text, summary) => text.or(summary),
                    },
                }
            };
        } else if owner.is_none() && kind == Some(BlockKind::ToolUse) {
            let action = if ty.ends_with(".delta") {
                ToolData::Delta
            } else {
                ToolData::Snapshot
            };
            self.pending
                .defer(address, &self.slots, blocks, value, action)?;
            return Ok(None);
        }
        if !added && address.kind() == Some(BlockKind::Text) && address.call.is_none() {
            if owner.is_none() && !address.anonymous() && !ty.ends_with(".delta") {
                owner = self.text_owner(&address, blocks, value)?;
            }
            let target = owner.map_or(&address, |i| &self.slots[i]);
            let missing_link = owner.is_none()
                && !address.anonymous()
                && blocks.iter().any(|b| {
                    b.kind == BlockKind::Text
                        && b.state == BlockState::Open
                        && address.check(&self.slots[b.item]).is_ok()
                });
            // A later write to the known half may be for this very message.
            // Deliver a real bridge immediately; never reorder unlinked writes.
            let sparse = (address.id.is_none() || address.index.is_none())
                && (target.id.is_none() || target.index.is_none());
            let pending = self
                .text
                .iter()
                .rev()
                .find(|d| d.address.check(target).is_ok());
            if missing_link
                || (sparse && pending.is_some() && (address.anonymous() || !target.anonymous()))
            {
                // A legacy unaddressed write follows the last matching stream
                // fragment, not the slot that was active before it arrived.
                let target = if address.anonymous() {
                    pending.map_or(target, |d| &d.address)
                } else {
                    target
                };
                self.defer_text(received, target.clone(), ty, value)?;
                return Ok(None);
            }
        }
        let pos = self.bind(address, owner)?;
        let active = match self.kind(pos) {
            Some(BlockKind::Text) => &mut self.active_text,
            Some(BlockKind::Thinking) => &mut self.active_summary,
            _ => return Ok(Some(pos)),
        };
        if !done {
            *active = Some(pos);
        } else if *active == Some(pos) {
            *active = None;
        }
        Ok(Some(pos))
    }

    pub(super) fn kind(&self, id: usize) -> Option<BlockKind> {
        self.slots[id].kind()
    }

    pub(super) fn has_pending(&self) -> bool {
        !self.pending.aliases.is_empty()
    }
}
