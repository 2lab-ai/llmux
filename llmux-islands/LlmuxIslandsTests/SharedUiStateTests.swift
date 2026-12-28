import XCTest

final class SharedUiStateTests: XCTestCase {
    func testCoreConfigurationCarriesStartupPlatformPreferencesWithoutSecrets() throws {
        let configuration = SharedUiCoreConfiguration(
            endpointDisplay: "https://daemon.example.com:4567",
            remote: true,
            authenticated: true,
            apiKeyConfigured: true,
            selectedScreenID: "display-42",
            soundID: "glass",
            showFableWeekly: false,
            presentation: "regular"
        )
        let data = try JSONEncoder().encode(configuration)
        let root = try XCTUnwrap(try JSONSerialization.jsonObject(with: data) as? [String: Any])
        let platform = try XCTUnwrap(root["platform"] as? [String: Any])
        let connection = try XCTUnwrap(root["connection"] as? [String: Any])

        XCTAssertEqual(platform["selected_screen_id"] as? String, "display-42")
        XCTAssertEqual(platform["sound_id"] as? String, "glass")
        XCTAssertEqual(platform["show_fable_weekly"] as? Bool, false)
        XCTAssertEqual(connection["api_key_configured"] as? Bool, true)
        XCTAssertNil(connection["api_key"])
    }

    func testCanonicalStateCarriesOpaqueAccountsAnalyticsAndBothReceiptKinds() throws {
        let state = try JSONDecoder().decode(SharedUiState.self, from: Data(Self.fixture.utf8))

        XCTAssertEqual(state.schemaVersion, 1)
        XCTAssertEqual(state.revision, 9)
        XCTAssertTrue(state.window.open)
        XCTAssertEqual(state.window.contentHeight, 420)
        XCTAssertEqual(state.navigation, .statistics)
        XCTAssertTrue(state.connection.remote)
        XCTAssertEqual(state.usage.accounts.first?.id, "account-handle-7")
        XCTAssertEqual(state.usage.accounts.first?.displayName, "acc…ample.com")
        XCTAssertEqual(state.usage.currentByGroup["claude"], "account-handle-7")
        XCTAssertEqual(state.statistics.overview.requests, 12)
        XCTAssertEqual(state.statistics.activityReceipts.first?.receiptId, "request:1:POST:/v1/messages:200")
        XCTAssertEqual(state.statistics.activityReceipts.first?.path, "/v1/messages")
        XCTAssertEqual(state.statistics.activityReceipts.first?.tenant, "k-t1")
        XCTAssertEqual(state.statistics.activityReceipts.first?.clientName, "Z (U0TESTUSER1)")
        XCTAssertEqual(state.verificationReceipts.first?.operation, "pause_account")
        XCTAssertEqual(state.verificationReceipts.first?.outcome, "succeeded")
        XCTAssertTrue(state.settings.emailAnonymous)
        XCTAssertTrue(state.settings.apiKeyConfigured)
        XCTAssertEqual(state.settings.soundID, "chime")
        XCTAssertEqual(state.settings.screens.first?.id, "screen-1")
        XCTAssertFalse(state.settings.capabilities.tray.available)
        XCTAssertEqual(state.settings.events.first?.id, "launch")
    }

    func testDemoTileMasksOnlyTheLabelAndKeepsTheOriginalSelection() throws {
        let state = try JSONDecoder().decode(SharedUiState.self, from: Data(Self.fixture.utf8))
        let account = try XCTUnwrap(state.usage.accounts.first)
        let connection = UUID()
        let live = account.usageTile(connection: connection, demoIndex: nil)
        let demo = account.usageTile(connection: connection, demoIndex: 2)
        XCTAssertEqual(live.label, account.displayName)
        XCTAssertNil(live.email, "The display label is already masked and has no @ sign")
        XCTAssertEqual(demo.label, "demo-3@example.com")
        XCTAssertEqual(demo.email, demo.label)
        XCTAssertEqual(demo.id, account.id)
        XCTAssertEqual(demo.selection, AccountSelection(
            handle: account.id, label: demo.label, revision: account.revision, connection: connection
        ))
        XCTAssertEqual(demo.usage?.sevenDayPercent, 25)
        XCTAssertEqual(demo.usage?.sevenDayReset, Date(timeIntervalSince1970: 3600))
        XCTAssertNil(demo.usage?.fableWeeklyPercent)
        XCTAssertNil(demo.errorMessage)
    }

    func testTileKeepsSeparateResetsAndOnlyWarnsForVisibleConstrainingFable() throws {
        let json = #"""
        {
          "id": "opaque", "revision": "rev1", "display_name": "seat", "provider": "claude",
          "current": true, "paused": true, "healthy": true, "status": "ready", "in_flight": 2,
          "pool": "key:k-a", "pool_label": "a", "pool_until_ms": 7200500,
          "token_expiry": {"state":"valid", "expires_at_ms":9000000, "countdown_text":"2h 30m"},
          "warning_level": "normal", "gauges": [
            {"kind":"seven_day", "available":true, "used_fraction":0, "remaining_fraction":1,
             "resets_at":3600000, "constraining":false},
            {"kind":"fable_weekly", "available":true, "used_fraction":0.5, "remaining_fraction":0.5,
             "resets_at":7200500, "constraining":true}
          ]
        }
        """#
        let account = try JSONDecoder().decode(SharedAccountTile.self, from: Data(json.utf8))
        let tile = account.usageTile(connection: UUID(), demoIndex: 0)
        XCTAssertEqual(tile.selection.revision, "rev1")
        XCTAssertTrue(tile.paused && tile.current)
        XCTAssertEqual(tile.inFlight, 2)
        XCTAssertEqual(tile.pool, "key:k-a")
        XCTAssertEqual(tile.poolLabel, "a")
        XCTAssertEqual(tile.poolUntil, Date(timeIntervalSince1970: 7200.5))
        XCTAssertEqual(tile.tokenRefresh?.expiresAt, Date(timeIntervalSince1970: 9000))
        let usage = try XCTUnwrap(tile.usage)
        XCTAssertEqual(usage.sevenDayPercent, 0)
        XCTAssertEqual(usage.sevenDayReset, Date(timeIntervalSince1970: 3600))
        XCTAssertEqual(usage.fableWeeklyPercent, 50)
        XCTAssertEqual(usage.fableWeeklyReset, Date(timeIntervalSince1970: 7200.5))
        XCTAssertTrue(CompactUsageGauges.warning(usage, showFable: true))
        XCTAssertFalse(CompactUsageGauges.warning(usage, showFable: false))
    }

    func testUnavailableTileSuppressesStaleQuotasAndRetainsTheDaemonDiagnostic() throws {
        let offline = Self.fixture
            .replacingOccurrences(of: #""healthy": true"#, with: #""healthy": false"#)
            .replacingOccurrences(of: #""status": "ready""#, with: #""status": "auth_failed""#)
        let reasons: [(String, String?)] = [
            ("null", "auth_failed"), (#"" Login required ""#, "Login required"), (#"" ""#, nil)
        ]
        for (reason, expected) in reasons {
            let json = offline.replacingOccurrences(of: #""blocked_reason": null"#, with: "\"blocked_reason\": \(reason)")
            let state = try JSONDecoder().decode(SharedUiState.self, from: Data(json.utf8))
            let account = try XCTUnwrap(state.usage.accounts.first)
            XCTAssertNotNil(account.gauge(.sevenDay))
            let tile = account.usageTile(connection: UUID(), demoIndex: nil)
            XCTAssertFalse(tile.healthy)
            XCTAssertNil(tile.usage)
            XCTAssertEqual(tile.errorMessage, expected)
        }
    }

    func testActivityReceiptWithoutTenantFieldsDecodesNil() throws {
        // Older core states never wrote tenant/client_name (activity
        // client-name) — absent keys decode nil, never a parse error.
        let json = #"{"receipt_id":"request:1:POST:/p:200","kind":"request","occurred_at_ms":1,"status":200,"method":"POST","path":"/p","account_display":null,"provider":null,"model":null,"effort":null,"fast":false,"tokens":null,"cache":null,"cost_usd":null,"duration_ms":10,"elapsed_ms":null,"message":null,"error":false}"#
        let receipt = try JSONDecoder().decode(SharedActivityReceipt.self, from: Data(json.utf8))
        XCTAssertNil(receipt.tenant)
        XCTAssertNil(receipt.clientName)
    }

    func testGeminiAccountsReceiptsAndInFlightDecodeAsTheGeminiProvider() throws {
        // A strict `SharedProvider` decode: an unrecognized provider would
        // reject the whole canonical state, so gemini must be a known case.
        let gemini = Self.fixture
            .replacingOccurrences(of: #""provider": "claude""#, with: #""provider": "gemini""#)
            .replacingOccurrences(
                of: #""provider_in_flight": {"claude": 1}"#,
                with: #""provider_in_flight": {"claude": 1, "gemini": 2}"#
            )
        let state = try JSONDecoder().decode(SharedUiState.self, from: Data(gemini.utf8))

        XCTAssertEqual(state.usage.accounts.first?.provider, .gemini)
        XCTAssertEqual(state.statistics.activityReceipts.first?.provider, .gemini)
        XCTAssertEqual(state.usage.providerInFlight["gemini"], 2)
        XCTAssertEqual(state.window.providerInFlight["gemini"], 2)
    }

    func testStateWithoutPoolsDecodesAsGlobalWithNoKeys() throws {
        // A core state from before pools has no tile pool fields and no keys.
        let state = try JSONDecoder().decode(SharedUiState.self, from: Data(Self.fixture.utf8))
        XCTAssertTrue(state.usage.keys.isEmpty)
        XCTAssertNil(state.usage.accounts.first?.pool)
        XCTAssertNil(state.usage.accounts.first?.poolUntilMs)
    }

    func testPoolFieldsAndKeysDecode() throws {
        let pooled = Self.fixture
            .replacingOccurrences(
                of: #""busy_action": null"#,
                with: #""busy_action": null, "pool": "key:k-0000000z", "pool_label": "Z", "pool_until_ms": 1797033600000"#
            )
            .replacingOccurrences(
                of: #""login": {"phase": "idle"}"#,
                with: #""login": {"phase": "idle"}, "keys": [{"id": "k-0000000z", "name": "Z"}]"#
            )
        let state = try JSONDecoder().decode(SharedUiState.self, from: Data(pooled.utf8))
        XCTAssertEqual(state.usage.keys, [SharedKeyOption(id: "k-0000000z", name: "Z")])
        let account = try XCTUnwrap(state.usage.accounts.first)
        XCTAssertEqual(account.pool, "key:k-0000000z")
        XCTAssertEqual(account.poolLabel, "Z")
        XCTAssertEqual(account.poolUntilMs, 1_797_033_600_000)
    }

    func testUnknownSchemaVersionIsRejected() {
        let incompatible = Self.fixture.replacingOccurrences(
            of: #""schema_version": 1"#,
            with: #""schema_version": 2"#
        )
        XCTAssertThrowsError(try JSONDecoder().decode(SharedUiState.self, from: Data(incompatible.utf8)))
    }

    private static let fixture = #"""
    {
      "schema_version": 1,
      "revision": 9,
      "lifecycle": "ready",
      "window": {
        "open": true,
        "open_reason": "click",
        "selected_screen_id": "screen-1",
        "presentation": "regular",
        "width": 600,
        "content_height": 420,
        "provider_in_flight": {"claude": 1}
      },
      "navigation": "statistics",
      "connection": {
        "endpoint_display": "https://llmux.example:3456",
        "remote": true,
        "authenticated": true,
        "daemon_version": "llmux 0.2.16",
        "last_success_ms": 2000,
        "retry_at_ms": null,
        "error": null
      },
      "usage": {
        "accounts": [{
          "id": "account-handle-7",
          "display_name": "acc…ample.com",
          "provider": "claude",
          "current": true,
          "paused": false,
          "healthy": true,
          "status": "ready",
          "blocked_reason": null,
          "in_flight": 1,
          "gauges": [{
            "kind": "seven_day",
            "available": true,
            "used_fraction": 0.25,
            "remaining_fraction": 0.75,
            "resets_at": 3600000,
            "reset_text": "1h 0m",
            "constraining": false
          }],
          "warning_level": "normal",
          "busy_action": null
        }],
        "current_by_group": {"claude": "account-handle-7"},
        "provider_in_flight": {"claude": 1},
        "login": {"phase": "idle"}
      },
      "statistics": {
        "overview": {
          "requests": 12, "ok": 11, "errors": 1,
          "tokens_in": 100, "tokens_out": 25,
          "rpm_5m": 1.5, "in_flight": 1, "cost_usd": 0.42
        },
        "models": [],
        "clients": [],
        "health": [],
        "heatmaps": [],
        "activity_receipts": [{
          "receipt_id": "request:1:POST:/v1/messages:200",
          "kind": "request",
          "occurred_at_ms": 1,
          "status": 200,
          "method": "POST",
          "path": "/v1/messages",
          "account_display": "acc…ample.com",
          "provider": "claude",
          "model": "claude-sonnet",
          "effort": null,
          "fast": false,
          "tokens": {"input": 2, "output": 1},
          "cache": null,
          "cost_usd": 0.01,
          "duration_ms": 10,
          "elapsed_ms": null,
          "message": null,
          "error": false,
          "tenant": "k-t1",
          "client_name": "Z (U0TESTUSER1)"
        }],
        "data_quality": {
          "model_usage": "canonical",
          "windowed": "best effort",
          "cost": "estimate",
          "cache": "unavailable is omitted"
        }
      },
      "settings": {
        "email_anonymous": true,
        "show_fable_weekly": true,
        "api_key_configured": true,
        "sound_id": "chime",
        "screens": [{"id": "screen-1", "label": "Built-in Display", "selected": true}],
        "sounds": [{"id": "chime", "label": "Chime", "selected": true}],
        "events": [{"id": "launch", "from": "202607140000", "to": "202607150000", "content": "Launch"}],
        "autostart": {"enabled": true, "available": true},
        "maintenance": {
          "channel": "stable",
          "version": "llmux 0.2.16",
          "islands_version": "0.2.3",
          "latest_version": null,
          "update_available": false,
          "install_owner": "homebrew",
          "license": "MIT",
          "source_url": "https://github.com/2lab-ai/llmux",
          "instructions": null
        },
        "capabilities": {
          "presentation": "regular",
          "remote": true,
          "layer_shell": {"available": false, "reason": "macOS regular window"},
          "tray": {"available": false, "reason": "not used by notch shell"},
          "notifications": {"available": true, "reason": "native notifications"}
        }
      },
      "notices": [],
      "verification_receipts": [{
        "id": "pause-1",
        "operation": "pause_account",
        "target_display": "acc…ample.com",
        "started_at_ms": 100,
        "finished_at_ms": 150,
        "outcome": "succeeded",
        "message": "account paused"
      }],
      "future_field": "ignored"
    }
    """#
}
