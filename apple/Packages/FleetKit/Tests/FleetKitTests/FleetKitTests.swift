import Darwin
import Foundation
import Observation
import SwiftUI
import Testing
@testable import FleetKit

private func sampleSnapshotJSON(timestamp: Int64 = 1_732_520_000_000, cpuTotalPct: Double = 42.5) -> String {
    """
    {
      "timestamp": \(timestamp),
      "host": {
        "hostname": "linux-tower",
        "os": "linux",
        "os_version": "Debian GNU/Linux 12 (bookworm)",
        "arch": "x86_64",
        "uptime_secs": 86400,
        "boot_id": "abc-123",
        "cpu_model": "AMD Ryzen 9 7950X"
      },
      "cpu": {
        "total_pct": \(cpuTotalPct),
        "user_pct": 35.0,
        "system_pct": 7.0,
        "iowait_pct": 0.5,
        "idle_pct": 57.5,
        "load_avg": [1.2, 1.5, 1.1],
        "cores": [{ "index": 0, "usage_pct": 50.0, "kind": "standard" }],
        "top_processes": [{ "pid": 42, "name": "agent", "user": "jeff", "cpu_pct": 33.2, "memory_bytes": 1073741824 }]
      },
      "memory": {
        "total_bytes": 68719476736,
        "used_bytes": 34359738368,
        "used_pct": 50.0,
        "app_bytes": 25000000000,
        "wired_bytes": 5000000000,
        "compressed_bytes": 0,
        "cached_bytes": 4359738368,
        "free_bytes": 30000000000,
        "swap_used_bytes": 0,
        "swap_total_bytes": 8589934592,
        "pressure_level": "normal",
        "pressure_pct": 48.0,
        "psi_some_avg10": 0.2,
        "psi_full_avg10": 0.0,
        "top_processes": [{ "pid": 42, "name": "agent", "user": "jeff", "memory_bytes": 1073741824, "oom_score": 120 }]
      },
      "disks": {
        "primary_used_pct": 61.5,
        "total_read_bps": 1048576,
        "total_write_bps": 524288,
        "volumes": [{
          "id": "/dev/nvme0n1p2",
          "name": "Root (/)",
          "mount_point": "/",
          "filesystem": "ext4",
          "is_external": false,
          "is_primary": true,
          "total_bytes": 1000000000000,
          "used_bytes": 615000000000,
          "free_bytes": 385000000000,
          "used_pct": 61.5,
          "read_bps": 1048576,
          "write_bps": 524288
        }],
        "top_processes": []
      },
      "network": {
        "upload_bps": 30720,
        "download_bps": 584704,
        "interfaces": [{
          "name": "tailscale0",
          "display_name": "Tailscale",
          "is_up": true,
          "is_physical": false,
          "ipv4": ["100.64.1.2"],
          "ipv6": [],
          "upload_bps": 1024,
          "download_bps": 2048
        }],
        "top_processes": []
      },
      "active_alerts": []
    }
    """
}

private func snapshotMessage(timestamp: Int64) -> String {
    "{\"type\":\"snapshot\",\"data\":\(sampleSnapshotJSON(timestamp: timestamp))}"
}

private func summaryMessage(timestamp: Int64) -> String {
    """
    {"type":"summary","data":{"point":{"timestamp":\(timestamp),"cpu_pct":95.0,"cpu_max_pct":95.0,"mem_used_pct":97.0,"mem_max_pct":97.0,"mem_pressure_pct":90.0,"swap_used_pct":0.0,"disk_primary_pct":61.5,"disk_read_bps":1,"disk_write_bps":2,"net_up_bps":3,"net_down_bps":4,"top_cpu_proc":null,"top_mem_proc":null},"pressure_level":"critical","active_alerts":[{"id":"memory","metric":"memory","severity":"critical","title":"High Memory Pressure","detail":"97%","value":97.0,"threshold":92.0,"triggered_at":3000,"top_process":null}]}}
    """
}

private func makeSampleSnapshot(timestamp: Int64 = 1_732_520_000_000, cpuTotalPct: Double = 42.5) throws -> HostSnapshot {
    try FleetJSON.makeDecoder().decode(
        HostSnapshot.self,
        from: Data(sampleSnapshotJSON(timestamp: timestamp, cpuTotalPct: cpuTotalPct).utf8)
    )
}

/// Minimal loopback HTTP server that answers each request with whatever `respond` returns.
private final class LoopbackServer: @unchecked Sendable {
    let port: Int
    private let lock = NSLock()
    private var received: [String] = []
    private var isStopped = false

    var requests: [String] { lock.withLock { received } }

    init(respond: @escaping @Sendable (String) -> String) throws {
        let listenFD = Darwin.socket(AF_INET, SOCK_STREAM, 0)
        try #require(listenFD >= 0)
        // Wake up regularly so `stop` takes effect without a connection.
        var timeout = timeval(tv_sec: 0, tv_usec: 50_000)
        Darwin.setsockopt(listenFD, SOL_SOCKET, SO_RCVTIMEO, &timeout, socklen_t(MemoryLayout<timeval>.size))

        var addr = sockaddr_in()
        addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        addr.sin_family = sa_family_t(AF_INET)
        addr.sin_addr = in_addr(s_addr: inet_addr("127.0.0.1"))
        var addrLen = socklen_t(MemoryLayout<sockaddr_in>.size)
        let isListening = withUnsafeMutablePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.bind(listenFD, $0, addrLen) == 0
                    && Darwin.listen(listenFD, 8) == 0
                    && Darwin.getsockname(listenFD, $0, &addrLen) == 0
            }
        }
        try #require(isListening)
        port = Int(UInt16(bigEndian: addr.sin_port))

        Thread.detachNewThread { [self] in
            while !lock.withLock({ isStopped }) {
                let clientFD = Darwin.accept(listenFD, nil, nil)
                guard clientFD >= 0 else { continue }
                var buf = [UInt8](repeating: 0, count: 4096)
                let n = Darwin.read(clientFD, &buf, buf.count)
                let request = String(decoding: buf.prefix(max(n, 0)), as: UTF8.self)
                lock.withLock { received.append(request) }
                respond(request).withCString { _ = Darwin.write(clientFD, $0, strlen($0)) }
                Darwin.close(clientFD)
            }
            Darwin.close(listenFD)
        }
    }

    func stop() {
        lock.withLock { isStopped = true }
    }

    static func response(status: String = "200 OK", contentType: String = "application/json", body: String = "") -> String {
        "HTTP/1.1 \(status)\r\nContent-Type: \(contentType)\r\nContent-Length: \(body.utf8.count)\r\nConnection: close\r\n\r\n\(body)"
    }

    static func eventStream(_ messages: [String]) -> String {
        let frames = messages.map { "data: \($0.replacingOccurrences(of: "\n", with: ""))\n\n" }
        return response(contentType: "text/event-stream", body: frames.joined())
    }
}

@Test func decodeFleetdSnapshotJSON() throws {
    let snap = try makeSampleSnapshot()
    #expect(snap.host.hostname == "linux-tower")
    #expect(snap.host.os == .linux)
    #expect(snap.memory.topProcesses.first?.oomScore == 120)
    #expect(ByteFormatters.compactMenuRate(snap.network.uploadBps) == "30 KB/s")
    #expect(ByteFormatters.compactMenuRate(snap.network.downloadBps) == "571 KB/s")
}

@Test func plaintextHostPolicy() {
    #expect(FleetClient.isAllowedPlaintextHost("127.0.0.1"))
    #expect(FleetClient.isAllowedPlaintextHost("localhost"))
    #expect(FleetClient.isAllowedPlaintextHost("100.109.43.46"))
    #expect(FleetClient.isAllowedPlaintextHost("fd7a:115c:a1e0::1"))
    #expect(FleetClient.isAllowedPlaintextHost("linux-tower"))
    #expect(FleetClient.isAllowedPlaintextHost("linux-tower.tail1234.ts.net"))

    // Public domains and non-Tailscale IPs must NOT allow plaintext HTTP
    #expect(!FleetClient.isAllowedPlaintextHost("example.com"))
    #expect(!FleetClient.isAllowedPlaintextHost("8.8.8.8"))
    #expect(!FleetClient.isAllowedPlaintextHost("192.168.1.10"))
    #expect(!FleetClient.isAllowedPlaintextHost("10.0.0.5"))
}

@Test func pairedMenuRatesSynchronizeUnits() {
    let kbPair = ByteFormatters.pairedMenuRates(up: 9 * 1024, down: 750 * 1024)
    #expect(kbPair.unit == "KB/s")
    #expect(kbPair.upValue == "9")
    #expect(kbPair.downValue == "750")

    // When download crosses into MB/s, upload switches to MB/s with decimal together
    let mbPair = ByteFormatters.pairedMenuRates(up: 205 * 1024, down: 4 * 1024 * 1024)
    #expect(mbPair.unit == "MB/s")
    #expect(mbPair.upValue == "0.2")
    #expect(mbPair.downValue == "4.0")

    // When peak crosses into GB/s, both switch to GB/s together
    let gbPair = ByteFormatters.pairedMenuRates(up: 102_400 * 1024, down: 1_536 * 1024 * 1024)
    #expect(gbPair.unit == "GB/s")
    #expect(gbPair.upValue == "0.1")
    #expect(gbPair.downValue == "1.5")
}

@Test func menuBarShowsASampleEveryFewSecondsAndCPUJumpsAtOnce() throws {
    /// Which of these samples (timestamp and CPU) reach the menu bar.
    func shown(_ samples: [(Int64, Double)]) throws -> [Int64] {
        var last: HistoryPoint?
        return try samples.compactMap { timestamp, cpuPct in
            let point = HistoryPoint(from: try makeSampleSnapshot(timestamp: timestamp, cpuTotalPct: cpuPct))
            if let last, !point.isDueInMenuBar(after: last) { return nil }
            last = point
            return timestamp
        }
    }

    // Samples come every 2 seconds, give or take a few milliseconds.
    #expect(try shown([(0, 10), (2_001, 12), (3_999, 20), (6_002, 14), (8_000, 14), (10_003, 14), (11_998, 14)])
        == [0, 6_002, 11_998])
    #expect(try shown([(0, 10), (2_000, 25), (4_000, 10), (6_000, 24)]) == [0, 2_000, 4_000])
    // An agent set to one sample every 5 seconds must not end up at 10.
    #expect(try shown([(0, 10), (4_998, 10), (9_999, 10)]) == [0, 4_998, 9_999])
    // A clock that is set back must not freeze the menu bar, and no timestamp may crash the app.
    #expect(try shown([(3_600_000, 10), (2_000, 10), (4_000, 10)]) == [3_600_000, 2_000])
    #expect(try shown([(.min, 10), (.max, 10)]) == [.min, .max])
}

@Test func semanticVersionComparison() {
    #expect(SemanticVersion("v0.1.7")! > SemanticVersion("0.1.6")!)
    #expect(SemanticVersion("v0.2.0")! > SemanticVersion("v0.1.9")!)
    #expect(SemanticVersion("v1.0.0")! > SemanticVersion("v0.9.9")!)
    #expect(SemanticVersion("v0.1.7")! == SemanticVersion("0.1.7")!)
    #expect(SemanticVersion("v0.1.7-beta.1")! == SemanticVersion("0.1.7")!)
}

@Test func fleetClientSessionsDisableDiskCacheAndCookies() {
    let cfg = FleetClient.makeSessionConfiguration(requestTimeout: 10, resourceTimeout: 20)
    #expect(cfg.urlCache == nil)
    #expect(cfg.httpCookieStorage == nil)
    #expect(cfg.httpShouldSetCookies == false)
    #expect(cfg.requestCachePolicy == .reloadIgnoringLocalCacheData)
    #expect(cfg.timeoutIntervalForRequest == 10)
    #expect(cfg.timeoutIntervalForResource == 20)
}

@Test @MainActor func liveHistoryMergesAfterInitialSnapshotAndEnforcesCap() throws {
    let store = FleetStore(
        loadSavedData: false,
        tokenLoader: { _ in nil },
        unauthorizedRetryDelay: .milliseconds(20)
    )
    let host = FleetHostConfig(name: "test-mac", address: "127.0.0.1", port: 9470, isLocal: true)
    store.hosts = [host]
    store.states = [host.id: HostRuntimeState()]

    // Simulate the initial SSE snapshot arriving (and repeating) before /v1/history returns.
    let baseTs: Int64 = 1_700_000_000_000
    let liveSnap = try makeSampleSnapshot(timestamp: baseTs + 245 * 2000, cpuTotalPct: 88.0)
    store.handleStreamMessage(.snapshot(liveSnap), for: host)
    store.handleStreamMessage(.snapshot(liveSnap), for: host)

    let state = try #require(store.states[host.id])
    #expect(state.status == .online)
    #expect(state.livePoints.count == 1)

    // Backfill 246 history points (including an overlapping timestamp at index 245 with older cpuPct).
    let itemsJSON = (0...245).map { i in
        """
        {"timestamp":\(baseTs + Int64(i) * 2000),"cpu_pct":12.0,"cpu_max_pct":12.0,"mem_used_pct":50.0,"mem_max_pct":50.0,"mem_pressure_pct":20.0,"swap_used_pct":0.0,"disk_primary_pct":50.0,"disk_read_bps":0,"disk_write_bps":0,"net_up_bps":0,"net_down_bps":0,"top_cpu_proc":null,"top_mem_proc":null}
        """
    }.joined(separator: ",")
    let history = try FleetJSON.makeDecoder().decode([HistoryPoint].self, from: Data("[\(itemsJSON)]".utf8))
    state.mergeLiveHistory(history)

    let expectedFirst: Int64 = baseTs + 6 * 2000
    let expectedLast: Int64 = baseTs + 245 * 2000
    #expect(state.livePoints.count == 240)
    #expect(state.livePoints.first?.timestamp == expectedFirst)
    #expect(state.livePoints.last?.timestamp == expectedLast)
    // Existing live sample wins on identical timestamp rather than being overwritten.
    #expect(state.livePoints.last?.cpuPct == 88.0)

    // One newer live snapshot pushes out the oldest point while maintaining the 240-point cap.
    let newer = try makeSampleSnapshot(timestamp: baseTs + 246 * 2000, cpuTotalPct: 55.0)
    store.handleStreamMessage(.snapshot(newer), for: host)
    let expectedAfterPushFirst: Int64 = baseTs + 7 * 2000
    let expectedAfterPushLast: Int64 = baseTs + 246 * 2000
    #expect(state.livePoints.count == 240)
    #expect(state.livePoints.first?.timestamp == expectedAfterPushFirst)
    #expect(state.livePoints.last?.timestamp == expectedAfterPushLast)
}

@Test @MainActor func repeatedDownsampledHistoryRefreshesDoNotInterleave() throws {
    let store = FleetStore(
        loadSavedData: false,
        tokenLoader: { _ in nil },
        unauthorizedRetryDelay: .milliseconds(20)
    )
    let host = FleetHostConfig(name: "test-mac", address: "127.0.0.1", port: 9470, isLocal: true)
    store.hosts = [host]
    store.states = [host.id: HostRuntimeState()]
    let state = try #require(store.states[host.id])

    func decodeBuckets(_ timestamps: [Int64]) throws -> [HistoryPoint] {
        let items = timestamps.map { ts in
            """
            {"timestamp":\(ts),"cpu_pct":20.0,"cpu_max_pct":20.0,"mem_used_pct":50.0,"mem_max_pct":50.0,"mem_pressure_pct":20.0,"swap_used_pct":0.0,"disk_primary_pct":50.0,"disk_read_bps":0,"disk_write_bps":0,"net_up_bps":0,"net_down_bps":0,"top_cpu_proc":null,"top_mem_proc":null}
            """
        }.joined(separator: ",")
        return try FleetJSON.makeDecoder().decode([HistoryPoint].self, from: Data("[\(items)]".utf8))
    }

    // Two successive 15m refreshes shifted by one 2s sample (225 buckets each, 4s apart).
    let baseTs: Int64 = 1_700_000_000_000
    let firstBackfill = try decodeBuckets((0..<225).map { baseTs + Int64($0) * 4000 })
    let secondBackfill = try decodeBuckets((0..<225).map { baseTs + 2000 + Int64($0) * 4000 })

    state.mergeLiveHistory(firstBackfill)
    #expect(state.livePoints.count == 225)

    // A live sample arrives at the exact boundary of the second backfill plus one newer sample.
    let atBoundary = try makeSampleSnapshot(timestamp: baseTs + 2000 + 224 * 4000, cpuTotalPct: 77.0)
    let afterBoundary = try makeSampleSnapshot(timestamp: baseTs + 2000 + 224 * 4000 + 2000, cpuTotalPct: 66.0)
    store.handleStreamMessage(.snapshot(atBoundary), for: host)
    store.handleStreamMessage(.snapshot(afterBoundary), for: host)

    // Second shifted backfill replaces the first instead of interleaving 450 buckets and truncating.
    state.mergeLiveHistory(secondBackfill)
    let expectedFirstTs: Int64 = baseTs + 2000
    let expectedLastTs: Int64 = baseTs + 2000 + 224 * 4000 + 2000
    #expect(state.livePoints.count == 226)
    #expect(state.livePoints.first?.timestamp == expectedFirstTs)
    #expect(state.livePoints.last?.timestamp == expectedLastTs)
    #expect(state.livePoints[224].cpuPct == 77.0)
    #expect(state.livePoints[225].cpuPct == 66.0)
}

@Test @MainActor func streamReloadsTokenAfterUnauthorizedAndRecovers() async throws {
    // Returns 401 until the client sends `Bearer recovered-tok`, then serves one snapshot.
    let server = try LoopbackServer { request in
        guard request.contains("Authorization: Bearer recovered-tok") else {
            return LoopbackServer.response(status: "401 Unauthorized")
        }
        guard request.hasPrefix("GET /v1/stream?") else {
            return LoopbackServer.response(status: "404 Not Found")
        }
        return LoopbackServer.eventStream([snapshotMessage(timestamp: 1_000)])
    }

    final class TokenBox: @unchecked Sendable {
        private let lock = NSLock()
        private var calls = 0
        func load(_: UUID) -> String? {
            lock.lock()
            defer { lock.unlock() }
            calls += 1
            // First lookup simulates a transient Keychain failure at startup; subsequent lookups succeed.
            return calls == 1 ? nil : "recovered-tok"
        }
        var callCount: Int {
            lock.lock()
            defer { lock.unlock() }
            return calls
        }
    }

    let tokens = TokenBox()
    let store = FleetStore(
        loadSavedData: false,
        tokenLoader: { id in tokens.load(id) },
        unauthorizedRetryDelay: .milliseconds(30)
    )
    let host = FleetHostConfig(name: "auth-host", address: "127.0.0.1", port: server.port, isLocal: false, enabled: true)
    store.hosts = [host]
    store.states = [host.id: HostRuntimeState()]
    store.startAllStreams()
    defer {
        store.stopAllStreams()
        server.stop()
    }

    let deadline = ContinuousClock.now + .seconds(3)
    while ContinuousClock.now < deadline {
        if store.states[host.id]?.snapshot != nil {
            break
        }
        try await Task.sleep(for: .milliseconds(20))
    }

    #expect(tokens.callCount >= 2)
    #expect(store.states[host.id]?.snapshot?.host.hostname == "linux-tower")
    #expect(store.states[host.id]?.livePoints.count == 1)
}

@Test @MainActor func onlyTheOpenHostFetchesFullSnapshots() async throws {
    // An agent under load streams full snapshots, but it stops measuring each app's traffic when
    // nobody has asked for one lately. So the open host has to be asked even then.
    let openServer = try LoopbackServer { request in
        if request.hasPrefix("GET /v1/stream?detail=summary ") {
            return LoopbackServer.eventStream([snapshotMessage(timestamp: 1_000)])
        }
        if request.hasPrefix("GET /v1/snapshot ") {
            return LoopbackServer.response(body: sampleSnapshotJSON(timestamp: 3_000))
        }
        return LoopbackServer.response(status: "404 Not Found")
    }
    let backgroundServer = try LoopbackServer { request in
        guard request.hasPrefix("GET /v1/stream?detail=summary ") else {
            return LoopbackServer.response(status: "404 Not Found")
        }
        return LoopbackServer.eventStream([snapshotMessage(timestamp: 1_000), summaryMessage(timestamp: 3_000)])
    }

    let store = FleetStore(
        loadSavedData: false,
        tokenLoader: { _ in nil },
        unauthorizedRetryDelay: .milliseconds(20)
    )
    let openHost = FleetHostConfig(name: "open", address: "127.0.0.1", port: openServer.port)
    let backgroundHost = FleetHostConfig(name: "background", address: "127.0.0.1", port: backgroundServer.port)
    store.hosts = [openHost, backgroundHost]
    store.selectedHostID = openHost.id
    store.isShowingDetails = true
    store.startAllStreams()
    defer {
        store.stopAllStreams()
        openServer.stop()
        backgroundServer.stop()
    }

    let open = try #require(store.states[openHost.id])
    let background = try #require(store.states[backgroundHost.id])
    let deadline = ContinuousClock.now + .seconds(3)
    while ContinuousClock.now < deadline,
          open.snapshot?.timestamp != 3_000 || background.summary?.point.timestamp != 3_000 {
        try await Task.sleep(for: .milliseconds(20))
    }

    #expect(open.snapshot?.timestamp == 3_000)

    // A summary updates the live values and alerts, and keeps the last details received.
    #expect(background.summary?.point.cpuPct == 95)
    #expect(background.summary?.pressureLevel == .critical)
    #expect(background.activeAlerts.map(\.id) == ["memory"])
    #expect(background.livePoints.map(\.timestamp) == [1_000, 3_000])
    #expect(background.snapshot?.timestamp == 1_000)
    // Asking for full snapshots makes an agent scan every app's network traffic.
    #expect(!backgroundServer.requests.contains { $0.hasPrefix("GET /v1/snapshot ") })
}

@Test @MainActor func alertsArriveWhileTheOpenHostIsSlowToSendDetails() async throws {
    let detailsReady = DispatchSemaphore(value: 0)
    let server = try LoopbackServer { request in
        if request.hasPrefix("GET /v1/stream?") {
            return LoopbackServer.eventStream([
                summaryMessage(timestamp: 3_000),
                """
                {"type":"event","data":{"id":7,"timestamp":3000,"kind":"alert_triggered","severity":"critical","title":"High Memory Pressure","detail":"97%","metric":"memory"}}
                """,
            ])
        }
        if request.hasPrefix("GET /v1/snapshot ") {
            detailsReady.wait()
            return LoopbackServer.response(body: sampleSnapshotJSON(timestamp: 3_000))
        }
        return LoopbackServer.response(status: "404 Not Found")
    }

    let store = FleetStore(
        loadSavedData: false,
        tokenLoader: { _ in nil },
        unauthorizedRetryDelay: .milliseconds(20)
    )
    let host = FleetHostConfig(name: "slow", address: "127.0.0.1", port: server.port)
    store.hosts = [host]
    store.selectedHostID = host.id
    store.isShowingDetails = true
    store.startAllStreams()
    defer {
        store.stopAllStreams()
        server.stop()
        detailsReady.signal()
    }

    let state = try #require(store.states[host.id])
    var deadline = ContinuousClock.now + .seconds(3)
    while ContinuousClock.now < deadline, state.events.isEmpty {
        try await Task.sleep(for: .milliseconds(20))
    }
    #expect(state.events.map(\.id) == [7])
    #expect(state.snapshot == nil)

    detailsReady.signal()
    deadline = ContinuousClock.now + .seconds(3)
    while ContinuousClock.now < deadline, state.snapshot == nil {
        try await Task.sleep(for: .milliseconds(20))
    }
    #expect(state.snapshot?.timestamp == 3_000)
}

@Test @MainActor func refreshingDetailsSkipsLateRepliesAndPausedHosts() async throws {
    let server = try LoopbackServer { _ in LoopbackServer.response(body: sampleSnapshotJSON(timestamp: 1_000)) }
    defer { server.stop() }
    let store = FleetStore(
        loadSavedData: false,
        tokenLoader: { _ in nil },
        unauthorizedRetryDelay: .milliseconds(20)
    )
    var host = FleetHostConfig(name: "box", address: "127.0.0.1", port: server.port)
    store.hosts = [host]
    let state = HostRuntimeState()
    store.states = [host.id: state]

    // The stream has already delivered something newer than this reply.
    store.handleStreamMessage(.snapshot(try makeSampleSnapshot(timestamp: 3_000)), for: host)
    store.refreshSnapshot(for: host.id)
    let deadline = ContinuousClock.now + .seconds(3)
    while ContinuousClock.now < deadline, state.isRefreshingSnapshot {
        try await Task.sleep(for: .milliseconds(20))
    }
    #expect(server.requests.count == 1)
    #expect(state.snapshot?.timestamp == 3_000)

    host.enabled = false
    store.hosts = [host]
    store.refreshSnapshot(for: host.id)
    #expect(!state.isRefreshingSnapshot)
}

@Test @MainActor func hostRuntimeStateSkipsNotificationsWhenSummaryFieldsAreUnchanged() throws {
    let state = HostRuntimeState()
    let snap1 = try makeSampleSnapshot(timestamp: 1_700_000_000_000, cpuTotalPct: 20.0)
    state.snapshot = snap1
    #expect(state.hostOs == .linux)
    #expect(state.activeAlerts.isEmpty)

    // A second snapshot with different CPU telemetry but identical OS and activeAlerts must NOT
    // trigger Observation notifications for hostOs, activeAlerts, or highestAlertSeverity.
    final class Flag: @unchecked Sendable { var fired = false }
    let unchangedFlag = Flag()
    withObservationTracking {
        _ = state.hostOs
        _ = state.activeAlerts
        _ = state.highestAlertSeverity
    } onChange: {
        unchangedFlag.fired = true
    }

    let snap2 = try makeSampleSnapshot(timestamp: 1_700_000_002_000, cpuTotalPct: 75.0)
    state.snapshot = snap2
    #expect(!unchangedFlag.fired)

    // An actual alert change MUST notify observers.
    let alertFlag = Flag()
    withObservationTracking {
        _ = state.activeAlerts
        _ = state.highestAlertSeverity
    } onChange: {
        alertFlag.fired = true
    }

    let alertSnapJSON = sampleSnapshotJSON(timestamp: 1_700_000_004_000).replacingOccurrences(
        of: "\"active_alerts\": []",
        with: "\"active_alerts\": [{\"id\":\"cpu\",\"metric\":\"cpu\",\"severity\":\"critical\",\"title\":\"High CPU\",\"detail\":\"99%\",\"value\":99.0,\"threshold\":97.0,\"triggered_at\":1700000004000,\"top_process\":\"cargo\"}]"
    )
    state.snapshot = try FleetJSON.makeDecoder().decode(HostSnapshot.self, from: Data(alertSnapJSON.utf8))
    #expect(alertFlag.fired)
    #expect(state.activeAlerts.count == 1)
    #expect(state.highestAlertSeverity == .critical)
}

@Test @MainActor func chartCurveClampsMonotoneSplinesHandlesExtremesAndExposesAccessibility() throws {
    let plotRect = CGRect(x: 0, y: 5, width: 300, height: 58)
    let stepJSON = """
    [
      {"timestamp":1000,"cpu_pct":0.0,"cpu_max_pct":0.0,"mem_used_pct":0.0,"mem_max_pct":0.0,"mem_pressure_pct":0.0,"swap_used_pct":0.0,"disk_primary_pct":0.0,"disk_read_bps":0,"disk_write_bps":0,"net_up_bps":0,"net_down_bps":0,"top_cpu_proc":null,"top_mem_proc":null},
      {"timestamp":2000,"cpu_pct":0.0,"cpu_max_pct":0.0,"mem_used_pct":0.0,"mem_max_pct":0.0,"mem_pressure_pct":0.0,"swap_used_pct":0.0,"disk_primary_pct":0.0,"disk_read_bps":0,"disk_write_bps":0,"net_up_bps":0,"net_down_bps":0,"top_cpu_proc":null,"top_mem_proc":null},
      {"timestamp":3000,"cpu_pct":100.0,"cpu_max_pct":100.0,"mem_used_pct":100.0,"mem_max_pct":100.0,"mem_pressure_pct":100.0,"swap_used_pct":0.0,"disk_primary_pct":0.0,"disk_read_bps":0,"disk_write_bps":0,"net_up_bps":0,"net_down_bps":0,"top_cpu_proc":null,"top_mem_proc":null},
      {"timestamp":4000,"cpu_pct":100.0,"cpu_max_pct":100.0,"mem_used_pct":100.0,"mem_max_pct":100.0,"mem_pressure_pct":100.0,"swap_used_pct":0.0,"disk_primary_pct":0.0,"disk_read_bps":0,"disk_write_bps":0,"net_up_bps":0,"net_down_bps":0,"top_cpu_proc":null,"top_mem_proc":null}
    ]
    """
    let stepPoints = try FleetJSON.makeDecoder().decode([HistoryPoint].self, from: Data(stepJSON.utf8))
    let coords = ChartCurve.plotPoints(from: stepPoints, maxY: 100, plotRect: plotRect, value: \.cpuPct)
    let path = ChartCurve.monotonePath(through: coords)
    // Fritsch-Carlson clamping must never push Bezier control points outside the plot bounds.
    let bounds = path.boundingRect
    #expect(bounds.minY >= plotRect.minY - 0.01)
    #expect(bounds.maxY <= plotRect.maxY + 0.01)

    // Extreme Int64 timestamps and UInt64.max throughput values must never overflow or trap.
    let extremeJSON = """
    [
      {"timestamp":\(Int64.min),"cpu_pct":10.0,"cpu_max_pct":10.0,"mem_used_pct":10.0,"mem_max_pct":10.0,"mem_pressure_pct":10.0,"swap_used_pct":0.0,"disk_primary_pct":0.0,"disk_read_bps":\(UInt64.max),"disk_write_bps":\(UInt64.max),"net_up_bps":\(UInt64.max),"net_down_bps":\(UInt64.max),"top_cpu_proc":null,"top_mem_proc":null},
      {"timestamp":\(Int64.max),"cpu_pct":90.0,"cpu_max_pct":90.0,"mem_used_pct":90.0,"mem_max_pct":90.0,"mem_pressure_pct":90.0,"swap_used_pct":0.0,"disk_primary_pct":0.0,"disk_read_bps":\(UInt64.max),"disk_write_bps":\(UInt64.max),"net_up_bps":\(UInt64.max),"net_down_bps":\(UInt64.max),"top_cpu_proc":null,"top_mem_proc":null}
    ]
    """
    let extremePoints = try FleetJSON.makeDecoder().decode([HistoryPoint].self, from: Data(extremeJSON.utf8))
    let extremeCoords = ChartCurve.plotPoints(from: extremePoints, maxY: 100, plotRect: plotRect, value: \.cpuPct)
    #expect(extremeCoords.count == 2)
    #expect(ChartCurve.clampedUInt64(Double(UInt64.max) * 1.15) > 0)
    #expect(ChartCurve.clampedUInt64(.nan) == 0)
    let extremeDualDesc = DualThroughputChart(
        points: extremePoints,
        primary: \.netUpBps,
        secondary: \.netDownBps,
        primaryColor: .red,
        secondaryColor: .blue
    ).makeChartDescriptor()
    #expect(extremeDualDesc.series.count == 2)

    // Both charts expose domain-accurate VoiceOver Audio Graph descriptors and adaptive time axes.
    let spark = MetricSparkline(points: stepPoints, value: \.cpuPct, tint: .blue, title: "CPU Usage")
    let sparkDesc = spark.makeChartDescriptor()
    #expect(sparkDesc.title == "CPU Usage")
    #expect(sparkDesc.series.count == 1)
    #expect(sparkDesc.series[0].name == "CPU Usage")
    #expect(sparkDesc.series[0].dataPoints.count == 4)

    let diskJSON = """
    [
      {"timestamp":1700000000000,"cpu_pct":10.0,"cpu_max_pct":10.0,"mem_used_pct":10.0,"mem_max_pct":10.0,"mem_pressure_pct":10.0,"swap_used_pct":0.0,"disk_primary_pct":50.0,"disk_read_bps":1048576,"disk_write_bps":262144,"net_up_bps":0,"net_down_bps":0,"top_cpu_proc":null,"top_mem_proc":null},
      {"timestamp":1700000002000,"cpu_pct":20.0,"cpu_max_pct":20.0,"mem_used_pct":20.0,"mem_max_pct":20.0,"mem_pressure_pct":20.0,"swap_used_pct":0.0,"disk_primary_pct":50.0,"disk_read_bps":2097152,"disk_write_bps":524288,"net_up_bps":0,"net_down_bps":0,"top_cpu_proc":null,"top_mem_proc":null}
    ]
    """
    let diskPoints = try FleetJSON.makeDecoder().decode([HistoryPoint].self, from: Data(diskJSON.utf8))
    let dual = DualThroughputChart(
        points: diskPoints,
        primary: \.diskWriteBps,
        secondary: \.diskReadBps,
        primaryColor: .orange,
        secondaryColor: .blue,
        title: "Disk Throughput",
        primaryLabel: "Write",
        secondaryLabel: "Read"
    )
    let dualDesc = dual.makeChartDescriptor()
    #expect(dualDesc.title == "Disk Throughput")
    #expect(dualDesc.series.map(\.name) == ["Read", "Write"])
    #expect(dualDesc.series[0].dataPoints.last?.yValue?.__number == 2_097_152)
    #expect(dualDesc.series[1].dataPoints.last?.yValue?.__number == 524_288)
    let summary = try #require(dualDesc.summary)
    #expect(summary.contains("Write 512 KB/s"))
    #expect(summary.contains("Read 2.0 MB/s"))
    #expect(!summary.contains("Outbound"))
    #expect(!summary.contains("Inbound"))

    // Adaptive time-axis formatting distinguishes live 2s samples (seconds) and 7-day spans (dates).
    let liveAxis = ChartCurve.timeAxisDescriptor(for: diskPoints)
    #expect(liveAxis.valueDescriptionProvider(1_700_000_000.0) != liveAxis.valueDescriptionProvider(1_700_000_002.0))

    let sevenDayJSON = """
    [
      {"timestamp":1700000000000,"cpu_pct":10.0,"cpu_max_pct":10.0,"mem_used_pct":10.0,"mem_max_pct":10.0,"mem_pressure_pct":10.0,"swap_used_pct":0.0,"disk_primary_pct":50.0,"disk_read_bps":0,"disk_write_bps":0,"net_up_bps":0,"net_down_bps":0,"top_cpu_proc":null,"top_mem_proc":null},
      {"timestamp":1700604800000,"cpu_pct":20.0,"cpu_max_pct":20.0,"mem_used_pct":20.0,"mem_max_pct":20.0,"mem_pressure_pct":20.0,"swap_used_pct":0.0,"disk_primary_pct":50.0,"disk_read_bps":0,"disk_write_bps":0,"net_up_bps":0,"net_down_bps":0,"top_cpu_proc":null,"top_mem_proc":null}
    ]
    """
    let sevenDayPoints = try FleetJSON.makeDecoder().decode([HistoryPoint].self, from: Data(sevenDayJSON.utf8))
    let weekAxis = ChartCurve.timeAxisDescriptor(for: sevenDayPoints)
    #expect(weekAxis.valueDescriptionProvider(1_700_000_000.0) != weekAxis.valueDescriptionProvider(1_700_604_800.0))
}

@MainActor private func testStore(port: Int) -> (FleetStore, FleetHostConfig, HostRuntimeState) {
    let store = FleetStore(loadSavedData: false, tokenLoader: { _ in nil }, unauthorizedRetryDelay: .seconds(2))
    let host = FleetHostConfig(name: "test", address: "127.0.0.1", port: port)
    let state = HostRuntimeState()
    store.hosts = [host]
    store.states[host.id] = state
    store.selectedHostID = host.id
    return (store, host, state)
}

@Test @MainActor func staleDetailCaptionWaitsForMissedReplies() throws {
    let (store, host, state) = testStore(port: 9470)
    store.handleStreamMessage(.snapshot(try makeSampleSnapshot(timestamp: 1_000)), for: host)
    func summary(_ time: Int64) throws {
        let data = Data(summaryMessage(timestamp: time).utf8)
        store.handleStreamMessage(try FleetJSON.makeDecoder().decode(StreamMessage.self, from: data), for: host)
    }

    try summary(3_000)
    #expect(!state.detailsAreStale)
    try summary(13_000)
    #expect(state.detailsAreStale)
    state.snapshot = try makeSampleSnapshot(timestamp: 13_000)
    #expect(!state.detailsAreStale)
    state.sampleInterval = 30
    try summary(43_000)
    #expect(!state.detailsAreStale)
    try summary(133_000)
    #expect(state.detailsAreStale)
    state.status = .offline("No connection")
    #expect(!state.detailsAreStale)
}

@Test @MainActor func slowDetailsAdvanceWithoutRegressingSummaryOrAlerts() async throws {
    let gate = DispatchSemaphore(value: 0)
    let server = try LoopbackServer { _ in
        gate.wait()
        return LoopbackServer.response(body: sampleSnapshotJSON(timestamp: 3_000))
    }
    defer { server.stop(); gate.signal() }
    let (store, host, state) = testStore(port: server.port)
    store.handleStreamMessage(.snapshot(try makeSampleSnapshot(timestamp: 1_000)), for: host)
    store.refreshSnapshot(for: host.id)
    let newer = try FleetJSON.makeDecoder().decode(StreamMessage.self, from: Data(summaryMessage(timestamp: 5_000).utf8))
    store.handleStreamMessage(newer, for: host)
    let received = state.lastSample
    store.handleStreamMessage(.snapshot(try makeSampleSnapshot(timestamp: 1_000)), for: host)
    #expect(state.lastSample == received)
    gate.signal()
    await state.detailRequest?.value
    #expect(state.snapshot?.timestamp == 3_000)
    #expect(state.summary?.point.timestamp == 5_000)
    #expect(state.activeAlerts.map(\.id) == ["memory"])
    #expect(state.livePoints.map(\.timestamp) == [1_000, 5_000])
}

@Test @MainActor func eventBackfillMergesWithStreamAndDoesNotNotifyTwice() async throws {
    let gate = DispatchSemaphore(value: 0)
    let server = try LoopbackServer { _ in
        gate.wait()
        return LoopbackServer.response(body: #"{"events":[]}"#)
    }
    defer { server.stop(); gate.signal() }
    let (store, host, state) = testStore(port: server.port)
    final class Counter: @unchecked Sendable {
        private let lock = NSLock()
        private var value = 0
        func add() { lock.withLock { value += 1 } }
        var count: Int { lock.withLock { value } }
    }
    let notifications = Counter()
    store.onNotification = { _ in notifications.add() }
    let refresh = Task { await store.refreshEvents(for: host.id) }
    let deadline = ContinuousClock.now + .seconds(2)
    while server.requests.isEmpty && ContinuousClock.now < deadline {
        try await Task.sleep(for: .milliseconds(5))
    }
    let event = FleetEvent(id: 7, timestamp: 3000, kind: .alertTriggered, severity: .critical, metric: "cpu",
                           title: "Test", detail: "", processName: nil, processPid: nil, value: nil)
    store.handleStreamMessage(.event(event), for: host)
    gate.signal()
    await refresh.value
    #expect(state.events.map(\.id) == [7])
    store.handleStreamMessage(.event(event), for: host)
    #expect(notifications.count == 1)
    #expect(state.lastSample == nil)
}

@Test @MainActor func detailsFollowTabAndReleaseOnClose() async throws {
    let json = sampleSnapshotJSON(timestamp: 3_000)
        .replacingOccurrences(of: "\"active_alerts\": []", with: "\"processes_scanned\": false, \"active_alerts\": []")
    let server = try LoopbackServer { _ in LoopbackServer.response(body: json) }
    defer { server.stop() }
    let (store, host, state) = testStore(port: server.port)
    let snapshot = try FleetJSON.makeDecoder().decode(HostSnapshot.self, from: Data(json.utf8))
    store.handleStreamMessage(.snapshot(snapshot), for: host)
    #expect(state.detailsAreStale)
    #expect(state.livePoints.first?.topCpuProc == nil)
    #expect(state.livePoints.first?.topMemProc == nil)
    store.isShowingDetails = true
    await state.detailRequest?.value
    store.selectedTab = .network
    await state.detailRequest?.value
    store.showingEvents = true
    let deadline = ContinuousClock.now + .seconds(2)
    while server.requests.count < 3 && ContinuousClock.now < deadline {
        try await Task.sleep(for: .milliseconds(5))
    }
    #expect(server.requests.map { String($0.prefix(through: $0.firstIndex(of: "&") ?? $0.startIndex)) } ==
        ["GET /v1/snapshot?detail=usage&", "GET /v1/snapshot?detail=network&", "HEAD /v1/snapshot?detail=closed&"])
    #expect(state.liveLimit == 30)
    store.isShowingDetails = false
}

@Test @MainActor func historyRequestsCoalesceAndCacheOnlyRecentWindows() async throws {
    let server = try LoopbackServer { _ in
        LoopbackServer.response(body: #"{"window":"7d","resolution_secs":2520,"points":[]}"#)
    }
    defer { server.stop() }
    let (store, host, state) = testStore(port: server.port)
    async let one: Void = store.refreshHistory(for: host.id, window: .sevenDays)
    async let two: Void = store.refreshHistory(for: host.id, window: .sevenDays)
    _ = await (one, two)
    #expect(server.requests.count == 1)
    await store.refreshHistory(for: host.id, window: .sixHours)
    await store.refreshHistory(for: host.id, window: .oneHour)
    #expect(state.historyByWindow.count == 2)
    #expect(state.historyByWindow[.sevenDays] == nil)
}

@Test @MainActor func aStoppedHostCannotAcceptAnOldDetailReply() async throws {
    let gate = DispatchSemaphore(value: 0)
    let server = try LoopbackServer { _ in
        gate.wait()
        return LoopbackServer.response(body: sampleSnapshotJSON(timestamp: 999_999))
    }
    defer { server.stop(); gate.signal() }
    let (store, host, state) = testStore(port: server.port)
    store.refreshSnapshot(for: host.id)
    let old = state.detailRequest
    store.stopAllStreams()
    gate.signal()
    await old?.value
    #expect(state.snapshot == nil)
    #expect(!state.isRefreshingSnapshot)
}

@Test @MainActor func onlyNewSamplesAdvanceTheCadenceDeadline() throws {
    let (store, host, state) = testStore(port: 9470)
    let start = SuspendingClock.now
    let snapshot = try makeSampleSnapshot(timestamp: 5_000)
    store.handleStreamMessage(.snapshot(snapshot), for: host)
    let first = try #require(state.lastSample)
    #expect(state.sampleDeadline(since: start) == first + .seconds(10))
    store.handleStreamMessage(.snapshot(snapshot), for: host)
    store.handleStreamMessage(.event(FleetEvent(
        id: 8, timestamp: 6_000, kind: .alertResolved, severity: .info, metric: "cpu",
        title: "Test", detail: "", processName: nil, processPid: nil, value: nil
    )), for: host)
    state.sampleInterval = 30
    #expect(state.sampleDeadline(since: start) == first + .seconds(90))
    store.handleStreamMessage(.snapshot(try makeSampleSnapshot(timestamp: 7_000)), for: host)
    #expect(try #require(state.lastSample) > first)
}

private func sampleHealthJSON(status: String) -> String {
    """
    {"status":"\(status)","version":"0.1.25","hostname":"test","os":"linux","os_version":"test",
    "arch":"arm64","uptime_secs":120,"boot_id":"abc-123","cpu_model":"test","cpu_cores":4,
    "memory_total_bytes":1024}
    """
}

@Test @MainActor func criticalDisconnectsRequireAwakeTimeAndNotifyOncePerOutage() async throws {
    let server = try LoopbackServer { _ in LoopbackServer.response(body: sampleHealthJSON(status: "stale")) }
    defer { server.stop() }
    let (store, host, state) = testStore(port: server.port)
    let (notices, sink) = AsyncStream<String>.makeStream()
    store.onNotification = { sink.yield($0.title) }
    store.handleStreamMessage(.snapshot(try makeSampleSnapshot(timestamp: 1_000)), for: host)
    let received = try #require(state.lastSample)
    // A minute passed on the wall clock while the Mac slept.
    state.lastSeenAt = Date(timeIntervalSinceNow: -60)
    await store.refreshHealth(for: host.id)
    #expect(!state.status.isOnline)
    #expect(state.lastSample == received)

    // A new sample ends the first outage. Only the next one lasts long
    // enough while awake, even if the wall clock moves backwards.
    store.handleStreamMessage(.snapshot(try makeSampleSnapshot(timestamp: 3_000)), for: host)
    state.lastSeenAt = Date(timeIntervalSinceNow: 60)
    state.lastSample = .now - .seconds(26)
    store.onNotification = { sink.yield("awake " + $0.title) }
    await store.refreshHealth(for: host.id)
    await store.refreshHealth(for: host.id)
    sink.finish()
    var titles: [String] = []
    for await title in notices { titles.append(title) }
    #expect(titles == ["awake test Unreachable"])
}

@Test @MainActor func legacyHealthAllowsSlowSamplesAndLearnsTheirCadence() async throws {
    let health = sampleHealthJSON(status: "ok")
    let server = try LoopbackServer { _ in LoopbackServer.response(body: health) }
    defer { server.stop() }
    let (store, host, state) = testStore(port: server.port)
    let start = SuspendingClock.now
    store.handleStreamMessage(.snapshot(try makeSampleSnapshot(timestamp: 1_000)), for: host)
    await store.refreshHealth(for: host.id)
    #expect(state.agentVersion == "0.1.25")
    #expect(state.sampleDeadline(since: start) == nil)
    state.cancelRequests()
    let reconnect = SuspendingClock.now
    #expect(state.sampleDeadline(since: reconnect) == reconnect + .seconds(10))
    store.handleStreamMessage(.snapshot(try makeSampleSnapshot(timestamp: 1_000)), for: host)
    #expect(state.sampleDeadline(since: reconnect) == nil)
    store.handleStreamMessage(.snapshot(try makeSampleSnapshot(timestamp: 31_000)), for: host)
    let second = try #require(state.lastSample)
    #expect(state.sampleDeadline(since: start) == second + .seconds(90))
}

@Test @MainActor func clockCorrectionNeedsAdvancingSamplesBeforeResettingCharts() throws {
    let (store, host, state) = testStore(port: 9470)
    store.handleStreamMessage(.snapshot(try makeSampleSnapshot(timestamp: 900_000)), for: host)
    let original = try #require(state.lastSample)
    let earlier = try makeSampleSnapshot(timestamp: 1_000)
    store.handleStreamMessage(.snapshot(earlier), for: host)
    store.handleStreamMessage(.snapshot(earlier), for: host)
    #expect(state.lastSample == original)
    #expect(state.livePoints.map(\.timestamp) == [900_000])
    let corrected = try FleetJSON.makeDecoder().decode(StreamMessage.self, from: Data(summaryMessage(timestamp: 3_000).utf8))
    store.handleStreamMessage(corrected, for: host)
    #expect(try #require(state.lastSample) > original)
    #expect(state.summary?.point.timestamp == 3_000)
    #expect(state.livePoints.map(\.timestamp) == [3_000])
    #expect(state.snapshot?.timestamp != 900_000)
}

@Test @MainActor func aRecreatedEventDatabaseResumesNotificationsOnThePageOrStream() async throws {
    let response = #"{"events":[{"id":1,"timestamp":9000,"kind":"alert_triggered","severity":"warning","title":"new","detail":"CPU"}]}"#
    let server = try LoopbackServer { _ in LoopbackServer.response(body: response) }
    defer { server.stop() }
    let page = try FleetJSON.makeDecoder().decode(EventsResponse.self, from: Data(response.utf8))
    let fresh = try #require(page.events.first)
    for streamFirst in [false, true] {
        let (store, host, state) = testStore(port: server.port)
        state.eventsSeeded = true
        state.eventHighWater = 80
        state.events = [FleetEvent(id: streamFirst ? 1 : 80, timestamp: 8_000, kind: .alertTriggered,
                                  severity: .critical, metric: nil, title: "previous", detail: "",
                                  processName: nil, processPid: nil, value: nil)]
        let (notices, sink) = AsyncStream<String>.makeStream()
        store.onNotification = { sink.yield($0.title) }
        if streamFirst {
            store.handleStreamMessage(.event(fresh), for: host)
            #expect(state.events == [fresh])
        }
        await store.refreshEvents(for: host.id)
        #expect(state.eventHighWater == 1)
        #expect(state.events == [fresh])
        store.handleStreamMessage(.event(fresh), for: host)
        await store.refreshEvents(for: host.id)
        sink.finish()
        var titles: [String] = []
        for await title in notices { titles.append(title) }
        #expect(titles == ["test: new"])
    }
}

@Test @MainActor func databaseIdentitySeparatesEventsEvenIfTheAgentClockWentBack() async throws {
    let response = #"{"store_id":"new","events":[{"id":1,"timestamp":1000,"kind":"alert_triggered","severity":"warning","title":"new","detail":"CPU"}]}"#
    let server = try LoopbackServer { _ in LoopbackServer.response(body: response) }
    defer { server.stop() }
    let (store, host, state) = testStore(port: server.port)
    let (notices, sink) = AsyncStream<String>.makeStream()
    store.onNotification = { sink.yield($0.title) }
    let old = #"{"type":"event","store_id":"old","data":{"id":80,"timestamp":8000,"kind":"alert_triggered","severity":"warning","title":"old","detail":"CPU"}}"#
    store.handleStreamMessage(try FleetJSON.makeDecoder().decode(StreamMessage.self, from: Data(old.utf8)), for: host)
    state.eventHighWater = 80
    state.eventsSeeded = true
    await store.refreshEvents(for: host.id)
    #expect(state.events.map(\.id) == [1])
    #expect(state.eventHighWater == 1)
    let next = old.replacingOccurrences(of: "old", with: "next")
    store.handleStreamMessage(try FleetJSON.makeDecoder().decode(StreamMessage.self, from: Data(next.utf8)), for: host)
    #expect(state.events.map(\.title) == ["next"])
    sink.finish()
    var titles: [String] = []
    for await title in notices { titles.append(title) }
    #expect(titles == ["test: old", "test: new", "test: next"])
}

@Test @MainActor func aLiveStoreChangeRejectsAnInFlightPageFromThePreviousStore() async throws {
    let gate = DispatchSemaphore(value: 0)
    let server = try LoopbackServer { _ in
        gate.wait()
        return LoopbackServer.response(body: #"{"store_id":"old","events":[]}"#)
    }
    defer { server.stop(); gate.signal() }
    let (store, host, state) = testStore(port: server.port)
    state.eventStoreId = "old"
    let request = Task { await store.refreshEvents(for: host.id) }
    let deadline = ContinuousClock.now + .seconds(2)
    while server.requests.isEmpty && ContinuousClock.now < deadline {
        try await Task.sleep(for: .milliseconds(5))
    }
    try #require(!server.requests.isEmpty)
    let message = #"{"type":"event","store_id":"new","data":{"id":1,"timestamp":1000,"kind":"alert_triggered","severity":"warning","title":"live","detail":"CPU"}}"#
    store.handleStreamMessage(try FleetJSON.makeDecoder().decode(StreamMessage.self, from: Data(message.utf8)), for: host)
    gate.signal()
    await request.value
    #expect(state.eventStoreId == "new")
    #expect(state.events.map(\.title) == ["live"])
}

@Test @MainActor func aDelayedOlderPageCannotResetEventNotifications() async throws {
    let response = #"{"events":[{"id":3,"timestamp":3000,"kind":"alert_triggered","severity":"warning","title":"older","detail":"CPU"}]}"#
    let server = try LoopbackServer { _ in LoopbackServer.response(body: response) }
    defer { server.stop() }
    let (store, host, state) = testStore(port: server.port)
    state.eventsSeeded = true
    state.eventHighWater = 8
    state.events = [FleetEvent(id: 8, timestamp: 8_000, kind: .alertTriggered, severity: .critical,
                              metric: nil, title: "known", detail: "", processName: nil, processPid: nil, value: nil)]
    let (notices, sink) = AsyncStream<String>.makeStream()
    store.onNotification = { sink.yield($0.title) }
    await store.refreshEvents(for: host.id)
    #expect(state.events.map(\.id) == [8, 3])
    #expect(state.eventHighWater == 8)
    sink.finish()
    for await title in notices { Issue.record("Replayed alert: \(title)") }
}

@Test @MainActor func anOvertakingStreamEventDoesNotSilenceMissedAlerts() async throws {
    let response = #"{"events":[{"id":9,"timestamp":9000,"kind":"alert_triggered","severity":"warning","title":"missed","detail":"CPU"}]}"#
    let server = try LoopbackServer { _ in LoopbackServer.response(body: response) }
    defer { server.stop() }
    let (store, host, state) = testStore(port: server.port)
    state.eventsSeeded = true
    state.eventHighWater = 8
    let (notices, sink) = AsyncStream<String>.makeStream()
    store.onNotification = { sink.yield($0.title) }
    let later = FleetEvent(id: 10, timestamp: 10_000, kind: .alertTriggered, severity: .critical, metric: "cpu",
                           title: "live", detail: "", processName: nil, processPid: nil, value: nil)
    store.handleStreamMessage(.event(later), for: host)
    await store.refreshEvents(for: host.id)
    await store.refreshEvents(for: host.id)
    store.handleStreamMessage(.event(later), for: host)
    sink.finish()
    var titles: [String] = []
    for await title in notices { titles.append(title) }
    #expect(titles == ["test: live", "test: missed"])
    #expect(state.events.map(\.id) == [10, 9])
}

@Test func streamParserHandlesSplitUTF8KeepalivesAndCoalescedFrames() throws {
    let first = snapshotMessage(timestamp: 1_000)
        .replacingOccurrences(of: "\n", with: "")
        .replacingOccurrences(of: "linux-tower", with: "München")
    let next = summaryMessage(timestamp: 3_000).replacingOccurrences(of: "\n", with: "")
    let input = Data(":ping\r\n\r\nevent: snapshot\r\ndata: \(first)\r\n\ndata:\t\(next)\n\n".utf8)
    for size in [1, 23, input.count] {
        var parser = StreamParser()
        var received: [StreamMessage] = []
        for i in stride(from: 0, to: input.count, by: size) {
            try parser.receive(input[i..<min(input.count, i + size)]) { received.append($0) }
        }
        try #require(received.count == 2)
        guard case .snapshot(let snapshot) = received[0], case .summary(let summary) = received[1] else {
            Issue.record("Expected a snapshot followed by a summary")
            return
        }
        #expect(snapshot.host.hostname == "München")
        #expect(summary.point.timestamp == 3_000)
    }
}

@Test func streamParserBoundsUnterminatedInput() throws {
    var parser = StreamParser()
    try parser.receive(Data(repeating: 65, count: StreamParser.maxLineBytes)) { _ in }
    do {
        try parser.receive(Data([65, 10])) { _ in }
        Issue.record("Expected an oversized telemetry line to be rejected")
    } catch FleetClientError.network(let message) {
        #expect(message == "Telemetry line too large.")
    }
}
