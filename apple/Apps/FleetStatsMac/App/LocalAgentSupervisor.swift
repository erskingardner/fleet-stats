import Darwin
import FleetKit
import Foundation

@MainActor
final class LocalAgentSupervisor {
    private var process: Process?
    private var shouldRun = false
    private var launchGeneration: UInt64 = 0
    private var pendingRestartTask: Task<Void, Never>?
    private(set) var activePort: Int = 9470
    private let preferredPort = 9470

    var isRunning: Bool {
        process?.isRunning ?? false
    }

    var onConfigurationChanged: ((Int, String) -> Void)?

    var exposeOnNetwork: Bool {
        get { UserDefaults.standard.bool(forKey: "com.fleetstats.exposeLocalAgent") }
        set {
            let changed = newValue != UserDefaults.standard.bool(forKey: "com.fleetstats.exposeLocalAgent")
            UserDefaults.standard.set(newValue, forKey: "com.fleetstats.exposeLocalAgent")
            if changed && shouldRun {
                restart()
            }
        }
    }

    /// Optional bearer token protection for the local agent (off by default on private Tailnets;
    /// tailscale_only peer IP allowlist + anti-browser guards are always enforced).
    var requireToken: Bool {
        get { UserDefaults.standard.bool(forKey: "com.fleetstats.requireLocalToken") }
        set {
            let changed = newValue != UserDefaults.standard.bool(forKey: "com.fleetstats.requireLocalToken")
            UserDefaults.standard.set(newValue, forKey: "com.fleetstats.requireLocalToken")
            if changed && shouldRun {
                restart()
            }
        }
    }

    /// Loads or generates the optional local agent bearer token strictly from macOS Keychain.
    func localToken(for hostID: UUID) -> String {
        UserDefaults.standard.removeObject(forKey: "com.fleetstats.localAgentToken.v1")

        if let saved = KeychainStore.loadToken(for: hostID), saved.count >= 24 {
            return saved
        }
        let fresh = KeychainStore.generateRandomToken()
        KeychainStore.saveToken(fresh, for: hostID)
        return fresh
    }

    /// Returns the active token for the local agent (empty string when zero-token Tailscale trust is enabled).
    func effectiveToken(for hostID: UUID) -> String {
        requireToken ? localToken(for: hostID) : ""
    }

    @discardableResult
    func start(hostID: UUID) -> (port: Int, token: String) {
        shouldRun = true
        lastHostID = hostID
        let tok = effectiveToken(for: hostID)
        let port = pickAvailablePort(startingAt: preferredPort)
        activePort = port
        launchIfNeeded(token: tok, port: port)
        return (port, tok)
    }

    private var stopping: Task<Void, Never>?

    private func restart() {
        let shutdown = beginStopping()
        shouldRun = true
        let generation = launchGeneration
        pendingRestartTask = Task { [weak self] in
            await shutdown?.value
            guard let self, !Task.isCancelled, self.shouldRun,
                  self.launchGeneration == generation, let hostID = self.lastHostID else { return }
            self.stopping = nil
            let token = self.effectiveToken(for: hostID)
            let port = self.pickAvailablePort(startingAt: self.preferredPort)
            self.activePort = port
            self.launchIfNeeded(token: token, port: port)
            self.onConfigurationChanged?(port, token)
        }
    }

    func stop() async {
        await beginStopping()?.value
    }

    private func beginStopping() -> Task<Void, Never>? {
        shouldRun = false
        launchGeneration &+= 1
        pendingRestartTask?.cancel()
        pendingRestartTask = nil
        guard let proc = process else { return stopping }
        process = nil
        proc.terminationHandler = nil
        guard proc.isRunning else { return nil }
        proc.terminate()
        // The helper exits after acknowledging the final commit. Allow a slow
        // collector and SQLite retries within the same budget as the service.
        let task = Task {
            let deadline = ContinuousClock.now + .seconds(5)
            while proc.isRunning, ContinuousClock.now < deadline {
                try? await Task.sleep(for: .milliseconds(25))
            }
            if proc.isRunning {
                NSLog("FleetStats: helper shutdown timed out")
                Darwin.kill(proc.processIdentifier, SIGKILL)
                await Task.detached { proc.waitUntilExit() }.value
            } else if proc.terminationStatus != 0 {
                NSLog("FleetStats: helper stopped with status %d", proc.terminationStatus)
            }
        }
        stopping = task
        return task
    }

    private var lastHostID: UUID?

    /// Finds an available TCP port on 127.0.0.1 starting at `preferredPort` (e.g. 9470, 9471, ...),
    /// preventing collisions when multiple macOS users run FleetStats simultaneously or a standalone
    /// launchd fleetd already occupies 9470.
    private func pickAvailablePort(startingAt start: Int) -> Int {
        for candidate in start..<(start + 64) {
            if Self.isLoopbackPortAvailable(UInt16(candidate)) {
                return candidate
            }
        }
        return start
    }

    private static func isLoopbackPortAvailable(_ port: UInt16) -> Bool {
        let fd = Darwin.socket(AF_INET, SOCK_STREAM, 0)
        guard fd >= 0 else { return false }
        defer { Darwin.close(fd) }

        var addr = sockaddr_in()
        addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        addr.sin_family = sa_family_t(AF_INET)
        addr.sin_port = port.bigEndian
        addr.sin_addr = in_addr(s_addr: inet_addr("127.0.0.1"))

        let result = withUnsafePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.bind(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        return result == 0
    }

    private func resolveBinaryURL() -> URL? {
        let bundled = Bundle.main.bundleURL
            .appendingPathComponent("Contents/Helpers/fleetd")
        if FileManager.default.isExecutableFile(atPath: bundled.path) {
            return bundled
        }
        let devPaths = [
            "/usr/local/bin/fleetd",
            NSHomeDirectory() + "/code/fleet-stats/agent/target/release/fleetd",
            NSHomeDirectory() + "/code/fleet-stats/agent/target/debug/fleetd"
        ]
        for p in devPaths where FileManager.default.isExecutableFile(atPath: p) {
            return URL(fileURLWithPath: p)
        }
        return nil
    }

    private func launchIfNeeded(token: String, port: Int) {
        guard process == nil || !(process?.isRunning ?? false) else { return }
        guard let binURL = resolveBinaryURL() else {
            NSLog("FleetStats: fleetd helper binary not found")
            return
        }

        // Bind strictly to loopback, or loopback + Tailscale interface (never 0.0.0.0).
        // When another macOS user holds 127.0.0.1:9470 locally, still bind the Tailscale IP on
        // canonical port 9470 so other machines on the Tailnet find this Mac reliably.
        let bindSpec: String
        if exposeOnNetwork {
            bindSpec = (port == preferredPort)
                ? "tailscale:\(port)"
                : "127.0.0.1:\(port),tailscale-only:\(preferredPort)"
        } else {
            bindSpec = "127.0.0.1:\(port)"
        }
        let proc = Process()
        proc.executableURL = binURL
        var args = [
            "serve",
            "--bind", bindSpec,
            "--parent-pid", "\(ProcessInfo.processInfo.processIdentifier)"
        ]
        var env = ProcessInfo.processInfo.environment
        if token.isEmpty {
            args.append("--no-token")
            env.removeValue(forKey: "FLEETD_TOKEN")
        } else {
            // Pass bearer token via environment variable rather than CLI args so it is not visible in `ps`
            env["FLEETD_TOKEN"] = token
        }
        proc.arguments = args
        proc.environment = env
        proc.standardOutput = FileHandle.nullDevice
        proc.standardError = FileHandle.nullDevice

        pendingRestartTask?.cancel()
        pendingRestartTask = nil
        launchGeneration &+= 1
        let generation = launchGeneration

        proc.terminationHandler = { [weak self] _ in
            Task { @MainActor [weak self] in
                guard let self,
                      self.shouldRun,
                      self.launchGeneration == generation,
                      let hostID = self.lastHostID else { return }
                self.process = nil
                self.pendingRestartTask?.cancel()
                self.pendingRestartTask = Task { @MainActor [weak self] in
                    try? await Task.sleep(for: .seconds(2))
                    guard let self,
                          !Task.isCancelled,
                          self.shouldRun,
                          self.launchGeneration == generation else { return }
                    let tok = self.effectiveToken(for: hostID)
                    let nextPort = self.pickAvailablePort(startingAt: self.preferredPort)
                    if nextPort != self.activePort {
                        self.activePort = nextPort
                        self.onConfigurationChanged?(nextPort, tok)
                    }
                    self.launchIfNeeded(token: tok, port: nextPort)
                }
            }
        }

        do {
            try proc.run()
            process = proc
        } catch {
            NSLog("FleetStats: failed to launch fleetd: \(error.localizedDescription)")
        }
    }
}
