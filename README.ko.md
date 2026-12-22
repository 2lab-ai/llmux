# llmux

[English](README.md) | 한국어

AI 코딩 구독이 여러 개일 때 계정마다 사용량이 얼마나 남았고 언제 초기화되는지 한눈에 보여 주는 무료 오픈소스 도구입니다. Claude Code 한 세션에서 Claude, GPT, Grok을 함께 쓸 수도 있습니다.

![llmux Islands 화면: 계정 4개의 사용량 막대와 초기화까지 남은 시간](screenshots/llmux-islands-workspace.png)

<sub>macOS 앱, 데모 데이터, 2026-10-08 촬영. 5시간 한도 표시는 2026-11-10에 없어졌습니다.</sub>

llmux는 두 부분으로 되어 있습니다. llmux Islands는 남은 사용량을 보여 주는 macOS·Linux 데스크톱 앱입니다. `llmux`는 내 컴퓨터에서 도는 로컬 프록시(`localhost:3456`)입니다. 계정을 보관하고, 모델 이름에 따라 요청을 알맞은 계정으로 보냅니다. Claude Code, Codex CLI, Google Antigravity CLI(`agy`)를 연결해 쓸 수 있습니다.

이 문서는 짧은 안내입니다. 자세한 설명은 영문 문서에 있고, 내용이 서로 다르면 [영문 README](README.md)를 기준으로 합니다.

## 할 수 있는 일

- **계정별로 남은 주간 사용량과 초기화 시각 보기.** 연결한 Claude, Codex(ChatGPT), Grok, Gemini 구독마다 7일 한도가 얼마나 남았고 언제 초기화되는지 보여 줍니다. macOS와 Linux에서는 [Islands 앱](docs/llmux-islands.md#what-it-shows)으로, 터미널에서는 `llmux dashboard`로 봅니다.
- **Claude Code 안에서 다른 회사 모델에게 검토 맡기기.** 코드는 Claude가 쓰고, 검토는 GPT나 Grok 모델을 지정한 에이전트가 같은 세션에서 맡습니다. 검토 요청은 내 ChatGPT나 Grok 계정으로 갑니다. [설정 방법](#claude가-짜고-gpt가-검토하기)은 아래에 있습니다. Gemini 모델은 Claude Code에서 쓸 수 없습니다.
- **구독으로 쓴 양을 API 가격으로 계산하기.** llmux를 거친 요청마다 각 회사가 공개한 API 단가를 적용합니다. 긴 프롬프트에 적용되는 더 높은 단가와 캐시 읽기·쓰기 비용도 [계산에 들어갑니다](docs/models.md#per-request-price-classes). `llmux dashboard`에서 `U`를 누르면 나옵니다. 추정치이며 실제 청구액이 아닙니다.

llmux는 [MIT 라이선스](LICENSE)로 공개된 무료 프로그램입니다. Claude, ChatGPT 같은 서비스의 구독료는 지금처럼 각 회사에 냅니다.

## 설치

[Homebrew](https://brew.sh)로 앱과 명령줄 도구를 함께 설치합니다. macOS와 Linux에서 명령이 같습니다.

```bash
brew install 2lab-ai/tap/llmux 2lab-ai/tap/llmux-islands
```

- **macOS:** 앱은 Apple silicon Mac과 macOS 14 이상이 필요합니다. Intel Mac에서는 명령줄 도구만 설치하세요.
- **Linux:** 앱은 x86_64와 arm64를 지원하고 glibc 2.39 이상, Qt 6.8 이상, Kirigami 6, LayerShellQt 6이 필요합니다. 앱을 설치하기 전에 [배포판별 패키지](llmux-islands-linux/README.md#install-with-homebrew)를 먼저 설치하세요.
- **명령줄 도구만:** `brew install 2lab-ai/tap/llmux`

업데이트는 `llmux update`로 합니다.

## 처음 쓰는 순서

1. **llmux Islands**를 엽니다. macOS는 응용 프로그램 폴더에, Linux는 앱 메뉴에 있습니다.
2. **Connect your first account**를 눌러 로그인합니다. Linux v0.2.28에서는 버튼 이름이 **Add account**입니다. 구독이 여러 개면 계정마다 반복합니다.
3. 계정마다 남은 주간 사용량과 초기화 시각이 나오는지 확인합니다.

터미널에서 해도 됩니다.

```bash
llmux login           # Claude 구독. 계정마다 한 번씩 실행
llmux login --codex   # ChatGPT(Codex) 구독
llmux login --grok    # Grok 구독

llmux run             # llmux를 거쳐 Claude Code 실행
llmux run --codex     # llmux를 거쳐 Codex CLI 실행
llmux dashboard       # 남은 사용량, 요청 기록, 비용 추정치 보기
```

## Claude가 짜고 GPT가 검토하기

`llmux login --codex`로 ChatGPT 계정을 연결한 뒤, 프로젝트에 `.claude/agents/gpt-reviewer.md` 파일을 만듭니다.

```markdown
---
name: gpt-reviewer
description: Independent code reviewer running on GPT. Use for a second-opinion review of a file or diff.
model: gpt-6-astra[1m]
tools: Read
---
Read the file you are given, list concrete defects with line numbers, and end with
one line: VERDICT: <APPROVE|REQUEST_CHANGES>.
```

`llmux run`으로 Claude Code를 켜고 "gpt-reviewer에게 sample.py 검토를 맡기고 결과를 요약해 줘"처럼 부탁하면 됩니다. Grok에게 맡기려면 `llmux login --grok`을 실행하고 `model:`에 `grok-4.7`을 적은 에이전트를 하나 더 만듭니다. 실제로 돌린 기록은 [multi-model agents](docs/multi-model-agents.md)에 있습니다.

## 하지 않는 일과 제한

- **한도를 다 써도 다른 회사 모델로 바꾸지 않습니다.** 기본 설정에서는 같은 회사 계정 안에서만 다음 계정을 고릅니다. 다른 회사 모델은 `/model`이나 에이전트의 `model:`로 직접 지정합니다. ([schedulers](docs/schedulers.md#what-you-experience))
- **팀에서 계정을 나눠 쓰는 용도가 아닙니다.** 한 사람이 자기 계정을 쓰기 위한 도구입니다. ([compliance](README.md#compliance--caveats))
- **Windows용은 없습니다.** macOS와 Linux만 지원합니다.
- **비용 추정치에는 llmux를 거친 요청만 들어갑니다.** Claude Code나 Codex가 따로 남긴 기록은 읽지 않습니다.
- **API 키와 OpenRouter 계정은 쓴 만큼 내는 방식이라 주간 한도 자체가 없습니다.** Anthropic API 키를 추가하면 그 키로 처리한 요청은 Anthropic이 따로 청구합니다.
- **구독을 다른 프로그램에서 써도 되는지는 회사 정책에 따라 다르고, 정책은 예고 없이 바뀔 수 있습니다.** Google은 외부 도구를 통해 Antigravity를 쓰면 약관 위반이라고 밝혔고, 실제로 계정을 정지한 일이 있습니다. Gemini 계정을 연결하기 전에 [Gemini accounts](docs/configuration.md#gemini-accounts)를 읽어 보세요.

## 영문 문서

- [llmux Islands](docs/llmux-islands.md): 데스크톱 앱 설치, 화면 설명, 문제 해결
- [multi-model agents](docs/multi-model-agents.md): Claude Code에서 GPT·Grok 에이전트 쓰기
- [FAQ](docs/faq.md): 비용 추정, 제한, 자주 묻는 질문
- [models](docs/models.md): 모델 목록, 별칭, API 단가
- [schedulers](docs/schedulers.md): 계정을 고르는 기준
- [configuration](docs/configuration.md): 설정 항목
- [operational reference](docs/operational-reference.md): 명령어와 대시보드 단축키
- [전체 문서 목록](docs/README.md)

llmux는 Anthropic, OpenAI, xAI, OpenRouter, Google과 제휴한 제품이 아닙니다.
