# Provider compatibility

Three client frontends share five backend groups. What survives depends on both the
incoming protocol and the selected backend. The detailed legacy matrix below
describes **incoming Anthropic Messages**; Responses and the Gemini API have their own
transport and controls. This page is the readable difference matrix: what llmux forwards, what it drops (and
reports), and what it refuses outright, with the code line or dated receipt behind each row.

Read it before you trust a request field on a non-Claude model. Deeper detail lives in the
[operational reference](operational-reference.md#codex--grok-compatibility-contract) (the
user-facing contract) and the [responses compatibility spec](responses-compatibility/spec.md)
(the translation rules and their receipts).

## WebUI sign-in

The shared [account dashboard](web-dashboard.md#connect-a-subscription)
uses HTTPS returns for a configured Google web client and OpenRouter;
Codex and Grok use device authorization. **Claude is connected by hand with a one-time code.**
Automatic return is not available for Claude. On 2026-12-18 the provider rejected the
configured hosted callback for the existing subscription client with “is not supported by client.” Reusing the
CLI/TUI/Islands client, scopes, PKCE and exchange does not register a new return URI.
This finding concerns that client and hosted flow, not all possible Claude OAuth clients.

The picker lists Claude as a manual connection. The operator approves in Claude's own
window and pastes the code it shows into the console. Remote
`provider=claude,flow=browser` returns HTTP 422 (`unsupported`) before helper
launch or job replacement. There is no native-app or server-browser route.
Local and native Claude login are unchanged.
Model transport, output/context limits, tools, images, reasoning, streaming, errors,
usage and billing remain unchanged.

Test evidence on 2026-12-23: `Claude browser start is unsupported before
helper launch or job creation` and the pending Gemini/Codex/Grok preservation cases
in [WebUI helper tests](../webui/test/remote-login.test.mjs), the authenticated 422
[HTTP test](../webui/test/access-http.test.mjs), the manual code tests in
[subscriptions.test.mjs](../webui/test/subscriptions.test.mjs), and the manual Claude login in the
[actual-server browser fixture](../webui/test/claude-login.browser.mjs).
Shared successful callback tests use a Gemini fixture. They prove WebUI control
behavior with simulated grants, not provider redirect support or real enrollment.

## Frontend transport matrix

| Backend | Incoming Anthropic Messages (`run`) | Incoming OpenAI Responses (`run --codex`) | Incoming Gemini API (`run --agy`) |
| --- | --- | --- | --- |
| Claude | Native Messages with auth/model/thinking normalization | Official Claude Agent SDK; Responses converted to full Messages transcript and results converted back | Official Claude Agent SDK; genai → Messages (minted tool ids, sampling knobs and a forced tool choice dropped) → genai frames |
| Codex | Messages → Responses → Messages | Native Responses history/tools/encrypted reasoning preserved | genai → Messages → Responses → Messages → genai frames; sampling knobs dropped, `maxOutputTokens` omitted upstream |
| Grok | Messages → Grok Responses → Messages | Responses → Messages → existing Grok adapter → Responses | genai → Messages → Grok Responses → genai frames; sampling knobs dropped |
| OpenRouter | Native Messages with model/thinking normalization | Responses → Messages → OpenRouter Messages → Responses | genai → Messages at `/v1/messages` → genai frames; sampling knobs carried |
| Gemini | Messages → Cloud Code `streamGenerateContent` → Messages; Claude Code requests get a local 400 ([below](#gemini-no-cap-sent-thought-signatures-replayed)) | Responses → Messages → existing Gemini adapter → Responses; a Claude Code client gets the same local 400 in the OpenAI error shape | **Native**: the body in the Cloud Code envelope (signatures, call ids, schemas untouched; declarations merged into one `tools` entry; level from `thinkingLevel` into the model id via the family table; labels dropped; `maxOutputTokens` forwarded), frames unwrapped |

Transport source checked 2026-12-15: [`run_taxonomy_loop`](../src/proxy/forward.rs)
chooses the serving backend. [`messages_request`](../src/proxy/ingress.rs) prepares
translated requests using [`translate`](../src/proxy/responses.rs) for Responses.
The Gemini row (2026-10-15) is [`gemini/spec.md`](gemini/spec.md)
§R5 and `src/provider/gemini.rs`. This table describes implementation paths, not live parity
proof for every backend; installed release smokes cover native Codex and Claude SDK.

The Gemini API column (2026-11-21, #316) is [`src/proxy/genai/`](../src/proxy/genai/) and
`GeminiProvider::build_native_request`; the [agy frontend guide](agy-frontend/README.md)
owns its full mapping table, what is lost per group, and the live agy 1.5.13 receipts
(e2e `agy_*` tests; a live agy run against mock upstreams, not real backends).

The [Codex frontend guide](codex-frontend/README.md) owns Responses controls,
structured output, tool replay and refusal/omission rules. In particular, Claude
SDK requests preserve `[1m]`, execute caller tools in the Codex client and reject
unsupported sampling/forced-tool controls. Native Codex Responses retains reasoning
continuity; the Messages translation losses below do not apply universally.
On the Responses ingress, a translated request needs conversation content, not
only operator instructions. For OpenRouter, `tool_choice: none` needs no parallel
flag. Ordinary function arguments from OpenRouter and the Claude SDK stream before
block stop. Only a validated stop can complete a tool. The interrupted slot of an
already announced function stays incomplete, never done. The client tests use
`translated_controls` with a paused upstream (2026-12-16).

For Responses on Grok, operator items stay in place. A missing phase can delay
ordered item completions, not later text deltas or validated tool arguments.
A phase supplied later appears on its own completed item. Known assistant phases,
named JSON schemas and function strictness survive, and disabling parallel calls
works without naming a tool choice. Other translated routes report a lost
`input.phase` or a moved instruction (`operator_position`). The Claude SDK and
Gemini also report an unenforceable `tools.strict:true`. Strict compatibility
mode rejects reported losses before refresh. Native Codex passes `json_object`
through; all four translated routes report it as omitted (`text.format`). Plain
`text` needs no warning. Evidence: the mock HTTP tests
[`translated_controls`](../tests/e2e/translated_controls.rs), including the
pre-terminal Grok stream and JSON-object checks (2026-12-16), and the cumulative
usage test `sparse_usage_updates_keep_cache_buckets_and_explicit_zeroes`
(2026-12-15). These are local fixtures, not live gateway probes.

**Responses return contract (local review candidate, 2026-12-18).** Generated
Responses include the request's top-level tool declarations, tool choice and
parallel setting. The adapter supplies the schema-required empty log-probability
list on text events. For a complete input/output pair, detail counters missing
from the source have numeric placeholders; `llmux_unreported_details` lists
their names. These placeholders never enter metering. An incomplete pair keeps
`usage: null`; the optional `llmux_partial_usage` extension carries only the
observed counters. No usage block means no extension. A reported total does not
establish a missing side.

For native Codex streams the adapter waits for a complete SSE record, not
for a whole answer. Valid, framed response events keep their original bytes
and line endings. Empty data and named non-JSON heartbeats become SSE comments
so that SDKs do not try to parse them as JSON. At clean EOF the adapter only
supplies a missing blank line for a matching ID, consistent status, advancing
sequence and an absent, empty or text/reasoning-only output array. It does not
turn unfinished or unconfirmed tool records into calls. Bare terminal-only
recordings retain their original framing; clients that require an opening
lifecycle event cannot consume those recordings directly.

If an upstream stream cuts off mid-record, the client receives a failure
rather than an invalid JSON fragment. The adapter reuses the announced ID
and advances the sequence. An empty stream or an error before the start
gets one `response.created` before `response.failed`, on both native and
translated paths. A client must not execute incomplete tool calls or treat a
failed response as completed.

### How an answer can end

Besides a normal completion:

- **A completion that is not one.** After `response.created`, a
  `response.completed` whose status is still `queued` or `in_progress`, or
  whose ID or output is malformed, becomes `response.failed`. Its tool calls
  never reach the client. A completion with status `incomplete` stays a
  partial answer.
- **A prompt that is too long.** Messages clients receive
  `invalid_request_error` with the provider's words, and Claude Code compacts
  the conversation and carries on. Responses clients receive
  `context_length_exceeded`. `llmux run` tells Claude Code
  [where these models end](models.md#where-claude-code-compacts), so there it
  normally compacts before. Started any other way it assumes 1,000,000 tokens and
  meets the provider's limit first. Until 2026-12-23 llmux called it a server error on Codex.
  Claude Code 2.1.357 then sent the same prompt 11 times in 140 seconds and
  gave up, on every later turn too. Now it compacts and answers in the same
  turn (both measured through llmux against a local mock provider).
- **Another refusal by Codex.** `invalid_prompt`, the policy codes and the
  audio codes are `invalid_request_error` too. Claude Code shows the reason at
  once instead of resending the request.
- **An error instead of an answer.** It has the shape of the client's protocol,
  the provider's words and status, and its `retry-after`. Credentials in it are
  masked. An error page in plain text or HTML is quoted, up to 2,000
  characters; until 2026-12-29 a Responses client only read "llmux upstream
  failure" there. The message names the provider that served, also for Grok and
  Gemini. What llmux refuses itself has the same shape; until 2026-12-29 a
  Responses client got the Anthropic one for a body over
  `proxy.max_request_bytes`.
- **A request that llmux cannot send.** When the request is at fault, the client
  gets a 400 that names the field. When llmux is, as with a stored credential
  that does not fit into a header, it gets a 502 `proxy_error`. Until 2026-12-29
  the Codex CLI got a 400 for both.
- **A connection that outlives or loses its answer.** An answer from Codex or
  Grok ends with its last event, as in the Codex CLI. What the connection does
  after that is not waited for and is no failure. Until 2026-12-29 every step
  waited for the provider to close the connection, up to
  `proxy.forward_idle_timeout_secs` when it did not, and an answer in one piece
  whose connection broke then was a 502.
- **A client that leaves.** Its answer is cancelled at the provider at once, as
  in the Codex CLI. Until 2026-12-29 a converted answer went on until there was
  a word to deliver, so a model that was still thinking used up quota for
  nobody.
- **An `error` event from Codex.** Responses clients receive it as sent, and
  the provider's own ending decides the outcome. If the stream stops without
  one, or sends a bare `[DONE]`, llmux adds `response.failed` with the code and
  message of that event.
  Messages has no such event, so there it ends the turn.
- **A refusal.** Codex and Grok send refusal text in its own field. Messages
  clients receive it as assistant text with `stop_reason: refusal`. When a
  Claude refusal follows a tool call, JSON replies leave the call out. A
  stream cannot take back a call it has sent, but drops any still waiting.
- **A call without arguments.** Claude opens every call with an empty input,
  so this looks the same as a call cut short. Responses and Gemini clients
  receive it as `{}` only when the turn ends with `tool_use`.
- **A full context window.** The Responses reply is `incomplete` with its
  partial text and counts. The public schema has no reason for this case, so
  `incomplete_details` stays null and `llmux_stop_reason` is
  `model_context_window_exceeded`.
- **Late Gemini counts.** Final `usageMetadata` can follow the finished
  answer. llmux uses the counts and ignores anything else sent after it.

These are local contract tests, not gateway availability or latency
guarantees. See
`framed_nonterminal_status_cannot_complete_an_announced_stream`,
`native_partial_output_survives_a_completion_envelope`,
`an_oversized_prompt_tells_each_client_to_compact`,
`a_refused_request_is_not_reported_as_a_server_error`,
`a_refused_request_keeps_its_code`,
`a_native_error_counts_as_a_failure_when_the_client_hangs_up`,
`native_error_events_leave_the_outcome_to_the_provider`,
`refusal_content_is_not_dropped_as_an_empty_message`,
`a_refusal_ends_the_turn_without_its_calls`,
`blank_arguments_run_only_when_the_turn_ends_for_a_tool`,
`a_failed_blank_call_ends_the_turn_once`,
`blank_and_refused_calls_follow_the_stop_reason`,
`messages_context_exhaustion_keeps_partial_output_and_counts`,
`native_gemini_late_usage_survives_without_reopening_content`,
`translated_envelopes_keep_tool_controls_and_distinguish_partial_counts`,
`early_stream_failure_has_one_lifecycle_on_both_routes`,
`native_truncated_record_cannot_swallow_a_failure`,
`native_completed_frames_keep_bytes_and_only_repair_an_announced_eof` and
`native_interruption_keeps_the_announced_response_identity_and_sequence`.

## Collaboration is not wire parity

When Claude Code delegates to an agent whose `model:` is `gpt-6-astra[1m]` or
`grok-4.7` ([multi-model agents](multi-model-agents.md)), that agent's requests
take the **incoming Anthropic Messages → Codex/Grok** rows of the matrices below,
with the same drops and refusals: `max_tokens` is not sent to Codex at all;
non-null `temperature`/`top_p`/`top_k` and non-empty `stop_sequences` are refused
with a local 400. Only the originating provider can replay its own encrypted
reasoning ([details](#reasoning-continuity-on-codexgrok)). The parent (Claude)
keeps the native Messages path.
An agent on `gemini` / a Gemini 4 alias (`argon`, `neon`, `carbon`, `hydrogen`, `helium`) gets a local 400 instead: since 2026-10-15 llmux does not
forward Claude Code traffic, subagents included, to the gemini group
([Gemini](#gemini-no-cap-sent-thought-signatures-replayed)).

- Supported here means measured on the dated receipt in the row — not every agent
  prompt shape has been probed.
- Open the agent's row in the raw viewer ([ai-debugger](ai-debugger.md)) to see
  exactly which fields reached the provider.
- Nothing in this page changes the Codex frontend's SDK boundary described above.

## Haiku 5.5 catalog update

Checked 2026-10-08: `haiku` / `haiku-5-5` resolve to `claude-haiku-5-5[1m]`.
Native Messages strips `[1m]` on the wire; Responses keeps it for the SDK.
The [official model page](https://platform.claude.com/docs/en/models/haiku-5-5/overview)
lists 1M context, 128K output, adaptive thinking, text/image input and tools.
Native Messages still forwards output caps, thinking, tools/images and sampling
parameters under the matrix below; Haiku rejects non-default sampling values.
The Responses SDK path keeps its existing control validation and caller-tool
execution. Streaming/error handling, usage observation and upstream counting are
unchanged. Evidence: `provider::anthropic::tests::normalize_body_resolves_haiku_5_5_aliases`,
`catalog::tests::claude_entries_carry_curated_efforts_and_context` and the
frontend matrix's implementation paths. These code tests do not establish
Haiku-specific subscription availability, tool/streaming behavior or its full
context ceiling; those remain untested by this catalog change. Public API prices
are references, with [request-tier/TTL limitations](models.md#current-claude-reference-prices).

**2026-10-23: Haiku 4.5 ids float on Claude Code / Agent SDK–shaped requests with default sampling; the bare quota probe gets a system block.**
By user decision, explicit `claude-haiku-4-5` and dated `claude-haiku-4-5-YYYYMMDD`
ids resolve to the `haiku` owner — native Messages sends `claude-haiku-5-5` — on two
kinds of request only: Claude Code / Agent SDK–shaped ones, whose FIRST system block (a
plain-string system counts as one block) starts with `x-anthropic-billing-header:` or
equals, exactly, `You are Claude Code, Anthropic's official CLI for Claude.`,
`You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK.`
or `You are a Claude agent, built on Anthropic's Claude Agent SDK.` — and that use
default sampling (no `top_p`, no `top_k`, `temperature` absent, `null` or 1); and Claude
Code's bare `quota` probe (below). Bare or custom-system requests naming a 4.5 id keep
reaching Haiku 4.5, because Haiku 5.5 refuses them on the subscription endpoint (table);
so do Claude Code-shaped ones that set another `temperature`, `top_p` or `top_k`, which
Haiku 5.5 rejects as deprecated (table) — the caller's sampling value is kept, not
dropped. The
Codex-frontend (Responses) path floats aliases only: `-m haiku` reaches Haiku 5.5, an
explicit 4.5 id stays 4.5 (`superseded_float` in `src/proxy/forward.rs`). The predicate is
`provider::anthropic::floats_superseded_ids` (`src/provider/anthropic.rs:87-126`). The
daemon ledger for 2026-10-06..2026-10-23 held ~3,300 requests on those ids — Claude Code /
Agent SDK built-in Haiku-tier traffic (titles, quota probes, `model: haiku` agents outside
`llmux run`) that the `haiku` alias never reached. The 4.5 catalog row stays retired: the
picker is Claude Code-facing, and Claude Code requests float.

Live probes through the daemon on 2026-10-23, OAuth subscription pool (`claude-haiku-5-5`
unless the row says otherwise; "custom" = a non-Claude Code text such as
`You are a terse assistant.`; `CC` / `SDK` / `CC-in-SDK` = the three identity sentences
above):

| Request | Result |
| --- | --- |
| system `CC` + plain turn | 200 |
| same system + `thinking: {type: enabled, budget_tokens: 31999}`, `max_tokens: 32000` | 200 |
| same system + `temperature: 1` | 200 |
| same system + `thinking: {type: adaptive}` | 200 |
| system `SDK` + 31999 budget | 200 |
| `/v1/messages/count_tokens`, no system | 200 |
| Claude Code's rate-limit probe: no system, `max_tokens: 1`, one user turn `"quota"` | **502** (upstream `429 rate_limit_error` on every account) |
| the same probe body on `claude-haiku-4-5-20251001` | 200 |
| the probe plus that Claude Code system block (content as a string ×3, as one text block ×1) | 200 each |
| plain turn (`max_tokens` 16/64), first system block exactly `CC` (as a block or as the plain system string), exactly `CC-in-SDK`, or exactly `SDK` (also when a custom block follows) | 200 |
| plain turn, first block `x-anthropic-billing-header: …` (any value, e.g. `cc_version=9.9.9; cc_entrypoint=cli;`) followed by `SDK`, `CC`, `CC-in-SDK`, a custom block, or nothing | 200 |
| plain turn, no system | **502** (Haiku 4.5, same body: 200 ×2; Haiku 5.5: 502 ×2) |
| plain turn, custom system string | **502** |
| plain turn, custom block then `CC` or `SDK` | **502** |
| plain turn, one block `CC` + ` Extra instructions follow.` / `CC` + a trailing space / one string `CC` + `\n\nYou are a terse assistant.` | **502** |
| plain turn (`max_tokens` 16), system `x-anthropic-billing-header: …` + `SDK`, with `temperature` 0 or 0.7 | **400** `invalid_request_error` "`temperature` is deprecated for this model." |
| the same, with `top_p` 0.9 / with `top_k` 40 | **400** "`top_p` is deprecated…" / "`top_k` is deprecated…" |
| the same four bodies on `claude-haiku-4-5-20251001` | 200 each |
| `temperature` 1 (`CC`-system probe, and a replayed real session-title body) | 200 |

The ledger shows 137 such probes on `claude-haiku-5-5` that already 502'd
(2026-10-06..2026-10-23), and the float would send every built-in probe there. So
native Messages now adds `system: [{type: text, text: "You are Claude Code, Anthropic's
official CLI for Claude."}]` to exactly that probe — `max_tokens: 1`, one `user`
message whose content is `"quota"` (a string, or one text block), no tools, and an
absent/empty/blank system — on any model; the probe floats either way. Every other
request, including any other bare user turn, is untouched. The shaped body is the
"probe plus that Claude Code system block" row (sent directly through the daemon before
this change was deployed). Evidence:
`provider::anthropic::tests::floats_superseded_ids_matches_the_measured_first_system_blocks`,
`normalize_body_floats_a_4_5_id_only_on_a_gate_shaped_body`,
`normalize_body_keeps_a_sampled_gate_shaped_4_5_body_on_4_5`,
`normalize_body_gives_the_bare_quota_probe_the_claude_code_system`,
`normalize_body_leaves_every_near_miss_of_the_quota_probe_untouched`,
`normalize_body_floats_and_shapes_a_haiku_4_5_quota_probe` and
`catalog::tests::resolve_superseded_claude_id_maps_haiku_4_5_spellings`.

Usage and pricing: the float is a routing rule, not an accounting one. Records
written before the change keep their Haiku 4.5 identity and Haiku 4.5 reference
pricing on replay (Haiku 4.5 served them). From the change onward, a request that
floats is recorded as `claude-haiku-5-5` — in the in-flight row and the finished one —
and one that does not keeps its 4.5 id: the forward path evaluates the same predicate
once on the inbound body, and only when the model is a superseded id
(`superseded_float` and `recorded_claude_model` in `src/proxy/forward.rs`). Evidence:
`tui::activity::tests::replay_keeps_pre_float_haiku_4_5_history_apart_from_haiku_5_5`,
`proxy::forward::tests::claude_meta_records_the_served_id_only_for_a_floated_superseded_id`,
`tests/e2e.rs` `haiku_4_5_float_reaches_upstream_and_activity_consistently` (wire body and
recorded model agree for a bare and a Claude Code-shaped request).

## Wire paths (incoming Messages)

| Group | Upstream | Path |
| --- | --- | --- |
| Claude (`fable`, `opus`, `sonnet`, `claude-*`) | `https://api.anthropic.com` (config `upstream`), subscription OAuth or API key | **native Messages, no translation** — the request keeps its path and, except on a [message thread](#claude-message-threads), its shape; llmux swaps the credential header and normalizes the body only: model-alias resolution (plus the superseded Haiku 4.5 ids on Claude Code / Agent SDK–shaped requests with default sampling and the bare `quota` probe), `[1m]` suffix strip, unsigned-`thinking` strip, and the Claude Code system block on the bare `quota` probe ([above](#haiku-55-catalog-update); `src/provider/anthropic.rs:23-315`, upstream build `Outgoing::shape` in `src/proxy/forward/outgoing.rs`) |
| OpenRouter (`or-*`) | `https://openrouter.ai/api/v1/messages` — a native Anthropic Messages endpoint (`src/config/schema.rs:1191-1205`) | **native Messages, no translation**, but the body IS rewritten: `model` → wire slug, and the SAME unsigned-`thinking` strip as the Claude path (`src/provider/openrouter.rs:143-167`, which calls `anthropic::strip_foreign_thinking` at `:147`); the `anthropic-beta` / `anthropic-dangerous-direct-browser-access` headers are dropped (`:300-314`) |
| Codex (`gpt-*`, `sol`, `terra`, `luna`) | `https://chatgpt.com/backend-api/codex/responses` — the **ChatGPT subscription gateway**, not the public OpenAI API | **translation** Messages → Responses (`src/provider/responses_request.rs`) |
| Grok (`grok-*`) | `https://cli-chat-proxy.grok.com/v1/responses` — the **Grok subscription gateway**, not api.x.ai | **translation** Messages → Responses |
| Gemini (`gemini*`, `argon`, `neon`, `carbon`, `hydrogen`, `helium`) | `https://daily-cloudcode-pa.googleapis.com/v1internal:streamGenerateContent?alt=sse` (config `gemini.upstream`) — the **Antigravity subscription backend** (Google Cloud Code), not the public Gemini API | **translation** Messages → Cloud Code `contents` envelope carrying the account's GCP project (`src/provider/gemini.rs`, [`gemini/spec.md`](gemini/spec.md) §R3) |

The two gateways share Responses *syntax* with the vendors' public APIs; that does not make
their *capabilities* the same. Public API docs are a hypothesis about them, not a receipt.
The same holds for Gemini: the ai.google.dev model and pricing pages describe the public
Gemini API, not the Antigravity backend llmux talks to.

### Claude message threads

A Claude conversation of 32 KB or more goes out as a [message thread](https://platform.claude.com/docs/en/build-with-claude/message-threads)
(beta `message-threads-2026-08-12`): the first request whole, later ones with only the new messages. The model reads the
same conversation. Design and measurements: [`.prd/33-claude-threads.md`](../.prd/33-claude-threads.md).

| Axis | Behaviour | Evidence |
| --- | --- | --- |
| Who | Claude logins on `https://api.anthropic.com`; API keys and other servers only by [`proxy.claude_threads`](configuration.md#claude-message-threads) | `proxy::threads::tests::threads_need_anthropics_own_api_and_a_subscription_by_default`, `tests/e2e.rs` `another_upstream_gets_threads_only_when_the_config_says_so`, `an_openrouter_conversation_never_uses_a_thread` |
| Request changes | `thread` and the beta value are added; on a later turn `system`, `tools` and earlier messages are left out, and the client's last cache breakpoint moves to the new messages when they have none | `tests/e2e.rs` `a_claude_conversation_sends_only_its_new_messages` |
| Never on a thread | requests with `thread`, `fallbacks`, `compaction`, `container` or `mcp_servers`, other context edits than `clear_thinking` with `keep: "all"`, running async tools, side questions of Claude Code | `proxy::threads::tests::requests_a_thread_cannot_carry_are_left_as_they_are`, `side_questions_leave_the_thread_alone` |
| Refusals | a lost thread: the whole conversation as a new thread; any other 400 or 404: the client's own request, whose error is relayed | `tests/e2e.rs` `a_lost_claude_thread_is_sent_again_whole_and_goes_on`, `a_refused_request_is_tried_as_the_client_sent_it` |
| Output cap, thinking, tools, images, streaming, errors | unchanged | relayed as they come (`proxy::sse::passthrough_body`) |
| Usage and prompt cache | unchanged | live probe 2026-12-24: the same cache reads and writes with and without a thread |
| Retention | the API holds the conversation in memory, encrypted, at most an hour after its last use; not part of a zero-data-retention or HIPAA agreement | Anthropic's page above, read 2026-12-24; live probe the same day: a thread goes on after 4 minutes and is gone after 6 |

## Difference matrix (incoming Messages)

`forwarded` = sent upstream as-is · `dropped` = not sent, named in a response header ·
`400` = refused locally by llmux before any upstream call or credential refresh ·
`untested` = nobody has measured it here (not a claim that it fails).

| What you send | Claude | OpenRouter | Codex | Grok | Gemini |
| --- | --- | --- | --- | --- | --- |
| `max_tokens` (output cap) | forwarded | forwarded (`src/provider/openrouter.rs:563-577`) | **not sent at all** — the one cap field measured there is refused | forwarded as `max_output_tokens`, **meaning unproven** | **dropped** — the backend applies the model's own cap ([below](#gemini-no-cap-sent-thought-signatures-replayed)) |
| `temperature` / `top_p` / `top_k` | forwarded | forwarded | **400**, except recognized session-title default temperature [below](#claude-code-internal-tasks) | **400** | forwarded as `temperature` / `topP` / `topK` |
| non-empty `stop_sequences` | forwarded | forwarded | **400**, except [scoped monitor adapter](#claude-code-auto-mode-monitors) | **400** | forwarded as `stopSequences` |
| assistant `thinking` history | forwarded when **signed** by Anthropic; a block with a missing/empty or `llmux-rs1:` `signature` is stripped¹ | same¹ | the backend's **own reasoning is replayed** (`llmux-rs1:codex:` blocks become `reasoning` items, [spec §R4](responses-compatibility/spec.md#r4--prior-reasoning)); any other thinking is **dropped** | same, for `llmux-rs1:grok:` blocks | **dropped**; tool-call thought signatures are replayed instead |
| reasoning in the response | n/a (native) | n/a (native) | a `thinking` block with empty text and the encrypted reasoning in its `signature`, only when the request asked for thinking | same | thoughts as `thinking` blocks |
| assistant `redacted_thinking` | forwarded untouched (it carries no `signature` field by design) | same | **dropped** | **dropped** | **dropped** |
| `model` field | rewritten: alias resolved (a superseded Haiku 4.5 id too, on Claude Code / Agent SDK–shaped requests with default sampling and the bare `quota` probe), `[1m]` client suffix stripped | rewritten to the OpenRouter wire slug (`or-nemotron-3-ultra` → `nvidia/nemotron-3-ultra-550b-a55b:free`) | replaced by the served upstream model (`src/provider/responses_request.rs:134`) | same | rewritten: alias resolved, `[1m]` client suffix stripped |
| top-level `thinking` config (`budget_tokens`, `disabled`) | forwarded; on Sonnet 5.6 and Opus 5.6 a `disabled` / `between_tools` becomes adaptive thinking at `low` effort ([details](#claude-thinking-off-on-sonnet-56-and-opus-56)) | forwarded | **dropped** (shape validated first) | **dropped** | **dropped** (`thinking_config`); every request asks for thoughts (`includeThoughts: true`) |
| base64 PNG/JPEG image on a user message | forwarded | forwarded | converted to `input_image` | converted | converted to `inlineData` (also WebP, HEIC, HEIF and base64 PDF) |
| image by URL, other media types, unknown blocks | forwarded | forwarded | **400** (never fetched) | **400** | **400** (never fetched), before any credential refresh |
| tools / `tool_choice` / `disable_parallel_tool_use` | forwarded | forwarded | converted; unnamed or undeclared tool → **400**; `web_fetch_*`, `code_execution_*` and `advisor_*`, which only Anthropic runs, are **dropped** (`server_tools`) | same | converted to `functionDeclarations`, `tool_choice` → `AUTO` / `ANY` / `NONE`; a tool without `input_schema` is **dropped** (`server_tools`); `disable_parallel_tool_use: true` is **dropped** when tools are sent (Gemini cannot forbid parallel calls) |
| web search (`web_search_*` tool; Claude Code's WebSearch) | Anthropic's servers search | forwarded | OpenAI's servers search; the pages, the text and the count come back as from Anthropic ([spec §R2](responses-compatibility/spec.md#r2--tools), 2026-12-29). Untested on the live gateway | same, on xAI's servers | **dropped** (`server_tools`) |
| deferred tools (`defer_loading`, `tool_reference`; Claude Code's tool search) | forwarded | forwarded | sent once loaded, as an `additional_tools` item where it was loaded; a reference to a tool that is not in `tools` → **400** ([spec §R2](responses-compatibility/spec.md#r2--tools), 2026-12-28) | sent once loaded, at the end of `tools`; same 400. Untested on the live gateway | a `tool_reference` → **400**; the deferred tools are sent from the start |
| `/v1/messages/count_tokens` | upstream count | **local chars/4 estimate** (upstream 404s) | local estimate; images → **400** | local estimate; images → **400** | local chars/4 estimate (no upstream count); Claude Code → the local **400** ([below](#gemini-no-cap-sent-thought-signatures-replayed)) |
| usage booked for activity and cost | the upstream `usage` counters (fresh input, output, cache read, cache write), the 1-hour part of the cache writes (`usage.cache_creation.ephemeral_1h_input_tokens`, clamped to the total) and the web-search count (`usage.server_tool_use.web_search_requests`), streamed (`message_start`, replaced by a cumulative `message_delta`) or not (`src/proxy/sse.rs` `extended_cache_writes` / `web_search_requests`, 2026-11-11), plus each `usage.iterations` entry the top level leaves out — advisor, compaction, a declined fallback attempt Anthropic bills (it streamed output, or its refusal category is in `BILLED_REFUSAL_CATEGORIES`) — under its own model and never as a request; a fallback-served turn is booked under the serving model (`src/proxy/sse.rs` `uncounted_iterations` / `fallback_served_model`, 2026-11-11) | same as Claude | `input_tokens − cached_tokens − cache_write_tokens` as input, `cached_tokens` as cache read, `cache_write_tokens` as cache write (both are parts of `input_tokens`), and its `cache_write_tokens_details.ttl_12h_tokens` as the 12-hour part of the writes; a `response.failed` / `response.incomplete` terminal keeps the usage it reports, streamed or not (`src/provider/responses.rs` `record_usage`, 2026-11-11); the finished web searches (2026-12-29) | same; the web searches as xAI counts them | output includes thoughts; cached prompt tokens as cache read ([below](#gemini-no-cap-sent-thought-signatures-replayed)) |
| answer length (`text.verbosity`; Messages has no such field) | n/a | n/a | `low`, as the native Codex client sends for every model in its picker ([below](#compared-with-the-native-codex-client)) | not sent | n/a |
| `prompt_cache_key` / `session-id` | n/a | n/a | one key **per shared prefix** (hash of the translated tools, else the instructions) | the same key, in the body only | n/a |
| top-level `system` | forwarded | forwarded | `instructions`, identical on every turn; a leading `x-anthropic-billing-header:` line is left out | same | `systemInstruction`, same rule |
| mid-conversation `role:"system"` message (Claude Code operator text: environment, skills, nested CLAUDE.md, task notifications, reminders) | forwarded | forwarded | a `developer` input item **at its own position** (never folded into `instructions`) — [spec §R8](responses-compatibility/spec.md#r8--operator-text-system) | same | user text `<system-reminder>…</system-reminder>` at its own position (held until a pending function call is answered); warning `system_message_as_user` — Gemini `contents` have no operator role |

¹ A `thinking` block with a missing or empty `signature` — what the Codex/Grok/Gemini translators
synthesize, since they have nothing to sign with — is refused by the real Anthropic API with
`Invalid signature in thinking block`, and OpenRouter's Messages schema requires the signature
too. So on **both** native-Messages groups those blocks are removed before relay, signed
blocks and `redacted_thinking` pass untouched, and a message left with an EMPTY content array
by the strip is dropped whole — an unsigned thinking-only turn has nothing valid to replay
(`src/provider/anthropic.rs:81-128`; OpenRouter reuses it at `src/provider/openrouter.rs:147`).
This is what makes a mid-session `/model` switch back to a native-Messages group survive.

Sources: matrix rows and their refusal reasons are enumerated in
[responses-compatibility/spec.md §2](responses-compatibility/spec.md#2-compatibility-matrix);
see [the counting contract](responses-compatibility/spec.md#r6--counting). The Gemini column is
[`gemini/spec.md`](gemini/spec.md) §R3–§R4 and `src/provider/gemini.rs` (`translate_request`,
`generation_config`, and `validate_request` for the omission names), with the `/v1/messages`
compatibility gate in `src/proxy/forward.rs` (`CompatTarget::Gemini`), 2026-10-15.

**Estimates are not usage.** Codex and Grok preflight uses a local `o200k_base`
reference over the translated text and schemas. Only Codex adds estimated message
and tool framing; Grok uses field counts. Neither is a verified match for the
subscription tokenizer. Opaque reasoning is excluded, but a tool argument named
`signature` is ordinary input. Source diagnostic traces still use characters divided by
four. For current context and pricing, use the provider's response measurements.

## Codex: no output-limit guarantee — `max_tokens` is not sent at all

This is the difference most likely to bite, so it gets its own section.

**Live receipt (2026-09-14, `gpt-6-astra` over the ChatGPT gateway):** the smallest possible
cap, `max_output_tokens: 1`, returned

```text
HTTP 400 {"detail":"Unsupported parameter: max_output_tokens"}
```

Because the gateway refuses that field, llmux **omits the cap entirely** and names it in
`X-Llmux-Omitted-Fields` (`src/provider/responses_request.rs:255-290`). It does not substitute
another field, clamp, truncate locally, or synthesize a `max_tokens` stop — a faked cap is a
lie about a budget.

**Practical consequence: on `gpt-*` there is no output-limit guarantee at all.** Your
`max_tokens` is not enforced weakly — it is not transmitted. Model choice, effort and prompt
are the only levers left, and they are *guidance*, not enforcement: nothing bounds the
response length.

**What the supporting sources do and do not establish** (read 2026-09-14):

- The official Codex client's Responses request struct — the complete serialized field list —
  has no cap field:
  [`codex-rs/codex-api/src/common.rs#L259-L285`](https://github.com/openai/codex/blob/3abbf9fe2c6b6910e9de61f6a0c5bb468f74b5c8/codex-rs/codex-api/src/common.rs#L259-L285)
  @ `3abbf9fe2c6b6910e9de61f6a0c5bb468f74b5c8`.
- The same body goes to both hosts; only the base URL differs between the ChatGPT
  subscription backend and the public API
  ([`model-provider-info/src/lib.rs#L370-L388`](https://github.com/openai/codex/blob/3abbf9fe2c6b6910e9de61f6a0c5bb468f74b5c8/codex-rs/model-provider-info/src/lib.rs#L370-L388)).
- [openai/codex#36180](https://github.com/openai/codex/issues/36180) is an **open feature
  request** to make that client send `max_output_tokens`. It describes the client's own
  request body — it is not an official statement about what the gateway accepts.
- Public `api.openai.com` — a **different endpoint**, stated here only as contrast — does
  document `max_output_tokens` as an upper bound including reasoning tokens
  ([openai-openapi `openapi.yaml#L34177-L34182`](https://github.com/openai/openai-openapi/blob/498c71ddf6f1c45b983f972ccabca795da211a3e/openapi.yaml#L34177-L34182)).
  Public-API support says nothing about the subscription gateway.

**Qualified conclusion:** no supported alternative output-cap field was found in the current
official Codex client or its docs, and `max_output_tokens` is live-rejected. That is *not*
proof that the gateway accepts no cap at all — a client struct is not a server allowlist, and
other field names are **untested** here. If one is ever shown to work, this page and the
translator change together.

## Grok: the cap is accepted, but it is not your cap

**Live receipt (2026-09-14, `grok-4.6` over the cli-chat-proxy gateway):**
`max_output_tokens: 1` returned HTTP 200 with `status: "incomplete"`,
`incomplete_details.reason: "max_output_tokens"`, visible text `Hello`, and usage
`output_tokens: 168` of which `reasoning_tokens: 167`.

Stated exactly: on that single request, a cap of 1 was accepted, the response terminated as
`incomplete` for that reason, one visible token came back, and 168 output tokens were
reported. It does **not** establish that the cap generally bounds visible tokens, nor that it
bounds any total llmux can predict, nor anything about what a subscription is charged.
llmux therefore forwards your value verbatim and attaches the `max_tokens_semantics` warning
instead of claiming budget equivalence.

llmux maps `incomplete_details.reason: "max_output_tokens"` to Anthropic `stop_reason:
"max_tokens"`, keeping the partial text and the true upstream usage — the reported
`output_tokens` is never reduced to the number you asked for (`incomplete_retains_upstream_usage`).

**Responses accounting (2026-12-18, local tests).** Native Codex and translated Codex/Grok
count the first terminal event's usage once, even on failure or incomplete output. Prompt tokens
split into cache reads, writes up to the remaining prompt, and fresh input. Extended writes are
part of writes; reasoning is already in output. Grok uses a recognized terminal `response.model`,
then the one from `response.created`, otherwise the resolved request model. Recognition
uses the same exact IDs as the built-in Grok rate table. A reported `grok-4.3` can
replace an older requested ID; `grok-4.30` cannot. `grok-4.7-build` uses
standard 4.7 rates; `grok-4.7-build-fast` is a distinct model, not a service-tier flag. Neither
`client_model` nor subscription ticks determine API-equivalent cost. Tests:
`wire_accounting_conserves_prompt_on_both_responses_paths` and
`wire_accounting_grok_books_the_reported_model_not_the_stamp`.

For translated Grok, the Messages model label comes from `response.created` unless
`grok.client_model` overrides it. A later model change affects accounting, not the streamed
or JSON label. An unfamiliar label is not a pricing key (2026-12-16, local test
`grok_created_stamp_is_independent_of_the_metered_model`).

For native Codex, the first terminal determines the JSON result and recorded stream outcome.
A missing, non-object or empty success envelope, a nested failure or a non-null response
error means HTTP 502 for JSON and a failed activity entry. A completion needs a nonempty
response ID or, when the ID is absent, `status: completed` with an output array. With a
valid ID, `response.completed` can also carry `status: incomplete`: JSON preserves the
partial output, reason and usage, and activity treats the turn as incomplete just as for
`response.incomplete` (`native_partial_output_survives_a_completion_envelope`). Other
nonterminal statuses are invalid. When present, `output` must be an array.
Reported usage is still priced, even if the envelope fails validation. No later terminal
can supply missing usage or rewrite the result. Native streaming clients
receive the original framed response events, including repeats. The adapter
will not repair an unterminated success that includes tool output items,
a mismatched ID or a nonterminal status; the SDK sees a failure instead
(2026-12-18, local tests `native_first_terminal_controls_json_stream_and_activity`
and `native_heartbeats_do_not_hide_the_terminal_or_repair_invalid_eof`).

For Messages translated to Codex or Grok, a nested failed status or error also wins over
a completion or token-cap event. JSON returns 502 and the stream ends in an error, not a
successful turn. Activity records the failure and keeps its reported usage.

A missing or null Responses `input_tokens` leaves fresh input unknown. Native Codex and
translated Codex/Grok still count numeric `cached_tokens` and `cache_write_tokens`, even
if neither input nor output is reported. Only a numeric prompt total bounds the cache
counts; 12-hour writes always require and cannot exceed the reported write count.
On the public Messages API, translated starts use zero input and output until the final
update. Aggregate JSON and the final stream delta supply zero for an unavailable input
or output count so strict clients can decode them. A wire zero alone does not prove
the request was free. Missing cache counters stay absent. Internal Messages frames for
Responses or Gemini clients do not add these placeholders.
Activity marks each missing side under `tokens.missing` and keeps the
known subtotal with `priced: false`. Without any numeric input, output, read or write
count, `tokens` stays absent or null. Explicit input and output zeros at known rates
remain a complete zero (2026-12-16, local tests
`wire_accounting_one_sided_responses_preserve_only_the_known_charge` and
`wire_accounting_sparse_cache_usage_survives_messages_translation`).
Messages streams combine prompt counts with cumulative completion updates. A serving
fallback replaces the previous attempt’s counts. Local token estimates and refusals cost
zero even after account selection if no inference was attempted. Native Claude
[`POST /v1/messages/count_tokens`](https://platform.claude.com/docs/en/build-with-claude/token-counting#pricing-and-rate-limits)
is free too: the returned input count is an estimate, not billed usage. An empty upstream
error on a generation request is not proof of a free request. Saved quotes are not rewritten (`wire_accounting_*`).
Gemini uses the last `usageMetadata` with numeric prompt, candidate or thought counts;
an empty object does not erase an earlier measurement. Without a numeric snapshot,
public Messages placeholders do not create an activity measurement. A numeric all-zero
snapshot stays a measured zero (`gemini_public_messages_usage_is_decodable_without_a_measurement`).

## Gemini: no cap sent, thought signatures replayed

Gemini is the Antigravity subscription backend, translated Messages ↔ Cloud Code
`streamGenerateContent` ([`gemini/spec.md`](gemini/spec.md); wire facts from live probes on
2026-10-15).

- **Claude Code is refused locally (2026-10-15).** The backend answered Claude Code requests
  with 429 `RESOURCE_EXHAUSTED` while the same account served Codex with 200 in the same
  minute (observation 2026-10-15). By owner decision, any request whose `User-Agent` starts
  with `claude-cli/` (Claude Code and its subagents) and that routes to the gemini group
  gets a local 400 `invalid_request_error` from the gate in `src/proxy/forward.rs`, on every
  method and path — `/v1/messages`, its `count_tokens` calls and `/v1/responses`; no
  request reaches Google. The message is the requested model,
  `: `, and then `gemini models are not available from Claude Code: Google's Antigravity backend refuses Claude Code requests, so llmux does not forward them. Use gemini from Codex: llmux run --codex -- -m gemini`.
  On `/v1/responses` it comes in the OpenAI error shape, elsewhere in the Anthropic one.
  `llmux run` also leaves gemini rows out of the Claude Code picker
  ([models](models.md#gemini)). Codex (`/v1/responses`) and other Anthropic-Messages
  clients are not affected; the rest of this section describes them.
- **No output cap is sent.** `max_tokens` is left out of the request (parity with the
  reference implementation named in `gemini/spec.md`) and named in the response headers; the
  backend applies the model's own cap (65,536 output tokens on 3.8 Flash in the live
  `fetchAvailableModels` read, 2026-10-15). A `MAX_TOKENS` finish maps to
  `stop_reason: "max_tokens"`. As on Codex, your `max_tokens` bounds nothing on this path.
- **Losses are named (incoming Messages).** On `/v1/messages`, Gemini reports what it leaves
  out exactly as Codex and Grok do: `X-Llmux-Omitted-Fields` and
  `X-Llmux-Compatibility-Warnings` list `max_tokens`, `thinking_config` (any non-null
  top-level `thinking`), `thinking`, `redacted_thinking`, `server_tools` (a tool without
  `input_schema`) and `disable_parallel_tool_use` (when it is `true` and a tool is sent), on
  streamed and aggregated responses alike. A request that sends `max_tokens` and a
  top-level `thinking` reports `max_tokens,thinking_config`. With
  `X-Llmux-Compatibility: strict`, any omission is a local 400 `invalid_request_error`
  (`gemini cannot serve this request without loss: …`) before any credential refresh,
  project lookup or upstream call.
- **Incoming Responses uses the same gate.** On Gemini, a Codex CLI request reports
  `max_output_tokens`, structured `text.format`, `tools.web_search` and, with functions,
  `parallel_tool_calls:false` as omissions. Strict mode refuses these before refresh or
  project lookup (`gemini_merges_adapter_losses_before_refresh_and_project_lookup`, 2026-12-15).
- **Thought signatures are the only reasoning carried across turns.** Tool calls Gemini emits
  carry a thought signature. llmux gives every call its own tool id (`toolu_gemini_…`, never
  Google's call id, which repeats across conversations) and caches the signature and
  Google's id under (session, that tool id) in a bounded in-memory cache. When the next turn
  replays the history, the call and its result go back upstream under Google's id (when
  Google sent one), with the signature attached (`src/provider/gemini.rs` `push_call` /
  `attach_signatures`; test `g7_conversations_sharing_a_session_replay_their_own_signatures`,
  2026-10-16). The backend refuses a replayed tool call that has no signature (400,
  live probe 2026-10-15). On a cache miss — for example after a daemon restart — the tool id
  goes up as sent and the first call of the turn gets the
  `skip_thought_signature_validator` placeholder instead (measured 200), so multi-turn tool
  use keeps working. Prior `thinking` text and the client's top-level `thinking` config are
  dropped (and named, see above). Thoughts stream back as unsigned `thinking` blocks, which the
  Claude and OpenRouter paths strip after a model switch (footnote ¹ above).
- **Sampling is forwarded, effort is the model id.** `temperature`, `top_p`, `top_k` and
  `stop_sequences` become `generationConfig.temperature` / `topP` / `topK` / `stopSequences`.
  The thinking level is chosen by the id. Every gemini row names it (`gemini-3.8-flash-low`,
  `gemini-4-neon-xhigh`; one row per level since 2026-11-21) and an alias is a fixed row
  (`neon` → `gemini-4-neon-high`), so the client effort is ignored for them. Only a bare
  family id (`gemini-4-neon`, `gemini-3.8-flash`; accepted, not advertised) takes the
  level from the client effort (`output_config.effort`, or Codex's `reasoning.effort`) and
  goes upstream as `<family>-<level>`; `xhigh` / `max` / `ultra` become `-xhigh` on Neon,
  Helium (`gemini-helium`, since 2026-12-22) and Hydrogen and `-high` elsewhere (`src/provider/gemini.rs` `FAMILIES`; tests
  `g2_gemini_4_families_take_the_level_from_the_client_effort` and the e2e
  `gemini_messages_ingress_streams_text_for_alias_and_window_ids`). No effort field and no
  `thinkingLevel` reach the backend; whether Gemini 4 also needs `thinkingLevel` is
  **untested** ([models](models.md#gemini)).
- **Content.** Base64 images (PNG, JPEG, WebP, HEIC, HEIF) and base64 PDFs become
  `inlineData`, including images inside `tool_result` content. URL sources, other media types
  and unknown content blocks are a local 400 that names the JSON path, before any credential
  refresh or upstream call.
- **Usage.** `output_tokens` includes Gemini's thought tokens; cached prompt tokens are
  reported as `cache_read_input_tokens` and excluded from `input_tokens`. `count_tokens` is a
  local estimate.
- **Account errors.** A 429 `RESOURCE_EXHAUSTED` parks the account for the `RetryInfo` delay;
  `QUOTA_EXHAUSTED` without a delay parks it until the known quota reset, else for an
  estimated hour. A 403 that names the Terms of Service or a suspension benches the account
  with an explicit message instead of rotating past it as a transient error.
- **Gemini tiers.** On a Google AI Plus account `gemini-4-argon` returns 404 NOT_FOUND (live
  probes 2026-10-15 and 2026-11-21 through `argon`), and so does Gemini 3.8 Flash (live probe
  2026-12-22), relayed to the client as an Anthropic error with status 404. Helium and Hydrogen
  are on every plan, Neon and Carbon need paid Pro, Ultra or Enterprise, Argon and Flash need
  Enterprise ([models](models.md#gemini), Antigravity models page read 2026-12-27).
- **Terms of service.** Google states that using Antigravity through third-party tools or
  proxies violates the Antigravity ToS, and it has suspended accounts for it; see
  [account types](configuration.md#account-types) before you add one.

## Coding turns on Codex and Grok

For incoming **Messages**, llmux forwards an explicit `output_config.format` JSON
schema as `text.format`. The default name is `response` and the default is strict.
The recognized title request keeps its `session_title` name. Function tools keep
explicit `strict` flags; omitted flags stay `false`. llmux does not rewrite optional
properties into required ones. A malformed control gets a local 400; each gateway
still decides which JSON Schema features it accepts. A client-side `StructuredOutput`
tool stays a tool. It does not turn every response into a schema-constrained answer.

The stream translator ignores empty frames and non-JSON heartbeats named
`ping` or `heartbeat` in the SSE header. Malformed Responses data still fails
an active turn. Arguments and text can arrive in deltas or final snapshots.
A confirmed empty argument string becomes an explicit `{}` in Messages;
an empty announcement alone is not confirmation.
A matching snapshot contributes just the missing suffix. An item close without
content stops deltas but can still receive its first complete snapshot. If the
gateway supplies a message ID and index separately, llmux waits for a link or
a single matching text snapshot. Two explicitly different IDs stay separate,
even for identical text. An unresolved message keeps its place from the first
fragment: later messages and tools wait rather than taking its position.
Once linked, both the ID and the index belong to the message. A tool cannot
reuse either. The queue holds at most 4,096 unresolved writes per turn.
If the final list omits messages, llmux checks each text part against both
queued and delivered text. A repeated opening is not another delta. An empty
content list contributes no text. An ambiguous match fails the turn.
Reasoning events do not displace unaddressed text. Repeated tool announcements
do not append arguments twice.

**Which call owns the input?** Item IDs, explicit output indexes and `call_id`
must agree. If argument deltas or a snapshot arrive under a missing ID or
index, llmux buffers them in order until the gateway links that address to
an announced call. An unaddressed incremental fragment belongs only to the
single call still open when it arrived, after applying any earlier queued
closes. A full snapshot may be a retry for an earlier call, even if only
one call remains open. Hidden reasoning and ignored items
keep their identities. A shorter final array can omit them, so its positions
are not output indexes. Only a verified full layout can supply a missing index.
Even then, a tool snapshot without an address can only repeat complete input
already received for that indexed call. It cannot introduce new arguments.
A terminal-only call needs its own call ID and name.

If a compact batch omits a same-name parallel call and both indexed calls
still lack input, a call ID alone is not enough to introduce arguments: the
snapshot needs an item ID or explicit index. A call that closes before its
input arrives no longer accepts deltas, but can still receive a final snapshot.
On an output cap, llmux can discard unlinked fragments that could belong only
to unfinished calls. They cannot confirm a call. Other missing links, ambiguous
matches and conflicting or duplicate IDs fail the turn (SSE `error` or HTTP 502)
before calls recovered from that batch are released. A later usage record
still counts once. See the local `ownership_*`, `sparse_text_*` and `sparse_tool_*`
converter tests (2026-12-16).

### Compared with the native Codex client

What a `gpt-*` model receives from Claude Code through llmux, next to what the
Codex CLI sends for the same model. Native values are from requests of the Codex
CLI 0.179.0 recorded with a local mock provider (2026-12-28) and openai/codex
`models.json` @ rust-v0.179.0.

| Part of the request | Codex CLI | Claude Code through llmux |
| --- | --- | --- |
| Reasoning effort, fast tier | the client's choice | the same values, resolved by llmux |
| Earlier private reasoning | sent back every turn | the same since 2026-12-28, when Claude Code asks for thinking (2.1.358 does so by default). Before, llmux sent back [an empty copy](responses-compatibility/spec.md#the-announced-copy-is-empty-2026-12-28), so the model began every step of a tool loop without its earlier reasoning. |
| Turns whose reasoning the model reads (`reasoning.context`) | `all_turns` for GPT-5.6 and later, no value for `gpt-5.5` | the same since 2026-12-29. Before, nothing was sent, to the same effect: all 11 models from GPT-5.6 on answered with `all_turns` then too (2026-12-29). |
| Progress and final-answer marks (`phase`) on earlier text | sent back | the same since 2026-12-23. Before, they were dropped. OpenAI: "[Dropping the phase can degrade performance](https://developers.openai.com/api/reference/resources/responses/methods/create)." |
| Answer length (`text.verbosity`) | `low` | `low` since 2026-12-23. Before, nothing was sent and the backend chose. |
| Notes added mid-conversation | `developer` items, in place | the same |
| `store`, `stream`, encrypted reasoning | off, on, requested | the same |
| Instructions | Codex's own prompt for that model | Claude Code's system prompt |
| Tools | `functions.exec`, which runs JavaScript that calls the client's tools, plus `clock` and `collaboration` | Claude Code's tools, one function each |
| A tool added during the conversation | an `additional_tools` item in place | the same since 2026-12-28. Before, a tool search was refused, and Claude Code sent all its tools and a rewritten first message instead. |
| Parallel tool calls | off; one `exec` script can take several steps | on |

Instructions, tools and parallel calls are the client itself, not the translation. llmux does not
rewrite another client's prompt or tools, so an answer can still differ from
the Codex CLI's.

**Side by side (2026-12-28).** `gpt-6.2-sol` at medium effort did two Python tasks, one run at a
time and through the same accounts. Hidden tests graded the result. `cron` asks for a schedule
library built from its specification, `ledger` for the repair of a small bookkeeping package.

| | Codex CLI 0.179.0 | Claude Code 2.1.358 through llmux | The same, llmux without the kept reasoning |
| --- | --- | --- | --- |
| `cron`, tests passed of 44, each run | 12, 20, 24, 42 | 39, 40, 42, 43 | 34, 38, 41 |
| `ledger`, tests passed of 29, each run | 23, 27, 29, 29 | 28, 29, 29, 29 | 28, 28, 28 |
| Earlier reasoning the model could read | all, until the account changed | all, until the account changed | none |
| Main conversation, input from the prompt cache | 89–96% | 93–96% | 92–96% |
| Main conversation, mean list price, `cron` and `ledger` | $0.14 and $0.16 | $0.24 and $0.25 | $0.13 and $0.18 |
| The same with its subagents | none started | $0.27 and $0.52 | $0.13 and $0.22 |

The last column is llmux at 1890ac5, the `main` of that day without the change. llmux was
updated on the test host during the comparison, so two runs on an older preview are left out
(40 and 29 passed).

- **The model does its work no worse in Claude Code than in its own client.** Three or four runs
  are too few to rank the two llmux columns.
- **Claude Code costs more.** The model takes more and smaller steps with its tools, and it
  starts subagents: about half of the `ledger` price.
- **Kept reasoning costs more too.** The model then works in more steps (`ledger`: 30 to 37
  against 15 to 28), and the main conversation cost more in both tasks. The subagents are
  mostly another matter: in every `ledger` run the first one started with the first answer,
  before any reasoning could be sent back.
- **Reasoning that is kept is used, mistakes included.** The model had to work out a number,
  run five commands and then write the number down. With its reasoning kept it copies the number
  (9 to 20 tokens), as in the Codex CLI. Without it the model had to work the number out again
  (277 to 343 tokens). The second look has a good side: it was right 5 of 5 times, while 3 of
  the 5 copied numbers were wrong from the start (Codex CLI: 0 of 5).
- **One skill is worth switching off for these models.** In all Claude Code runs together, 12 of
  13 subagents began by loading Claude Code's own `claude-api` skill: 30,000 tokens that the
  tasks did not need. Its description tells the model to read it whenever the prompt names
  Claude, and Claude Code's prompt does. `"skillOverrides": {"claude-api": "off"}` in Claude
  Code's settings hides it, from Claude models too (checked with 2.1.358).

**Claude Code runs its own tools.** For `claude-cli/` Messages requests,
including routed coding helpers, llmux waits to announce a tool until the
arguments are valid and the provider confirms the item or completes the turn.
An explicit `status: completed` can release the call before the turn ends.
If a later event links queued arguments to that call, llmux validates the
linking event before releasing the call. A repeat can omit the status, but
any explicit status other than `completed`, including `null`, fails the turn
before buffered calls are released. This cannot retract an earlier delivery.
A cap does not confirm a statusless call, even with complete JSON. Partial
text, reported usage and confirmed sibling calls survive. A failed status or
non-null error takes precedence over the cap reason: llmux retains usage but
does not release new calls from that terminal response. Other Messages
clients can receive partial argument deltas: never run a block after a parse
error or treat missing input as an empty object.

**Assistant phases.** Claude Code receives text without waiting for the
upstream phase. If the phase is known when a text block starts, llmux sends
it in `llmux_phase`. Without a usable tenant and `metadata.user_id`, llmux
sends no reference and cannot add a later phase to an already streamed block.
The non-streaming aggregate can still include a phase supplied at completion.

With a session identity, each unphased text block gets its own opaque
reference, even when an interleaved message resumes. After validating the
turn, llmux stores the provider-qualified phase and a fingerprint of the
tenant, session and exact text of that fragment (4,096 references in memory).
Only unchanged assistant blocks echoed by Claude Code in the same scope can
restore a late phase to the originating provider. Edited or joined fragments,
failed turns, eviction and restarts leave the reference unresolved. Native
Messages requests strip the extension. Repeated announcements of the same
text prefix do not duplicate it; a changed prefix fails the turn.

Local converter tests (2026-12-16): `buffered_completed_call_*`,
`confirmed_tool_closes_on_the_validated_argument_bridge_before_text`,
`completion_named_heartbeats_keep_the_turn_open_for_tools`,
`completion_malformed_data_is_not_a_named_heartbeat`,
`segments_unscoped_client_streams_text_and_confirmed_tool_before_terminal`,
`segments_split_text_replays_only_validated_wire_fragments_on_the_next_request`
and `segments_repeated_text_announcement_validates_each_original_prefix`.

Evidence (2026-12-15): `coding_controls_*`, `terminal_*`, `review_cap_*`,
`completion_rejected_tool_still_meters_the_first_terminal_once`,
`scoped_phase_streams_the_first_delta_then_binds_only_a_validated_snapshot` and
`claude_code_never_sees_an_interrupted_tool_or_loses_its_confirmed_sibling`.
Local fixtures and Claude Code 2.1.347 with scripted responses do not establish
live gateway acceptance of every schema.

## Reasoning continuity on Codex/Grok

This section applies to **incoming Messages**. Native Codex Responses preserves
caller-supplied encrypted reasoning and history. For Messages translation (since
2026-11-10, [spec §R4](responses-compatibility/spec.md#r4--prior-reasoning)), each
gateway's own encrypted reasoning **is** carried across turns: when the request asks for
thinking (`thinking.type` `enabled` or `adaptive`), the response carries it as a `thinking`
block with empty text and a `llmux-rs1:<codex|grok>:…` signature, and the next request
replays that block to the same gateway as a `reasoning` item, so a `gpt-*` or `grok-*`
turn resumes the previous turn's private reasoning. Codex reads it only on the account
that produced it, so llmux
[keeps the conversation there](schedulers.md#conversations-kept-on-their-account), for the
Codex CLI as well (tests
`a_codex_conversation_stays_with_its_reasoning_when_the_current_moves` and
`…_leaves_on_a_429_and_returns_to_most_of_its_reasoning`, 2026-12-28). When Codex does
not read reasoning it was sent, the daemon log says
`codex did not read reasoning this request sent back` and why. Other prior `thinking` blocks
(Anthropic-signed, the other gateway's) are still dropped; multi-turn text and tool
transcripts are unaffected. A request that does not ask for thinking gets no new
thinking block; signed blocks already in its history are still replayed. Beyond that switch, the top-level `thinking` config is
validated and then dropped: `budget_tokens` bounds nothing upstream and
`{"type":"disabled"}` does not stop these models from reasoning. Reasoning effort on these
groups comes from llmux's own resolution (`config.codex` / `config.grok`, `/effort`), not
from the Messages body — see [models](models.md) for the per-model effort menus. **Codex
`ultra` lands as `max`:** the catalog lists `ultra` for the sol / terra / astra tiers
(openai/codex `models.json`), but the codex backend takes `none`..`max` only — a probe on
2026-11-02 against gpt-6-astra, gpt-6.1-sol and gpt-5.6-terra returned 400 "Invalid value:
'ultra'". The codex CLI resolves Ultra before sending too (its Ultra is max reasoning plus
automatic task delegation, which llmux does not add), so llmux sends the strongest wire
level, `max`, whether `ultra` comes from the request or from the configured effort. Gemini's
tool-call thought signatures are the one form of carried reasoning; see
[Gemini](#gemini-no-cap-sent-thought-signatures-replayed).

### Codex persistent effort

`persistent` is Codex's persistent mode, listed only for `gpt-6.3-astra` (openai/codex
`models.json` @ 219674a). It is on that row's effort menu and in the TUI `e` cycle.

- **Wire value.** llmux sends it as `reasoning.effort: "disabled"`, the value the Codex client
  sends (openai/codex `reasoning_effort.rs`: "the Responses API calls it 'disabled'"). A request
  that already says `disabled` — a native Codex client on the Responses ingress — is read as
  `persistent`. Activity records `persistent`.
- **Other models.** A model without the mode runs `persistent` as its strongest level, like
  `ultra`: `max`, or `xhigh` below the gpt-5.6 family. `disabled` never reaches them.
- **Turn instructions.** The effort alone changes little: on 2026-12-14 a counting problem took
  1,256 output tokens with it and 1,034 at `high`. The Codex client adds per-turn instructions
  from the model catalog's `persistent_turn_budget` — work persistently, use the 24-hour budget,
  check before ending the turn — and a deadline. On incoming Messages llmux adds the same
  developer message as the last input item, with the deadline 24 hours after the start of the
  current 12-hour UTC window (Codex renews a 24-hour deadline every 12 hours of a turn; a proxy
  sees requests, not turns). Only agent turns — requests with tools — get it; a tool-less
  request (compaction, a summary, a title) is one generation and keeps no budget, even when the
  effort comes from a configured override. The same problem then took 2,039 tokens and checked
  its answer.
  Codex's sentence about its `clock.curr_time` tool names a shell command instead. Codex's
  longer `persistent_instructions` are not sent: they direct Codex-only tools. The Responses
  ingress adds nothing — a native Codex client sends its own.
- **Choosing it from Claude Code.** Claude Code accepts only `low`..`max` for `--effort`. A
  Claude Code client asks for `persistent` with the `x-llmux-effort` request header, for example
  `ANTHROPIC_CUSTOM_HEADERS="x-llmux-effort: persistent"`. The header sets the effort of the
  session's own codex requests on incoming Messages. It does not apply to llmux-internal requests
  — titles, status lines, quota checks and helper turns (subagents, compaction, summaries) keep
  their own effort, so they never become 24-hour turns — nor to the Responses or Gemini API
  ingress, where a native client sends its own effort. Claude, Grok, Gemini and OpenRouter
  requests are sent unchanged, and the header itself is not forwarded to Anthropic or OpenRouter.
  A configured `codex.reasoning_effort` still wins over the header.
- **On other backends.** A Responses request with `persistent` or `disabled` that a non-codex
  backend serves (Claude, OpenRouter, Grok, Gemini) runs `max`, and the response reports the
  change in its compatibility warnings.

## How to check any request yourself

When a translated request (Codex, Grok, or Gemini on incoming Messages) loses something, the
response you receive names it
(`compatibility_header_pairs` in `src/proxy/forward.rs`). A faithful request carries none of these
headers at all, so their **presence** is the signal:

| Header | Meaning |
| --- | --- |
| `X-Llmux-Omitted-Fields` | fields that were **not** sent upstream (e.g. `max_tokens` on Codex and Gemini, `thinking`, `thinking_config`, `server_tools`) |
| `X-Llmux-Compatibility-Warnings` | the omissions plus semantic caveats (e.g. `max_tokens_semantics` on Grok, `web_search.blocked_domains` on Codex) |
| `X-Llmux-Token-Count: estimate` | local reference estimate, not a measured provider count |

Two ways to act on them:

- **Inspect** — open the raw request/response viewer in the dashboard
  ([AI debugger](ai-debugger.md)) and read the headers and the actual upstream body.
- **Refuse** — send `X-Llmux-Compatibility: strict` and any of the losses above becomes an
  HTTP 400 *before* upstream traffic. Since normal clients always send `max_tokens`, strict
  mode rejects Codex and Gemini requests rather than pretending to enforce a budget.

For incoming OpenAI Responses the headers name the client's fields, for example
`max_output_tokens` rather than the intermediate Messages field `max_tokens`
([Gemini](#gemini-no-cap-sent-thought-signatures-replayed)).

The headers are stamped on both terminal legs of a served request — streamed SSE and
aggregated JSON — so the same request reports the same losses either way. They ride a
response llmux actually produced; do not expect them on an upstream failure. Headers and WARN
logs are diagnostics, **not** a promise that Claude Code shows you a warning — it does not.

## Known unknowns

Stated so nobody reads a gap as a guarantee:

- Whether any non-`max_output_tokens` output cap works on the Codex gateway — **untested**.
  The official client sends no cap field and `max_output_tokens` is refused; neither fact
  enumerates the gateway's server-side allowlist.
- What Grok's cap bounds in general — **unmeasured**. One fixture showed a cap of 1 returning
  one visible token alongside 167 reasoning tokens; that is a single observation, not a rule.
- Whether the gateways accept `temperature` / `top_p` / `top_k` / `stop_sequences` at all —
  **untested**; llmux refuses them locally rather than forwarding on a public-API assumption.
- Whether the Antigravity backend honors any output-cap field — **untested**; llmux sends none.
- Whether the Antigravity backend applies the forwarded `temperature` / `top_p` / `top_k` /
  `stop_sequences` as the public Gemini API documents — **untested**.
- Any Gemini 4 model (Neon, Carbon, Hydrogen, Argon) on a paid account, and the
  `gemini-4-<name>-<level>` ids llmux sends for them since 2026-11-21 — **untested**; the only
  probes are the Plus account's 404s (2026-10-15, 2026-11-21) ([#244](https://github.com/2lab-ai/llmux/issues/244),
  [#310](https://github.com/2lab-ai/llmux/issues/310)).
- Billing: none of the probes above establish what a subscription is charged.
- Every probe is a single fixture on a single model on a dated snapshot of a gateway that can
  change without notice.

## Adding or changing a provider

Any provider/model integration or semantics mapping change must audit these axes and update
this page **in the same PR** — the rule and its checklist are in
[`rules/documents.md`](../rules/documents.md).


## OpenAI Responses frontend (2026-10-07)

The matrix above describes **Anthropic Messages ingress**. With `llmux run --codex`,
Codex sends Responses and the following additional contracts apply:

| Axis | Codex subscription backend | Claude Agent SDK backend |
|---|---|---|
| Endpoint/auth | Native gateway Responses, leased Codex token; ingress Bearer is a llmux key | Official SDK 0.3.354 (Claude Code 2.1.354, the Opus 5.6 / Sonnet 5.6 floor; pinned 2026-12-22, was 0.3.321), isolated leased Claude OAuth/API key; no direct HTTP fallback. Inline settings go on argv (`settingsDelivery: 'argv'`), and `CLAUDE_CODE_DISABLE_REPLAYED_THINKING_PROBE=1` turns off Claude Code's resend of an unknown gateway 400/422 without earlier thinking (one identical resend remains, measured; [below](#claude-thinking-off-on-sonnet-56-and-opus-56)) |
| Output cap | A positive `max_output_tokens` is omitted with headers; strict mode rejects it. `null` means no cap in either mode (`responses_native_null_cap_is_unset_in_both_modes`, 2026-12-15). | A positive cap maps to SDK `CLAUDE_CODE_MAX_OUTPUT_TOKENS`; `null` is unset. |
| Reasoning | Native items/encrypted content preserved; existing model effort policy applies | SDK effort mapped (`minimal` → `low`, `ultra` → `max`, `none` and no effort → thinking off); on Sonnet 5.6 and Opus 5.6, which cannot turn thinking off, thinking off becomes adaptive thinking at `low` effort ([below](#claude-thinking-off-on-sonnet-56-and-opus-56)); foreign reasoning history omitted + headers; private signatures are not fabricated |
| Structured output | Native `text.format` reaches the gateway | SDK outputFormat validates the supplied JSON Schema; object and scalar/array/null results return as JSON text |
| Tools/images | Native function/custom/namespace/additional-tools payloads preserved | Structured transcript and MCP definitions; caller executes tools in Codex; string custom inputs and namespaces restored; user/tool-result images retained |
| Controls | Native fields reach gateway except reported cap omission | `temperature`, `top_p`, forced tool choice and `parallel_tool_calls:false` rejected400; verbosity omitted+reported |
| Streaming/errors | Native SSE; nonstream aggregates completed output items, including gateway terminals with empty output | SDK Messages SSE converts to Responses; malformed tools/truncated streams fail, never become successful executable calls |
| Usage/counting | Gateway input/output/cache counters; output includes reasoning; cache writes are a part of input and booked as cache writes; failed/incomplete terminals keep their usage | Real SDK usage, including internally completed web-search rounds; no token-count endpoint or synthetic tokenizer claim. The bridge sums numeric counters (and the numeric fields of the `cache_creation` TTL split and of `server_tool_use`) and forwards each round's advisor / compaction `usage.iterations` entries, booked under their own model; fallback entries are not forwarded (merged across rounds they would read as declined attempts), so a fallback turn on this path keeps the requested model and books no declined attempt (`bridge/claude-agent.mjs`, `bridge.test.mjs`, 2026-11-11) |

Evidence: `tests/e2e.rs::responses_*`, `src/proxy/responses.rs::tests`,
`src/proxy/sse.rs::tests::sdk_internal_round_totals_replace_initial_usage`, and
`bridge/*.test.mjs` (actual pinned SDK against localhost mock), 2026-10-07.
[Codex frontend guide](codex-frontend/README.md) explains installation, client
configuration and unsupported stored/background response features. Claude SDK
adds its own identity/reminders: role/content preservation is not byte-identity.

### Claude: thinking off on Sonnet 5.6 and Opus 5.6

**Measured** (raw `/v1/messages` through the daemon on the owner's Mac, Claude Code system
block, 2026-12-22, [table](https://github.com/2lab-ai/llmux/pull/393#issuecomment-7939028944)):

- `thinking: {type: "disabled"}` → 400 on every current id tried: `claude-opus-5-5`,
  `claude-opus-5-6`, `claude-fable-5-2`, `claude-sonnet-5-6`.
- `thinking: {type: "between_tools"}` → 200 on `claude-sonnet-5-5`; 400 on
  `claude-sonnet-5-6` and `claude-opus-5-6` ("thinking.type.between_tools is not supported
  for this model").

Anthropic documents the Sonnet 5.6 half ("Thinking can't be disabled") and replaces thinking
off with adaptive thinking at `low` effort ([what's new in Sonnet 5.6](https://platform.claude.com/docs/en/models/sonnet-5-6/whats-new-sonnet-5-6),
read 2026-12-22). `sonnet` and `opus` float onto the 5.6 models on 2026-12-22, so a caller's
thinking off that worked on 5.5 would start failing there.

**What llmux does** for a model that cannot turn thinking off (`claude_thinking_always_on` in
`src/catalog.rs`: `claude-sonnet-5-6` and `claude-opus-5-6`, their `[1m]` and dated spellings,
and `sonnet` / `opus`, which resolve to them):

- **Native Messages** (Claude Code and other Messages clients): an explicit
  `thinking: {type: "disabled"}` or `{type: "between_tools"}` is sent as
  `thinking: {type: "adaptive"}` with `output_config.effort: "low"`, unless the body already
  names an effort (`keep_thinking_on` in `src/provider/anthropic.rs`). Every other body is
  forwarded as before.
- **Agent SDK** (Codex Responses and agy requests): the same rewrite, plus effort `none` becomes
  `output_config.effort: "low"` with adaptive thinking (`shape_claude_sdk_body` in
  `src/proxy/forward.rs`). Before, it became `disabled`. The body also carries
  `_llmux_thinking_always_on: true`, so the bridge's own default for a request with no effort
  is adaptive at `low` too, not `disabled`. llmux drops a copy of that field already in the
  body and sets its own. An effort the client set is kept.
- **Unchanged here:** every other Claude model. On the Agent SDK path `none` still becomes
  `disabled`, and on the native path a client's `disabled` is still forwarded, though the
  measurement above shows Opus 5.5 and Fable 5.2 refuse it too. That is a separate change.

Claude Code 2.1.334 and later resend a request whose thinking setting the model refused,
without the setting, which costs a round trip; sending adaptive thinking up front avoids it.
The bridge's `CLAUDE_CODE_DISABLE_REPLAYED_THINKING_PROBE=1` is a different switch: it stops
the resend of an unknown gateway 400/422 *without earlier thinking*. Measured on the pinned
0.3.354 against a mock gateway, an unknown 400 or 422 still goes upstream twice with it set
(three times without), and reaches llmux as the SDK's `unknown` (502), not as the 400 / 422
(`sdk-integration.test.mjs`).

Evidence: `provider::anthropic::tests::normalize_body_keeps_thinking_on_where_it_cannot_be_turned_off`,
`proxy::forward::tests::explicit_thinking_off_on_the_5_6_models_is_adaptive_thinking`,
`catalog::tests::only_the_5_6_families_keep_thinking_on`, the e2e tests
`native_messages_keep_thinking_on_where_it_cannot_be_turned_off` (captured upstream body) and
`the_5_6_models_reach_the_agent_sdk_with_thinking_on` (captured bridge request),
`bridge.test.mjs` and `sdk-integration.test.mjs` (the pinned SDK sends adaptive thinking at
`low` to a mock endpoint), 2026-12-22. The rewritten requests have not been probed live.

## Claude Code auto-mode monitors

**2026-10-07 compatibility exception, extended to Grok 2026-11-12:** a recognized
Claude Code security monitor for a recently observed Codex main session uses
`claude_code.auto_classifier_model` (default alias `luna`); for a Grok main session it
uses the Grok pin (`grok` alias). Both run at medium effort and do not inherit global
main-model effort (including `grok.reasoning_effort`) or fast mode. A session's startup
warmup (main identity, `max_tokens: 1`, no tools) seeds an unknown session's provider. Tenant plus
normalized device/session identity isolates concurrent sessions. Main CLI turns
(including tool-result continuations) update context; subagents and harness control
requests do not. The state has a six-hour TTL, 4096-entry cap, and no disk recovery.
Unknown sessions retain normal routing; an unavailable Codex or Grok group does not
fall back to Claude for a mapped monitor. This is a transport/model change, not an
authorization policy replacement or an assurance that two models judge identically.

| Axis | Monitor behavior and evidence (2026-10-07) |
| --- | --- |
| Prompt and output | Policy/transcript forwarded through existing Responses text conversion. Both severity stages supported: Stage 1 closing tag, Stage 2 optional closed `<thinking>`, severity 0–100 and optional category. Historical block yes/no supported when named by system contract. `src/proxy/auto_classifier.rs`; unit tests `severity_stage_one_stop_and_stage_two_thinking_are_preserved`, `historical_block_contract_and_unknown_shapes` |
| Stop and cap | Only a recognized single `</severity>`/`</block>` stop may be removed from provider input and applied to the completed, validated output. Actual closing delimiter is excluded and `stop_reason/stop_sequence` are set truthfully. `classifier_local_stop` warning is returned. `max_tokens` is still omitted/reported: no output-token/billing-cap promise. Generic stop refusal and strict original-control validation remain. E2E `auto_classifier_strict_policy_and_generic_stop_refusal_remain` |
| Reasoning | Request-owned medium effort; original top-level `thinking` remains omitted/reported. No prior-reasoning continuity added. Textual Stage 2 `<thinking>` is validated and preserved; provider reasoning summaries are excluded from the delivered verdict. E2E `auto_classifier_gpt_session_routes_luna_and_preserves_severity_stop` sets global ultra to prove override isolation |
| Tools/images | Monitor requests must have no tools. Existing image/content refusal and conversion policy is unchanged. No classifier result is turned into a tool call or fabricated native safeguard evaluation |
| Streaming/errors | Both client modes buffer and validate the complete actual verdict. Successful upstream stream buffer cap 1 MiB, total request deadline 60 seconds; malformed, failed, incomplete, truncated or oversized output produces an error, never partial approval. E2E `auto_classifier_stage_two_streaming_and_nonstreaming_preserve_real_verdict`, `auto_classifier_failed_incomplete_and_oversize_streams_never_expose_verdict`, `auto_classifier_silent_stream_errors_without_success_verdict` |
| Usage/counting | Original upstream usage retained, including reasoning. Count endpoint never learns main context or uses this adapter. Raw request remains original; translated upstream and activity identify the configured effective model/medium. E2E `auto_classifier_streaming_stage_one_and_raw_provenance`, `auto_classifier_unknown_session_other_endpoint_and_disabled_routing_are_unchanged` |
| Auth/endpoint | Existing Codex subscription credentials and `/responses` endpoint; no public OpenAI API assumption. E2E first regression proves success with no Claude account; `auto_classifier_codex_unavailable_never_falls_back_to_claude` covers configured fallback policy too |
| Grok (2026-11-12) | Same adapter on the Grok `/responses` gateway: the body names bare `grok` (resolves to the pin), request-owned medium effort overrides `grok.reasoning_effort`, `max_tokens` is forwarded with the existing `max_tokens_semantics` warning (live: Stage 1 cap 64 at medium effort completed with 550 reasoning + 7 visible tokens, so the cap did not cut the verdict), verdict buffering/validation/stop handling unchanged. Only a monitor naming a Claude tier is rerouted; an explicit non-tier monitor model keeps normal routing (E2E `harness_monitor_naming_a_non_tier_model_is_not_rerouted`). E2E `harness_requests_in_a_grok_session_use_the_grok_pin_at_lower_effort`; live replay of a captured CLI 2.1.322 Stage 1 monitor (106k-char policy) against `grok-4.7` on 2026-11-12: HTTP 200, `<severity>8`, `stop_reason: stop_sequence`, upstream `reasoning.effort: medium`, no Claude account configured |

These are mock-based routing/contract receipts, not live safety-quality equivalence
claims. The real CLI 2.1.292 Stage 1 wire shape was observed on 2026-10-07:
Sonnet request, max_tokens 64, disabled thinking, no tools, stop `</severity>`,
nonstream response `<severity>5` with a stop-sequence reason. Stage 2's no-stop
8192-token request and thinking/severity/category parser were inspected in the
installed 2.1.292 client. Test prompts are sanitized synthetic fixtures; no full
user transcript or credential is committed.

### Claude Agent SDK account errors

The pinned SDK's typed error is distinct from an arbitrary HTTP 403. Before any
client stream starts, `oauth_org_not_allowed`, `account_on_hold` and
`verification_required` (403), and `billing_error` (402), reject the leased
credential and retry the same request with another eligible account. The existing
fingerprint guard prevents a stale response from benching a replacement credential.
The same organization-rejected credential was also observed returning native
Messages HTTP 403 (`oauth_not_allowed_for_organization`), so this is not inferred
to be a local SDK-only setting restriction. These restrictions do not rotate
OAuth refresh tokens. `authentication_failed`
(401) retains the single forced refresh followed by normal authentication failover.

Request/model errors (400/404) leave account health unchanged. Rate limits retain
429 scheduling. Overload, cloud-credential setup errors and server/unknown errors
remain transient; cloud setup failures do not refresh a Claude OAuth token.
The SDK's synthetic `max_output_tokens` warning is followed by its real
`max_tokens` stop and becomes an incomplete Responses result, not an account error.
Once output has started, a later failure terminates that stream and is not replayed
as a fresh request on another account.

Evidence: `bridge/*.test.mjs` audits the SDK enum and actual SDK error sequence;
`tests/e2e.rs::responses_sdk_*` drives the Rust subprocess and HTTP lifecycle.

## Claude Code internal tasks

**2026-10-07, generalized 2026-11-12** ([design](../.prd/27-claude-code-harness-requests.md)):
recognized implicit requests in a Codex main session use the configurable
Opus→`terra`, Sonnet→`terra`, Haiku→`luna` alias mapping (Opus was `sol` before
2026-11-12). In a Grok main session they stay on the `grok` alias with a lowered
request-owned effort: low for title/quota/status, the client's effort capped at
low/medium/high for Haiku/Sonnet/Opus helpers. The notification status classifier
(`A user kicked off a Claude Code agent…`, CLI 2.1.322) is a recognized utility
request, classified `status`. The same tenant
and normalized session isolation used by monitors applies. Main execution requests
remain authoritative even if their text resembles a title/compaction prompt;
subagents cannot overwrite that choice. Unknown sessions are unchanged, apart from
an exact initial `quota`/`max_tokens:1` probe or captured no-tools session-title
request carrying fresh `llmux run` launch context. A title can arrive before the
first main turn (live 2026-11-12: 70 to 350 ms earlier); the session's own warmup,
which names the current main model, seeds the session first, and a title in a session
with no warmup (after `/clear`) waits up to 3 seconds for the first main turn — E2E
`harness_title_after_clear_waits_for_the_first_main_turn`. E2Es
`internal_routing_title_before_first_main_uses_fresh_hint_without_seeding_session` and
`harness_title_before_first_main_follows_the_gpt_warmup` cover that order, configured
aliases, stale hints and observed Claude priority; `harness_warmup_never_overrides_a_main_turn_and_codex_tiers_avoid_sol`
covers warmup precedence. Mapped requests never fall back to Claude on Codex or Grok
exhaustion.

| Axis | Internal-task behavior and evidence (2026-10-07) |
| --- | --- |
| Output/cap | Native title `{title:string}` JSON schema maps to Responses `text.format` with `name:session_title`, `strict:true`, on Codex and Grok (live 2026-11-12: the Grok `cli-chat-proxy` gateway accepted it for `grok-4.7` and returned `{"title":"…"}`; Codex `gpt-6-luna` likewise). Other title schemas fail locally. `max_tokens` remains omitted/reported, including the quota probe's `1`: this is an availability probe, **not** a one-token billing guarantee. E2E `internal_routing_title_schema_temperature_and_effective_model_both_legs`; strict schema accepted by real Codex Luna gateway probe on 2026-10-07 |
| Generation controls | Only recognized no-tools session titles may omit the captured default `temperature:1`; omission is reported in compatibility headers. Other temperatures and generic sampling/stop controls retain local 400. Strict mode validates original controls and refuses loss. Same title E2E |
| Reasoning | Titles/quota use request-owned low effort; workers preserve valid client effort independently of global main settings. Prior thinking/continuity policy unchanged; security remains medium. E2E `internal_routing_configured_tiers_and_security_override_do_not_hijack_main_switch` |
| Tools/images | Helpers/subagents use existing bounded client-tool and image conversion/refusal policy. Title/quota signatures require no tools; no new tool or image support is implied. `src/proxy/internal_requests.rs` |
| Streaming/errors | Titles/helpers use normal streaming or JSON aggregation, with actual effective model identity. Monitor-only verdict buffering, 60-second deadline and 1 MiB cap do not apply to workers. Provider protocol failures retain existing error behavior; no title/verdict is fabricated. Same title E2E tests both modes and global client-model override |
| Usage/counting | Genuine `x-codex-*` quota headers are preserved; `x-llmux-quota-source:codex` and `x-llmux-quota-mode:availability` identify the probe. No Anthropic utilization/reset/status headers are invented. Claude Code's native quota consumer cannot display Codex percentages from these headers; HTTP 200 only establishes availability. Count endpoints never consume launch hints or change context. E2Es `internal_routing_initial_quota_uses_validated_hint_and_real_codex_headers`, `internal_routing_unknown_session_pinned_count_and_disabled_are_unchanged` |
| Auth/endpoint | Existing Codex subscription credentials/gateway are used; no new credentials or public OpenAI API assumptions. Reserved launch header is removed before forwarding, other custom headers preserved. Original ingress bytes remain in raw logs; effective upstream model is logged. E2E configured tiers verifies Claude switchback and no hint leakage |

Captured native title fingerprint: `You are naming a coding session so the user can
pick it out of a long list of sessions.` with `<session>…</session>` input, empty
tools, temperature 1 and `{title:string}` schema (Claude Code 2.1.292). This also
fixes the activity label from `user` to `title`. No new prompt text is injected.

Startup context requires `x-llmux-claude-launch-time` (Unix milliseconds) within
120 seconds and not in the future; both reserved headers are stripped upstream.
Expired, missing or invalid timestamps leave unknown sessions unchanged. Remote
clock skew can suppress bootstrap. Session state remains ephemeral: a daemon
restart inside that short window can reuse launch context until a main turn is observed.
