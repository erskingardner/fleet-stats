import AppKit

@MainActor
func requestAppTermination() {
    // AppKit runs a nested loop for .terminateLater. Leave the main queue
    // free to run the task that stops fleetd and replies to AppKit.
    RunLoop.main.perform {
        MainActor.assumeIsolated { NSApp.terminate(nil) }
    }
}
