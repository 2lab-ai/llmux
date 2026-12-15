# llmux Islands

`llmux-islands` is a native desktop companion for llmux. It shows account usage in a floating island on macOS and a Qt/KDE interface on Linux. Both read the same daemon data.

The app does not read `~/.config/llmux.json` or provider credentials. It asks the installed llmux CLI for an endpoint-bound local control key through a private pipe, keeps it only in the HTTP executor, and reads usage from the daemon. Remote connections use their explicitly configured control key.

![llmux Islands workspace with four accounts, usage bars, reset timers, and the Start coding row (captured before the 5-hour window was retired on 2026-11-10)](../screenshots/llmux-islands-workspace.png)

*Real app UI with demo data, built from the Islands get-started source (PR #196, preview channel). Captured 2026-10-08.*

Older recording (2026-07-02, previous UI): [GIF](../screenshots/llmux-islands-demo.gif), [original MOV](../screenshots/llmux-islands-demo.mov)

## What it shows

- Per-account Claude / Codex / Grok / Gemini / API-key usage from the llmux daemon.
- The 7-day quota window with reset timing (no provider reports a 5-hour window since 2026-11).
  When the daemon reports a **Fable weekly** limit for a Claude account, it rides the same
  7d row (2026-11-26): the text reads `60% (40%)` — 7d left, then Fable left in brackets —
  and Fable is the same segmented bar in lavender, one layer down: behind the 7d bar and shifted
  down and to the right, so its lower and right edges show like a card stacked behind it, with the segments Fable has used up drawn as dashed outlines
  (2026-11-27; it never covers the 7d fill). It runs past the 7d fill when Fable has more left
  than the week, and turns red while the daemon marks Fable as the limiting window. Hover the row
  for both values and both resets. ☰ → **Show Fable weekly (7d)** turns the Fable bar and the
  `(40%)` off.
- Token/auth health and degraded accounts. The key-icon row (time left on each account's
  access token) is hidden by default since 2026-11-26; turn it on with ☰ → **Show token expiry**.
- A **NEEDS ATTENTION** box at the top of the panel when an account needs re-login, has run
  out of its 7d quota, is close to it, or is degraded. Its top-right buttons:
  **–** moves the box under the account tiles and keeps it there — a problem that appears
  later shows on top again, alone; **×** dismisses the rows in that box until their problem
  clears and comes back (a row is forgotten 15 minutes after its problem is gone). These
  choices are kept on this Mac only. Since 2026-11-27 the closed island shows no warning chip
  (`AUTH 3`, `LIMIT 2`, `7d 8%`); warnings are here, in NEEDS ATTENTION.
- A **Start coding** row (preview channel) that opens Claude Code or Codex in a chosen project folder through llmux.
  **Choose project folder** opens the folder picker above the island and without blocking it
  (2026-11-27): the island keeps responding and stays open while the picker is up.
- A closed floating island label:

```text
Llmux Islands [mascot] [Claude activity] [Codex activity] [Grok activity] [Gemini activity]
```

Activity counters are hidden when the count is zero. When one or more sessions
are active, the counter animates with a rainbow loop; the mascot stays still.

**OpenRouter accounts are not modeled yet** (2026-08-21). The shared UI
contract has no openrouter provider case, so an `or:*` account surfaces here
with an `unknown` provider, and Islands cannot start an OpenRouter login — the
shared core rejects that provider. Add the account elsewhere instead
(`llmux login --openrouter`, or the TUI dashboard's `n` provider picker, which
does carry OpenRouter); the daemon, CLI, and TUI serve it normally. The
Swift shell needs tolerant provider decoding plus an icon before Islands can
carry the fourth backend group.

**Gemini accounts** (2026-10-15, preview channel) use the same account tiles.
Google reports one 7-day quota window for them, like every provider now. The
account provider list includes **Sign in to Google (Gemini)**, which runs the
daemon-owned Google login like the other sign-ins. Google states that using
Antigravity through third-party tools or proxies violates its terms and has
suspended accounts for it; read [Gemini accounts](configuration.md#gemini-accounts)
before you connect one.

Recent-activity rows use a dark gray background for requests received through the OpenAI Responses endpoint, including when served by a Claude model. Anthropic endpoint requests retain their existing background, regardless of backend. This distinction is shared by macOS and Linux; historical records without endpoint metadata retain the original background.

## Lend a subscription to a key (pools)

Each subscription serves either every key (**Global**) or one client key first
([subscription pools](operational-reference.md#subscription-pools)). Choose it from the
account's menu: right-click the tile on macOS, or open the card's **⋯** menu on KDE
(shown with **Advanced**).

- **Pool → Global** returns the subscription to global use (the default).
- **Pool → a key's name** lends it to that key: the key uses it before the global
  subscriptions, and no other key can use it.
- **Until next reset → a key's name** lends it the same way, with an end time one hour
  before the subscription's weekly reset. The daemon refuses this less than an hour
  before the reset; Islands shows the daemon's reason under the tiles on macOS and in
  the operation receipts on KDE.

The current choice has a check mark. A subscription in a named pool (set with
`llmux pool assign`) shows that pool checked and greyed out; named pools are set from
the CLI or HTTP. Revoked keys are not offered; suspended keys are. A subscription that
is not global shows its key or pool name on the tile (the card on KDE), plus
`until HH:MM` (local time, with the date when the end is more than a day away) when
the loan has an end time, so you can see it without opening the menu. A lent subscription that its key is using is marked current like the
global current (the card's **Current** label on KDE; macOS tiles have no current marker).

The menu needs a daemon with pools (not on a stable release yet; see
[release availability](operational-reference.md#release-availability)). An older daemon
reports no pools, so every tile reads as global and a choice fails with the daemon's
HTTP status.

## Native presentation boundaries

The shells share semantic state and behavior, not a cross-platform widget tree.

- macOS retains the shipped SwiftUI/AppKit presentation from before the UI
  renewal: the colored quota mosaic, rounded account tiles, Statistics surface,
  and native menu hierarchy. Receipt metadata remains available in Statistics.
- KDE uses a black canvas, white opacity tiers, square controls, and equal-width
  data grids. Buttons, fields, selectors, switches, and labels follow one 32px
  control row and the exact 4/8px alignment rhythm documented in the port's
  `design.md`.

On KDE, credential metadata, secondary quota windows, analytics detail, request
receipts, daemon configuration, events, maintenance, diagnostics, and build
metadata live in a labelled, local-only **Advanced** disclosure. Offline,
authentication, warning, failure, and destructive-confirmation states are
never hidden there. macOS intentionally keeps its original information
hierarchy rather than copying this Linux disclosure.

Privacy masking, actions, and receipts come from the shared Rust UI state on
both platforms. Opening Linux Advanced does not dispatch an action, touch the
daemon, or persist state.

The closed island is the one surface both shells draw alike (2026-11-27, the
start of pixel parity for the Linux port): the notch-shaped black pill with
`Llmux Islands`, the pixel crab (it walks and hops while Claude sessions run),
one icon and rainbow count per provider with sessions in flight, and an
`offline` chip when the daemon is unreachable (the provider counts are then
hidden, the crab dimmed). Beside a physical notch the label splits around it
(see below). Sizes, spacing and timing are the
macOS values; text uses Inter spaced to the SF Pro Rounded widths. Both shells
render the same four closed states in snapshot mode for side-by-side
comparison (KDE: `--snapshot-dir`; macOS: `LLMUX_ISLANDS_SNAPSHOT_KIND=label`),
and `llmux-islands-linux/dev/kde-preview.sh` shows the KDE shell from a Mac.

## Requirements

- macOS 14 or later on Apple silicon (the v0.2.28 app is arm64 only), or Linux (x86_64 or arm64) with Qt 6.8+, Kirigami 6 and LayerShellQt 6.
  On Linux, install the [runtime packages for your distribution](../llmux-islands-linux/README.md#install-with-homebrew) first.
- llmux CLI from the same release as the app (the cask installs it).
- Claude Code or Codex installed to launch that coding app from Islands on macOS.
- An existing Claude, ChatGPT, Grok, Google (Gemini) or API-key account to connect.

Islands starts its configured local daemon when necessary. The local CLI provides
a control key only for its configured port. Keep the port in Islands aligned with
`proxy.port` and use the matching CLI from the same channel.
Node.js/npm are needed on a daemon serving Claude models to Codex through the
Agent SDK; see [Codex frontend prerequisites](codex-frontend/README.md).

## Install

On a fresh Homebrew installation, choose one channel. Naming the CLI formula
and the cask explicitly lets Homebrew trust those two packages individually.

**Stable**

```bash
brew install 2lab-ai/tap/llmux 2lab-ai/tap/llmux-islands
```

**Rolling preview**

```bash
brew install 2lab-ai/tap/llmux-preview 2lab-ai/tap/llmux-islands-preview
```

If you already trust the matching CLI formula, install just the cask with
`brew install --cask 2lab-ai/tap/llmux-islands` or
`brew install --cask 2lab-ai/tap/llmux-islands-preview`. If Homebrew asks for
trust, review its [tap trust guide](https://docs.brew.sh/Tap-Trust#installing-from-a-tap)
before granting access to the named packages.

Homebrew selects the app for this computer.

- **macOS** installs `LlmuxIslands.app`. Launch it from Applications or Spotlight.
  The setup screens and Start coding launcher below have shipped since v0.2.25.
- **Linux** installs `llmux-islands-linux` for your CPU. Open **llmux Islands (Homebrew)**
  or **llmux Islands (Homebrew Preview)** from the application menu, or run
  `llmux-islands-linux`. Select **Add account**
  on the Usage page to sign in.

Use `llmux update` to upgrade both the CLI and the app on the active channel. The casks conflict, so switch
the installed cask and CLI together with `llmux channel preview` or
`llmux channel stable`. Reopen the Linux app after an upgrade or channel switch.

The switch uses short package names. On Homebrew 7, review and trust both
target packages before switching if you have never installed that channel.
For preview, grant trust to these two items. For stable, omit `-preview` from both names.

```sh
brew trust --formula 2lab-ai/tap/llmux-preview
brew trust --cask 2lab-ai/tap/llmux-islands-preview
```

### Stable 0.2.24

The macOS 0.2.24 app (2026-10-07) predates these screens and cannot authenticate local
control: it adds `x-api-key` only to remote requests, while the daemon requires an
admin credential on `/llmux/*` even from loopback (confirmed from source, not
reproduced in a running app). Upgrade with `llmux update`.
Per-release status: [Release availability](operational-reference.md#release-availability).

## When the island opens and closes

In short: it opens when you point at the notch or click it, and closes when you
leave it, click elsewhere, or press Esc. Nothing else opens it, except setup on a
first launch with no accounts. (Rules as of 2026-11-26.)

**Opens**

- Rest the pointer on the notch for 0.3 seconds (hover-open).
- Click the notch.
- First launch only: a short open-and-close at start-up, and setup when the
  workspace has no accounts. A display change (a remote screen resized, a display
  waking, a monitor added) no longer replays the start-up animation, and keeps the
  window when the screen geometry did not change.

**Closes**

- A hover-opened island closes 0.5 seconds after the pointer leaves it, unless you
  are typing in one of its fields.
- Clicking inside pins it: it then stays open until one of the next three.
- A click outside the island.
- A click on the notch.
- Esc.

While a window the island opened is up — the project-folder picker — the island
neither opens nor closes by itself. That picker now opens above the island.

These rules follow what the common open-source notch apps do (checked 2026-11-27):
boring.notch and Atoll open on a 0.3-second hover and close shortly after the pointer
leaves; NotchDrop and Claude Island close only on an outside click; none of them
replays its intro animation when a display changes.

**Closed island on a display with a camera notch.** The label's items — the
mascot, then one icon and count per provider — split around the notch where the
two wings come out closest in width (`crab ✳4 | ◎1 G1`), each item at the outer
end of its wing like the iPhone Dynamic Island, so spare width sits next to the
notch and reads as notch. A small dot stands in when there is nothing to show.
There is no warning chip (2026-11-27). Before 2026-11-26
the closed island was hidden on these displays, so the label never showed.

## First launch

Open the floating notch at the top of your screen by clicking or hovering over it.
An empty or unavailable workspace opens setup once at launch. The screen separates
connecting, ready with no accounts, connection failure, and connected accounts.

1. Choose **Connect your first account**, then the account provider. The existing
   daemon-owned sign-in flow opens the provider authentication page.
2. Once the account appears, choose **Claude Code** or **Codex**, then **Choose
   project folder**. Folder selection starts no process.
3. Choose **Open in Terminal**. A new Terminal session runs `llmux run` or
   `llmux run --codex` in that folder. **Copy command** is an alternative.

After the first account appears, the tiles show each account's 7-day usage with reset timers — this is the view most people install Islands for.

The app reports Terminal dispatch, not a completed model request. Missing tools
have a copyable installation command. A Terminal permission refusal leaves the
copy-command route available. Project launch currently supports local connections;
remote users launch their existing CLI with their configured remote connection.
No project path is persisted by the launcher.

## Build and run from source

For Linux see [Build and run on Arch Linux](../llmux-islands-linux/README.md#build-and-run-on-arch-linux).
On macOS you need Xcode 15+, XcodeGen (`brew install xcodegen`), and Rust via rustup.

```bash
cd llmux-islands
xcodegen generate
xcodebuild -project LlmuxIslands.xcodeproj -scheme LlmuxIslands -configuration Debug \
  -derivedDataPath build \
  CODE_SIGN_IDENTITY="-" CODE_SIGNING_REQUIRED=NO CODE_SIGNING_ALLOWED=YES build
open build/Build/Products/Debug/LlmuxIslands.app
```

Click the notch again or click outside it to hide the island. macOS has no menu-bar gauge icon.

## Email anonymous mode

Use **Email anonymous** in the Islands menu when recording or screen-sharing real usage.

When enabled, email addresses in the Usage area are post-processed into a pixelized mosaic so the layout remains faithful but the text is unreadable. Non-email placeholders remain readable.

This is different from demo mode:

- **Email anonymous mode** preserves your real live usage state and pixelizes emails in the UI.
- **Demo mode** replaces displayed identities with stable fake addresses and keeps the notch open. It still uses the live daemon; use fixture snapshots for isolated media.

## Privacy-safe screen captures

For fixture-only production-view PNGs, run the built executable directly:

```bash
LLMUX_ISLANDS_SNAPSHOT_DIR=/tmp/islands-captures \
LLMUX_ISLANDS_SNAPSHOT_KIND=onboarding \
/path/to/LlmuxIslands.app/Contents/MacOS/LlmuxIslands -emailAnonymousEnabled YES
```

This exits before any app window, daemon, credential helper or Terminal action.
`onboarding` renders connecting, empty, account connection, offline, ready and
project-selected screens using synthetic data. `stats` includes mixed incoming
Anthropic/OpenAI Activity rows; `label` renders the closed notch. Label footage as
demo data. Snapshot mode never reads a saved project, remote host or tool inventory
for the launcher. The existing live `--demo` mode below still polls the daemon;
it is not the same privacy boundary. The old recorder scripts may quit a running
Islands app and should not be used to capture an unrelated active session.

## Demo and recording mode

For public screenshots or GIFs, launch the app with demo mode:

```bash
open -na /path/to/LlmuxIslands.app --args --demo
```

or set:

```bash
LLMUX_ISLANDS_DEMO=1 open -na /path/to/LlmuxIslands.app
```

Demo mode:

- Shows stable fake emails instead of real account names.
- Holds the island open for recording.
- Can force activity counters with `LLMUX_ISLANDS_DEMO_INFLIGHT`, for example:

```bash
LLMUX_ISLANDS_DEMO=1 LLMUX_ISLANDS_DEMO_INFLIGHT="claude=3,codex=2" open -na /path/to/LlmuxIslands.app
```

From the repository root, the recording helpers are:

```bash
demo/record-islands.sh
demo/record-all.sh
```

The app capture needs a one-time macOS **Screen Recording** grant for the terminal that runs the recorder.

## Remote daemon

Local control requests are authenticated too. The private CLI handoff returns only the control key for the matching configured proxy port and refuses a remote CLI configuration. The handoff is available on macOS from v0.2.25 and on Linux from the first Homebrew build. Use the matching CLI from the same channel. The key never enters view state, saved app preferences, logs, or clipboard. HTTP 401/403 means the daemon is already running and does not trigger a spawn/restart.

A remote connection needs two things you provide:

- **An HTTPS endpoint.** This is the app's own rule: any non-loopback endpoint must use HTTPS, HTTP is allowed only for loopback, and redirects are denied. llmux does not terminate TLS; the CLI's remote mode is plain HTTP over a trusted overlay. Put an HTTPS reverse proxy in front of the remote daemon.
- **An admin-scope key.** Control reads such as dashboard and status require admin scope; keys issued by default are data-plane only and fail here.

Configure the HTTPS host/port and that control `x-api-key` in **Connection settings**. A stored remote key is bound to that endpoint: changing host/port requires an explicit replacement, and switching to local discards it.

Project launch is local only. Remote users launch their existing CLI with their configured remote connection.

Do not expose mutating llmux endpoints to an untrusted network without the API key.

## Troubleshooting

### The island cannot connect

- On macOS v0.2.24, run `llmux update` to upgrade the app and CLI together.
- Use **Retry** or **Connection settings**.
- If the private local helper is missing, use **Copy update command** to update
  both llmux and Islands on the app’s release channel (preview date version or
  stable version). Source builds require rebuilding the matching CLI too.
- Keep the app port equal to `proxy.port` in the CLI configuration; a mismatch
  fails closed.
- Do not restart merely because the daemon returned 401/403.

For manual diagnosis:

```bash
llmux restart
llmux status
```

### Adding an account says "login failed"

The panel now names the reason. **"the sign-in callback port is in use"** means another
login is still holding the browser callback port (Gemini uses 51121, the same port as the
Antigravity CLI). Before 2026-11-26 a cancelled login could keep that port until the daemon
restarted; a daemon on an older build needs `llmux restart` once. The daemon log
(`~/.local/state/llmux/server.log`) records every GUI login as `login started`, then
`login finished`, `login failed` with the full reason, or `login cancelled`.

A Google account that Google has suspended for Antigravity use can still sign in, but its
requests keep failing with 403 — the log says `Google suspended Antigravity access`.
Re-adding the account does not lift a suspension.

### The app build cannot find an Xcode project

Regenerate it from `project.yml`:

```bash
cd llmux-islands
xcodegen generate
```

### Screen recording is black or incomplete

Grant Screen Recording permission to the terminal app that runs `demo/record-islands.sh`, then restart that terminal and record again.
