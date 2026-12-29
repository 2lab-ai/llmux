# 34 — Uploads on a slow line

Status: implemented 2026-12-25. Code: `src/proxy/progress.rs`, `src/proxy/threads.rs`, `src/proxy/uplink.rs`, called from
`src/proxy/forward.rs`.

## Problem

On a laptop that is online through a phone, 25% of the requests through llmux ended as a 502 in one week (15,518 of 60,978).
On Wi-Fi it was 0.4% (285 of 72,239), with the same accounts and the same build. The failures came in bursts of 10 to 60
minutes. What went over the line in the night of 2026-12-24, from a random sample of 665 answered requests:

| Kind | Share of requests | Share of uploaded bytes | One request |
|---|---|---|---|
| progress lines ("Describe your most recent action in 3-5 words") | 21% | 80% | 4.5 MB |
| subagents | 64% | 15% | 0.3 MB |
| everything else | 15% | 5% | |

The raw log keeps 8 MB of a request, so the progress lines were larger than that table says.

1. **Five words cost a whole conversation.** Claude Code asks for a progress line for each background agent every half minute.
   Since 2.1.327 it sends short notes for that, but only to Anthropic's own address. With `ANTHROPIC_BASE_URL`, so through
   llmux, it still sends all of the agent's conversation.
2. **A broken turn came back a hundred times larger.** llmux sends only the new messages of a conversation
   ([33](33-claude-threads.md)). When that failed, the next attempt carried everything. 1,434 failed sends were 197 different
   requests, seven attempts each.
3. **The idle limit counted the upload.** reqwest starts its `read_timeout` when the request starts. A body that needed more
   than `proxy.forward_idle_timeout_secs` (120) was cut while it was still moving.
4. **The reason was dropped.** The log said `error sending request for url (…)`, the outermost of the errors inside a
   `reqwest::Error`.

## Rules

1. **A progress question carries the last steps only**: eight messages, each text cut to 2,000 characters, no images, no
   thinking. The model, the system prompt and the tools stay, so their prompt cache is still used. When the API refuses the short
   request (400, 404, 413, 422), the client's own goes out. `proxy.claude_threads: "off"` turns this off too: it promises every
   conversation as the client sent it.
2. **A turn that broke off is continued again.** Anthropic's documentation says so, and it was tried on 2026-12-25: after an
   upload or an answer that broke off, the same continue request is answered. When the first attempt had finished, the API
   refuses in a few hundred bytes (`thread_already_continued`), and only then the whole conversation goes out. Such a refusal
   does not count as a sign that the conversation cannot be stored.
3. **The idle limit counts silence only.** It starts again whenever a piece of the request leaves, and holds for the answer until
   its last byte.
4. **Large requests wait while the line is full**, and only then. Large is 256 KB or more. Two may always run. Another one starts
   when a round trip with it will take at most 1.5 times as long as on an empty line, and 100 ms more. An upload that has not moved
   for 10 seconds does not count.
5. **Who waits, waits in the order of arrival, and agents count as if they had come five minutes later.** So a conversation that
   somebody follows goes before them, but not for ever: Claude Code gives up after ten minutes. Safety checks never wait,
   because a tool call waits for them with a deadline.
6. **llmux sets no limit on the wait.** The client can give up; then `server.log` says so. The wait is in the duration of a
   request, not in its time to the first byte.
7. **A failure names its reason**: the whole chain of errors, how much was uploaded, and after how long. It is in `server.log`, in
   the dashboard, and in the 502 that the client gets.
8. **Requests to OpenAI's own Codex backend are compressed** (zstd, level 3), as the Codex CLI does by default (0.179.0,
   `EnableRequestCompression`). 3,181 recorded requests of two days: 413 MB become 157 MB. Every 64 KB costs a round trip, and
   1,572 of them needed more than one, now 685. One that is refused (415, and 400 or 422 as long as none
   was answered since the start) goes out again as it is, and when that works the first time, all later ones do. `server.log` has one
   line that says which it is.
   The raw log has the request before the compression. Any other `codex.upstream` gets plain JSON, like the other providers:
   Anthropic's API is reported to refuse zstd ([33](33-claude-threads.md)).

There is no new setting.

## How llmux knows that the line is full

The idea is the one of delay-based congestion control (TCP Vegas, [LEDBAT](https://www.rfc-editor.org/rfc/rfc6817),
[Netflix concurrency-limits](https://github.com/Netflix/concurrency-limits)): the shortest round trip is the empty line, and what
comes on top is the queue.

api.anthropic.com, chatgpt.com, cli-chat-proxy.grok.com and openrouter.ai accept 64 KB per HTTP/2 stream before they have to
confirm it (`SETTINGS_INITIAL_WINDOW_SIZE`, read on 2026-12-25). The body goes out in pieces of 16 KB, and hyper takes a piece only
when the stream may send. Five pieces leave at once; after that, a piece leaves when the fifth one before it is confirmed. The time
between the two is a round trip. On a full line the pieces of all uploads wait in one queue, so every round trip gets longer, in
proportion to their number. From that llmux expects the round trip with one more upload. It takes the median, because one upload
that is slow alone says nothing about the line.

The empty line is the shortest round trip of the last one to two minutes. It is measured anew only while at most two large uploads
run: on a line that stays full, the round trip of the full line would become the measure and let in more and more.

Both numbers come from a model of 55 lines (150 KB/s to 50 MB/s, round trips of 20 to 200 ms, equal and mixed sizes, one line that
drops for half a minute), compared with the best fixed number for each line. The mean time until a request is through:

| Rule | Mean loss | Worst line |
|---|---|---|
| a fixed number of six (the first version of this change) | 22% | 96% |
| everything at once | 29% | 78% |
| 1.5 times and 100 ms | 10% | 57% |
| the same, when round trips jitter by 50 ms | 6% | 19% |

A tighter rule is a little better until it falls off a cliff: 1.25 times and 50 ms loses 57% on average. 100 ms is also what LEDBAT
allows.

## Measured

A progress question, the same agent and moment, whole and short:

| | Upload | Answer after | Tokens read | Line |
|---|---|---|---|---|
| whole | 7.40 MB | 13 s | 241,800 | Comparing frame times in `rounds.txt` |
| short | 0.10 MB | 2.6 s | 8,300 | Comparing frame times in `rounds.txt` |

17 recorded questions of several agents were sent again short. None was refused. Requests of 0.5 to 7.4 MB became 0.07 to 0.17 MB,
and the answers came after 1 to 3 s instead of 2 to 42 s. Every line named a step that the agent was at; in about half of the pairs
in the same words, in the others in different words or for the step next to it. With this, the night in the table above would have
uploaded 77% less.

A local HTTP/2 server that confirms 64 KB per request, as Anthropic's does, 70 ms after the data went through a line that all
requests share. Requests of 2 MB at the same moment, one retry, a limit of 10 seconds instead of 120:

| Line | Requests | Before | Six at a time | Now | Ran at once now |
|---|---|---|---|---|---|
| 200 KB/s | 5 | not measured | not measured | all; after 21, 40 and 50 s | 4 |
| 1 MB/s | 18 | none | all; after 12, 24 and 36 s | all; after 8, 14, 22, 30 and 36 s | 4 |
| 1.8 MB/s | 18 | none | all; after 7, 14 and 20 s | all; after 8, 16 and 20 s | 7 |
| 50 MB/s | 18 | all after 2 s | all; after 2, 5 and 7 s | all after 3 to 4 s | 18 |
| 50 MB/s | 40 | all after 2 to 3 s | not measured | all after 3 to 4 s | 40 |

## Two clients

reqwest's `read_timeout` starts with the request, so the client for uploads has none. `uplink` watches the silence itself, before
and during the answer. Sign-in and usage calls keep the client with `read_timeout`.

A body in pieces cannot be cloned, so reqwest no longer sends a request again by itself when the server says that it did not
process it (`GOAWAY` with `NO_ERROR`, or `REFUSED_STREAM`). `uplink` does that, with the same limit of two, without a second wait.

## Trace

| Step | Where |
|---|---|
| kind `progress`, 64 KB or more → last steps | `Shortened::new` → `progress::shorten` |
| refused → the client's own request | `Shortened::send` |
| turn → `Continue`, as long as no next answer is recorded | `Threads::plan`, `Threads::record` |
| `thread_already_continued`, `thread_continue_in_flight` → whole, no strike | `threads::after_refusal` |
| to OpenAI's Codex backend → zstd; refused before one was taken → plain | `Uplinks::send` |
| endpoint → its line | `Uplinks::send_body` |
| kind → priority | `ForwardContext::priority` |
| size, priority → starts now, or waits | `Line::start` → `State::may_start` |
| start → time of dispatch for TTFB | `Uplinks::send_body` → `ForwardContext::dispatched` |
| body → pieces; each piece → bytes left, time of the last move, round trip | `Pieces::poll_frame` → `State::moved` |
| no move and no answer for the limit → `SendError` | `Upload::send`, `Upload::silence` |
| error from reqwest → `SendError` with chain, uploaded part, time | `Upload::send` |
| not processed by the server → the same request again, at most twice | `Uplinks::send`, `SendError::unprocessed` |
| answer → same silence limit on its body | `end_when_silent` |
| `SendError` → log, dashboard, 502 to the client | `run_taxonomy_loop` (`UpstreamSignal::Transient`) |
| a break while the answer is read → the same chain | `sse.rs`, `relay`, `relay_translate` |

Client gone while it waits → its place in the queue is free (`Drop` of `Place`). The place on the line is free when neither the
sender nor the body needs it (`Drop` of `Slot`): a server can answer while the rest of the body still goes out. Nothing is written
to disk.

## Limits

An upload counts until its last piece has left llmux. At most 80 KB of it can still be on the way then. Gemini's server takes 1 MB
at once, and over HTTP/1.1 (another `upstream`) the operating system takes up to 4 MB: there the line never looks full and nobody
waits.

When a server answers early and then neither takes the rest of the request nor resets the stream, the rest stays in memory until
the connection ends. That was so before: reqwest's limit also ended with the first line of the answer, and hyper offers no way to
stop such an upload. It does not hold up the queue for more than 10 seconds.

## Not done

- **Progress questions of agents on Codex, Grok or Gemini models** go out whole. They are 3% of the bytes.
- **The Claude Agent SDK route** has its own HTTP client in Node.js and does not go through `uplink`.
- **The account is chosen before the wait.** When it reaches its limit meanwhile, or its token runs out, the request goes up once in
  vain and then to another account or with a new token, as before.
- **HTTP/2 pings** would find a dead connection sooner. On a full phone line a ping waits behind the uploads and could end a
  connection that works. First see in the log how often a connection dies.
