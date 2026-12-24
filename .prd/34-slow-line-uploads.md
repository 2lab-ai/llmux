# 34 — Uploads on a slow line

Status: implemented 2026-12-25. Code: `src/proxy/uplink.rs`, called from `src/proxy/forward.rs`.

## Problem

On a laptop that is online through a phone, 25% of the requests through llmux ended as a 502 in one week (15,518 of 60,978).
On Wi-Fi it was 0.4% (285 of 72,239), with the same accounts and the same build. The failures came in bursts of 10 to 60
minutes. Three things in llmux made them worse or hid them:

1. **The reason was dropped.** The log said `error sending request for url (…)`. That is only the outermost of the errors
   inside a `reqwest::Error`; the reset, the closed connection or the timeout is in its sources.
2. **The idle limit counted the upload.** `proxy.forward_idle_timeout_secs` (120) says "no byte from upstream for this long",
   but reqwest starts its `read_timeout` when the request starts. A request body that needed more than 120 seconds was cut
   while it was still moving.
3. **All large requests went up at once.** After a failure each client sends its whole conversation again (a message thread
   can be continued only once, see [33](33-claude-threads.md)). A failed request had 18 others in flight at the median, a
   successful one 5. Sharing the line makes every one of them slow, so they fail together and come back together.

Whether 3 keeps a burst going is an inference from the numbers. The reasons that 1 now logs will show it.

## Rules

1. **A failure names its reason**: the whole chain of errors, how much of the request was uploaded, and after how long. It
   is in `server.log`, in the dashboard, and in the 502 that the client gets.
2. **The idle limit counts silence only.** It starts again whenever a piece of the request leaves. After the last piece, the
   answer has the full limit to begin. An upload that stops moving is still ended after the limit.
3. **At most six large requests go up at the same time**, to each upstream. Large is 256 KB or more. The others wait, first
   come, first served. An upload that has not moved for 10 seconds does not count, so a dead one holds up nobody.
4. **These do not wait**: smaller requests (a continued thread, a title), and safety checks of any size. A tool call waits for
   a safety check, and the check has a deadline of its own.
5. **llmux sets no limit on the wait.** A 502 would only bring the whole request back. The client can still give up; then
   `server.log` says so. The wait is in the duration of a request, not in its time to the first byte.

There is no setting.

## Why a fixed number

The first version measured round trips and let more requests start until the line was full. On the measuring server below it
let 4 to 7 run on slow lines, and all on a fast one. It needed 120 lines more, a server that confirms every 64 KB (Gemini's
confirms 1 MB), and a detail of hyper: the number of pieces that it takes ahead. That number was wrong by one at first, and
nobody ever waited. It is not worth that.

Six, because one upload moves at most 64 KB per round trip (`SETTINGS_INITIAL_WINDOW_SIZE` of api.anthropic.com, chatgpt.com,
cli-chat-proxy.grok.com and openrouter.ai, read on 2026-12-25). At 80 ms that is 0.8 MB/s for one and 4.8 MB/s for six, more
than a phone line carries.

## Measured

An HTTP/2 server on loopback that confirms 64 KB per request, 70 ms after the data went through a line that all requests
share. 18 requests of 2 MB at the same moment, one retry, a limit of 10 seconds instead of 120:

| Line | Before | After |
|---|---|---|
| 1 MB/s | 0 of 18 answered, 36 failed sends | 18 of 18, no failed send; six each after 12, 24 and 36 s |
| 1.8 MB/s | 0 of 18 answered, 36 failed sends | 18 of 18, no failed send; six each after 7, 14 and 20 s |
| 50 MB/s | 18 of 18 after 3 s | 18 of 18; six each after 2, 5 and 7 s |

What it costs: on a fast line, a burst of more than six large requests takes a few seconds longer.

## Two clients

reqwest's `read_timeout` starts with the request, so the client for uploads has none. `uplink` watches the silence itself,
before and during the answer. Sign-in and usage calls keep the client with `read_timeout`.

A body in pieces cannot be cloned, so reqwest no longer sends a request again by itself when the server says that it did not
process it (`GOAWAY` with `NO_ERROR`, or `REFUSED_STREAM`). `uplink` does that, with the same limit of two, without a second
wait.

## Trace

| Step | Where |
|---|---|
| endpoint → its line | `Uplinks::send` |
| size, safety check → starts now, or waits | `ForwardContext::is_safety_check`, `Line::start` → `State::may_start` |
| start → time of dispatch for TTFB | `Uplinks::send` → `ForwardContext::dispatched` |
| body → pieces; each piece → bytes left, time of the last move | `Pieces::poll_frame` → `Slot::moved` |
| no move and no answer for the limit → `SendError` | `Upload::send`, `Upload::silence` |
| error from reqwest → `SendError` with chain, uploaded part, time | `Upload::send` |
| not processed by the server → the same request again, at most twice | `Uplinks::send`, `SendError::unprocessed` |
| answer → same silence limit on its body | `end_when_silent` |
| `SendError` → log, dashboard, 502 to the client | `run_taxonomy_loop` (`UpstreamSignal::Transient`) |
| a break while the answer is read → the same chain | `sse.rs`, `relay`, `relay_translate` |

Client gone while it waits → its place in the queue is free (`Drop` of `Place`). The place on the line is free when neither the
sender nor the body needs it (`Drop` of `Slot`): a server can answer while the rest of the body still goes out. Nothing is
written to disk.

## Limits

An upload counts until its last piece has left llmux. A little of it can still be on the way then: at most 80 KB with the four
servers above. Gemini's server takes 1 MB at once, but not more than that for all requests of a connection together, so it
cannot be flooded either. Over HTTP/1.1 (another `upstream`) the operating system takes up to 4 MB per connection, and the
queue does little.

When a server answers early and then neither takes the rest of the request nor resets the stream, the rest stays in memory until
the connection ends. That was so before: reqwest's limit also ended with the first line of the answer, and hyper offers no way
to stop such an upload. It does not hold up the queue for more than 10 seconds.

## Not done

- **The Claude Agent SDK route** has its own HTTP client in Node.js and does not go through `uplink`.
- **The account is chosen before the wait.** When it reaches its limit meanwhile, or its token runs out, the request goes up
  once in vain and then to another account or with a new token, as before.
- **HTTP/2 pings** would find a dead connection sooner. On a full phone line a ping waits behind the uploads and could end a
  connection that works. First see in the log how often a connection dies.
