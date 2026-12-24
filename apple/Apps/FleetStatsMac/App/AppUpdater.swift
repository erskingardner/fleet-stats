import AppKit
import CryptoKit
import FleetKit
import Foundation
import Observation

struct AppReleaseInfo: Sendable, Equatable {
    let version: SemanticVersion
    let tagName: String
    let releaseNotes: String
    let htmlURL: URL
    let dmgURL: URL
    let checksumsURL: URL
}

enum UpdatePhase: Equatable {
    case idle
    case checking
    case upToDate
    case available(AppReleaseInfo)
    case downloading(Double)
    case verifying
    case installing
    case failed(String)
}

@Observable
@MainActor
final class AppUpdater {
    private static let repo = "erskingardner/fleet-stats"
    nonisolated private static let expectedTeamID = "8Z6Q2LZ77W"
    nonisolated private static let expectedBundleID = "com.paper-robin.fleetstats"

    var phase: UpdatePhase = .idle
    var lastCheckedAt: Date?
    var dismissedVersionTag: String?
    var lastFetchedReleaseVersion: SemanticVersion?

    var autoCheckEnabled: Bool {
        didSet {
            UserDefaults.standard.set(autoCheckEnabled, forKey: "updater.autoCheck")
            if autoCheckEnabled {
                startBackgroundChecks()
            } else {
                backgroundTask?.cancel()
                backgroundTask = nil
            }
        }
    }

    var onUpdateAvailable: ((AppReleaseInfo) -> Void)?

    private var backgroundTask: Task<Void, Never>?
    private let session: URLSession
    private var notifiedTag: String? {
        get { UserDefaults.standard.string(forKey: "updater.notifiedTag") }
        set { UserDefaults.standard.set(newValue, forKey: "updater.notifiedTag") }
    }

    var currentVersionString: String {
        Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? "0.0.0"
    }

    var currentVersion: SemanticVersion {
        SemanticVersion(currentVersionString) ?? SemanticVersion("0.0.0")!
    }

    var availableRelease: AppReleaseInfo? {
        if case .available(let info) = phase {
            return info
        }
        return nil
    }

    /// Highest known version across this app bundle and the latest GitHub Release check.
    var latestKnownVersion: SemanticVersion {
        var best = currentVersion
        if let rel = availableRelease, rel.version > best {
            best = rel.version
        }
        if let fetched = lastFetchedReleaseVersion, fetched > best {
            best = fetched
        }
        return best
    }

    func isAgentVersionOutdated(_ rawVersion: String?) -> Bool {
        guard let rawVersion, let parsed = SemanticVersion(rawVersion) else { return false }
        return parsed < latestKnownVersion
    }

    var shouldShowBanner: Bool {
        guard let rel = availableRelease else { return false }
        return dismissedVersionTag != rel.tagName
    }

    init() {
        self.session = URLSession(
            configuration: FleetClient.makeSessionConfiguration(
                requestTimeout: 15,
                resourceTimeout: 30
            )
        )

        let d = UserDefaults.standard
        if d.object(forKey: "updater.autoCheck") == nil {
            d.set(true, forKey: "updater.autoCheck")
        }
        self.autoCheckEnabled = d.bool(forKey: "updater.autoCheck")
        if let ts = d.object(forKey: "updater.lastCheckedAt") as? TimeInterval {
            self.lastCheckedAt = Date(timeIntervalSince1970: ts)
        }
        self.dismissedVersionTag = d.string(forKey: "updater.dismissedTag")
    }

    func startBackgroundChecks() {
        backgroundTask?.cancel()
        guard autoCheckEnabled else { return }
        backgroundTask = Task { [weak self] in
            // Wait briefly on launch so startup stays snappy
            try? await Task.sleep(for: .seconds(15))
            while !Task.isCancelled {
                await self?.checkForUpdates(userInitiated: false)
                // Re-check every 6 hours
                try? await Task.sleep(for: .seconds(6 * 3600))
            }
        }
    }

    func dismissBanner(for tag: String) {
        dismissedVersionTag = tag
        UserDefaults.standard.set(tag, forKey: "updater.dismissedTag")
    }

    func checkForUpdates(userInitiated: Bool) async {
        if case .downloading = phase { return }
        if case .verifying = phase { return }
        if case .installing = phase { return }

        if userInitiated {
            phase = .checking
        }

        do {
            let release = try await fetchLatestRelease()
            let now = Date()
            lastCheckedAt = now
            lastFetchedReleaseVersion = release.version
            UserDefaults.standard.set(now.timeIntervalSince1970, forKey: "updater.lastCheckedAt")

            if release.version > currentVersion {
                phase = .available(release)
                if !userInitiated && notifiedTag != release.tagName {
                    notifiedTag = release.tagName
                    onUpdateAvailable?(release)
                }
            } else {
                if userInitiated || availableRelease != nil {
                    phase = .upToDate
                }
            }
        } catch {
            if userInitiated {
                phase = .failed(error.localizedDescription)
            }
        }
    }

    func installAvailableUpdate() async {
        guard let release = availableRelease else { return }
        await downloadVerifyAndInstall(release)
    }

    private func fetchLatestRelease() async throws -> AppReleaseInfo {
        guard let url = URL(string: "https://api.github.com/repos/\(Self.repo)/releases/latest") else {
            throw UpdateError.message("Invalid GitHub release URL")
        }
        var req = URLRequest(url: url)
        req.setValue("application/vnd.github+json", forHTTPHeaderField: "Accept")
        req.setValue("FleetStats/\(currentVersionString)", forHTTPHeaderField: "User-Agent")
        req.timeoutInterval = 15

        let (data, resp) = try await session.data(for: req)
        guard let http = resp as? HTTPURLResponse, (200..<300).contains(http.statusCode) else {
            throw UpdateError.message("Could not reach GitHub Releases")
        }

        let decoded = try JSONDecoder().decode(GitHubReleaseDTO.self, from: data)
        guard let semver = SemanticVersion(decoded.tag_name) else {
            throw UpdateError.message("Invalid release version: \(decoded.tag_name)")
        }
        guard let dmgAsset = decoded.assets.first(where: { $0.name == "FleetStats.dmg" }),
              let dmgURL = URL(string: dmgAsset.browser_download_url),
              dmgURL.scheme == "https" else {
            throw UpdateError.message("Release \(decoded.tag_name) does not include FleetStats.dmg")
        }
        guard let sumsAsset = decoded.assets.first(where: { $0.name == "SHA256SUMS.txt" }),
              let sumsURL = URL(string: sumsAsset.browser_download_url),
              sumsURL.scheme == "https" else {
            throw UpdateError.message("Release \(decoded.tag_name) is missing SHA256SUMS.txt")
        }
        let htmlURL = URL(string: decoded.html_url) ?? dmgURL

        return AppReleaseInfo(
            version: semver,
            tagName: decoded.tag_name,
            releaseNotes: decoded.body ?? "",
            htmlURL: htmlURL,
            dmgURL: dmgURL,
            checksumsURL: sumsURL
        )
    }

    private func downloadVerifyAndInstall(_ release: AppReleaseInfo) async {
        let fm = FileManager.default
        let workDir = fm.temporaryDirectory.appendingPathComponent("fleetstats-update-\(UUID().uuidString)")
        do {
            try fm.createDirectory(at: workDir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
            let dmgDest = workDir.appendingPathComponent("FleetStats.dmg")
            let mountDir = workDir.appendingPathComponent("mount")
            let stagedApp = workDir.appendingPathComponent("FleetStats.app")

            // 1. Download SHA256SUMS.txt
            phase = .downloading(0.05)
            let (sumsData, sumsResp) = try await session.data(from: release.checksumsURL)
            guard let httpSums = sumsResp as? HTTPURLResponse, (200..<300).contains(httpSums.statusCode),
                  let sumsText = String(data: sumsData, encoding: .utf8) else {
                throw UpdateError.message("Failed downloading SHA256SUMS.txt")
            }
            guard let expectedSHA = parseChecksum(for: "FleetStats.dmg", in: sumsText) else {
                throw UpdateError.message("No checksum found for FleetStats.dmg")
            }

            // 2. Download FleetStats.dmg with progress
            try await downloadFile(from: release.dmgURL, to: dmgDest) { [weak self] progress in
                Task { @MainActor in
                    self?.phase = .downloading(0.05 + progress * 0.85)
                }
            }

            // 3. Verify SHA-256 checksum
            phase = .verifying
            try await Task.detached(priority: .userInitiated) {
                let fm = FileManager.default
                guard try Self.sha256Hex(of: dmgDest).lowercased() == expectedSHA.lowercased() else {
                    throw UpdateError.message("SHA-256 checksum mismatch! Update aborted.")
                }
                try fm.createDirectory(at: mountDir, withIntermediateDirectories: true)
                try Self.runTool("/usr/bin/hdiutil", args: [
                    "attach", "-nobrowse", "-readonly", "-mountpoint", mountDir.path, dmgDest.path
                ])
                do {
                    let app = mountDir.appendingPathComponent("FleetStats.app")
                    try Self.verifySignedBundle(at: app)
                    try fm.copyItem(at: app, to: stagedApp)
                } catch {
                    try? Self.runTool("/usr/bin/hdiutil", args: ["detach", mountDir.path, "-force"])
                    throw error
                }
                try Self.runTool("/usr/bin/hdiutil", args: ["detach", mountDir.path, "-force"])
            }.value

            // 4. Swap running bundle & relaunch
            phase = .installing
            let targetAppURL = Bundle.main.bundleURL
            try launchSwapScript(stagedApp: stagedApp, targetApp: targetAppURL, workDir: workDir)

            requestAppTermination()
        } catch {
            try? fm.removeItem(at: workDir)
            phase = .failed(error.localizedDescription)
        }
    }

    nonisolated private static func verifySignedBundle(at appURL: URL) throws {
        try runTool("/usr/bin/codesign", args: ["--verify", "--deep", "--strict", appURL.path])
        let details = try runToolCapturingOutput("/usr/bin/codesign", args: ["-dv", "--verbose=4", appURL.path])
        let fields = details.components(separatedBy: .newlines)
        guard fields.contains("Identifier=\(Self.expectedBundleID)") else {
            throw UpdateError.message("Downloaded app bundle ID does not match \(Self.expectedBundleID)")
        }
        guard fields.contains("TeamIdentifier=\(Self.expectedTeamID)") else {
            throw UpdateError.message("Downloaded app is not signed by expected Developer Team (\(Self.expectedTeamID))")
        }
    }

    private func launchSwapScript(stagedApp: URL, targetApp: URL, workDir: URL) throws {
        let pid = ProcessInfo.processInfo.processIdentifier
        guard let source = Bundle.main.url(forResource: "apply-macos-update", withExtension: "sh") else {
            throw UpdateError.message("The update helper is missing.")
        }
        let script = workDir.appendingPathComponent("apply-update.sh")
        try FileManager.default.copyItem(at: source, to: script)
        let parent = targetApp.deletingLastPathComponent()
        let canReplace = FileManager.default.isWritableFile(atPath: parent.path)
            && FileManager.default.isWritableFile(atPath: targetApp.path)
        let mode = canReplace ? "user" : "admin"
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: "/bin/sh")
        proc.arguments = [script.path, String(pid), stagedApp.path, targetApp.path, mode]
        proc.standardOutput = FileHandle.nullDevice
        proc.standardError = FileHandle.nullDevice
        try proc.run()
    }

    private func downloadFile(
        from url: URL,
        to destination: URL,
        onProgress: @escaping @Sendable (Double) -> Void
    ) async throws {
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
            let delegate = DownloadTaskDelegate(
                destination: destination,
                onProgress: onProgress,
                continuation: continuation
            )
            let cfg = URLSessionConfiguration.ephemeral
            cfg.timeoutIntervalForRequest = 30
            cfg.timeoutIntervalForResource = 300
            let session = URLSession(configuration: cfg, delegate: delegate, delegateQueue: nil)
            let task = session.downloadTask(with: url)
            task.resume()
            session.finishTasksAndInvalidate()
        }
    }

    nonisolated private static func sha256Hex(of fileURL: URL) throws -> String {
        let handle = try FileHandle(forReadingFrom: fileURL)
        defer { try? handle.close() }
        var hasher = SHA256()
        while autoreleasepool(invoking: {
            let chunk = handle.readData(ofLength: 256 * 1024)
            if chunk.isEmpty { return false }
            hasher.update(data: chunk)
            return true
        }) {}
        return hasher.finalize().map { String(format: "%02x", $0) }.joined()
    }

    private func parseChecksum(for filename: String, in text: String) -> String? {
        for line in text.components(separatedBy: .newlines) {
            let parts = line.split(whereSeparator: { $0.isWhitespace })
            if parts.count >= 2 {
                let name = String(parts[1]).trimmingCharacters(in: CharacterSet(charactersIn: "*"))
                if name == filename {
                    return String(parts[0])
                }
            }
        }
        return nil
    }

    nonisolated private static func runTool(_ path: String, args: [String]) throws {
        _ = try runToolCapturingOutput(path, args: args)
    }

    nonisolated private static func runToolCapturingOutput(_ path: String, args: [String]) throws -> String {
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: path)
        proc.arguments = args
        let pipe = Pipe()
        proc.standardOutput = pipe
        proc.standardError = pipe
        try proc.run()
        let data = pipe.fileHandleForReading.readDataToEndOfFile()
        proc.waitUntilExit()
        let output = String(decoding: data, as: UTF8.self)
        guard proc.terminationStatus == 0 else {
            throw UpdateError.message(output.isEmpty ? "\(path) exited with \(proc.terminationStatus)" : output)
        }
        return output
    }
}

private final class DownloadTaskDelegate: NSObject, URLSessionDownloadDelegate, @unchecked Sendable {
    private let destination: URL
    private let onProgress: @Sendable (Double) -> Void
    private let lock = NSLock()
    private var continuation: CheckedContinuation<Void, Error>?
    private var moveError: Error?

    init(
        destination: URL,
        onProgress: @escaping @Sendable (Double) -> Void,
        continuation: CheckedContinuation<Void, Error>
    ) {
        self.destination = destination
        self.onProgress = onProgress
        self.continuation = continuation
    }

    func urlSession(
        _ session: URLSession,
        downloadTask: URLSessionDownloadTask,
        didWriteData bytesWritten: Int64,
        totalBytesWritten: Int64,
        totalBytesExpectedToWrite: Int64
    ) {
        guard totalBytesExpectedToWrite > 0 else { return }
        let progress = min(1.0, Double(totalBytesWritten) / Double(totalBytesExpectedToWrite))
        onProgress(progress)
    }

    func urlSession(
        _ session: URLSession,
        downloadTask: URLSessionDownloadTask,
        didFinishDownloadingTo location: URL
    ) {
        if let http = downloadTask.response as? HTTPURLResponse, !(200..<300).contains(http.statusCode) {
            lock.lock()
            moveError = UpdateError.message("Failed downloading FleetStats.dmg (HTTP \(http.statusCode))")
            lock.unlock()
            return
        }
        do {
            let fm = FileManager.default
            if fm.fileExists(atPath: destination.path) {
                try fm.removeItem(at: destination)
            }
            try fm.moveItem(at: location, to: destination)
            onProgress(1.0)
        } catch {
            lock.lock()
            moveError = error
            lock.unlock()
        }
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        lock.lock()
        let cont = continuation
        continuation = nil
        let err = error ?? moveError
        lock.unlock()

        if let err {
            cont?.resume(throwing: err)
        } else {
            cont?.resume(returning: ())
        }
    }
}

private enum UpdateError: LocalizedError {
    case message(String)
    var errorDescription: String? {
        if case .message(let s) = self { return s }
        return nil
    }
}

private struct GitHubReleaseDTO: Decodable {
    let tag_name: String
    let html_url: String
    let body: String?
    let assets: [AssetDTO]

    struct AssetDTO: Decodable {
        let name: String
        let browser_download_url: String
    }
}
