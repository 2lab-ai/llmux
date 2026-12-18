import Foundation

/// A browser may name a destination and one short-lived capability only.
/// It cannot set the app's connection, key, provider or callback address.
struct WebLoginRequest: Sendable, Equatable {
    let origin: String
    let ticket: String

    init(raw: String) throws {
        guard raw.utf8.count <= 2048, raw.hasPrefix("llmux-islands://web-login?"), Self.safeEncoding(raw),
              let url = URLComponents(string: raw), url.scheme == "llmux-islands",
              url.host == "web-login", url.user == nil, url.password == nil,
              url.port == nil, url.path.isEmpty, url.fragment == nil,
              let query = url.percentEncodedQuery else { throw WebLoginError.invalidLink }
        var fields: [String: String] = [:]
        for item in query.split(separator: "&", omittingEmptySubsequences: false) {
            let pair = item.split(separator: "=", maxSplits: 1, omittingEmptySubsequences: false)
            guard pair.count == 2, ["origin", "ticket"].contains(String(pair[0])),
                  fields[String(pair[0])] == nil, !pair[1].contains("+"),
                  let value = String(pair[1]).removingPercentEncoding else { throw WebLoginError.invalidLink }
            fields[String(pair[0])] = value
        }
        guard fields.count == 2, let rawOrigin = fields["origin"],
              let origin = Self.normalizedOrigin(rawOrigin), let ticket = fields["ticket"],
              RemoteAuthorization.validNonce(ticket) else { throw WebLoginError.invalidLink }
        self.origin = origin
        self.ticket = ticket
    }

    func needsConsent(configuredEndpoint: String?) -> Bool {
        guard let configuredEndpoint else { return true }
        return Self.normalizedOrigin(configuredEndpoint, allowRootSlash: true) != origin
    }

    static func normalizedOrigin(_ raw: String, allowRootSlash: Bool = false) -> String? {
        guard raw.utf8.count <= 1024, safeEncoding(raw), !raw.contains("%"),
              var url = URLComponents(string: raw), url.scheme == "https",
              let host = url.host, !host.isEmpty, url.user == nil, url.password == nil,
              url.query == nil, url.fragment == nil,
              url.path.isEmpty || (allowRootSlash && url.path == "/"),
              url.port == nil || (1...65535).contains(url.port ?? 0),
              host.utf8.allSatisfy({ (65...90).contains($0) || (97...122).contains($0)
                  || (48...57).contains($0) || [45, 46, 58, 91, 93].contains($0) })
        else { return nil }
        url.host = host.lowercased()
        url.path = ""
        if url.port == 443 { url.port = nil }
        return url.string
    }

    private static func safeEncoding(_ raw: String) -> Bool {
        let bytes = Array(raw.utf8)
        guard bytes.allSatisfy({ $0 > 32 && $0 < 127 && $0 != 92 }) else { return false }
        var index = 0
        func hex(_ byte: UInt8) -> Bool {
            (48...57).contains(byte) || (65...70).contains(byte) || (97...102).contains(byte)
        }
        while index < bytes.count {
            if bytes[index] == 37 {
                guard index + 2 < bytes.count, hex(bytes[index + 1]), hex(bytes[index + 2]) else { return false }
                index += 3
            } else { index += 1 }
        }
        return true
    }
}

enum WebLoginError: LocalizedError {
    case invalidLink, invalidResponse, ended
    var errorDescription: String? {
        switch self {
        case .invalidLink: return "This sign-in link is invalid. Start again from the llmux account screen."
        case .invalidResponse: return "The sign-in connection could not be verified. Start again from the llmux account screen."
        case .ended: return "This sign-in attempt has ended. Start again from the llmux account screen."
        }
    }
}

struct WebLoginAttachment: Decodable, Sendable {
    let token: String
    let authorizeURL: String
    let expiresIn: TimeInterval
    enum CodingKeys: String, CodingKey {
        case token, authorizeURL = "authorize_url", expiresIn = "expires_in"
    }
}

protocol WebLoginSending: Sendable {
    func attach(ticket: String, port: UInt16) async throws -> WebLoginAttachment
    func ready(token: String) async throws
    func pending(token: String) async throws
    func complete(token: String, callback: String) async throws
    func cancel(ticket: String?, token: String?) async throws
}

/// A dedicated, keyless client: none of LlmuxClient's authentication or saved
/// connection state is used. Redirects cannot move a capability off origin.
final class WebLoginTransport: WebLoginSending, @unchecked Sendable {
    private let origin: String
    private let session: URLSession
    static let responseLimit = 16 * 1024

    init(origin: String, configuration: URLSessionConfiguration = .ephemeral) throws {
        guard let origin = WebLoginRequest.normalizedOrigin(origin) else { throw WebLoginError.invalidLink }
        self.origin = origin
        guard let config = configuration.copy() as? URLSessionConfiguration else { throw WebLoginError.invalidResponse }
        config.httpCookieStorage = nil
        config.httpShouldSetCookies = false
        config.urlCache = nil
        config.urlCredentialStorage = nil
        config.httpAdditionalHeaders = nil
        config.requestCachePolicy = .reloadIgnoringLocalCacheData
        config.timeoutIntervalForRequest = 10
        config.timeoutIntervalForResource = 15
        session = URLSession(configuration: config, delegate: WebLoginRedirectPolicy(), delegateQueue: nil)
    }

    deinit { session.invalidateAndCancel() }

    func attach(ticket: String, port: UInt16) async throws -> WebLoginAttachment {
        try await post(.attach, body: ["ticket": ticket, "port": Int(port)])
    }
    func ready(token: String) async throws { try await acknowledge(.ready, body: ["token": token]) }
    func complete(token: String, callback: String) async throws {
        try await acknowledge(.complete, body: ["token": token, "callback": callback])
    }
    func pending(token: String) async throws {
        struct Status: Decodable { let pending: Bool }
        let response: Status = try await post(.status, body: ["token": token])
        guard response.pending else { throw WebLoginError.invalidResponse }
    }
    func cancel(ticket: String?, token: String?) async throws {
        if let token { try await acknowledge(.cancel, body: ["token": token]) }
        else if let ticket { try await acknowledge(.cancel, body: ["ticket": ticket]) }
        else { throw WebLoginError.invalidLink }
    }

    private enum Endpoint: String { case attach, ready, complete, status, cancel }
    private func acknowledge(_ endpoint: Endpoint, body: [String: Any]) async throws {
        struct Receipt: Decodable { let ok: Bool }
        let response: Receipt = try await post(endpoint, body: body)
        guard response.ok else { throw WebLoginError.invalidResponse }
    }
    private func post<T: Decodable>(_ endpoint: Endpoint, body: [String: Any]) async throws -> T {
        try Task.checkCancellation()
        guard let url = URL(string: origin + "/api/islands-login/" + endpoint.rawValue) else {
            throw WebLoginError.invalidLink
        }
        var request = URLRequest(url: url)
        request.httpMethod = "POST"
        request.httpShouldHandleCookies = false
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.setValue("application/json", forHTTPHeaderField: "Accept")
        request.httpBody = try JSONSerialization.data(withJSONObject: body)
        let (bytes, response) = try await session.bytes(for: request)
        defer { bytes.task.cancel() }
        guard let http = response as? HTTPURLResponse, http.url == url else { throw WebLoginError.invalidResponse }
        if http.statusCode == 410 { throw WebLoginError.ended }
        guard http.statusCode == 200,
              http.mimeType?.lowercased() == "application/json",
              response.expectedContentLength <= Int64(Self.responseLimit) else { throw WebLoginError.invalidResponse }
        var data = Data()
        for try await byte in bytes {
            guard data.count < Self.responseLimit else { throw WebLoginError.invalidResponse }
            data.append(byte)
        }
        do { return try JSONDecoder().decode(T.self, from: data) }
        catch { throw WebLoginError.invalidResponse }
    }
}

final class WebLoginRedirectPolicy: NSObject, URLSessionTaskDelegate, @unchecked Sendable {
    func urlSession(_ session: URLSession, task: URLSessionTask,
                    willPerformHTTPRedirection response: HTTPURLResponse, newRequest request: URLRequest,
                    completionHandler: @escaping (URLRequest?) -> Void) {
        completionHandler(nil)
    }
    func urlSession(_ session: URLSession, task: URLSessionTask, didReceive challenge: URLAuthenticationChallenge,
                    completionHandler: @escaping (URLSession.AuthChallengeDisposition, URLCredential?) -> Void) {
        // TLS uses system trust; HTTP credentials and client identities are never offered.
        completionHandler(challenge.protectionSpace.authenticationMethod == NSURLAuthenticationMethodServerTrust
                          ? .performDefaultHandling : .cancelAuthenticationChallenge, nil)
    }
}

/// Owns one reserved socket pair and one native capability. Success here only
/// means the callback was handed back; the browser still authorizes and saves.
@MainActor
final class WebLoginRelayAttempt {
    private let request: WebLoginRequest
    private let transport: any WebLoginSending
    private let pollInterval: UInt64
    private var receiver: RemoteCallbackReceiver?
    private var token: String?
    private var stopped = false
    private var submitted = false

    init(request: WebLoginRequest, transport: any WebLoginSending, pollInterval: UInt64 = 1_000_000_000) {
        self.request = request
        self.transport = transport
        self.pollInterval = pollInterval
    }

    func stop() { stopped = true; receiver?.close() }

    func run(onListening: @escaping @MainActor @Sendable () -> Void = {}) async throws {
        do {
            try Task.checkCancellation()
            guard !stopped else { throw CancellationError() }
            let listener = try await RemoteCallbackReceiver.reserve(provider: "claude")
            receiver = listener
            defer { listener.close(); receiver = nil }
            let attached = try await transport.attach(ticket: request.ticket, port: listener.port)
            guard RemoteAuthorization.validNonce(attached.token) else { throw WebLoginError.invalidResponse }
            token = attached.token
            let flow = try RemoteAuthorization(provider: "claude", raw: attached.authorizeURL)
            guard flow.port == listener.port, attached.expiresIn > 0, attached.expiresIn <= 300 else {
                throw WebLoginError.invalidResponse
            }
            try Task.checkCancellation()
            guard !stopped else { throw CancellationError() }
            let callback = try await receive(listener, flow: flow, timeout: attached.expiresIn, onListening: onListening)
            try Task.checkCancellation()
            submitted = true
            // A lost response must not revoke a callback already accepted by
            // the server. The original authenticated browser owns recovery.
            try? await transport.complete(token: attached.token, callback: callback)
        } catch {
            receiver?.close()
            if !submitted {
                let transport = transport, ticket = request.ticket, token = token
                let cleanup = Task { try? await transport.cancel(ticket: token == nil ? ticket : nil, token: token) }
                await cleanup.value
            }
            throw error
        }
    }

    private func receive(_ listener: RemoteCallbackReceiver, flow: RemoteAuthorization, timeout: TimeInterval,
                         onListening: @escaping @MainActor @Sendable () -> Void) async throws -> String {
        guard let token else { throw WebLoginError.invalidResponse }
        let (armed, signal) = AsyncStream<Void>.makeStream()
        defer { signal.finish() }
        return try await withThrowingTaskGroup(of: String.self) { group in
            group.addTask { @MainActor in
                try await listener.receive(flow, timeout: timeout, response: .webPopup) { _ in
                    onListening()
                    signal.yield()
                    signal.finish()
                    return true
                }
            }
            group.addTask { [transport, pollInterval] in
                for await _ in armed { break }
                try Task.checkCancellation()
                // Publication is impossible until receive installed its continuation.
                try await transport.ready(token: token)
                while true {
                    try await Task.sleep(nanoseconds: pollInterval)
                    try await transport.pending(token: token)
                }
            }
            defer { group.cancelAll() }
            guard let callback = try await group.next() else { throw WebLoginError.ended }
            return callback
        }
    }
}
