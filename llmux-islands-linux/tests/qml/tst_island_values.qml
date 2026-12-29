import QtQuick
import QtTest
import "production" as App

Item {
    width: 600
    height: 400
    App.Usage { id: usage; visible: false; snapshotMode: true }
    App.Statistics { id: stats; visible: false; snapshotMode: true }
    App.AccountMenu { id: menu; visible: false }

    TestCase {
        name: "IslandValues"
        when: windowShown

        function test_objectsAndListsStayDistinct() {
            const items = [{ id: "a" }, { id: "b" }]
            verify(App.IslandValues.arrayOrEmpty(items) === items)
            compare(App.IslandValues.objectOrEmpty(items), {})
            const object = { current: false, count: 0 }
            verify(App.IslandValues.objectOrEmpty(object) === object)
            verify(App.IslandValues.hasOwn(object, "current"))
            verify(App.IslandValues.hasOwn(object, "count"))
            verify(!App.IslandValues.hasOwn(object, "toString"))
            compare(App.IslandValues.arrayOrEmpty(object), [])
        }

        function test_malformedAndMissing() {
            for (const item of [null, undefined, false, 4, "text"]) {
                compare(App.IslandValues.arrayOrEmpty(item), [])
                compare(App.IslandValues.objectOrEmpty(item), {})
                verify(!App.IslandValues.hasOwn(item, "length"))
            }
            for (const n of [-1, 0.5, NaN, Infinity]) {
                const object = {length: n}
                compare(App.IslandValues.arrayOrEmpty(object), [])
                verify(App.IslandValues.objectOrEmpty(object) === object)
            }
        }

        function test_trayTextListsIdleProviders() {
            const text = counts => App.IslandValues.inFlightText(App.IslandValues.inFlight(counts))
            compare(text({codex: 2, claude: 0}), "Claude 0 · Codex 2")
            compare(text({unknown: 4, grok: 1, gemini: 3, api: 0}), "API 0 · Gemini 3 · Grok 1 · unknown 4")
            for (const none of [{}, null, undefined])
                compare(text(none), "No provider grouping available")
        }

        function test_pagesAcceptIndexedObjectsAndRefresh() {
            const two = {0: {id: "one"}, 1: {id: "two"}, length: 2}
            const state = {usage: {keys: two}, statistics: {clients: two}, settings: {screens: two}}
            usage.uiState = stats.uiState = menu.uiState = state
            for (const list of [usage.poolKeys, stats.clients, menu.screens]) {
                verify(Array.isArray(list))
                compare(list.map(entry => entry.id), ["one", "two"])
            }
            usage.uiState = stats.uiState = menu.uiState = ({})
            for (const list of [usage.poolKeys, stats.clients, menu.screens])
                compare(list, [])
        }
    }
}
