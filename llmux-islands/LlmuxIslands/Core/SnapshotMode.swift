//
//  SnapshotMode.swift
//  LlmuxIslands
//
//  Offscreen snapshot mode for visual verification on hosts without Screen
//  Recording permission and without disturbing a running production island.
//  When `LLMUX_ISLANDS_SNAPSHOT_DIR=<abs dir>` is set at launch the app
//  creates NO window and never touches the llmux daemon — it renders the
//  requested PNGs (2x), prints the written paths to stdout, and exits 0.
//  When the variable is absent this is a strict no-op and the app launches
//  normally.
//
//  Dispatch rule (one gate, two artifact families):
//  - `LLMUX_ISLANDS_SNAPSHOT_KIND=label|menu|usage|stats|onboarding` selects explicitly.
//  - When KIND is unset: the **label** family renders if a label-ish env is
//    present (`LLMUX_ISLANDS_DEMO_INFLIGHT` or `LLMUX_ISLANDS_SNAPSHOT_T`);
//    otherwise the **menu + usage + stats** family renders.
//
//  Label family — the closed-island pill (NotchClosedLabelContent) at 4 fixed
//  animation phases. Session counts come from `LLMUX_ISLANDS_DEMO_INFLIGHT`
//  (DemoMode); relaunch once per counts-state. Output:
//  `label-c{claude}x{codex}-p{0..3}.png` where p0..p3 = phase 0 / 0.25 / 0.5 /
//  0.75 of the rainbow hue loop (issue #68 removed the mascot jump — the
//  phases now vary only the counter hues). Wall-clock mode: setting
//  `LLMUX_ISLANDS_SNAPSHOT_T=<seconds>` renders ONE frame at that absolute
//  time instead of the 4 normalized phases (`rainbowHue(time:)`). Output:
//  `t{t*100 as %03d}-c{claude}.png` (e.g. t=0.3, claude=3 → `t030-c3.png`).
//
//  Menu + usage + stats family — the ☰ menu (`menu.png`), the DEFAULT Usage
//  panel (the restored v0.2.14 tile grid, issue #68 v2) with fixture accounts
//  carrying demo fake emails (`usage-anon-on.png` / `usage-anon-off.png`,
//  named after the effective email-anonymous state), and the Statistics panel
//  (`stats.png` full panel + `stats-{overview,models,clients,health}.png`
//  per section). Force the anon state per-process WITHOUT touching the shared
//  defaults domain by launching with `-emailAnonymousEnabled YES` / `NO`
//  (volatile argument domain); run the binary twice to get both usage states.
//

import AppKit
import SwiftUI

enum SnapshotMode {
    /// Output directory from the environment; snapshot mode is active iff set.
    static let directory: String? = {
        guard let dir = ProcessInfo.processInfo.environment["LLMUX_ISLANDS_SNAPSHOT_DIR"],
              !dir.isEmpty
        else { return nil }
        return dir
    }()

    /// Read from nonisolated view code (EmailPixelized precomputes its mosaic
    /// synchronously in snapshot mode) — keep this enum nonisolated and put
    /// `@MainActor` on the render functions instead.
    static var isActive: Bool { directory != nil }

    /// PNG scale factor (2x, Retina-like).
    static let scale: CGFloat = 2

    /// Jump-cycle phases rendered per counts-state, in filename order p0..p3.
    static let phases: [Double] = [0, 0.25, 0.5, 0.75]

    /// Artifact families selectable via `LLMUX_ISLANDS_SNAPSHOT_KIND`.
    enum Kind: String {
        case label
        case menu
        case usage
        case stats
        case onboarding
    }

    enum SnapshotError: Error, CustomStringConvertible {
        case renderFailed(String)
        case pngEncodeFailed(String)
        case invalidWallClock(String)
        case invalidKind(String)
        case missingFixture(String)

        var description: String {
            switch self {
            case .renderFailed(let file):
                return "renderer produced no image for \(file)"
            case .pngEncodeFailed(let file):
                return "PNG encoding failed for \(file)"
            case .invalidWallClock(let raw):
                return "LLMUX_ISLANDS_SNAPSHOT_T must be a non-negative number of seconds, got \"\(raw)\""
            case .invalidKind(let raw):
                return "LLMUX_ISLANDS_SNAPSHOT_KIND must be label|menu|usage|stats|onboarding, got \"\(raw)\""
            case .missingFixture(let file):
                return "snapshot fixture is missing from the app bundle: \(file)"
            }
        }
    }

    /// Called first thing in `applicationDidFinishLaunching`, before any
    /// window or daemon work. Returns immediately (no side effects) when
    /// `LLMUX_ISLANDS_SNAPSHOT_DIR` is unset; otherwise writes the PNGs and
    /// terminates the process (exit 0 on success, 1 on failure).
    @MainActor
    static func runIfRequested() {
        guard let dir = directory else { return }

        do {
            let paths = try renderAll(into: URL(fileURLWithPath: dir, isDirectory: true))
            for path in paths {
                print(path)
            }
            exit(0)
        } catch {
            FileHandle.standardError.write(Data("snapshot mode failed: \(error)\n".utf8))
            exit(1)
        }
    }

    /// Render the artifacts selected by the dispatch rule (file header) and
    /// return the absolute paths written.
    @MainActor
    static func renderAll(into dir: URL) throws -> [String] {
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)

        let kinds = try requestedKinds()
        if kinds.contains(where: { $0 != .label }) {
            normalizeEmailAnonymousLaunchArgument()
        }

        var written: [String] = []
        for kind in kinds {
            switch kind {
            case .label: written += try renderLabelFrames(into: dir)
            case .menu: written += try renderMenu(into: dir)
            case .usage: written += try renderUsage(into: dir)
            case .stats: written += try renderStats(into: dir)
            case .onboarding: written += try renderOnboarding(into: dir)
            }
        }
        return written
    }

    /// The dispatch rule: explicit KIND wins; otherwise label-ish envs select
    /// the label family, and the menu + usage + stats family is the default.
    static func requestedKinds(
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) throws -> [Kind] {
        if let raw = environment["LLMUX_ISLANDS_SNAPSHOT_KIND"], !raw.isEmpty {
            guard let kind = Kind(rawValue: raw.lowercased()) else {
                throw SnapshotError.invalidKind(raw)
            }
            return [kind]
        }
        let labelish = ["LLMUX_ISLANDS_DEMO_INFLIGHT", "LLMUX_ISLANDS_SNAPSHOT_T"]
        if labelish.contains(where: { environment[$0]?.isEmpty == false }) {
            return [.label]
        }
        return [.menu, .usage, .stats]
    }

    // MARK: - Label family (closed-island pill)

    /// Render the requested label frames for the current (env-forced) counts:
    /// one wall-clock frame when `LLMUX_ISLANDS_SNAPSHOT_T` is set, else the
    /// 4 fixed phases.
    @MainActor
    private static func renderLabelFrames(into dir: URL) throws -> [String] {
        let claude = DemoMode.forcedInFlight?.claude ?? 0
        let codex = DemoMode.forcedInFlight?.codex ?? 0
        let grok = DemoMode.forcedInFlight?.grok ?? 0
        let gemini = DemoMode.forcedInFlight?.gemini ?? 0

        if let raw = ProcessInfo.processInfo.environment["LLMUX_ISLANDS_SNAPSHOT_T"], !raw.isEmpty {
            guard let t = TimeInterval(raw), t >= 0, t.isFinite else {
                throw SnapshotError.invalidWallClock(raw)
            }
            let name = String(format: "t%03d-c%d.png", Int((t * 100).rounded()), claude)
            let url = dir.appendingPathComponent(name)
            let view = ClosedIslandSnapshotView(
                claudeCount: claude, codexCount: codex, grokCount: grok, geminiCount: gemini, clock: .wallClock(t)
            )
            try renderLabel(view, to: url)
            return [url.path]
        }

        var written: [String] = []
        for (index, phase) in phases.enumerated() {
            let url = dir.appendingPathComponent("label-c\(claude)x\(codex)-p\(index).png")
            let view = ClosedIslandSnapshotView(
                claudeCount: claude, codexCount: codex, grokCount: grok, geminiCount: gemini, clock: .phase(phase)
            )
            try renderLabel(view, to: url)
            written.append(url.path)
        }

        return written
    }

    @MainActor
    private static func renderLabel(_ view: ClosedIslandSnapshotView, to url: URL) throws {
        let renderer = ImageRenderer(content: view)
        renderer.scale = scale
        guard let cgImage = renderer.cgImage else {
            throw SnapshotError.renderFailed(url.lastPathComponent)
        }
        try writePNG(NSBitmapImageRep(cgImage: cgImage), to: url)
    }

    // MARK: - Menu + usage family (opened panels)

    /// The ☰ menu as composed in the app (includes the "Email anonymous" row).
    @MainActor
    private static func renderMenu(into dir: URL) throws -> [String] {
        let viewModel = makeViewModel()
        viewModel.contentType = .menu
        let url = dir.appendingPathComponent("menu.png")
        // The live panel is intentionally scrollable at `openedSize`. Evidence
        // needs the complete surface, including Accessibility/About/GitHub/Quit,
        // so give the same ScrollView enough height to lay out every row.
        let fullMenuSize = CGSize(width: viewModel.openedSize.width, height: 820)
        try writeHosted(view: NotchMenuView(viewModel: viewModel), size: fullMenuSize, to: url)
        return [url.path]
    }

    /// The DEFAULT Usage panel — the restored v0.2.14 account tile grid
    /// (issue #68 v2: no tabs, no analytics), named after the effective
    /// email-anonymous state.
    @MainActor
    private static func renderUsage(into dir: URL) throws -> [String] {
        // Deterministic fixture accounts with demo fake emails — no daemon
        // dependency, and the production daemon is never queried. Dashboard
        // stays nil: the default panel never renders analytics anymore.
        let model = IslandUsageModel.shared
        model.tiles = fixtureTiles()
        model.connection = .online
        model.dashboard = nil

        // NEEDS ATTENTION fixture rows. The live triage (the owner's saved
        // `_` / `x` choices) is never read or written here.
        let attention = [
            GlanceAttention(account: DemoMode.fakeEmail(index: 3), reason: "7d 4% left",
                            detail: "resets in 3d 5h", kind: "low:7d"),
            GlanceAttention(account: DemoMode.fakeEmail(index: 4), reason: "7d limit exhausted",
                            detail: "resets in 1d 2h", kind: "limit:7d"),
        ]
        model.attention = attention
        model.replaceAttentionTriageForSnapshot(AttentionTriage())

        let viewModel = makeViewModel()
        viewModel.contentType = .usage
        let anonOn = AppSettings.emailAnonymousEnabled
        let url = dir.appendingPathComponent(anonOn ? "usage-anon-on.png" : "usage-anon-off.png")
        try writeHosted(view: IslandUsageView(model: model, viewModel: viewModel), size: viewModel.openedSize, to: url)

        // After `_`: the two rows sit under the tiles; a row that appears
        // later is the only one on top.
        var minimized = AttentionTriage()
        minimized.minimize(attention)
        model.replaceAttentionTriageForSnapshot(minimized)
        model.attention = [
            GlanceAttention(account: DemoMode.fakeEmail(index: 5), reason: "authentication required — re-login",
                            detail: nil, kind: "auth"),
        ] + attention
        let minimizedURL = dir.appendingPathComponent("usage-attention-minimized.png")
        let tall = CGSize(width: viewModel.openedSize.width, height: viewModel.openedSize.height + 260)
        try writeHosted(view: IslandUsageView(model: model, viewModel: viewModel), size: tall, to: minimizedURL)
        model.attention = []

        // Pools (`.prd/28`): lent fixture tiles name their key or pool, and a
        // refused assignment's daemon reason sits under the tiles — as Rust
        // returns it with anonymity on (the account id replaced by its handle).
        model.editNotice = "Pool change not confirmed · The weekly reset of \"account-1\" is less than an hour away, "
            + "so a loan until reset would end at once"
        let poolURL = dir.appendingPathComponent("usage-pool.png")
        try writeHosted(view: IslandUsageView(model: model, viewModel: viewModel), size: tall, to: poolURL)
        model.editNotice = nil
        return [url.path, minimizedURL.path, poolURL.path]
    }

    /// Production views, deterministic state, no live settings or executors.
    @MainActor
    private static func renderOnboarding(into dir: URL) throws -> [String] {
        let model = IslandUsageModel.shared
        model.dashboard = nil
        let states: [(String, IslandUsageModel.Connection, Bool, Bool)] = [
            ("setup-connecting", .connecting, false, false),
            ("setup-empty", .online, false, false),
            ("setup-connect-account", .online, true, false),
            ("setup-offline", .offline("Update llmux, then retry the local connection."), false, false),
            ("setup-ready", .online, false, true),
            ("setup-project", .online, false, true),
        ]
        var written: [String] = []
        for (name, connection, adding, ready) in states {
            model.tiles = ready ? fixtureTiles() : []
            model.connection = connection
            let viewModel = makeViewModel()
            viewModel.contentType = .usage
            let url = dir.appendingPathComponent(name + ".png")
            let project = name == "setup-project" ? URL(fileURLWithPath: "/Demo/Projects/my-first-app") : nil
            try writeHosted(view: IslandUsageView(model: model, viewModel: viewModel,
                snapshotAdding: adding, snapshotProject: project),
                size: viewModel.openedSize, to: url)
            written.append(url.path)
        }
        return written
    }

    /// The Statistics panel (issue #68 v2): the full panel as opened from the
    /// ☰ menu (`stats.png`, Overview selected) plus each section rendered
    /// standalone (`stats-{overview,models,clients,health}.png`).
    @MainActor
    private static func renderStats(into dir: URL) throws -> [String] {
        // Deterministic dashboard document (issue #62 S4): fallback
        // data-quality labels (no `data_quality` key), an auth_failed account
        // (banner + health dot), same-named models in both groups ((group,
        // model) keying), and zero/absent cache + client cost fields
        // (omitted, never `—`).
        let model = IslandUsageModel.shared
        let fixture = try fixtureDashboard()
        try installCanonicalStatsFixture(fixture, into: model)
        guard let dashboard = model.dashboard else {
            throw SharedUiCoreError.invalidOutput
        }

        let viewModel = makeViewModel()
        viewModel.contentType = .stats
        let url = dir.appendingPathComponent("stats.png")
        try writeHosted(
            view: IslandStatsView(model: model, viewModel: viewModel, snapshotNow: fixture.now),
            size: viewModel.openedSize,
            to: url
        )
        var written = [url.path]

        // Each section rendered directly at its content height so every block
        // (cards, accounts, models, heat, activity, health) is fully visible.
        let sections: [(StatsSection, String, CGFloat)] = [
            (.overview, "stats-overview.png", 760),
            (.models, "stats-models.png", 420),
            (.clients, "stats-clients.png", 420),
            (.health, "stats-health.png", 420),
        ]
        for (section, name, height) in sections {
            let sectionURL = dir.appendingPathComponent(name)
            let view = StatsSectionContent(
                section: section,
                dashboard: dashboard,
                tiles: model.tiles,
                now: fixture.now,
                activityReceipts: model.activityReceipts,
                verificationReceipts: model.verificationReceipts
            )
            try writeHosted(
                view: view
                    .padding(12)
                    .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading),
                size: CGSize(width: 560, height: height),
                to: sectionURL
            )
            written.append(sectionURL.path)
        }

        // A readable zoom uses the exact production receipt components. The
        // full Statistics screenshot above establishes surrounding context;
        // this artifact makes request metadata and the post-write readback
        // outcome legible in a PR at normal browser zoom.
        let receiptsURL = dir.appendingPathComponent("receipts-detail.png")
        let receipts = VStack(alignment: .leading, spacing: 10) {
            StatsSectionLabel("recent activity")
            UsageCanonicalActivityReceiptList(receipts: model.activityReceipts, now: fixture.now)
            StatsSectionLabel("verification receipts")
            UsageVerificationReceiptList(receipts: model.verificationReceipts, now: fixture.now)
        }
        .padding(12)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        try writeHosted(
            view: receipts,
            size: CGSize(width: 560, height: 360),
            to: receiptsURL
        )
        written.append(receiptsURL.path)
        return written
    }

    private struct StatsFixture {
        let now: Date
        let nowMs: UInt64
        let dashboardJSON: Data
    }

    /// Hydrate and mutate the real shared reducer so both receipt families in
    /// the screenshot come from the same bridge path as the live app.
    @MainActor
    private static func installCanonicalStatsFixture(
        _ fixture: StatsFixture,
        into model: IslandUsageModel
    ) throws {
        let runtime = try SharedUiCoreRuntime(configuration: .init(
            endpointDisplay: "http://127.0.0.1:3456",
            remote: false,
            authenticated: true,
            apiKeyConfigured: false,
            selectedScreenID: "snapshot-display",
            soundID: "default",
            showFableWeekly: true,
            presentation: "regular"
        ))
        let refresh = try runtime.dispatch([
            "type": "refresh_requested",
            "source": "startup",
        ])
        guard let initialRequestID = refresh.effects.compactMap(\.dashboardRequestID).first else {
            throw SharedUiCoreError.invalidOutput
        }
        _ = try runtime.applyDashboard(
            requestID: initialRequestID,
            dashboardJSON: fixture.dashboardJSON,
            receivedAtMs: fixture.nowMs
        )

        let operationID = "snapshot-settings-readback"
        _ = try runtime.dispatch([
            "type": "operation_started",
            "id": operationID,
            "request": [
                "kind": "persist_show_fable",
                "enabled": true,
            ],
            "target_display": "Fable weekly quota",
            "started_at_ms": fixture.nowMs + 100,
        ])
        let finished = try runtime.dispatch([
            "type": "operation_finished",
            "id": operationID,
            "outcome": "succeeded",
            "message": "Preference saved and verified by daemon readback",
            "finished_at_ms": fixture.nowMs + 150,
        ])
        guard let readbackRequestID = finished.effects.compactMap(\.dashboardRequestID).first else {
            throw SharedUiCoreError.invalidOutput
        }
        let readback = try runtime.applyDashboard(
            requestID: readbackRequestID,
            dashboardJSON: fixture.dashboardJSON,
            receivedAtMs: fixture.nowMs + 200
        )
        model.installSnapshotFixtureState(readback.state)
    }

    /// Validated shared dashboard contract fixture with one fixed display
    /// clock so "ago" columns and PNG pixels are stable across captures.
    private static func fixtureDashboard() throws -> StatsFixture {
        // This is the same validated document used by the Rust core/bridge
        // contract tests. Keeping it as a bundle resource prevents a visually
        // convenient but schema-invalid Swift-only fixture from drifting.
        let resource = "snapshot-dashboard"
        guard let url = Bundle.main.url(forResource: resource, withExtension: "json") else {
            throw SnapshotError.missingFixture("\(resource).json")
        }
        // Keep the bundled resource byte-identical to the validated shared
        // fixture. The mixed-origin capture is an explicit, in-memory scenario;
        // it still passes through the real Rust dashboard decoder and reducer.
        let source = try Data(contentsOf: url)
        guard var document = try JSONSerialization.jsonObject(with: source) as? [String: Any],
              var activity = document["activity"] as? [String: Any],
              var completed = activity["completed"] as? [[String: Any]],
              var anthropic = completed.first,
              anthropic["kind"] as? String == "request"
        else { throw SharedUiCoreError.invalidOutput }
        anthropic["endpoint"] = "anthropic"
        anthropic["path"] = "/v1/messages"
        completed[0] = anthropic
        var openAIClaude = anthropic
        openAIClaude["endpoint"] = "open_ai"
        openAIClaude["path"] = "/v1/responses"
        openAIClaude["at_ms"] = 1_700_000_001_500 as UInt64
        var openAICodex = openAIClaude
        openAICodex["group"] = "codex"
        openAICodex["model"] = "gpt-6.1-sol"
        openAICodex["at_ms"] = 1_700_000_001_750 as UInt64
        completed.insert(contentsOf: [openAIClaude, openAICodex], at: 1)
        activity["completed"] = completed
        document["activity"] = activity
        let nowMs: UInt64 = 1_700_000_010_000
        let now = Date(timeIntervalSince1970: TimeInterval(nowMs) / 1000)
        return StatsFixture(
            now: now,
            nowMs: nowMs,
            dashboardJSON: try JSONSerialization.data(withJSONObject: document)
        )
    }

    /// Plausible 16" laptop geometry so `openedSize` matches the app.
    @MainActor
    private static func makeViewModel() -> NotchViewModel {
        NotchViewModel(
            deviceNotchRect: CGRect(x: 764, y: 1085, width: 200, height: 32),
            screenRect: CGRect(x: 0, y: 0, width: 1728, height: 1117),
            windowHeight: 800,
            hasPhysicalNotch: true
        )
    }

    /// `-emailAnonymousEnabled YES/NO` lands in the volatile argument domain
    /// as a String; `bool(forKey:)` coerces it (so AppSettings reads it fine)
    /// but SwiftUI's @AppStorage does a strict Bool cast and would silently
    /// fall back to its default. Re-write the coerced value into the same
    /// volatile domain as a typed Bool so the views see it too. Volatile =
    /// per-process; the user's persisted defaults are never touched.
    private static func normalizeEmailAnonymousLaunchArgument() {
        let value = AppSettings.emailAnonymousEnabled
        var argumentDomain = UserDefaults.standard.volatileDomain(forName: UserDefaults.argumentDomain)
        argumentDomain[AppSettings.emailAnonymousEnabledKey] = value
        UserDefaults.standard.setVolatileDomain(argumentDomain, forName: UserDefaults.argumentDomain)
    }

    /// Render `view` at `size` (island content on the island's black backdrop)
    /// into a PNG at `url`.
    ///
    /// Uses an offscreen `NSHostingView` + `cacheDisplay`, not `ImageRenderer`:
    /// `ImageRenderer` cannot rasterize AppKit-backed children, so everything
    /// inside a `ScrollView` (the whole ☰ menu, the usage tile grid) comes out
    /// blank (verified 2026-07-02). The hosting view draws the real hierarchy
    /// straight into a bitmap — no window is created.
    @MainActor
    private static func writeHosted(view: some View, size: CGSize, to url: URL) throws {
        let host = NSHostingView(rootView:
            view
                .frame(width: size.width, height: size.height)
                .background(Color.black)
                .environment(\.colorScheme, .dark)
        )
        host.frame = CGRect(origin: .zero, size: size)
        host.layoutSubtreeIfNeeded()

        guard let rep = NSBitmapImageRep(
            bitmapDataPlanes: nil,
            pixelsWide: Int(size.width * scale),
            pixelsHigh: Int(size.height * scale),
            bitsPerSample: 8,
            samplesPerPixel: 4,
            hasAlpha: true,
            isPlanar: false,
            colorSpaceName: .calibratedRGB,
            bytesPerRow: 0,
            bitsPerPixel: 0
        ) else {
            throw SnapshotError.renderFailed(url.lastPathComponent)
        }
        rep.size = size
        host.cacheDisplay(in: host.bounds, to: rep)
        try writePNG(rep, to: url)
    }

    /// Single PNG encoder for both families.
    private static func writePNG(_ rep: NSBitmapImageRep, to url: URL) throws {
        guard let data = rep.representation(using: .png, properties: [:]) else {
            throw SnapshotError.pngEncodeFailed(url.lastPathComponent)
        }
        try data.write(to: url)
    }

    /// Four representative accounts using the demo fake emails
    /// (`DemoMode.fakeEmail`), mirroring what `LLMUX_ISLANDS_DEMO=1` shows.
    private static func fixtureTiles() -> [UsageAccountTile] {
        let now = Date()

        func info(name: String, sevenDay: Double, fable: Double?, fableLimiting: Bool) -> CLIUsageInfo {
            CLIUsageInfo(
                name: name,
                available: true,
                error: false,
                sevenDayPercent: sevenDay,
                sevenDayReset: now.addingTimeInterval(3 * 24 * 3600 + 5 * 3600),
                model: nil,
                plan: nil,
                buckets: nil,
                fableWeeklyPercent: fable,
                fableWeeklyReset: fable.map { _ in now.addingTimeInterval(2 * 24 * 3600 + 3 * 3600) },
                fableWeeklyConstraining: fable.map { _ in fableLimiting }
            )
        }

        func tile(
            index: Int, provider: UsageProvider, tier: String?, sevenDay: Double,
            fable: Double? = nil, fableLimiting: Bool = false
        ) -> UsageAccountTile {
            let email = DemoMode.fakeEmail(index: index)
            return UsageAccountTile(
                id: email,
                provider: provider,
                accountId: email,
                label: email,
                email: email,
                tier: tier,
                claudeIsTeam: nil,
                tokenRefresh: TokenRefreshInfo(
                    expiresAt: now.addingTimeInterval(5 * 3600),
                    lifetimeSeconds: 8 * 3600
                ),
                info: info(name: email, sevenDay: sevenDay, fable: fable, fableLimiting: fableLimiting),
                errorMessage: nil,
                issue: nil
            )
        }

        // Pools (`.prd/28`): one subscription lent to the key "Z" until ten
        // hours from now, one in a named pool; the rest are global (no line).
        var lent = tile(index: 1, provider: .claude, tier: "max5", sevenDay: 42, fable: 10)
        lent.pool = "key:k-0000000z"
        lent.poolLabel = "Z"
        lent.poolUntil = now.addingTimeInterval(10 * 3600)
        var pooled = tile(index: 2, provider: .codex, tier: nil, sevenDay: 27)
        pooled.pool = "lent"
        pooled.poolLabel = "lent"

        return [
            // Fable folded into the 7d row: less Fable left than 7d …
            tile(index: 0, provider: .claude, tier: "max20", sevenDay: 40, fable: 60),
            // … more Fable left than 7d (the bar behind runs past the fill) …
            lent,
            pooled,
            // … and a limiting Fable (red bar behind and number). 7d ≥ 90% also
            // exercises the compact rows' warning color (#68).
            tile(index: 3, provider: .claude, tier: "pro", sevenDay: 96, fable: 99, fableLimiting: true),
        ]
    }
}

/// The closed island as snapshot mode renders it: `NotchClosedLabelContent`
/// composed with the same chrome the closed `NotchView` applies (min width,
/// row height, 14pt horizontal padding, black fill, NotchShape 6/14 clip).
/// This replicates NotchView's closed-state modifiers instead of instantiating
/// NotchView itself, which requires a live NotchViewModel/window — see the
/// fidelity notes in the PR.
struct ClosedIslandSnapshotView: View {
    /// How the animation instant is specified.
    enum Clock {
        /// Fixed 0..<1 position within the rainbow hue loop.
        case phase(Double)
        /// Absolute wall-clock seconds (`rainbowHue(time:)`).
        case wallClock(TimeInterval)
    }

    let claudeCount: Int
    let codexCount: Int
    let grokCount: Int
    let geminiCount: Int
    let clock: Clock

    /// Non-notch fallback island size (Ext+NSScreen.notchSize fallback).
    private static let closedNotchSize = CGSize(width: 224, height: 38)

    private static let physicalNotchWidth: CGFloat? = ProcessInfo.processInfo
        .environment["LLMUX_ISLANDS_SNAPSHOT_NOTCH"].flatMap(Double.init).map { CGFloat($0) }

    /// `LLMUX_ISLANDS_SNAPSHOT_SIGNAL=auth:3|limit:2|offline|degraded|low:7d:8`
    /// renders the label with that exception chip.
    static let signal: GlanceSignal = {
        let raw = ProcessInfo.processInfo.environment["LLMUX_ISLANDS_SNAPSHOT_SIGNAL"] ?? ""
        let parts = raw.split(separator: ":").map(String.init)
        switch parts.first {
        case "offline": return .offline
        case "degraded": return .degraded
        case "auth": return .auth(count: Int(parts.dropFirst().first ?? "") ?? 1)
        case "limit": return .limit(count: Int(parts.dropFirst().first ?? "") ?? 1)
        case "low" where parts.count == 3: return .lowQuota(window: parts[1], remainingPct: Int(parts[2]) ?? 0, account: "")
        default: return .none
        }
    }()

    private func hue(seed: Double) -> Double {
        switch clock {
        case .phase(let phase):
            return NotchClosedLabelView.rainbowHue(phase: phase, seed: seed)
        case .wallClock(let t):
            return NotchClosedLabelView.rainbowHue(time: t, seed: seed)
        }
    }

    var body: some View {
        NotchClosedLabelContent(
            claudeCount: claudeCount,
            codexCount: codexCount,
            grokCount: grokCount,
            geminiCount: geminiCount,
            // Deterministic frames render the mascot grounded.
            jumpOffset: 0,
            claudeHue: hue(seed: NotchClosedLabelView.claudeHueSeed),
            codexHue: hue(seed: NotchClosedLabelView.codexHueSeed),
            grokHue: hue(seed: NotchClosedLabelView.grokHueSeed),
            geminiHue: hue(seed: NotchClosedLabelView.geminiHueSeed),
            signal: Self.signal,
            // `LLMUX_ISLANDS_SNAPSHOT_NOTCH=<points>` renders the split label
            // of a display with a physical notch of that width.
            notchGap: Self.physicalNotchWidth
        )
        .frame(minWidth: Self.closedNotchSize.width - 20)
        .frame(height: max(24, Self.closedNotchSize.height))
        .padding(.horizontal, 14)
        .background(.black)
        .clipShape(NotchShape(topCornerRadius: 6, bottomCornerRadius: 14))
        .environment(\.colorScheme, .dark)
    }
}
