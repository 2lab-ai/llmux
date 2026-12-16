import Foundation
import XCTest
import Darwin

final class RemoteSubscriptionTests: XCTestCase {
    private let nonce = String(repeating: "b", count: 43)
    private func link(_ provider: String, _ redirect: String, extra: String = "") -> String {
        let base = ["claude": "https://claude.ai/oauth/authorize",
                    "codex": "https://auth.openai.com/oauth/authorize",
                    "gemini": "https://accounts.google.com/o/oauth2/v2/auth"][provider]!
        return base + "?response_type=code&client_id=test&redirect_uri=" +
            redirect.addingPercentEncoding(withAllowedCharacters: .alphanumerics)! +
            "&state=" + nonce + "&code_challenge=" + nonce + "&code_challenge_method=S256" + extra
    }

    func testScopedDashboardIsDistinctFromLocalAdmin() throws {
        let original = Data(DashboardFixtures.full.utf8)
        XCTAssertFalse(try LlmuxDashboardWireNormalizer.normalize(original, localEmailAnonymous: false).subscriptionsOnly)
        var object = try XCTUnwrap(try JSONSerialization.jsonObject(with: original) as? [String: Any])
        object["access_role"] = "account_manager"
        let bytes = try JSONSerialization.data(withJSONObject: object)
        XCTAssertTrue(try LlmuxDashboardWireNormalizer.normalize(bytes, localEmailAnonymous: false).subscriptionsOnly)
        object["access_role"] = "unknown"
        XCTAssertThrowsError(try LlmuxDashboardWireNormalizer.normalize(JSONSerialization.data(withJSONObject: object), localEmailAnonymous: false))
    }

    func testProviderAndCallbackMustMatchThePendingAttempt() throws {
        for (provider, address) in [("codex","localhost:1455/auth/callback"),
                                    ("gemini","localhost:51121/oauth-callback"),
                                    ("claude","localhost:49165/callback")] {
            let redirect = "http://" + address
            let raw = link(provider, redirect)
            let flow = try RemoteAuthorization(provider: provider, raw: raw)
            let path = URL(string: redirect)!.path
            let host = address.components(separatedBy: "/")[0]
            let query = "?code=a%2Fb&state=" + nonce
            let header = "GET " + path + query + " HTTP/1.1\r\nHost: " + host + "\r\n\r\n"
            XCTAssertEqual(flow.callback(header), .authorized(redirect + query))
            let denial = header.replacingOccurrences(of: "code=a%2Fb", with: "error=access_denied&error_description=PRIVATE")
            XCTAssertEqual(flow.callback(denial), .declined)
            XCTAssertNil(flow.callback(denial.replacingOccurrences(of: nonce, with: "old")))
            for part in [header.replacingOccurrences(of: nonce, with: "other"),
                         header.replacingOccurrences(of: "Host: localhost", with: "Host: unrelated"),
                         header.replacingOccurrences(of: query, with: query + "&state=second"),
                         header.replacingOccurrences(of: "?code=", with: "?error=denied&code="),
                         header.replacingOccurrences(of: path, with: "/wrong"),
                         header.replacingOccurrences(of: "GET ", with: "POST ")] {
                XCTAssertNil(flow.callback(part))
            }
            XCTAssertThrowsError(try RemoteAuthorization(provider: provider, raw: raw.replacingOccurrences(of: "https://", with: "http://")))
            XCTAssertThrowsError(try RemoteAuthorization(provider: provider, raw: link(provider, "http://untrusted.example/callback")))
            XCTAssertThrowsError(try RemoteAuthorization(provider: provider, raw: raw + "&state=other"))
            XCTAssertThrowsError(try RemoteAuthorization(provider: provider, raw: raw + "&access_token=never"))
        }
    }

    func testRemoteModelOnlyKeyHasActionableFailureWithoutSecret() {
        let e = LlmuxError.http(403, "PRIVATE")
        XCTAssertTrue(e.localizedDescription.lowercased().contains("account manager"))
        XCTAssertFalse(e.localizedDescription.contains("PRIVATE"))
    }

    @MainActor
    func testBrowserReturnIsOneShotAndInvalidRequestsDoNotConsumeTheLogin() async throws {
        let receiver = try await RemoteCallbackReceiver.reserve(provider: "claude")
        let port = receiver.port
        let base = "http://localhost:\(port)/callback"
        let flow = try RemoteAuthorization(provider: "claude", raw: link("claude", base))
        let accepted = base + "?code=synthetic&state=" + nonce
        var client: Task<Void, Error>?
        let result = try await receiver.receive(flow) { url in
            XCTAssertEqual(url, flow.url)
            client = Task {
                let session = URLSession(configuration: .ephemeral)
                defer { session.invalidateAndCancel() }
                for (link, expected) in [(base + "?code=ignored&state=wrong", 400),
                                         (accepted + "&scope=public", 200)] {
                    var request = URLRequest(url: try XCTUnwrap(URL(string: link)))
                    request.timeoutInterval = 3
                    let (data, response) = try await session.data(for: request)
                    XCTAssertEqual((response as? HTTPURLResponse)?.statusCode, expected)
                    let text = String(decoding: data, as: UTF8.self)
                    XCTAssertFalse(text.contains("synthetic"))
                    XCTAssertFalse(text.contains(self.nonce))
                }
            }
            return true
        }
        XCTAssertEqual(result, accepted)
        try await client?.value
        try await assertReleased(port)
    }

    @MainActor
    func testCancellingPendingBrowserLoginClosesTheListener() async throws {
        let receiver = try await RemoteCallbackReceiver.reserve(provider: "claude")
        let base = "http://localhost:\(receiver.port)/callback"
        let flow = try RemoteAuthorization(provider: "claude", raw: link("claude", base))
        let opened = expectation(description: "listening before the browser opens")
        let task = Task {
            try await receiver.receive(flow) { _ in opened.fulfill(); return true }
        }
        await fulfillment(of: [opened], timeout: 5)
        task.cancel()
        do {
            _ = try await task.value
            XCTFail("cancelled listener accepted a callback")
        } catch is CancellationError {}
        try await assertReleased(receiver.port)
    }

    private func assertReleased(_ port: UInt16) async throws {
        // A socket can still be in TIME_WAIT, so allow address reuse but
        // never SO_REUSEPORT. A listening owner will prevent a new listener.
        func canBind(_ family: Int32) -> Bool {
            let fd = socket(family, SOCK_STREAM, 0)
            guard fd >= 0 else { return false }
            defer { Darwin.close(fd) }
            var yes: Int32 = 1
            guard setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &yes, socklen_t(MemoryLayout<Int32>.size)) == 0 else { return false }
            func bindAddress<T>(_ address: inout T) -> Bool {
                let n = socklen_t(MemoryLayout<T>.size)
                return withUnsafePointer(to: &address) {
                    $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                        Darwin.bind(fd, $0, n) == 0 && Darwin.listen(fd, 1) == 0
                    }
                }
            }
            if family == AF_INET {
                var a = sockaddr_in()
                a.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
                a.sin_family = sa_family_t(AF_INET)
                a.sin_addr.s_addr = INADDR_LOOPBACK.bigEndian
                a.sin_port = port.bigEndian
                return bindAddress(&a)
            }
            var a = sockaddr_in6()
            a.sin6_len = UInt8(MemoryLayout<sockaddr_in6>.size)
            a.sin6_family = sa_family_t(AF_INET6)
            a.sin6_addr = in6addr_loopback
            a.sin6_port = port.bigEndian
            return bindAddress(&a)
        }
        for _ in 0..<80 {
            if canBind(AF_INET) && canBind(AF_INET6) { return }
            try await Task.sleep(nanoseconds: 25_000_000)
        }
        XCTFail("A callback listener is still bound")
    }

    @MainActor
    func testDeclineWithTheRightStateClosesBothListeners() async throws {
        let receiver = try await RemoteCallbackReceiver.reserve(provider:"claude")
        let base = "http://localhost:\(receiver.port)/callback"
        let flow = try RemoteAuthorization(provider:"claude",raw:link("claude",base))
        let denied = try XCTUnwrap(URL(string:base+"?error=access_denied&state="+nonce))
        do {
            _ = try await receiver.receive(flow) { _ in
                Task { _ = try? await URLSession.shared.data(from: denied) }
                return true
            }
            XCTFail("denial unexpectedly forwarded")
        } catch LlmuxError.signInDeclined {}
        try await assertReleased(receiver.port)
    }

    func testDeviceApprovalLinksMustBelongToTheProvider() {
        XCTAssertTrue(RemoteAuthorization.validDeviceLink("https://accounts.x.ai/activate"))
        XCTAssertTrue(RemoteAuthorization.validDeviceLink("https://grok.com/activate"))
        for address in ["http://x.ai/a", "https://x.ai.bad.test", "https://user@x.ai/a",
                        "https://example.test", "https://127.0.0.1", "https://x.ai:8443/a"] {
            XCTAssertFalse(RemoteAuthorization.validDeviceLink(address))
        }
    }

    func testConfirmationNeverRetargetsAfterTheDashboardRefreshes() throws {
        let session = UUID()
        let first = AccountSelection(handle:"account-1",label:"seat",revision:nonce,connection:session)
        let selected = first
        let replaced = AccountSelection(handle:first.handle,label:first.label,
                                        revision:String(repeating:"c",count:43),connection:session)
        XCTAssertEqual(try selected.checkedRevision(current:first,delegated:true),nonce)
        XCTAssertThrowsError(try selected.checkedRevision(current:replaced,delegated:true))
        XCTAssertThrowsError(try selected.checkedRevision(current:nil,delegated:true))
        let rebound = AccountSelection(handle:first.handle,label:first.label,revision:nonce,connection:UUID())
        XCTAssertThrowsError(try selected.checkedRevision(current:rebound,delegated:false))
        let legacy = AccountSelection(handle:first.handle,label:first.label,revision:nil,connection:session)
        XCTAssertNil(try legacy.checkedRevision(current:legacy,delegated:false))
        XCTAssertThrowsError(try legacy.checkedRevision(current:legacy,delegated:true))
    }

    func testGatewayTimeoutDefersToPollingWithoutResubmittingTheCode() {
        for code in [408,500,502,503,504] { XCTAssertTrue(LlmuxError.http(code,"").ambiguousLoginResult) }
        for code in [400,403,409,422] { XCTAssertFalse(LlmuxError.http(code,"").ambiguousLoginResult) }
    }
}
