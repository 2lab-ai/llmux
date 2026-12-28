# FAQ

## I have several Claude subscriptions. How do I see what is left on each?

Run `llmux login` once per account. Islands, the desktop app for macOS and Linux, then shows each account's 7-day window with its reset timer:

```bash
brew install --cask 2lab-ai/tap/llmux-islands
```

The TUI (`llmux dashboard`) shows the same windows. See [llmux-islands.md](llmux-islands.md).

## What would my subscription usage cost at API prices?

Run `llmux dashboard` and press `4`. The Usage screen shows an API-price estimate per model for each hour, day or month. It is an estimate, not your bill.

llmux prices each request on its own, using the provider's published API rates:

- **Prompt length.** A long prompt puts the whole request on the provider's long-context rates: over 272,000 tokens on GPT models, 200,000 or more on Grok, over 100,000 on Claude Haiku 5.5. The prompt includes cache reads and cache writes. llmux has no long-context rate for other models.
- **Cache.** Cache reads and cache writes have their own rates. Writes with a longer lifetime (1 hour on Claude, 12 hours on GPT) are priced separately.

What the estimate leaves out:

- Requests that did not go through llmux. It does not read the session logs of Claude Code or Codex.
- Models with no known rate. They show `no price`, and the total is marked as incomplete (`$12.40+`).
- Long-context rates on requests recorded before 2026-11-12. Those keep the standard rates.

**Claude Code's own figure is a different one.** It prices every model it does not know like Claude Opus 5.6: per million tokens $4 fresh input, $0.20 cached input and $20 output (measured 2026-12-28 with Claude Code 2.1.358, `total_cost_usd` for `gpt-6.2-sol` and `grok-4.7`). For GPT-6.2 Sol that is twice the public rate. `/usage`, the status line and `--max-budget-usd` count with it too. llmux cannot correct it, because Claude Code takes prices only from [managed settings](https://code.claude.com/docs/en/settings-reference#modelpricing). For Codex and Grok use the Usage screen.

The rates ship with each llmux release. You can replace them with the [`pricing` setting](configuration.md#reference-price-overrides-pricing). See [per-request price classes](models.md#per-request-price-classes) for every rate and the date it was read, and the [Usage screen](operational-reference.md#usage) for how to read the table.

## Can I track the subscriptions I already have without another monthly fee?

Yes. llmux is free and open source ([MIT](../LICENSE)) and runs on your own computer. You keep paying Anthropic, OpenAI, xAI or Google for the subscriptions themselves.

It shows the weekly quota left and the reset time for each Claude, Codex (ChatGPT), Grok and Gemini account. The limits are:

- **Platforms.** The Islands app needs macOS 14 or later on Apple silicon, or Linux with glibc 2.39+, Qt 6.8+ and the [other requirements](llmux-islands.md#requirements). The command-line tool also runs on Intel Macs. There is no Windows build.
- **Accounts with no weekly quota.** API-key and OpenRouter accounts are pay-as-you-go, so there is no weekly reading to show. A Grok account on a monthly plan has none either. If you add an Anthropic API key, Anthropic bills the requests it serves.
- **Small probe requests.** To read a quiet Claude or Codex account, llmux may send it up to four 1-token requests an hour. Set [`proxy.idle_probe.enabled`](configuration.md#idle-probe-cold-account-refresh) to `false` to stop them.
- **Provider terms.** Using a subscription through another client depends on that provider's current policy ([compliance](../README.md#compliance--caveats)). Google says that using Antigravity through third-party tools violates its terms, and it has suspended accounts for it. Read [Gemini accounts](configuration.md#gemini-accounts) before you add one.
- **One person.** llmux is for your own accounts, not for [sharing across a team](#is-llmux-for-sharing-accounts-across-a-team).

## Can a Claude Code subagent run on GPT or Grok?

Yes. Set `model: gpt-6-astra[1m]` (or `model: grok-4.7`) in a `.claude/agents/<name>.md` file. When Claude Code runs under `llmux run`, that agent's requests are routed by the model id to your Codex or Grok account, and the result returns to the parent. Measured 2026-10-08.

Gemini ids (`gemini-*`, or the `gemini` / `argon` / `neon` / `carbon` / `hydrogen` / `helium` aliases) do not work for a Claude Code agent. Google's Antigravity backend refused Claude Code requests (2026-10-15), so llmux answers them with a local 400 and forwards nothing. Use gemini from Codex: `llmux run --codex -- -m gemini`. See [models.md](models.md#gemini).

Claude Code prints an `unrecognized_model` warning for non-Claude ids. The request is still sent.

See [multi-model-agents.md](multi-model-agents.md).

## Does llmux switch me to GPT when my Claude quota runs out?

No. The scheduler chooses among accounts in the same provider group: for a Claude model, that means your Claude accounts. Within that group it prefers quota that would otherwise expire unused, and it stays sticky to an account for prompt-cache locality. A Claude 5.6 or Codex conversation goes back to the account that produced its earlier reasoning while that account can serve, because only that account can read it; a manual switch and a key's own pool come first ([details](schedulers.md#conversations-kept-on-their-account)).

Moving to another provider is always your explicit choice, through `/model` or an agent's `model:` line. See [schedulers.md](schedulers.md).

## Does llmux keep Claude Code and Codex settings, hooks or skills in sync?

No. Each client keeps its own configuration; llmux routes model traffic only. A shared cross-CLI configuration is an idea, not a shipped feature.

## Does llmux send the whole conversation on every turn?

Not for Claude. Claude Code sends all of it to llmux, and llmux sends Anthropic only the new messages while the API keeps
the rest. After a pause of more than five minutes, or when the conversation changed, the whole of it goes out once more.
[Details and how to turn it off](operational-reference.md#claude-conversations-send-only-what-is-new). Codex and Grok get
the whole conversation every time.

## Which features need the preview channel?

As of 2026-10-15, one: the Gemini backend group (`llmux login --gemini`, the `gemini` / `argon` models) is on preview only. Stable v0.2.25 (2026-10-08) contains the Islands setup screens and launcher, authenticated local control between the app and the daemon, `llmux env --codex` and the Haiku 5.5 row. Stable 0.2.24 lacked all four; run `llmux update`. The rolling preview channel carries whatever landed on `main` after the last tag. See [operational-reference.md](operational-reference.md#release-availability).

## Is this a trinity / consensus feature?

llmux ships no review command. Three-model review is project configuration: two agent files (`gpt-reviewer`, `grok-reviewer`) plus a prompt that asks the parent Claude session, the third model, to collect the disagreements. See [multi-model-agents.md](multi-model-agents.md).

## Does llmux replace Claude Code?

No. `llmux run` launches Claude Code; `llmux run --codex` launches Codex CLI; `llmux run --agy` launches the Antigravity CLI (`agy`). llmux routes each client’s model traffic while that client retains its own tool execution, permissions and settings. It does not convert one client’s configuration into another’s.

## Can I use llmux with only Claude accounts?

Yes, with either frontend. To use a Claude model from Codex, run `llmux run --codex -- exec -m haiku 'Explain this repository'`. Install Codex CLI on the client and Node.js 18+ plus npm on the daemon host; llmux installs the pinned Claude Agent SDK on first use. A ChatGPT account is needed for the Codex **backend**, not for choosing the Codex **client**. See [the frontend guide](codex-frontend/README.md).

## Why are some Activity rows dark gray?

Dark gray (RGB(40,40,40) in the TUI) means the request arrived through an OpenAI endpoint, even if Claude served it. A dark slate row (RGB(28,36,52)) arrived through the Google Gemini API endpoint (`llmux run --agy`). Anthropic requests keep their existing background, including GPT requests from Claude Code. [Endpoint origin](codex-frontend/activity.md) is separate from backend/model.

## What happens when a Claude account rejects SDK access?

Known SDK organization, account-hold, verification and billing restrictions exclude that credential and try another eligible account before streaming. Authentication expiry still refreshes once; invalid requests do not disable accounts. See the [error mapping](provider-compatibility.md#claude-agent-sdk-account-errors).

## Is llmux for sharing accounts across a team?

No. llmux is for one human using their own accounts. It is not for credential pooling, resale, or shared subscription brokerage.

## Why does the dashboard show 60% when Claude Code shows more room?

Claude Code assumes 1,000,000 tokens for a model it does not know. `llmux run` tells it [where each model ends](models.md#where-claude-code-compacts), so there both show the same. An `llmux` older than the last week of December 2026 did not, and neither does a Claude Code that you start any other way.

For Grok 4.7, 300,000 tokens fill 60% of the 500,000-token [catalog window](models.md#the-grok-1m-twin). `/context` reads `300k / 500k (60%)` under `llmux run` and `300k / 1m (30%)` otherwise. Neither a `[1m]` suffix nor a large prompt raises Grok's limit. The [web dashboard](web-dashboard.md#numbers) estimates fill from the latest successful main response with usage, not the whole session, so a small difference can remain.

To get the right number without `llmux run`, run `/autocompact 500k` once on the model; Claude Code saves it. If you do nothing, nothing breaks: when a prompt passes the provider's own limit, llmux passes on the refusal and Claude Code [compacts and carries on](provider-compatibility.md#how-an-answer-can-end).

## Does a bare Claude Opus 4.6 request get a 1M meter?

Only with an explicit opt-in. For Claude Messages, `anthropic-beta: context-1m-2025-08-07` selects the `claude-opus-4-6[1m]` catalog window even when the request names `claude-opus-4-6`. If another model falls back to Opus 4.6, the same opt-in applies to the fallback in both JSON and streaming replies. The activity hint does not change the upstream or billing model. Without an opt-in the catalog has no bare 4.6 row, so the dashboard omits the meter.

## `gpt-5.5` stops around 265k context. What should I do?

`gpt-5.5` left the catalog on 2026-11-19: the ChatGPT-account backend rejects it since 2026-10-14 ([#309](https://github.com/2lab-ai/llmux/issues/309)). Pick a current codex model such as `gpt-6.2-sol[1m]`. The record below is kept for the client-side compaction steps.

Observed 2026-08. Use a Claude 1M-context model for compaction, then switch back to `gpt-5.5[1m]`.

A practical sequence inside Claude Code:

```text
/model opus[1m]      # or /model sonnet[1m]
/compact
/model gpt-5.5[1m]
```

Why this helps:

- `gpt-5.5` routing is handled by llmux, but Claude Code still owns local context accounting and compaction behavior.
- In long sessions, Claude Code can block a `gpt-5.5` session around the mid-200k range, even when `gpt-5.5[1m]` is selected.
- Switching temporarily to a Claude model with a 1M context window gives Claude Code a known large-window model for `/compact`.
- After compaction reduces the active transcript, switching back to `gpt-5.5[1m]` continues routing through llmux to the Codex group.

The ~265k cutoff is empirical client behavior, not an llmux routing limit. `gpt-5.5` is a 272k model, and the `[1m]` suffix is display-only for it. The `[1m]` suffix improves Claude Code's context-window display, but it does not guarantee every un-compacted long transcript will be accepted unchanged.

This does not change your llmux account configuration. It is a Claude Code session-management workaround.

## Why does `[1m]` matter in `/model gpt-6.2-sol[1m]`?

`gpt-6.2-sol[1m]` selects the 1M **catalog** row instead of the 500k base row. Claude Code may already display 1M for an unrecognized bare id. In the separate [Codex CLI picker](models.md#codex-model-picker) the extended row uses at most 872,000 tokens.

llmux strips one trailing `[1m]` before resolving the codex model, so the suffix never reaches upstream and works on any codex id or alias (`gpt-5.6-sol[1m]`, `sol[1m]`). `gpt-5.6-sol[1m]` and `gpt-5.6-terra[1m]` are also catalog rows advertising a 1000000 window — probed 2026-08-21 at 910,229 input tokens accepted / ~936k rejected against the ChatGPT-account backend (OpenAI publishes 1,050,000 total for the gpt-5.6 family). `gpt-5.5`, a 272k model for which `[1m]` was display-only, left the catalog on 2026-11-19 ([#309](https://github.com/2lab-ai/llmux/issues/309)).

See [operational-reference.md](operational-reference.md#context-window-display-for-codex-models) for the routing details, and [models.md](models.md#the-codex-1m-rows) for the catalog rows.

## Does `gpt-6.2-sol[1m]` still route to Codex?

Yes. The `gpt-` prefix still matches the Codex group. llmux strips the display suffix for routing and usage attribution.
