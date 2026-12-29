pragma Singleton

import QtQml

QtObject {
    // A QVariantList can expose indexed entries and length without Array methods.
    function arrayLikeLength(value) {
        if (Array.isArray(value))
            return value.length
        if (value === null || value === undefined || typeof value !== "object")
            return -1
        const length = Number(value.length)
        return isFinite(length) && length >= 0 && Math.floor(length) === length
                ? length : -1
    }

    function arrayOrEmpty(value) {
        if (Array.isArray(value))
            return value
        const length = arrayLikeLength(value)
        const result = []
        for (let index = 0; index < length; ++index)
            result.push(value[index])
        return result
    }

    function objectOrEmpty(value) {
        return value !== null && typeof value === "object" && arrayLikeLength(value) < 0
                ? value : ({})
    }

    function hasOwn(value, key) {
        return value !== null && typeof value === "object"
                && Object.prototype.hasOwnProperty.call(value, key)
    }

    // The requests running at each provider, by name. An idle provider counts 0.
    function inFlight(counts) {
        const running = objectOrEmpty(counts)
        return Object.keys(running).sort().map(name => ({ name: name, count: running[name] }))
    }

    function inFlightText(providers) {
        if (providers.length === 0)
            return qsTr("No provider grouping available")
        const names = {
            claude: qsTr("Claude"), codex: qsTr("Codex"), grok: qsTr("Grok"),
            gemini: qsTr("Gemini"), api: qsTr("API")
        }
        return providers.map(provider => qsTr("%1 %2")
                .arg(names[provider.name] || provider.name).arg(provider.count)).join(" · ")
    }
}
