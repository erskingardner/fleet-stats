# Windows Support Plan for FleetStats

## Goal
Add first-class Windows (`x86_64` and `aarch64`) monitoring support to FleetStats so Windows machines on a Tailscale network can run `fleetd.exe` as a native Windows Service and be discovered, added, monitored, and updated from the FleetStats macOS menu bar app.

## Architecture Overview

1. **Telemetry Agent (`agent/crates/fleetd` — Rust)**
   - Add `OsKind::Windows` (`"windows"`) to the shared JSON telemetry schema (`src/model.rs`).
   - Add Windows default config/data paths (`%APPDATA%\FleetStats\fleetd`, `%LOCALAPPDATA%\FleetStats\fleetd`, with `C:\ProgramData\FleetStats\fleetd` service fallback) and Win32 `GetAdaptersAddresses`-based `detect_tailscale_ips()` in `src/config.rs`.
   - Gate POSIX/Unix-only dependencies (`libc`, `username_for_uid`, `tokio::signal::unix`) cleanly behind `#[cfg(unix)]`.
   - Add native Windows Service Control Manager (`--service` mode via `windows-service`) and Windows `parent_pid` watchdog in `src/main.rs`, ensuring graceful shutdown marks `clean_shutdown` in SQLite.
   - Implement native Win32 telemetry collector (`src/collector/windows.rs`) using `windows-sys` (compatible with both `*-pc-windows-msvc` and `*-pc-windows-gnu`):
     - **Host info**: Computer hostname (`GetComputerNameExW`), Windows version & build from Registry (normalizing Windows 11 for build >= 22000), CPU model from Registry, uptime (`GetTickCount64`), and stable `boot_id` from kernel `BootTime` (`NtQuerySystemInformation(SystemTimeOfDayInformation)`).
     - **CPU**: Total/user/kernel/idle percentages via `GetSystemTimes`, per-logical-core usage via `NtQuerySystemInformation(SystemProcessorPerformanceInformation)`, and 1m/5m/15m EWMA load averages derived from active logical core utilization.
     - **Memory**: `GlobalMemoryStatusEx` + `GetPerformanceInfo` mapping total, used, app, kernel/pool (`wired_bytes`), cached (`SystemCache`), free, pagefile (`swap_total_bytes` / `swap_used_bytes`), and commit-aware memory pressure level.
     - **Processes**: Enumerate via `CreateToolhelp32Snapshot`, collecting per-process CPU (`GetProcessTimes`), working set memory (`GetProcessMemoryInfo`), disk I/O throughput (`GetProcessIoCounters`), and account names (`OpenProcessToken` + `LookupAccountSidW` with SID caching) for top 12 CPU, memory, and disk I/O processes.
     - **Disks & Volumes**: Fixed and removable drives via `GetLogicalDriveStringsW`, `GetDriveTypeW`, `GetDiskFreeSpaceExW`, and `GetVolumeInformationW`, plus live per-volume and deduplicated physical-disk read/write throughput via `IOCTL_DISK_PERFORMANCE` and `IOCTL_STORAGE_GET_DEVICE_NUMBER`.
     - **Network**: Active adapters via `GetAdaptersAddresses` + 64-bit byte counters via `GetIfTable2`, identifying Tailscale interfaces (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`) and separating physical vs. virtual adapters to prevent double-counting totals.

2. **macOS App & Shared Swift Package (`apple/Packages/FleetKit`, `apple/Apps/FleetStatsMac`)**
   - Add `OsKind.windows` in `FleetModels.swift`.
   - Include `"windows"` peers in `TailscaleDiscovery.swift`, add `isWindows` helper, and provide a Windows `sshCopyTokenCommand`.
   - Update UI icons and OS-specific labels:
     - `PopoverRootView.swift`: `"pc"` SF Symbol for Windows hosts.
     - `MetricDetailViews.swift`: `"Kernel / Pool"` and `"Pagefile"` labels for Windows memory breakdown.
     - `SettingsView.swift`: `"pc"` icon in Tailscale discovery, `"Windows (Service)"` in `RemoteUpdateSheet`, and a `"Windows (PowerShell)"` segment in `InstallCommandSheet`.
   - Update `RemoteAgentUpdater.swift` to run `install-windows.ps1` over SSH for Windows hosts.
   - Add `FleetKitTests` decoding coverage for Windows `HostSnapshot` JSON.

3. **Installer, Build Scripts, CI, and Docs**
   - Create `scripts/install-windows.ps1`:
     - Supports `-Token`, `-RequireToken`, `-NoToken`, `-Bind`, `-Version`, `-Repo`, `-LocalBinary`, and `-Uninstall`.
     - Verifies HTTPS download + SHA-256 checksum against `SHA256SUMS.txt` (unless `-LocalBinary` is provided).
     - Installs to `C:\Program Files\FleetStats\fleetd.exe` and stores config/DB in `C:\ProgramData\FleetStats\fleetd` with hardened NTFS ACLs (`SYSTEM` + `Administrators` only).
     - Registers and starts the `fleetd` Windows Service (automatic startup, restart on failure, Tailscale dependency when present).
     - Creates a scoped Windows Firewall inbound rule allowing TCP `9470` (or custom bind port) strictly from Tailscale CGNAT/ULA subnets (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`).
   - Update `.github/workflows/release.yml` with a `build-windows` matrix job (`x86_64-pc-windows-msvc`, `aarch64-pc-windows-msvc`) and wire it into `publish`.
   - Update `scripts/build-agent.sh` with optional `BUILD_WINDOWS=1` cross-compilation support.
   - Update `README.md` with Windows features and PowerShell install instructions.

## Verification Plan
1. Run `cargo test` in `agent/` on macOS.
2. Run `swift test` in `apple/Packages/FleetKit`.
3. Cross-compile `fleetd.exe` for `x86_64-pc-windows-gnu` and verify clean compilation with zero errors.
4. Deploy `fleetd.exe` and `scripts/install-windows.ps1` to `windows1` via `loginwindows0`:
   - Run `fleetd.exe snapshot` and inspect host, CPU, per-core, memory, disk, network, and process metrics.
   - Install and start the `fleetd` Windows Service via `install-windows.ps1 -LocalBinary ...`.
   - Verify `Get-Service fleetd` is `Running` and firewall rule is active.
   - Query `http://100.88.44.42:9470/v1/health`, `/v1/snapshot`, `/v1/stream`, `/v1/history`, and `/v1/events` from this Mac over Tailscale.
   - Verify anti-browser guards reject requests missing `X-FleetStats: 1` or carrying `Origin`.
   - Verify `FleetKit` JSON decoder parses the live Windows `/v1/health` and `/v1/snapshot` payloads without error.
