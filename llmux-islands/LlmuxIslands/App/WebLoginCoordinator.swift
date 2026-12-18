import AppKit

/// Browser-initiated sign-in is independent of Islands' saved daemon connection.
@MainActor
final class WebLoginCoordinator {
    private var task: Task<Void, Never>?
    private var attempt: WebLoginRelayAttempt?
    private var alert: NSAlert?
    private var currentID: UUID?
    private var currentRequest: WebLoginRequest?
    private let configuredEndpoint: @MainActor () -> String?
    private let makeTransport: @MainActor (WebLoginRequest) throws -> any WebLoginSending
    private let confirm: (@MainActor (WebLoginRequest) -> Bool)?
    private let activate: @MainActor (NSRunningApplication?) -> Void

    init(configuredEndpoint: @escaping @MainActor () -> String? = {
        try? LlmuxClient(host: LlmuxSettings.host, port: LlmuxSettings.port).validatedConnectionEndpoint()
    }, makeTransport: @escaping @MainActor (WebLoginRequest) throws -> any WebLoginSending = {
        try WebLoginTransport(origin: $0.origin)
    }, confirm: (@MainActor (WebLoginRequest) -> Bool)? = nil,
         activate: @escaping @MainActor (NSRunningApplication?) -> Void = { WebLoginCoordinator.reactivate($0) }) {
        self.configuredEndpoint = configuredEndpoint
        self.makeTransport = makeTransport
        self.confirm = confirm
        self.activate = activate
    }

    func open(_ raw: String, returningTo browser: NSRunningApplication?) {
        guard let request = try? WebLoginRequest(raw: raw) else { return }
        // The browser's retry button or OS can deliver the same URL twice.
        // An attached ticket is one-use; never cancel it to redeem it again.
        guard currentRequest != request else { return }
        guard let transport = try? makeTransport(request) else { return }
        stop()
        currentRequest = request
        let identifier = UUID()
        currentID = identifier
        task = Task { [weak self] in
            guard let self, !Task.isCancelled, self.currentID == identifier else { return }
            if request.needsConsent(configuredEndpoint: configuredEndpoint()) {
                let accepted = confirm?(request) ?? askConsent(request, identifier: identifier)
                guard accepted, !Task.isCancelled, currentID == identifier else {
                    let cleanup = Task { try? await transport.cancel(ticket: request.ticket, token: nil) }
                    await cleanup.value
                    if currentID == identifier {
                        finish(identifier)
                        activate(browser)
                    }
                    return
                }
            }
            guard !Task.isCancelled, currentID == identifier else { return }
            let relay = WebLoginRelayAttempt(request: request, transport: transport)
            attempt = relay
            do {
                try await relay.run { [activate] in activate(browser) }
            } catch {
                if !Task.isCancelled, currentID == identifier, !(error is CancellationError) {
                    // The web screen owns all status and retry controls. Do not
                    // add a post-approval modal or expose error URLs/capabilities.
                    activate(browser)
                }
            }
            finish(identifier)
        }
    }

    private func askConsent(_ request: WebLoginRequest, identifier: UUID) -> Bool {
        let prompt = NSAlert()
        prompt.messageText = "Connect Claude to this llmux?"
        prompt.informativeText = "After you approve Claude, this sign-in will be returned to:\n\n"
            + request.origin + "\n\nYour saved Islands connection will stay the same."
        prompt.addButton(withTitle: "Continue")
        prompt.addButton(withTitle: "Cancel")
        alert = prompt
        NSApp.activate()
        let accepted = prompt.runModal() == .alertFirstButtonReturn
        prompt.window.orderOut(nil)
        if currentID == identifier { alert = nil }
        return accepted
    }

    func stop() {
        currentRequest = nil
        currentID = nil
        task?.cancel()
        task = nil
        attempt?.stop()
        attempt = nil
        if let alert {
            NSApp.abortModal()
            alert.window.orderOut(nil)
            self.alert = nil
        }
    }

    private func finish(_ identifier: UUID) {
        guard currentID == identifier else { return }
        task = nil
        attempt = nil
        currentID = nil
        currentRequest = nil
    }

    private static func reactivate(_ browser: NSRunningApplication?) {
        guard let browser, !browser.isTerminated,
              browser.processIdentifier != ProcessInfo.processInfo.processIdentifier,
              browser.activationPolicy == .regular else { return }
        NSApp.yieldActivation(to: browser)
        browser.activate(from: .current, options: [])
    }
}
