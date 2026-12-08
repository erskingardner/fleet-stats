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

@Test func decodeWindowsSnapshotJSON() throws {
    let json = """
    {
      "timestamp": 1732520000000,
      "host": {
        "hostname": "windows1",
        "os": "windows",
        "os_version": "Windows 11 Pro 24H2 (26200)",
        "arch": "x86_64",
        "uptime_secs": 36000,
        "boot_id": "windows-boot-1732484000",
        "cpu_model": "AMD Ryzen 9 9950X 16-Core Processor"
      },
      "cpu": {
        "total_pct": 18.5,
        "user_pct": 14.0,
        "system_pct": 4.5,
        "iowait_pct": 0.0,
        "idle_pct": 81.5,
        "load_avg": [5.92, 5.10, 4.80],
        "cores": [{ "index": 0, "usage_pct": 22.0, "kind": "standard" }],
        "top_processes": [{ "pid": 1234, "name": "python.exe", "user": "micro", "cpu_pct": 120.5, "memory_bytes": 2147483648 }]
      },
      "memory": {
        "total_bytes": 68719476736,
        "used_bytes": 24000000000,
        "used_pct": 34.9,
        "app_bytes": 20000000000,
        "wired_bytes": 4000000000,
        "compressed_bytes": 0,
        "cached_bytes": 12000000000,
        "free_bytes": 32719476736,
        "swap_used_bytes": 0,
        "swap_total_bytes": 17179869184,
        "pressure_level": "normal",
        "pressure_pct": 34.9,
        "psi_some_avg10": null,
        "psi_full_avg10": null,
        "top_processes": [{ "pid": 1234, "name": "python.exe", "user": "micro", "memory_bytes": 2147483648, "oom_score": null }]
      },
      "disks": {
        "primary_used_pct": 54.2,
        "total_read_bps": 4194304,
        "total_write_bps": 2097152,
        "volumes": [{
          "id": "C:",
          "name": "Local Disk (C:)",
          "mount_point": "C:\\\\",
          "filesystem": "NTFS",
          "is_external": false,
          "is_primary": true,
          "total_bytes": 2000000000000,
          "used_bytes": 1084000000000,
          "free_bytes": 916000000000,
          "used_pct": 54.2,
          "read_bps": 4194304,
          "write_bps": 2097152
        }],
        "top_processes": []
      },
      "network": {
        "upload_bps": 65536,
        "download_bps": 262144,
        "interfaces": [{
          "name": "Tailscale",
          "display_name": "Tailscale",
          "is_up": true,
          "is_physical": false,
          "ipv4": ["100.88.44.42"],
          "ipv6": ["fd7a:115c:a1e0::fb39:2c2a"],
          "upload_bps": 4096,
          "download_bps": 8192
        }],
        "top_processes": []
      },
      "active_alerts": []
    }
    """
    let snap = try FleetJSON.makeDecoder().decode(HostSnapshot.self, from: Data(json.utf8))
    #expect(snap.host.hostname == "windows1")
    #expect(snap.host.os == .windows)
    #expect(snap.disks.volumes.first?.mountPoint == "C:\\")
    #expect(snap.network.interfaces.first?.displayName == "Tailscale")
}
