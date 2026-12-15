# audio-input — convergence loop

SSOT: ./ssot.md (frozen) · Spec: ../29-audio-input.md · Repo: 2lab-ai/llmux · Companion: 2lab-ai/soma-work
`.prd/audio-input/` · Channel: Slack thread 1797212173.484569 · Started: 2026-12-15 (13:04 KST)

## Round 1

| WU | Goal | State | Evidence |
| --- | --- | --- | --- |
| W1 | G1 catalog `input_modalities` (`/llmux/models`, `/models`, `/v1/models`, Codex picker) | done | `catalog_endpoints_carry_input_modalities`, `only_gpt_6_3_astra_takes_audio`, `codex_catalog_rows_state_their_own_input_modalities` |
| W2 | G2 Messages `audio` → `input_audio` (canonical MIME) for astra, alias and `[1m]` | done | `audio_reaches_gpt_6_3_astra_as_input_audio`, `audio_block_becomes_input_audio_for_an_audio_model` |
| W3 | G3 refusals: model, format, 50 MiB, base64, source, grok, count_tokens | done | `audio_to_a_model_without_audio_is_refused_before_upstream`, `audio_format_size_and_source_are_checked`, `audio_is_refused_on_grok_on_count_tokens_and_off_user_messages`, `check_clip_names_format_size_and_base64` |
| W4 | G4 harness placeholder + history placeholder | done | `harness_title_request_gets_placeholder_not_refusal`, `audio_in_history_reaches_a_model_without_audio_as_placeholder` |
| W5 | G5 Responses ingress `input_audio` | done | `responses_input_audio_is_gated_by_model` |
| W6 | Live: preview on the owner's Mac, Claude Code → astra with the pineapple clip; opus / sol refused | done | see Live |

## Review rounds

Four ROL rounds on #365 (escaped tags, current-turn bounds, Responses history, exact size check, fixed placeholder,
chunked base64, user-only audio, role check before rewrite, compaction / prefill bounds) — see `../29-audio-input.md`.
Merged 7be54b9 on 2026-12-15.

## Live (owner's Mac, preview 2026-12-15-1209-7be54b9, 2026-12-15 ~12:30 UTC)

- `/models`: `gpt-6.3-astra` and `gpt-6.3-astra[1m]` → `["text","image","audio"]`; `claude-opus-5-5[1m]`,
  `gpt-6.2-sol` → `["text","image"]`.
- Claude Code (Agent SDK) → llmux, user message with the "The secret word is pineapple." wav clip:
  - `gpt-6.3-astra[1m]` → "The secret word is **pineapple**."
  - `claude-opus-5-5`, `gpt-6.2-sol` → `400 model … does not take audio input; send audio only to a model whose
    input_modalities include "audio" (gpt-6.3-astra)`.
- Direct `/v1/messages`: astra + `audio/flac` → 400 naming the accepted formats; `grok-4.7` + wav → 400 does not take
  audio input.
- soma-work web UI (2lab-ai/soma-work#1667 on dev): an Astra card answered "**Pineapple** — I heard the audio directly,
  not a transcript."

## Next

- None open in llmux. soma-work's `.webm` voice note: 2lab-ai/soma-work#1668.
