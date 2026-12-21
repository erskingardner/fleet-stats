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

private func makeSampleSnapshot(timestamp: Int64 = 1_732_520_000_000, cpuTotalPct: Double = 42.5) throws -> HostSnapshot {
    try FleetJSON.makeDecoder().decode(
        HostSnapshot.self,
        from: Data(sampleSnapshotJSON(timestamp: timestamp, cpuTotalPct: cpuTotalPct).utf8)
    )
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
    // Minimal loopback HTTP server: returns 401 until the client sends `Bearer recovered-tok`,
    // then serves a single valid SSE snapshot frame.
    let listenFD = Darwin.socket(AF_INET, SOCK_STREAM, 0)
    #expect(listenFD >= 0)
    var yes: Int32 = 1
    Darwin.setsockopt(listenFD, SOL_SOCKET, SO_REUSEADDR, &yes, socklen_t(MemoryLayout<Int32>.size))
    var timeout = timeval(tv_sec: 3, tv_usec: 0)
    Darwin.setsockopt(listenFD, SOL_SOCKET, SO_RCVTIMEO, &timeout, socklen_t(MemoryLayout<timeval>.size))

    var addr = sockaddr_in()
    addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
    addr.sin_family = sa_family_t(AF_INET)
    addr.sin_port = 0
    addr.sin_addr = in_addr(s_addr: inet_addr("127.0.0.1"))
    let bindRC = withUnsafePointer(to: &addr) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
            Darwin.bind(listenFD, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
        }
    }
    #expect(bindRC == 0)
    #expect(Darwin.listen(listenFD, 8) == 0)

    var boundAddr = sockaddr_in()
    var addrLen = socklen_t(MemoryLayout<sockaddr_in>.size)
    _ = withUnsafeMutablePointer(to: &boundAddr) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
            Darwin.getsockname(listenFD, $0, &addrLen)
        }
    }
    let port = Int(UInt16(bigEndian: boundAddr.sin_port))
    let snapshotLine = sampleSnapshotJSON().replacingOccurrences(of: "\n", with: "")

    final class SocketGuard: @unchecked Sendable {
        private let lock = NSLock()
        private var fd: Int32
        init(_ fd: Int32) { self.fd = fd }
        func closeOnce() {
            lock.lock()
            let current = fd
            fd = -1
            lock.unlock()
            if current >= 0 {
                Darwin.shutdown(current, SHUT_RDWR)
                Darwin.close(current)
            }
        }
    }

    let socketGuard = SocketGuard(listenFD)
    let serverTask = Task.detached {
        defer { socketGuard.closeOnce() }
        var servedAuthorizedStream = false
        for _ in 0..<8 {
            var clientAddr = sockaddr_in()
            var clientLen = socklen_t(MemoryLayout<sockaddr_in>.size)
            let clientFD = withUnsafeMutablePointer(to: &clientAddr) {
                $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    Darwin.accept(listenFD, $0, &clientLen)
                }
            }
            guard clientFD >= 0 else { break }

            var buf = [UInt8](repeating: 0, count: 4096)
            let n = Darwin.read(clientFD, &buf, buf.count)
            let req = n > 0 ? String(decoding: buf.prefix(n), as: UTF8.self) : ""
            let isAuthorized = req.contains("Authorization: Bearer recovered-tok")

            let response: String
            if !isAuthorized {
                response = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            } else if req.hasPrefix("GET /v1/stream ") {
                servedAuthorizedStream = true
                let body = "event: snapshot\ndata: {\"type\":\"snapshot\",\"data\":\(snapshotLine)}\n\n"
                response = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: \(body.utf8.count)\r\nConnection: close\r\n\r\n\(body)"
            } else {
                response = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            }
            response.withCString { ptr in
                _ = Darwin.write(clientFD, ptr, strlen(ptr))
            }
            Darwin.close(clientFD)
            if servedAuthorizedStream { break }
        }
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
    let host = FleetHostConfig(name: "auth-host", address: "127.0.0.1", port: port, isLocal: false, enabled: true)
    store.hosts = [host]
    store.states = [host.id: HostRuntimeState()]
    store.startAllStreams()
    defer {
        store.stopAllStreams()
        socketGuard.closeOnce()
        serverTask.cancel()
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

    // Both Canvas charts expose domain-accurate VoiceOver Audio Graph descriptors and adaptive time axes.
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
