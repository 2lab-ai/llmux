import Foundation
import XCTest
import Darwin

final class RemoteSubscriptionTests: XCTestCase {
    private let nonce = String(repeating: "b", count: 43)
    private func link(_ provider: String, _ redirect: String, extra: String = "") -> String {
        let base = ["claude": "https://claude.ai/oauth/authorize",
                    "codex": "https://auth.openai.com/oauth/authorize",
                    "gemini": "https://accounts.google.com/o/oauth2/v2/auth"][provider]!
        let additions = [
            "claude": "code=true",
            "codex": "originator=codex_cli_rs&id_token_add_organizations=true&codex_cli_simplified_flow=true",
            "gemini": "access_type=offline&prompt=consent"
        ]
        let clients = [
            "claude": "9d1c250a-e61b-44d9-88ed-5944d1962f5e",
            "codex": "app_EMoamEEZ73f0CkXaXp7hrann",
            "gemini": "test-client-id",
        ]
        let scopes = [
            "claude": "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload",
            "codex": "openid profile email offline_access api.connectors.read api.connectors.invoke",
            "gemini": "https://www.googleapis.com/auth/cloud-platform https://www.googleapis.com/auth/userinfo.email https://www.googleapis.com/auth/userinfo.profile https://www.googleapis.com/auth/cclog https://www.googleapis.com/auth/experimentsandconfigs",
        ]
        let scope = scopes[provider]!.addingPercentEncoding(withAllowedCharacters: .alphanumerics)!
        let query = "?response_type=code&client_id=" + clients[provider]! + "&scope=" + scope + "&" + additions[provider]!
        return base + query + "&redirect_uri=" +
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
            let failed = denial.replacingOccurrences(of: "access_denied", with: "temporarily_unavailable")
            XCTAssertEqual(flow.callback(failed), .failed)
            XCTAssertNil(flow.callback(failed.replacingOccurrences(of: nonce, with: "old")))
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
            for altered in [
                raw.replacingOccurrences(of: "&scope=", with: "&scope=drive%20"),
                raw.replacingOccurrences(of: "&scope=", with: "&another="),
                raw + "&scope=drive"
            ] { XCTAssertThrowsError(try RemoteAuthorization(provider: provider, raw: altered)) }
            let field = provider == "gemini" ? "&prompt=" : "&client_id="
            XCTAssertThrowsError(try RemoteAuthorization(provider:provider,raw:raw.replacingOccurrences(of:field,with:field+"changed")))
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
        let result = try await receiver.receive(flow, timeout: 5) { url in
            XCTAssertEqual(url, flow.url)
            for family in [AF_INET, AF_INET6] {
                if let (fd, _) = try? RemoteCallbackReceiver.listen(on: port, family: family) {
                    Darwin.close(fd)
                    XCTFail("The browser opened before both loopback addresses were reserved")
                }
            }
            client = Task {
                let session = URLSession(configuration: .ephemeral)
                defer { session.invalidateAndCancel() }
                let other = String(repeating: "c", count: 43)
                for (link, expected) in [(base + "?code=ignored&state=" + other, 400),
                                         (base + "?error=access_denied&state=" + other, 400),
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
            try await receiver.receive(flow, timeout: 5) { _ in opened.fulfill(); return true }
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
        func canBind(_ family: Int32) -> Bool {
            guard let (fd, bound) = try? RemoteCallbackReceiver.listen(on: port, family: family) else { return false }
            Darwin.close(fd)
            return bound == port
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
        var client: Task<Void, Error>?
        do {
            _ = try await receiver.receive(flow, timeout: 5) { _ in
                client = Task {
                    var request = URLRequest(url: denied)
                    request.timeoutInterval = 3
                    let (_, response) = try await URLSession.shared.data(for: request)
                    XCTAssertEqual((response as? HTTPURLResponse)?.statusCode, 200)
                }
                return true
            }
            XCTFail("denial unexpectedly forwarded")
        } catch LlmuxError.signInDeclined {}
        try await client?.value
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
