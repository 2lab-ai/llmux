# llmux Islands for Linux

**Preview** brings the macOS workspace layout to Linux with a native Qt Quick panel.
Linux stable v0.2.28 keeps the earlier layout. Both use the same daemon API.
See [Islands](../docs/llmux-islands.md) for account setup and usage controls.
The shared [Rust core](../llmux-islands-core/) projects usage, privacy settings,
actions and receipts. Dark gray activity rows identify [OpenAI requests](../docs/codex-frontend/activity.md),
including those served by Claude.

## Install with Homebrew

The cask selects a prebuilt `llmux-islands-linux` for x86_64 or arm64.
You need glibc 2.39+, Qt 6.8+, Kirigami 6, LayerShellQt 6 and the Qt modules
below. Install these through your distribution first.

**Arch Linux and CachyOS**

```sh
sudo pacman -S --needed gtk3 kirigami layer-shell-qt libcanberra libnotify \
  qqc2-desktop-style qt6-base qt6-declarative qt6-svg qt6-wayland
```

**Debian 13**

```sh
sudo apt install liblayershellqtinterface6 layer-shell-qt qt6-wayland \
  qt6-qpa-plugins qt6-svg-plugins qml6-module-org-kde-kirigami \
  qml6-module-org-kde-desktop qml6-module-qt-labs-platform \
  qml6-module-qtqml-workerscript
```

Choose one channel. Naming both packages grants [Homebrew trust](https://docs.brew.sh/Tap-Trust#installing-from-a-tap)
to the matching CLI and cask.

**Stable**

```sh
brew install 2lab-ai/tap/llmux 2lab-ai/tap/llmux-islands
```

**Rolling preview**

```sh
brew install 2lab-ai/tap/llmux-preview 2lab-ai/tap/llmux-islands-preview
```

Open **llmux Islands (Homebrew)** or **llmux Islands (Homebrew Preview)** in
the application menu, or run `llmux-islands-linux`.
The cask links the matching CLI beside the app for local daemon startup and
authentication. Run `llmux update` to update both on the active channel.
[Switch channels](../docs/llmux-islands.md#install) with `llmux channel preview`
or `llmux channel stable`. Reopen Islands after an upgrade or switch.

## Desktop behavior

On Plasma Wayland, LayerShellQt anchors the island to the chosen screen’s top
edge with on-demand focus. X11 uses a frameless, always-on-top window centered
at the top. Other Wayland desktops control placement of a regular window.
Outside Plasma Wayland, use the tray to reopen a closed panel. If no tray is
available the window stays accessible. The tray also offers Refresh and Quit.
With a tray available, the startup panel closes after one second unless you interact.
Normal launch reads live daemon data. Only the explicit snapshot mode loads a fixture.

In **preview**, click the closed label or hover for 300 ms. Leaving a hover-opened
panel starts a 500 ms grace period. Move back to cancel or click inside to pin.
Click the top center or press Esc to close. While editing, the first Esc leaves
the field. The next opening starts on Usage. To reduce motion, disable desktop
animations in KDE or launch with `LLMUX_ISLANDS_REDUCE_MOTION=1 llmux-islands-linux`.

- **Usage** (`Ctrl+1`) shows account tiles and live reset times. Select the account
  count for details. Right-click a tile or use **⋯** to pause, assign a pool or
  remove an account. Removal requires confirmation.
- **Start coding** on Usage needs a local connection, Claude Code or Codex and
  a [supported terminal](../docs/llmux-islands.md#first-launch). Select a folder
  and choose **Open in Terminal** or **Copy command**. The launcher passes the
  directory and arguments separately. It keeps the folder in memory across page
  switches until quit. On Plasma Wayland the panel folds while you pick a folder.
- **Statistics** (`Ctrl+2`) opens Overview. Expand rows for activity and operation
  details, or choose Models, Clients or Health. Arrow keys move between focused tabs.
- **☰** (`Ctrl+,`) opens the menu. Choose a page, screen or notification sound.
  Toggle email masking, Fable weekly or token expiry. Expand **llmux connection**
  to edit the endpoint, **Events** to manage entries, or **Advanced** for
  diagnostics, version information and notification testing. **×** returns to the previous page.

Usage and Statistics allow 600 logical pixels of content width. The menu
allows 480. Statistics keeps its height between tabs. The menu expands for
connection, event and diagnostic details. Long lists scroll inside the panel.

Plasma’s StatusNotifierItem integration provides the [Qt tray](https://doc.qt.io/qt-6/qml-qt-labs-platform-systemtrayicon.html).
Its tooltip and menu show provider counts and connection health. Notifications
can reopen the island. Optional freedesktop sounds use `canberra-gtk-play`.
**Launch at Login** manages an XDG autostart entry and verifies the result.

## Connection and privacy

Local control uses the sibling CLI’s private, port-bound handoff. A remote
endpoint needs HTTPS and an admin key. Under **llmux connection**, choose
whether to keep, replace or clear the stored key. A cleared remote key leaves
the connection unauthenticated until you supply another. Only HTTP loopback
endpoints can start a local sibling daemon, after a probe of `/llmux/status`.

The app stores settings in `$XDG_CONFIG_HOME/llmux/islands.json` (default
`~/.config/llmux/islands.json`, mode `0600`, parent `0700`). Qt stores the
**Show token expiry** preference separately. QML clears newly entered keys
after dispatch and never receives a stored key. The desktop app needs no
Node.js or npm. See the [daemon prerequisites](../docs/codex-frontend/README.md)
for Claude through Codex.

## Build and run on Arch Linux

From the repository root, build the matching CLI next to the desktop binary.

```sh
sudo pacman -S --needed base-devel cargo clang gtk3 kirigami layer-shell-qt \
  libcanberra libnotify qqc2-desktop-style qt6-base qt6-declarative qt6-svg \
  qt6-tools qt6-wayland rust
cargo build --locked --target-dir llmux-islands-linux/target
QMAKE=/usr/bin/qmake6 cargo run --locked --manifest-path llmux-islands-linux/Cargo.toml \
  --target-dir llmux-islands-linux/target
```

[PKGBUILD](packaging/arch/PKGBUILD) installs the binary, desktop entry, icon,
AppStream metadata and license. Pacman-owned installs show an update command
for your package manager.

For a clean Arch build, use the repository root as the Docker context so
the build can read the daemon, bridge assets and sibling core.

```sh
docker build --platform linux/amd64 -f llmux-islands-linux/packaging/arch/Dockerfile \
  -t llmux-islands-linux-port .
```

## Verification

Check the installed app without contacting a daemon or opening a terminal.

```sh
app="$(brew --prefix)/bin/llmux-islands-linux"
QT_QPA_PLATFORM=offscreen QT_QUICK_BACKEND=software QSG_RHI_BACKEND=software \
  "$app" --smoke-test
"$app" --snapshot-dir /tmp/llmux-islands-snapshots
```

Smoke mode loads the native shell. Snapshot mode uses synthetic data and disables
motion. The 11 PNGs cover Usage, Statistics and Menu with and without details,
a receipt view and four closed labels. The expanded views follow their content
height. The 2× labels cover idle and busy states, with and without a simulated
notch. Compare `label-c0x0-p0.png`, `label-c3x2-p0.png` and their `label-notch-`
variants against the macOS `LLMUX_ISLANDS_SNAPSHOT_KIND=label` captures.
From source, pass the same arguments to `QMAKE=/usr/bin/qmake6 cargo run --locked --`
in this directory. Rendering and file errors return a nonzero exit status.

Run the Linux tests from this directory.

```sh
cargo fmt --all -- --check
cargo clippy --no-default-features --all-targets --locked -- -D warnings
cargo test --no-default-features --locked
```

[Debian packaging](../.github/workflows/package-islands-linux.yml) checks the
extracted application with Fusion and KDE styles on both CPUs. [Arch CI](../.github/workflows/linux-islands.yml)
also validates desktop and AppStream files, lints QML, runs `makepkg` as an
unprivileged user, installs and smoke-tests the package, then uploads
`llmux-islands-kde-snapshots` with checksums.

## See it from a Mac (preview container)

Use [the preview script](dev/kde-preview.sh) on a Docker host from the repository
root. The Wayland preview runs a virtual compositor without a daemon. Font
metrics and compositing can differ from a live Plasma desktop.
The container mounts this checkout at `/src` and keeps its build caches in
`llmux-kde-target` and `llmux-kde-cargo`. Moving the checkout recreates the container.

```sh
llmux-islands-linux/dev/kde-preview.sh snapshot
llmux-islands-linux/dev/kde-preview.sh wayland
llmux-islands-linux/dev/kde-preview.sh shell
```
