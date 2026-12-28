import Foundation

// The open panel's "NEEDS ATTENTION" rows. The closed label shows none of them
// (owner 2026-11-27); it only says when the daemon does not answer.
//
// Foundation-only on purpose: the resolver is pure so the LlmuxIslandsTests
// logic target exercises every threshold/tie-break rule directly.

/// One open-panel "NEEDS ATTENTION" row: the account, why, and what happens
/// next.
struct GlanceAttention: Equatable, Identifiable {
    let account: String
    /// "authentication required — re-login", "7d limit exhausted", "7d 8% left".
    let reason: String
    /// "resets in 1h 42m" when the window carries a reset. nil otherwise.
    let detail: String?
    /// The condition, without the numbers that move between polls:
    /// "auth", "limit:7d", "low:7d", "degraded". With `identity` it names the
    /// row across polls, so a row the owner minimized or dismissed stays put
    /// while its percent or countdown changes (`AttentionTriage`).
    var kind: String = ""
    /// The account's id, unique even when the display name is masked
    /// (email anonymity can give two accounts the same `account` text).
    /// Empty = fall back to `account`.
    var identity: String = ""
    var id: String { account + "·" + reason }
    /// Stable across polls (see `kind`).
    var conditionKey: String { (identity.isEmpty ? account : identity) + "\u{1F}" + kind }
}

enum GlanceResolver {
    /// lowQuota entry threshold: remaining ≤ 10% of the window.
    static let lowQuotaRemaining = 0.10
    /// A window at ≥ this utilization is ACTUALLY exhausted (0% remaining
    /// after rounding) — the only thing "limit exhausted" may mean.
    static let exhaustedUtilization = 0.995

    /// The rows for one poll's account records: rejected logins, exhausted
    /// windows, nearly used-up windows, then degraded accounts. A poll without
    /// an answer (`nil`) has no rows: what an earlier one said may be over.
    /// `displayName` maps a record index/name to what the UI may show
    /// (demo-mode fakes); pass identity when no masking applies.
    static func resolve(
        records: [LlmuxAccountRecord]?,
        displayName: (Int, String) -> String = { _, name in name },
        identity: (Int, String) -> String = { _, name in name }
    ) -> [GlanceAttention] {
        guard let records else { return [] }
        var attention: [GlanceAttention] = []

        // 1. auth_failed accounts (stable order: record order).
        for (index, record) in records.enumerated() where record.status == "auth_failed" {
            attention.append(
                GlanceAttention(
                    account: displayName(index, record.name),
                    reason: "authentication required — re-login",
                    detail: nil,
                    kind: "auth",
                    identity: identity(index, record.name)
                )
            )
        }

        // 2/3. Windows: exhausted and approaching. Candidates over EVERY
        // eligible account × 7d — never an average, never a representative
        // account. Eligible = an OPERATIONAL status ("active"/"ok") and not
        // operator-paused: unknown/cold/cooldown/degraded states never get a
        // quota row (their quota reading is not an action).
        var windows: [WindowState] = []
        let operational: Set<String?> = ["active", "ok"]
        for (index, record) in records.enumerated()
        where operational.contains(record.status) && record.paused != true {
            if let seven = record.sevenDay {
                windows.append(WindowState(
                    index: index, name: record.name, window: "7d",
                    utilization: seven.utilization, resetsInSecs: seven.resetsInSecs
                ))
            }
        }

        let exhaustedWindows = windows
            .filter { $0.utilization >= exhaustedUtilization }
            .sorted(by: Self.worstFirst)
        for state in exhaustedWindows {
            attention.append(
                GlanceAttention(
                    account: displayName(state.index, state.name),
                    reason: "\(state.window) limit exhausted",
                    // The action is always present: wait for the named reset,
                    // or rotate now when the daemon reports no reset time.
                    detail: state.resetsInSecs.map { "resets in \(Self.duration($0))" }
                        ?? "reset unknown — rotate accounts",
                    kind: "limit:\(state.window)",
                    identity: identity(state.index, state.name)
                )
            )
        }

        let lowWindows = windows
            .filter { $0.utilization < exhaustedUtilization }
            .filter { 1.0 - $0.utilization <= lowQuotaRemaining }
            .sorted(by: Self.worstFirst)
        for state in lowWindows {
            attention.append(
                GlanceAttention(
                    account: displayName(state.index, state.name),
                    reason: "\(state.window) \(remainingPct(state.utilization))% left",
                    detail: state.resetsInSecs.map { "resets in \(Self.duration($0))" }
                        ?? "reset unknown — plan a switch",
                    kind: "low:\(state.window)",
                    identity: identity(state.index, state.name)
                )
            )
        }

        // 4. Explicit degraded (never inferred from unknown/cold).
        for (index, record) in records.enumerated() where record.status == "degraded" {
            attention.append(
                GlanceAttention(
                    account: displayName(index, record.name),
                    reason: "degraded",
                    detail: "reported by daemon — check llmux logs",
                    kind: "degraded",
                    identity: identity(index, record.name)
                )
            )
        }

        return attention
    }

    /// One account×window candidate the resolver ranks.
    private struct WindowState {
        let index: Int
        let name: String
        let window: String
        let utilization: Double
        let resetsInSecs: Int?
    }

    /// Stable worst-first order for window candidates: lower remaining first,
    /// then account name — so equal candidates never swap places between polls.
    private static func worstFirst(_ a: WindowState, _ b: WindowState) -> Bool {
        if a.utilization != b.utilization { return a.utilization > b.utilization }
        return a.name < b.name
    }

    static func remainingPct(_ utilization: Double) -> Int {
        max(0, Int(((1.0 - utilization) * 100).rounded()))
    }

    /// "1h 42m" / "42m" / "50s" — compact reset countdown.
    static func duration(_ secs: Int) -> String {
        let secs = max(0, secs)
        if secs < 60 { return "\(secs)s" }
        let minutes = secs / 60
        if minutes < 60 { return "\(minutes)m" }
        let hours = minutes / 60
        let rem = minutes % 60
        if hours < 48 { return rem > 0 ? "\(hours)h \(rem)m" : "\(hours)h" }
        return "\(hours / 24)d \(hours % 24)h"
    }
}
