# account-lending — SSOT (frozen)

- Repo: `2lab-ai/llmux`.
- Redaction (public repo): the Slack link is `[Slack DM link]`, the team bot's name is `[team bot]`.
  The unredacted text is kept in the owner's private notes.
- Frozen: 2026-12-10. Changes only by an explicit owner message → append it below, then re-plan.

## Verbatim dictation (oldest first)

1. 2026-12-10 — owner:

   "[Slack DM link]

   이 내용을 이용하여 llmux에 여유 계정을 추가하고 또 특정 유저에게만 dedicated 구독을 추가해서 해당 유저의 요청은 이렇게 할당된 dedicated로 사용할 수 있도록 하고 싶은데

   /zworkflow:using-dotprd 로 리서치해서 현재 구조와 스케쥴러까지 포함하여 어떤식으로 자유롭게 구독을 사용할수 있을지에 대해 제안해줘

   특히 soma-work엑서 llmux에 그냥 수동적으로 key와 요청을 보내고 있는데, 각각의 키(개별 유저)에 대해서이렇게 llmux에 설정된 논리적 구조와 물리적 구조를 이해할수 있고 유저가 원하는대로 구독 계정을 사용할수 있는 일반적인 제네릭하고 유연한 구조를 리서치해서 제안해줘 (지금 수정하는거 아님 충분히 리서치하고 어떻게 할지 계획을 세워야함)"

2. 2026-12-10 — the linked message, pasted by the owner:

   "목적
   계정의 효율적 사용과 [team bot]의 토큰 부족 및 효율적 사용을 위해 하기와 같이 설계 검토 하고 싶음.

   현재상황
   • 관리 풀에 있는 계정은 개인용만 조정이 가능한 상태임.
   • 개인용 계정은 요청 시 배정 하나 상황에 따라 남아돌거나 재충전시간이 도래하나 사용하지 않은 계정이 발생함. 또한 재충전 시점은 계정별로 다른 경우가 많음.

   개선방향.
   • 개인 계정에 대해 사용량이 충분히 남아있으나 개인에게 배정되지 않은 ai 계정에 대하여 임시배정 방식으로 [team bot]에게 제공하고 재충전시점 이전에 회수한다.

   임시 배정 — 재충전까지 36시간 이하 남은 개인 자원의 미배정 재충전시간 / 토큰 상태을 확인하고, 운영자가 그중 일부를 [team bot]에게 수동으로 연결한다.
   우선 차감 — 임시 배정된 계정의 정보를 [team bot]에게 알려주면 [team bot]는 임시 배정된 계정을 우선으로 사용하여 보유중인 계정의 사용을 최소화 한다. 배정된 계정의 사용을 다하면 전용 계정을 사용한다.
   배정 종료(회수) — 연결한 개인 계정의 재충전 시점 이전에 임시 연결을 종료하고, 새로 충전된 자원은 개인 배정 대기 상태로 전환한다.

   2.를 할 수 있을지가 궁금합니다."

## Fixed scope (from 1 and 2)

- Research and plan only. No code change in this round.
- Answer whether step 2 ("use the lent accounts first, then the bot's own") works on the current
  scheduler, and what makes it exact.
- Propose one generic structure in which a client key (a person, or a bot's set of per-user keys) is
  bound to the subscription accounts it may use: spare accounts, dedicated accounts, the shared pool.
- Each key holder can see the logical structure (pools, rules) and the physical one (accounts) that
  apply to them.
- The plan covers the scheduler, not only configuration.
