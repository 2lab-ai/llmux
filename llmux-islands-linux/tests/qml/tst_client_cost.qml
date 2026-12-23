import QtQuick
import QtTest
import "production" as App

Item {
    width: 600
    height: 400

    App.Statistics {
        id: page
        anchors.fill: parent
        snapshotMode: true
        selectedSection: 2
    }

    TestCase {
        name: "ClientCost"
        when: windowShown

        function test_columnAndDetail_data() {
            return [
                { tag: "free", cost: 0, priced: true, expected: "$0.00" },
                { tag: "unknown", cost: 0, priced: false, expected: "—" },
                { tag: "partial", cost: 0.5, priced: false, expected: "$0.50+?" },
                { tag: "subcent", cost: 0.00001, priced: true, expected: "<$0.01" },
                { tag: "subcent partial", cost: 0.00001, priced: false, expected: "<$0.01+?" },
                { tag: "one cent", cost: 0.01, priced: true, expected: "$0.01" },
                { tag: "provider estimate", cost: 1.25, priced: true, groupRate: true, expected: "≈$1.25" },
                { tag: "partial estimate", cost: 0.5, priced: false, groupRate: true, expected: "≈$0.50+?" },
                { tag: "legacy zero", cost: 0, expected: "" },
                { tag: "legacy positive", cost: 0.5, expected: "$0.50" }
            ]
        }

        function test_modelAndReceiptCoverage() {
            const row = { cost_usd: 1.25, group_rate: true, priced: false, status: 200 }
            compare(page.quotedCost(row.cost_usd, row), "≈$1.25+?")
            compare(page.receiptTail(row), "≈$1.25+?")
            compare(page.quotedCost(0, { priced: false }), "—")
            compare(page.quotedCost(0, { priced: true }), "$0.00")
            compare(page.quotedCost(0.5, {}), "$0.50")
            const healthy = page.receiptColor(row)
            row.error = true
            verify(page.receiptColor(row) !== healthy)
        }

        function test_columnAndDetail(data) {
            // One row at a time: a positive neighbor must not be needed to
            // make a free or unknown client's cost column appear.
            const client = { client: "test", requests: 1, ok: 1, errors: 0,
                             tokens_in: 2, tokens_out: 1, cost_usd: data.cost, last_seen_ms: 0 }
            if (data.priced !== undefined)
                client.priced = data.priced
            if (data.groupRate)
                client.group_rate = true
            page.uiState = { lifecycle: "ready", statistics: { clients: [client] } }
            page.expandedClient = client.client
            tryVerify(() => !!findChild(page, "statistics-client-cost-detail-0"))
            const column = findChild(page, "statistics-client-cost-0")
            const detail = findChild(page, "statistics-client-cost-detail-0")
            verify(!!column)
            for (const item of [column, detail]) {
                compare(item.text, data.expected)
                compare(item.visible, data.expected.length > 0)
                if (data.groupRate) verify(!item.truncated)
            }
        }
    }
}
