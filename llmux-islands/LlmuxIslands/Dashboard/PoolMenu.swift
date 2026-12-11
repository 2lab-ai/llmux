import Foundation

/// One row of a tile's **Pool** or **Until next reset** submenu (`.prd/28`
/// scenario 12). `pool` is posted back verbatim to `POST /llmux/pools/assign`.
struct PoolMenuChoice: Equatable, Identifiable {
    let pool: String
    let title: String
    let checked: Bool
    let enabled: Bool

    var id: String { pool }
}

/// The pool menu and tile label as pure functions of canonical Rust state
/// (`SharedAccountTile.pool*`, `SharedUsageState.keys`), so the check marks
/// are unit-tested without rendering a context menu. Foundation-only: it is
/// compiled into the logic-test bundle as well.
enum PoolMenu {
    static let global = "shared"
    static let keyPrefix = "key:"

    /// `Global`, then each live key by name; the subscription's current pool
    /// is checked. A pool the menu cannot offer (a named pool, set from the
    /// CLI, or a key no longer live) is listed checked and disabled after
    /// `Global`, so the current choice is always visible.
    static func poolChoices(
        currentPool: String?,
        currentLabel: String?,
        keys: [SharedKeyOption]
    ) -> [PoolMenuChoice] {
        let current = currentPool ?? global
        var rows = [PoolMenuChoice(pool: global, title: "Global", checked: current == global, enabled: true)]
        let keyRows = keys.map { key in
            let pool = keyPrefix + key.id
            return PoolMenuChoice(pool: pool, title: key.name, checked: current == pool, enabled: true)
        }
        if current != global, !keyRows.contains(where: { $0.pool == current }) {
            rows.append(PoolMenuChoice(
                pool: current,
                title: nonEmpty(currentLabel) ?? current,
                checked: true,
                enabled: false
            ))
        }
        return rows + keyRows
    }

    /// Each live key; the key the subscription is lent to with an end time is
    /// checked.
    static func untilResetChoices(
        currentPool: String?,
        hasEndTime: Bool,
        keys: [SharedKeyOption]
    ) -> [PoolMenuChoice] {
        keys.map { key in
            let pool = keyPrefix + key.id
            return PoolMenuChoice(
                pool: pool,
                title: key.name,
                checked: hasEndTime && currentPool == pool,
                enabled: true
            )
        }
    }

    /// The tile's pool line: `nil` while the subscription is global (or the
    /// daemon predates pools), else the key or pool name, plus
    /// ` · until HH:mm` in local time when the loan has an end time (with the
    /// date when the end is more than a day away).
    static func tileLabel(
        pool: String?,
        label: String?,
        until: Date?,
        now: Date,
        timeZone: TimeZone = .current
    ) -> String? {
        guard let pool, pool != global else { return nil }
        let name = nonEmpty(label) ?? pool
        guard let until else { return name }
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.timeZone = timeZone
        formatter.dateFormat = until.timeIntervalSince(now) > 24 * 3_600 ? "M/d HH:mm" : "HH:mm"
        return "\(name) · until \(formatter.string(from: until))"
    }

    static func isKeyPool(_ pool: String?) -> Bool {
        pool?.hasPrefix(keyPrefix) == true
    }

    private static func nonEmpty(_ value: String?) -> String? {
        guard let trimmed = value?.trimmingCharacters(in: .whitespacesAndNewlines), !trimmed.isEmpty else {
            return nil
        }
        return trimmed
    }
}
