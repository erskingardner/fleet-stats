import Foundation
import Testing
@testable import FleetKit

@Test func decodeFleetdSnapshotJSON() throws {
    let json = """
    {
      "timestamp": 1732520000000,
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
        "total_pct": 42.5,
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
    let snap = try FleetJSON.makeDecoder().decode(HostSnapshot.self, from: Data(json.utf8))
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

@Test @MainActor func storeDeduplicatesLivePointTimestampsAndCapsHistory() throws {
    let store = FleetStore()
    let host = FleetHostConfig(name: "test-mac", address: "127.0.0.1", port: 9470, isLocal: true)
    store.hosts = [host]
    store.states = [host.id: HostRuntimeState()]

    func makeSnap(ts: Int64) throws -> HostSnapshot {
        let json = """
        {
          "timestamp": \(ts),
          "host": {
            "hostname": "test-mac", "os": "macos", "os_version": "macOS 15",
            "arch": "aarch64", "uptime_secs": 100, "boot_id": "b1", "cpu_model": "M4"
          },
          "cpu": {
            "total_pct": 10.0, "user_pct": 8.0, "system_pct": 2.0, "iowait_pct": 0.0,
            "idle_pct": 90.0, "load_avg": [1.0, 1.0, 1.0], "cores": [], "top_processes": []
          },
          "memory": {
            "total_bytes": 1000, "used_bytes": 500, "used_pct": 50.0,
            "app_bytes": 500, "wired_bytes": 0, "compressed_bytes": 0,
            "cached_bytes": 0, "free_bytes": 500, "swap_used_bytes": 0,
            "swap_total_bytes": 0, "pressure_level": "normal", "pressure_pct": 20.0,
            "psi_some_avg10": null, "psi_full_avg10": null, "top_processes": []
          },
          "disks": {
            "primary_used_pct": 50.0, "total_read_bps": 0, "total_write_bps": 0,
            "volumes": [], "top_processes": []
          },
          "network": {
            "upload_bps": 0, "download_bps": 0, "interfaces": [], "top_processes": []
          },
          "active_alerts": []
        }
        """
        return try FleetJSON.makeDecoder().decode(HostSnapshot.self, from: Data(json.utf8))
    }

    let first = try makeSnap(ts: 1_700_000_000_000)
    store.handleStreamMessage(.snapshot(first), for: host)
    store.handleStreamMessage(.snapshot(first), for: host)

    let state = try #require(store.states[host.id])
    #expect(state.status == .online)
    #expect(state.livePoints.count == 1)

    for i in 1...250 {
        let snap = try makeSnap(ts: 1_700_000_000_000 + Int64(i * 2000))
        store.handleStreamMessage(.snapshot(snap), for: host)
    }
    #expect(state.livePoints.count == 240)
    let expectedFirst: Int64 = 1_700_000_000_000 + 11 * 2000
    let expectedLast: Int64 = 1_700_000_000_000 + 250 * 2000
    #expect(state.livePoints.first?.timestamp == expectedFirst)
    #expect(state.livePoints.last?.timestamp == expectedLast)
}
