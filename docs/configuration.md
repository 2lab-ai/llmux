# Configuration

> Most settings are editable live from the TUI's `config` tab (see [operational-reference](operational-reference.md)); rows marked `restart` there persist here and apply on the next daemon start.

llmux stores local configuration at `~/.config/llmux.json` by default. It respects `$XDG_CONFIG_HOME`, and `$LLMUX_CONFIG` can point at a different file.

The config file is written with mode `0600`. Updates use atomic read-merge-write so the daemon and CLI can safely change different parts of the config while llmux is running. A stable and a preview version can share the file: each keeps the keys it does not know when it saves (the keys of the file are then in alphabetical order). The exceptions are the `claude_code` and `agy` sections and the tiers of a [price override](#reference-price-overrides-pricing): a version does not load a file with a key it does not know there.

### Files beside the config

| Path | What |
|---|---|
| `~/.config/llmux/usage.sqlite3` | Durable per-tenant keys usage (the Usage screen's client-key table). `llmux-preview` builds use `~/.config/llmux-preview/usage.sqlite3`, so the two channels never share history. |
| `<config dir>/<config stem>/usage.sqlite3` | Where the store moves when `$LLMUX_CONFIG` points at a non-default file — e.g. `LLMUX_CONFIG=/tmp/x/alt.json` → `/tmp/x/alt/usage.sqlite3`. An alternate config therefore never reads or writes your real history. |

The usage database is created `0600` inside a `0700` directory and stores
request METADATA only — timestamp, tenant id, backend group, served model,
status, token counts. No prompts, no responses, no credentials. Deleting it
loses only the client-key table's history (the daemon recreates it and re-imports
whatever `activity.jsonl` still holds); everything else keeps working.

## Example

```json
{
  "version": 1,
  "proxy": { "port": 3456, "api_key": "lm-..." },
  "upstream": "https://api.anthropic.com",
  "scheduler": {
    "seven_day_max": 0.99,
    "usage_poll_secs": 300,
    "usage_max_age_secs": 600,
    "refresh_ahead_secs": 25200
  },
  "routing": {
    "enabled": true,
    "claude_models": [],
    "codex_models": [],
    "grok_models": [],
    "openrouter_models": [],
    "gemini_models": [],
    "default_group": "claude",
    "on_empty_group": "error"
  },
  "claude_code": {
    "gpt_model_mapping": { "opus": "terra", "sonnet": "terra", "haiku": "luna" },
    "auto_classifier_model": "luna"
  },
  "codex": {
    "default_model": "gpt-5.6-sol",
    "fast": false
  },
  "openrouter": {
    "upstream": "https://openrouter.ai/api",
    "default_model": "nvidia/nemotron-3-ultra-550b-a55b:free"
  },
  "accounts": [
    {
      "name": "user@example.com",
      "type": "oauth",
      "account_uuid": "...",
      "access_token": "<oauth-access-token>",
      "refresh_token": "<oauth-refresh-token>",
      "expires_at_ms": 1774384968427
    }
  ]
}
```

## Proxy

| Key | Default | Meaning |
|---|---:|---|
| `proxy.port` | `3456` | Daemon port for both Messages and Responses. Claude Code uses `ANTHROPIC_BASE_URL=http://localhost:3456`; Codex uses the session provider at `http://localhost:3456/v1`. |
| `proxy.api_key` | generated | The shared ADMIN credential (`lm-…`): non-loopback clients must present it (or an issued client key) as `x-api-key` (or Bearer on OpenAI endpoints), and `/llmux/*` control endpoints require it (or an admin-kind client key) even from localhost. Keyless data-plane requests are loopback-only. Malformed, conflicting or unknown explicit OpenAI credentials are rejected even there. |
| `client_keys` | `[]` | Issued downstream client keys — per-computer attribution for one person's machines (see [remote daemon](remote.md)). Managed via `llmux key …` / `POST /llmux/keys/*` — each entry stores id, name, email, kind (`default`\|`admin`), optional `account_manager_grant` (opaque generation for delegated subscription management on an ordinary key), key prefix, SHA-256 digest, the digests of its last 8 pre-rotation secrets with their rotation time (`retired_digests` = `[{digest, retired_at_ms}]`, written by `rotate`; honored for 7 days), suspended flag, and timestamps. The secret itself is never stored; edit this section by hand only for disaster recovery. |
| `upstream` | `https://api.anthropic.com` | Anthropic-compatible upstream base URL for Claude accounts. |

## Frontend launch and SDK runtime

`llmux run` selects Claude Code; `llmux run --codex` selects Codex CLI and
`llmux run --agy` the Antigravity CLI, without a persistent frontend toggle.
`codex.default_model` provides the Codex launcher default; explicit client `-m`/`-c`
options override injected launch defaults.

| Key | Meaning |
| --- | --- |
| `agy.default_model` | The model `llmux run --agy` starts agy on (`--model`), listed first in `GET /v1beta/models`. A catalog id or alias; a bare gemini family id kept from before the Gemini 4 rows became level ids (`gemini-4-neon`, ± `[1m]`) names its `-high` row. Unset (the default, omitted from the file) = `codex.default_model`. A user `--model` wins, and the `AGY_LLM_GATEWAY_TIER_*` subagent tiers follow the model the session starts on. See [agy frontend](agy-frontend/README.md). |

Daemon-side routing and configured provider effort overrides still apply.
`--no-model-picker` disables the selected client’s catalog injection.

Claude-through-Codex needs Node.js 18+ and npm on the daemon host. The binary embeds
the pinned bridge program, manifest and lockfile and lazily installs the SDK into
a private OS cache. `LLMUX_NODE` selects Node; `LLMUX_CLAUDE_SDK_DIR` optionally
selects a preinstalled pinned bridge. Normal installs need neither override nor
a source checkout. The SDK receives the selected account and isolated settings,
not the daemon user’s Claude/Codex authentication environment. See
[bridge runtime](../bridge/README.md) and [remote mode](remote.md).

Ownership: the daemon host owns accounts, routing, scheduling and the SDK runtime; each client machine owns its own Claude Code or Codex settings, hooks, permissions and skills — llmux does not synchronize them between clients (a shared cross-CLI configuration is not a shipped feature). Per-agent models are a client-side setting too: a `.claude/agents/*.md` `model:` field is routed like any request ([multi-model agents](multi-model-agents.md)). `llmux env --codex` is on stable since v0.2.25 ([release availability](operational-reference.md#release-availability)).

## Scheduler knobs

Each account tracks its 7-day quota window. There is no 5-hour window: no provider reports one any more (2026-11-10). A `five_hour_max` key left in an older config (global or under `account_limits`) is ignored on load and dropped on the next write. The scheduler chooses among eligible accounts with a perishability-aware score: burn quota that will reset soon while preserving long-runway accounts.

| Key | Default | Meaning |
|---|---:|---|
| `seven_day_max` | `0.99` | Max 7-day utilization before an account is ineligible. |
| `usage_poll_secs` | `300` | Per-account OAuth usage poll interval. |
| `usage_max_age_secs` | `600` | Usage older than this is stale; stale accounts are skipped unless all are stale. |
| `refresh_ahead_secs` | `25200` | Background refresh threshold; default 7 hours before token expiry. |
| `save_until` | absent | [Save mode](schedulers.md#save-mode) cutoff, epoch seconds. Until then, subscription accounts whose 7-day window resets after it are held like a pause. Set it with `POST /llmux/save-mode`; it stops having any effect once the time passes. |

See [the scheduler perishability design](../.prd/09-scheduler-perishability.md) for the derivation and edge cases.

## Subscription pools

Every subscription belongs to exactly one pool, and every client key walks its own list of pools ([schedulers](schedulers.md#pools)). Four top-level keys hold the setup. They are additive and omitted while empty, so a config without pools reads and writes exactly as before. Set them with `llmux pool …` / `llmux key pools …` or the `/llmux/pools*` endpoints ([operational reference](operational-reference.md#subscription-pools)); every write is applied to the running daemon at once, with no restart.

| Key | Default | Meaning |
|---|---:|---|
| `pools` | `{}` | Named pools, by name: `{"lent": {"mode": "round-robin"}, "team": {}}`. A name is kebab-case, at most 32 characters, and never `shared`, `global` or `key:…`. `mode` (`default` / `round-robin`) is the pool's own [scheduler](schedulers.md); without it the pool follows `scheduler.mode`. `shared` and each key's own `key:<key id>` pool always exist and are not created here; a `key:<key id>` entry holds only that key pool's `mode` (`{"key:k-1a2b3c4d": {"mode": "round-robin"}}`, written by `POST /llmux/pools/mode`), and `shared` always follows `scheduler.mode`. |
| `account_pools` | `{}` | Pool per account name: `{"user@example.com": {"pool": "key:k-1a2b3c4d", "until": 1797033600, "until_source": "reset"}}`. `pool` is `key:<key id>` or a name in `pools`; an account with no entry is in `shared` (global use), which is where a new account lands. `until` (epoch seconds) is when the loan ends: from then the account is refused, and the daemon removes the entry and adds the account to `paused_accounts` within a minute. `until_source: "reset"` says it was taken from the account's weekly reset minus one hour, and an entry carrying `until_source` with no `until` is still waiting for the account's first usage reading whose reset is ahead; the daemon then stores `until` once and never moves it. |
| `key_pools` | `{}` | Extra pools per client key id, in walk order: `{"k-1a2b3c4d": ["team"]}`. A key without an entry uses `default_pools`; an entry with an empty list means no extra pools. |
| `default_pools` | `[]` | Extra pools of keys without a `key_pools` entry and of keyless (`local`) and legacy-key callers. Ships empty. |

- **Order.** A key `K` walks `key:K`, then `key_pools[K]` (or `default_pools`), then `shared`. `shared` is always last, exactly once: a `shared` or a repeated name inside `key_pools` or `default_pools` is dropped on write and on load (`["shared", "lent", "lent"]` is stored as `["lent"]`). A pool an order names that does not exist is skipped, with one warning in the log.
- **Membership follows its key.** Revoking a key drops its `key_pools` entry, its `pools["key:<id>"]` mode and the `account_pools` entries pointing at `key:<id>`, so its subscriptions return to `shared`; a suspended key keeps them. An assignment to a pool that does not exist serves from `shared`, with one warning.
- **Removing an account** drops its `account_pools`, `paused_accounts` and `account_limits` entries in the same write.
- **Older binaries.** A binary from before pools ignores the four keys when it loads the config, and drops them when it writes the config (any change it saves: a token refresh, a pause, a key). After a downgrade the subscriptions serve from `shared` and the pool setup must be entered again.
- **Demo mode** (`LLMUX_DEMO_MODE`) aliases the `account_pools` keys with the account names, so assignments keep matching.

## Claude message threads

| Key | Default | Meaning |
|---|---:|---|
| `proxy.claude_threads` | `"subscriptions"` | Which Claude accounts send only the new messages of a conversation and let the API keep the rest ([how it works](operational-reference.md#claude-conversations-send-only-what-is-new)). Read at startup: restart the daemon after a change. |

| Value | Who sends only new messages |
|---|---|
| `"subscriptions"` | Claude logins on Anthropic's own API |
| `"all"` | also API keys on Anthropic's own API. Not for an organization with a zero-data-retention or HIPAA agreement: threads are not part of one |
| `"any-upstream"` | also on another `upstream`. Only when you know that it supports message threads: a server that ignores them answers without the conversation, and no error shows it |
| `"off"` | nobody: every conversation goes out whole, byte for byte as the client sent it, [progress questions](operational-reference.md#uploads-on-a-slow-line) too. Choose it for Enterprise logins of an organization with such an agreement |

## Limit on silence

| Key | Default | Meaning |
|---|---:|---|
| `proxy.forward_idle_timeout_secs` | `120` | Ends a request on its way when nothing has moved for this many seconds: no piece of the request went out and no byte of the answer came in. The time that a request needs to upload does not count, nor does the wait for its turn ([uploads on a slow line](operational-reference.md#uploads-on-a-slow-line)). Read at startup. |

## Idle probe (cold-account refresh)

The usage poller covers Claude subscription (`oauth`), Grok and Gemini accounts: Claude through `/api/oauth/usage`, Grok through its billing endpoint, Gemini through Cloud Code `fetchAvailableModels` (`src/scheduler/usage.rs`, `refresh_schedule`). Codex
accounts get their 7d gauge from a gated `max_tokens = 1` probe
through their own credential (`proxy.idle_probe`), delivered on demand (real
traffic to the group) and by a background timer sweep. API-key accounts are
not probed: their responses carry only per-key token buckets, which fed the
retired 5h gauge and are no longer read (2026-11-10). Since 2026-07-15 the
probe also re-fires when an account's freshest window observation goes
**stale**, so cold subscriptions keep live gauges instead of freezing at
their first reading. The probe runs on each provider's smallest tier, named by
alias and resolved on every probe (2026-11-12): Claude accounts the `haiku`
owner with the Claude Code identity block and the `oauth-2025-04-20` beta a
subscription token needs, Codex accounts `luna` at low effort (previously
`codex.default_model` at the global effort). The earlier Claude probe pinned
`claude-3-5-haiku-20241022`, which now answers 404 with no rate-limit headers,
so Claude probes learned nothing until this change; the new probe answers 200
with the `anthropic-ratelimit-unified-*` set (live, 2026-11-12). The quota
headers are account-scoped — a `gpt-6-astra` and a `gpt-6-luna` reply on the
same account carried the same limit, usage and reset.

| Key | Default | Meaning |
|---|---:|---|
| `proxy.idle_probe.enabled` | `true` | Master kill-switch for ALL probing (on-demand + sweep). |
| `proxy.idle_probe.per_account_cooldown_secs` | `900` | Min gap between two probes of the same account. |
| `proxy.idle_probe.sweep_secs` | `900` | Background sweep cadence; `0` disables the sweep (on-demand only). |
| `proxy.idle_probe.stale_after_secs` | `900` | Window observations older than this make the account probe-eligible again; `0` reverts to windowless-only probing. |

Steady-state cost: at most four 1-token probes per cold account per hour.
Grok accounts are never probed (their streams carry no quota headers). Gemini
accounts are never probed either, for the same reason: their 7-day window comes
from the usage poller's `fetchAvailableModels` read (there is no 5-hour window). Operator-paused accounts
are never probed. Configs still carrying an untouched pre-2026-07-15 default
block (`3600/3600` or the old disabled triple) are migrated to these
defaults on load; any other explicit combination is kept verbatim.

## Model routing

With `routing.enabled = true`, the inbound `model` string selects a backend group:

- `claude-*`, `opus`, `sonnet`, `haiku`, `fable-5` route to the Claude group.
- `gpt-*`, `codex`, `o1`/`o3`/`o4` route to the Codex group.
- `grok`, `grok-*` route to the Grok group.
- `or-*`, a bare `or`, and `openrouter/*` route to the OpenRouter group.
- `gemini`, `gemini-*`, and the bare Gemini 4 aliases `argon`, `neon`, `carbon`, `hydrogen` and `helium` route to the Gemini group.

Each group keeps its own sticky current account. If the model does not match a known group, llmux uses `routing.default_group`.

```json
"routing": {
  "enabled": true,
  "claude_models": [],
  "codex_models": [],
  "grok_models": [],
  "openrouter_models": [],
  "gemini_models": [],
  "default_group": "claude",
  "on_empty_group": "error"
}
```

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `true` | On = model-to-group routing; off = older Codex-as-overflow behavior. |
| `claude_models` | `[]` | Override tokens for Claude-group models. Empty keeps builtin rules. |
| `codex_models` | `[]` | Override tokens for Codex-group models. Empty keeps builtin rules. |
| `grok_models` | `[]` | Override tokens for Grok-group models. Empty keeps builtin rules. |
| `openrouter_models` | `[]` | Override tokens for OpenRouter-group models. Empty keeps the builtin `or-` prefix, exact `or`, and `openrouter/` prefix rules. |
| `gemini_models` | `[]` | Override tokens for Gemini-group models. Empty keeps the builtin `gemini` prefix and the exact `argon`, `neon`, `carbon`, `hydrogen` and `helium` rules. |
| `default_group` | `"claude"` | Group for unmatched or absent model names: `"claude"`, `"codex"`, `"grok"`, `"openrouter"`, or `"gemini"`. |
| `on_empty_group` | `"error"` | `"error"` returns a 404 if the matched group has no account; `"fallback"` tries the remaining groups in `claude → codex → grok → openrouter → gemini` order. |

Override tokens are matched in order, first-match-wins, case-insensitively:

- `gpt-` means prefix match.
- `~codex` means substring match.
- `=gpt-6.2-sol` means exact match.

## Codex request shaping

Codex settings are configurable in the config file and adjustable live from the dashboard.

| Key | Meaning |
|---|---|
| `codex.default_model` | Upstream Codex model slug; default `gpt-5.6-sol`. |
| `codex.fast` | Sends `service_tier: "priority"` when true. |
| `codex.reasoning_effort` | Optional: `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, or `max` (`ultra` on `gpt-6.3-astra`, `gpt-6.2-sol`/`-astra`, `gpt-6.1-sol`/`-terra`, `gpt-6-astra`, `gpt-6-sol` and `gpt-5.6-sol`/`-terra`; `persistent` on `gpt-6.3-astra`, sent as `disabled` — [persistent effort](provider-compatibility.md#codex-persistent-effort)). `max`/`ultra` clamp to `xhigh` on models below the gpt-5.6 family; `persistent` runs as the model's strongest level on models without it. |
| `codex.client_model` | Optional: the model name each answer to the client carries, instead of the real one. It does not move Claude Code's context window, which goes by the name the client sends ([where Claude Code compacts](models.md#where-claude-code-compacts)). |

For Claude Code model-selection details, including `gpt-6.2-sol[1m]` and the long-context compaction workaround, see [operational-reference.md](operational-reference.md#selecting-the-codex-model-from-claude-code) and [faq.md](faq.md#gpt-55-stops-around-265k-context-what-should-i-do).

## Grok request shaping

Grok settings are configurable in the config file and adjustable live on the dashboard's Settings screen (`7`). There is no `fast` knob — xAI has no service tier.

| Key | Default | Meaning |
|---|---|---|
| `grok.default_model` | `grok-4.7` | Upstream slug used when the client's model is not grok-shaped. Any `grok-*` slug is accepted, curated or not. |
| `grok.reasoning_effort` | unset | Optional: `none`, `low`, `medium`, `high`, or `xhigh`; unset = bypass (the client's own effort rides through). The value is clamped against the effective model's level set at request time, so `xhigh` reaches the wire on `grok-4.6` and lands as `high` on `grok-4.5`. |
| `grok.client_model` | unset | Like `codex.client_model`: the name in each answer, without any effect on the context window. |

## OpenRouter backend

OpenRouter serves **Anthropic Messages** natively. For incoming Messages, llmux normalizes the model and removes unsigned foreign thinking before forwarding; there is no `fast` / `reasoning_effort` configuration knob here. Incoming Responses first converts to Messages, so it is not native Responses passthrough. See [provider compatibility](provider-compatibility.md#frontend-transport-matrix).

| Key | Default | Meaning |
|---|---|---|
| `openrouter.upstream` | `https://openrouter.ai/api` | Base URL the client's verbatim path is appended to, so the request goes to `{upstream}/v1/messages`. Host root, **not** `…/api/v1` — that would compose `…/api/v1/v1/messages`, which 404s. |
| `openrouter.default_model` | `nvidia/nemotron-3-ultra-550b-a55b:free` | The slug a bare `or` — or a request that names no model — resolves to. The default was `stealth/ox-alpha` until 2026-11-18, when OpenRouter stopped serving it ([#243](https://github.com/2lab-ai/llmux/issues/243)); a config file that still names it, or another retired slug, is moved to the new default when the daemon loads it; any other slug you set is kept. |

Model selection is the `or-` prefix: `or-nemotron-3-ultra` and the other curated ids resolve to their OpenRouter slug, `or-<vendor>/<slug>` reaches any of the ~400 uncurated models verbatim, and an unknown bare name is passed through so OpenRouter's own 404 answers it. See [models.md](models.md#alias-semantics).

## Gemini backend

Gemini models are served by Google's **Antigravity subscription backend** (Cloud Code), not the public Gemini API. For incoming Messages, llmux translates the request to the Cloud Code envelope and the stream back; incoming Responses (Codex) is converted to Messages first. There is no `fast` knob. The thinking level is part of the model id: every gemini catalog row names it (`gemini-3.8-flash-high` / `-medium` / `-low`, `gemini-4-neon-high` / `-xhigh` / `-medium` / `-low`, `gemini-helium-high` / `-xhigh` / `-medium` / `-low`, …), and an alias is a fixed row (`neon` → `gemini-4-neon-high`). A bare family id (`gemini-3.8-flash`, `gemini-4-neon`, `-carbon`, `-hydrogen`, `-argon`, `gemini-helium`; accepted, not listed) takes the client's effort and llmux sends the matching level id; see [models.md](models.md#gemini). See [provider compatibility](provider-compatibility.md#gemini-no-cap-sent-thought-signatures-replayed).

| Key | Default | Meaning |
|---|---|---|
| `gemini.upstream` | `https://daily-cloudcode-pa.googleapis.com` | Cloud Code base URL; chat requests go to `{upstream}/v1internal:streamGenerateContent?alt=sse`. |
| `gemini.default_model` | `gemini-helium-high` | The model requested when a name that is not gemini-shaped (or a request that names no model) lands on the gemini group, e.g. through the empty-group fallback. It does not move the `gemini` / `argon` / `neon` / `carbon` / `hydrogen` / `helium` aliases. The default was `gemini-3.8-flash-high` until 2026-12-27; Antigravity now serves that model on Enterprise plans only. A config that still holds exactly that old default is moved to the new default when it loads; any other value you set is kept. To keep Flash here on an Enterprise account, write `gemini-3.8-flash-high[1m]` (the same model; picking Flash High on the dashboard's Settings screen stores this spelling). Google asks Enterprise and Google Cloud pay-as-you-go accounts for Antigravity App 2.41.1 or CLI 1.5.32, and for an administrator to enable the model, before they get Helium; llmux sends 2.34.0, and whether Google checks it is not measured. |
| `gemini.client_model` | unset | The model name in the answer to a request that names no model, instead of the real gemini model. A request that names a model gets that model's catalog id back (`gemini` → `gemini-helium-high`). |
| `gemini.user_agent` | `antigravity/hub/2.34.0 darwin/arm64` | `User-Agent` sent upstream. Cloud Code rejects newer models for hub versions below 2.23.0, and third parties report the Gemini 4 ids hidden or 404 below 2.29. The default was `antigravity/hub/2.23.1 darwin/arm64` until 2026-11-21 (Antigravity hub manifest 2.34.0, read that day). A config that still holds exactly that old default is moved to the new default when it loads; any other value you set is kept. |
| `gemini.token_url` | `https://oauth2.googleapis.com/token` | Google OAuth token endpoint for refresh-token grants. |
| `gemini.client_id` | unset | Client id of Antigravity's Google OAuth client. The `LLMUX_GEMINI_CLIENT_ID` environment variable overrides it. |
| `gemini.client_secret` | unset | That client's secret. The `LLMUX_GEMINI_CLIENT_SECRET` environment variable overrides it. The TUI never shows it. |
| `gemini.trace` | `false` | Append a JSON-line trace of every gemini request and response, like `grok.trace`. Turn it on while diagnosing. |

llmux does not ship Antigravity's OAuth client: you configure it, with the two `gemini.client_*` keys or the two environment variables (a non-empty environment value wins over the file). Google login and token refresh need both values. Without them, `llmux login --gemini`, the dashboard's Google login and the daemon's login API stop before opening a browser, with `gemini OAuth client not configured: set gemini.client_id and gemini.client_secret in llmux.json (or LLMUX_GEMINI_CLIENT_ID / LLMUX_GEMINI_CLIENT_SECRET) — the daemon reads them at startup, so restart llmux after setting them`. A gemini account whose token needs a refresh gets that same message as a `502` and in the activity log; the account is not marked for re-login, and the background refresh skips gemini accounts until the client is configured. The daemon reads these settings at startup, so restart llmux after setting them. `llmux import` still imports an Antigravity CLI login without them, but warns that the account will stop working when its current token expires (about an hour).

The GCP project is stored per account, not here (see [Gemini accounts](#gemini-accounts)). Model ids, aliases, the bare-family effort rule and which plan serves which model: [models.md](models.md#gemini).

## Reference price overrides (`pricing`)

`pricing` (optional, default empty) overrides the built-in API-equivalent
reference rates ([models.md](models.md#current-claude-reference-prices)) per
model. Keys are model ids, matched case-insensitively after the display suffix
(`[1m]`) is stripped; an entry replaces the whole built-in row for that model.
The standard Grok serving id `grok-4.7-build` takes its own override first, then
`grok-4.7`'s. `grok-4.7-build-fast` is a separate tier and never inherits it.
Rates are USD per million tokens:

```json
"pricing": {
  "claude-opus-5-5": { "input": 4.0, "output": 20.0, "cache_read": 0.2, "cache_creation": 5.0, "cache_creation_extended": 8.0 }
}
```

| Field | Meaning |
| --- | --- |
| `input` / `output` / `cache_read` | Fresh input, output and cache-read tokens. |
| `cache_creation` | Cache writes at the default TTL (Anthropic 5 minutes, OpenAI 30 minutes). |
| `cache_creation_extended` | Optional (2026-11-11, #278). Cache writes at the extended TTL — Anthropic 1 hour, OpenAI 12 hours — applied to the part of a request's writes the response reports at that TTL. Absent means the entry's `cache_creation` rate, so an override written before this field prices exactly as before. |

| `long_context` | Optional (#278). The rates of a long-context request, as an object with the same five fields (`input`, `output`, `cache_read`, `cache_creation`, optional `cache_creation_extended`). Absent means the entry has no long tier. |
| `fast` | Optional (#278). The rates of a codex Fast request (same object shape). Absent means no Fast premium. |
| `us_inference` | Optional (#278). A multiplier on every rate the request's class selects when the response reports US-only inference (`usage.inference_geo: "us"`, claude group); the built-in Claude 4.6+ rows use `1.1`. Absent means no premium. |
| `fast_long_context` | Optional (#278). The rates of a request that is both long-context and Fast (same object shape); it applies even when the entry has no `long_context`. Absent means the `long_context` rates, else the `fast` rates. |

An entry replaces the whole built-in row, tiers included: an entry without
`long_context` prices a long request at its own standard rates (flat), one
without `fast` prices a Fast request (codex Fast or Claude fast mode) at its
standard rates, and one without `us_inference` adds no US-only premium, even
when the built-in row has those tiers. Which requests are long-context is NOT
configurable: the boundary is built-in data per model (OpenAI `> 272,000`,
xAI `>= 200,000`, Claude Haiku 5.5 `> 100,000` prompt tokens; see
[models.md](models.md#per-request-price-classes)), so an entry's
`long_context` rates apply to the requests the model's built-in boundary
classifies as long, and never on a model with no built-in boundary. A
`threshold` (or any other unknown key) inside a tier object is rejected when
the config loads. Built-in dated rate changes (Gemini 4 Argon and Carbon
and `gpt-5.6-sol` from 2026-12-01, Gemini 3.8 Flash from 2027-01-01, Gemini 4
cache writes from 2027-01-12) do not apply to an entry: it
prices every day at its own rates. Changing an entry reprices aggregate reports
from the recorded token counts and price classes. Individual activity rows with
a saved quote keep the amount and completeness recorded at request time. After
an override change their sum can differ from the repriced aggregates.
A zero-rate override supplies a known rate, not missing token counts. The
client and tenant reports and filtered `keys` view keep `priced: false` if
an inference lacks input or output, even when the known subtotal is zero.

```json
"pricing": {
  "gpt-6.1-sol": {
    "input": 2.0, "output": 10.0, "cache_read": 0.1, "cache_creation": 2.5,
    "cache_creation_extended": 5.0,
    "long_context": { "input": 4.0, "output": 15.0, "cache_read": 0.2, "cache_creation": 5.0, "cache_creation_extended": 10.0 },
    "fast": { "input": 4.0, "output": 20.0, "cache_read": 0.2, "cache_creation": 5.0, "cache_creation_extended": 10.0 }
  }
}
```

The Anthropic web-search fee ($10 per 1,000 searches) is a per-search charge,
not a token rate: an override does not change it. The costs are API-equivalent
estimates, never a bill.

## Claude reset grants

`claude_cli_version` (optional, default = the version built into the binary) is the Claude Code version llmux identifies as — `User-Agent: claude-cli/<version> (external, cli)` — when it reads or redeems Claude usage-limit reset grants (`GET /api/oauth/usage?cedar_ember=1`, `POST …/reset_rate_limits`). Anthropic gates those on the client surface and version; when Claude accounts start showing `n/e` with reason `cli_version` in the `rst` column, set this to the currently released Claude Code version. Read at daemon startup; see [operational-reference.md](operational-reference.md#usage-controls-refresh--resets).

## Raw request/response capture

| Key | Default | Meaning |
| --- | --- | --- |
| `raw_io.enabled` | `true` | Capture bounded request/response payloads into the raw-io store; disable to stop capture. Switched off in a running daemon, it also stops for the answers on their way. |
| `raw_io.hot_days` | `1` | Past days kept as queryable SQLite partitions besides today. Older days are sealed into verified archives. Read at daemon start. |
| `raw_io.legacy_import` | `true` | Import a pre-upgrade `raw-io.jsonl` into the store in the background (resumable; the file is then moved to `store/raw-io/legacy/`, never deleted). `false` leaves it for a manual `llmux raw-io import`. |
| `raw_io.retention_days` | `0` | Deprecated and ignored. llmux never deletes raw-io data; a non-zero value only logs a startup warning. |
| `raw_io.max_body_bytes` | `8388608` | Per-body capture limit for requests/responses, streaming or JSON. |

### Where raw-io is stored

The daemon writes one row per request into a SQLite partition per local
calendar day under `$XDG_STATE_HOME/llmux/store/raw-io/`
(`~/.local/state/llmux/store/raw-io/` by default):

| Path | Contents |
| --- | --- |
| `YYYY-MM-DD.sqlite3` | Hot partition. Table `raw_io`: metadata columns (`ts_ms`, `id`, `grp`, `model`, `account`, `status`, `duration_ms`, `user_id`, `tokens_in`, `tokens_out`) plus `line`, the exact JSON line the old `raw-io.jsonl` held. |
| `archive/YYYY-MM-DD[.N].jsonl.zst` | A sealed past day: its lines in insertion order, zstd level 3 with a 1 GiB long-distance window (decode with `zstd -d --long=31`). A `.manifest.json` beside it records row count, sha256 and per-source counts. |
| `spool/` | Fallback when a partition write fails (fsynced; imported on the next maintenance cycle). |
| `legacy/` | Fully imported pre-upgrade `raw-io.jsonl` and spool files, kept verbatim. |
| `trash/` | Hot partitions already archived. Removed only after 24 hours and only if the archive decodes again to the manifest's row count. |

The maintenance cycle runs at startup and every 10 minutes. It imports a
pre-upgrade `raw-io.jsonl` (resumable; every line becomes a row, unreadable
lines are kept verbatim), checks that row counts match the source's line
count, moves the source to `legacy/`, then seals days older than
`raw_io.hot_days`. Each archive is verified row by row (count and sha256)
before its hot partition moves to `trash/`. When free space drops below twice
the largest hot partition (at least 10 GiB), today is sealed early too.

Day archives compress about 70 to 90 times on real traffic, because Claude
Code resends the whole conversation on every turn. Compressing each record on
its own reaches only about 4 times, which is why past days are archived as one
stream per day rather than kept in a database. To move the stores to a
server database (PostgreSQL in Docker) see
[Moving the stores to a server database](dbms-migration.md): same tables and
columns, a loader and a row-for-row verifier.

The keys-usage statistics (`usage.sqlite3`, next to the config) follow the
same contract: SQLite stays the live store, and once a day every finished
local day is exported to `usage-archive/usage-YYYY-MM-DD[.N].jsonl.zst` with a
`.manifest.json` beside it (verified before it is published; a day that
changes later gets the next generation; nothing is deleted). The database runs
in WAL mode, so an export reads a short snapshot per day without blocking
metering writes. The exporter skips a day when its format, row count,
timestamp sum and maximum, and coverage revision all match. Correcting old
usage metadata advances that day's revision even if no requests were added.
The next export keeps the original archive and writes a new generation.
Only one exporter at a time
holds `usage-archive/.lock`. It runs in its own loop (first run a minute after
startup, then every 10 minutes, once per local day), so a long raw-io seal
backlog never delays it and it runs even with raw-io capture off. Decode with
`zstd -d --long=31`.

Use `llmux raw-io` to inspect and operate the store (see
[operational reference](operational-reference.md#raw-io-store)).

Credential headers are redacted; prompt/response bodies may still contain private
content. The SDK upstream legs are labeled `claude-agent-sdk` and contain bridge
Messages input/output, not the SDK’s private vendor HTTP. Incoming and returned
Responses bodies are recorded separately. See [raw viewer](operational-reference.md#raw-requestresponse-viewer).

## Email anonymous mode

`email_anonymous` masks account emails on every display surface while preserving live usage state. The TUI render layer uses stable fake-email mapping, and llmux Islands pixelizes emails in its Usage panel.

The setting is included in `GET /llmux/status` and can be changed live through `POST /llmux/settings {"email_anonymous": true}` or the Islands ☰ menu.

This differs from demo mode: demo mode uses stable fake identities and suppresses config writes for recording; email anonymous mode preserves the real daemon state and only masks rendered identities.

## TUI theme

`tui_theme` picks the colours of the terminal dashboard:

```json
"tui_theme": "classic"
```

- `"new"`: dark violet with pink, cyan and lime accents. This is the default. A config without the key, including one written before this version, uses it, and llmux does not add the key for you.
- `"classic"`: your terminal's own colours.

Any other value stops the config from loading, with an error that names `tui_theme`. That includes the wrong case and `null`.

Change it live on the dashboard's Settings screen (`Colours`), in the web console, or with `POST /llmux/settings {"tui_theme": "classic"}`. It is saved and applied without a restart. An edit to the file itself takes effect at the next daemon start. With `LLMUX_DEMO_MODE` on the theme cannot be changed.

The theme belongs to the daemon: `llmux dashboard` attached to it draws the daemon's theme, not the one in the viewer's own config. A daemon older than this setting is drawn in classic.

`new` uses true colour when `COLORTERM` is `truecolor` or `24bit`, and a 256-colour version otherwise, whose background is near black because that palette has no dark violet. Over SSH `COLORTERM` is usually not passed on, so set it in the remote shell if your terminal supports true colour. With `NO_COLOR` set, both themes draw without colour.

## TUI cosmetic effects

`tui_effects` (default `true`) gates the dashboard's cosmetic animations: the `max` effort token's rainbow marquee and the headline-model name gradient (`fable-5*`, `gpt-5.6-sol*`). Set it to `false` for a calmer board — those tokens keep a distinct static color and bold instead of cycling. Working spinners animate regardless of this setting. Like `email_anonymous`, the flag is carried on the dashboard document so both the local TUI and `llmux attach` honor it.

`tui_gradient` tunes those gradients (all fields optional; shown with defaults):

```json
"tui_gradient": {
  "speed": 1.0,
  "claude": "#ff79c6",
  "codex": "#56dcdc",
  "max_effort": null
}
```

- `speed` multiplies how fast both gradients drift (`2.0` = twice as fast, `0.5` = half; non-positive or non-finite values fall back to `1.0`).
- `claude` / `codex` are the `#rrggbb` base colors the headline-model gradient breathes around, per backend group (unparseable values fall back to the defaults).
- `max_effort`, when set to a `#rrggbb` color, replaces the `max` effort token's rainbow with a solid gradient on that color; `null`/absent keeps the rainbow.

Like `tui_effects`, the resolved settings ride the dashboard document, so `llmux attach` renders them identically. Read at daemon startup.

## Account types

| Type | Added by | Meaning |
|---|---|---|
| `oauth` | `llmux login` | Claude subscription account. |
| `apikey` | `llmux login --api` | Anthropic API-key account. |
| `codex` | `llmux login --codex` or `llmux import --from ~/.codex/auth.json` | ChatGPT/Codex subscription token. |
| `grok` | `llmux login --grok` | xAI Grok subscription token. |
| `openrouter` | `llmux login --openrouter` | OpenRouter API key (`sk-or-v1-…`), stored with the key label it was minted under. Named `or:<label>` (or `or:key-N` when the label is unavailable). No refresh: the key does not expire. |
| `gemini` | `llmux login --gemini` or `llmux import` (Antigravity CLI login) | Google Antigravity subscription (Gemini) via Google OAuth. Named `gemini:<email>`, with the account's GCP project stored alongside. Read [Gemini accounts](#gemini-accounts) first. |

Every browser-login type in that table — `oauth`, `codex`, `grok`, `openrouter`, `gemini` — can also be added without leaving the dashboard: `n` opens the provider picker, the flow runs in the client, and the credential is injected into the running daemon (see [operational-reference.md](operational-reference.md#commands)). `apikey` accounts still come from `a` (paste) or `llmux login --api`. `gemini` accounts can also come from `llmux import` or the Islands sign-in menu.

A Claude `oauth` account also stores `login_expires_at_ms` (epoch ms) once the token endpoint has reported it: when the sign-in itself ends. It comes from the `refresh_token_expires_in` field of a login or refresh response, and a refresh never moves it — a Claude sign-in lasts about 29 days, and only a new login starts a new one (see [Login expiry](operational-reference.md#login-expiry)). Absent until the account's first refresh on a version that records it.

Claude accounts dedupe by `account_uuid`; Codex accounts dedupe by `account_id`; Gemini accounts dedupe by email; API keys and OpenRouter accounts dedupe by name (an OpenRouter label is not unique per key, so it is used for the name only).

### Gemini accounts

> **Terms-of-service risk.** Google states that using Antigravity through third-party tools or proxies violates the Antigravity Terms of Service, and it has suspended accounts for it ([gemini-cli discussion #20632](https://github.com/google-gemini/gemini-cli/discussions/20632); [AI Pulse report, 2026-09-03](https://enterprisedna.co/resources/ai-pulse/ai-pulse-2026-09-03-google-suspends-paying-antigravity-subscribers-for-using-thi/)). llmux is such a tool. `llmux login --gemini` and the dashboard picker's Gemini row print this warning before they start. Weigh it before you add an account.

- `llmux login --gemini` runs the Google OAuth flow in your browser, with the callback on `localhost:51121`. It needs the OAuth client configured first (`gemini.client_id` / `gemini.client_secret`, see [Gemini backend](#gemini-backend)); without it the command stops with the "not configured" message and imports nothing. If the flow itself fails (for example, the port is taken or there is no browser), it falls back to importing an existing Antigravity CLI login.
- `llmux import` picks up an existing Antigravity CLI login from `~/.gemini/antigravity-cli/antigravity-oauth-token`.
- Each account is named `gemini:<email>`. Its GCP project is resolved through Cloud Code (`loadCodeAssist`, with `onboardUser` as the fallback) and saved with the account. An imported login (from `llmux import` or the `--gemini` fallback) looks the project up at import time with one `loadCodeAssist` call, using the stored token and `gemini.user_agent`, when that token is still valid for more than 60 s; it never refreshes the token. If the token is about to expire or the lookup fails, the account is saved with an empty project; a failed lookup prints `warning: Cloud Code project not resolved yet (<error>); llmux resolves it on the first request or the next usage refresh`. The daemon then resolves it on whichever comes first: the first model request (after its token refresh), a manual usage refresh, or a scheduled usage poll. The two usage paths never refresh a token, so they look the project up only while the stored token is valid for more than the 5-minute refresh-ahead margin, and the startup usage pass never looks it up. Until the project is resolved the account has no usage reading.
- **Argon needs Google AI Ultra or Enterprise.** Google lists Gemini 4 Argon for those plans only; on a Google AI Plus account `argon` / `gemini-4-argon` returns 404. Gemini 3.8 Flash is on Enterprise plans only and returns 404 on Plus too (2026-12-22); Gemini Helium (`gemini`, `helium`) works on Plus. See [models.md](models.md#gemini).
- Usage is one 7-day window, read from Cloud Code `fetchAvailableModels` (`quotaInfo.remainingFraction` and `resetTime`). A model row whose `remainingFraction` is unreadable is skipped and the other rows still count; the read fails only when every row is unreadable. There is no 5-hour window, and there are no resets to redeem.

### Downgrading past a new account type

The account list is an internally-tagged enum, so a config carrying a `type` an older binary does not know makes that binary **fail to parse the whole file** — nothing is silently dropped. Before downgrading to a pre-openrouter binary, remove the `or:*` accounts (`llmux remove <name>`, run from the new binary); the same contract applies to `grok:*` accounts and pre-grok binaries, and to `gemini:*` accounts and pre-gemini binaries. Everything else is additive in both directions: the `openrouter` and `gemini` blocks and `routing.openrouter_models` / `routing.gemini_models` are ignored harmlessly by older binaries, and a config written by an older binary loads here with the new keys at their defaults.

## Claude Code internal models (`claude_code`)

With routing enabled and a known Codex main session, Claude Code's own requests
(harness requests) use `gpt_model_mapping`: Opus → `terra`, Sonnet → `terra`,
Haiku → `luna` by default — only the smaller Codex models. This includes session
titles, quota probes, the notification status check and recognized helper/subagent
turns. The safety classifier uses the independent `auto_classifier_model` (default
`luna`, medium effort), regardless of its incoming Sonnet name. Before 2026-11-12 the
Opus default was `sol`; a config file written earlier keeps `"opus": "sol"` until you
change it.

A Grok main session needs no configuration: harness requests stay on the `grok`
alias (the configured `grok.default_model` pin) with a lowered, request-owned effort
— low for titles, quota and status checks, medium for the safety classifier, and the
client's effort capped at low / medium / high for Haiku / Sonnet / Opus helpers. It
wins over `grok.reasoning_effort`. See
[Claude Code internal model routing](operational-reference.md#claude-code-internal-model-routing).

Edit these values in the config file and restart the daemon. Partial objects keep
unspecified defaults. Targets must be known Codex catalog models or aliases; null,
unknown targets and Claude targets fail configuration validation. Defaults are
aliases, resolved on every request through the central model catalog: a catalog
alias update advances internal requests without rewriting this configuration.
Explicit concrete model IDs are available when pinning is intentional.

A genuine main `/model` switch to Claude remains Claude and resets session context;
these mappings do not change the model picker or native alias environment exports.
Pinned provider routes and disabled model routing bypass the adapter. Unknown
sessions retain normal routing, except exact initial quota/title requests can use the bounded
launch context provided by `llmux run`. See [launch context and quota behavior](operational-reference.md#claude-code-internal-model-routing).
