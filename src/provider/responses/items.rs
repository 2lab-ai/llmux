//! Correlate Responses item, output and call addresses independently of client delivery.

use super::{AggBlock, BlockKind, BlockState};
use serde_json::Value;

/// One slot per upstream item, even if it never opens a client block. The
/// provider may supply different subsets of these aliases on successive events.
#[derive(Debug, Default)]
struct OutputItem {
    id: Option<String>,
    index: Option<u64>,
    call: Option<String>,
    kind: Option<BlockKind>,
}

#[derive(Debug, PartialEq, Eq)]
enum ArgumentAddress {
    Id(String),
    Index(u64),
}

impl ArgumentAddress {
    fn matches(&self, slot: &OutputItem) -> bool {
        match self {
            Self::Id(id) => slot.id.as_ref() == Some(id),
            Self::Index(index) => slot.index == Some(*index),
        }
    }

    fn missing_from(&self, slot: &OutputItem) -> bool {
        match self {
            Self::Id(_) => slot.id.is_none(),
            Self::Index(_) => slot.index.is_none(),
        }
    }
}

/// A full argument snapshot may arrive under the other half of a sparse
/// address. It cannot create a tool. Only a later explicit link may claim it.
#[derive(Debug)]
struct PendingArguments {
    address: ArgumentAddress,
    /// A later announcement cannot claim an earlier call's arguments.
    slots_at_receipt: usize,
    name: Option<String>,
    arguments: Value,
}

#[derive(Debug, Default)]
pub(super) struct OutputItems {
    slots: Vec<OutputItem>,
    /// Legacy sequential content can omit every address. Never a tool owner.
    active: Option<usize>,
    pending: Vec<PendingArguments>,
}

impl OutputItems {
    fn bind(
        &mut self,
        id: Option<&Value>,
        index: Option<u64>,
        call: Option<&Value>,
        kind: Option<BlockKind>,
        fallback: Option<usize>,
    ) -> Result<usize, &'static str> {
        fn identifier(v: &Value) -> Result<&str, &'static str> {
            v.as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or("invalid output identifier")
        }
        let id = id.map(identifier).transpose()?;
        let call = call.map(identifier).transpose()?;
        let mut matches = self.slots.iter().enumerate().filter(|(_, slot)| {
            (id.is_some() && slot.id.as_deref() == id)
                || (index.is_some() && slot.index == index)
                || (call.is_some() && slot.call.as_deref() == call)
        });
        let found = matches.next().map(|(pos, _)| pos);
        if matches.next().is_some() {
            return Err("conflicting output item identity");
        }
        // A terminal array position is evidence only if the provider already
        // associated it with a call. Never pair two anonymous calls by order.
        if found.is_none()
            && fallback.is_some()
            && index.is_some()
            && kind == Some(BlockKind::ToolUse)
            && self
                .slots
                .iter()
                .filter(|slot| {
                    slot.kind == kind && slot.index.is_none() && (id.is_none() || slot.id.is_none())
                })
                .nth(1)
                .is_some()
        {
            return Err("ambiguous tool arguments");
        }
        let pos = found.or(fallback).unwrap_or_else(|| {
            self.slots.push(OutputItem::default());
            self.slots.len() - 1
        });
        let slot = &mut self.slots[pos];
        if slot.id.as_deref().zip(id).is_some_and(|(a, b)| a != b)
            || slot.index.zip(index).is_some_and(|(a, b)| a != b)
            || slot.call.as_deref().zip(call).is_some_and(|(a, b)| a != b)
        {
            return Err("conflicting output item identity");
        }
        if slot.kind.zip(kind).is_some_and(|(a, b)| a != b) {
            return Err("conflicting output item type");
        }
        if slot.id.is_none() {
            slot.id = id.map(str::to_owned);
        }
        if slot.call.is_none() {
            slot.call = call.map(str::to_owned);
        }
        slot.index = slot.index.or(index);
        slot.kind = slot.kind.or(kind);
        Ok(pos)
    }

    /// A done-only payload can have an index while the announcement has
    /// only an ID (or vice versa). Do not invent a second slot for it.
    pub(super) fn defer_snapshot(
        &mut self,
        value: &Value,
        blocks: &[AggBlock],
    ) -> Result<bool, &'static str> {
        if value.get("call_id").is_some() || value.get("item").is_some() {
            return Ok(false);
        }
        let address = match (value.get("item_id"), value.get("output_index")) {
            (Some(Value::String(id)), None) if !id.trim().is_empty() => {
                ArgumentAddress::Id(id.clone())
            }
            (None, Some(index)) => {
                ArgumentAddress::Index(index.as_u64().ok_or("invalid output index")?)
            }
            _ => return Ok(false),
        };
        if self.slots.iter().any(|slot| address.matches(slot)) {
            return Ok(false);
        }
        let arguments = &value["arguments"];
        let name = value
            .get("name")
            .map(|n| n.as_str().ok_or("invalid tool name"))
            .transpose()?;
        if !arguments.is_string()
            || !blocks.iter().any(|b| {
                b.kind == BlockKind::ToolUse
                    && b.state == BlockState::Open
                    && address.missing_from(&self.slots[b.item])
                    && name.is_none_or(|n| n == b.tool_name)
            })
        {
            return Err("arguments for unknown tool");
        }
        if let Some(old) = self.pending.iter().find(|p| p.address == address) {
            if old.arguments != *arguments || old.name.as_deref() != name {
                return Err("conflicting output snapshot");
            }
        } else {
            // Each announced call can owe at most one ID and one index.
            if self.pending.len() >= blocks.len().saturating_mul(2) {
                return Err("too many unlinked tool snapshots");
            }
            self.pending.push(PendingArguments {
                address,
                slots_at_receipt: self.slots.len(),
                name: name.map(str::to_owned),
                arguments: arguments.clone(),
            });
        }
        Ok(true)
    }

    pub(super) fn resolve_snapshots(
        &mut self,
        id: usize,
        blocks: &mut [AggBlock],
    ) -> Result<(), &'static str> {
        let slot = &self.slots[id];
        while let Some(i) = self.pending.iter().position(|p| p.address.matches(slot)) {
            let snapshot = self.pending.swap_remove(i);
            let block = blocks
                .iter_mut()
                .find(|b| b.item == id && b.kind == BlockKind::ToolUse)
                .ok_or("arguments for unknown tool")?;
            if id >= snapshot.slots_at_receipt
                || snapshot.name.is_some_and(|n| n != block.tool_name)
            {
                return Err("conflicting tool identity");
            }
            block.append(&snapshot.arguments, true)?;
        }
        Ok(())
    }

    /// A nullable call field on a message or summary is not a tool address.
    /// Never relax identity checks on a tool or a snapshot with omitted type.
    fn call_id(kind: Option<BlockKind>, call: Option<&Value>) -> Option<&Value> {
        call.filter(|v| {
            !v.is_null() || !matches!(kind, Some(BlockKind::Text | BlockKind::Thinking))
        })
    }

    pub(super) fn terminal(&mut self, item: &Value, index: usize) -> Result<usize, &'static str> {
        let kind = BlockKind::from_item(item);
        // The final array may omit ignored output or hidden reasoning. Match
        // the next anonymous item of this kind, not the next visible block.
        let legacy = kind.and_then(|kind| {
            self.slots.iter().position(|slot| {
                slot.kind == Some(kind) && slot.id.is_none() && slot.index.is_none()
            })
        });
        self.bind(
            item.get("id"),
            Some(index as u64),
            Self::call_id(kind, item.get("call_id")),
            kind,
            legacy,
        )
    }

    /// An unaddressed tool frame is meaningful only if it has exactly one
    /// possible owner. In particular, a pending tool need not have a wire slot.
    fn unaddressed_tool(blocks: &[AggBlock]) -> Result<usize, &'static str> {
        let mut open = blocks
            .iter()
            .filter(|b| b.kind == BlockKind::ToolUse && b.state == BlockState::Open);
        let block = open.next().ok_or("arguments for unknown tool")?;
        if open.next().is_some() {
            return Err("ambiguous tool arguments");
        }
        Ok(block.item)
    }

    pub(super) fn event(
        &mut self,
        blocks: &[AggBlock],
        ty: &str,
        value: &Value,
        kind: Option<BlockKind>,
    ) -> Result<usize, &'static str> {
        let item = &value["item"];
        let index = value
            .get("output_index")
            .map(|i| i.as_u64().ok_or("invalid output index"))
            .transpose()?;
        let alias = |outer, inner| match (value.get(outer), item.get(inner)) {
            (Some(a), Some(b)) if a != b => Err("conflicting output item identity"),
            (a, b) => Ok(a.or(b)),
        };
        let id = alias("item_id", "id")?;
        let kind = kind.or_else(|| BlockKind::from_item(item));
        let call = Self::call_id(kind, alias("call_id", "call_id")?);
        let added = ty == "response.output_item.added";
        let done = ty == "response.output_item.done";
        // An ignored item may have addresses to validate, but it must not
        // borrow or displace the active anonymous message.
        if kind.is_none() && item["type"].is_string() {
            return self.bind(id, index, call, None, None);
        }
        let fallback = if added || id.is_some() || index.is_some() || call.is_some() {
            None
        } else if kind == Some(BlockKind::ToolUse) || item.get("arguments").is_some() {
            Some(Self::unaddressed_tool(blocks)?)
        } else {
            self.active.filter(|&pos| {
                let active = self.slots[pos].kind;
                active != Some(BlockKind::ToolUse) && (kind.is_none() || active == kind)
            })
        };
        let pos = self.bind(id, index, call, kind, fallback)?;
        if done {
            if self.active == Some(pos) {
                self.active = None;
            }
        } else if added || kind != Some(BlockKind::ToolUse) {
            self.active = Some(pos);
        }
        Ok(pos)
    }

    pub(super) fn kind(&self, id: usize) -> Option<BlockKind> {
        self.slots[id].kind
    }

    pub(super) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }
}
