import Foundation

enum UsageProvider: Hashable {
    case claude
    case codex
    case grok
    case gemini

    var displayName: String {
        switch self {
        case .claude: "Claude"
        case .codex: "Codex"
        case .grok: "Grok"
        case .gemini: "Gemini"
        }
    }
}

struct TokenRefreshInfo: Sendable {
    let expiresAt: Date
    let lifetimeSeconds: TimeInterval
}

/// Percentages use 0...100. Fable's reset-aware limit is independent of the account's.
struct TileUsage: CompactUsageInput {
    let sevenDayPercent: Double?
    let sevenDayReset: Date?
    let fableWeeklyPercent: Double?
    let fableWeeklyReset: Date?
    let fableWeeklyConstraining: Bool?
}

struct UsageAccountTile: Identifiable {
    // Only the snapshot fixture supplies tier badges. The daemon reports no plan.
    enum Tier: String {
        case pro = "Pro"
        case max5 = "Max5"
        case max20 = "Max20"
    }

    var id: String { accountId }
    let provider: UsageProvider
    let accountId: String
    let label: String
    let email: String?
    let tier: Tier?
    let tokenRefresh: TokenRefreshInfo?
    let usage: TileUsage?
    let errorMessage: String?
    /// Canonical shared-core state is retained for native behavior and future
    /// projections even though the preserved pre-renewal UI does not add new
    /// badges for these fields.
    var current: Bool = false
    /// Operator pause: rendered sepia + context-menu Resume.
    var paused: Bool = false
    var healthy: Bool = true
    var status: String = "active"
    var inFlight: Int = 0
    /// Subscription pool (`.prd/28`): `shared`, `key:<id>` or a named pool
    /// (nil from a daemon without pools), its label, and the loan's end.
    var pool: String? = nil
    var poolLabel: String? = nil
    var poolUntil: Date? = nil
    var revision: String? = nil
    var connection = UUID()
    var selection: AccountSelection {
        .init(handle: accountId, label: label, revision: revision, connection: connection)
    }
}
