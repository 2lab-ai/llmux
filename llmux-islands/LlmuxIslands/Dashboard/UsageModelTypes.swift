import Foundation

// Tile value types from agent-island's Services/Usage, populated from the llmux API.
struct TokenRefreshInfo: Sendable {
    let expiresAt: Date
    let lifetimeSeconds: TimeInterval
}

enum UsageIssueKind: Sendable, Equatable {
    case cauthUnavailable
    case cauthExecutionFailed
    case cauthOutputInvalid
    case credentialsMissing
}

struct UsageIssue: Sendable, Equatable {
    let kind: UsageIssueKind
    let message: String
    let technicalDetails: String?
}
