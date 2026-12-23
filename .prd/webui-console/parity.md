# Editable terminal actions
Status: shipped · implemented contract
Date: 2026-12-16

This inventory is tied to `src/tui/ui.rs::config_rows`. The test in
[`settings.test.mjs`](../../webui/test/settings.test.mjs) compares the actual
terminal action names and timing with the web controls. The baseline was
read from an attached TUI with fake accounts, then replayed via the browser
against the same isolated Rust router.

| Terminal action | Web control (설정) | Apply | Wire field |
|---|---|---|---|
| SchedMode | 계정 선택 방식 | live | `scheduler-mode.mode` |
| Ceiling7d | 주간 사용 한도 | live | `settings.seven_day_max` |
| CeilingFbl | Fable 주간 한도 | live | `settings.fable_weekly_max` |
| UsageMaxAge | 사용량 정보 유효 시간 | live | `settings.usage_max_age_secs` |
| CodexModel | Codex 기본 모델 | live | `codex.default_model` |
| CodexEffort | Codex 추론 강도 | live | `codex.reasoning_effort` |
| CodexFast | Codex 빠른 응답 | live | `codex.fast` |
| CodexUpstream | Codex 서버 주소 | restart | `settings.codex_upstream` |
| GrokEffort | Grok 추론 강도 | live | `grok.reasoning_effort` |
| RoutingEnabled | 모델별 라우팅 | live | `settings.routing_enabled` |
| RoutingDefaultGroup | 기본 공급자 | restart | `settings.routing_default_group` |
| RoutingOnEmptyGroup | 빈 그룹 처리 | restart | `settings.routing_on_empty_group` |
| QuotaFill | 한도 막대 기준 | live | `settings.quota_display` |
| ResetDisplay | 한도 초기화 시각 | tab | `sessionStorage["llmux-reset-format"]` |
| EmailMask | 이메일 가리기 | live | `settings.email_anonymous` |
| TuiEffects | 터미널 효과 | live | `settings.tui_effects` |
| TuiTheme | 터미널 색상 테마 | live | `settings.tui_theme` |
| FableWeekly | Fable 주간 막대 | live | `settings.show_fable_weekly` |
| GradientSpeed | 그라데이션 속도 | restart | `settings.tui_gradient_speed` |
| RawIoEnabled | 요청·응답 원문 기록 | live | `settings.raw_io_enabled` |
| RawIoMaxBody | 본문 기록 한도 | restart | `settings.raw_io_max_body_bytes` |
| Upstream | Anthropic 서버 주소 | restart | `settings.upstream` |
| ProxyPort | 프록시 포트 | restart | `settings.proxy_port` |
| ProxyMaxBody | 요청 크기 한도 | restart | `settings.proxy_max_request_bytes` |

## Additional controls

- **구독** handles subscription login, a new Anthropic key, manual selection,
  account limits, pause/resume, removal, usage refresh and reset credits.
  It distinguishes spent and remaining quota, absolute UTC and countdown,
  name and scheduler order, exhausted folding and compact mode.
- **사용자별 풀** sets key order and binds subscriptions. A reset-linked
  assignment ends an hour before reset. Expiry returns a paused account.
  **이름 있는 풀** manages pool creation, mode, ordering and deletion.
- **사용량** retains window and model filters, 24/72-hour statistics,
  hourly/daily/monthly ledger grouping, day and series performance filters,
  and a pausable log. **작업** sorts by recency, tokens or requests for
  administrators. **요청** can freeze, filter, copy and open an exchange.
- The read-only Config rows are informational. In particular, the
  daemon rejects the retired retention setting. The local terminal's
  in-process reload key reads a local file and is unavailable in attach
  mode. Web refresh fetches current state. It never imports files from a
  viewer's machine, replaces a daemon config or shuts the daemon down.
