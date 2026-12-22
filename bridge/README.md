# Claude Agent SDK bridge

The OpenAI frontend's Claude route uses the official
`@anthropic-ai/claude-agent-sdk` **0.3.354**, including its matching native Claude
executable (Claude Code 2.1.354 — the floor for Opus 5.6 and Sonnet 5.6: "Use
Claude Code v2.1.354 or later with Opus 5.6 and Sonnet 5.6",
[model config](https://code.claude.com/docs/en/model-config), read 2026-12-22;
pinned 2026-12-22, was 0.3.321 from 2026-11-21 and 0.3.292 before). The pin is
exact: SDK 0.3.340 announced that a later 0.3.x replaces the MCP SDK v1 peer with
`@modelcontextprotocol/server` v2, and this bridge builds its own v1 `McpServer`. It does not invoke a user's
`claude` CLI or use an Anthropic HTTP fallback. Node.js 18+ (the pinned SDK
declares `>=18.14.0`) and npm must be available on the **daemon host**. The first
Claude request installs the embedded, integrity-locked dependencies using
`npm ci --ignore-scripts` into the OS cache directory under `llmux/`.
Codex-only requests do not install the SDK. A failed install is discarded and
can be retried. Installation requires npm registry access.

`LLMUX_CLAUDE_SDK_DIR` can point to a preinstalled bridge directory containing
`node_modules`; `LLMUX_NODE` selects the Node executable. Normal packaged binary
usage needs neither a source checkout nor a separately copied bridge file: the
Rust executable embeds the program, package manifest and lockfile. Dependencies
are installed on the server for remote llmux sessions, not on the Codex client.

## Request contract

Rust passes one JSON request through stdin: `{body, credential, upstream,
directory}`. `body` is an Anthropic-shaped full transcript. `credential` contains
only the selected access token/API key, never a refresh token. stdout starts
with a JSON HTTP status line followed by Anthropic SSE (or an error body).
Before streaming, known SDK failures also include an allowlisted `error_code`
in that private status line. Rust checks that code and status together; only
SDK-origin account restrictions participate in immediate account failover.

- `query()` receives the current structured user message and replays prior
  user/assistant/image/tool blocks through its public `sessionStore` + `resume`
  API. Session entries use the pinned SDK's JSONL shape. This API is alpha;
  SDK upgrades require running the actual-SDK replay tests.
- A final client `tool_result` is included in the stored transcript **before**
  resume. `CLAUDE_CODE_RESUME_INTERRUPTED_TURN=1` continues that pending turn with
  no new streamed prompt. Passing a tool result as a fresh SDK user prompt is
  incorrect: the SDK inserts an interrupted-tool error and drops the result.
- The SDK includes its own agent identity, environment and continuation
  reminders. Caller transcript blocks retain their roles, content and IDs;
  this transport does not claim byte-identical Anthropic request prompts.
- Caller tools use an SDK-hosted MCP server with the exact caller JSON schemas.
  `mcp__llmux__` names are translated at the boundary. Handlers wait for request
  cancellation; llmux never executes the client's commands. The model's tool
  call is returned to Codex, which executes it and supplies the next result.
- `_llmux_output_format: {type:"json_schema",schema}` uses SDK `outputFormat`.
  The original schema is nested as a JSON-Schema resource under an object
  envelope because the SDK's internal tool requires object inputs. The SDK
  validates its result; the bridge unwraps and JSON-serializes `output` (including
  arrays, scalars, `false`, and `null`). Internal `StructuredOutput` calls and
  draft text are hidden; client tool calls retain their ordinary external loop.
  Local schema references keep their original resource root through `$id`.
- Model `[1m]` suffixes must reach SDK options unchanged. The SDK resolves the
  native model ID and sends its corresponding context beta header upstream.
- All built-in tools are disabled except `WebSearch` when the ingress explicitly
  requests server web search (`_llmux_web_search`). Internal WebSearch calls are
  consumed by the SDK; their output is not an external client tool call. Numeric
  usage snapshots merge within one round and sum across internal search rounds;
  so do the numeric fields of the `cache_creation` TTL split
  (`ephemeral_5m_input_tokens` / `ephemeral_1h_input_tokens`) and of
  `server_tool_use` (`web_search_requests`), which llmux prices (#278).
  Each round's `usage.iterations` entries other than `message` / `fallback_message`
  (advisor, compaction) are forwarded, concatenated, so llmux books them under
  their own model; the executor and fallback entries are not (merged across
  rounds they would read as declined fallback attempts).
- `model`, `output_config.effort`, `thinking` and `max_tokens` map to SDK model,
  effort, thinking and `CLAUDE_CODE_MAX_OUTPUT_TOKENS`. Without thinking/effort,
  thinking is disabled — except when the body carries
  `_llmux_thinking_always_on: true`, which llmux sets for a model that cannot turn
  thinking off (Sonnet 5.6 and Opus 5.6; `claude_thinking_always_on` in `src/catalog.rs` is the
  one definition; llmux drops any copy already in the body and sets it from the
  resolved model). Then any thinking off (`disabled`, `between_tools`, effort
  `none`, or the no-effort default) becomes adaptive thinking at `low` effort,
  keeping any other effort the caller set. Auto/none tool choices are supported; forced tool choices
  must be rejected at ingress because this SDK has no equivalent control.
- Inline settings are delivered on argv (`settingsDelivery: 'argv'`, explicit since
  0.3.354: SDK 0.3.345 deprecates leaving it unset for an app that spawns its own
  Claude Code, and prints a `DeprecationWarning` to the bridge's stderr).
- `CLAUDE_CODE_DISABLE_REPLAYED_THINKING_PROBE=1`: since Claude Code 2.1.334 a
  client behind a custom `ANTHROPIC_BASE_URL` silently resends an unknown 400/422,
  then resends it without earlier thinking. The switch removes only the second
  resend. Measured on the pinned 0.3.354 against a mock gateway (2026-12-22): an
  unknown 400 or 422 goes upstream 3 times without it and 2 times with it, and
  reaches llmux as the SDK's `unknown` (502); no switch for the remaining resend
  was found. A 500 goes upstream once (`sdk-integration.test.mjs`).

Each request has a private temporary cwd/HOME/config. Filesystem settings,
plugins, skills and hooks are disabled. The SDK receives an environment
allowlist plus the selected account; inherited proxy/auth/Node injection settings
are not passed. User account configuration is never read by the SDK. Temporary
transcripts are removed on completion. Rust owns an isolated process group and
kills Node and its SDK children when the client drops its response body, including
while waiting for the first byte. The npm installation process has the same
cancellation ownership. On a completed external tool boundary the bridge kills
the SDK-owned native process before returning from the async iterator: its
graceful close otherwise converts canceled permission requests into tool errors
and can start additional inference. Error output never includes raw SDK stderr or credentials.

## Error lifecycle

The mapping covers the complete `SDKAssistantMessageError` union in pinned
`0.3.354/sdk.d.ts` (the same 13 codes as 0.3.321's and 0.3.292's). Only a pre-stream error can
change account selection.

| SDK code | Status / meaning |
| --- | --- |
| `authentication_failed` | 401: existing refresh-once authentication lifecycle |
| `oauth_org_not_allowed`, `account_on_hold`, `verification_required` | 403: account needs intervention; switch without a token refresh |
| `billing_error` | 402: unavailable account credit; switch without a token refresh |
| `rate_limit` | 429: existing rate-limit lifecycle |
| `invalid_request`, `model_not_found` | 400 / 404: return request error; do not disqualify the account |
| `overloaded`, `cloud_credential_error` | 503: transient; no account rejection |
| `server_error`, `unknown` | 500 / 502: upstream/transport failure |
| `max_output_tokens` | Ignore the synthetic diagnostic during a stream and preserve the real `max_tokens` stop; an isolated diagnostic without a stream fails 502 |

The pinned native SDK labels `cloud_credential_error` explicitly transient:
it describes loading a host cloud credential, not expiration of the selected
Claude OAuth token. It emits the synthetic `max_output_tokens` assistant error
before the real `message_delta`; treating that diagnostic as an account failure
would discard valid partial output. Raw API error frames before `message_start`
retain HTTP failure status; errors after streaming begins remain terminal SSE.
Unknown error strings are replaced by `unknown`, never reflected as trusted
codes or diagnostic text.

## Packaging and raw capture

Filtered Docker/source contexts must include the embedded script, package manifest
and lockfile; any intermediate git snapshot used by a package build must track
them too. `node_modules` is a runtime/test install, not a source asset.
Raw I/O captures label this boundary `claude-agent-sdk`: its Messages input/output
is the bridge transport, not a capture of the SDK’s private vendor HTTP. Client
Responses input/output remains available separately; capture defaults to enabled.

## Verification

```sh
cd bridge
npm ci --ignore-scripts --no-audit --no-fund
npm test
```

Unit tests cover environment isolation, structured replay, usage, termination,
name mapping and internal search. Integration tests run the **actual pinned SDK
and native executable** against a local mock Anthropic endpoint: schema
preservation, no built-ins/extra inference, external tool call IDs, full ordered
user/assistant/tool-result/image replay, and HTTP authentication failure mapping.
They do not use a real account. To use an existing install for tests, set
`LLMUX_CLAUDE_SDK_DIR` to its directory.

Primary API evidence: the pinned package's `sdk.d.ts` (`Options.env`, `tools`,
`settingSources`, `SessionStore.load`, `SDKUserMessage`, and
`CLAUDE_CODE_RESUME_INTERRUPTED_TURN` descriptions), and the official
[SDK changelog](https://github.com/anthropics/claude-agent-sdk-typescript/blob/main/CHANGELOG.md).
