# llmux

English | [한국어](README.ko.md)

**Several Claude subscriptions. How much is left, at a glance.**

Then let Claude, GPT and Grok work in the same Claude Code session.

<p align="center">
  <a href="#start-with-islands">islands</a> · <a href="#claude-implements-gpt-reviews--inside-the-same-claude-code">claude + gpt</a> · <a href="#antigravity-cli-every-account-from-agy">agy</a> · <a href="#see-what-was-actually-sent-to-the-model">raw traffic</a> · <a href="#install">install</a> · <a href="docs/README.md">docs</a>
</p>

---

[![llmux film, 48 seconds: every account's usage at a glance, several models in one Claude Code session, what it cost, and the raw request that went to the provider](screenshots/llmux-film-poster.png)](https://github.com/2lab-ai/llmux/releases/download/v0.2.26/llmux-intro-en.mp4)

<p align="center"><sub>▶ <a href="https://github.com/2lab-ai/llmux/releases/download/v0.2.26/llmux-intro-en.mp4">llmux film, 48 s</a>: accounts, models, cost and the raw request, in the TUI and the web dashboard (its UI is in Korean), recorded on 2026-11-10 before the 5-hour window was retired. (<a href="https://github.com/2lab-ai/llmux/releases/download/v0.2.26/llmux-intro-ko.mp4">Korean</a>) ▶ <a href="https://github.com/2lab-ai/soma-work/releases/download/v0.3/soma-work-x-llmux-en.mp4">soma-work × llmux, 51 s</a>: a Slack agent whose every model call goes through llmux. (<a href="https://github.com/2lab-ai/soma-work/releases/download/v0.3/soma-work-x-llmux-ko.mp4">Korean</a>)</sub></p>

![llmux Islands: "Your AI workspace · 4 accounts", a Start coding row, and four account tiles with usage bars and reset timers (captured before the 5-hour window was retired on 2026-11-10)](screenshots/llmux-islands-workspace.png)

<sub>macOS app with demo data, captured 2026-10-08 (PR #196).</sub>

llmux Islands is a native desktop companion for macOS and Linux (KDE/Qt). It shows every connected account, how much of its 7-day window is left, and when it resets. Underneath is llmux: a local proxy on `localhost:3456` that holds your accounts and routes each request by model name. Claude Code, Codex CLI and Google's Antigravity CLI (`agy`) talk to llmux instead of the provider, so one session can reach Claude, Codex (GPT), Grok and OpenRouter accounts; a Codex or agy session can also reach Gemini accounts (Claude Code cannot select gemini models).

## What llmux does and does not do

- **Weekly quota left and reset time, per account.** [llmux Islands](docs/llmux-islands.md#what-it-shows) shows both for each Claude, Codex (ChatGPT), Grok and Gemini subscription you connect, on macOS and Linux. `llmux dashboard` shows the same in a terminal ([how to read it](docs/operational-reference.md#home)).
- **Another provider's model as reviewer inside Claude Code.** Claude writes the code, and a custom agent on a GPT or Grok model reviews it in the same session through your own ChatGPT or Grok account ([multi-model agents](docs/multi-model-agents.md)). Gemini models do not work from Claude Code.
- **What your subscription usage would cost at API prices.** llmux prices each request that goes through it at the provider's published API rates, including long-context tiers, cache reads and cache writes ([price classes](docs/models.md#per-request-price-classes)). Press `4` in `llmux dashboard` to see it. It is an estimate, not your bill.
- **Price and license.** llmux is free and open source under the [MIT license](LICENSE). You still pay for your own subscriptions.
- **What it does not do.** By default llmux does not move you to another provider when a quota runs out ([schedulers](docs/schedulers.md#what-you-experience)). It is for one person using their own accounts, not for sharing accounts across a team ([compliance](#compliance--caveats)). It ships for macOS and Linux only; there is no Windows build ([requirements](docs/llmux-islands.md#requirements)).

## Start with Islands

One Homebrew cask selects the macOS app for Apple silicon or the Linux build for x86_64 or arm64.
On Linux, install the [Qt and KDE runtime packages](llmux-islands-linux/README.md#install-with-homebrew) first.
For a fresh install, name both packages so Homebrew can trust just these two items.

```bash
brew install 2lab-ai/tap/llmux 2lab-ai/tap/llmux-islands
```

Already using the stable CLI? Run `brew install --cask 2lab-ai/tap/llmux-islands`.

1. Open **llmux Islands** from Applications on macOS or your application menu on Linux. On Linux you can also run `llmux-islands-linux`.
2. Choose **Connect your first account** (**Add account** on Linux v0.2.28) and sign in. Repeat for each subscription.
3. Check each account’s weekly quota and reset time. With a local daemon, **Start coding** opens Claude Code or Codex in a project folder you choose.

**Start coding** ships on macOS since v0.2.25 and on Linux in [preview](#install). Linux stable v0.2.28 keeps the earlier layout. See the [Islands guide](docs/llmux-islands.md#first-launch) for terminal support and setup.

## Claude implements, GPT reviews — inside the same Claude Code

Claude Code can delegate to custom agents, and a custom agent accepts a full model ID in its `model:` field ([Claude Code docs: choose a model](https://code.claude.com/docs/en/sub-agents#choose-a-model)). llmux routes that ID by name. Point an agent at a GPT model and its requests go to your Codex (ChatGPT) account while the parent session stays on Claude.

Add a Codex account:

```bash
llmux login --codex
```

Add `.claude/agents/gpt-reviewer.md` to your project:

```markdown
---
name: gpt-reviewer
description: Independent code reviewer running on GPT. Use for a second-opinion review of a file or diff.
model: gpt-6-astra[1m]
tools: Read
---
Read the file you are given, list concrete defects with line numbers, and end with
one line: VERDICT: <APPROVE|REQUEST_CHANGES>.
```

Start Claude Code through llmux:

```bash
llmux run -- --model fable
```

Then ask, for example:

```text
Have gpt-reviewer review sample.py, then summarize what it found.
```

Receipt from 2026-10-08 (llmux preview 2026-10-08-0306). That run also defined the Grok reviewer from the next section, so the parent's final text names both agents. Verbatim from its first reviewer heading to the end (the opening lines before that heading are omitted):

```markdown
**gpt-reviewer**
```
MODEL: gpt-6-astra[1m] (as identified by the runtime instructions)
VERDICT: REQUEST_CHANGES
```

**grok-reviewer**
```
MODEL: grok-4.7
VERDICT: REQUEST CHANGES — empty-input crashes and a silent wrong-user fallback make both functions unsafe to call as written.
```

**Shared findings.** Both reviewers flagged the same three defects: `average` divides by zero on empty input, `find_user` silently returns the first user when no name matches, and `find_user` raises IndexError on an empty list.

**Found only by grok-reviewer**
- Line 9: `u["name"]` assumes every element is a mapping with a `"name"` key. A missing key raises KeyError and a non-mapping element raises TypeError, aborting the search before later matches are considered.

**Found only by gpt-reviewer**
- None.

PARENT MODEL: claude-fable-5-1[1m]
```

In the Activity feed the review is a `subagent` row: model `gpt-6-astra`, group `codex`, served by your Codex account, HTTP 200. The parent turns stay in group `claude`. Claude Code prints an `unrecognized_model` warning for IDs it does not know, then sends the request anyway.

Details: [multi-model agents](docs/multi-model-agents.md).

## Add Grok: three models review the same change

```bash
llmux login --grok
```

Add `.claude/agents/grok-reviewer.md` with the same body as `gpt-reviewer`:

```markdown
---
name: grok-reviewer
description: Independent code reviewer running on Grok. Use for a third-opinion review of a file or diff.
model: grok-4.7
tools: Read
---
```

Ask Claude to send the same change to both reviewers and collect where they disagree. Claude writes the code, GPT and Grok review it, and the disagreements tell you where to look. In the receipt above, only `grok-reviewer` flagged the unguarded `u["name"]` lookup on line 9. Its request appeared as a `subagent` row with model `grok-4.7`, group `grok`, served by a Grok account.

This is project configuration (two agent files and a prompt), not a bundled llmux command.

## Antigravity CLI: every account from `agy`

```bash
brew install --cask antigravity-cli                    # Google's agy, 1.5.4 or later
llmux run --agy                                        # starts/reuses the daemon, then launches agy against it
llmux run --agy -- --model claude-opus-5-5
llmux run --agy -- --model gemini-4-neon-xhigh         # a Google model's effort is part of its id
llmux run --agy -- -p 'Explain this repository' --model gpt-6.2-sol
```

agy has an official gateway mode, and `llmux run --agy` switches it on for one session with environment variables alone. agy then needs no Google sign-in, sends the public Gemini API to llmux, and reads its model list from llmux. Each model goes to its own backend group: Claude through the Agent SDK, GPT and Grok translated, Gemini almost unchanged. agy's own tools (`run_command`, file edits, subagents) keep running inside agy. llmux edits none of agy's files; `llmux env --agy` prints the same variables for manual wiring.

Tested on 2026-11-21 with agy 1.5.13 and real accounts: a text turn and a tool turn each on `claude-opus-5-5`, `gpt-6.2-sol`, `grok-4.7`, `gemini-3.8-flash-high` and Gemini 4 Neon (High). The Activity feed marks these rows with the Google origin.

Limits:

- agy lists at most 32 llmux models, one per model (no `[1m]` twins). With no `--model` it starts on `agy.default_model`, which follows `codex.default_model`.
- For Google models the effort is part of the model id, as in Antigravity's own picker: `gemini-4-neon-high`, `-xhigh`, `-medium`, `-low`. For the others, `--effort` takes `low`, `medium` or `high`; agy itself refuses the rest.
- agy sends plain HTTP only to loopback, so a remote daemon needs an ssh tunnel (`llmux run --agy` prints the command).
- Remote Control, voice and credits need Google's own backend and do not work through llmux.

Protocol, mapping and receipts: [agy frontend](docs/agy-frontend/README.md).

## What makes it work

- **Account choice before reset.** Within one provider group, an account must pass eligibility gates first (auth, pause, 429 cooldown, 7d ≤ 0.99, fresh usage). The `default` mode then scores servable headroom × urgency (urgency rises up to 4× as the 7-day reset nears) and switches only when another account scores more than 25% higher, so it prefers quota that would otherwise expire unused. `round-robin` never switches proactively. [Schedulers](docs/schedulers.md).
- **Keep your harness, change the model.** Claude Code keeps its own tools, permissions and project conventions. `/model fable`, `/model gpt-6-astra[1m]` or `/model grok-4.7` selects the backend. [Why llmux exists](docs/why-llmux.md).
- **Codex CLI too.** `llmux run --codex` launches Codex against the same account pool and routing. Claude models on that path need Node.js 18+ and npm on the daemon host. llmux does not synchronize settings, hooks or skills between Claude Code and Codex. [Codex frontend](docs/codex-frontend/README.md).
- **Antigravity CLI too.** `llmux run --agy` launches Google's `agy` in its official gateway mode against llmux's Gemini API ingress: no Google sign-in, every backend group selectable, gemini served natively ([above](#antigravity-cli-every-account-from-agy)). [agy frontend](docs/agy-frontend/README.md).
- **One daemon for several computers (optional).** Manage accounts on one computer and connect other computers over a trusted overlay such as Tailscale or WireGuard. Issued per-computer keys attribute usage to each computer. An administrator can [delegate subscription management to a selected key](docs/web-dashboard.md#delegate-one-api-key) for a remote Mac running Islands. The CLI uses plain HTTP; the Islands app requires HTTPS for non-loopback endpoints. [Remote daemon](docs/remote.md).

## See what was actually sent to the model

Did the field I set reach the model? Which leg returned the error? What did the provider say before translation?

For a translated Codex, Grok or Gemini exchange the raw request viewer records four legs: the client request, the rewritten upstream request, the verbatim upstream response, and the response delivered to the client. A byte-identical Claude passthrough shows two. You can copy a request as curl with credentials redacted; bodies may still contain prompts. For Claude through Codex, the upstream legs record the SDK bridge transport, not private Anthropic HTTP.

Guide: [the accidental AI debugger](docs/ai-debugger.md).

## Install

| You want | Command | Channel |
| --- | --- | --- |
| Islands app + CLI | `brew install 2lab-ai/tap/llmux 2lab-ai/tap/llmux-islands` | [stable](https://github.com/2lab-ai/llmux/releases/latest) |
| CLI only | `brew install 2lab-ai/tap/llmux` | stable |
| Islands app + CLI | `brew install 2lab-ai/tap/llmux-preview 2lab-ai/tap/llmux-islands-preview` | preview |
| CLI only | `brew install 2lab-ai/tap/llmux-preview` | preview |
| Build from source | `git clone https://github.com/2lab-ai/llmux && cd llmux && just build` | your checkout |

Each Islands cask depends on its channel's formula, and the two casks conflict. Switch the CLI and installed cask together with `llmux channel preview` or `llmux channel stable`. See [Homebrew installation and trust](docs/llmux-islands.md#install), [release availability](docs/operational-reference.md#release-availability) and [Linux prerequisites](llmux-islands-linux/README.md#install-with-homebrew). `just build` runs `cargo build --release --locked`.

From the terminal:

```bash
llmux login               # Claude subscription OAuth; repeat once per account
llmux login --api         # optional: Anthropic API key
llmux login --codex       # optional: Codex / ChatGPT subscription
llmux login --grok        # optional: Grok / xAI (device-code flow)
llmux login --openrouter  # optional: OpenRouter (browser PKCE; --paste for an existing key)
llmux login --gemini      # optional: Google Antigravity / Gemini (browser OAuth; read the note below)
llmux import              # or import supported local credential stores

llmux run                 # starts/reuses the daemon, then launches claude; args after -- pass through
llmux run --codex         # same daemon, Codex CLI (install Codex on the client)
llmux run --agy           # same daemon, Antigravity CLI (brew install --cask antigravity-cli)
llmux server              # foreground TUI dashboard
```

**Gemini terms of service.** Google states that using Antigravity through third-party tools or proxies violates the Antigravity Terms of Service, and it has suspended accounts for it ([gemini-cli discussion #20632](https://github.com/google-gemini/gemini-cli/discussions/20632); [report, 2026-09-03](https://enterprisedna.co/resources/ai-pulse/ai-pulse-2026-09-03-google-suspends-paying-antigravity-subscribers-for-using-thi/)). llmux is such a tool, and `llmux login --gemini` prints this warning before it starts. llmux does not ship Antigravity's Google OAuth client: set `gemini.client_id` and `gemini.client_secret` in `llmux.json` (or `LLMUX_GEMINI_CLIENT_ID` / `LLMUX_GEMINI_CLIENT_SECRET`) before logging in or refreshing; see [Gemini backend](docs/configuration.md#gemini-backend). `llmux import` also picks up an existing Antigravity CLI login. Google's plans decide the model (read 2026-12-27): `neon` and `carbon` need a paid Google AI Pro, Ultra or Enterprise plan, `argon` and Gemini 3.8 Flash an Enterprise plan, and `hydrogen` is on every plan; an account whose plan lacks the model gets a 404. **Gemini Helium** (`helium`, `gemini-helium-*`; 2026-12-18) is listed by Google on every plan, Free and Plus included, and `gemini` names it since 2026-12-27. The agy frontend does not change this: agy itself needs no Google sign-in, but its gemini requests are served by these same Antigravity accounts. Details: [Gemini accounts](docs/configuration.md#gemini-accounts).

On the dashboard's Accounts screen (`2`), `n` opens a provider picker for the same five browser logins (the Gemini row prints the same terms-of-service note first). Manual shell wiring also works: `eval "$(llmux env)"`, then `claude`. `llmux env --codex` prints OpenAI-compatible exports; see the [manual setup](docs/operational-reference.md#running-codex-through-llmux). `llmux env --agy` prints the agy gateway variables ([Running the Antigravity CLI](docs/operational-reference.md#running-the-antigravity-cli-through-llmux)).

## Switching models

The incoming model name selects the backend in every client. For example, inside Claude Code:

```text
/model fable
/model opus[1m]
/model gpt-6-astra[1m]
/model grok-4.7
/model or-nemotron-3-ultra
```

| Name pattern | Backend group |
| --- | --- |
| Claude-like (`fable`, `opus`, `sonnet`, `haiku`, `claude-*`) | Claude accounts |
| `gpt-*` / `codex` / aliases (`sol`, `terra`, `luna`) | Codex accounts |
| `grok` / `grok-*` | Grok accounts |
| `or` / `or-*` / `openrouter/*` | OpenRouter accounts |
| `gemini` / `gemini-*` / `argon` / `neon` / `carbon` / `hydrogen` / `helium` | Gemini accounts (Codex and agy; Claude Code gets a local 400) |

Catalog on 2026-10-08 (`GET /models`): `claude-fable-5-1[1m]` (fable), `claude-opus-5-5[1m]` (opus), `claude-sonnet-5-5[1m]` (sonnet), `claude-haiku-5-5[1m]` (haiku, preview), `gpt-6.1-sol` (sol), `gpt-6-astra[1m]` (astra), `gpt-6-luna` (luna), `gpt-5.6-sol`, `gpt-5.6-terra` (terra), `gpt-5.5`, `grok-4.7` (grok), `grok-4.6`, `grok-4.5`, `or-ox-alpha` (or). Added 2026-10-15: `gemini-3.8-flash-high[1m]` (gemini), `gemini-3.8-flash-medium[1m]`, `gemini-3.8-flash-low[1m]` and `gemini-4-argon[1m]` (argon), each with its base row. Added 2026-11-10: `claude-fable-5-2[1m]`, which now owns `fable` (`claude-fable-5-1[1m]` keeps `fable-5-1`), and `gpt-6.1-terra` (terra, moved off `gpt-5.6-terra`) with its `[1m]` twin. Added 2026-11-18: `gpt-6.2-sol` (sol, moved off `gpt-6.1-sol`; also the bare `gpt-6.2`) and `gpt-6.2-astra[1m]` (astra, moved off `gpt-6-astra[1m]`), each with its twin; `or-ox-alpha` and three other dead OpenRouter rows were retired, and `or` now lands on `or-nemotron-3-ultra`. Removed 2026-11-19: `gpt-5.5` (the ChatGPT-account backend rejects it, [#309](https://github.com/2lab-ai/llmux/issues/309)). Added 2026-11-21 and reshaped the same day: the Gemini 4 rows are one row per thinking-level id, as in Antigravity's own picker — `gemini-4-neon-high` (neon, 512K) / `-xhigh` / `-medium` / `-low`, `gemini-4-hydrogen-high` (hydrogen) / `-xhigh` / `-medium` / `-low`, `gemini-4-argon-high` (argon) / `-medium` / `-low`, `gemini-4-carbon-high` (carbon) / `-medium` / `-low` — with no effort menu and no `[1m]` twins; `gemini-4-argon[1m]` and its base row were replaced. Added 2026-12-13: `gpt-6.3-astra[1m]` (astra, moved off `gpt-6.2-astra[1m]`; also the bare `gpt-6.3`) with its base row; `or-dots-3-note` and `or-north-mini-code` were retired; the bare `claude-opus-5-5`, `claude-opus-5`, `claude-sonnet-5-5` and `claude-sonnet-5` rows advertise 1M. Added 2026-12-22: `claude-opus-5-6[1m]` (opus, moved off `claude-opus-5-5[1m]`, which keeps `opus-5-5`; also `opus-5-6`) and `claude-sonnet-5-6[1m]` (sonnet, moved off `claude-sonnet-5-5[1m]`, which keeps `sonnet-5-5`; also `sonnet-5-6`), each with its bare row, and Gemini Helium as `gemini-helium-high` (helium, 512K) / `-xhigh` / `-medium` / `-low`. Opus 5.6 and Sonnet 5.6 need Claude Code 2.1.354 or later; llmux forwards the client's user agent, so an older client may be refused upstream. Both refuse thinking off (`thinking: disabled` / `between_tools` answer 400), so llmux sends a request's thinking off on them as adaptive thinking at `low` effort ([details](docs/provider-compatibility.md#claude-thinking-off-on-sonnet-56-and-opus-56)). Moved 2026-12-27: `gemini` names `gemini-helium-high` (off `gemini-3.8-flash-high[1m]`, which Antigravity serves on Enterprise plans only).

Inside a `llmux run` session `/model` lists the llmux [catalog](docs/models.md#claude-code-model-picker) — every codex/grok/openrouter id too, not just the built-in Claude rows. Gemini rows are left out: Google's Antigravity backend refused Claude Code requests (2026-10-15), so llmux does not forward them and answers a Claude Code request for a gemini model with a local 400. Use gemini from Codex (`llmux run --codex -- -m gemini`) or agy (`llmux run --agy -- --model gemini-4-neon-high`) ([details](docs/models.md#gemini)). The same launch exports `ANTHROPIC_DEFAULT_{OPUS,FABLE,SONNET,HAIKU}_MODEL` from the catalog's alias owners, so `/model opus` — which Claude Code resolves natively, before llmux ever sees it — lands on `claude-opus-5-6[1m]`, the catalog's own row (on Claude Code before 2.1.285 the bare id otherwise ran at a 200k window) ([alias exports](docs/models.md#alias-exports); a var you already export is left alone). `--no-model-picker` opts out of both.

`haiku` now selects Haiku 5.5 (published 1M context). Since 2026-10-23 the explicit Haiku 4.5 IDs (`claude-haiku-4-5`, dated `claude-haiku-4-5-YYYYMMDD`) that Claude Code and the Agent SDK send for their built-in Haiku tier are served by Haiku 5.5 too, and the 4.5 row is retired. Only Claude Code / Agent SDK–shaped requests with default sampling (and Claude Code's quota probe) float: a bare or custom-system request naming a 4.5 ID, or one that sets `temperature` other than 1, `top_p` or `top_k`, keeps reaching Haiku 4.5, because Haiku 5.5 refuses those on the subscription endpoint ([alias stability](docs/models.md#alias-semantics)). Usage recorded before the change keeps its Haiku 4.5 identity and pricing; a floated request is recorded as `claude-haiku-5-5`. Cost displays are API-equivalent estimates. They include Haiku 5.5’s higher >100K-prompt tier and 1h cache writes, except on requests recorded before llmux tracked them in November 2026 ([estimator scope](docs/models.md#current-claude-reference-prices)).

Curated catalog (ids, aliases, efforts, context windows): `GET /models` and [docs/models.md](docs/models.md). Routing config: [docs/configuration.md](docs/configuration.md).

For streaming Responses, HTTP 200 only starts the stream. Check the final event before using the result. An interrupted stream can end in `response.failed` even if a tool’s arguments looked complete. See [the return contract](docs/provider-compatibility.md#frontend-transport-matrix).

> **Same request, different backend — read [provider compatibility](docs/provider-compatibility.md) before you trust a field.** The following caveats describe **incoming Anthropic Messages**: Claude and OpenRouter use native Messages, while Codex, Grok and Gemini require translation. Incoming **OpenAI Responses** uses native Codex Responses or the Claude Agent SDK, with different controls (Grok, OpenRouter and Gemini convert it to Messages first); see the [frontend transport matrix](docs/provider-compatibility.md#frontend-transport-matrix).
>
> - **`gpt-*` (Codex): no output-limit guarantee — your `max_tokens` is not sent upstream at all.** The gateway answered `400 Unsupported parameter: max_output_tokens` (live probe 2026-09-14), and no supported alternative cap field **was found** in the current official Codex client or its docs (read 2026-09-14), so llmux omits the cap rather than faking one. That is a search result, not an allowlist: other field names are untested, not proven absent.
> - **`grok-*`: the cap is forwarded, but it is not the budget you asked for.** A `max_output_tokens: 1` probe (2026-09-14) came back `incomplete` with one visible token and 168 reported output tokens, 167 of them reasoning. What it bounds in general — and what it costs — is unmeasured.
> - **Codex and Grok usage:** when the provider omits the prompt total, reported cache reads and writes still count toward cost. The estimate is partial, and the translated reply omits the unknown `input_tokens` rather than reporting zero. Grok cost estimates use a recognized served model, which can differ from the requested name or the label shown to the client.
> - **Both:** non-null `temperature` / `top_p` / `top_k` and **non-empty** `stop_sequences` are refused with a local 400 (except [scoped monitor/title adapters](docs/provider-compatibility.md#claude-code-internal-tasks)), and Anthropic-signed `thinking` blocks are dropped. Each backend's own reasoning **is** carried across turns: when Claude Code asks for thinking, llmux returns it as a signed `thinking` block and replays it on the next request ([spec §R4](docs/responses-compatibility/spec.md#r4--prior-reasoning)).
> - **`gemini*` / `argon` / `neon` / `carbon` / `hydrogen` / `helium`: not available from Claude Code, and `max_tokens` is dropped too — the backend applies the model's own cap.** A Claude Code request for a gemini model gets a local 400 and nothing is forwarded; other Messages clients, Codex and agy are served. Sampling and stop controls are forwarded, prior `thinking` blocks are dropped, and tool-call thought signatures are replayed across turns. The Google plan decides the model (404 without it): `gemini` / `helium` and `hydrogen` are on every plan, the others need a paid or Enterprise one. [Details](docs/provider-compatibility.md#gemini-no-cap-sent-thought-signatures-replayed).
> - **Coding turns:** Codex and Grok receive explicit JSON schemas and tool strictness. The gateway still chooses which schemas it accepts. Claude Code streams text even without a session ID, but in that case it cannot replay phases learned after a block starts. Claude Code runs its own tools, even when the arguments arrive only at completion. llmux waits for confirmation before announcing a call to Claude Code. An ambiguous call never runs. A capped turn can discard unlinked input for unfinished calls and keep the partial text. A late message ID or final text snapshot does not repeat the streamed prefix. When a message ID is unresolved, later messages and calls wait so they cannot overtake it. If the gateway contradicts a confirmed call’s status, llmux fails the turn without releasing buffered calls. [Details and limits](docs/provider-compatibility.md#coding-turns-on-codex-and-grok).
> - **Claude Code auto mode:** after an observed Codex or Grok main turn (or the session's startup warmup), the same session's safety monitor uses `luna` (Codex) or `grok` (Grok) with medium effort. Both severity stages are supported; unknown sessions keep normal routing. This changes the reviewer model, not the requested safety policy.
> - **Claude Code internal models:** in Codex sessions, Claude Code's own Opus/Sonnet/Haiku requests (title, quota, status check, helpers) use configurable `terra`/`terra`/`luna` aliases; in Grok sessions they stay on `grok` at a lowered effort. Titles preserve their JSON schema; titles that start before the first main turn use the session's warmup or proven launch context. Quota checks Codex availability without inventing Claude quota percentages. Explicit main Claude switches remain authoritative. [Configuration](docs/configuration.md#claude-code-internal-models-claude_code).
>
> A translated response that lost something names it in `X-Llmux-Omitted-Fields` / `X-Llmux-Compatibility-Warnings` (a faithful one carries neither header); send `X-Llmux-Compatibility: strict` to turn any such loss into a 400 instead. On `/v1/responses`, only native Codex forwards `json_object`; translated routes report `text.format` and may return plain text. For OpenRouter and Claude SDK streams, ordinary function arguments are progress, not permission to run a tool. Wait for `response.output_item.done`. For Gemini, strict mode also rejects dropped output caps, structured formats and web search tools before any upstream call. Full matrix, receipts and known unknowns: [docs/provider-compatibility.md](docs/provider-compatibility.md).

## Update

```bash
llmux channel            # print the current channel (stable | preview)
llmux update             # upgrade in place; restarts the daemon only if the binary changed
llmux channel preview    # switch channels (mirrored onto the llmux-islands cask)
```

Details: [channels and updating](docs/operational-reference.md#channels-and-updating).

## Docs

- [llmux Islands](docs/llmux-islands.md) — native desktop app for macOS and Linux
- [multi-model agents](docs/multi-model-agents.md) — Claude Code custom agents on GPT and Grok models, with a live receipt
- [the accidental AI debugger](docs/ai-debugger.md) — per-request receipts, raw request/response viewer, copy-as-curl, email masking
- [docs index](docs/README.md) — map of all guides
- [why llmux exists](docs/why-llmux.md) — the harness-is-capital bet
- [what ships today](docs/features.md) — the complete feature list
- [remote daemon](docs/remote.md) — one central daemon, remote-mode command matrix, transport security
- [schedulers](docs/schedulers.md) — eligibility gates, `default` vs `round-robin`, adding a mode
- [operational reference](docs/operational-reference.md) — commands, TUI keys, daemon/dashboard, release availability, per-computer client keys
- [Codex frontend](docs/codex-frontend/README.md) — launch, SDK requirements, tools, HTTP and endpoint activity
- [agy frontend](docs/agy-frontend/README.md) — `llmux run --agy`, the Gemini API ingress, discovery, protocol mapping and limits
- [configuration](docs/configuration.md) — config keys, proxy/scheduler/routing, account types
- [models](docs/models.md) — catalog, aliases, context windows, group routing
- [provider compatibility](docs/provider-compatibility.md) — per-backend difference matrix: dropped/refused request fields, `max_tokens` on Codex/Grok/Gemini, diagnostic headers
- [FAQ](docs/faq.md) — seeing what is left per account, API-price estimates, cost and limits, subagents on GPT or Grok, what needs preview, context-window workarounds
- [system prompts (multi-model)](docs/system-prompts/README.md) — real captured wire system prompts

## Compliance & caveats

llmux is for **one human using their own accounts** — no credential pooling, no resale.

- **Durable path:** keep your chosen client harness; Claude through Claude Code/subscription or Anthropic API keys; other models through supported API keys.
- **Convenience path:** routing third-party flat-rate subscription tokens through a different client depends on that vendor's current policy and can change without notice. Use it opt-in, with your own accounts only, and keep an API-key fallback configured.
- Anthropic quota headers and vendor subscription-token behavior may change.
- llmux is not affiliated with Anthropic, OpenAI, xAI, OpenRouter, or Google.

Product intent — what llmux is, what it bets on, and what it refuses — is fixed in [`.prd/`](.prd/).

## Agent instructions

If you are an AI agent working on this repository, read [`AGENTS.md`](AGENTS.md) before making changes.

## License

MIT.
