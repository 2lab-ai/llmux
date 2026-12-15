# audio-input — convergence loop

SSOT: ./ssot.md (frozen) · Spec: ../29-audio-input.md · Repo: 2lab-ai/llmux · Companion: 2lab-ai/soma-work
`.prd/audio-input/` · Channel: Slack thread 1797212173.484569 · Started: 2026-12-15 (13:04 KST)

## Round 1

| WU | Goal | State | Evidence |
| --- | --- | --- | --- |
| W1 | G1 catalog `input_modalities` (`/llmux/models`, `/models`, `/v1/models`, Codex picker) | done (branch) | `catalog_endpoints_carry_input_modalities`, `only_gpt_6_3_astra_takes_audio`, `codex_catalog_rows_state_their_own_input_modalities` |
| W2 | G2 Messages `audio` → `input_audio` (canonical MIME) for astra, alias and `[1m]` | done (branch) | `audio_reaches_gpt_6_3_astra_as_input_audio`, `audio_block_becomes_input_audio_for_an_audio_model` |
| W3 | G3 refusals: model, format, 50 MiB, base64, source, grok, count_tokens | done (branch) | `audio_to_a_model_without_audio_is_refused_before_upstream`, `audio_format_size_and_source_are_checked`, `audio_is_refused_on_grok_on_count_tokens_and_off_user_messages`, `check_clip_names_format_size_and_base64` |
| W4 | G4 harness placeholder + history placeholder | done (branch) | `harness_title_request_gets_placeholder_not_refusal`, `audio_in_history_reaches_a_model_without_audio_as_placeholder` |
| W5 | G5 Responses ingress `input_audio` | done (branch) | `responses_input_audio_is_gated_by_model` |
| W6 | Live: preview on the owner's Mac, Claude Code → astra with the pineapple clip; opus / sol refused | open | — |

## Next

- PR, review, merge, preview, `llmux update` on the owner's Mac, W6 live probe.
