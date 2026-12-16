import Foundation

/// DTOs decoded from the llmux daemon's HTTP API. The `accounts[]` slice of
/// `GET /llmux/status` is the read contract; it is identical in `/llmux/dashboard`.
struct LlmuxStatus: Decodable {
    let accounts: [LlmuxAccountRecord]
    let current: String?
    let port: Int?
    let version: String?
    /// Server-owned "Email anonymous" display setting (llmux 0.2.10+).
    /// Optional on purpose: an older daemon omits the field, and the app then
    /// falls back to its local-only toggle behavior (SSOT E7).
    let emailAnonymous: Bool?

    enum CodingKeys: String, CodingKey {
        case accounts, current, port, version
        case emailAnonymous = "email_anonymous"
    }
}

struct LlmuxAccountRecord: Decodable {
    let name: String
    let type: String            // "oauth" | "apikey" | "codex" | "grok" | "gemini"
    let group: String?          // "claude" | "codex" | "grok" | "gemini"
    let status: String?         // "active" | "ok" | "cooldown" | "auth_failed"
    let sevenDay: LlmuxWindow?
    /// The Fable weekly (7d) usage window. Optional on purpose: an OLD daemon
    /// omits `fable_weekly` entirely, and the daemon reports `null` for an
    /// account with no Fable weekly limit — both decode to `nil`. This window
    /// is temporary (the upstream limit is expected to disappear) so it carries
    /// its own severity/is_active rather than reusing `LlmuxWindow`.
    let fableWeekly: LlmuxScopedWindow?
    let inFlight: Int?
    let tokenExpiresAtMs: UInt64?
    /// Operator pause (llmux 0.2.16+): the scheduler skips this account until
    /// resumed. Optional — an older daemon omits the field.
    let paused: Bool?

    enum CodingKeys: String, CodingKey {
        case name, type, group, status, paused
        case sevenDay = "seven_day"
        case fableWeekly = "fable_weekly"
        case inFlight = "in_flight"
        case tokenExpiresAtMs = "token_expires_at_ms"
    }
}

struct LlmuxWindow: Decodable {
    let utilization: Double      // 0...1
    let resetsInSecs: Int?

    enum CodingKeys: String, CodingKey {
        case utilization
        case resetsInSecs = "resets_in_secs"
    }
}

/// A usage window that also reports a server-computed `severity` and whether it
/// is the currently binding limit (`is_active`). Used by `fable_weekly`, which
/// the tile emphasizes in red when the daemon reports it as `constraining`.
struct LlmuxScopedWindow: Decodable {
    let utilization: Double      // 0...1
    let resetsInSecs: Int?
    let resetsAt: Int?           // epoch seconds; informational
    let severity: String?        // e.g. "ok" | "warning" | "critical"
    let isActive: Bool?
    /// Reset-aware "this limit is actually constraining now" bool computed by
    /// the daemon (`ScopedQuotaWindow::is_constraining`). Unlike `severity`, it
    /// short-circuits on an expired/just-reset window, so the tile can key red
    /// off it without re-flashing red on a post-reset 0% window whose
    /// `severity` is still a stale `critical`. Optional: a daemon predating the
    /// field decodes to nil.
    let constraining: Bool?

    enum CodingKeys: String, CodingKey {
        case utilization
        case resetsInSecs = "resets_in_secs"
        case resetsAt = "resets_at"
        case severity
        case isActive = "is_active"
        case constraining
    }
}

struct LoginStartResponse: Decodable {
    let ok: Bool
    let state: String
    let provider: String?
    let authorizeURL: String?
    private enum CodingKeys: String, CodingKey {
        case ok, state, provider
        case authorizeURL = "authorize_url"
    }
}

struct LoginStatusResponse: Decodable {
    let phase: String            // "pending" | "done" | "error"
    let account: String?
    let error: String?
    /// Device-code flow only (grok): the page the user must approve on and
    /// the code shown there. Absent for the PKCE flows and on old daemons.
    let verificationUri: String?
    let userCode: String?

    enum CodingKeys: String, CodingKey {
        case phase, account, error
        case verificationUri = "verification_uri"
        case userCode = "user_code"
    }
}

/// The short reason the island shows when a daemon-run login fails.
///
/// The daemon's `error` text is free text, so it never reaches the UI as is:
/// it is matched against the failures llmux knows and mapped to a fixed
/// sentence that says what to do. Anything else stays the generic
/// "login failed" with a pointer to the server log, where the daemon now
/// writes the full reason.
enum LoginFailureMessage {
    static let generic = "login failed — see the llmux server log"

    static func from(daemonError: String?) -> String {
        guard let raw = daemonError?.lowercased(), !raw.isEmpty else { return generic }
        if raw.contains("address already in use") || raw.contains("os error 48")
            || raw.contains("os error 98") {
            return "login failed: the sign-in callback port is in use by another app or an "
                + "earlier login — close it or run `llmux restart`, then retry"
        }
        if raw.contains("timed out") {
            return "login timed out — finish the sign-in in the browser within 2 minutes"
        }
        if raw == "cancelled" { return "login cancelled" }
        if raw.contains("state mismatch") {
            return "login failed: the browser returned an old sign-in page — retry"
        }
        if raw.contains("oauth error: access_denied") {
            return "login failed: sign-in was declined in the browser"
        }
        if raw.contains("missing refresh_token") {
            return "login failed: offline access was not granted — retry and allow every permission"
        }
        if raw.contains("oauth client not configured") {
            return "login failed: this llmux has no Google sign-in client configured"
        }
        if raw.contains("network error") || raw.contains("oauth http error") {
            return "login failed: network error — check the connection and retry"
        }
        return generic
    }
}
