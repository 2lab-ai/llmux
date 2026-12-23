# 30 · Web console for shared installations
Status: shipped · implemented contract
Date: 2026-12-16

[User journeys](webui-console/trace.md) · [Terminal parity](webui-console/parity.md) · [Delegated keys](31-islands-key-access.md)

## 01 · Purpose

An operator who only has a browser needs to check the whole team's work, assign capacity and see whether an edit has taken effect. Request and response contents, including inferred titles, belong to administrators. Web membership is separate from client keys and from upstream identity management. This amends [26](26-web-session-dashboard.md) without changing [28](28-account-lending-and-key-pools.md).

| Screen or capability | Member | Account manager | Administrator |
|---|---|---|---|
| Whole team task list, status and timing | Yes | Yes | Yes |
| Conversation, instructions, request details, files, logs, per-user usage | — | — | Yes |
| Connect, pause, resume or remove a subscription | — | Yes | Yes |
| Assign to a user or pool, choose a user's ordered extra pools | — | Yes | Yes |
| API keys, limits, manual selection, credits, named pool definitions, global settings, access | — | — | Yes |

Every user signs in. An unmatched user has no access. A web grant never creates a client key. A pool assignment changes routing, never a person's web role. Web administrators have no grant-admin button. No generic HTTP relay, shell, bulk import or daemon shutdown. No changes to the provider protocols or unrelated services.

## 02 · Architecture

Keep the existing same-origin Node service, Rust scheduler and static Web Components. A separate SPA would split the session drawer, polling and theme conventions. Communicating directly with the daemon would put the administrator credential in the browser. Each request resolves one verified identity, checks a per-operation role allowlist, validates the payload, sends a fixed operation to the configured daemon and reads a scoped response. All grants live in a private, atomically updated file outside the document root. Subscription and scheduler changes use the daemon's existing read-merge-write handlers. Server-side credentials stay out of public bundles, responses and logs.

The console uses @2lab.ai/ui 0.53.0 built from [2lab-ai/ui#115](https://github.com/2lab-ai/ui/pull/115). Settings use its settings-nav and setting-row. A new reusable ui-resource-picker searches labelled options in groups and emits a selection. It is used inside a confirmation flow and does not submit or fetch data. Use the kit's app bar, model marks, segmented controls, drawers, dialogs, charts, meter and feedback components where appropriate. No bundled copy of an external product or brand.

## 03 · Observations and interaction design

- In the earlier layout, ten columns and repeated action buttons required horizontal scrolling on small screens. The previous account handler in `webui/public/app.js` at b9515e8 displayed a toast for every operation.
- [RULES] [Linear filters](https://linear.app/docs/filters) keep status and owner in the same view and expose non-sensitive filters in the URL. Preserve the current view, filters and return location when inspecting a task. Never share prompt search terms in a URL.
- [RULES] [Stripe roles](https://docs.stripe.com/get-started/account/teams/roles) describe both abilities and constraints. Show the effective privileges by the role control before granting access.
- [RULES] [WAI radio group](https://www.w3.org/WAI/ARIA/apg/patterns/radio/) provides a single keyboard stop, arrow-key selection and Space. [2lab.ai/ui](https://2lab.ai/ui/docs/designs) provides tokens, the Korean controls and status colours. Use the actual source contract at e7cbd68 and its successor.
- [UI] A compact, left-aligned work list with stable status groups, aligned data and a useful zero state is the entry. Preserve detailed conversation, request paging, agent tree and raw inspection for admins. Put subscription state, quota, reset time and assignment on the list, and changes in a focused editor. Use task-specific labels and an explicit save. Show a pending change separately from runtime values. At phone width reflow rows, labels and actions, open one full-width editor and return focus on close.
- [UI] Default kit light and dark themes. Surface, raised surface, text, secondary, accent and border resolve to #fff, #f1f1f1, #18181a, #57575d, #1f6dc2 and #e4e4e4 in light mode. Use the matching dark tokens. System sans for Korean, tabular numerals, mono for identifiers. 4/8 spacing rhythm. Colour accompanies status text. Respect keyboard, zoom, reduced motion and touch input.

```
llmux     계정    작업    사용량    요청    설정        상태   내 역할
작업             상태 · 담당자 · 출처                 검색
실행 중    담당자   작업 또는 공개 번호   모델/종류   시간
           └─ 관리자 상세 → 요청 → 원문 → 같은 작업으로
구독       공급자   구독 · 상태     주간 잔량     배정 대상
           └─ 배정 → 사용자 전용 / 이름 있는 풀 / 공용 → 결과
설정       검색     목록과 현재값 → 변경 검토 → 적용 시점
           └─ 접근 권한 → 이메일 → 역할 → 적용 / 회수
```

The subscriptions page is labelled **계정** and comes first for administrators and account managers
since 2026-12-17 (8f503add). Older text in this folder that says 구독 means that page.

## Acceptance

1. Sign in as all three roles and an unlisted identity. Run [the access scenarios](webui-console/trace.md) in both cache orders. Inspect the response bytes as well as the screen. Verify revoked roles on an existing session.
2. Use every interactive Config item and match all actions to the source. Verify acknowledgment names and readback, restart requirements, invalid input, unsuccessful saves and session preferences.
3. Exercise account and pool mutations on an isolated daemon. Confirm cancellation, errors, expired logins and pending credit states. Never use a real reset entitlement to demonstrate the button.
4. Check keyboard, narrow and wide layouts with populated data, long names and empty data. Confirm the library build and original session features load after a hard refresh.
