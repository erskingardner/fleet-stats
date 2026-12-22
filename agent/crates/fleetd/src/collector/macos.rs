use crate::collector::{
    CollectionResult, PlatformCollector, ProcessScan, ProcessTotals, TopProcesses, resolve_uid,
    top_k_by,
};
use crate::model::{
    CoreKind, CoreUsage, CpuMetrics, DiskMetrics, DiskVolume, HostInfo, HostSnapshot,
    MemoryMetrics, NetworkInterface, NetworkMetrics, OsKind, PressureLevel, ProcessCpu,
    ProcessDiskIo, ProcessMemory, ProcessNetIo,
};
use chrono::Utc;
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, c_void};
use std::io::Read;
use std::mem::{size_of, zeroed};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::fd::AsRawFd;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

// Mach / Libproc / IOKit FFI
const PROCESSOR_CPU_LOAD_INFO: i32 = 2;
const CPU_STATE_USER: usize = 0;
const CPU_STATE_SYSTEM: usize = 1;
const CPU_STATE_IDLE: usize = 2;
const CPU_STATE_NICE: usize = 3;
const CPU_STATE_MAX: usize = 4;

const HOST_VM_INFO64: i32 = 4;
const PROC_PIDTBSDINFO: i32 = 3;
const PROC_PIDTASKINFO: i32 = 4;
const RUSAGE_INFO_V4: i32 = 4;
const MNT_NOWAIT: i32 = 2;
const MNT_LOCAL: u32 = 0x00001000;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct VmStatistics64 {
    free_count: u32,
    active_count: u32,
    inactive_count: u32,
    wire_count: u32,
    zero_fill_count: u64,
    reactivations: u64,
    pageins: u64,
    pageouts: u64,
    faults: u64,
    cow_faults: u64,
    lookups: u64,
    hits: u64,
    purges: u64,
    purgeable_count: u32,
    speculative_count: u32,
    decompressions: u64,
    compressions: u64,
    swapins: u64,
    swapouts: u64,
    compressor_page_count: u32,
    throttled_count: u32,
    external_page_count: u32,
    internal_page_count: u32,
    total_uncompressed_pages_in_compressor: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct XswUsage {
    xsu_total: u64,
    xsu_avail: u64,
    xsu_used: u64,
    xsu_pagesize: u32,
    xsu_encrypted: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ProcBsdInfo {
    pbi_flags: u32,
    pbi_status: u32,
    pbi_xstatus: u32,
    pbi_pid: u32,
    pbi_ppid: u32,
    pbi_uid: u32,
    pbi_gid: u32,
    pbi_ruid: u32,
    pbi_rgid: u32,
    pbi_svuid: u32,
    pbi_svgid: u32,
    rfu_1: u32,
    pbi_comm: [libc::c_char; 16],
    pbi_name: [libc::c_char; 32],
    pbi_nfiles: u32,
    pbi_pgid: u32,
    pbi_pjobc: u32,
    e_tdev: u32,
    e_tpgid: u32,
    pbi_nice: i32,
    pbi_start_tvsec: u64,
    pbi_start_tvusec: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct ProcTaskInfo {
    pti_virtual_size: u64,
    pti_resident_size: u64,
    pti_total_user: u64,
    pti_total_system: u64,
    pti_threads_user: u64,
    pti_threads_system: u64,
    pti_policy: i32,
    pti_faults: i32,
    pti_pageins: i32,
    pti_cow_faults: i32,
    pti_messages_sent: i32,
    pti_messages_received: i32,
    pti_syscalls_mach: i32,
    pti_syscalls_unix: i32,
    pti_csw: i32,
    pti_threadnum: i32,
    pti_numrunning: i32,
    pti_priority: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RusageInfoV4 {
    ri_uuid: [u8; 16],
    ri_user_time: u64,
    ri_system_time: u64,
    ri_pkg_idle_wkups: u64,
    ri_interrupt_wkups: u64,
    ri_pageins: u64,
    ri_wired_size: u64,
    ri_resident_size: u64,
    ri_phys_footprint: u64,
    ri_proc_start_abstime: u64,
    ri_proc_exit_abstime: u64,
    ri_child_user_time: u64,
    ri_child_system_time: u64,
    ri_child_pkg_idle_wkups: u64,
    ri_child_interrupt_wkups: u64,
    ri_child_pageins: u64,
    ri_child_elapsed_abstime: u64,
    ri_diskio_bytesread: u64,
    ri_diskio_byteswritten: u64,
    ri_cpu_time_qos_default: u64,
    ri_cpu_time_qos_maintenance: u64,
    ri_cpu_time_qos_background: u64,
    ri_cpu_time_qos_utility: u64,
    ri_cpu_time_qos_legacy: u64,
    ri_cpu_time_qos_user_initiated: u64,
    ri_cpu_time_qos_user_interactive: u64,
    ri_billed_system_time: u64,
    ri_serviced_system_time: u64,
    ri_logical_writes: u64,
    ri_lifetime_max_phys_footprint: u64,
    ri_instructions: u64,
    ri_cycles: u64,
    ri_billed_energy: u64,
    ri_serviced_energy: u64,
    ri_interval_max_phys_footprint: u64,
    ri_runnable_time: u64,
}

#[repr(C, packed(4))]
#[derive(Clone, Copy)]
struct IfData64 {
    ifi_type: u8,
    ifi_typelen: u8,
    ifi_physical: u8,
    ifi_addrlen: u8,
    ifi_hdrlen: u8,
    ifi_recvquota: u8,
    ifi_xmitquota: u8,
    ifi_unused1: u8,
    ifi_mtu: u32,
    ifi_metric: u32,
    ifi_baudrate: u64,
    ifi_ipackets: u64,
    ifi_ierrors: u64,
    ifi_opackets: u64,
    ifi_oerrors: u64,
    ifi_collisions: u64,
    ifi_ibytes: u64,
    ifi_obytes: u64,
    ifi_imcasts: u64,
    ifi_omcasts: u64,
    ifi_iqdrops: u64,
    ifi_noproto: u64,
    ifi_recvtiming: u32,
    ifi_xmittiming: u32,
    ifi_lastchange: libc::timeval32,
}

#[repr(C, packed(4))]
#[derive(Clone, Copy)]
struct IfMibData {
    ifmd_name: [libc::c_char; 16],
    ifmd_pcount: u32,
    ifmd_flags: u32,
    ifmd_snd_len: u32,
    ifmd_snd_maxlen: u32,
    ifmd_snd_drops: u32,
    ifmd_filler: [u32; 4],
    ifmd_data: IfData64,
}

unsafe extern "C" {
    fn mach_host_self() -> u32;
    fn mach_task_self() -> u32;
    fn mach_port_deallocate(task: u32, name: u32) -> i32;
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;
    fn host_processor_info(
        host: u32,
        flavor: i32,
        out_processor_count: *mut u32,
        out_processor_info: *mut *mut i32,
        out_processor_info_cnt: *mut u32,
    ) -> i32;
    fn host_statistics64(
        host: u32,
        flavor: i32,
        host_info_out: *mut i32,
        host_info_out_cnt: *mut u32,
    ) -> i32;
    fn vm_deallocate(target_task: u32, address: usize, size: usize) -> i32;
    fn proc_listallpids(buffer: *mut c_void, buffersize: i32) -> i32;
    fn proc_pidinfo(
        pid: i32,
        flavor: i32,
        arg: u64,
        buffer: *mut c_void,
        buffersize: i32,
    ) -> i32;
    fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut c_void) -> i32;
}

// IOKit & CoreFoundation minimal FFI for block storage byte counters
#[link(name = "IOKit", kind = "framework")]
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kIOMainPortDefault: u32;
    fn IOServiceMatching(name: *const libc::c_char) -> *mut c_void;
    fn IOServiceGetMatchingServices(
        main_port: u32,
        matching: *mut c_void,
        existing: *mut u32,
    ) -> i32;
    fn IOIteratorNext(iterator: u32) -> u32;
    fn IOObjectRelease(object: u32) -> i32;
    fn IORegistryEntryCreateCFProperties(
        entry: u32,
        properties: *mut *mut c_void,
        allocator: *const c_void,
        options: u32,
    ) -> i32;
    fn IORegistryEntryGetChildIterator(
        entry: u32,
        plane: *const libc::c_char,
        iterator: *mut u32,
    ) -> i32;

    fn CFRelease(cf: *const c_void);
    fn CFStringCreateWithCString(
        alloc: *const c_void,
        c_str: *const libc::c_char,
        encoding: u32,
    ) -> *const c_void;
    fn CFDictionaryGetValue(the_dict: *const c_void, key: *const c_void) -> *const c_void;
    fn CFNumberGetValue(number: *const c_void, the_type: isize, value_ptr: *mut c_void) -> bool;
    fn CFStringGetCString(
        the_string: *const c_void,
        buffer: *mut libc::c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> bool;
    fn CFGetTypeID(cf: *const c_void) -> usize;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFStringGetTypeID() -> usize;
}

const K_CF_STRING_ENCODING_UTF8: u32 = 0x08000100;
const K_CF_NUMBER_SINT64_TYPE: isize = 4;
// Target 4s nettop cadence with 500ms tolerance so 2s sampler jitter doesn't slip polls to 6s.
const NETTOP_POLL_GATE: Duration = Duration::from_millis(3500);
const NETTOP_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_UID_CACHE_ENTRIES: usize = 2048;
const TOP_PROCESS_LIMIT: usize = 12;

pub struct MacosCollector {
    hostname: String,
    os_version: String,
    arch: String,
    cpu_model: String,
    boot_id: String,
    page_size: u64,
    total_memory: u64,
    perf_cores: Option<usize>,
    eff_cores: Option<usize>,
    timebase: MachTimebaseInfo,
    host_port: u32,

    prev_sample_at: Option<Instant>,
    prev_core_ticks: Vec<[u32; CPU_STATE_MAX]>,
    pids_buf: Vec<i32>,
    prev_scan_at: Option<Instant>,
    prev_procs: HashMap<u32, ProcessTotals>,
    top_processes: TopProcesses,
    uid_cache: HashMap<u32, String>,
    prev_disk_io: HashMap<String, (u64, u64)>,
    prev_if_bytes: HashMap<String, (u64, u64)>,
    last_nettop_attempt: Option<Instant>,
    last_nettop_sample_at: Option<Instant>,
    prev_nettop: HashMap<u32, (u64, u64)>,
    /// `None` until two samples have been compared.
    cached_nettop_top: Option<Vec<ProcessNetIo>>,
}

impl Drop for MacosCollector {
    fn drop(&mut self) {
        if self.host_port != 0 {
            unsafe {
                mach_port_deallocate(mach_task_self(), self.host_port);
            }
        }
    }
}

impl MacosCollector {
    pub fn new() -> Self {
        let hostname = get_hostname();
        let os_version = get_macos_version();
        let arch = std::env::consts::ARCH.to_string();
        let cpu_model = sysctl_string("machdep.cpu.brand_string")
            .unwrap_or_else(|| format!("Apple Mac ({arch})"));
        let boot_time = sysctl_boottime().unwrap_or(0);
        let boot_id = format!("macos-boot-{boot_time}");
        let page_size = sysctl_u64("hw.pagesize").unwrap_or(16384);
        let total_memory = sysctl_u64("hw.memsize").unwrap_or(0);
        let perf_cores = sysctl_u64("hw.perflevel0.logicalcpu").map(|v| v as usize);
        let eff_cores = sysctl_u64("hw.perflevel1.logicalcpu").map(|v| v as usize);

        let mut timebase = MachTimebaseInfo { numer: 1, denom: 1 };
        unsafe {
            mach_timebase_info(&mut timebase);
        }
        if timebase.denom == 0 {
            timebase.denom = 1;
        }
        let host_port = unsafe { mach_host_self() };

        Self {
            hostname,
            os_version,
            arch,
            cpu_model,
            boot_id,
            page_size,
            total_memory,
            perf_cores,
            eff_cores,
            timebase,
            host_port,
            prev_sample_at: None,
            prev_core_ticks: Vec::new(),
            pids_buf: Vec::new(),
            prev_scan_at: None,
            prev_procs: HashMap::new(),
            top_processes: TopProcesses::default(),
            uid_cache: HashMap::new(),
            prev_disk_io: HashMap::new(),
            prev_if_bytes: HashMap::new(),
            last_nettop_attempt: None,
            last_nettop_sample_at: None,
            prev_nettop: HashMap::new(),
            cached_nettop_top: None,
        }
    }

    fn collect_cpu_cores(&mut self) -> (f64, f64, f64, f64, Vec<CoreUsage>) {
        let current = read_cpu_ticks(self.host_port);
        if current.is_empty() {
            return (0.0, 0.0, 0.0, 100.0, Vec::new());
        }

        let mut cores = Vec::with_capacity(current.len());
        let mut sum_user = 0_u64;
        let mut sum_sys = 0_u64;
        let mut sum_idle = 0_u64;
        let mut sum_total = 0_u64;

        let p_count = self.perf_cores;
        let e_count = self.eff_cores;

        for (idx, ticks) in current.iter().enumerate() {
            let kind = match (p_count, e_count) {
                (Some(p), Some(e)) if p > 0 && e > 0 => {
                    // On Apple Silicon, E-cores are typically indexed first or last depending on chip;
                    // label cleanly when both perf levels exist.
                    if idx < p {
                        CoreKind::Performance
                    } else {
                        CoreKind::Efficiency
                    }
                }
                _ => CoreKind::Standard,
            };

            let usage = if let Some(prev) = self.prev_core_ticks.get(idx) {
                let du = ticks[CPU_STATE_USER].wrapping_sub(prev[CPU_STATE_USER]) as u64
                    + ticks[CPU_STATE_NICE].wrapping_sub(prev[CPU_STATE_NICE]) as u64;
                let ds = ticks[CPU_STATE_SYSTEM].wrapping_sub(prev[CPU_STATE_SYSTEM]) as u64;
                let di = ticks[CPU_STATE_IDLE].wrapping_sub(prev[CPU_STATE_IDLE]) as u64;
                let dt = du + ds + di;
                sum_user += du;
                sum_sys += ds;
                sum_idle += di;
                sum_total += dt;
                if dt > 0 {
                    ((du + ds) as f64 / dt as f64) * 100.0
                } else {
                    0.0
                }
            } else {
                0.0
            };

            cores.push(CoreUsage {
                index: idx,
                usage_pct: clamp_pct(usage),
                kind,
            });
        }

        self.prev_core_ticks = current;

        if sum_total == 0 {
            return (0.0, 0.0, 0.0, 100.0, cores);
        }

        let user_pct = clamp_pct((sum_user as f64 / sum_total as f64) * 100.0);
        let sys_pct = clamp_pct((sum_sys as f64 / sum_total as f64) * 100.0);
        let idle_pct = clamp_pct((sum_idle as f64 / sum_total as f64) * 100.0);
        let total_pct = clamp_pct(user_pct + sys_pct);

        (total_pct, user_pct, sys_pct, idle_pct, cores)
    }

    fn scan_processes(&mut self) {
        struct CpuCandidate {
            pid: u32,
            uid: u32,
            name: [libc::c_char; 32],
            cpu_pct: f64,
            memory_bytes: u64,
        }
        struct MemCandidate {
            pid: u32,
            uid: u32,
            name: [libc::c_char; 32],
            memory_bytes: u64,
        }
        struct DiskCandidate {
            pid: u32,
            uid: u32,
            name: [libc::c_char; 32],
            read_bps: u64,
            write_bps: u64,
            total_bps: u64,
        }

        let now = Instant::now();
        let dt_secs = self
            .prev_scan_at
            .replace(now)
            .map_or(0.0, |prev| now.duration_since(prev).as_secs_f64());

        list_all_pids_into(&mut self.pids_buf);
        let mut next_prev = HashMap::with_capacity(self.pids_buf.len());
        if self.uid_cache.len() > MAX_UID_CACHE_ENTRIES {
            self.uid_cache.clear();
        }

        let mut cpu_candidates = Vec::new();
        let mut mem_candidates = Vec::with_capacity(self.pids_buf.len());
        let mut disk_candidates = Vec::new();

        for &pid in &self.pids_buf {
            if pid <= 0 {
                continue;
            }
            let mut bsd: ProcBsdInfo = unsafe { zeroed() };
            let got_bsd = unsafe {
                proc_pidinfo(
                    pid,
                    PROC_PIDTBSDINFO,
                    0,
                    &mut bsd as *mut _ as *mut c_void,
                    size_of::<ProcBsdInfo>() as i32,
                )
            };
            if got_bsd <= 0 {
                continue;
            }
            let Some(raw_name) = extract_proc_name_buf(&bsd) else {
                continue;
            };

            let mut rusage: RusageInfoV4 = unsafe { zeroed() };
            let got_rusage = unsafe {
                proc_pid_rusage(pid, RUSAGE_INFO_V4, &mut rusage as *mut _ as *mut c_void) == 0
            };

            // RUSAGE_INFO_V4 already provides CPU ticks, physical footprint, resident size, and
            // disk I/O in one syscall; only fall back to PROC_PIDTASKINFO if rusage fails.
            let (cpu_ticks, mem_bytes, disk_read, disk_write) = if got_rusage {
                let ticks = rusage.ri_user_time.saturating_add(rusage.ri_system_time);
                let mem = if rusage.ri_phys_footprint > 0 {
                    rusage.ri_phys_footprint
                } else {
                    rusage.ri_resident_size
                };
                (
                    ticks,
                    mem,
                    rusage.ri_diskio_bytesread,
                    rusage.ri_diskio_byteswritten,
                )
            } else {
                let mut task: ProcTaskInfo = unsafe { zeroed() };
                let got_task = unsafe {
                    proc_pidinfo(
                        pid,
                        PROC_PIDTASKINFO,
                        0,
                        &mut task as *mut _ as *mut c_void,
                        size_of::<ProcTaskInfo>() as i32,
                    )
                };
                if got_task > 0 {
                    (
                        task.pti_total_user.saturating_add(task.pti_total_system),
                        task.pti_resident_size,
                        0,
                        0,
                    )
                } else {
                    (0, 0, 0, 0)
                }
            };

            let cpu_ns = (cpu_ticks as u128 * self.timebase.numer as u128
                / self.timebase.denom as u128) as u64;

            let pid_u32 = pid as u32;
            let totals = ProcessTotals {
                cpu_ns,
                disk_read,
                disk_write,
            };
            if dt_secs > 0.05 {
                let (cpu_pct, read_bps, write_bps) =
                    totals.rates_since(self.prev_procs.get(&pid_u32), dt_secs);
                if cpu_pct >= 0.05 {
                    cpu_candidates.push(CpuCandidate {
                        pid: pid_u32,
                        uid: bsd.pbi_uid,
                        name: raw_name,
                        cpu_pct,
                        memory_bytes: mem_bytes,
                    });
                }

                let total_bps = read_bps.saturating_add(write_bps);
                if total_bps > 0 {
                    disk_candidates.push(DiskCandidate {
                        pid: pid_u32,
                        uid: bsd.pbi_uid,
                        name: raw_name,
                        read_bps,
                        write_bps,
                        total_bps,
                    });
                }
            }

            if mem_bytes > 0 {
                mem_candidates.push(MemCandidate {
                    pid: pid_u32,
                    uid: bsd.pbi_uid,
                    name: raw_name,
                    memory_bytes: mem_bytes,
                });
            }

            next_prev.insert(pid_u32, totals);
        }

        self.prev_procs = next_prev;

        top_k_by(&mut cpu_candidates, TOP_PROCESS_LIMIT, |a, b| {
            b.cpu_pct.total_cmp(&a.cpu_pct)
        });
        top_k_by(&mut mem_candidates, TOP_PROCESS_LIMIT, |a, b| {
            b.memory_bytes.cmp(&a.memory_bytes)
        });
        top_k_by(&mut disk_candidates, TOP_PROCESS_LIMIT, |a, b| {
            b.total_bps.cmp(&a.total_bps)
        });

        let cpu_list = cpu_candidates
            .into_iter()
            .map(|c| ProcessCpu {
                pid: c.pid,
                name: cstr_to_string(&c.name),
                user: resolve_uid(&mut self.uid_cache, c.uid),
                cpu_pct: c.cpu_pct,
                memory_bytes: c.memory_bytes,
            })
            .collect();

        let mem_list = mem_candidates
            .into_iter()
            .map(|c| ProcessMemory {
                pid: c.pid,
                name: cstr_to_string(&c.name),
                user: resolve_uid(&mut self.uid_cache, c.uid),
                memory_bytes: c.memory_bytes,
                oom_score: None,
            })
            .collect();

        let disk_list = disk_candidates
            .into_iter()
            .map(|c| ProcessDiskIo {
                pid: c.pid,
                name: cstr_to_string(&c.name),
                user: resolve_uid(&mut self.uid_cache, c.uid),
                read_bps: c.read_bps,
                write_bps: c.write_bps,
                total_bps: c.total_bps,
            })
            .collect();

        self.top_processes = (cpu_list, mem_list, disk_list);
    }

    fn collect_memory(&self, top_processes: Vec<ProcessMemory>) -> MemoryMetrics {
        let mut vm: VmStatistics64 = unsafe { zeroed() };
        let mut count = (size_of::<VmStatistics64>() / size_of::<u32>()) as u32;
        let kr = unsafe {
            host_statistics64(
                self.host_port,
                HOST_VM_INFO64,
                &mut vm as *mut _ as *mut i32,
                &mut count,
            )
        };

        let page = self.page_size;
        let total = self.total_memory;

        let (app_bytes, wired_bytes, compressed_bytes, cached_bytes, used_bytes, free_bytes) =
            if kr == 0 && total > 0 {
                let app_pages = vm.internal_page_count.saturating_sub(vm.purgeable_count) as u64;
                let app = app_pages.saturating_mul(page);
                let wired = (vm.wire_count as u64).saturating_mul(page);
                let compressed = (vm.compressor_page_count as u64).saturating_mul(page);
                let cached = (vm.external_page_count as u64 + vm.purgeable_count as u64)
                    .saturating_mul(page);
                let used = app.saturating_add(wired).saturating_add(compressed).min(total);
                let free = total.saturating_sub(used.saturating_add(cached));
                (app, wired, compressed, cached, used, free)
            } else {
                (0, 0, 0, 0, 0, total)
            };

        let swap = sysctl_swapusage().unwrap_or_default();
        let used_pct = if total > 0 {
            clamp_pct((used_bytes as f64 / total as f64) * 100.0)
        } else {
            0.0
        };

        let pressure_code = sysctl_i32("kern.memorystatus_vm_pressure_level").unwrap_or(1);
        let pressure_level = match pressure_code {
            4 => PressureLevel::Critical,
            2 => PressureLevel::Warn,
            _ => PressureLevel::Normal,
        };

        // Smooth pressure percentage matching macOS Activity Monitor intuition
        let raw_pressure = if total > 0 {
            let weighted = wired_bytes as f64 * 1.15
                + compressed_bytes as f64 * 1.25
                + app_bytes as f64 * 0.72
                + swap.xsu_used as f64 * 0.50;
            clamp_pct((weighted / total as f64) * 100.0)
        } else {
            0.0
        };
        let pressure_pct = match pressure_level {
            PressureLevel::Critical => raw_pressure.max(85.0),
            PressureLevel::Warn => raw_pressure.max(60.0),
            PressureLevel::Normal => raw_pressure.min(65.0),
        };

        MemoryMetrics {
            total_bytes: total,
            used_bytes,
            used_pct,
            app_bytes,
            wired_bytes,
            compressed_bytes,
            cached_bytes,
            free_bytes,
            swap_used_bytes: swap.xsu_used,
            swap_total_bytes: swap.xsu_total,
            pressure_level,
            pressure_pct,
            psi_some_avg10: None,
            psi_full_avg10: None,
            top_processes,
        }
    }

    fn collect_disks(&mut self, dt_secs: f64, top_processes: Vec<ProcessDiskIo>) -> DiskMetrics {
        // Read per-block-device IOKit byte totals
        let io_totals = read_iokit_disk_bytes();
        let mut dev_rates: HashMap<String, (u64, u64)> = HashMap::new();
        let mut total_read_bps = 0_u64;
        let mut total_write_bps = 0_u64;

        for (bsd_name, (r_bytes, w_bytes)) in &io_totals {
            if let Some((pr, pw)) = self.prev_disk_io.get(bsd_name) {
                if dt_secs > 0.05 {
                    let r_bps = (r_bytes.saturating_sub(*pr) as f64 / dt_secs) as u64;
                    let w_bps = (w_bytes.saturating_sub(*pw) as f64 / dt_secs) as u64;
                    dev_rates.insert(bsd_name.clone(), (r_bps, w_bps));
                    total_read_bps = total_read_bps.saturating_add(r_bps);
                    total_write_bps = total_write_bps.saturating_add(w_bps);
                }
            }
        }
        self.prev_disk_io = io_totals;

        let mut volumes = Vec::new();
        let mut seen_devices: HashSet<String> = HashSet::new();
        let mut mntbuf: *mut libc::statfs = std::ptr::null_mut();
        let count = unsafe { libc::getmntinfo(&mut mntbuf, MNT_NOWAIT) };

        if count > 0 && !mntbuf.is_null() {
            let slice = unsafe { std::slice::from_raw_parts(mntbuf, count as usize) };
            for fs in slice {
                let mount = cstr_to_string(&fs.f_mntonname);
                let from = cstr_to_string(&fs.f_mntfromname);
                let fstype = cstr_to_string(&fs.f_fstypename);

                if matches!(
                    fstype.as_str(),
                    "devfs" | "autofs" | "mtmfs" | "nullfs" | "vmhgfs" | "lifs"
                ) {
                    continue;
                }
                if !from.starts_with("/dev/") {
                    continue;
                }
                // Filter macOS internal APFS helper mounts so we don't duplicate Macintosh HD
                if mount.starts_with("/System/Volumes/")
                    || mount.starts_with("/private/var/vm")
                    || mount.starts_with("/Library/Developer/CoreSimulator")
                    || matches!(
                        mount.as_str(),
                        "/Volumes/Recovery" | "/Volumes/Preboot" | "/Volumes/VM" | "/Volumes/Update"
                    )
                {
                    continue;
                }
                // Keep root "/" and any mounted user volumes under "/Volumes/"
                let is_primary = mount == "/";
                if !is_primary && !mount.starts_with("/Volumes/") {
                    continue;
                }
                if !seen_devices.insert(mount.clone()) {
                    continue;
                }

                let block_size = fs.f_bsize as u64;
                let total = fs.f_blocks.saturating_mul(block_size);
                let free = fs.f_bavail.saturating_mul(block_size);
                let used = total.saturating_sub(free);
                let used_pct = if total > 0 {
                    clamp_pct((used as f64 / total as f64) * 100.0)
                } else {
                    0.0
                };

                let is_local = (fs.f_flags & MNT_LOCAL) != 0;
                let is_external = !is_primary && (mount.starts_with("/Volumes/") || !is_local);

                let name = if is_primary {
                    "Macintosh HD".to_string()
                } else {
                    mount
                        .trim_start_matches("/Volumes/")
                        .to_string()
                };

                // Map `/dev/disk3s1s1` -> parent whole disk `disk3` or match total for primary
                let parent_disk = extract_bsd_disk_prefix(&from);
                let (read_bps, write_bps) = parent_disk
                    .as_deref()
                    .and_then(|d| dev_rates.get(d).copied())
                    .unwrap_or_else(|| {
                        if is_primary && dev_rates.len() == 1 {
                            (total_read_bps, total_write_bps)
                        } else {
                            (0, 0)
                        }
                    });

                volumes.push(DiskVolume {
                    id: from,
                    name,
                    mount_point: mount,
                    filesystem: fstype,
                    is_external,
                    is_primary,
                    total_bytes: total,
                    used_bytes: used,
                    free_bytes: free,
                    used_pct,
                    read_bps,
                    write_bps,
                });
            }
        }

        // Primary first, then external alphabetically
        volumes.sort_by(|a, b| {
            b.is_primary
                .cmp(&a.is_primary)
                .then_with(|| a.is_external.cmp(&b.is_external))
                .then_with(|| a.name.cmp(&b.name))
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

    fn collect_network(&mut self, dt_secs: f64, collect_net_procs: bool) -> NetworkMetrics {
        let mut if_map: HashMap<String, (bool, Vec<String>, Vec<String>, u64, u64)> = HashMap::new();

        // First collect 64-bit interface byte counters via IFMIB sysctl (no 4GB wrap)
        let mib_counters = read_macos_ifmib_counters();

        unsafe {
            let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
            if libc::getifaddrs(&mut ifap) == 0 && !ifap.is_null() {
                let mut cur = ifap;
                while !cur.is_null() {
                    let ifa = &*cur;
                    if !ifa.ifa_name.is_null() {
                        let name = CStr::from_ptr(ifa.ifa_name).to_string_lossy().into_owned();
                        let flags = ifa.ifa_flags as i32;
                        let is_up = (flags & libc::IFF_UP) != 0 && (flags & libc::IFF_RUNNING) != 0;
                        let is_loopback = (flags & libc::IFF_LOOPBACK) != 0;

                        if !is_loopback && should_keep_macos_iface(&name) {
                            let entry = if_map
                                .entry(name.clone())
                                .or_insert_with(|| (is_up, Vec::new(), Vec::new(), 0, 0));
                            entry.0 = entry.0 || is_up;

                            if !ifa.ifa_addr.is_null() {
                                let family = (*ifa.ifa_addr).sa_family as i32;
                                if family == libc::AF_INET {
                                    let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                                    let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                                    let s = ip.to_string();
                                    if !entry.1.contains(&s) {
                                        entry.1.push(s);
                                    }
                                } else if family == libc::AF_INET6 {
                                    let sin6 = &*(ifa.ifa_addr as *const libc::sockaddr_in6);
                                    let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                                    // Skip link-local fe80:: unless no global v6
                                    if !ip.is_unicast_link_local() {
                                        let s = ip.to_string();
                                        if !entry.2.contains(&s) {
                                            entry.2.push(s);
                                        }
                                    }
                                } else if family == libc::AF_LINK && !ifa.ifa_data.is_null() {
                                    if let Some((rx, tx)) = mib_counters.get(&name) {
                                        entry.3 = *rx;
                                        entry.4 = *tx;
                                    } else {
                                        let data = &*(ifa.ifa_data as *const libc::if_data);
                                        entry.3 = data.ifi_ibytes as u64;
                                        entry.4 = data.ifi_obytes as u64;
                                    }
                                }
                            }
                        }
                    }
                    cur = ifa.ifa_next;
                }
                libc::freeifaddrs(ifap);
            }
        }

        let mut total_up = 0_u64;
        let mut total_down = 0_u64;
        let mut interfaces = Vec::new();
        let mut next_prev_if = HashMap::new();

        for (name, (is_up, ipv4, ipv6, rx, tx)) in if_map {
            let has_addr = !ipv4.is_empty() || !ipv6.is_empty();
            let is_tailscale = name.starts_with("utun")
                && ipv4.iter().any(|ip| is_tailscale_ipv4(ip));

            // Skip inactive interfaces with no assigned IP addresses
            if !has_addr {
                continue;
            }

            let (down_bps, up_bps) = if let Some((prx, ptx)) = self.prev_if_bytes.get(&name) {
                if dt_secs > 0.05 {
                    (
                        (rx.saturating_sub(*prx) as f64 / dt_secs) as u64,
                        (tx.saturating_sub(*ptx) as f64 / dt_secs) as u64,
                    )
                } else {
                    (0, 0)
                }
            } else {
                (0, 0)
            };
            next_prev_if.insert(name.clone(), (rx, tx));

            let is_physical = name.starts_with("en");
            if is_physical && is_up {
                total_down = total_down.saturating_add(down_bps);
                total_up = total_up.saturating_add(up_bps);
            }

            let display_name = if is_tailscale {
                "Tailscale".to_string()
            } else if name == "en0" {
                "Wi-Fi / Primary".to_string()
            } else if name.starts_with("en") {
                format!("Ethernet ({name})")
            } else if name.starts_with("utun") {
                format!("VPN Tunnel ({name})")
            } else {
                name.clone()
            };

            interfaces.push(NetworkInterface {
                name,
                display_name,
                is_up,
                is_physical,
                ipv4,
                ipv6,
                upload_bps: up_bps,
                download_bps: down_bps,
            });
        }

        self.prev_if_bytes = next_prev_if;

        interfaces.sort_by(|a, b| {
            b.is_up
                .cmp(&a.is_up)
                .then_with(|| b.is_physical.cmp(&a.is_physical))
                .then_with(|| a.name.cmp(&b.name))
        });

        // Sample per-process network rates via periodic one-shot nettop only when clients are watching
        let top_processes = self.collect_nettop_top_processes(collect_net_procs);

        NetworkMetrics {
            upload_bps: total_up,
            download_bps: total_down,
            interfaces,
            top_processes,
        }
    }

    fn collect_nettop_top_processes(&mut self, collect_net_procs: bool) -> Vec<ProcessNetIo> {
        if !collect_net_procs {
            self.last_nettop_attempt = None;
            self.last_nettop_sample_at = None;
            self.prev_nettop.clear();
            self.cached_nettop_top = None;
            return Vec::new();
        }

        let now = Instant::now();
        // Someone just opened the list and only a baseline exists: take the second sample right
        // away instead of leaving the list empty for another interval.
        let only_baseline =
            self.last_nettop_sample_at.is_some() && self.cached_nettop_top.is_none();
        if !only_baseline
            && let Some(last) = self.last_nettop_attempt
            && now.duration_since(last) < NETTOP_POLL_GATE
        {
            return self.cached_nettop_top.clone().unwrap_or_default();
        }
        self.last_nettop_attempt = Some(now);

        let Some(raw) = run_nettop_once(NETTOP_TIMEOUT) else {
            self.last_nettop_sample_at = None;
            self.prev_nettop.clear();
            self.cached_nettop_top = None;
            return Vec::new();
        };

        let sampled_at = Instant::now();
        let current = parse_nettop_csv(&raw);
        if let Some(prev_at) = self.last_nettop_sample_at {
            let dt_secs = sampled_at.duration_since(prev_at).as_secs_f64();
            self.cached_nettop_top =
                Some(compute_nettop_rates(&self.prev_nettop, &current, dt_secs));
        }
        self.prev_nettop = current
            .into_iter()
            .map(|(pid, (_, bytes_in, bytes_out))| (pid, (bytes_in, bytes_out)))
            .collect();
        self.last_nettop_sample_at = Some(sampled_at);
        self.cached_nettop_top.clone().unwrap_or_default()
    }
}

impl PlatformCollector for MacosCollector {
    fn boot_id(&self) -> String {
        self.boot_id.clone()
    }

    fn collect(&mut self, scan: ProcessScan) -> CollectionResult {
        let now = Instant::now();
        let dt_secs = self
            .prev_sample_at
            .map(|p| now.duration_since(p).as_secs_f64())
            .unwrap_or(0.0);
        self.prev_sample_at = Some(now);

        let (total_pct, user_pct, system_pct, idle_pct, cores) = self.collect_cpu_cores();
        let load_avg = read_loadavg();
        if scan != ProcessScan::Skip {
            self.scan_processes();
        }
        let (top_cpu, top_mem, top_disk) = self.top_processes.clone();
        let memory = self.collect_memory(top_mem);
        let disks = self.collect_disks(dt_secs, top_disk);
        let network = self.collect_network(dt_secs, scan == ProcessScan::UsageAndTraffic);

        let uptime_secs = sysctl_boottime()
            .map(|bt| (Utc::now().timestamp() - bt).max(0) as u64)
            .unwrap_or(0);

        let snapshot = HostSnapshot {
            timestamp: Utc::now().timestamp_millis(),
            host: HostInfo {
                hostname: self.hostname.clone(),
                os: OsKind::Macos,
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
                load_avg,
                cores,
                top_processes: top_cpu,
            },
            memory,
            disks,
            network,
            active_alerts: Vec::new(),
            processes_scanned: scan != ProcessScan::Skip,
        };

        CollectionResult {
            snapshot,
            oom_events: Vec::new(),
        }
    }

    fn top_processes_now(&mut self) -> TopProcesses {
        self.scan_processes();
        self.top_processes.clone()
    }
}

fn read_cpu_ticks(host_port: u32) -> Vec<[u32; CPU_STATE_MAX]> {
    let mut num_cpus: u32 = 0;
    let mut cpu_info: *mut i32 = std::ptr::null_mut();
    let mut num_cpu_info: u32 = 0;

    let kr = unsafe {
        host_processor_info(
            host_port,
            PROCESSOR_CPU_LOAD_INFO,
            &mut num_cpus,
            &mut cpu_info,
            &mut num_cpu_info,
        )
    };
    if kr != 0 || cpu_info.is_null() || num_cpus == 0 {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(num_cpus as usize);
    unsafe {
        let slice = std::slice::from_raw_parts(cpu_info as *const u32, num_cpu_info as usize);
        for i in 0..(num_cpus as usize) {
            let base = i * CPU_STATE_MAX;
            if base + CPU_STATE_MAX <= slice.len() {
                out.push([
                    slice[base + CPU_STATE_USER],
                    slice[base + CPU_STATE_SYSTEM],
                    slice[base + CPU_STATE_IDLE],
                    slice[base + CPU_STATE_NICE],
                ]);
            }
        }
        vm_deallocate(
            mach_task_self(),
            cpu_info as usize,
            (num_cpu_info as usize) * size_of::<i32>(),
        );
    }
    out
}

fn read_loadavg() -> [f64; 3] {
    let mut load = [0.0_f64; 3];
    unsafe {
        libc::getloadavg(load.as_mut_ptr(), 3);
    }
    load
}

fn list_all_pids_into(pids: &mut Vec<i32>) {
    pids.clear();
    let estimated = unsafe { proc_listallpids(std::ptr::null_mut(), 0) };
    if estimated <= 0 {
        return;
    }
    let capacity = (estimated as usize) + 64;
    pids.resize(capacity, 0);
    // Apple's proc_listallpids returns the number of PIDs written (not bytes).
    let count = unsafe {
        proc_listallpids(
            pids.as_mut_ptr() as *mut c_void,
            (pids.len() * size_of::<i32>()) as i32,
        )
    };
    if count <= 0 {
        pids.clear();
        return;
    }
    pids.truncate((count as usize).min(pids.len()));
}

fn extract_proc_name_buf(bsd: &ProcBsdInfo) -> Option<[libc::c_char; 32]> {
    if bsd.pbi_name[0] != 0 {
        return Some(bsd.pbi_name);
    }
    if bsd.pbi_comm[0] != 0 {
        let mut buf = [0 as libc::c_char; 32];
        buf[..bsd.pbi_comm.len()].copy_from_slice(&bsd.pbi_comm);
        return Some(buf);
    }
    None
}

fn cstr_to_string(buf: &[libc::c_char]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    // SAFETY: `libc::c_char` and `u8` have identical size and alignment (1 byte).
    let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, len) };
    String::from_utf8_lossy(bytes).into_owned()
}

fn sysctl_string(name: &str) -> Option<String> {
    let cname = CString::new(name).ok()?;
    let mut len: usize = 0;
    unsafe {
        if libc::sysctlbyname(
            cname.as_ptr(),
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        ) != 0
            || len == 0
        {
            return None;
        }
        let mut buf = vec![0_u8; len];
        if libc::sysctlbyname(
            cname.as_ptr(),
            buf.as_mut_ptr() as *mut c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return None;
        }
        while buf.last() == Some(&0) {
            buf.pop();
        }
        String::from_utf8(buf).ok()
    }
}

fn sysctl_u64(name: &str) -> Option<u64> {
    let cname = CString::new(name).ok()?;
    let mut val: u64 = 0;
    let mut len = size_of::<u64>();
    let ok = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            &mut val as *mut _ as *mut c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        ) == 0
    };
    if ok { Some(val) } else { None }
}

fn sysctl_i32(name: &str) -> Option<i32> {
    let cname = CString::new(name).ok()?;
    let mut val: i32 = 0;
    let mut len = size_of::<i32>();
    let ok = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            &mut val as *mut _ as *mut c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        ) == 0
    };
    if ok { Some(val) } else { None }
}

fn sysctl_boottime() -> Option<i64> {
    let cname = CString::new("kern.boottime").ok()?;
    let mut tv: libc::timeval = unsafe { zeroed() };
    let mut len = size_of::<libc::timeval>();
    let ok = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            &mut tv as *mut _ as *mut c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        ) == 0
    };
    if ok { Some(tv.tv_sec) } else { None }
}

fn sysctl_swapusage() -> Option<XswUsage> {
    let cname = CString::new("vm.swapusage").ok()?;
    let mut val: XswUsage = Default::default();
    let mut len = size_of::<XswUsage>();
    let ok = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            &mut val as *mut _ as *mut c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        ) == 0
    };
    if ok { Some(val) } else { None }
}

fn read_macos_ifmib_counters() -> HashMap<String, (u64, u64)> {
    let mut map = HashMap::new();
    const NETLINK_GENERIC: i32 = 0;
    const IFMIB_SYSTEM: i32 = 1;
    const IFMIB_IFDATA: i32 = 2;
    const IFMIB_IFCOUNT: i32 = 1;
    const IFDATA_GENERAL: i32 = 1;

    let mut count_mib = [
        libc::CTL_NET,
        libc::PF_LINK,
        NETLINK_GENERIC,
        IFMIB_SYSTEM,
        IFMIB_IFCOUNT,
    ];
    let mut if_count: i32 = 0;
    let mut len = size_of::<i32>();
    let ok = unsafe {
        libc::sysctl(
            count_mib.as_mut_ptr(),
            count_mib.len() as u32,
            &mut if_count as *mut _ as *mut c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        ) == 0
    };
    if !ok || if_count <= 0 {
        return map;
    }

    for row in 1..=if_count {
        let mut mib = [
            libc::CTL_NET,
            libc::PF_LINK,
            NETLINK_GENERIC,
            IFMIB_IFDATA,
            row,
            IFDATA_GENERAL,
        ];
        let mut data: IfMibData = unsafe { zeroed() };
        let mut dlen = size_of::<IfMibData>();
        let ok = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as u32,
                &mut data as *mut _ as *mut c_void,
                &mut dlen,
                std::ptr::null_mut(),
                0,
            ) == 0
        };
        if ok {
            let name = cstr_to_string(&data.ifmd_name);
            if !name.is_empty() {
                let ibytes = { data.ifmd_data.ifi_ibytes };
                let obytes = { data.ifmd_data.ifi_obytes };
                map.insert(name, (ibytes, obytes));
            }
        }
    }
    map
}

fn read_iokit_disk_bytes() -> HashMap<String, (u64, u64)> {
    let mut map = HashMap::new();
    unsafe {
        let class_name = CString::new("IOBlockStorageDriver").unwrap();
        let matching = IOServiceMatching(class_name.as_ptr());
        if matching.is_null() {
            return map;
        }
        let mut iter: u32 = 0;
        if IOServiceGetMatchingServices(kIOMainPortDefault, matching, &mut iter) != 0 {
            return map;
        }

        let stats_key = cf_string("Statistics");
        let read_key = cf_string("Bytes (Read)");
        let write_key = cf_string("Bytes (Write)");
        let bsd_key = cf_string("BSD Name");
        let io_plane = CString::new("IOService").unwrap();

        let mut idx = 0_usize;
        loop {
            let entry = IOIteratorNext(iter);
            if entry == 0 {
                break;
            }
            let mut props: *mut c_void = std::ptr::null_mut();
            if IORegistryEntryCreateCFProperties(entry, &mut props, std::ptr::null(), 0) == 0
                && !props.is_null()
            {
                let stats_dict = CFDictionaryGetValue(props, stats_key);
                if !stats_dict.is_null() && CFGetTypeID(stats_dict) == CFDictionaryGetTypeID() {
                    let read_bytes = cf_dict_i64(stats_dict, read_key).unwrap_or(0).max(0) as u64;
                    let write_bytes = cf_dict_i64(stats_dict, write_key).unwrap_or(0).max(0) as u64;

                    let bsd_name = find_child_bsd_name(entry, io_plane.as_ptr(), bsd_key)
                        .unwrap_or_else(|| format!("disk{idx}"));
                    map.insert(bsd_name, (read_bytes, write_bytes));
                }
                CFRelease(props);
            }
            IOObjectRelease(entry);
            idx += 1;
        }

        CFRelease(stats_key);
        CFRelease(read_key);
        CFRelease(write_key);
        CFRelease(bsd_key);
        IOObjectRelease(iter);
    }
    map
}

unsafe fn find_child_bsd_name(
    parent: u32,
    plane: *const libc::c_char,
    bsd_key: *const c_void,
) -> Option<String> {
    unsafe {
        let mut child_iter: u32 = 0;
        if IORegistryEntryGetChildIterator(parent, plane, &mut child_iter) != 0 {
            return None;
        }
        let mut found = None;
        loop {
            let child = IOIteratorNext(child_iter);
            if child == 0 {
                break;
            }
            let mut props: *mut c_void = std::ptr::null_mut();
            if IORegistryEntryCreateCFProperties(child, &mut props, std::ptr::null(), 0) == 0
                && !props.is_null()
            {
                let val = CFDictionaryGetValue(props, bsd_key);
                if !val.is_null() && CFGetTypeID(val) == CFStringGetTypeID() {
                    let mut buf = [0 as libc::c_char; 64];
                    if CFStringGetCString(
                        val,
                        buf.as_mut_ptr(),
                        buf.len() as isize,
                        K_CF_STRING_ENCODING_UTF8,
                    ) {
                        found = Some(cstr_to_string(&buf));
                    }
                }
                CFRelease(props);
            }
            IOObjectRelease(child);
            if found.is_some() {
                break;
            }
        }
        IOObjectRelease(child_iter);
        found
    }
}

unsafe fn cf_string(s: &str) -> *const c_void {
    let cs = CString::new(s).unwrap();
    unsafe { CFStringCreateWithCString(std::ptr::null(), cs.as_ptr(), K_CF_STRING_ENCODING_UTF8) }
}

unsafe fn cf_dict_i64(dict: *const c_void, key: *const c_void) -> Option<i64> {
    unsafe {
        let num = CFDictionaryGetValue(dict, key);
        if num.is_null() || CFGetTypeID(num) != CFNumberGetTypeID() {
            return None;
        }
        let mut val: i64 = 0;
        if CFNumberGetValue(num, K_CF_NUMBER_SINT64_TYPE, &mut val as *mut _ as *mut c_void) {
            Some(val)
        } else {
            None
        }
    }
}

/// Runs a single-sample `/usr/bin/nettop -L 1` snapshot with an open-pipe `stdin`.
///
/// Holding the write end of `stdin` open until `nettop` exits avoids a macOS `/usr/bin/nettop`
/// bug where `/dev/null` or EOF on fd 0 triggers an infinite `DISPATCH_SOURCE_TYPE_READ`
/// `kevent_qos` spin (100-157% CPU). Using one-shot `-L 1` instead of long-lived `-L 0` also
/// prevents stdio pipe block-buffering delays and eliminates orphaned spinning children if
/// `fleetd` crashes or receives `SIGKILL`.
fn run_nettop_once(timeout: Duration) -> Option<String> {
    let mut cmd = Command::new("/usr/bin/nettop");
    cmd.args([
        "-P",
        "-x",
        "-n",
        "-c",
        "-L",
        "1",
        "-J",
        "bytes_in,bytes_out",
    ]);
    run_command_with_open_stdin(cmd, timeout)
}

fn run_command_with_open_stdin(mut cmd: Command, timeout: Duration) -> Option<String> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let _stdin_guard = child.stdin.take();
    let kill_and_reap = |child: &mut std::process::Child| -> Option<String> {
        let _ = child.kill();
        let _ = child.wait();
        None
    };

    let Some(mut stdout) = child.stdout.take() else {
        return kill_and_reap(&mut child);
    };

    let fd = stdout.as_raw_fd();
    let nonblock_ok = unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0
    };
    if !nonblock_ok {
        drop(stdout);
        return kill_and_reap(&mut child);
    }

    let deadline = Instant::now() + timeout;
    let mut out = Vec::with_capacity(4096);
    let mut buf = [0_u8; 4096];
    let mut eof = false;

    'poll: while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        let timeout_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            drop(stdout);
            return kill_and_reap(&mut child);
        }
        if rc == 0 {
            break;
        }
        if (pfd.revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) => {
                        eof = true;
                        break 'poll;
                    }
                    Ok(n) => {
                        out.extend_from_slice(&buf[..n]);
                        if out.len() > 1_048_576 {
                            drop(stdout);
                            return kill_and_reap(&mut child);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        drop(stdout);
                        return kill_and_reap(&mut child);
                    }
                }
            }
        }
        if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
            drop(stdout);
            return kill_and_reap(&mut child);
        }
    }

    drop(stdout);
    if !eof {
        return kill_and_reap(&mut child);
    }

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                drop(_stdin_guard);
                return status
                    .success()
                    .then(|| String::from_utf8_lossy(&out).into_owned());
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    return kill_and_reap(&mut child);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return kill_and_reap(&mut child),
        }
    }
}

fn parse_nettop_csv(raw: &str) -> HashMap<u32, (String, u64, u64)> {
    let mut parsed: HashMap<u32, (String, u64, u64)> = HashMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        let trimmed = trimmed.strip_suffix(',').unwrap_or(trimmed);
        if trimmed.is_empty() {
            continue;
        }
        let mut rev = trimmed.rsplitn(3, ',');
        let Some(out_str) = rev.next() else {
            continue;
        };
        let Some(in_str) = rev.next() else {
            continue;
        };
        let Some(proc_col) = rev.next() else {
            continue;
        };
        if proc_col.is_empty() {
            continue;
        }
        let (Ok(bytes_in), Ok(bytes_out)) = (in_str.parse::<u64>(), out_str.parse::<u64>()) else {
            continue;
        };
        let Some((name, pid_str)) = proc_col.rsplit_once('.') else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        parsed
            .entry(pid)
            .and_modify(|e| {
                e.1 = e.1.saturating_add(bytes_in);
                e.2 = e.2.saturating_add(bytes_out);
            })
            .or_insert_with(|| (name.to_string(), bytes_in, bytes_out));
    }
    parsed
}

/// Computes approximate per-process B/s deltas between two active-socket `nettop -L 1` snapshots.
/// Because `-L 1` reports cumulative totals for currently open sockets only, short-lived flows
/// that close between polls are under-counted (matching Linux `SOCK_DIAG` polling).
fn compute_nettop_rates(
    prev: &HashMap<u32, (u64, u64)>,
    current: &HashMap<u32, (String, u64, u64)>,
    dt_secs: f64,
) -> Vec<ProcessNetIo> {
    if dt_secs <= 0.05 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (&pid, (name, bytes_in, bytes_out)) in current {
        let Some(&(prev_in, prev_out)) = prev.get(&pid) else {
            continue;
        };
        let download_bps = (bytes_in.saturating_sub(prev_in) as f64 / dt_secs) as u64;
        let upload_bps = (bytes_out.saturating_sub(prev_out) as f64 / dt_secs) as u64;
        let total_bps = download_bps.saturating_add(upload_bps);
        if total_bps == 0 {
            continue;
        }
        out.push(ProcessNetIo {
            pid,
            name: name.clone(),
            user: String::new(),
            upload_bps,
            download_bps,
            total_bps,
        });
    }
    out.sort_by(|a, b| b.total_bps.cmp(&a.total_bps).then_with(|| a.pid.cmp(&b.pid)));
    out.truncate(12);
    out
}

fn should_keep_macos_iface(name: &str) -> bool {
    name.starts_with("en") || name.starts_with("utun") || name.starts_with("bridge")
}

fn is_tailscale_ipv4(ip: &str) -> bool {
    if let Ok(addr) = ip.parse::<Ipv4Addr>() {
        let octets = addr.octets();
        octets[0] == 100 && (64..=127).contains(&octets[1])
    } else {
        false
    }
}

fn extract_bsd_disk_prefix(dev: &str) -> Option<String> {
    let trimmed = dev.strip_prefix("/dev/")?;
    if !trimmed.starts_with("disk") {
        return None;
    }
    let digits: String = trimmed["disk".len()..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        None
    } else {
        Some(format!("disk{digits}"))
    }
}

fn get_hostname() -> String {
    let mut buf = [0 as libc::c_char; 256];
    unsafe {
        if libc::gethostname(buf.as_mut_ptr(), buf.len()) == 0 {
            let s = cstr_to_string(&buf);
            if !s.is_empty() {
                return s.trim_end_matches(".local").to_string();
            }
        }
    }
    "Mac".to_string()
}

fn get_macos_version() -> String {
    let ver = sysctl_string("kern.osproductversion").unwrap_or_else(|| "macOS".to_string());
    format!("macOS {ver}")
}

fn clamp_pct(v: f64) -> f64 {
    if v.is_nan() || v.is_infinite() {
        0.0
    } else {
        v.clamp(0.0, 100.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const MACH_PORT_RIGHT_SEND: u32 = 0;

    // Serialize tests that inspect process-wide child PIDs or Mach host-port refcounts.
    static PROCESS_TEST_LOCK: Mutex<()> = Mutex::new(());

    unsafe extern "C" {
        fn mach_port_get_refs(
            task: u32,
            name: u32,
            right: u32,
            refs: *mut u32,
        ) -> i32;
    }

    fn host_port_send_refs() -> u32 {
        unsafe {
            let task = mach_task_self();
            let host = mach_host_self();
            let mut refs: u32 = 0;
            let kr = mach_port_get_refs(task, host, MACH_PORT_RIGHT_SEND, &mut refs);
            mach_port_deallocate(task, host);
            assert_eq!(kr, 0, "mach_port_get_refs failed: {kr}");
            // Exclude the temporary reference we just acquired and released.
            refs.saturating_sub(1)
        }
    }

    fn child_pids_named(ppid: u32, target_name: &str) -> Vec<i32> {
        let mut found = Vec::new();
        let mut pids = Vec::new();
        list_all_pids_into(&mut pids);
        for pid in pids {
            if pid <= 0 {
                continue;
            }
            let mut bsd: ProcBsdInfo = unsafe { zeroed() };
            let got = unsafe {
                proc_pidinfo(
                    pid,
                    PROC_PIDTBSDINFO,
                    0,
                    &mut bsd as *mut _ as *mut c_void,
                    size_of::<ProcBsdInfo>() as i32,
                )
            };
            if got > 0
                && bsd.pbi_ppid == ppid
                && extract_proc_name_buf(&bsd)
                    .map(|raw| cstr_to_string(&raw) == target_name)
                    .unwrap_or(false)
            {
                found.push(pid);
            }
        }
        found
    }

    #[test]
    fn collector_does_not_leak_nettop_child_or_host_port_refs() {
        let _guard = PROCESS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let my_pid = std::process::id();

        // Warm up one-time macOS/IOKit lazy host-port initialization before taking the baseline.
        {
            let mut warmup = MacosCollector::new();
            let _ = warmup.collect(ProcessScan::UsageAndTraffic);
        }
        let refs_before = host_port_send_refs();

        {
            let mut collector = MacosCollector::new();
            for _ in 0..5 {
                let _ = collector.collect(ProcessScan::UsageAndTraffic);
            }
        }

        let leaked_children = child_pids_named(my_pid, "nettop");
        for &pid in &leaked_children {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
        let refs_after = host_port_send_refs();

        assert!(
            leaked_children.is_empty(),
            "MacosCollector leaked live nettop child process(es): {leaked_children:?}"
        );
        assert_eq!(
            refs_after, refs_before,
            "MacosCollector leaked mach_host_self() send-right refs: before={refs_before}, after={refs_after}"
        );
    }

    #[test]
    fn run_nettop_once_returns_csv_quickly_without_spinning() {
        let _guard = PROCESS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let start = Instant::now();
        let raw = run_nettop_once(NETTOP_TIMEOUT)
            .expect("one-shot nettop should succeed on macOS");
        assert!(
            start.elapsed() < NETTOP_TIMEOUT,
            "one-shot nettop exceeded timeout budget: {:?}",
            start.elapsed()
        );
        assert!(
            raw.lines().any(|l| l.trim().starts_with(",bytes_in")),
            "expected CSV header from nettop, got: {raw:?}"
        );
        assert!(
            child_pids_named(std::process::id(), "nettop").is_empty(),
            "one-shot nettop must be fully reaped before returning"
        );
    }

    #[test]
    fn run_command_with_open_stdin_kills_child_stalled_after_partial_output() {
        let _guard = PROCESS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let timeout = Duration::from_millis(150);
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "printf ',bytes_in,bytes_out,\\n'; exec /bin/sleep 30"]);

        let start = Instant::now();
        let res = run_command_with_open_stdin(cmd, timeout);
        let elapsed = start.elapsed();

        assert!(res.is_none(), "stalled child should time out and return None");
        assert!(
            elapsed < Duration::from_secs(1),
            "timeout guard took too long to kill stalled child: {elapsed:?}"
        );
        assert!(
            child_pids_named(std::process::id(), "sleep").is_empty(),
            "stalled child must be killed and reaped on timeout"
        );
    }

    #[test]
    fn parse_and_diff_nettop_csv_handles_dots_commas_and_counter_drops() {
        let raw_t0 = "\
,bytes_in,bytes_out,
io.tailscale.ip.30159,1000,500,
Helper, Main.42,8000,2000,
apsd.605,500,500,
badline_no_pid,10,20,
";
        let raw_t1 = "\
,bytes_in,bytes_out,
io.tailscale.ip.30159,5000,1300,
Helper, Main.42,1000,2400,
apsd.605,500,500,
brandnew.999,999999,999999,
";
        let s0 = parse_nettop_csv(raw_t0);
        assert_eq!(s0.len(), 3);
        assert_eq!(s0.get(&30159), Some(&("io.tailscale.ip".to_string(), 1000, 500)));
        assert_eq!(s0.get(&42), Some(&("Helper, Main".to_string(), 8000, 2000)));

        let prev: HashMap<u32, (u64, u64)> = s0
            .into_iter()
            .map(|(pid, (_, rx, tx))| (pid, (rx, tx)))
            .collect();
        let s1 = parse_nettop_csv(raw_t1);

        let rates = compute_nettop_rates(&prev, &s1, 4.0);
        // brandnew.999 has no baseline -> skipped; apsd.605 had 0 delta -> skipped.
        assert_eq!(rates.len(), 2);

        // io.tailscale.ip: +4000 in / 4s = 1000 B/s, +800 out / 4s = 200 B/s
        assert_eq!(rates[0].pid, 30159);
        assert_eq!(rates[0].name, "io.tailscale.ip");
        assert_eq!(rates[0].download_bps, 1000);
        assert_eq!(rates[0].upload_bps, 200);
        assert_eq!(rates[0].total_bps, 1200);

        // Helper, Main: rx dropped from 8000 -> 1000 (socket closed) -> clamped to 0; tx +400 / 4s = 100 B/s
        assert_eq!(rates[1].pid, 42);
        assert_eq!(rates[1].name, "Helper, Main");
        assert_eq!(rates[1].download_bps, 0);
        assert_eq!(rates[1].upload_bps, 100);
        assert_eq!(rates[1].total_bps, 100);
    }

    #[test]
    fn collect_without_net_procs_skips_nettop_and_clears_cached_state() {
        let _guard = PROCESS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut col = MacosCollector::new();
        let idle = col.collect(ProcessScan::Usage);
        assert!(idle.snapshot.network.top_processes.is_empty());
        assert!(
            col.last_nettop_attempt.is_none(),
            "a scan without traffic should not invoke nettop"
        );

        let _ = col.collect(ProcessScan::UsageAndTraffic);
        assert!(
            col.last_nettop_attempt.is_some(),
            "a scan with traffic should invoke nettop"
        );

        let idle_again = col.collect(ProcessScan::Usage);
        assert!(idle_again.snapshot.network.top_processes.is_empty());
        assert!(col.last_nettop_attempt.is_none());
        assert!(col.prev_nettop.is_empty());
    }

    #[test]
    fn first_network_rates_arrive_on_the_second_tick() {
        let _guard = PROCESS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut col = MacosCollector::new();
        let _ = col.collect(ProcessScan::UsageAndTraffic);
        assert!(col.cached_nettop_top.is_none(), "one sample is only a baseline");

        let _ = col.collect(ProcessScan::UsageAndTraffic);
        assert!(col.cached_nettop_top.is_some());

        // From then on nettop keeps its slower cadence.
        let last_attempt = col.last_nettop_attempt;
        let _ = col.collect(ProcessScan::UsageAndTraffic);
        assert_eq!(col.last_nettop_attempt, last_attempt);
    }

    #[test]
    fn list_all_pids_into_returns_full_process_list_including_self() {
        let estimated = unsafe { proc_listallpids(std::ptr::null_mut(), 0) };
        assert!(estimated > 0);
        let mut pids = Vec::new();
        list_all_pids_into(&mut pids);
        let self_pid = std::process::id() as i32;
        assert!(
            pids.contains(&self_pid),
            "expected current PID {self_pid} in returned PID list (len={})",
            pids.len()
        );
        assert!(
            pids.contains(&1),
            "expected launchd PID 1 in returned PID list (len={})",
            pids.len()
        );
        // Catch regressions that accidentally divide proc_listallpids's PID count by sizeof(i32).
        assert!(
            pids.len() * 2 >= estimated as usize,
            "expected ~{estimated} PIDs, got only {}",
            pids.len()
        );
    }
}
