import Foundation

extension SharedAccountTile {
    /// A demo changes the visible name, never the handle, revision or connection used for actions.
    func usageTile(connection: UUID, demoIndex: Int?) -> UsageAccountTile {
        let seven = gauge(.sevenDay)
        let fable = gauge(.fableWeekly)
        let label = demoIndex.map { DemoMode.fakeEmail(index: $0) } ?? displayName
        let message = (blockedReason ?? status).trimmingCharacters(in: .whitespacesAndNewlines)
        return UsageAccountTile(
            provider: provider.usageProvider,
            accountId: id,
            label: label,
            email: label.contains("@") ? label : nil,
            tier: nil,
            tokenRefresh: tokenExpiry.map {
                TokenRefreshInfo(
                    expiresAt: Date(timeIntervalSince1970: Double($0.expiresAtMs) / 1_000),
                    lifetimeSeconds: 8 * 3_600
                )
            },
            usage: healthy ? TileUsage(
                sevenDayPercent: seven.map { $0.usedFraction * 100 },
                sevenDayReset: seven?.resetDate,
                fableWeeklyPercent: fable.map { $0.usedFraction * 100 },
                fableWeeklyReset: fable?.resetDate,
                fableWeeklyConstraining: fable?.constraining
            ) : nil,
            errorMessage: healthy || message.isEmpty ? nil : message,
            current: current,
            paused: paused,
            healthy: healthy,
            status: status,
            inFlight: Int(inFlight),
            pool: pool,
            poolLabel: poolLabel,
            poolUntil: poolUntilMs.map { Date(timeIntervalSince1970: Double($0) / 1_000) },
            revision: revision,
            connection: connection
        )
    }
}

private extension SharedProvider {
    var usageProvider: UsageProvider {
        switch self {
        case .codex: .codex
        case .grok: .grok
        case .gemini: .gemini
        case .claude, .api, .unknown: .claude
        }
    }
}

private extension SharedGauge {
    var resetDate: Date? { resetsAt.map { Date(timeIntervalSince1970: Double($0) / 1_000) } }
}
