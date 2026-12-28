import Foundation
import XCTest
import CryptoKit
import Darwin

final class WebLoginRelayTests: XCTestCase {
    private let ticket = String(repeating: "a", count: 43)
    private func link(_ origin: String = "https://console.example.test") -> String {
        var url = URLComponents()
        url.scheme = "llmux-islands"
        url.host = "web-login"
        url.queryItems = [URLQueryItem(name: "origin", value: origin), URLQueryItem(name: "ticket", value: ticket)]
        return url.string!
    }

    func testDeepLinkAdmitsOnlyOneBoundedAttemptForAnHTTPSOrigin() throws {
        let request = try WebLoginRequest(raw: link())
        XCTAssertEqual(request.origin, "https://console.example.test")
        XCTAssertEqual(request.ticket, ticket)
        XCTAssertEqual(try WebLoginRequest(raw: link("https://console.example.test:8443")).origin,
                       "https://console.example.test:8443")
        for raw in [
            link().replacingOccurrences(of: "llmux-islands:", with: "https:"),
            link().replacingOccurrences(of: "//web-login?", with: "//other?"),
            link().replacingOccurrences(of: "//web-login?", with: "//web-login/path?"),
            link().replacingOccurrences(of: "//web-login?", with: "//web-login/?"),
            link().replacingOccurrences(of: "//web-login?", with: "//user@web-login?"),
            link().replacingOccurrences(of: "//web-login?", with: "//web-login:443?"),
            link() + "#fragment", link() + "&extra=1", link() + "&ticket=" + ticket,
            link() + "&origin=https%3A%2F%2Fother.test", link() + "&ticket=%GG",
            link().replacingOccurrences(of: ticket, with: String(ticket.dropLast())),
            link().replacingOccurrences(of: ticket, with: ticket + "a"),
            link().replacingOccurrences(of: ticket, with: String(repeating: "+", count: 43)),
            link().replacingOccurrences(of: "&ticket=", with: "&other="),
            link().replacingOccurrences(of: ticket, with: "%"),
            link() + String(repeating: "a", count: 2048)
        ] { XCTAssertThrowsError(try WebLoginRequest(raw: raw), raw) }
    }

    func testOriginCannotHideCredentialsOrAnotherDestination() {
        for origin in ["http://console.example.test", "https://user@console.example.test",
                       "https://user:pass@console.example.test", "https://console.example.test/",
                       "https://console.example.test/path", "https://console.example.test?x=1",
                       "https://console.example.test#fragment", "https://console.example.test:0",
                       "https://console.example.test:65536", "https://console.example.test\\@other.test",
                       "https://console.example.test\n", "https://", "file:///tmp/login"] {
            XCTAssertThrowsError(try WebLoginRequest(raw: link(origin)), origin)
        }
    }

    func testConsentIsSkippedOnlyForTheSameSavedHTTPSOrigin() throws {
        let request = try WebLoginRequest(raw: link())
        XCTAssertFalse(request.needsConsent(configuredEndpoint: "https://console.example.test"))
        XCTAssertFalse(request.needsConsent(configuredEndpoint: "https://console.example.test:443/"))
        for endpoint in [nil, "http://127.0.0.1:3456", "https://other.test",
                         "https://console.example.test:8443", "https://console.example.test/path",
                         "https://console.example.test@other.test"] {
            XCTAssertTrue(request.needsConsent(configuredEndpoint: endpoint))
        }
    }
    @MainActor
    func testReadyPublishesOnlyAfterReceiverIsArmedAndPopupContainsNoSecrets() async throws {
        let request = try WebLoginRequest(raw: link())
        let server = RelayFixture(scenario: .returnImmediately)
        let attempt = WebLoginRelayAttempt(request: request, transport: server, pollInterval: 10_000_000)
        try await attempt.run()
        let output = try await server.browserResult()
        XCTAssertEqual(output.statusCode, 200)
        XCTAssertEqual(output.headers["content-type"], "text/html; charset=utf-8")
        XCTAssertEqual(output.headers["cache-control"], "no-store")
        XCTAssertEqual(output.headers["referrer-policy"], "no-referrer")
        XCTAssertEqual(output.headers["x-content-type-options"], "nosniff")
        XCTAssertTrue(output.headers["content-security-policy"]?.contains("default-src 'none'") == true)
        let script = "try{history.replaceState(null,'','/callback');}catch{}window.close();"
        let hash = Data(SHA256.hash(data: Data(script.utf8))).base64EncodedString()
        XCTAssertTrue(output.headers["content-security-policy"]?.contains("'sha256-\(hash)'") == true)
        XCTAssertEqual(Int(output.headers["content-length"] ?? ""), output.data.count)
        let html = String(decoding: output.data, as: UTF8.self)
        XCTAssertTrue(html.contains("<script>\(script)</script>"))
        for secret in ["synthetic", ticket, RelayFixture.nonce, RelayFixture.token] {
            XCTAssertFalse(html.contains(secret))
        }
        let record = await server.record()
        assertCompletedRelay(record.calls)
        XCTAssertEqual(record.callback, "http://localhost:\(record.port)/callback?code=synthetic&state=" + RelayFixture.nonce)
        try await assertReleased(record.port)
    }

    @MainActor
    func testReturnAfterPollStillCompletesExactlyOnce() async throws {
        let server = RelayFixture(scenario: .returnOnPoll)
        let attempt = WebLoginRelayAttempt(request: try WebLoginRequest(raw: link()), transport: server,
                                          pollInterval: 10_000_000)
        try await attempt.run()
        let output = try await server.browserResult()
        XCTAssertEqual(output.statusCode, 200)
        let record = await server.record()
        assertCompletedRelay(record.calls)
        XCTAssertTrue(record.calls.contains("status"))
        try await assertReleased(record.port)
    }

    @MainActor
    func testWrongStateCannotConsumeTheLiveWebAttempt() async throws {
        let server = RelayFixture(scenario: .wrongStateThenReturn)
        let attempt = WebLoginRelayAttempt(request: try WebLoginRequest(raw: link()), transport: server,
                                          pollInterval: 10_000_000)
        try await attempt.run()
        _ = try await server.browserResult()
        let record = await server.record()
        XCTAssertEqual(record.rejectedStatus, 400)
        XCTAssertEqual(record.calls.filter { $0 == "complete" }.count, 1)
        XCTAssertFalse(record.calls.contains("cancel-token"))
        try await assertReleased(record.port)
    }

    @MainActor
    func testWebCancellationReleasesBothAddressesWithoutForwarding() async throws {
        let server = RelayFixture(scenario: .expired)
        let attempt = WebLoginRelayAttempt(request: try WebLoginRequest(raw: link()), transport: server,
                                          pollInterval: 10_000_000)
        do { try await attempt.run(); XCTFail("Expired attempt accepted") }
        catch WebLoginError.ended {}
        let record = await server.record()
        XCTAssertFalse(record.calls.contains("complete"))
        XCTAssertEqual(record.calls.last, "cancel-token")
        try await assertReleased(record.port)
    }

    @MainActor
    func testNativeCancellationReleasesListenerAndRevokesOnlyThisAttempt() async throws {
        let ready = expectation(description: "receiver armed")
        let server = RelayFixture(scenario: .pending, ready: ready)
        let attempt = WebLoginRelayAttempt(request: try WebLoginRequest(raw: link()), transport: server)
        let task = Task { try await attempt.run() }
        await fulfillment(of: [ready], timeout: 5)
        task.cancel()
        attempt.stop()
        do { try await task.value; XCTFail("Cancelled attempt accepted") }
        catch is CancellationError {}
        let record = await server.record()
        XCTAssertEqual(record.calls.last, "cancel-token")
        XCTAssertFalse(record.calls.contains("complete"))
        try await assertReleased(record.port)
    }

    @MainActor
    func testMismatchedChallengeNeverPublishesAndTimeoutClosesListener() async throws {
        for scenario in [RelayFixture.Scenario.wrongPort, .shortTimeout, .invalidToken] {
            let server = RelayFixture(scenario: scenario)
            let attempt = WebLoginRelayAttempt(request: try WebLoginRequest(raw: link()), transport: server,
                                              pollInterval: 10_000_000)
            do { try await attempt.run(); XCTFail("Invalid/expired challenge accepted") } catch {}
            let record = await server.record()
            XCTAssertFalse(record.calls.contains("complete"))
            if scenario != .shortTimeout { XCTAssertFalse(record.calls.contains("ready")) }
            XCTAssertEqual(record.calls.last, scenario == .invalidToken ? "cancel-ticket" : "cancel-token")
            try await assertReleased(record.port)
        }
    }

    @MainActor
    func testLostCompleteResponseDoesNotRevokeCallbackOwnedByTheWebSession() async throws {
        let server = RelayFixture(scenario: .lostCompleteResponse)
        let attempt = WebLoginRelayAttempt(request: try WebLoginRequest(raw: link()), transport: server)
        try await attempt.run()
        _ = try await server.browserResult()
        let record = await server.record()
        assertCompletedRelay(record.calls)
        try await assertReleased(record.port)
    }

    func testTransportUsesOnlyPinnedOriginAndNoAmbientCredentials() async throws {
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [RelayURLProtocol.self]
        config.httpAdditionalHeaders = ["Authorization": "PRIVATE", "Cookie": "PRIVATE", "x-api-key": "PRIVATE"]
        RelayURLProtocol.handle { request in
            XCTAssertEqual(request.url?.absoluteString, "https://console.example.test/api/islands-login/ready")
            XCTAssertEqual(request.httpMethod, "POST")
            for header in ["Authorization", "Cookie", "x-api-key", "Origin"] {
                XCTAssertNil(request.value(forHTTPHeaderField: header))
            }
            XCTAssertEqual(request.value(forHTTPHeaderField: "Content-Type"), "application/json")
            return (200, ["Content-Type": "application/json"], Data("{\"ok\":true}".utf8), nil)
        }
        defer { RelayURLProtocol.clear() }
        let transport = try WebLoginTransport(origin: "https://console.example.test", configuration: config)
        try await transport.ready(token: ticket)
        XCTAssertThrowsError(try WebLoginTransport(origin: "http://console.example.test"))
        XCTAssertThrowsError(try WebLoginTransport(origin: "https://console.example.test/api"))
    }

    func testTransportRejectsRedirectStatusWrongOriginAndOversizedJSON() async throws {
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [RelayURLProtocol.self]
        let transport = try WebLoginTransport(origin: "https://console.example.test", configuration: config)
        let cases: [(Int, [String: String], Data, URL?)] = [
            (302, ["Content-Type": "application/json", "Location": "https://other.test"], Data("{}".utf8), nil),
            (200, ["Content-Type": "application/json"], Data("{\"ok\":true}".utf8), URL(string: "https://other.test")),
            (200, ["Content-Type": "text/html"], Data("{\"ok\":true}".utf8), nil),
            (200, ["Content-Type": "application/json"], Data(repeating: 32, count: 16 * 1024 + 1), nil),
            (200, ["Content-Type": "application/json", "Content-Length": "65536"], Data("{}".utf8), nil),
            (200, ["Content-Type": "application/json"], Data("{\"ok\":false}".utf8), nil)
        ]
        defer { RelayURLProtocol.clear() }
        for fixture in cases {
            RelayURLProtocol.handle { _ in fixture }
            do { try await transport.ready(token: ticket); XCTFail("Unsafe response accepted") }
            catch WebLoginError.invalidResponse {}
        }
        RelayURLProtocol.handle { _ in (410, ["Content-Type": "application/json"], Data("{}".utf8), nil) }
        do { try await transport.pending(token: ticket); XCTFail("Expired capability accepted") }
        catch WebLoginError.ended {}
    }

    func testRedirectDelegateRejectsEvenSameOriginRedirects() throws {
        let delegate = WebLoginRedirectPolicy()
        let session = URLSession(configuration: .ephemeral)
        defer { session.invalidateAndCancel() }
        let url = try XCTUnwrap(URL(string: "https://console.example.test/api/islands-login/ready"))
        let task = session.dataTask(with: url)
        let response = try XCTUnwrap(HTTPURLResponse(url: url, statusCode: 307, httpVersion: "HTTP/1.1", headerFields: nil))
        for destination in [url, URL(string: "https://other.test/collect")!] {
            var answered = false
            delegate.urlSession(session, task: task, willPerformHTTPRedirection: response,
                                newRequest: URLRequest(url: destination)) { next in
                answered = true
                XCTAssertNil(next)
            }
            XCTAssertTrue(answered)
        }
    }

    @MainActor
    func testReplacingQueuedAttemptSkipsStaleDestinationPrompt() async throws {
        let prompted = expectation(description: "only the current destination is shown")
        let server = RelayFixture(scenario: .pending)
        var destinations: [String] = []
        let coordinator = WebLoginCoordinator(configuredEndpoint: { nil }, makeTransport: { _ in server },
                                             confirm: { request in
            destinations.append(request.origin)
            prompted.fulfill()
            return false
        }, activate: { _ in })
        defer { coordinator.stop() }
        coordinator.open(link("https://stale.example.test"), returningTo: nil)
        coordinator.open(link("https://current.example.test"), returningTo: nil)
        await fulfillment(of: [prompted], timeout: 5)
        XCTAssertEqual(destinations, ["https://current.example.test"])
        for _ in 0..<10 { await Task.yield() }
        let record = await server.record()
        XCTAssertEqual(record.calls, ["cancel-ticket"])
    }

    @MainActor
    func testLateCleanupCannotStealFocusFromTheNewerAttempt() async throws {
        let cancelling = expectation(description: "old destination cancel is delayed")
        let returned = expectation(description: "current destination returned to its browser")
        let oldServer = RelayFixture(scenario: .pending, cancelStarted: cancelling)
        let currentServer = RelayFixture(scenario: .pending)
        var activations = 0
        let coordinator = WebLoginCoordinator(configuredEndpoint: { nil }, makeTransport: { request in
            request.origin.contains("stale") ? oldServer : currentServer
        }, confirm: { _ in false }, activate: { _ in
            activations += 1
            returned.fulfill()
        })
        defer { coordinator.stop() }
        coordinator.open(link("https://stale.example.test"), returningTo: nil)
        await fulfillment(of: [cancelling], timeout: 5)
        coordinator.open(link("https://current.example.test"), returningTo: nil)
        await fulfillment(of: [returned], timeout: 5)
        await oldServer.releaseCancellation()
        for _ in 0..<20 { await Task.yield() }
        XCTAssertEqual(activations, 1)
    }

    @MainActor
    func testDuplicateDeepLinkKeepsTheAlreadyAttachedAttempt() async throws {
        let ready = expectation(description: "first request attached and armed")
        let server = RelayFixture(scenario: .pending, ready: ready)
        var transports = 0
        let coordinator = WebLoginCoordinator(configuredEndpoint: { "https://console.example.test" },
                                             makeTransport: { _ in transports += 1; return server },
                                             confirm: { _ in XCTFail("saved origin prompted"); return false },
                                             activate: { _ in })
        coordinator.open(link(), returningTo: nil)
        await fulfillment(of: [ready], timeout: 5)
        coordinator.open(link(), returningTo: nil)
        for _ in 0..<10 { await Task.yield() }
        let record = await server.record()
        XCTAssertEqual(transports, 1)
        XCTAssertEqual(record.calls, ["attach", "ready"])
        coordinator.stop()
        try await assertReleased(record.port)
    }

    private func assertCompletedRelay(_ calls: [String], file: StaticString = #filePath, line: UInt = #line) {
        // Polling can run while the loopback browser completes its request.
        XCTAssertEqual(Array(calls.prefix(2)), ["attach", "ready"], file: file, line: line)
        XCTAssertEqual(calls.last, "complete", file: file, line: line)
        XCTAssertTrue(calls.dropFirst(2).dropLast().allSatisfy { $0 == "status" },
                      "Unexpected relay sequence: \(calls)", file: file, line: line)
    }

    private func assertReleased(_ port: UInt16) async throws {
        func canBind(_ family: Int32) -> Bool {
            guard let (fd, bound) = try? RemoteCallbackReceiver.listen(on: port, family: family) else { return false }
            Darwin.close(fd)
            return bound == port
        }
        for _ in 0..<80 {
            if canBind(AF_INET) && canBind(AF_INET6) { return }
            try await Task.sleep(nanoseconds: 25_000_000)
        }
        XCTFail("Web callback listener remained bound")
    }
}

private actor RelayFixture: WebLoginSending {
    enum Scenario { case returnImmediately, returnOnPoll, wrongStateThenReturn, expired, pending, wrongPort, shortTimeout, invalidToken, lostCompleteResponse }
    static let nonce = String(repeating: "b", count: 43)
    static let token = String(repeating: "t", count: 43)
    struct BrowserResult: Sendable { let statusCode: Int; let headers: [String: String]; let data: Data }
    struct Record: Sendable { let calls: [String]; let port: UInt16; let callback: String?; let rejectedStatus: Int? }
    private let scenario: Scenario
    private let readyExpectation: XCTestExpectation?
    private let cancelStarted: XCTestExpectation?
    private var cancelWaiter: CheckedContinuation<Void, Never>?
    private var port: UInt16 = 0
    private var calls: [String] = []
    private var callback: String?
    private var rejectedStatus: Int?
    private var browser: Task<BrowserResult, Error>?

    init(scenario: Scenario, ready: XCTestExpectation? = nil, cancelStarted: XCTestExpectation? = nil) {
        self.scenario = scenario
        readyExpectation = ready
        self.cancelStarted = cancelStarted
    }

    func attach(ticket: String, port: UInt16) async throws -> WebLoginAttachment {
        calls.append("attach")
        self.port = port
        for family in [AF_INET, AF_INET6] {
            if let (fd, _) = try? RemoteCallbackReceiver.listen(on: port, family: family) {
                Darwin.close(fd)
                XCTFail("Attach ran before exclusive socket reservation")
            }
        }
        let redirectPort = scenario == .wrongPort ? (port == 65535 ? port - 1 : port + 1) : port
        var url = URLComponents(string: "https://claude.ai/oauth/authorize")!
        url.queryItems = [
            URLQueryItem(name: "client_id", value: "9d1c250a-e61b-44d9-88ed-5944d1962f5e"),
            URLQueryItem(name: "code", value: "true"), URLQueryItem(name: "response_type", value: "code"),
            URLQueryItem(name: "scope", value: "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload"),
            URLQueryItem(name: "redirect_uri", value: "http://localhost:\(redirectPort)/callback"),
            URLQueryItem(name: "state", value: Self.nonce), URLQueryItem(name: "code_challenge", value: Self.nonce),
            URLQueryItem(name: "code_challenge_method", value: "S256")
        ]
        return WebLoginAttachment(token: scenario == .invalidToken ? "bad" : Self.token,
                                  authorizeURL: url.string!, expiresIn: scenario == .shortTimeout ? 0.05 : 5)
    }
    func ready(token: String) async throws {
        calls.append("ready")
        XCTAssertEqual(token, Self.token)
        readyExpectation?.fulfill()
        if [.returnImmediately, .wrongStateThenReturn, .lostCompleteResponse].contains(scenario) {
            // This request starts at publication, without waiting for the app
            // task to finish ready() or perform an extra scheduling turn.
            browser = Task {
                if scenario == .wrongStateThenReturn {
                    let result = try await get(state: String(repeating: "w", count: 43))
                    rejectedStatus = result.statusCode
                }
                return try await get(state: Self.nonce)
            }
        }
    }
    private func get(state: String) async throws -> BrowserResult {
        let session = URLSession(configuration: .ephemeral)
        defer { session.invalidateAndCancel() }
        let url = URL(string: "http://localhost:\(port)/callback?code=synthetic&state=" + state)!
        var request = URLRequest(url: url)
        request.timeoutInterval = 3
        let (data, response) = try await session.data(for: request)
        let http = try XCTUnwrap(response as? HTTPURLResponse)
        var headers: [String: String] = [:]
        for (key, value) in http.allHeaderFields { headers[String(describing: key).lowercased()] = String(describing: value) }
        return BrowserResult(statusCode: http.statusCode, headers: headers, data: data)
    }
    func pending(token: String) async throws {
        XCTAssertEqual(token, Self.token)
        calls.append("status")
        if scenario == .expired { throw WebLoginError.ended }
        if scenario == .returnOnPoll && browser == nil {
            browser = Task { try await get(state: Self.nonce) }
        }
    }
    func complete(token: String, callback: String) async throws {
        XCTAssertEqual(token, Self.token)
        calls.append("complete")
        self.callback = callback
        if scenario == .lostCompleteResponse { throw URLError(.networkConnectionLost) }
    }
    func cancel(ticket: String?, token: String?) async throws {
        if let token { XCTAssertEqual(token, Self.token); XCTAssertNil(ticket); calls.append("cancel-token") }
        else { XCTAssertNotNil(ticket); calls.append("cancel-ticket") }
        if let cancelStarted {
            await withCheckedContinuation { continuation in
                cancelWaiter = continuation
                cancelStarted.fulfill()
            }
        }
    }
    func releaseCancellation() { cancelWaiter?.resume(); cancelWaiter = nil }
    func browserResult() async throws -> BrowserResult { try await XCTUnwrap(browser).value }
    func record() -> Record { Record(calls: calls, port: port, callback: callback, rejectedStatus: rejectedStatus) }
}

private final class RelayURLProtocol: URLProtocol, @unchecked Sendable {
    typealias Handler = (URLRequest) throws -> (Int, [String: String], Data, URL?)
    private static let lock = NSLock()
    private static var handler: Handler?
    static func handle(_ value: @escaping Handler) { lock.lock(); defer { lock.unlock() }; handler = value }
    static func clear() { lock.lock(); defer { lock.unlock() }; handler = nil }
    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func startLoading() {
        Self.lock.lock()
        let handler = Self.handler
        Self.lock.unlock()
        do {
            let (status, headers, data, overrideURL) = try XCTUnwrap(handler)(request)
            let response = try XCTUnwrap(HTTPURLResponse(url: overrideURL ?? request.url!, statusCode: status,
                                                       httpVersion: "HTTP/1.1", headerFields: headers))
            client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
            client?.urlProtocol(self, didLoad: data)
            client?.urlProtocolDidFinishLoading(self)
        } catch { client?.urlProtocol(self, didFailWithError: error) }
    }
    override func stopLoading() {}
}
