import Foundation
import XCTest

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
            XCTAssertEqual(flow.callback(header), redirect + query)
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
    }

    func testDeviceApprovalLinksMustBelongToTheProvider() {
        XCTAssertTrue(RemoteAuthorization.validDeviceLink("https://accounts.x.ai/activate"))
        XCTAssertTrue(RemoteAuthorization.validDeviceLink("https://grok.com/activate"))
        for address in ["http://x.ai/a", "https://x.ai.bad.test", "https://user@x.ai/a",
                        "https://example.test", "https://127.0.0.1", "https://x.ai:8443/a"] {
            XCTAssertFalse(RemoteAuthorization.validDeviceLink(address))
        }
    }
}
