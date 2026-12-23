# Responses compatibility — vertical traces

> The Trace is the Source of Truth (STV). Code behaves as written here; divergence found
> during implementation updates THIS file first (Delta log at bottom). Line refs are
> `feat/responses-compatibility` @ 8df8b1b (pre-change) unless marked *(new)*.

Scope of this unit: two faithfulness gaps in the shared Responses machinery
(`src/provider/responses.rs`), shared by the codex and grok adapters.

- **U1 — counting.** `/v1/messages/count_tokens` under-reports because the estimate
  ignores `tools[]` entirely, and because its char atom counts only string *values*.
- **U2 — terminal output-limit semantics.** An upstream turn that stops on the output
  cap (`response.incomplete`) falls through every match arm and is reported to the
  client as a truncation error instead of a clean `stop_reason: "max_tokens"`.

Other Responses gaps (image blocks dropped, `max_tokens`/`tool_choice` ignored,
thinking blocks not replayed) are out of this unit.

---

## T1 — `POST /v1/messages/count_tokens` on a Responses-backed account

**0. Client surface** — Claude Code calls `count_tokens` before a turn to draw its
context bar. It sends the SAME Anthropic body it is about to POST to `/v1/messages`:
`system`, `messages[]`, and — always, in an agentic session — `tools[]` carrying the
full JSON Schema of every tool. The rendered number is `input_tokens` from the reply.

**1. API entry** — `POST /v1/messages/count_tokens`, proxy client auth as today.
No upstream call: Responses backends have no `count_tokens` equivalent
(`forward.rs:2258-2289`, `translate_count_tokens_response`).

**2. Input** — Anthropic Messages body.

> **Contract boundary.** Under the overall API contract §6, this endpoint VALIDATES:
> malformed JSON and a malformed `messages`/`system`/`tools` structure answer a local
> **HTTP 400**, never a fallback `1`, and an image-bearing body is a 400 (no reliable
> image token estimate exists — base64 must never be counted as characters). That
> validation lives in `validate_request` + the count handler, owned by the request /
> proxy units, NOT here.
>
> `estimate_input_tokens` is the **low-level numeric helper** underneath it: it is
> total-only, infallible, and keeps its `.max(1)` floor so it can never return 0 for a
> validated body. The pre-existing `forward.rs:2274-2276` behavior (parse failure →
> estimate `1` → HTTP 200) is the OLD unit behavior and is superseded by §6; changing
> it is outside this file's boundary.

**3. Layer flow (transformation arrows)** —

```
ctx.body (bytes)
  → serde_json::from_slice::<Value>                      forward.rs:2274
  → responses::estimate_input_tokens(&body)              responses.rs:332
      body.system   → section_chars(system)     (string VALUES only, recursive)
      body.messages → section_chars(messages)   (string VALUES only, recursive)
      body.tools    → serialized_chars(tools)   (new) — FULL serialized JSON
      → (sum / 4).max(1)
  → json!({"input_tokens": estimate})                    forward.rs:2282
```

The `tools` arrow is the unit's change. `section_chars` (responses.rs:313) recurses
into arrays and object *values* and sums `Value::String` lengths — object **keys**,
braces, and non-string scalars contribute 0. For prose (`system`, `messages`) that is
a fair chars/4 proxy. For a JSON Schema it is not: in
`{"type":"object","properties":{"file_path":{"type":"string","description":"…"}}}`
the property NAME `file_path`, the key `properties`, and every brace are real tokens
the model pays for, and `section_chars` counts none of them. A single Claude Code
tool set is tens of thousands of characters of schema, so omitting `tools` entirely
(today) under-reports the prompt by the dominant term.

`serialized_chars(value) = value.to_string().chars().count()` *(new,
responses.rs)* — the compact serde_json rendering, keys and delimiters included. It is
applied to `tools` only: `system`/`messages` keep `section_chars` so this unit does not
move numbers that existing callers and tests already pin
(`codex.rs:1163-1172`). Key ORDER does not affect the count, so the value is stable
whether or not serde_json preserves insertion order.

This stays a heuristic, not a tokenizer. It is exposed as a heuristic: the doc comment
and the `estimate_` prefix both say estimate, and `forward.rs:2277` logs it as
`count_tokens estimate: N`. No exact-tokenizer claim is made anywhere.

**4. Side effects** — none (no upstream call, no config write). `ctx.emit_finished`
records a 200 with no token counts; deliberately not codex-traced
(`forward.rs:2264-2267`).

**5. Error paths** — the helper has none by construction: it is infallible and
total. Every rejection (malformed JSON, malformed section structure, images) is a
local **HTTP 400** raised by the validating layer BEFORE this helper is reached, per
§6 — see the contract boundary in §2. Reaching the helper means the body already
validated, so the only degenerate input left is an empty/section-less body → `1`
(floor).

**6. Output** — helper: `u64 ≥ 1`. Endpoint (owned elsewhere): `200
{"input_tokens": n}` plus `X-Llmux-Token-Count: n`, or a local 400.

**7. Observability** — `=== RESPONSE ({group} count_tokens estimate: {n}) ===` in the
request log (`forward.rs:2277-2279`).

### T1 worked example (hand-derived; the contract test's literals)

```json
{"system":"abcd","messages":[{"role":"user","content":"efghijkl"}],"tools":[{"name":"ls"}]}
```

- `system` → `section_chars` → 4
- `messages` → `section_chars` → `"user"` 4 + `"efghijkl"` 8 = 12
- `tools` → `serialized_chars` → `[{"name":"ls"}]` = 15
- total 31 → `31 / 4` = **7**

Without the tools arrow the same body yields `16 / 4` = 4.

---

## T2 — Upstream turn hits the output cap (`response.incomplete`)

**0. Client surface** — Claude Code shows "response was truncated (max tokens)" and
may offer to continue. It reads `stop_reason` from `message_delta` (streaming) or from
the aggregate Messages document (non-streaming). An `event: error` instead makes the
turn look like a provider failure, and llmux additionally scores it as a provider
failure for scheduling (`forward.rs:2489-2494`, `provider_failure`).

**1. API entry** — no new HTTP entry. This is the SSE boundary
`ResponsesSseConverter::on_event` (responses.rs:761), fed complete upstream events by
`sse::transform_body` (streaming, `forward.rs:2472`) or by the aggregate loop
(`forward.rs:2622-2647`).

**2. Input** — one upstream Responses SSE event. The relevant envelope:

```json
{"type":"response.incomplete","sequence_number":N,
 "response":{"id":"resp_…","object":"response","status":"incomplete",
             "incomplete_details":{"reason":"max_output_tokens"},
             "model":"…","output":[…],
             "usage":{"input_tokens":120,
                      "input_tokens_details":{"cached_tokens":64},
                      "output_tokens":302,
                      "output_tokens_details":{"reasoning_tokens":286},
                      "total_tokens":422}}}
```

The output split is the live grok cap-16 receipt (terminal event
`response.incomplete`, reason `max_output_tokens`, 302 output tokens of which 286 are
reasoning). `output_tokens` is the upstream TOTAL, reasoning included: it is reported
as 302 and never subtracted, clamped to the client's `max_tokens`, or cosmetically
reconciled with the 16-token cap. This is accounting-token bookkeeping only — it is
not a claim about what anyone is billed, nor that reasoning tokens are free.

Validation: `response.incomplete_details.reason` is the discriminator. Absent or
unrecognized → error path (§5), never a synthesized success.

**3. Layer flow (transformation arrows)** —

```
"response.incomplete"                                   responses.rs on_event (new arm)
  → Self::incomplete(out, value.response)               (new)
      response.incomplete_details.reason
        == "max_output_tokens"  → complete(out, response, Some("max_tokens"))
        == <any other str>      → fail(out, "upstream response incomplete: {reason}")
        == absent               → fail(out, "upstream response incomplete: reason missing")

"response.completed"                                    responses.rs:924
  → if response.status == "incomplete" → Self::incomplete(…)   (new guard)
    else                               → complete(out, response, None)   (unchanged)

complete(out, response, forced_stop)                    responses.rs:585 (signature widened)
  response.usage                     → self.raw_usage (verbatim, for the trace)
  usage.input_tokens                 → optional total_input
  usage.input_tokens_details.cached_tokens → reads (bounded by total_input if known)
  usage.input_tokens_details.cache_write_tokens → writes (bounded by remaining prompt if known)
  cache_write_tokens_details.ttl_12h_tokens → extended writes (requires and never exceeds writes)
  total_input − reads − writes       → StreamUsage.input_tokens (unknown without total_input)
  usage.output_tokens                → StreamUsage.output_tokens
  forced_stop                        → stop_reason      ← takes precedence
    else saw_tool_use == true        → "tool_use"
    else                             → "end_turn"
  stop_reason                        → self.stop_reason (read by into_message_json:710)
                                     → message_delta.delta.stop_reason (SSE)
```

The forced stop reason is applied in ONE place (`complete`), so the streamed
`message_delta` and the non-stream aggregate are the same value by construction —
they cannot drift.

Anthropic-side mapping rationale: `max_output_tokens` is exactly Anthropic's
`stop_reason: "max_tokens"` — the turn ended for a known, benign, terminal reason and
the usage it reports is real. `content_filter` (the only other reason OpenAI documents
today) has **no** faithful Anthropic stop_reason; presenting it as a finished turn
would show a censored turn as a complete one, so it takes the error path with the
reason named in the message. Same for any future reason: unknown means error, not
success.

Note the interaction with `max_tokens` dropping (PROV-10, `codex.rs:501-514`): llmux
does not forward the client's `max_tokens` to `/responses`, so `max_output_tokens`
here reflects the BACKEND's output cap, not the client's. That is the only cap the
client can observe on this path — and it stays that way, because a live probe shows
Codex OAuth rejecting the parameter outright
(`400 {"detail":"Unsupported parameter: max_output_tokens"}`). Forwarding the client's
cap is therefore not a fix available on the codex backend; only grok honours it.

**3b. Tool arguments that are not an executable object** — the danger is
`into_message_json` (responses.rs) doing
`serde_json::from_str(&block.tool_args).unwrap_or_else(|_| json!({}))`, which turns a
truncated `{"file_path":"/et` into `{}` — a **syntactically valid, executable tool call
with the arguments erased**. A client that runs it runs the wrong operation. A scalar
or array (`42`, `[1,2]`) is the same class: valid JSON, not a valid Anthropic
`tool_use.input`, which must be an OBJECT.

The correct handling depends on WHY the turn ended, so the rule is split by terminal
reason (contract §9):

| `tool_args` | normal `completed` | `incomplete` / capped |
| --- | --- | --- |
| valid JSON **object** (`{"v":42}`) | `tool_use` with that input — unchanged | preserve completed calls only; a parseable prefix is not completion |
| empty string | `tool_use` with `{}` — a genuinely completed no-arg call, still supported | confirmed no-arg call: `{}`; interrupted or unconfirmed: mark and drop |
| non-empty, unparseable | **protocol error** — `event: error` / aggregate `None` / 502 | block dropped from the aggregate |
| non-empty, parses to a non-object | **protocol error** | block dropped from the aggregate |

**Normal completion is an error, not a drop.** On a turn the upstream itself declares
complete, arguments that do not form an object mean the protocol was violated — nothing
truncated it. Dropping the block there would hand the client a successful-looking
`stop_reason: "tool_use"` turn with the tool silently missing, i.e. a lie about a
finished response. It fails the whole response instead, naming the tool, so both legs
agree (`event: error` on the stream, `None` → 502 on the aggregate).

**Capped completion drops the tool and keeps everything else.** Partial text is
preserved verbatim and `stop_reason: "max_tokens"` still reports why — the turn really
was cut, so a missing tool is the honest rendering, and the client is told to continue
rather than to run anything.

**Confirmation is independent of JSON validity.** A valid `output_item.done`
without `status` is provisional. A successful turn can confirm it. A cap, even
one without `response.output`, keeps only explicitly completed calls. An item
with `status: completed` and valid arguments can finish before the terminal.
An omitted status can preserve Done. An explicit status other than `completed`
(including null) contradicts Done, even on a retry or cap. Validate repeated
arguments too. Fail before releasing buffered calls; previously delivered
stops cannot be taken back. A missing `type` cannot bypass the cap rule.
Item and call identifiers must agree. Unaddressed argument data cannot choose
between parallel calls.

**Claude Code:** `translate_converter` enables confirmed-only delivery for
Messages requests from `claude-cli/`, including rerouted helpers. Hold the
start until confirmation. On a cap, close any open text or thinking block,
remove unconfirmed calls, then drain the remaining blocks in order. Only
announced calls appear in the streamed review result. With a scripted stream,
Claude Code 2.1.347 returned a tool validation error for a malformed placeholder;
withholding the announcement avoids that attempt entirely.

**Other streaming clients:** retain incremental argument delivery. An interrupted
block can already be on the wire. `mark_interrupted_tools` appends `{` to an
empty or parseable buffer before flushing it, including buffered siblings.
A parser must reject that JSON rather than attempt the tool. The aggregate
drops those calls; both modes return `max_tokens`.

**4. Side effects** — `self.finished = true`, `self.stop_reason`, `self.usage`,
`self.cached_input_tokens`, `self.raw_usage` set exactly as on the completed path.
Downstream: `converter.usage()` feeds `state.totals.record`
(`forward.rs:2495`, `forward.rs:2649-2651`) — a capped turn records its full upstream
`output_tokens`, reasoning included (accounting bookkeeping, not a billing claim).
`converter.error_message()` stays `None`, so `provider_failure`
(`forward.rs:2489`) does NOT mark the account as failing for a cap hit.

**5. Error paths** —

| Condition | Emitted | `error_message()` | aggregate |
| --- | --- | --- | --- |
| reason `max_output_tokens` | `message_delta`(`max_tokens`) + `message_stop` | `None` | `Some` |
| reason `content_filter` / any other | `event: error`, `api_error`, message names the reason | `Some(msg)` | `None` |
| `incomplete_details` / `reason` absent | `event: error`, `…: reason missing` | `Some(msg)` | `None` |
| normal `completed`, tool args not an object | `event: error`, message names the tool | `Some(msg)` | `None` |
| already `finished` (error arrived first) | nothing (existing guard, responses.rs:586/570) | unchanged | unchanged |

Error legs produce no `message_delta`/`message_stop`, so a failed turn can never be
mistaken for a finished one. Aggregate `None` makes `forward.rs:2708-2715` return
`502` with the message — the existing contract.

**6. Output** —

Streaming: `…content_block_stop`, then
`message_delta {"delta":{"stop_reason":"max_tokens","stop_sequence":null},
"usage":{input_tokens, cache_read_input_tokens, cache_creation_input_tokens,
output_tokens}}`, then `message_stop`.

Non-streaming: `into_message_json()` → `{… "stop_reason":"max_tokens", "usage":{…}}`
with the same numbers.

**7. Observability** — `warn!` on a dropped truncated tool block (provider tag +
tool name + byte length; never the argument bytes). Everything else rides the
existing request log and codex trace: `raw_usage` is captured on the incomplete path
too, so the trace shows the real reasoning/total splits of a capped turn.

---

## T3 — Output identity: interleaved / out-of-order upstream items

**0. Client surface** — Claude Code keys every streamed delta by the Anthropic
`index` of its content block and concatenates text blocks in order. A tool call whose
`input_json_delta`s were dropped arrives as an empty-argument tool call: the client
either runs the wrong operation or stalls. This is the defect this trace closes.

**1. API entry** — same SSE boundary as T2, `ResponsesSseConverter::on_event`.

**2. Input** — Responses events carry the identity of the item they belong to.
Deltas carry top-level `item_id` + `output_index` + `content_index`; lifecycle events
carry `output_index` + `item.id`:

```json
{"type":"response.output_item.added","output_index":0,
 "item":{"id":"msg_1","type":"message","role":"assistant","content":[]}}
{"type":"response.output_text.delta","item_id":"msg_1","output_index":0,
 "content_index":0,"delta":"I will "}
{"type":"response.output_item.added","output_index":1,
 "item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"Bash",
         "arguments":""}}
{"type":"response.function_call_arguments.delta","item_id":"fc_1","output_index":1,
 "delta":"{\"command\":\"ls\"}"}
{"type":"response.output_text.delta","item_id":"msg_1","output_index":0,
 "content_index":0,"delta":"check."}
{"type":"response.output_item.done","output_index":1,"item":{"id":"fc_1", …}}
{"type":"response.output_item.done","output_index":0,"item":{"id":"msg_1", …}}
```

Note both interleaving (a text delta for item 0 arriving after item 1 opened) and
**non-sequential `output_item.done`** (item 1 completes before item 0).

Older captures (and the existing codex tests) carry NEITHER `item_id` nor
`output_index`. Identity is therefore optional, and its absence must reproduce the
pre-existing single-active-block behavior exactly.

**3. Layer flow (transformation arrows)** —

Identity has TWO axes. One item can carry several CONTENT PARTS whose deltas
interleave with each other (`A1 B1 A2 B2` across `content_index` 0 and 1 of a single
message item), so keying on the item alone still scrambles them into one block as
`A1B1A2B2`. A block is therefore one (item, part) pair.

```
event                                  → OutputItems::event → bind
  item_id or item.id / output_index    → one stable slot; aliases may arrive later
  call_id on a function or arguments   → same slot even without item ID or index
  sparse argument delta or snapshot    → PendingArguments → resolve_pending in receipt order
  conflicting addresses or types       → protocol error, even for ignored items or on a cap
  unaddressed legacy delta             → only the unique open tool, never the wire slot
  unaddressed snapshot or completion   → count earlier, including provisional, calls too
  sequential content with no addresses → active item of the same kind
  terminal output                      → reserve explicit owners, verify full_layout
                                          before using offsets; otherwise match content
                                          only to a unique compatible item

event                                  → part_index(event)
  content_index                        → message content part
  else summary_index                   → reasoning summary part
  else                                 → 0 (first part)
  signed reasoning                     → separate part with no numeric index

(item, part)                           → position_of → position in self.blocks
  existing part                        → reuse that block
  new content or summary part          → route → push_block
  argument for an unknown tool         → protocol error

response.output_text.delta             → blocks[pos].text     += delta
response.reasoning_summary_text.delta  → blocks[pos].text     += delta
response.function_call_arguments.delta → blocks[pos].tool_args += delta
                                         (routing is unconditional — accumulation
                                          NEVER depends on which block is on the wire)
  then                                 → pump(pos)
```

Accumulation and wire emission are **two separate concerns**. `AggBlock` stores
`item` (the upstream slot), `part` (the content or summary part within that slot),
`wire_index: Option<usize>` (the Anthropic index while the block is open) and
`emitted: usize` (bytes already sent as deltas). `pump(pos)` emits the
un-emitted tail of block `pos` — but only when `pos` is the block currently open on
the wire, because Anthropic SSE allows exactly one open content block at a time.
Other payloads stay buffered until the slot is free or terminal validation
rules out the call. A client that needs confirmed tools holds back the entire
call, including its start. Other clients keep incremental argument deltas.

**Wire arbitration (who holds the single open block):**

```
output_item.added(function_call)  → bind the item, call ID and name; Claude Code
                                    waits for confirmation before the start
output_item.added(message)        → append each initial text prefix once; validate repeats
start_wire(text)                  → known phase, or a new scoped reference per segment;
                                    without a session, stream without a reference
close_wire(text)                  → record the exact byte range sent under that reference
validated terminal                → remember each segment's scoped fingerprint and phase
text/thinking delta               → accumulate; open the wire for it only if free
address bridge                    → replay queued arguments, closes and retries in order;
                                    validate this event, then flush_pending()
function_call_arguments.delta     → accumulate; pump if that tool holds the wire
content_part.done(part_key)       → mark THAT part done; if it holds the wire:
  (+ reasoning_summary_part.done)   pump, close, release → flush_pending(), so a
                                    buffered sibling part starts streaming at once
                                    instead of draining at the terminal event
output_item.done(item_key)        → close finished parts; provisional tools hold
                                    the slot until confirmed or interrupted
terminal with failed status/error → record usage and fail before releasing any new call
terminal (complete/incomplete)    → reconcile snapshots, validate, then flush_all()
terminal validation error         → discard this event’s staged bytes; emit one
                                    error, retaining the reported usage
flush_pending()                   → while the wire is free and some block is PENDING,
                                    open it in ITEM/PART ORDER, pump; close it if it
                                    is already done, else leave it open for deltas
```

**Pending means "never wired OR still holding bytes"** — not "holds bytes". A block
whose whole payload is empty (an argument-less `function_call` buffered behind another
live tool) has nothing to pump, so a bytes-only predicate skips it forever: it never
reaches the wire, yet `into_message_json` still lists it. That is a stream/aggregate
divergence in the worst direction — the non-streaming client is told about a tool call
the streaming client never saw. `AggBlock.wired` records that a block has held the wire
at least once; it is set in `start_wire` and NEVER reset, because `wire_index` is
cleared on close and therefore cannot distinguish "not yet opened" from "already
finished". Termination still holds: every flush iteration either returns or
wires-and-closes a block, which permanently removes it from the pending set.

Tool blocks hold the wire rather than yielding to interleaved text because a tool
block **cannot be split**: two Anthropic `tool_use` blocks for one upstream call would
be two half-written calls. Some clients display only the last text block. After
an ID-only close, keep the text block available for its first snapshot unless
another item needs the wire. An interleaved message can still span several wire
blocks. The aggregate joins them by item and part, in original item order.

Text and reasoning use separate legacy cursors. A fragment addressed by just
an index or an ID can be part of an existing message or a new one. Keep its
receipt sequence while the identity is unresolved. Do not start a later block
(including a confirmed tool) ahead of it. When a link arrives, bind **both**
addresses and replay the writes in order. The oldest event for each part sets
its position, even if a later announcement already allocated a block for it.
Reorder only the suffix that has never reached the wire. Published indexes
and the current open block stay fixed.

At terminal, consider the queued and delivered bytes on both sides of a
possible link. Before using a full layout or matching a shorter array, check
all announced prefixes, ordered deltas and complete text parts. An empty
content array supplies no bytes. A surviving match still has to pass exact
replay; seeing a delta somewhere in a snapshot does not authorize a gap.
Exactly one candidate must fit the full text. Incompatible IDs,
indexes or distinct full snapshots can rule out all prior owners. Then replay
the independent message against its own snapshots, even if the final array
omits it. With no output array, a named and closed message can stand beside an
empty announcement without borrowing its phase. Never use these text rules
for arguments. Consecutive identical anonymous closes are retries; a new
announcement starts another message.

**Upstream text is relayed verbatim.** Deltas are appended byte-for-byte; there is no
regex, no scrub, no filter. Literal XML, `<…>`-looking text, or anything else
that resembles an internal artifact is model output and ships unchanged.

**4. Side effects** — `self.blocks` gains one entry per upstream (item, part) pair,
not per wire block. `next_index` still allocates Anthropic indexes in the order blocks
reach the wire, so indexes stay dense and monotonic. `saw_tool_use` is unchanged. An
item announcement creates its part-0 block, so a delta for `content_index: 0` reuses
it and no duplicate empty block is produced.

**5. Error paths** — a missing item ID or index can wait only if an already
announced call could own it. Queue later tool bytes and completions behind
that gap; replay them through the same prefix and completion checks when the
aliases link. Resolve legacy unaddressed deltas at their place in this queue:
apply earlier closes first, excluding calls announced after the delta. A retry
snapshot still checks every possible owner. Repeated announcements must match
the original prefix. A tool that has closed without arguments can receive
its final snapshot, but not the next call's incremental input. On a cap an
unlinked queue may be discarded if it can affect only unfinished calls and
contains no explicit completion or conflicting status. A missing link on
success, ambiguity or a contradiction is a protocol error, not permission
to use the wire holder.

The terminal batch must account for every streamed slot, including hidden
items, before an offset can supply an index. A single anonymous tool entry
can only repeat a complete, byte-identical input already linked to its indexed
slot. Never assign two unidentified tools by position. In a partial batch,
an item ID, explicit index or prior input must corroborate new arguments
when a same-name indexed sibling with no input is omitted. The call ID
alone cannot distinguish a mislabelled
retry in this case. A new call needs its own name and call ID. An invalid
terminal batch cannot release recovered calls, even on an output cap.
See §3b for invalid JSON.

**6. Output** — on success the client receives the original text and complete
arguments. Anthropic indexes remain dense, every opened block closes exactly
once, and `content_block_stop` precedes `message_delta`.

**7. Observability** — `error` on the stream or HTTP 502 for aggregate JSON.
A later terminal event can still report metered usage after delivery fails.

---

## Contract tests (derived from the arrows above)

All in `src/provider/responses.rs::tests`; gate
`cargo test provider::responses`.

| # | Test | Source § | Catches |
| --- | --- | --- | --- |
| 1 | `estimate_input_tokens_counts_serialized_tool_schemas` | T1 §3 + worked example | `tools` omitted from the sum |
| 2 | `estimate_input_tokens_counts_tool_property_names` | T1 §3 | counting tools with the string-values-only atom (property names free) |
| 3 | `estimate_input_tokens_floor_and_toolless_bodies_unchanged` | T1 §5 | regression: existing callers' numbers moved |
| 4 | `response_incomplete_max_output_tokens_stops_cleanly` | T2 §6 | the fall-through: cap hit reported as `error` |
| 5 | `incomplete_max_tokens_overrides_tool_use_stop_reason` | T2 §3 arrows | `saw_tool_use` winning over the forced reason |
| 6 | `incomplete_retains_upstream_usage` | T2 §3/§4 | usage zeroed or cache split lost on the incomplete path |
| 7 | `completed_event_with_incomplete_status_uses_incomplete_contract` | T2 §3 guard | trusting the envelope over `status` |
| 8 | `unknown_incomplete_reason_is_an_error_not_a_success` | T2 §5 | `content_filter` silently presented as a finished turn |
| 9 | `incomplete_without_a_reason_is_an_error` | T2 §5 | missing discriminator defaulting to success |
| 10 | `ordinary_completed_keeps_end_turn_and_tool_use` | T2 §3 | the widened `complete` signature changing normal turns |
| 11 | `truncated_tool_arguments_never_become_an_executable_empty_input` | T2 §3b | the `{}` fabrication |
| 12 | `argumentless_tool_call_still_aggregates_to_empty_input` | T2 §3b table | over-correcting §3b into dropping real no-arg calls |
| 13 | `interleaved_text_and_tool_items_keep_every_argument_byte` | T3 §3 | argument deltas dropped while a text block is open |
| 14 | `interleaved_text_is_relayed_verbatim_and_whole` | T3 §3 | text lost or scrubbed while a tool holds the wire |
| 15 | `out_of_order_item_done_closes_the_right_block` | T3 §3 arbitration | `done` closing "whatever is last" |
| 16 | `two_concurrent_tool_items_do_not_merge_arguments` | T3 §3 routing | two open calls sharing one argument buffer |
| 17 | `malformed_tool_arguments_on_normal_completion_are_a_protocol_error` | §3b row 3 | drop+warn hiding a violated protocol as a finished turn |
| 18 | `scalar_tool_arguments_on_normal_completion_are_a_protocol_error` | §3b row 4 | `42` passing as a `tool_use.input` |
| 19 | `array_tool_arguments_on_normal_completion_are_a_protocol_error` | §3b row 4 | `[1,2]` passing as a `tool_use.input` |
| 20 | `interrupted_toolless_arguments_are_not_executable_on_the_stream` | §3b marker | an interrupted no-arg tool materializing as runnable `{}` |
| 21 | `anthropic_block_indexes_stay_dense_and_each_block_closes_once` | T3 §6 | index/close bookkeeping broken by buffering |
| 22 | `legacy_events_without_item_identity_keep_single_block_behavior` | T3 §2 | identity routing breaking pre-`output_index` captures |
| 23 | `interleaved_content_parts_stay_distinct_and_ordered` | T3 §3 part axis | `content_index` missing from the key → `A1B1A2B2` in one block |
| 24 | `content_part_done_releases_the_wire_for_the_next_part` | T3 §3 arbitration | part-level `done` ignored → siblings drain only at the tail |
| 25 | `a_buffered_argumentless_tool_call_still_reaches_the_stream` | T3 §3 pending | "pending = has bytes" → a zero-byte buffered call is in the aggregate but never on the wire |
| 26 | `a_buffered_tool_call_interrupted_by_the_cap_is_inert_on_the_stream` | §3b marker | marking only the wire holder → a buffered call is flushed as a pristine runnable `{}` |
| 27 | `terminal_anonymous_items_do_not_count_emitted_blocks` | T3 §3 | hidden reasoning shifting a later call or message |
| 28 | `terminal_cap_overrules_a_statusless_item_before_its_block_can_close` | T2 §3b | an executable stop before the cap revokes a provisional call |
| 29 | `terminal_recovery_releases_no_calls_when_a_later_item_is_invalid` | T3 §3 | releasing calls from a rejected terminal batch |
| 30 | `sparse_tool_parallel_closes_use_call_ids_even_before_delivery` | T3 §3 | assigning reverse-order completions to the open wire block |
| 31 | `sparse_tool_call_binds_late_addresses_on_arguments_or_terminal` | T3 §3 | missing an alias supplied after a tool announcement |
| 32 | `sparse_tool_legacy_terminal_validates_every_id_before_releasing_calls` | T3 §5 | releasing calls from a batch with duplicate or invalid IDs |
| 33 | `sparse_tool_conflicting_and_ambiguous_completions_never_claim_the_wire` | T3 §5 | guessing between two possible owners |
| 34 | `anonymous_snapshots_skip_ignored_or_omitted_items_without_repeating_text` | T3 §3 | emitting `helhello` for a prefix followed by a final snapshot |
| 35 | `anonymous_text_ignores_a_null_call_id_but_tool_ids_still_require_strings` | T3 §5 | treating a null non-tool field as an address |
| 36 | `sparse_tool_unlinked_snapshot_needs_a_later_address_bridge` | T3 §5 | missing or inventing an owner for a sparse completion |
| 37 | `sparse_tool_repeated_announcement_is_not_an_argument_delta` | T3 §3 | duplicating a replayed argument prefix |
| 38 | `sparse_tool_terminal_with_two_anonymous_owners_cannot_guess_by_position` | T3 §5 | assigning terminal arguments by order alone |
| 39 | `ownership_sparse_deltas_wait_for_an_explicit_bridge`, `ownership_interleaved_sparse_arguments_keep_byte_and_call_order`, `ownership_joint_argument_address_can_bridge_two_sparse_prefixes` | T3 §3 | losing or reordering deltas before alias resolution |
| 40 | `ownership_terminal_only_call_does_not_take_an_announced_slot`, `ownership_unrelated_terminal_item_cannot_inherit_an_unfinished_call`, `ownership_anonymous_terminal_can_only_repeat_complete_indexed_input` | T3 §5 | borrowing another call's identity or authorizing new input by offset |
| 41 | `ownership_unaddressed_retry_cannot_supply_a_parallel_call`, `ownership_partial_parallel_batch_needs_evidence_for_new_arguments` | T3 §5 | a sibling running with another call's input |
| 42 | `ownership_ignored_item_cannot_become_a_tool`, `ownership_untyped_terminal_requires_a_real_owner` | T3 §5 | type changes or unknown item completions |
| 43 | `ownership_compact_*`, `ownership_full_layout_*`, `ownership_two_unidentified_*`, `ownership_terminal_explicit_index_*` | T3 §3 | confusing compact offsets with explicit indexes, or losing signed reasoning |
| 44 | `ownership_anonymous_snapshot_finishes_addressed_text_once`, `ownership_ambiguous_text_is_not_replayed_as_a_third_message` | T3 §3 | replaying streamed text on an anonymous snapshot |
| 45 | `sparse_text_keeps_its_place_before_later_messages_and_tools`, `announced_text_cannot_overtake_a_linked_sibling_waiting_for_the_wire` | T3 §3 | a later message or tool starting before a delayed message |
| 46 | `late_start_keeps_the_position_of_the_first_deferred_byte`, `sparse_text_validates_a_late_announcement_in_receipt_order` | T3 §3 | reordering an earlier fragment or counting an announced prefix twice |
| 47 | `sparse_text_checks_both_queued_snapshots_before_joining_late_aliases`, `replayed_text_keeps_both_addresses_when_a_late_start_names_only_one` | T3 §3, §5 | confusing a continuation with a separate message or letting a tool reuse its address |
| 48 | `compact_output_matches_queued_text_prefixes_not_array_offsets`, `compact_output_uses_queued_suffixes_to_distinguish_shared_prefixes` | T3 §3 | confusing two queued starts when a final list omits or reorders messages |
| 49 | `compact_output_checks_each_part_of_deferred_closes`, `empty_terminal_content_does_not_contradict_an_indexed_message` | T3 §3 | overlooking later parts or treating absent text as an explicit empty string |

## File map

| File | Change |
| --- | --- |
| `src/provider/responses/items.rs` | `OutputItems` resolves explicit aliases, validates the terminal layout and replays pending arguments independently of delivery. |
| `src/provider/responses.rs` | Token estimates, response state, `route`/`pump`/`flush_pending`, `AggBlock{item, part, wire_index, emitted, state}`, §3b terminal tool-argument rule and regression tests |
| `docs/responses-compatibility/trace.md` | this file |

## Implementation status

| Unit | Status |
| --- | --- |
| U1 — tools-inclusive `count_tokens` estimate | **Verified** (tests 1-3 green) |
| U2 — `response.incomplete` terminal semantics | **Verified** (tests 4-12 green) |
| U3 — output identity / interleaving + §3b split rule | **Verified** (tests 13-22 green) |
| U4 — `content_index` part axis + part-level `done` | **Verified** (tests 23-24 green) |
| U5 — never-wired blocks are pending; marker covers buffered calls | **Verified** (tests 25-26 green) |
| U6 — sparse tool addresses, legacy slots and terminal validation | **Verified** (tests 27-38) |
| U7 — sparse arguments and terminal ownership | **Verified** (groups 39-44, `ownership_*`) |

Run the focused tests with `cargo test --lib provider::responses::tests` and the
full formatting, lint and regression gate with `just check`.

## Trace deviations

- **MODIFIED (2026-12-16)** Match terminal text using the same per-part
  evidence for full and compact lists. Previously, two queued announcements
  could look like empty blocks and make an otherwise unique match ambiguous.
  Keep the exact replay and tool validation separate. See groups 48–49.
- **MODIFIED (2026-12-16)** A deferred message keeps its first event’s
  position. A later announcement reserves its slot and phase immediately but
  checks its prefix in receipt order, after the earlier bytes. This prevents
  both `abc` becoming `acb` and `b` becoming `bb`. See groups 45–46.
- **ADDED (2026-12-16)** A partial start cannot discard the other address
  from a queued write. Reject a later tool that reuses either one, including
  in a capped terminal batch. See group 47.
- **MODIFIED (2026-12-16)** If a delayed ID rules out the only possible
  earlier owner, replay the independent text under its own address. See
  `sparse_text_keeps_a_separate_snapshot_after_the_only_candidate_gets_another_id`.
- **MODIFIED (2026-12-16)** A failed status or non-null provider error wins
  over the outer event name and cap reason. Test:
  `failed_terminal_cannot_release_a_tool_even_with_a_cap_reason`.

- **MODIFIED (2026-12-15)** Claude Code must not see an unconfirmed tool start:
  a malformed JSON marker alone still produced a tool validation error on the
  next turn. See `claude_code_never_sees_an_interrupted_tool_or_loses_its_confirmed_sibling`
  and `claude_code_routed_helper_does_not_attempt_an_interrupted_read`.
- **MODIFIED (2026-12-16)** Claude Code streams text without waiting for a
  phase. With no usable session, send only labels known at block start. With
  a session, each unresolved start gets a fresh reference. `PhaseSession`
  binds it to the bytes sent under that wire index only after validation,
  not to the aggregate text of a resumed item. An edited or joined fragment
  cannot replay a reference. The next Claude Code request must match the
  tenant, device/session and originating provider. The cache retains no text.
  See `scoped_phase_streams_the_first_delta_then_binds_only_a_validated_snapshot`
  and the `segments_*` tests.
- **MODIFIED (2026-12-15)** Anonymous output now gets sequential item slots, not
  emitted block offsets. Hidden reasoning no longer binds to the next tool.
- **ADDED (2026-12-15)** A provisional close waits for terminal validation. Only
  the bytes from the rejected event are discarded, not prior text or usage.

- **MODIFIED** `usage_fixture` output split. *before*: `output_tokens: 1024`,
  `reasoning_tokens: 0` (invented round numbers). *after*: `output_tokens: 302`,
  `reasoning_tokens: 286`, `total_tokens: 422` — the live grok cap-16 receipt. Reason:
  the invented split hid the question the fixture exists to answer (whether
  `output_tokens` is the sum or the visible-only count). No contract change.
- **MODIFIED** T2 §3/§6 (2026-12-16). `record_usage` uses the native path's
  `responses_usage` split. Cache counters alone establish a partial measurement, not
  a complete prompt. `message_start.usage` starts empty; terminal delta and aggregate
  include only measured counters, including explicit zeros. Local regression:
  `wire_accounting_sparse_cache_usage_survives_messages_translation`.
- **MODIFIED** T2 §6 replay (2026-12-18). Pre-coverage writers substituted zero
  independently for missing input and output. JSONL replay and the SQLite
  query keep the positive side as a subtotal and flag each unconfirmed zero
  before combining rows. A measured zero from the current writer survives
  restart. Regression: `legacy_one_sided_usage_survives_grouping_repair_and_restart`.
- **MODIFIED** §3b terminal tool-argument rule. *before*: unparseable arguments are
  always dropped with a `warn!`. *after*: dropping applies only to a CAPPED turn; on a
  normal `completed` turn, arguments that are not a JSON object are a protocol error
  (both legs), and the interrupted no-argument case gets an explicit stream truncation
  marker. Reason: dropping on a self-declared-complete turn ships a
  `stop_reason: "tool_use"` response with no tool in it — a lie about a finished turn
  — and an empty argument buffer was still materializable as an executable `{}` by a
  lenient client.
- **MODIFIED** request-side integration shape. *before* (coordinator's first sketch):
  `RequestPlan` gains a `flavor: ResponsesFlavor` field. *after*:
  `build_responses_body(body, plan, flavor)` takes the flavor as a third ARGUMENT and
  `RequestPlan` is unchanged. Reason: `responses_request.rs` was built that way, and a
  separate argument cannot be silently defaulted by a caller that forgets the field.
- **ADDED** the part axis to output identity. *before*: a block was one upstream ITEM
  (`item_id`/`output_index` only). *after*: a block is one (item, part) pair, keyed
  by slot and `content_index` or `summary_index`, plus `response.content_part.done` /
  `response.reasoning_summary_part.done` arms that finish a single part. Reason:
  contract §9 names `content_index`, and without it two interleaved content parts of
  ONE message item merge into `A1B1A2B2` (test 23 caught it as RED). Item-level
  `output_item.done` now finishes every part of the item, so no part is left open.
- **MODIFIED** the flush predicate and the truncation marker's reach (external review
  MUST-FIX). *before*: pending = "block holds un-emitted bytes"; the marker was applied
  only to the tool holding the wire. *after*: pending = "never wired OR holds bytes"
  (new `AggBlock.wired`), and the marker is written into the BUFFER of every un-`done`
  tool call so `pump` carries it wherever that block reaches the wire. Reason: two
  parallel calls where the second is argument-less left it with zero bytes to flush —
  it never reached the stream although the aggregate listed it; and once the fix wires
  it, a capped turn would have flushed it as a pristine runnable `input: {}`.
  Consequence: `aggregate_tool_input` no longer inspects `stop_reason` — an empty
  buffer now unambiguously means "upstream closed the item with no arguments".
- **REMOVED** the request translator from `responses.rs` (`build_responses_body`,
  `messages_to_input`, `tools_to_functions`, `build_instructions`, `system_text`,
  `input_role`, `message_text`, `tool_result_text` — 248 lines). Migration: the four
  request-side names are re-exported from `super::responses_request`, so
  `provider::responses::…` import paths are unchanged for every caller. Removed source
  archived at `scratchpad/removed-request-helpers.rs` for diff review.

## Out of scope (reported, not fixed)

- **Docs index.** `rules/documents.md` §3 wants a new `docs/` guide linked from
  `docs/README.md`. This is a design artifact (like `docs/grok/`), and
  `docs/README.md` is outside this unit's file boundary — the row and the link are
  owed by whoever lands the feature branch.
- **`docs/operational-reference.md`** owns user-visible Codex backend behavior; the
  `count_tokens` estimate becoming tools-inclusive is user-visible (the context bar
  moves). Outside this unit's file boundary.
- **Partial tool arguments have no Anthropic representation.** §3b drops them; a
  faithful "incomplete tool call" block would need a client-side contract that does
  not exist in the Anthropic wire format.
- **`content_filter`** is mapped to an error, not to a stop reason. If Anthropic's
  `refusal` stop reason is ever adopted by the clients llmux serves, this is the line
  to revisit.
- **Multimodal `count_tokens`.** Base64 image payloads counted as characters would
  inflate the chars/4 estimate wildly, so a multimodal body owes an explicit
  *unsupported* answer rather than a confidently wrong number. Contract pending; this
  unit's shared helper counts `tools` only.
- **Interleaved text ordering on the WIRE.** When a tool call holds the wire, text
  that arrives meanwhile is flushed after the tool block closes, so a streaming client
  renders it slightly later than upstream emitted it. Content is never lost and the
  aggregate keeps item order; splitting the tool call instead would produce two
  malformed calls, which is strictly worse. Revisit only if a client is observed
  caring about intra-turn text/tool ordering.
- **Reasoning `summary_index` is keyed but unproven against a live capture.** It is
  the documented analogue of `content_index` and is routed identically; no captured
  stream with two interleaved summary parts exists yet to confirm the shape.
