# llmux Islands

Islands shows account usage and reset times in a native panel on macOS and Linux.
The Linux **preview** adds the compact workspace, project launcher and four Statistics tabs.
Linux stable v0.2.28 keeps the previous layout. [Choose a channel](#install).

Both apps read the daemon dashboard. For local control they request a key for the configured port through a private pipe to the installed CLI. The apps never read `~/.config/llmux.json` or stored provider credentials.

![llmux Islands workspace with four accounts, usage bars, reset timers, and the Start coding row (captured before the 5-hour window was retired on 2026-11-10)](../screenshots/llmux-islands-workspace.png)

*macOS with demo data, captured 2026-10-08 (PR #196).*

Older recording (2026-07-02, previous UI): [GIF](../screenshots/llmux-islands-demo.gif), [original MOV](../screenshots/llmux-islands-demo.mov)

## What it shows

- **Usage** shows Claude, Codex, Grok, Gemini and API-key accounts. Compare the remaining 7-day quota with the live reset countdown. A missing reading shows `--`. In Linux preview, select the account count for in-flight work, token information and operation results.
- **Fable weekly** appears behind the main bar when available. In `60% (40%)`, 60% remains for the account and 40% for Fable. The lavender segments show what is left, dashed outlines show what was used, and red indicates a limiting window. Hover to compare both resets. Use ☰ → **Show Fable weekly (7d)** to hide the second reading.
- **Show token expiry** in ☰ adds the key row. The setting defaults to off. Expiration warnings remain visible.
- **NEEDS ATTENTION** groups sign-in failures, exhausted or low quota, and degraded accounts. **–** moves the current rows below the tiles. **×** dismisses them. New issues appear above the tiles. A recurring issue can return after 90 successful checks without it. Linux keeps these choices in memory until quit. macOS saves them on that Mac.
- **Start coding** opens a local project in Claude Code or Codex. See [First launch](#first-launch).
- The **closed island** shows a pixel crab and color-cycling provider counts for work in flight. The crab walks and hops during Claude activity. The label hides zero counts. When the daemon is unreachable, `offline` replaces the counts and the crab dims.

Use `llmux login --openrouter` or the dashboard’s **n** provider picker for OpenRouter. Islands shows that provider as unknown.

**Sign in to Google (Gemini)** starts the daemon’s Google login. Google states that using Antigravity through third-party tools or proxies violates its terms and has suspended accounts for it. Read [Gemini accounts](configuration.md#gemini-accounts) first.

Recent-activity rows use a dark gray background for requests received through the OpenAI Responses endpoint, including when served by a Claude model. Anthropic endpoint requests retain their existing background, regardless of backend. This distinction is shared by macOS and Linux; historical records without endpoint metadata retain the original background.

## Lend a subscription to a key (pools)

With a [pool-aware daemon](operational-reference.md#subscription-pools), right-click a tile or use **⋯** on Linux. On Linux v0.2.28, first select **Advanced**.

In Linux preview, pointing at an action or moving to it with the arrow keys highlights it in blue. **Remove…** uses red and asks for confirmation.

- **Pool → Global** makes the subscription available to every key.
- **Pool → a key** gives that key exclusive access before it uses global subscriptions.
- **Until next reset → a key** ends the loan one hour before reset. With less time left, the daemon refuses the loan and the app shows the reason.

The current choice is checked. Set named pools with `llmux pool assign` or HTTP. They appear disabled in this menu. Revoked keys are omitted and suspended keys remain listed. The tile shows the pool or key name and the local loan end time, including the date when more than a day away. Linux account details mark a subscription **Current** when its pool uses it. A daemon without pool support shows every tile as global and rejects assignment.

## Native presentation boundaries

macOS uses SwiftUI and AppKit. Linux preview uses Qt Quick and Kirigami with the same workspace layout. Both consume the shared Rust account state, actions and privacy rules.

On Linux preview, open **☰** and select **Usage** or **Statistics**. **×** returns to the previous page. The workspace and Statistics use up to 600 logical pixels of content width. The menu uses up to 480. Scroll inside a panel to reach longer lists.

| Linux shortcut | Action |
| --- | --- |
| `Ctrl+1` | Usage |
| `Ctrl+2` | Statistics |
| `Ctrl+,` | Toggle the menu |
| `Esc` | Leave an editor or dismiss a popup first, then close the panel |

**Statistics** opens on **Overview**. Expand activity or verification rows for details. **Models**, **Clients** and **Health** group the data by model, client and account. Select the count beside Statistics to see additional metrics. **Advanced** in the menu contains desktop diagnostics, notification testing and operation results. Opening details changes only the view. Connection failures stay visible when collapsed.

See the [Linux guide](../llmux-islands-linux/README.md#desktop-behavior) for tray behavior and reduced motion.

## Requirements

- macOS 14 or later on Apple silicon (the v0.2.28 app is arm64 only), or Linux (x86_64 or arm64) with glibc 2.39+, Qt 6.8+, Kirigami 6 and LayerShellQt 6.
  On Linux, install the [runtime packages for your distribution](../llmux-islands-linux/README.md#install-with-homebrew) first.
- llmux CLI from the same release as the app (the cask installs it).
- For Start coding, install Claude Code or Codex and a [supported terminal](#first-launch).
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
  `llmux-islands-linux`. Choose **Connect account** in preview or **Add account** on stable v0.2.28.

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

## When the island opens and closes

Where the closed label is visible, click it or hover for 0.3 seconds. A hover-opened panel closes 0.5 seconds after you leave. Moving back cancels the close. Clicking inside pins the panel. Click the top center or press Esc to close it. Clicking outside also closes a focused panel when it loses focus. Open dialogs, the project picker and active editors take priority.

On Linux preview, the overlay stays visible when closed on Plasma Wayland. On desktops with a tray and no layer shell, reopen the panel from the tray. On a Mac with a camera notch the mascot and provider counts split around the camera. The short startup animation runs once at launch, including when you subsequently change displays.

## First launch

1. Choose **Connect your first account** and select a provider. Follow the browser or device-code instructions. On Linux stable v0.2.28, use **Add account**.
2. On macOS or Linux preview, choose **Claude Code** or **Codex** under **Start coding**. Select **Choose project folder**. On macOS the picker appears above the island. On Plasma Wayland the island folds while the picker is active and returns when you choose or cancel. Choosing a folder starts no coding session.
3. Select **Open in Terminal** to request `llmux run` or `llmux run --codex` in that folder. **Copy command** puts the quoted command on the clipboard instead. Check the terminal for the client’s result.

Linux preview detects Konsole, GNOME Terminal, kitty, Alacritty, WezTerm, foot, Xfce Terminal and xterm. macOS uses Terminal. If no supported terminal is available or macOS denies Automation, use **Copy command**. A missing client has a separate **Copy install command** action.

Project launch requires a local connection. For a remote daemon, use your configured CLI directly. The Linux launcher remembers the client and folder across page changes for the current session only. It does not save the path to app settings.

## Add Claude from the WebUI on macOS

**Preview only.** Stable v0.2.28 does not include this WebUI handoff. Use the
matching preview WebUI and Islands app; see [Install](#install).

The WebUI can use the existing Islands app to receive Claude's browser sign-in.
Keep Islands updated on the Mac where the browser is running. In the WebUI's
Accounts screen, choose **Add subscription → Claude** and allow the browser to
open Islands. If the WebUI address differs from your saved Islands connection,
Islands shows that destination for confirmation before sign-in begins.

The browser's existing sign-in window then shows Claude. Approve there; the
window closes and the original Accounts screen registers and displays the
verified subscription automatically. There is no code to copy or second save.
The Accounts screen reports the final result; the native callback acknowledgment
only means the browser return was received.

This connection uses a short-lived capability for one attempt. It does not use
your saved Islands API key, change your connection settings, or grant the WebUI
local administration. Cancelling in the WebUI, starting a new native attempt, or
quitting Islands releases the callback listener. If the browser blocks opening
Islands, use the WebUI's retry action before approving Claude.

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

Turn on **Email anonymous** in ☰ before screen sharing. The live Usage view masks identities and keeps the actual readings. Linux preview pixelates the already masked names. For synthetic data, use fixture captures.

## Privacy-safe screen captures

On Linux use [fixture snapshots](../llmux-islands-linux/README.md#verification). On macOS run the built executable directly.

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

On macOS, launch the app in demo mode.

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

The local control handoff requires a local CLI configuration. It shipped on macOS in v0.2.25 and on Linux in the first Homebrew build. The key stays out of view state, preferences, logs and the clipboard.

### Manage subscriptions from another Mac

1. Update the daemon, WebUI and macOS app together. Ask a WebUI administrator to
   [grant Account Manager to your issued key](web-dashboard.md#delegate-one-api-key).
2. In the Islands menu expand **llmux connection**. Enter the WebUI hostname,
   the HTTPS port (usually 443) and that key. Choose **Apply & reconnect**.
   HTTPS is mandatory outside loopback and redirects are refused. Changing
   the host or port requires a replacement key. Returning to local discards it.
3. The **Subscriptions** panel lists the connected server's subscriptions.
   Use **Connect account** for Claude, ChatGPT, Gemini or Grok. Complete
   sign-in in the browser on this Mac. Islands reserves the loopback return
   on both IPv4 and IPv6 before opening the provider page. Grok uses a device approval link and code.
   The remote server stores the subscription. Only connect accounts you
   are authorized to place on that server.
4. Use the existing tile menu to pause, resume, remove or assign a subscription
   to a user's pool. Removal requires confirmation. An account replaced
   during confirmation is left intact. If a change fails, read the notice above
   the accounts. Choose **Refresh** to check the latest state without resubmitting. Administrators can adjust a
   user's complete pool order in WebUI.

An ordinary inference key cannot open the panel. A delegated key cannot
inspect request details, change global settings, add raw API credentials
or manage other keys. A new dashboard read reflects revocation, and each
operation checks access on the server. Browser handoffs expire after five
minutes. A different key, a replacement secret or a new grant cannot finish
the old login.

The direct daemon also supports HTTPS via a separate reverse proxy.
A full admin key on that endpoint retains full controls. The local CLI
handoff still supplies admin access without pasting a key. The remote
browser callback described here is available in the macOS app.

## Troubleshooting

### The island cannot connect

- macOS v0.2.24 predates authenticated local control. Run `llmux update` to upgrade the app and CLI together.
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
