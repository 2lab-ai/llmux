# 29 — Audio input (GPT-6.3 Astra)
Status: shipped (preview 2026-12-15-1209-7be54b9, PR https://github.com/2lab-ai/llmux/pull/365)
Date: 2026-12-15

Original request and frozen scope: [audio-input/ssot.md](audio-input/ssot.md). Round log: [audio-input/loop.md](audio-input/loop.md).

## Problem

Codex lists audio as an input modality of `gpt-6.3-astra`, but llmux refuses any audio. A Messages request whose user
message carries an audio block fails with `400 … unsupported content block type 'audio'`. The Responses ingress does
not know `input_audio`. Clients cannot learn from the catalog which models take audio.

## Facts

[openai/codex models.json @ 219674a394f6, 2026-12-11]
- `input_modalities`: `gpt-6.3-astra` = `text, image, audio`. Every other model is `text, image`.
- Missing modalities default to `text, image` (`default_input_modalities`, `codex-rs/protocol/src/openai_models.rs`).

[codex-rs/protocol/src/models.rs, codex-rs/utils/audio/src/lib.rs @ main 2026-12-15]
- The content part is `{"type":"input_audio","audio_url":"data:<mime>;base64,<data>"}`, or `{"type":"input_audio","file_id":…}`
  for an uploaded file.
- `MAX_PROMPT_AUDIO_INPUT_BYTES` = 50 MiB decoded ("matches the Responses API audio input limit").
- `MAX_AUDIO_SECONDS` = 20 × 60 ("the maximum duration accepted for a single recording by Responses").
- Accepted MIME types and their canonical forms:
  - `audio/wav` · `audio/x-wav` · `audio/wave` · `audio/vnd.wave` → `audio/wav`
  - `audio/mpeg` · `audio/mp3` → `audio/mpeg`
  - `audio/mp4` · `audio/m4a` · `audio/x-m4a` → `audio/mp4`
  - `audio/webm`, `audio/ogg`
  - Anything else is refused: "use wav, mp3, m4a, webm, or ogg".
- Responses hydrates audio as 24 kHz mono PCM16, about 10 tokens per second.

[LIVE owner Mac 2026-12-15, Claude Code via Agent SDK 0.3.321]
- Claude Code forwards a user-message block `{"type":"audio","source":{"type":"base64","media_type":"audio/wav","data":…}}`
  to the base URL byte-exact (capture server; `data` equals the file's base64).
- llmux then answers `400 messages[0].content[2].type: unsupported content block type 'audio'`.

## Goals

1. The catalog row carries `input_modalities` (Codex rows from `models.json`; Claude, Grok, Gemini and OpenRouter rows
   `text, image`, or `text` where images are not taken). Served on `/v1/models` and the catalog endpoint soma-work reads.
2. Messages → Codex Responses: an `audio` block with `source.type = base64` and an accepted MIME type becomes
   `input_audio` with a data URL in the canonical MIME, when the upstream model lists `audio`.
3. Refusals (400 `invalid_request_error`, the message names the cause):
   - the model does not take audio input (any backend: codex, grok, claude, gemini, openrouter);
   - the format is not accepted (it names the accepted ones);
   - the clip is over 50 MiB decoded;
   - the source is not base64, or the data is not valid base64.
4. Claude Code's own harness requests (title, safety check, status, recap, `internal_requests::task`) to a model without
   audio get a text placeholder instead of a refusal. A helper never fails the user's turn over audio it did not need.
5. The Responses ingress accepts `input_audio` (data URL with an accepted MIME, within 50 MiB) for audio models and
   refuses it otherwise. The Responses → Claude bridge refuses it.

## Non-goals

- Duration checks in llmux. Decoding to measure 20 minutes is the client's job (soma-work measures before sending); the
  upstream answers longer clips with its own error, which llmux passes through.
- `file_id` audio. It needs the Responses file upload, which llmux does not proxy.
- Audio output, realtime and voice.

## Acceptance

1. `curl /v1/models` (or the catalog endpoint): `gpt-6.3-astra` and `gpt-6.3-astra[1m]` show
   `input_modalities: ["text","image","audio"]`; `claude-opus-5-5` shows `["text","image"]`.
2. Claude Code → llmux, `gpt-6.3-astra[1m]`, a user message with a wav clip saying "The secret word is pineapple."
   → 200, the reply names "pineapple"; raw-io shows `input_audio` with `audio_url` `data:audio/wav;base64,…` upstream.
3. The same request to `claude-opus-5-5`, to `gpt-6.2-sol` and to a grok model → 400 naming the model and
   "does not take audio input".
4. A `.flac` clip (`audio/flac`) to Astra → 400 naming the accepted formats. A 51 MiB clip → 400 naming the 50 MiB limit.
5. A harness title request carrying the clip to a non-audio model → 200, with the clip replaced by the placeholder text.

## Architecture

One pure module and one gate, at the point where the serving model is known and nothing is leased yet.

```
client ─► forward::forward
            ├─ ingress::decode, routing classify, harness reroute (auto_classifier)
            ├─ audio gate  (audio::may_carry_audio on the raw body, then)
            │    audio_target(): reroute target, else requested model's group;
            │                    codex → CodexProvider::request_meta slug → catalog::takes_audio
            │    Messages  → audio::gate_messages → Pass | Rewritten(placeholder) | Refuse(400)
            │    Responses → audio::gate_responses → canonical MIME in place | Refuse(400)
            ├─ compat validation (responses_request::validate_request) ─ checks each clip
            └─ codex build_responses_body: "audio" → input_audio data URL;
                 backstop: input_audio + upstream model without audio → 400
```

- `src/audio.rs`: Codex's MIME table (`canonical_media_type`), `check_clip` (format, 50 MiB from the encoded length
  before decoding, base64), `data_url`, `refusal`, `placeholder`, `gate_messages`, `strip_audio`, `gate_responses`.
- `src/catalog.rs`: `ModelEntry.input_modalities`; `AUDIO_INPUT_MODELS = ["gpt-6.3-astra"]` and `takes_audio` are the
  one list both the catalog rows and the gate read.
- `src/provider/responses_request.rs`: the `audio` arm (`audio_data_url`: grok, `count_tokens` and non-user roles
  refused) and the upstream-model backstop in `build_responses_body`.
- `src/proxy/responses.rs`: the Responses → Messages bridge refuses `input_audio` (only codex, served natively, takes it).
- `src/cli/run`: `CatalogRow.input_modalities` (default `text, image` for an older daemon); the Codex picker states each
  row's own modalities, so a claude row on an audio model's template does not inherit `audio`.
- `/v1/models` rows carry `input_modalities` too.

Placeholder rule (G4 and history): on a model without audio, a clip in the current turn of a main request — every
Messages message after the last `assistant` one, every Responses item after the model's last output (assistant message,
reasoning, `*_call`) — is refused; a clip only in earlier turns, or any clip in a harness request (title, status, quota,
a rerouted tier request), is replaced by `[audio clip omitted: this model does not take audio input]` (Responses:
`input_text`). The pre-check on the raw body (`audio"` or any `\u` escape) is sound: an escaped tag needs a `\u`.

Review round 1 (ROL on 65187a0): escaped tags bypassed the byte pre-check; only the last message counted as the turn;
Responses history was refused after a model switch; the size was judged ±2 bytes before decoding; history payloads were
cloned before being dropped; a `file_id` beside an `audio_url` passed; a non-user Responses item could carry audio; the
synthesized OpenRouter row claimed images. All fixed with tests (`raw_precheck_finds_the_audio_type_however_it_is_spelled`,
`audio_anywhere_in_the_current_turn_is_refused`, `responses_history_audio_becomes_placeholder`,
`check_clip_size_is_exact_before_decoding`, `audio_refusal_does_not_depend_on_account_availability`,
`rerouted_harness_title_gets_placeholder_not_audio`).

Review round 2 (ROL on 3ee5f0d): the placeholder named the client's model (unbounded — many clips × a long name grew the
body) → a fixed `PLACEHOLDER`, and errors show client labels cut to 64 characters; base64 is checked in 4 KiB chunks
into one buffer (no decoded-size allocation); audio on a non-user Messages message is refused; an audio model's body is
no longer parsed at entry. The claim that bridged Responses requests refuse history audio did not hold — the gate
rewrites the native input before the bridge converts it — and is now pinned by
`bridged_responses_audio_history_is_placeholder_and_new_audio_refused`. Also `responses_tool_only_turn_treats_earlier_audio_as_history`,
`catalog_rows_from_an_older_daemon_default_to_text_and_image`.

Review round 3 (ROL on 7dab848): the Responses role check ran after history replacement (an assistant item's clip could
pass as placeholder) → checked first for every item; `compaction` / `compaction_summary` / `mcp_list_tools` /
`mcp_approval_request` items are turn boundaries; a trailing assistant prefill no longer pushes the user's clip into
history (Messages). Tests: `responses_non_user_audio_is_refused_before_history_rewrite`,
`responses_compaction_is_a_turn_boundary`, `audio_before_an_assistant_prefill_is_the_current_turn`.
