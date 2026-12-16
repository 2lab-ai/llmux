# audio-input — SSOT (frozen target)

Owner request, verbatim (2026-12-15 04:04 UTC, Slack, Z):

> llmux랑 soma-work에서 오디오 입력 받도록해줘 astra-6.3에서 오디오 입력 받도록 되어 있는데 뭘 받는지 스펙확인하고 해당 오디오 파일과 제한 사항에 맞게 오디오 입력 받도록 기능 추가해줘 모델별로 받을수 있는 것만 받고 아니면 거부하도록해줘 이거 클로드 코드에서는 안될 것 같은데 soma-work webui에서는 되니까 이거 구현해줘
>
> $local:using-dotprd

Frozen scope (llmux side; soma-work side: soma-work `.prd/audio-input/ssot.md`):

1. Audio input exactly as Codex defines it for the models that declare it (`input_modalities` contains `audio` in
   openai/codex `models.json`): today `gpt-6.3-astra` only.
2. The formats and limits Codex applies: wav, mp3, m4a (mp4), webm, ogg; at most 50 MiB decoded per clip; at most
   20 minutes per recording.
3. Every other model refuses audio with a reason; nothing is silently dropped on a user request.
4. Clients: the Messages endpoint (Claude Code and soma-work send an `audio` block) and the Responses endpoint
   (Codex clients send `input_audio`).
5. Assumption stated to the owner 2026-12-15 04:10 UTC (Slack): soma-work keeps its local transcription for models
   without audio input; llmux only refuses audio to them.
