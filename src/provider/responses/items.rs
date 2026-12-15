//! Correlate Responses item, output and call addresses independently of client delivery.

use super::{AggBlock, BlockKind, BlockState};
use serde_json::Value;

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

    fn overlaps(&self, other: &Self) -> bool {
        (self.id.is_some() && self.id == other.id)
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
    Delta,
    Snapshot,
    Completion,
}

impl ToolData {
    fn apply(self, block: &mut AggBlock, data: &Value) -> Result<(), &'static str> {
        match self {
            Self::Completion => block.finish_tool(data),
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
        if action != ToolData::Completion && !data.is_string() {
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

#[derive(Debug, Default)]
pub(super) struct OutputItems {
    slots: Vec<OutputItem>,
    /// Legacy sequential content can omit every address. Never a tool owner.
    active: Option<usize>,
    pending: PendingArguments,
}

impl OutputItems {
    /// An explicit address is authoritative. If several are supplied they
    /// must agree, both with each other and with every previously bound alias.
    fn lookup(&self, address: &OutputItem) -> Result<Option<usize>, &'static str> {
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

    /// A full legacy array may bridge a missing index, but only after verifying
    /// a one-to-one layout against *all* streamed items (including hidden ones).
    /// A new tool identity is never evidence that this layout is full.
    fn full_layout(&self, batch: &[OutputItem], owners: &[Option<usize>]) -> Option<Vec<usize>> {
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
                if item.ty != slot.ty {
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
        blocks: &[AggBlock],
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
            // A terminal message must extend every previously emitted part.
            // Text can disambiguate content, never a tool's arguments.
            if let Some(parts) = snapshot["content"].as_array() {
                if blocks
                    .iter()
                    .filter(|b| b.item == pos && !b.text.is_empty())
                    .any(|b| {
                        b.part
                            .and_then(|i| parts.get(i as usize))
                            .and_then(|p| p["text"].as_str())
                            .is_none_or(|text| !text.starts_with(&b.text))
                    })
                {
                    continue;
                }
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
                && b.state == BlockState::Open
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
    ) -> Result<Vec<usize>, &'static str> {
        let mut batch: Vec<_> = output
            .iter()
            .map(|item| OutputItem::parse(&Value::Null, item, None))
            .collect::<Result<_, _>>()?;
        let mut owners: Vec<_> = batch
            .iter()
            .map(|a| self.lookup(a))
            .collect::<Result<_, _>>()?;
        if let Some(layout) = self.full_layout(&batch, &owners) {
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
                batch[i].index = Some(i as u64);
                owners[i] = Some(pos);
            }
        } else {
            let mut reserved = vec![false; self.slots.len()];
            for &pos in owners.iter().flatten() {
                reserved[pos] = true;
            }
            for ((item, owner), snapshot) in batch.iter().zip(&mut owners).zip(output) {
                if let Some(pos) = *owner {
                    if snapshot.get("arguments").is_some() {
                        self.check_partial_tool(item, pos, blocks, &reserved)?;
                    }
                } else {
                    *owner = self.legacy_content(item, snapshot, blocks, &reserved)?;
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

    pub(super) fn event(
        &mut self,
        blocks: &[AggBlock],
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
                self.active.filter(|&pos| {
                    let active = self.kind(pos);
                    active != Some(BlockKind::ToolUse)
                        && (address.ty.is_none() || active == address.kind())
                })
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
        let pos = self.bind(address, owner)?;
        if done {
            if self.active == Some(pos) {
                self.active = None;
            }
        } else if !ignored && self.kind(pos) != Some(BlockKind::ToolUse) {
            self.active = Some(pos);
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
