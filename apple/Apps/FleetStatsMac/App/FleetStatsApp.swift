import AppKit
import FleetKit
import SwiftUI

@main
struct FleetStatsApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var delegate

    var body: some Scene {
        Settings {
            SettingsView(
                store: delegate.store,
                supervisor: delegate.supervisor,
                updater: delegate.updater
            )
        }
    }
}

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate, NSWindowDelegate {
    let store = FleetStore()
    let supervisor = LocalAgentSupervisor()
    let notifications = NotificationManager()
    let updater = AppUpdater()
    private var statusBar: StatusBarController?
    private var settingsWindow: NSWindow?

    func applicationDidFinishLaunching(_ notification: Notification) {
        #if DEBUG
        let args = ProcessInfo.processInfo.arguments
        if let idx = args.firstIndex(of: "--render-screenshots"), idx + 1 < args.count {
            let outURL = URL(fileURLWithPath: args[idx + 1])
            NSApp.setActivationPolicy(.prohibited)
            ScreenshotRenderer.renderAll(to: outURL)
            exit(0)
        }
        #endif

        NSApp.setActivationPolicy(.accessory)

        notifications.setup()
        notifications.onOpenHost = { [weak self] hostID, tab in
            self?.statusBar?.openPopover(hostID: hostID, tab: tab)
        }
        notifications.onOpenUpdates = { [weak self] in
            self?.showSettingsWindow(pane: .general)
        }

        updater.onUpdateAvailable = { [weak self] release in
            self?.notifications.postUpdateAvailable(version: release.tagName)
        }
        updater.startBackgroundChecks()

        store.onNotification = { [weak self] payload in
            Task { @MainActor in
                self?.notifications.post(payload)
            }
        }

        // Start bundled local fleetd agent on an available port & connect local host
        let hostName = Host.current().localizedName ?? "This Mac"
        let existingLocalID = store.localHost?.id ?? UUID()
        let started = supervisor.start(hostID: existingLocalID)

        supervisor.onConfigurationChanged = { [weak self] newPort, newToken in
            guard let self else { return }
            let currentName = self.store.localHost?.name ?? hostName
            _ = self.store.ensureLocalHost(name: currentName, port: newPort, token: newToken)
        }

        if store.localHost == nil {
            let local = FleetHostConfig(
                id: existingLocalID,
                name: hostName,
                address: "127.0.0.1",
                port: started.port,
                isLocal: true,
                enabled: true
            )
            store.hosts.insert(local, at: 0)
            store.states[local.id] = HostRuntimeState()
            store.selectedHostID = local.id
        }
        _ = store.ensureLocalHost(
            name: store.localHost?.name ?? hostName,
            port: started.port,
            token: started.token,
            startStream: false
        )
        store.startAllStreams()

        statusBar = StatusBarController(
            store: store,
            updater: updater,
            onOpenSettings: { [weak self] in
                self?.showSettingsWindow(pane: .fleet)
            },
            onCheckForUpdates: { [weak self] in
                self?.showSettingsWindow(pane: .general)
                Task { await self?.updater.checkForUpdates(userInitiated: true) }
            },
            onQuit: {
                requestAppTermination()
            }
        )

        // The updater holds on to the old bundle until this launch finishes.
        let launchArgs = ProcessInfo.processInfo.arguments
        if let i = launchArgs.firstIndex(of: "--fleetstats-update-id"), i + 1 < launchArgs.count,
           let id = UUID(uuidString: launchArgs[i + 1]) {
            let marker = FileManager.default.temporaryDirectory
                .appendingPathComponent("fleetstats-ready-" + id.uuidString)
            try? Data().write(to: marker, options: .withoutOverwriting)
        }
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        store.stopAllStreams()
        Task {
            await supervisor.stop()
            sender.reply(toApplicationShouldTerminate: true)
        }
        return .terminateLater
    }

    private func makeSettingsHostView(pane: SettingsPane, frame: NSRect) -> NSView {
        let container = NSView(frame: frame)
        container.autoresizingMask = [.width, .height]

        let hostView = NSHostingView(
            rootView: SettingsView(store: store, supervisor: supervisor, updater: updater, selectedPane: pane)
        )
        hostView.safeAreaRegions = []
        hostView.sizingOptions = []
        hostView.translatesAutoresizingMaskIntoConstraints = true
        hostView.frame = container.bounds
        hostView.autoresizingMask = [.width, .height]
        container.addSubview(hostView)
        return container
    }

    private func showSettingsWindow(pane: SettingsPane = .fleet) {
        NSApp.activate(ignoringOtherApps: true)
        if let win = settingsWindow {
            let contentSize = win.contentView?.bounds.size ?? NSSize(width: 760, height: 560)
            win.contentView = makeSettingsHostView(
                pane: pane,
                frame: NSRect(origin: .zero, size: contentSize)
            )
            win.makeKeyAndOrderFront(nil)
            return
        }
        let initialSize = NSSize(width: 760, height: 560)
        let win = NSWindow(
            contentRect: NSRect(origin: .zero, size: initialSize),
            styleMask: [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView],
            backing: .buffered,
            defer: false
        )
        win.contentView = makeSettingsHostView(
            pane: pane,
            frame: NSRect(origin: .zero, size: initialSize)
        )
        win.title = "FleetStats Settings"
        win.titleVisibility = .hidden
        win.titlebarAppearsTransparent = true
        win.isMovableByWindowBackground = true
        win.minSize = NSSize(width: 700, height: 500)
        win.maxSize = NSSize(width: 1100, height: 820)
        win.setContentSize(initialSize)
        win.center()
        win.setFrameAutosaveName("FleetStatsSettings")
        win.isReleasedWhenClosed = false
        win.delegate = self
        win.makeKeyAndOrderFront(nil)
        settingsWindow = win
    }

    func windowWillClose(_ notification: Notification) {
        guard let win = notification.object as? NSWindow, win === settingsWindow else { return }
        // Release SettingsView's NSHostingView on close so it stops observing every host snapshot.
        win.contentView = nil
        win.delegate = nil
        settingsWindow = nil
    }
}
