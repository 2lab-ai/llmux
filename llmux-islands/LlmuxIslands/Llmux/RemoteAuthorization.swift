import Foundation
import Network

/// Only the public, per-attempt challenge reaches this Mac. The verifier
/// and the token exchange live on the daemon. Never persist either URL.
struct RemoteAuthorization: Sendable {
    let url: URL
    private let nonce: String
    private let redirect: String
    private let path: String
    let port: UInt16

    init(provider: String, raw: String) throws {
        let endpoint: String
        let ports: ClosedRange<UInt16>
        let callbackPath: String
        let extra: Set<String>
        switch provider {
        case "claude":
            endpoint = "https://claude.ai/oauth/authorize"
            ports = 49152...65535
            callbackPath = "/callback"
            extra = ["code"]
        case "codex":
            endpoint = "https://auth.openai.com/oauth/authorize"
            ports = 1455...1457
            callbackPath = "/auth/callback"
            extra = ["id_token_add_organizations", "codex_cli_simplified_flow", "originator"]
        case "gemini":
            endpoint = "https://accounts.google.com/o/oauth2/v2/auth"
            ports = 51121...51121
            callbackPath = "/oauth-callback"
            extra = ["access_type", "prompt"]
        default:
            throw LlmuxError.invalidResponse
        }
        let allowed = extra.union(["client_id", "redirect_uri", "response_type", "scope",
                                   "state", "code_challenge", "code_challenge_method"])
        guard raw.utf8.count <= 8192, raw.hasPrefix(endpoint + "?"),
              let components = URLComponents(string: raw), components.fragment == nil,
              let url = components.url, let items = components.queryItems else {
            throw LlmuxError.invalidResponse
        }
        var params: [String: String] = [:]
        for item in items {
            guard let value = item.value, allowed.contains(item.name), params[item.name] == nil,
                  !value.isEmpty, value.rangeOfCharacter(from: .controlCharacters) == nil
            else { throw LlmuxError.invalidResponse }
            params[item.name] = value
        }
        guard params["response_type"] == "code", params["client_id"] != nil,
              params["code_challenge_method"] == "S256",
              let nonce = params["state"], Self.validNonce(nonce),
              let challenge = params["code_challenge"], Self.validNonce(challenge),
              let redirect = params["redirect_uri"],
              let n = URLComponents(string: redirect)?.port, let port = UInt16(exactly: n),
              ports.contains(port), port != 1456,
              redirect == "http://localhost:\(port)\(callbackPath)"
        else { throw LlmuxError.invalidResponse }
        self.url = url
        self.nonce = nonce
        self.port = port
        self.redirect = redirect
        self.path = callbackPath
    }

    static func validNonce(_ raw: String) -> Bool {
        raw.utf8.count == 43 && raw.utf8.allSatisfy {
            (65...90).contains($0) || (97...122).contains($0) || (48...57).contains($0) || $0 == 45 || $0 == 95
        }
    }

    static func validDeviceLink(_ raw: String) -> Bool {
        guard raw.utf8.count <= 2048, let c = URLComponents(string: raw), c.scheme == "https",
              c.user == nil, c.password == nil, c.port == nil, c.fragment == nil,
              let host = c.host?.lowercased()
        else { return false }
        return ["x.ai", "grok.com"].contains { host == $0 || host.hasSuffix("." + $0) }
    }

    /// Check the exact enrolled route and the Host sent by the browser.
    /// Do not forward ancillary provider query fields (e.g. account hints).
    func callback(_ header: String) -> String? {
        guard header.utf8.count <= 16384, header.hasSuffix("\r\n\r\n") else { return nil }
        let rows = header.components(separatedBy: "\r\n")
        let request = rows[0].components(separatedBy: " ")
        let hosts = rows.dropFirst().filter { $0.lowercased().hasPrefix("host:") }
        guard request.count == 3, request[0] == "GET", request[2] == "HTTP/1.1",
              hosts.count == 1, hosts[0].dropFirst(5).trimmingCharacters(in: .whitespaces) == "localhost:\(port)",
              request[1].hasPrefix(path + "?"), !request[1].contains("#"), !request[1].contains("\\"),
              request[1].utf8.count < 8160,
              let query = URLComponents(string: request[1])?.percentEncodedQuery
        else { return nil }
        var code: String?
        var state: String?
        for part in query.components(separatedBy: "&") {
            let pair = part.split(separator: "=", maxSplits: 1, omittingEmptySubsequences: false)
            guard pair.count == 2, let key = pair[0].removingPercentEncoding,
                  let value = pair[1].removingPercentEncoding else { return nil }
            switch key {
            case "code":
                guard code == nil, !value.isEmpty, !pair[1].contains("+"),
                      value.rangeOfCharacter(from: .whitespacesAndNewlines.union(.controlCharacters)) == nil
                else { return nil }
                code = String(pair[1])
            case "state":
                guard state == nil, value == nonce else { return nil }
                state = nonce
            case "error", "access_token", "id_token", "refresh_token", "code_verifier": return nil
            default: continue
            }
        }
        guard let code, let state else { return nil }
        return redirect + "?code=" + code + "&state=" + state
    }
}

/// A single browser return, scoped to one live login. Bind to an actual
/// loopback address before opening the browser. All ownership stays on main.
@MainActor
final class RemoteCallbackReceiver {
    private var flow: RemoteAuthorization?
    private let listener: NWListener
    private var clients: [ObjectIdentifier: NWConnection] = [:]
    private var ready: CheckedContinuation<UInt16, Error>?
    private var result: CheckedContinuation<String, Error>?
    private(set) var port: UInt16 = 0
    private var closed = false

    /// Reserve an available port on the viewing Mac before the daemon
    /// constructs its PKCE challenge. Never scan a network interface.
    static func reserve(provider: String) async throws -> RemoteCallbackReceiver {
        let ports: [UInt16]
        switch provider {
        case "claude": ports = [0]
        case "codex": ports = [1455, 1457]
        case "gemini": ports = [51121]
        default: throw LlmuxError.invalidResponse
        }
        for candidate in ports {
            try Task.checkCancellation()
            do {
                let receiver = try RemoteCallbackReceiver(port: candidate)
                let assigned = try await receiver.bind()
                guard candidate == 0 ? assigned >= 49152 : assigned == candidate else {
                    receiver.close()
                    continue
                }
                receiver.port = assigned
                return receiver
            } catch is CancellationError { throw CancellationError() }
            catch { continue }
        }
        throw LlmuxError.callbackUnavailable
    }

    private init(port: UInt16) throws {
        guard let requested = NWEndpoint.Port(rawValue: port) else { throw LlmuxError.invalidResponse }
        let parameters = NWParameters.tcp
        parameters.requiredLocalEndpoint = .hostPort(host: .ipv4(.loopback), port: requested)
        listener = try NWListener(using: parameters)
    }

    private func bind() async throws -> UInt16 {
        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                ready = continuation
                listener.stateUpdateHandler = { [weak self] state in
                    DispatchQueue.main.async {
                        guard let self, !self.closed else { return }
                        switch state {
                        case .ready:
                            guard let port = self.listener.port else {
                                self.finish(.failure(LlmuxError.callbackUnavailable))
                                return
                            }
                            let pending = self.ready
                            self.ready = nil
                            pending?.resume(returning: port.rawValue)
                        case .failed, .cancelled:
                            self.finish(.failure(LlmuxError.callbackUnavailable))
                        default: break
                        }
                    }
                }
                listener.newConnectionHandler = { [weak self] connection in
                    DispatchQueue.main.async {
                        guard let self, self.result != nil, self.clients.count < 8 else {
                            connection.cancel()
                            return
                        }
                        self.clients[ObjectIdentifier(connection)] = connection
                        connection.start(queue: .main)
                        self.read(connection, Data())
                        DispatchQueue.main.asyncAfter(deadline: .now() + 5) { [weak self] in
                            self?.close(connection)
                        }
                    }
                }
                listener.start(queue: .main)
                DispatchQueue.main.asyncAfter(deadline: .now() + 3) { [weak self] in
                    if self?.ready != nil { self?.finish(.failure(LlmuxError.callbackUnavailable)) }
                }
            }
        } onCancel: {
            Task { @MainActor in self.close() }
        }
    }

    func receive(_ flow: RemoteAuthorization, open: @MainActor (URL) -> Bool) async throws -> String {
        try Task.checkCancellation()
        guard !closed, self.flow == nil, flow.port == port else { throw LlmuxError.invalidResponse }
        self.flow = flow
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                result = continuation
                if !open(flow.url) { finish(.failure(LlmuxError.browserUnavailable)); return }
                DispatchQueue.main.asyncAfter(deadline: .now() + 300) { [weak self] in
                    self?.finish(.failure(URLError(.timedOut)))
                }
            }
        } onCancel: {
            Task { @MainActor in self.close() }
        }
    }

    func close() { finish(.failure(CancellationError())) }

    private func read(_ connection: NWConnection, _ prefix: Data) {
        connection.receive(minimumIncompleteLength: 1, maximumLength: 16384 - prefix.count) {
            [weak self] bytes, _, completed, error in
            DispatchQueue.main.async {
                guard let self, let flow = self.flow, self.result != nil, self.clients[ObjectIdentifier(connection)] != nil
                else { connection.cancel(); return }
                let buffer = prefix + (bytes ?? Data())
                guard let end = buffer.range(of: Data("\r\n\r\n".utf8)) else {
                    if completed || error != nil || buffer.count >= 16384 { self.close(connection) }
                    else { self.read(connection, buffer) }
                    return
                }
                let callback = String(data: buffer[..<end.upperBound], encoding: .utf8).flatMap(flow.callback)
                let status = callback == nil ? "400 Bad Request" : "200 OK"
                let message = callback == nil ? "Invalid sign-in return." : "Return to llmux Islands to check your sign-in."
                let response = "HTTP/1.1 \(status)\r\nContent-Type: text/plain; charset=utf-8\r\n"
                    + "Cache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n"
                    + "Content-Length: \(message.utf8.count)\r\n\r\n" + message
                self.clients.removeValue(forKey: ObjectIdentifier(connection))
                connection.send(content: Data(response.utf8), completion: .contentProcessed { _ in connection.cancel() })
                if let callback { self.finish(.success(callback)) }
            }
        }
    }

    private func close(_ client: NWConnection) {
        clients.removeValue(forKey: ObjectIdentifier(client))?.cancel()
    }

    private func finish(_ outcome: Result<String, Error>) {
        guard !closed else { return }
        closed = true
        flow = nil
        listener.cancel()
        if case .failure(let error) = outcome { ready?.resume(throwing: error) }
        ready = nil
        let pending = result
        result = nil
        clients.values.forEach { $0.cancel() }
        clients.removeAll()
        pending?.resume(with: outcome)
    }
}
