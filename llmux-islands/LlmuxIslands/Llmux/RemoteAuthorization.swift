import Foundation
import Darwin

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
        let required: [String: String]
        let scopes: String
        switch provider {
        case "claude":
            endpoint = "https://claude.ai/oauth/authorize"
            ports = 49152...65535
            callbackPath = "/callback"
            required = ["client_id": "9d1c250a-e61b-44d9-88ed-5944d1962f5e", "code": "true"]
            scopes = "org:create_api_key "
                + "user:profile "
                + "user:inference "
                + "user:sessions:claude_code "
                + "user:mcp_servers "
                + "user:file_upload"
        case "codex":
            endpoint = "https://auth.openai.com/oauth/authorize"
            ports = 1455...1457
            callbackPath = "/auth/callback"
            required = ["client_id": "app_EMoamEEZ73f0CkXaXp7hrann", "id_token_add_organizations": "true",
                        "codex_cli_simplified_flow": "true", "originator": "codex_cli_rs"]
            scopes = "openid profile email offline_access api.connectors.read api.connectors.invoke"
        case "gemini":
            endpoint = "https://accounts.google.com/o/oauth2/v2/auth"
            ports = 51121...51121
            callbackPath = "/oauth-callback"
            required = ["access_type": "offline", "prompt": "consent"]
            scopes = "https://www.googleapis.com/auth/cloud-platform "
                + "https://www.googleapis.com/auth/userinfo.email "
                + "https://www.googleapis.com/auth/userinfo.profile "
                + "https://www.googleapis.com/auth/cclog "
                + "https://www.googleapis.com/auth/experimentsandconfigs"
        default:
            throw LlmuxError.invalidResponse
        }
        let allowed = Set(required.keys).union(["client_id", "redirect_uri", "response_type", "scope",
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
        // The server chooses a Google desktop client, but never additional
        // scopes. Match the exact subscription request from the Rust issuer.
        guard params["response_type"] == "code", params["client_id"] != nil,
              params["scope"] == scopes, required.allSatisfy({ params[$0.key] == $0.value }),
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
    enum BrowserReturn: Equatable { case authorized(String), declined, failed }

    func callback(_ header: String) -> BrowserReturn? {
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
        var failure: BrowserReturn?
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
            case "error":
                guard failure == nil, !value.isEmpty else { return nil }
                failure = value == "access_denied" ? .declined : .failed
            case "access_token", "id_token", "refresh_token", "code_verifier": return nil
            default: continue
            }
        }
        guard let state else { return nil }
        if let failure { return code == nil ? failure : nil }
        guard let code else { return nil }
        return .authorized(redirect + "?code=" + code + "&state=" + state)
    }
}

/// A single browser return, scoped to one live login. Bind to an actual
/// loopback address before opening the browser. All ownership stays on main.
@MainActor
final class RemoteCallbackReceiver {
    private var flow: RemoteAuthorization?
    private var listeners: [DispatchSourceRead] = []
    enum Response { case islands, webPopup }
    static let webPopupScript = "try{history.replaceState(null,'','/callback');}catch{}window.close();"
    private struct Client {
        let id = UUID()
        let source: DispatchSourceRead
        var bytes = Data()
        var output: Data?
        var written = 0
        var writer: DispatchSourceWrite?
        var callback: RemoteAuthorization.BrowserReturn?
    }
    private var clients: [Int32: Client] = [:]
    private var responseMode = Response.islands
    private var result: CheckedContinuation<String, Error>?
    let port: UInt16
    private var closed = false

    /// Both localhost addresses must be exclusively reserved before the
    /// daemon constructs its challenge. A different listener on either
    /// address disqualifies the port, even if that listener allows sharing.
    static func reserve(provider: String) async throws -> RemoteCallbackReceiver {
        let ports: [UInt16]
        switch provider {
        case "claude": ports = (0..<8).map { _ in UInt16.random(in: 49152...65535) }
        case "codex": ports = [1455, 1457]
        case "gemini": ports = [51121]
        default: throw LlmuxError.invalidResponse
        }
        for candidate in ports {
            try Task.checkCancellation()
            if let receiver = try? RemoteCallbackReceiver(candidate) { return receiver }
        }
        throw LlmuxError.callbackUnavailable
    }

    private init(_ candidate: UInt16) throws {
        let (v4, assigned) = try Self.listen(on: candidate, family: AF_INET)
        let v6: Int32
        do {
            guard assigned == candidate else { throw LlmuxError.callbackUnavailable }
            (v6, _) = try Self.listen(on: assigned, family: AF_INET6)
        } catch {
            Darwin.close(v4)
            throw error
        }
        port = assigned
        for fd in [v4, v6] {
            let source = Self.watch(fd) { [weak self] in self?.accept(fd) }
            listeners.append(source)
            source.resume()
        }
    }

    nonisolated static func listen(on port: UInt16, family: Int32) throws -> (Int32, UInt16) {
        let fd = socket(family, SOCK_STREAM, 0)
        guard fd >= 0 else { throw LlmuxError.callbackUnavailable }
        var acquired = false
        defer { if !acquired { Darwin.close(fd) } }
        var yes: Int32 = 1
        let size = socklen_t(MemoryLayout<Int32>.size)
        guard fcntl(fd, F_SETFL, O_NONBLOCK) != -1, fcntl(fd, F_SETFD, FD_CLOEXEC) != -1,
              setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &yes, size) == 0
        else { throw LlmuxError.callbackUnavailable }
        func bindAddress<T>(_ address: inout T) -> Bool {
            var n = socklen_t(MemoryLayout<T>.size)
            return withUnsafeMutablePointer(to: &address) {
                $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    Darwin.bind(fd, $0, n) == 0 && Darwin.listen(fd, 8) == 0 && getsockname(fd, $0, &n) == 0
                }
            }
        }
        if family == AF_INET {
            var a = sockaddr_in()
            a.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
            a.sin_family = sa_family_t(AF_INET)
            a.sin_addr.s_addr = INADDR_LOOPBACK.bigEndian
            a.sin_port = port.bigEndian
            guard bindAddress(&a) else { throw LlmuxError.callbackUnavailable }
            acquired = true
            return (fd, UInt16(bigEndian: a.sin_port))
        }
        var a = sockaddr_in6()
        a.sin6_len = UInt8(MemoryLayout<sockaddr_in6>.size)
        a.sin6_family = sa_family_t(AF_INET6)
        a.sin6_addr = in6addr_loopback
        a.sin6_port = port.bigEndian
        guard setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &yes, size) == 0,
              bindAddress(&a) else { throw LlmuxError.callbackUnavailable }
        acquired = true
        return (fd, UInt16(bigEndian: a.sin6_port))
    }

    private static func watch(_ fd: Int32, handler: @escaping @MainActor () -> Void) -> DispatchSourceRead {
        let source = DispatchSource.makeReadSource(fileDescriptor: fd, queue: .main)
        source.setEventHandler { MainActor.assumeIsolated { handler() } }
        source.setCancelHandler { Darwin.close(fd) }
        return source
    }

    private func accept(_ listener: Int32) {
        guard !closed else { return }
        let fd = Darwin.accept(listener, nil, nil)
        guard fd >= 0 else { return }
        var yes: Int32 = 1
        guard result != nil, clients.count < 8,
              fcntl(fd, F_SETFL, O_NONBLOCK) != -1, fcntl(fd, F_SETFD, FD_CLOEXEC) != -1,
              setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &yes, socklen_t(MemoryLayout<Int32>.size)) == 0
        else { Darwin.close(fd); return }
        let source = Self.watch(fd) { [weak self] in self?.read(fd) }
        let client = Client(source: source)
        clients[fd] = client
        source.setCancelHandler { Darwin.close(fd) }
        source.resume()
        DispatchQueue.main.asyncAfter(deadline: .now() + 5) { [weak self] in
            // A delayed timeout must never close a reused socket descriptor.
            guard self?.clients[fd]?.id == client.id else { return }
            self?.finishClient(fd)
        }
    }

    func receive(_ flow: RemoteAuthorization, timeout: TimeInterval = 300, response: Response = .islands, open: @MainActor (URL) -> Bool) async throws -> String {
        try Task.checkCancellation()
        guard !closed, self.flow == nil, flow.port == port else { throw LlmuxError.invalidResponse }
        self.flow = flow
        responseMode = response
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                result = continuation
                if !open(flow.url) { finish(.failure(LlmuxError.browserUnavailable)); return }
                DispatchQueue.main.asyncAfter(deadline: .now() + timeout) { [weak self] in
                    self?.finish(.failure(URLError(.timedOut)))
                }
            }
        } onCancel: {
            Task { @MainActor in self.close() }
        }
    }

    func close() { finish(.failure(CancellationError())) }

    private func read(_ fd: Int32) {
        guard let flow, result != nil, var client = clients[fd], client.output == nil else { return }
        var bytes = [UInt8](repeating: 0, count: 16384 - client.bytes.count)
        let n = Darwin.recv(fd, &bytes, bytes.count, 0)
        if n < 0 && (errno == EAGAIN || errno == EINTR) { return }
        guard n > 0 else { finishClient(fd); return }
        client.bytes.append(contentsOf: bytes.prefix(n))
        guard let end = client.bytes.range(of: Data("\r\n\r\n".utf8)) else {
            if client.bytes.count >= 16384 { finishClient(fd) }
            else { clients[fd] = client }
            return
        }
        let callback = String(data: client.bytes[..<end.upperBound], encoding: .utf8).flatMap(flow.callback)
        client.callback = callback
        client.output = Self.response(callback, mode: responseMode)
        client.source.setEventHandler {}
        clients[fd] = client
        write(fd)
    }

    private static func response(_ callback: RemoteAuthorization.BrowserReturn?, mode: Response) -> Data {
        let status = callback == nil ? "400 Bad Request" : "200 OK"
        let isPopup = mode == .webPopup && callback != nil
        let message: String
        if isPopup {
            message = "<!doctype html><html><head><meta charset=\"utf-8\"><title>Returning to llmux</title>"
                + "</head><body><p>Sign-in received. The account screen will show the result.</p>"
                + "<script>\(webPopupScript)</script></body></html>"
        } else {
            message = callback == nil ? "Invalid sign-in return." : "Return to llmux Islands to check your sign-in."
        }
        let contentType = isPopup ? "text/html" : "text/plain"
        let policy = "default-src 'none'; script-src 'sha256-ooRbP+d6dMdafq18k+rSUyif/a9cvKxkekNXU5XIV/c='; "
            + "base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
        return Data(("HTTP/1.1 \(status)\r\nContent-Type: \(contentType); charset=utf-8\r\n"
            + "Cache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\n"
            + "Content-Security-Policy: \(policy)\r\nConnection: close\r\n"
            + "Content-Length: \(message.utf8.count)\r\n\r\n" + message).utf8)
    }

    /// Preserve the complete small acknowledgment even if a nonblocking
    /// write is partial. A bounded client timeout still releases the socket.
    private func write(_ fd: Int32) {
        guard var client = clients[fd], let output = client.output else { return }
        let n = output.withUnsafeBytes { bytes in
            Darwin.send(fd, bytes.baseAddress?.advanced(by: client.written), output.count - client.written, 0)
        }
        if n > 0 { client.written += n }
        if client.written == output.count || (n <= 0 && errno != EAGAIN && errno != EINTR) {
            clients[fd] = client
            finishClient(fd)
            return
        }
        if client.writer == nil {
            let writer = DispatchSource.makeWriteSource(fileDescriptor: fd, queue: .main)
            writer.setEventHandler { [weak self] in MainActor.assumeIsolated { self?.write(fd) } }
            client.writer = writer
            clients[fd] = client
            writer.resume()
        } else { clients[fd] = client }
    }

    private func finishClient(_ fd: Int32) {
        guard let client = clients.removeValue(forKey: fd) else { return }
        client.writer?.cancel()
        client.source.cancel()
        switch client.callback {
        case .authorized(let url): finish(.success(url))
        case .declined: finish(.failure(LlmuxError.signInDeclined))
        case .failed: finish(.failure(LlmuxError.providerUnavailable))
        case nil: break
        }
    }

    private func finish(_ outcome: Result<String, Error>) {
        guard !closed else { return }
        closed = true
        flow = nil
        listeners.forEach { $0.cancel() }
        listeners.removeAll()
        let pending = result
        result = nil
        clients.values.forEach { $0.writer?.cancel(); $0.source.cancel() }
        clients.removeAll()
        pending?.resume(with: outcome)
    }
}
