use crate::collector::{CollectionResult, PlatformCollector};
use crate::config::{is_tailscale_ipv4, is_tailscale_ipv6};
use crate::model::{
    CoreKind, CoreUsage, CpuMetrics, DiskMetrics, DiskVolume, HostInfo, HostSnapshot,
    MemoryMetrics, NetworkInterface, NetworkMetrics, OsKind, PressureLevel, ProcessCpu,
    ProcessDiskIo, ProcessMemory,
};
use chrono::Utc;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::ptr::{null, null_mut};
use std::time::Instant;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS, FILETIME, INVALID_HANDLE_VALUE, NO_ERROR,
};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GAA_FLAG_INCLUDE_PREFIX, GetAdaptersAddresses, GetIfTable2,
    IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211, IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH,
    MIB_IF_TABLE2,
};
use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows_sys::Win32::Networking::WinSock::{
    AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6,
};
use windows_sys::Win32::Security::{
    GetLengthSid, GetTokenInformation, LookupAccountSidW, SID_NAME_USE, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, GetDiskFreeSpaceExW, GetDriveTypeW,
    GetLogicalDriveStringsW, GetVolumeInformationW, OPEN_EXISTING,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    DISK_PERFORMANCE, IOCTL_DISK_PERFORMANCE, IOCTL_STORAGE_GET_DEVICE_NUMBER,
    STORAGE_DEVICE_NUMBER,
};
use windows_sys::Win32::System::ProcessStatus::{
    GetPerformanceInfo, GetProcessMemoryInfo, PERFORMANCE_INFORMATION, PROCESS_MEMORY_COUNTERS,
    PROCESS_MEMORY_COUNTERS_EX,
};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD, REG_SZ, RegCloseKey, RegOpenKeyExW,
    RegQueryValueExW,
};
use windows_sys::Win32::System::SystemInformation::{
    ComputerNameDnsHostname, GetComputerNameExW, GetTickCount64, GlobalMemoryStatusEx,
    MEMORYSTATUSEX,
};
use windows_sys::Win32::System::Threading::{
    GetProcessIoCounters, GetProcessTimes, GetSystemTimes, IO_COUNTERS, OpenProcess,
    OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};

const DRIVE_REMOVABLE: u32 = 2;
const DRIVE_FIXED: u32 = 3;

const SYSTEM_TIMEOFDAY_INFORMATION_CLASS: u32 = 3;
const SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION_CLASS: u32 = 8;
const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC0000004_u32 as i32;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct SystemTimeOfDayInformation {
    boot_time: i64,
    current_time: i64,
    time_zone_bias: i64,
    time_zone_id: u32,
    reserved: u32,
    boot_time_bias: u64,
    sleep_time_bias: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct SystemProcessorPerformanceInformation {
    idle_time: i64,
    kernel_time: i64,
    user_time: i64,
    dpc_time: i64,
    interrupt_time: i64,
    interrupt_count: u32,
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQuerySystemInformation(
        system_information_class: u32,
        system_information: *mut c_void,
        system_information_length: u32,
        return_length: *mut u32,
    ) -> i32;
}

#[derive(Default, Clone, Copy)]
struct CpuTimes {
    idle: u64,
    kernel: u64,
    user: u64,
}

struct PrevProc {
    cpu_100ns: u64,
    disk_read: u64,
    disk_write: u64,
}

pub struct WindowsCollector {
    hostname: String,
    os_version: String,
    arch: String,
    cpu_model: String,
    boot_id: String,
    system_drive: String,

    prev_sample_at: Option<Instant>,
    prev_sys_cpu: Option<CpuTimes>,
    prev_core_cpu: Vec<CpuTimes>,
    load_avg: [f64; 3],
    load_initialized: bool,
    prev_procs: HashMap<u32, PrevProc>,
    sid_user_cache: HashMap<Vec<u8>, String>,
    prev_vol_io: HashMap<String, (u64, u64)>,
    prev_if_bytes: HashMap<u64, (u64, u64)>,
}

impl WindowsCollector {
    pub fn new() -> Self {
        let hostname = get_hostname();
        let os_version = get_windows_version();
        let arch = std::env::consts::ARCH.to_string();
        let cpu_model = get_cpu_model().unwrap_or_else(|| format!("Windows ({arch})"));
        let boot_id = get_boot_id();
        let system_drive = std::env::var("SystemDrive")
            .unwrap_or_else(|_| "C:".to_string())
            .to_ascii_uppercase();

        Self {
            hostname,
            os_version,
            arch,
            cpu_model,
            boot_id,
            system_drive,
            prev_sample_at: None,
            prev_sys_cpu: None,
            prev_core_cpu: Vec::new(),
            load_avg: [0.0; 3],
            load_initialized: false,
            prev_procs: HashMap::new(),
            sid_user_cache: HashMap::new(),
            prev_vol_io: HashMap::new(),
            prev_if_bytes: HashMap::new(),
        }
    }

    fn collect_cpu(&mut self, dt_secs: f64) -> (f64, f64, f64, f64, Vec<CoreUsage>) {
        let cur_sys = read_system_cpu_times();
        let (total_pct, user_pct, system_pct, idle_pct) = match (cur_sys, self.prev_sys_cpu) {
            (Some(cur), Some(prev)) => {
                let d_idle = cur.idle.saturating_sub(prev.idle);
                let d_kernel = cur.kernel.saturating_sub(prev.kernel);
                let d_user = cur.user.saturating_sub(prev.user);
                // On Windows, kernel time includes idle time
                let d_sys = d_kernel.saturating_sub(d_idle);
                let d_total = d_kernel.saturating_add(d_user);
                if d_total > 0 {
                    let user_p = clamp_pct((d_user as f64 / d_total as f64) * 100.0);
                    let sys_p = clamp_pct((d_sys as f64 / d_total as f64) * 100.0);
                    let idle_p = clamp_pct((d_idle as f64 / d_total as f64) * 100.0);
                    let tot_p = clamp_pct(user_p + sys_p);
                    (tot_p, user_p, sys_p, idle_p)
                } else {
                    (0.0, 0.0, 0.0, 100.0)
                }
            }
            _ => (0.0, 0.0, 0.0, 100.0),
        };
        let has_delta = cur_sys.is_some() && self.prev_sys_cpu.is_some();
        self.prev_sys_cpu = cur_sys;

        let cur_cores = read_per_core_cpu_times();
        let mut cores = Vec::with_capacity(cur_cores.len());
        for (idx, cur) in cur_cores.iter().enumerate() {
            let pct = if let Some(prev) = self.prev_core_cpu.get(idx) {
                let d_idle = cur.idle.saturating_sub(prev.idle);
                let d_kernel = cur.kernel.saturating_sub(prev.kernel);
                let d_user = cur.user.saturating_sub(prev.user);
                let d_total = d_kernel.saturating_add(d_user);
                let d_active = d_total.saturating_sub(d_idle);
                if d_total > 0 {
                    clamp_pct((d_active as f64 / d_total as f64) * 100.0)
                } else {
                    0.0
                }
            } else {
                0.0
            };
            cores.push(CoreUsage {
                index: idx,
                usage_pct: pct,
                kind: CoreKind::Standard,
            });
        }
        self.prev_core_cpu = cur_cores;

        // Maintain 1m / 5m / 15m EWMA load estimates scaled by logical core count
        if has_delta && dt_secs > 0.05 {
            let inst_load = (total_pct / 100.0) * (cores.len().max(1) as f64);
            if !self.load_initialized {
                self.load_avg = [inst_load, inst_load, inst_load];
                self.load_initialized = true;
            } else {
                let taus = [60.0_f64, 300.0_f64, 900.0_f64];
                for i in 0..3 {
                    let alpha = 1.0 - (-dt_secs / taus[i]).exp();
                    self.load_avg[i] = self.load_avg[i] + alpha * (inst_load - self.load_avg[i]);
                }
            }
        }

        (total_pct, user_pct, system_pct, idle_pct, cores)
    }

    fn collect_processes(
        &mut self,
        dt_secs: f64,
    ) -> (Vec<ProcessCpu>, Vec<ProcessMemory>, Vec<ProcessDiskIo>) {
        let mut next_prev = HashMap::new();
        let mut cpu_list = Vec::new();
        let mut mem_list = Vec::new();
        let mut disk_list = Vec::new();

        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == INVALID_HANDLE_VALUE || snap.is_null() {
                return (cpu_list, mem_list, disk_list);
            }

            let mut entry: PROCESSENTRY32W = zeroed();
            entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;

            if Process32FirstW(snap, &mut entry) != 0 {
                loop {
                    let pid = entry.th32ProcessID;
                    if pid > 0 {
                        let name = from_wide_null(&entry.szExeFile);
                        let h_proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
                        if !h_proc.is_null() {
                            let mut creation: FILETIME = zeroed();
                            let mut exit: FILETIME = zeroed();
                            let mut kernel: FILETIME = zeroed();
                            let mut user_t: FILETIME = zeroed();
                            let cpu_100ns = if GetProcessTimes(
                                h_proc,
                                &mut creation,
                                &mut exit,
                                &mut kernel,
                                &mut user_t,
                            ) != 0
                            {
                                filetime_to_u64(kernel).saturating_add(filetime_to_u64(user_t))
                            } else {
                                0
                            };

                            let mut pmc: PROCESS_MEMORY_COUNTERS_EX = zeroed();
                            pmc.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
                            let mem_bytes = if GetProcessMemoryInfo(
                                h_proc,
                                &mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX
                                    as *mut PROCESS_MEMORY_COUNTERS,
                                size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
                            ) != 0
                            {
                                pmc.WorkingSetSize as u64
                            } else {
                                0
                            };

                            let mut io: IO_COUNTERS = zeroed();
                            let (disk_read, disk_write) =
                                if GetProcessIoCounters(h_proc, &mut io) != 0 {
                                    (io.ReadTransferCount, io.WriteTransferCount)
                                } else {
                                    (0, 0)
                                };

                            let user =
                                lookup_process_username(h_proc, &mut self.sid_user_cache)
                                    .unwrap_or_else(|| "SYSTEM".to_string());

                            CloseHandle(h_proc);

                            if let Some(prev) = self.prev_procs.get(&pid) {
                                if dt_secs > 0.05 {
                                    let d_100ns = cpu_100ns.saturating_sub(prev.cpu_100ns);
                                    let cpu_secs = d_100ns as f64 / 10_000_000.0;
                                    let cpu_pct = (cpu_secs / dt_secs) * 100.0;
                                    if cpu_pct >= 0.05 {
                                        cpu_list.push(ProcessCpu {
                                            pid,
                                            name: name.clone(),
                                            user: user.clone(),
                                            cpu_pct,
                                            memory_bytes: mem_bytes,
                                        });
                                    }

                                    let r_bps = (disk_read.saturating_sub(prev.disk_read) as f64
                                        / dt_secs) as u64;
                                    let w_bps = (disk_write.saturating_sub(prev.disk_write) as f64
                                        / dt_secs) as u64;
                                    let total_bps = r_bps.saturating_add(w_bps);
                                    if total_bps > 0 {
                                        disk_list.push(ProcessDiskIo {
                                            pid,
                                            name: name.clone(),
                                            user: user.clone(),
                                            read_bps: r_bps,
                                            write_bps: w_bps,
                                            total_bps,
                                        });
                                    }
                                }
                            }

                            if mem_bytes > 0 {
                                mem_list.push(ProcessMemory {
                                    pid,
                                    name,
                                    user,
                                    memory_bytes: mem_bytes,
                                    oom_score: None,
                                });
                            }

                            next_prev.insert(
                                pid,
                                PrevProc {
                                    cpu_100ns,
                                    disk_read,
                                    disk_write,
                                },
                            );
                        }
                    }

                    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
                    if Process32NextW(snap, &mut entry) == 0 {
                        break;
                    }
                }
            }

            CloseHandle(snap);
        }

        self.prev_procs = next_prev;

        cpu_list.sort_by(|a, b| b.cpu_pct.total_cmp(&a.cpu_pct));
        cpu_list.truncate(12);

        mem_list.sort_by(|a, b| b.memory_bytes.cmp(&a.memory_bytes));
        mem_list.truncate(12);

        disk_list.sort_by(|a, b| b.total_bps.cmp(&a.total_bps));
        disk_list.truncate(12);

        (cpu_list, mem_list, disk_list)
    }

    fn collect_memory(&self, top_processes: Vec<ProcessMemory>) -> MemoryMetrics {
        let mut mem_status: MEMORYSTATUSEX = unsafe { zeroed() };
        mem_status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        let has_status = unsafe { GlobalMemoryStatusEx(&mut mem_status) != 0 };

        let mut perf: PERFORMANCE_INFORMATION = unsafe { zeroed() };
        perf.cb = size_of::<PERFORMANCE_INFORMATION>() as u32;
        let has_perf = unsafe {
            GetPerformanceInfo(&mut perf, size_of::<PERFORMANCE_INFORMATION>() as u32) != 0
        };

        let total_bytes = if has_status {
            mem_status.ullTotalPhys
        } else if has_perf {
            (perf.PhysicalTotal as u64).saturating_mul(perf.PageSize as u64)
        } else {
            0
        };

        let avail_bytes = if has_status {
            mem_status.ullAvailPhys
        } else if has_perf {
            (perf.PhysicalAvailable as u64).saturating_mul(perf.PageSize as u64)
        } else {
            0
        };

        let used_bytes = total_bytes.saturating_sub(avail_bytes);
        let used_pct = if total_bytes > 0 {
            clamp_pct((used_bytes as f64 / total_bytes as f64) * 100.0)
        } else {
            0.0
        };

        let page_size = if has_perf && perf.PageSize > 0 {
            perf.PageSize as u64
        } else {
            4096
        };

        let wired_bytes = if has_perf {
            (perf.KernelTotal as u64)
                .saturating_mul(page_size)
                .min(used_bytes)
        } else {
            0
        };
        let app_bytes = used_bytes.saturating_sub(wired_bytes);

        // Windows AvailPhys = Standby (cached) + Free + Zero pages
        let cached_bytes = if has_perf {
            (perf.SystemCache as u64)
                .saturating_mul(page_size)
                .min(avail_bytes)
        } else {
            0
        };
        let free_bytes = avail_bytes.saturating_sub(cached_bytes);

        // On Windows, ullTotalPageFile = RAM + Pagefile commit limit.
        // Subtract physical RAM to get pagefile backing size, and derive pagefile usage from commit excess.
        let (swap_total_bytes, swap_used_bytes, commit_pct) = if has_status {
            let commit_limit = mem_status.ullTotalPageFile;
            let commit_used = commit_limit.saturating_sub(mem_status.ullAvailPageFile);
            let pf_total = commit_limit.saturating_sub(total_bytes);
            let pf_used = commit_used.saturating_sub(used_bytes).min(pf_total);
            let c_pct = if commit_limit > 0 {
                clamp_pct((commit_used as f64 / commit_limit as f64) * 100.0)
            } else {
                used_pct
            };
            (pf_total, pf_used, c_pct)
        } else {
            (0, 0, used_pct)
        };

        let pressure_pct = clamp_pct(used_pct.max(commit_pct * 0.95));
        let pressure_level = if used_pct >= 92.0 || commit_pct >= 95.0 {
            PressureLevel::Critical
        } else if used_pct >= 82.0 || commit_pct >= 85.0 {
            PressureLevel::Warn
        } else {
            PressureLevel::Normal
        };

        MemoryMetrics {
            total_bytes,
            used_bytes,
            used_pct,
            app_bytes,
            wired_bytes,
            compressed_bytes: 0,
            cached_bytes,
            free_bytes,
            swap_used_bytes,
            swap_total_bytes,
            pressure_level,
            pressure_pct,
            psi_some_avg10: None,
            psi_full_avg10: None,
            top_processes,
        }
    }

    fn collect_disks(&mut self, dt_secs: f64, top_processes: Vec<ProcessDiskIo>) -> DiskMetrics {
        let mut volumes = Vec::new();
        let mut next_vol_io: HashMap<String, (u64, u64)> = HashMap::new();
        let mut seen_phys_disks: HashSet<u32> = HashSet::new();
        let mut total_read_bps = 0_u64;
        let mut total_write_bps = 0_u64;

        for root in enumerate_drive_roots() {
            let wide_root = to_wide_null(&root);
            let drive_type = unsafe { GetDriveTypeW(wide_root.as_ptr()) };
            if drive_type != DRIVE_FIXED && drive_type != DRIVE_REMOVABLE {
                continue;
            }

            let mut free_avail: u64 = 0;
            let mut total_bytes: u64 = 0;
            let mut total_free: u64 = 0;
            let ok = unsafe {
                GetDiskFreeSpaceExW(
                    wide_root.as_ptr(),
                    &mut free_avail,
                    &mut total_bytes,
                    &mut total_free,
                ) != 0
            };
            if !ok || total_bytes == 0 {
                continue;
            }

            let used_bytes = total_bytes.saturating_sub(total_free);
            let used_pct = clamp_pct((used_bytes as f64 / total_bytes as f64) * 100.0);

            let (label, filesystem) = get_volume_label_and_fs(&wide_root);
            let drive_letter = root.trim_end_matches('\\').to_ascii_uppercase();
            let is_external = drive_type == DRIVE_REMOVABLE;
            let is_primary = drive_letter == self.system_drive;
            let name = if !label.is_empty() {
                format!("{label} ({drive_letter})")
            } else if is_external {
                format!("Removable Disk ({drive_letter})")
            } else {
                format!("Local Disk ({drive_letter})")
            };

            let mut read_bps = 0_u64;
            let mut write_bps = 0_u64;
            if let Some((r_bytes, w_bytes, disk_num)) = read_volume_io_counters(&drive_letter) {
                if let Some((pr, pw)) = self.prev_vol_io.get(&drive_letter) {
                    if dt_secs > 0.05 {
                        read_bps = (r_bytes.saturating_sub(*pr) as f64 / dt_secs) as u64;
                        write_bps = (w_bytes.saturating_sub(*pw) as f64 / dt_secs) as u64;
                        let count_in_total = match disk_num {
                            Some(n) => seen_phys_disks.insert(n),
                            None => true,
                        };
                        if count_in_total {
                            total_read_bps = total_read_bps.saturating_add(read_bps);
                            total_write_bps = total_write_bps.saturating_add(write_bps);
                        }
                    }
                }
                next_vol_io.insert(drive_letter.clone(), (r_bytes, w_bytes));
            }

            volumes.push(DiskVolume {
                id: drive_letter,
                name,
                mount_point: root,
                filesystem,
                is_external,
                is_primary,
                total_bytes,
                used_bytes,
                free_bytes: total_free,
                used_pct,
                read_bps,
                write_bps,
            });
        }

        self.prev_vol_io = next_vol_io;

        // Sort primary first, then internal before external, then drive letter
        volumes.sort_by(|a, b| {
            b.is_primary
                .cmp(&a.is_primary)
                .then_with(|| a.is_external.cmp(&b.is_external))
                .then_with(|| a.id.cmp(&b.id))
        });

        let primary_used_pct = volumes
            .iter()
            .find(|v| v.is_primary)
            .or_else(|| volumes.first())
            .map(|v| v.used_pct)
            .unwrap_or(0.0);

        DiskMetrics {
            primary_used_pct,
            total_read_bps,
            total_write_bps,
            volumes,
            top_processes,
        }
    }

    fn collect_network(&mut self, dt_secs: f64) -> NetworkMetrics {
        let if_counters = read_if_table_counters();
        let adapters = read_adapters_info();

        let mut interfaces = Vec::new();
        let mut next_if_bytes: HashMap<u64, (u64, u64)> = HashMap::new();
        let mut phys_up = 0_u64;
        let mut phys_down = 0_u64;
        let mut any_up = 0_u64;
        let mut any_down = 0_u64;

        for adapter in adapters {
            if adapter.if_type == IF_TYPE_SOFTWARE_LOOPBACK {
                continue;
            }

            let is_up = adapter.oper_status == IfOperStatusUp;
            let has_tailscale_ip = adapter.ipv4.iter().any(|s| {
                s.parse::<Ipv4Addr>()
                    .map(is_tailscale_ipv4)
                    .unwrap_or(false)
            }) || adapter.ipv6.iter().any(|s| {
                s.parse::<Ipv6Addr>()
                    .map(is_tailscale_ipv6)
                    .unwrap_or(false)
            });

            let friendly_lower = adapter.friendly_name.to_ascii_lowercase();
            let desc_lower = adapter.description.to_ascii_lowercase();
            let is_tailscale = has_tailscale_ip
                || friendly_lower.contains("tailscale")
                || desc_lower.contains("tailscale");

            let is_virtual_name = is_tailscale
                || friendly_lower.contains("vethernet")
                || friendly_lower.contains("wsl")
                || friendly_lower.contains("loopback")
                || desc_lower.contains("hyper-v")
                || desc_lower.contains("virtual")
                || desc_lower.contains("vmware")
                || desc_lower.contains("virtualbox")
                || desc_lower.contains("wintun")
                || desc_lower.contains("wireguard")
                || desc_lower.contains("tap-windows")
                || desc_lower.contains("bluetooth")
                || desc_lower.contains("npcap")
                || desc_lower.contains("vpn");

            let is_physical = !is_virtual_name
                && (adapter.if_type == IF_TYPE_ETHERNET_CSMACD
                    || adapter.if_type == IF_TYPE_IEEE80211);

            let (in_octets, out_octets) = if_counters.get(&adapter.luid).copied().unwrap_or((0, 0));
            let (upload_bps, download_bps) =
                if let Some((prev_in, prev_out)) = self.prev_if_bytes.get(&adapter.luid) {
                    if dt_secs > 0.05 {
                        let rx = (in_octets.saturating_sub(*prev_in) as f64 / dt_secs) as u64;
                        let tx = (out_octets.saturating_sub(*prev_out) as f64 / dt_secs) as u64;
                        (tx, rx)
                    } else {
                        (0, 0)
                    }
                } else {
                    (0, 0)
                };
            next_if_bytes.insert(adapter.luid, (in_octets, out_octets));

            let has_ips = !adapter.ipv4.is_empty() || !adapter.ipv6.is_empty();
            let has_routable_ip = adapter.ipv4.iter().any(|s| !s.starts_with("169.254."))
                || adapter
                    .ipv6
                    .iter()
                    .any(|s| !s.to_ascii_lowercase().starts_with("fe80:"));
            // Skip disconnected/unused adapters with no routable IPs and no traffic
            if !is_up && !has_routable_ip && upload_bps == 0 && download_bps == 0 {
                continue;
            }
            if !is_physical && !is_tailscale && !has_ips && upload_bps == 0 && download_bps == 0 {
                continue;
            }

            any_up = any_up.saturating_add(upload_bps);
            any_down = any_down.saturating_add(download_bps);
            if is_physical {
                phys_up = phys_up.saturating_add(upload_bps);
                phys_down = phys_down.saturating_add(download_bps);
            }

            let display_name = if is_tailscale {
                "Tailscale".to_string()
            } else if !adapter.friendly_name.is_empty() {
                adapter.friendly_name.clone()
            } else {
                adapter.description.clone()
            };

            let short_name = if !adapter.friendly_name.is_empty() {
                adapter.friendly_name
            } else {
                format!("if{}", adapter.if_index)
            };

            interfaces.push(NetworkInterface {
                name: short_name,
                display_name,
                is_up,
                is_physical,
                ipv4: adapter.ipv4,
                ipv6: adapter.ipv6,
                upload_bps,
                download_bps,
            });
        }

        self.prev_if_bytes = next_if_bytes;

        // Sort: Tailscale & active physical interfaces first
        interfaces.sort_by(|a, b| {
            let rank = |iface: &NetworkInterface| -> u8 {
                if iface.display_name == "Tailscale" {
                    0
                } else if iface.is_physical && iface.is_up {
                    1
                } else if iface.is_up {
                    2
                } else {
                    3
                }
            };
            rank(a).cmp(&rank(b)).then_with(|| a.name.cmp(&b.name))
        });

        let (upload_bps, download_bps) = if phys_up > 0 || phys_down > 0 {
            (phys_up, phys_down)
        } else {
            (any_up, any_down)
        };

        NetworkMetrics {
            upload_bps,
            download_bps,
            interfaces,
            top_processes: Vec::new(),
        }
    }
}

impl PlatformCollector for WindowsCollector {
    fn boot_id(&self) -> String {
        self.boot_id.clone()
    }

    fn collect(&mut self) -> CollectionResult {
        let now = Instant::now();
        let dt_secs = self
            .prev_sample_at
            .map(|prev| now.duration_since(prev).as_secs_f64())
            .unwrap_or(0.0);
        self.prev_sample_at = Some(now);

        let (total_pct, user_pct, system_pct, idle_pct, cores) = self.collect_cpu(dt_secs);
        let (top_cpu, top_mem, top_disk) = self.collect_processes(dt_secs);
        let memory = self.collect_memory(top_mem);
        let disks = self.collect_disks(dt_secs, top_disk);
        let network = self.collect_network(dt_secs);

        let uptime_secs = unsafe { GetTickCount64() / 1000 };

        let snapshot = HostSnapshot {
            timestamp: Utc::now().timestamp_millis(),
            host: HostInfo {
                hostname: self.hostname.clone(),
                os: OsKind::Windows,
                os_version: self.os_version.clone(),
                arch: self.arch.clone(),
                uptime_secs,
                boot_id: self.boot_id.clone(),
                cpu_model: self.cpu_model.clone(),
            },
            cpu: CpuMetrics {
                total_pct,
                user_pct,
                system_pct,
                iowait_pct: 0.0,
                idle_pct,
                load_avg: self.load_avg,
                cores,
                top_processes: top_cpu,
            },
            memory,
            disks,
            network,
            active_alerts: Vec::new(),
        };

        CollectionResult {
            snapshot,
            oom_events: Vec::new(),
        }
    }
}

// MARK: - Win32 Helpers

fn clamp_pct(v: f64) -> f64 {
    if v.is_nan() || v.is_infinite() {
        0.0
    } else {
        v.clamp(0.0, 100.0)
    }
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide_null(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

unsafe fn from_pwstr(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0_usize;
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }
}

fn get_hostname() -> String {
    let mut size: u32 = 0;
    unsafe {
        GetComputerNameExW(ComputerNameDnsHostname, null_mut(), &mut size);
        if size > 0 {
            let mut buf = vec![0u16; size as usize];
            if GetComputerNameExW(ComputerNameDnsHostname, buf.as_mut_ptr(), &mut size) != 0 {
                let s = String::from_utf16_lossy(&buf[..size as usize]);
                if !s.trim().is_empty() {
                    return s;
                }
            }
        }
    }
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "windows-host".to_string())
}

fn reg_read_string(subkey: &str, value_name: &str) -> Option<String> {
    let subkey_w = to_wide_null(subkey);
    let value_w = to_wide_null(value_name);
    let mut hkey: HKEY = null_mut();
    unsafe {
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            subkey_w.as_ptr(),
            0,
            KEY_READ,
            &mut hkey,
        ) != ERROR_SUCCESS
        {
            return None;
        }
        let mut reg_type: u32 = 0;
        let mut byte_len: u32 = 0;
        let res = RegQueryValueExW(
            hkey,
            value_w.as_ptr(),
            null(),
            &mut reg_type,
            null_mut(),
            &mut byte_len,
        );
        if res != ERROR_SUCCESS || reg_type != REG_SZ || byte_len == 0 {
            RegCloseKey(hkey);
            return None;
        }
        let mut buf = vec![0u16; (byte_len as usize).div_ceil(2)];
        let res2 = RegQueryValueExW(
            hkey,
            value_w.as_ptr(),
            null(),
            &mut reg_type,
            buf.as_mut_ptr() as *mut u8,
            &mut byte_len,
        );
        RegCloseKey(hkey);
        if res2 != ERROR_SUCCESS {
            return None;
        }
        let s = from_wide_null(&buf).trim().to_string();
        if s.is_empty() { None } else { Some(s) }
    }
}

fn reg_read_u32(subkey: &str, value_name: &str) -> Option<u32> {
    let subkey_w = to_wide_null(subkey);
    let value_w = to_wide_null(value_name);
    let mut hkey: HKEY = null_mut();
    unsafe {
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            subkey_w.as_ptr(),
            0,
            KEY_READ,
            &mut hkey,
        ) != ERROR_SUCCESS
        {
            return None;
        }
        let mut reg_type: u32 = 0;
        let mut val: u32 = 0;
        let mut byte_len: u32 = size_of::<u32>() as u32;
        let res = RegQueryValueExW(
            hkey,
            value_w.as_ptr(),
            null(),
            &mut reg_type,
            &mut val as *mut u32 as *mut u8,
            &mut byte_len,
        );
        RegCloseKey(hkey);
        if res == ERROR_SUCCESS && reg_type == REG_DWORD {
            Some(val)
        } else {
            None
        }
    }
}

fn get_windows_version() -> String {
    const KEY: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    let mut product = reg_read_string(KEY, "ProductName").unwrap_or_else(|| "Windows".to_string());
    let display_ver = reg_read_string(KEY, "DisplayVersion")
        .or_else(|| reg_read_string(KEY, "ReleaseId"));
    let build_str = reg_read_string(KEY, "CurrentBuildNumber")
        .or_else(|| reg_read_string(KEY, "CurrentBuild"));
    let build_num: u32 = build_str
        .as_deref()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let _ubr = reg_read_u32(KEY, "UBR");

    // Windows 11 keeps "Windows 10 ..." in Registry ProductName for app compat
    if build_num >= 22000 && product.starts_with("Windows 10") {
        product = product.replacen("Windows 10", "Windows 11", 1);
    }

    match (display_ver, build_str) {
        (Some(dv), Some(b)) => format!("{product} {dv} ({b})"),
        (None, Some(b)) => format!("{product} ({b})"),
        (Some(dv), None) => format!("{product} {dv}"),
        (None, None) => product,
    }
}

fn get_cpu_model() -> Option<String> {
    let raw = reg_read_string(
        r"HARDWARE\DESCRIPTION\System\CentralProcessor\0",
        "ProcessorNameString",
    )?;
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        None
    } else {
        Some(collapsed)
    }
}

fn get_boot_id() -> String {
    let mut info: SystemTimeOfDayInformation = unsafe { zeroed() };
    let mut ret_len: u32 = 0;
    let status = unsafe {
        NtQuerySystemInformation(
            SYSTEM_TIMEOFDAY_INFORMATION_CLASS,
            &mut info as *mut _ as *mut c_void,
            size_of::<SystemTimeOfDayInformation>() as u32,
            &mut ret_len,
        )
    };
    if status >= 0 && info.boot_time > 0 {
        // FILETIME 100ns ticks since 1601-01-01 -> Unix epoch seconds
        const WINDOWS_TO_UNIX_EPOCH_SECS: i64 = 11_644_473_600;
        let unix_secs = (info.boot_time / 10_000_000) - WINDOWS_TO_UNIX_EPOCH_SECS;
        return format!("windows-boot-{unix_secs}");
    }
    let approx = Utc::now().timestamp() - (unsafe { GetTickCount64() } / 1000) as i64;
    format!("windows-boot-{approx}")
}

fn read_system_cpu_times() -> Option<CpuTimes> {
    let mut idle: FILETIME = unsafe { zeroed() };
    let mut kernel: FILETIME = unsafe { zeroed() };
    let mut user: FILETIME = unsafe { zeroed() };
    if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) != 0 } {
        Some(CpuTimes {
            idle: filetime_to_u64(idle),
            kernel: filetime_to_u64(kernel),
            user: filetime_to_u64(user),
        })
    } else {
        None
    }
}

fn read_per_core_cpu_times() -> Vec<CpuTimes> {
    let elem_size = size_of::<SystemProcessorPerformanceInformation>();
    let mut capacity = 64_usize;

    for _ in 0..4 {
        let mut buf = vec![SystemProcessorPerformanceInformation::default(); capacity];
        let mut ret_len: u32 = 0;
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION_CLASS,
                buf.as_mut_ptr() as *mut c_void,
                (buf.len() * elem_size) as u32,
                &mut ret_len,
            )
        };
        if status == STATUS_INFO_LENGTH_MISMATCH {
            let needed = (ret_len as usize).div_ceil(elem_size);
            capacity = needed.max(capacity * 2).min(1024);
            continue;
        }
        if status < 0 {
            return Vec::new();
        }
        let count = (ret_len as usize) / elem_size;
        return buf[..count.min(buf.len())]
            .iter()
            .map(|item| CpuTimes {
                idle: item.idle_time.max(0) as u64,
                kernel: item.kernel_time.max(0) as u64,
                user: item.user_time.max(0) as u64,
            })
            .collect();
    }

    Vec::new()
}

unsafe fn lookup_process_username(
    h_proc: *mut c_void,
    cache: &mut HashMap<Vec<u8>, String>,
) -> Option<String> {
    let mut h_tok: *mut c_void = null_mut();
    if unsafe { OpenProcessToken(h_proc, TOKEN_QUERY, &mut h_tok) == 0 } || h_tok.is_null() {
        return None;
    }

    let mut needed: u32 = 0;
    unsafe {
        GetTokenInformation(h_tok, TokenUser, null_mut(), 0, &mut needed);
    }
    if needed == 0 {
        unsafe { CloseHandle(h_tok) };
        return None;
    }

    let mut buf = vec![0u8; needed as usize];
    let ok = unsafe {
        GetTokenInformation(
            h_tok,
            TokenUser,
            buf.as_mut_ptr() as *mut c_void,
            needed,
            &mut needed,
        ) != 0
    };
    unsafe { CloseHandle(h_tok) };
    if !ok {
        return None;
    }

    let token_user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
    let sid = token_user.User.Sid;
    if sid.is_null() {
        return None;
    }

    let sid_len = unsafe { GetLengthSid(sid) } as usize;
    if sid_len == 0 || sid_len > 256 {
        return None;
    }
    let sid_bytes = unsafe { std::slice::from_raw_parts(sid as *const u8, sid_len) }.to_vec();
    if let Some(cached) = cache.get(&sid_bytes) {
        return Some(cached.clone());
    }

    let mut name_len: u32 = 0;
    let mut domain_len: u32 = 0;
    let mut use_kind: SID_NAME_USE = 0;
    unsafe {
        LookupAccountSidW(
            null(),
            sid,
            null_mut(),
            &mut name_len,
            null_mut(),
            &mut domain_len,
            &mut use_kind,
        );
    }
    if name_len == 0 {
        return None;
    }

    let mut name_buf = vec![0u16; name_len as usize];
    let mut domain_buf = vec![0u16; domain_len.max(1) as usize];
    let resolved = unsafe {
        LookupAccountSidW(
            null(),
            sid,
            name_buf.as_mut_ptr(),
            &mut name_len,
            domain_buf.as_mut_ptr(),
            &mut domain_len,
            &mut use_kind,
        ) != 0
    };
    if !resolved {
        return None;
    }

    let username = from_wide_null(&name_buf);
    if !username.is_empty() {
        cache.insert(sid_bytes, username.clone());
        Some(username)
    } else {
        None
    }
}

fn enumerate_drive_roots() -> Vec<String> {
    let mut buf = vec![0u16; 256];
    let len = unsafe { GetLogicalDriveStringsW(buf.len() as u32, buf.as_mut_ptr()) } as usize;
    if len == 0 {
        return Vec::new();
    }
    let slice = &buf[..len.min(buf.len())];
    let mut roots = Vec::new();
    let mut start = 0;
    for (i, &ch) in slice.iter().enumerate() {
        if ch == 0 {
            if i > start {
                roots.push(String::from_utf16_lossy(&slice[start..i]));
            }
            start = i + 1;
        }
    }
    roots
}

fn get_volume_label_and_fs(wide_root: &[u16]) -> (String, String) {
    let mut label_buf = [0u16; 261];
    let mut fs_buf = [0u16; 64];
    let ok = unsafe {
        GetVolumeInformationW(
            wide_root.as_ptr(),
            label_buf.as_mut_ptr(),
            label_buf.len() as u32,
            null_mut(),
            null_mut(),
            null_mut(),
            fs_buf.as_mut_ptr(),
            fs_buf.len() as u32,
        ) != 0
    };
    if ok {
        (from_wide_null(&label_buf), from_wide_null(&fs_buf))
    } else {
        (String::new(), "NTFS".to_string())
    }
}

fn read_volume_io_counters(drive_letter: &str) -> Option<(u64, u64, Option<u32>)> {
    // Open `\\.\C:` with dwDesiredAccess = 0 (metadata/ioctl query without exclusive lock)
    let dev_path = to_wide_null(&format!(r"\\.\{drive_letter}"));
    let h = unsafe {
        CreateFileW(
            dev_path.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE || h.is_null() {
        return None;
    }

    let mut perf: DISK_PERFORMANCE = unsafe { zeroed() };
    let mut bytes_returned: u32 = 0;
    let perf_ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_DISK_PERFORMANCE,
            null(),
            0,
            &mut perf as *mut _ as *mut c_void,
            size_of::<DISK_PERFORMANCE>() as u32,
            &mut bytes_returned,
            null_mut(),
        ) != 0
    };

    let mut sdn: STORAGE_DEVICE_NUMBER = unsafe { zeroed() };
    let mut sdn_returned: u32 = 0;
    let disk_num = if unsafe {
        DeviceIoControl(
            h,
            IOCTL_STORAGE_GET_DEVICE_NUMBER,
            null(),
            0,
            &mut sdn as *mut _ as *mut c_void,
            size_of::<STORAGE_DEVICE_NUMBER>() as u32,
            &mut sdn_returned,
            null_mut(),
        ) != 0
    } {
        Some(sdn.DeviceNumber)
    } else {
        None
    };

    unsafe { CloseHandle(h) };

    if perf_ok {
        Some((
            perf.BytesRead.max(0) as u64,
            perf.BytesWritten.max(0) as u64,
            disk_num,
        ))
    } else {
        None
    }
}

struct AdapterInfo {
    luid: u64,
    if_index: u32,
    friendly_name: String,
    description: String,
    if_type: u32,
    oper_status: i32,
    ipv4: Vec<String>,
    ipv6: Vec<String>,
}

fn read_adapters_info() -> Vec<AdapterInfo> {
    let mut out = Vec::new();
    let mut buf_len: u32 = 32 * 1024;
    let mut buf: Vec<u8> = vec![0u8; buf_len as usize];

    for _ in 0..3 {
        let ret = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC as u32,
                GAA_FLAG_INCLUDE_PREFIX,
                null_mut(),
                buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                &mut buf_len,
            )
        };
        if ret == ERROR_BUFFER_OVERFLOW {
            buf.resize(buf_len as usize, 0);
            continue;
        }
        if ret != NO_ERROR {
            return out;
        }
        break;
    }

    unsafe {
        let mut cur = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !cur.is_null() {
            let a = &*cur;
            let mut ipv4 = Vec::new();
            let mut ipv6_global = Vec::new();
            let mut ipv6_link_local = Vec::new();

            let mut ua = a.FirstUnicastAddress;
            while !ua.is_null() {
                let addr = &*ua;
                let sa = addr.Address.lpSockaddr;
                if !sa.is_null() {
                    let family = (*sa).sa_family;
                    if family == AF_INET {
                        let sin = &*(sa as *const SOCKADDR_IN);
                        let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.S_un.S_addr));
                        if !ip.is_loopback() && !ip.is_unspecified() {
                            let s = ip.to_string();
                            if !ipv4.contains(&s) {
                                ipv4.push(s);
                            }
                        }
                    } else if family == AF_INET6 {
                        let sin6 = &*(sa as *const SOCKADDR_IN6);
                        let ip = Ipv6Addr::from(sin6.sin6_addr.u.Byte);
                        if !ip.is_loopback() && !ip.is_unspecified() {
                            let s = ip.to_string();
                            let seg0 = ip.segments()[0];
                            if (seg0 & 0xffc0) == 0xfe80 {
                                if !ipv6_link_local.contains(&s) {
                                    ipv6_link_local.push(s);
                                }
                            } else if !ipv6_global.contains(&s) {
                                ipv6_global.push(s);
                            }
                        }
                    }
                }
                ua = addr.Next;
            }

            let ipv6 = if !ipv6_global.is_empty() {
                ipv6_global
            } else {
                ipv6_link_local
            };

            out.push(AdapterInfo {
                luid: a.Luid.Value,
                if_index: a.Anonymous1.Anonymous.IfIndex,
                friendly_name: from_pwstr(a.FriendlyName),
                description: from_pwstr(a.Description),
                if_type: a.IfType,
                oper_status: a.OperStatus,
                ipv4,
                ipv6,
            });

            cur = a.Next;
        }
    }

    out
}

fn read_if_table_counters() -> HashMap<u64, (u64, u64)> {
    let mut map = HashMap::new();
    let mut table_ptr: *mut MIB_IF_TABLE2 = null_mut();
    let ret = unsafe { GetIfTable2(&mut table_ptr) };
    if ret != NO_ERROR || table_ptr.is_null() {
        return map;
    }

    unsafe {
        let count = (*table_ptr).NumEntries as usize;
        let rows = std::slice::from_raw_parts((*table_ptr).Table.as_ptr(), count);
        for row in rows {
            map.insert(row.InterfaceLuid.Value, (row.InOctets, row.OutOctets));
        }
        FreeMibTable(table_ptr as *const c_void);
    }

    map
}
