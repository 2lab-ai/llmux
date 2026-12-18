import AppKit
import Carbon
import Darwin
import SwiftUI

/// Owns the floating-island window and starts the accounts model. Stripped of
/// agent-island's Sparkle / Mixpanel / session-monitor / hook machinery — only
/// the island shell remains, driven by the llmux HTTP API. Settings live in the
/// in-island ☰ menu (no separate window).
@MainActor
class AppDelegate: NSObject, NSApplicationDelegate {
    static var shared: AppDelegate?

    private var windowManager: WindowManager?
    private var screenObserver: ScreenObserver?
    private let webLogin = WebLoginCoordinator()
    private var previousApplication: NSRunningApplication?
    private var previousActivation = Date.distantPast
    private var applicationObservers: [NSObjectProtocol] = []

    var windowController: NotchWindowController? {
        windowManager?.windowController
    }

    override init() {
        super.init()
        AppDelegate.shared = self
    }

    func applicationWillFinishLaunching(_ notification: Notification) {
        previousApplication = NSWorkspace.shared.frontmostApplication
        previousActivation = Date()
        // Capture deactivation too: the browser may have been active for
        // hours before opening the link, so its last activation can be stale.
        applicationObservers = [NSWorkspace.didActivateApplicationNotification,
                                NSWorkspace.didDeactivateApplicationNotification].map { name in
            NSWorkspace.shared.notificationCenter.addObserver(forName: name, object: nil, queue: .main) { [weak self] notification in
                guard let app = notification.userInfo?[NSWorkspace.applicationUserInfoKey] as? NSRunningApplication,
                      app.processIdentifier != ProcessInfo.processInfo.processIdentifier,
                      app.activationPolicy == .regular else { return }
                MainActor.assumeIsolated {
                    self?.previousApplication = app
                    self?.previousActivation = Date()
                }
            }
        }
        NSAppleEventManager.shared().setEventHandler(
            self, andSelector: #selector(openWebLogin(_:withReplyEvent:)),
            forEventClass: AEEventClass(kInternetEventClass), andEventID: AEEventID(kAEGetURL))
    }

    @objc private func openWebLogin(_ event: NSAppleEventDescriptor, withReplyEvent reply: NSAppleEventDescriptor) {
        guard let raw = event.paramDescriptor(forKeyword: AEKeyword(keyDirectObject))?.stringValue else { return }
        let senderPID = event.attributeDescriptor(forKeyword: AEKeyword(keySenderPIDAttr))?.int32Value
        let sender = senderPID.flatMap { NSRunningApplication(processIdentifier: $0) }
        let frontmost = NSWorkspace.shared.frontmostApplication
        let recentCaller = Date().timeIntervalSince(previousActivation) < 10 ? previousApplication : nil
        let browser = [sender, frontmost, recentCaller].compactMap { $0 }.first {
            $0.processIdentifier != ProcessInfo.processInfo.processIdentifier && $0.activationPolicy == .regular
        }
        webLogin.open(raw, returningTo: browser)
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        // Offscreen snapshot mode (LLMUX_ISLANDS_SNAPSHOT_DIR): render the
        // requested verification PNGs (closed-label frames or menu/usage
        // panels — dispatch rule in SnapshotMode) and exit before any window
        // or daemon work. Strict no-op when the variable is absent.
        SnapshotMode.runIfRequested()

        NSApplication.shared.setActivationPolicy(.accessory)

        windowManager = WindowManager()
        _ = windowManager?.setupNotchWindow()

        screenObserver = ScreenObserver { [weak self] in
            _ = self?.windowManager?.setupNotchWindow()
        }

        Task { @MainActor in
            // `app_started` is the single startup input. Its Rust effects
            // ensure a configured loopback HTTP daemon before the first
            // dashboard request, while remote configurations skip local
            // process work.
            IslandUsageModel.shared.start()
        }
    }

    func applicationWillTerminate(_ notification: Notification) {
        webLogin.stop()
        applicationObservers.forEach { NSWorkspace.shared.notificationCenter.removeObserver($0) }
        applicationObservers.removeAll()
        NSAppleEventManager.shared().removeEventHandler(forEventClass: AEEventClass(kInternetEventClass),
                                                       andEventID: AEEventID(kAEGetURL))
        screenObserver = nil
    }

    @MainActor
    func requestTerminateFromMenu() {
        NSApplication.shared.terminate(nil)
        // Some non-activating panel states can swallow the regular terminate
        // flow; keep a short fallback so "Quit" always exits.
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) {
            if NSApplication.shared.isRunning {
                Darwin.exit(0)
            }
        }
    }
}
