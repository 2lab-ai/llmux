# account-lending — SSOT (frozen)

- Repo: `2lab-ai/llmux`.
- Redaction (public repo): the Slack link is `[Slack DM link]`, the team bot's name is `[team bot]`.
  The unredacted text is kept in the owner's private notes.
- Frozen: 2026-12-10, appended 2026-12-11 (entries 3–6). Changes only by an explicit owner message → append it below, then re-plan.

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

3. 2026-12-11 — owner's answers to the plan's open decisions (multiple choice + free text):

   - Lent first: "Strict lent-first (Recommended)" — chosen option text: "Lent accounts always serve
     first. Inside each group, today's soonest-reset scoring still decides. Needs the small change:
     account priority + loan end time."
   - When a dedicated account or lent tier is used up (free text):

     "이렇게 해줘. 지금 물리적 구독을 추가하면 항상 공용 풀에 들어감.


     각각의 구독마다 공용 풀에 디폴트로 들어가는데 이걸 특정 key 풀에 배정할수 있음. 그리고 키별로 어떤 풀을 먼저 사용할지 정할수 있음. 디폴트는 공용 풀이고 아무것도 사용할수 없는게 있을경우 공용 풍르 사용함. dedicated pool에 할당된 구독이 있으면 이 구독중에서 설정된 스케쥴러대로 사용함.


     즉. pool을 명식적으로 분리하고 스케쥴러는 pool에 할당됨. 그리고 공용 pool은 디폴트로 모든 key에서 디폴트로 사용할수 있고, 각각의 key에 전용 pool이 있음. 이 key별로 먼저 저뇽ㅇ 풀이 있으면 전용 풀을 먼저 쓰고 그 다음에 없으면 공용 풀을 사용하도록해줘 


     일단 이거 dotprd로 만들고 나서 나에게 human-readable한 리포트를 만들어서 보여주고 나에게 컨펌 받고 작업 ㄱ"
   - Product scope (free text): "여기에는 누가 누구인지 한명인지는 중요하지 않고, 그냥 키별로 pool을 다르게 쓸수 있다는것임. 키에는 한명인지 여려명인지라는 판단과 중립적임. 용도별로 키를 다르게 쓰니까 "

4. 2026-12-11 — owner's confirm of the plan's readings R1–R7 (multiple choice): "All seven as
   written (Recommended)" — option text: "Next: two-engine review of the spec, then the per-pool
   scheduler. Nothing is pushed or deployed until that review and the gates pass."

5. 2026-12-11 — owner, after the confirm page:

   "저 리포트대로라면 10시간 남은 구독 두개는 "Z"의 dedicated pool로 할당되야하는 것임. 이걸 쉽게 설정할수 있어야함 llmux islands에서는 구독 우클릭으로 global일지 혹은 specific key일지 선택할수 있어야함
   그리고 llmux tui에서도 설정할수 있고 첫 대시보드에서 각각의 구독이 global인지 특정 key의 dedicated pool인지 확인할수 있어야함"

6. 2026-12-14 — owner: "작업 이어서 진행해줘"

## Fixed scope (from 1 and 2)

- Research and plan only. No code change in this round.
- Answer whether step 2 ("use the lent accounts first, then the bot's own") works on the current
  scheduler, and what makes it exact.
- Propose one generic structure in which a client key (a person, or a bot's set of per-user keys) is
  bound to the subscription accounts it may use: spare accounts, dedicated accounts, the shared pool.
- Each key holder can see the logical structure (pools, rules) and the physical one (accounts) that
  apply to them.
- The plan covers the scheduler, not only configuration.

## Fixed scope (from 3, replaces the design parts of the scope above)

- Pools are explicit. Every subscription belongs to one pool; a newly added subscription lands in
  the built-in shared pool.
- An operator can assign a subscription to another pool.
- Each key has an ordered list of pools to use first. The default is the shared pool, and the
  shared pool is the fallback whenever nothing earlier can serve.
- Each pool has its own scheduler. Within a pool, the configured scheduler picks among that pool's
  subscriptions.
- Keys are neutral about who holds them (one person, many, or a service); keys are per purpose.
- Order of work: update this `.prd` → a human-readable report to the owner → owner confirms → build.

## Fixed scope (from 5, adds to the scope above)

- Every key has its own dedicated pool. A subscription is either global (the shared pool) or in one
  key's dedicated pool.
- llmux Islands: right-clicking a subscription chooses global or a specific key.
- TUI: the same choice can be made, and the first dashboard shows for every subscription whether it
  is global or which key's dedicated pool it is in.
- Worked example to verify: the two subscriptions that reset in about 10 hours go to the dedicated
  pool of the key "Z".
