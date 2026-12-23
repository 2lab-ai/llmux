# Codex frontend

Run the installed Codex CLI through llmux:

```sh
llmux run --codex
llmux run --codex -- exec -m sol 'Explain this repository'
llmux run --codex -- exec -m haiku 'Run the tests and explain failures'
llmux --remote server:3456 run --codex
```

Codex is a second client of the same daemon: the same account pool, model routing,
schedulers and usage history that serve Claude Code serve Codex. `llmux run --codex`
remains available on both channels; `llmux env --codex` (manual shell wiring)
joined stable in v0.2.25 — see
[release availability](../operational-reference.md#release-availability). llmux does
not synchronize Codex and Claude Code settings, hooks or skills; a shared cross-CLI
configuration is an idea under consideration, not a shipped feature.

The default `llmux run` still launches Claude Code. Both launchers share daemon
readiness/version handling, `--force`, remote configuration, account scheduling,
credential refresh, quota failover, tenant attribution and usage history. Arguments
after `--` go to the selected client; its working directory and exit code are retained.
Install Codex CLI on the client machine. For Claude models through Codex, install
Node.js 18+ and npm on the **daemon host**. On the first such request llmux installs
the pinned official Claude Agent SDK from its embedded lockfile into an isolated
cache. A failed installation returns an actionable error and may be retried.

The launcher supplies a session-only Codex provider pointing to `/v1/responses`.
It does not edit `~/.codex/config.toml` or replace Codex login credentials. The
provider uses the configured llmux proxy/remote key through a dedicated environment
variable. A remote daemon needs a configured `remote.api_key` or client key.

## Models and tools

The `/model` picker uses llmux's catalog, effort menus and context windows. Native
Codex coding instructions are reused from the local Codex model cache when present;
a self-contained coding prompt is used otherwise. Claude models use direct client
tools. Catalog aliases such as `opus`, `haiku`, `sol`, `astra`, `gemini`, `argon` and `neon` also work with `-m`.
`--no-model-picker` skips the catalog fetch/injection; an explicit
`-c model_catalog_json=...` keeps the user's catalog. User model/config options
follow the injected defaults and win.

Codex models retain their native Responses history, encrypted reasoning, custom
and namespaced tools. Claude models run through the actual Claude Agent SDK with
the selected llmux account. Caller tools are exposed to the model but **execute
in Codex's client sandbox**. Their IDs, arguments and results survive subsequent
turns. The SDK uses a private cwd/HOME with project settings, plugins, skills,
hooks and unrelated inherited credentials disabled. SDK-owned web search runs
inside the SDK when the caller enables server web search. SDK identity and
continuation reminders are additional to the caller's conversation.

Grok, OpenRouter and Gemini models use Responses-to-Messages conversion followed by their
existing provider adapters; they do not use the Claude SDK. These are bounded
translated paths, not full native Responses parity. The installed native-Codex/Claude
release smoke receipts do not establish live Grok/OpenRouter/Gemini parity. Every Gemini
row has an empty effort menu: the thinking level is the id (`gemini-3.8-flash-low`,
`gemini-4-neon-xhigh`, one row per level, as in Antigravity's picker), and the Gemini
adapter replays each tool call's thought signature on the next turn.

On Grok, `developer` and `system` input items stay in order as developer messages;
only top-level `instructions` sets the prompt prefix. With function tools, Grok
receives `parallel_tool_calls:false` even without an explicit `tool_choice`,
function `strict`, and the original named JSON Schema `text.format`. A forwarded
`max_output_tokens` carries the warning `max_output_tokens_semantics`: it is not
a guaranteed total generation budget. Grok preserves known assistant phases
(`commentary`, `partial_answer`, `final_answer`) on input and output. A missing
phase does not delay later text deltas or validated tool arguments. If a phase
arrives only in the terminal snapshot, `response.output_item.done` events wait
so they carry the right labels in output order. A missing or unknown phase
stays absent. The client sees `phase`, not the internal Messages extension.
An unknown input phase is reported as `input.phase`.

On Claude, Gemini and OpenRouter, llmux moves `developer` and `system` items to
the prompt prefix. If they followed conversation content, the warning is
`operator_position`. These routes also report `input.phase` as omitted.
Claude's SDK and Gemini report `tools.strict` when a function requests
`strict:true`; they cannot enforce that request.

On translated routes `X-Llmux-Omitted-Fields` names dropped controls and
`X-Llmux-Compatibility-Warnings` also lists changes in meaning. Foreign
`reasoning_history` and `text.verbosity` are omitted. Codex persistent effort
(`persistent` or `disabled`) maps to `max` subject to backend limits, with a
`reasoning.effort` warning. Grok also warns when a model limit or configured
override changes the requested effort (for example, `none` becomes `low` on
Grok 4.7). A capped reply retains partial text and usage, but does not report
an interrupted tool as completed. Grok, Gemini and OpenRouter omit `tools.web_search`
and non-default `service_tier`. Gemini and OpenRouter also omit structured
`text.format`; Gemini omits the output cap, function strictness and the ban on
parallel calls.

`text.format.type: "text"` is the default and needs no warning.
Native Codex forwards `json_object` unchanged. The Claude SDK, Grok, Gemini
and OpenRouter translations omit it and report `text.format` in both headers:
the reply need not be JSON. Strict mode refuses it before refresh or dispatch.
An invalid format type returns 400 in either mode. These are proxy behaviors,
not live gateway guarantees (mock HTTP tests `translated_controls`, 2026-12-16).

Claude's SDK cannot enforce `parallel_tool_calls:false`, non-auto/non-none
`tool_choice`, `temperature`, `top_p` or an explicit non-default `service_tier`; these are explicit HTTP 400 errors.
`exec --output-schema` maps `text.format` JSON Schema to the SDK structured-output
API; the validated result returns as JSON text. A supplied output cap applies per
SDK model call, so internal schema/search rounds report `max_output_tokens_semantics`
rather than claiming a total Responses budget. Claude effort `none` disables
thinking; `minimal` maps to `low` and `ultra` to `max`, with a compatibility warning
(and strict-policy rejection) for the latter two mappings.
Foreign encrypted reasoning is omitted when switching to Claude and reported in
compatibility headers. `text.verbosity` has no SDK equivalent and is reported as
an omission. For Codex subscription accounts `max_output_tokens` is omitted and
reported, as with `max_tokens` on the Claude Code frontend; it is not a token cap.
`X-Llmux-Compatibility: strict` rejects these reported losses before refresh or
upstream traffic. See [provider compatibility](../provider-compatibility.md).

Claude account restrictions reported by the SDK (organization access, account hold,
verification or billing) exclude that credential and retry the request on another
eligible account before streaming. Expired authentication still uses llmux's normal
refresh path. Request errors do not disable accounts; see the
[error mapping](../provider-compatibility.md#claude-agent-sdk-account-errors).

Native cross-model subagents (an agent file with `model: gpt-6-astra[1m]` or
`grok-4.7`) were measured on the Claude Code frontend — see
[multi-model agents](../multi-model-agents.md). An equivalent on the Codex frontend
has not been measured; this guide makes no claim about it.

## HTTP and activity

- `POST /v1/responses` (also `/responses`): text, images, tools, streaming or JSON.
- `GET /v1/models`: OpenAI-shaped model list. `/llmux/models` retains llmux metadata.
- Authentication: `Authorization: Bearer <llmux-key>` or `x-api-key`. Conflicting,
  malformed and unknown explicit OpenAI credentials are rejected, including locally.
- Send the full conversation with `store:false`; stored responses,
  `previous_response_id`, `conversation` and background jobs are not implemented.
- On translated streams and JSON replies, usage updates are cumulative. A missing
  counter keeps its previous value; an explicit zero resets it. `input_tokens`
  includes fresh, cache-read and cache-write tokens. `input_tokens_details`
  exposes `cached_tokens` and, when reported, `cache_write_tokens`.
  `total_tokens` adds `output_tokens` once. Until both fresh input and output
  have been measured, translated Responses returns `usage: null` rather than
  presenting a partial subtotal as the complete turn. Native Codex usage stays native.
- On OpenRouter and Claude SDK streams, ordinary functions start as `in_progress`.
  Argument fragments arrive as the provider sends them. Wait for the validated
  `response.output_item.done` before executing a tool. Custom tools, tool search
  and internal conversions hold the argument wrapper until the block stops.
- An interrupted call cannot complete. If it already appeared in the stream, its
  slot stays `incomplete` with no arguments in the terminal snapshot. It gets
  neither an arguments-done event nor an item-done event. An unpublished call
  is omitted, including from aggregate JSON. Each streamed `output_index` still
  points to its original item. Later calls wait for validation. A `message_stop`
  confirming a token cap releases completed siblings before `response.incomplete`;
  an error, disconnect or ordinary stop with a broken call discards held calls.
  Previously confirmed calls may already have run. See the paused-upstream tests
  in `translated_controls` (2026-12-16).
- Errors after streaming starts end in `response.failed`. Invalid requests return
  400; client authentication returns 401, and upstream request errors retain their
  status. Malformed/truncated terminal streams fail aggregate JSON with 502.
  Disconnecting releases the account lease and terminates SDK processes.

OpenAI endpoint activity uses a dark gray row background, even when Claude served
the request. Anthropic endpoint requests retain their normal background, even
when Codex served them. This origin persists through history and attached/native
clients; see [activity rendering](activity.md).

Raw I/O records retain the original Responses input and returned Responses output.
The upstream leg on the Claude route is explicitly labeled `claude-agent-sdk` and
records the Messages transport passed to/from the SDK, not a claim about the SDK's
private HTTP request. Capture is enabled by default (`raw_io.enabled`); disable it in configuration if
needed. Existing size/redaction rules apply, and raw bodies may contain private
prompt content. The SDK transport leg is not a replayable vendor HTTP request.

Sources: `src/cli/run/codex.rs`, `src/proxy/ingress.rs`, `src/proxy/responses.rs`, `src/proxy/forward.rs`,
`src/provider/claude_sdk.rs` and [bridge contracts](../../bridge/README.md),
verified 2026-10-07. Native model schema and provider configuration were checked
against Codex CLI 0.160.1; SDK is pinned to 0.3.354 (Claude Code 2.1.354, the
Opus 5.6 / Sonnet 5.6 floor; 0.3.321 from 2026-11-21 until 2026-12-22, 0.3.292
before). Effort `none` turns Claude's thinking off, except on Sonnet 5.6 and Opus
5.6, which cannot: there it is adaptive thinking at `low` effort
([provider compatibility](../provider-compatibility.md#claude-thinking-off-on-sonnet-56-and-opus-56)).

Codex treats the custom `llmux` provider as lacking remote compaction support,
so context compaction uses ordinary Responses summarization requests. No separate
`/responses/compact` endpoint or remote-compaction override is configured.
