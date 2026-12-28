# 33 — Claude conversations as message threads

Status: implemented 2026-12-24. Code: `src/proxy/threads.rs`, called from `src/proxy/forward.rs` (`Threaded`).
Setting: `proxy.claude_threads`, default `subscriptions`.

## Problem

Claude Code sends the whole conversation on every turn. On the owner's daemon Claude requests were 97% of all bytes sent
upstream, with a median body of 1.2 MB and many above 8 MB. Prompt caching saves the model from reading the conversation
again; it does not save the upload, or the API's parsing and validation of it.

Claude Code 2.1.357 contains code for message threads and for gzip, but none of its recorded requests to llmux used either. Its
documentation says that it compresses only on direct connections; for threads the same is an inference, not measured.

## Options

| Option | Result | Verdict |
|---|---|---|
| [Message threads](https://platform.claude.com/docs/en/build-with-claude/message-threads) (beta `message-threads-2026-08-12`) | the API keeps the conversation, a turn sends only new messages; same price, same prompt cache; works on subscription accounts (measured) | **used** |
| gzip request bodies | 1.6 times smaller on real bodies (screenshots do not compress), 54 ms per MB at level 3, so slower than sending raw above about 56 Mbit/s | not used |
| zstd, or a delta against the last request | the API is reported to refuse zstd ([CLIProxyAPI #9063](https://github.com/router-for-me/CLIProxyAPI/issues/9063)); not tried here | not used |
| Let Claude Code use threads itself through llmux | it sent none in 3,000 recorded requests, and no documented setting turns them on | not possible today |
| Codex / Grok | 3% of the bytes | left out |

## Rules

1. **A request continues a thread only when it is the same conversation.** Everything up to its last assistant message must
   hash to what llmux relayed plus the answer it got back. The hash also covers what a thread holds fixed (model, system,
   tools, thinking, effort, context management, beta set, API version), the tenant, and the entry names the account.
   Ignored differences: `cache_control` on messages, and `caller: {"type": "direct"}` on a tool call, which the API adds and
   Claude Code leaves out.
2. **A request that works without llmux works through it.** These errors come before the model runs. When a thread is gone,
   the conversation goes out whole as a new thread. After any other 400 or 404 the client's own request goes out, unchanged,
   and only its error reaches the client. Three requests at most, all on the same account.
3. **Side questions do not touch a thread.** Claude Code asks for progress lines, suggestions, titles and safety verdicts with
   a copy of a running conversation. An answer can be continued only once, so these would take the thread from the
   conversation itself. They go out as before (`on_the_side`), progress lines with the last steps only ([34](34-slow-line-uploads.md)).
4. **Only Anthropic's own API by default.** A server that ignores the `thread` field would answer a continued turn without the
   conversation, and no error would show it. Another `upstream` needs a setting of its own, `"any-upstream"`.
5. **A conversation the API cannot keep stops trying.** After two failed continues in a row it is sent without a thread.
6. **The raw viewer keeps both halves**: what the client sent and what went upstream.

Nothing is written to disk. After a restart each conversation is sent whole once.

## Trace

| Step | Where |
|---|---|
| client body → normalised upstream body | `build_upstream_request` (unchanged) |
| setting, account, upstream → may use a thread | `threads::wanted` |
| body, headers, kind, tenant → `Turn` (hash before the new messages, index of the first new one) | `Threaded::new` → `Turn::read` |
| `Turn` + account → `Continue { after }` / `Create` / `Whole` | `Threads::plan` |
| `Continue` → `messages` = new ones, no `system`/`tools`, `thread.previous_message_id`; `Create` → `thread.type = create` | `Turn::body`, `add_beta` |
| 400/404 → next way to send: new thread, or the client's own request | `Threaded::send` → `after_refusal` |
| any other error → relayed; the next attempt continues the same answer ([34](34-slow-line-uploads.md)) | `Threaded::send` |
| finished answer → hash of the conversation including it → entry | `relay` → `Threaded::record` → `Answer::read`, `Threads::record` |

Errors: refusal, `pause_turn`, `schema_enforcement_failed`, a fallback model's answer, a cut stream → not remembered; the next
turn goes out whole.

## Measured (2026-12-24)

Time to the first event, median of five or six later turns, a client that always sends everything, threads off → on:

| Conversation, model | 298 Mbit/s up (home line) | 20 Mbit/s up (relay with that limit) |
|---|---|---|
| 1.2 MB of text, Haiku 5.5 | 1.04 s → 0.87 s | 1.72 s → 0.79 s |
| 1.2 MB of text, Opus 5.6 | 1.47 s → 1.10 s | not measured |
| 4.8 MB with three images, Haiku 5.5 | 2.49 s → 0.97 s | 4.93 s → 0.84 s |

- A later turn sends 0.4 KB plus the new messages. Prompt cache reads and writes are the same with and without, also for a
  side question asked between two turns.
- With real Claude Code 2.1.357 every turn of the main conversation continued its thread.
- A thread lives five minutes: after 4 minutes it goes on, after 6 it is gone, with a 5-minute and a 1-hour prompt cache alike.
- A refused answer (`stop_reason: "refusal"`) is not stored.

The rest of the wait is the model's own time. Threads cannot shorten that.

## Data

While a thread lives, Anthropic holds the conversation in memory, encrypted, for at most one hour after its last use, and
never writes it to disk ([data retention](https://platform.claude.com/docs/en/build-with-claude/message-threads#data-retention)).
Threads are not part of a zero-data-retention or HIPAA agreement. An API key may belong to an organization that has one, so it
needs `"all"`, set by the operator. Subscription logins get threads by default; Enterprise logins of such an organization need
`"off"`.

## Review

Three engines, 2026-12-24. Taken from it: rules 2 and 4 (first version: only `thread_*` errors were sent again, and any
upstream got threads), subscriptions only by default, a setting of its own for other servers, reading answers independently
of the raw log's cap, the counters. One engine approved after round 2; the open points of the other two were the separate
setting, taken, and the last item below.
Not taken:

- "Two sessions with the same history could swap threads." The hash covers system, tools, settings and every message, so such
  threads hold the same conversation, and the model reads the same either way.
- "Every answer on a thread reserves 8 MiB." The buffer grows with the answer (median 12 KB, largest of 3,000 answers 1.4 MB),
  and 8 MiB was already the raw log's default cap.
- "Remove a `thread` field a client sends itself." Such requests passed through before; continuing someone else's thread needs
  its answer id, which only that client has seen.
