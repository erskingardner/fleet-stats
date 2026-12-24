import AppKit

// Reproduce the updater's quit from a main-actor task. Calling terminate
// directly here can trap the main queue inside AppKit's nested run loop.
@main @MainActor
final class AppTerminationTest: NSObject, NSApplicationDelegate {
    static func main() {
        let app = NSApplication.shared
        let probe = AppTerminationTest()
        app.setActivationPolicy(.prohibited)
        app.delegate = probe
        alarm(10)
        withExtendedLifetime(probe) { app.run() }
    }

    private var stopped = false

    func applicationDidFinishLaunching(_ notification: Notification) {
        Task { @MainActor in
            await Task.yield()
            requestAppTermination()
        }
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        Task {
            await Task.yield()
            stopped = true
            sender.reply(toApplicationShouldTerminate: true)
        }
        return .terminateLater
    }

    func applicationWillTerminate(_ notification: Notification) {
        precondition(stopped, "App exited before asynchronous shutdown finished")
    }
}
