use crate::model::{HostSnapshot, ProcessCpu, ProcessDiskIo, ProcessMemory};

#[cfg(target_os = "linux")]
pub mod linux;

#[cfg(target_os = "macos")]
pub mod macos;

#[derive(Debug, Clone)]
pub struct OomEvent {
    pub process_name: Option<String>,
    pub pid: Option<u32>,
    pub detail: String,
}

pub struct CollectionResult {
    pub snapshot: HostSnapshot,
    pub oom_events: Vec<OomEvent>,
}

/// Which processes a sample looks at. Everything else is measured on every sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessScan {
    /// None: the snapshot repeats the lists of the last scan.
    Skip,
    /// CPU, memory and disk use of each process.
    Usage,
    /// Network traffic of each process as well, which costs the most.
    UsageAndTraffic,
}

/// What a process has used since it started, as of one scan.
#[derive(Default, Clone, Copy)]
pub struct ProcessTotals {
    pub cpu_ns: u64,
    pub disk_read: u64,
    pub disk_write: u64,
}

impl ProcessTotals {
    /// CPU percent and disk bytes read and written per second since the last scan. A process that
    /// scan did not see has started since, so everything it used counts.
    pub fn rates_since(&self, prev: Option<&ProcessTotals>, dt_secs: f64) -> (f64, u64, u64) {
        let prev = prev.copied().unwrap_or_default();
        let per_sec = |now: u64, prev: u64| now.saturating_sub(prev) as f64 / dt_secs;
        (
            per_sec(self.cpu_ns, prev.cpu_ns) / 10_000_000.0,
            per_sec(self.disk_read, prev.disk_read) as u64,
            per_sec(self.disk_write, prev.disk_write) as u64,
        )
    }
}

/// The top processes by CPU, memory and disk traffic.
pub type TopProcesses = (Vec<ProcessCpu>, Vec<ProcessMemory>, Vec<ProcessDiskIo>);

pub trait PlatformCollector: Send {
    fn boot_id(&self) -> String;
    fn collect(&mut self, scan: ProcessScan) -> CollectionResult;
    /// Scans the processes on their own, for a sample that skipped them but turns out to need them.
    fn top_processes_now(&mut self) -> TopProcesses;
}

pub fn create_collector() -> Box<dyn PlatformCollector> {
    #[cfg(target_os = "macos")]
    {
        Box::new(macos::MacosCollector::new())
    }
    #[cfg(target_os = "linux")]
    {
        Box::new(linux::LinuxCollector::new())
    }
}

pub fn lookup_username_for_uid(uid: u32) -> Option<String> {
    unsafe {
        let pw = libc::getpwuid(uid);
        if pw.is_null() || (*pw).pw_name.is_null() {
            return None;
        }
        Some(
            std::ffi::CStr::from_ptr((*pw).pw_name)
                .to_string_lossy()
                .into_owned(),
        )
    }
}

pub fn resolve_uid(cache: &mut std::collections::HashMap<u32, String>, uid: u32) -> String {
    if let Some(name) = cache.get(&uid) {
        return name.clone();
    }
    match lookup_username_for_uid(uid) {
        Some(name) => {
            cache.insert(uid, name.clone());
            name
        }
        None => uid.to_string(),
    }
}

pub fn top_k_by<T, F>(items: &mut Vec<T>, k: usize, mut cmp: F)
where
    F: FnMut(&T, &T) -> std::cmp::Ordering,
{
    if items.len() > k {
        items.select_nth_unstable_by(k, &mut cmp);
        items.truncate(k);
    }
    items.sort_by(cmp);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// Held by tests that create a collector or look for children of this process. Some of them count
    /// what a collector leaves behind, so another one must not come and go meanwhile.
    pub static PROCESS_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn top_k_by_selects_and_sorts_highest_k_items() {
        let mut vals = vec![3, 19, 1, 42, 7, 15, 2, 99, 5];
        top_k_by(&mut vals, 4, |a, b| b.cmp(a));
        assert_eq!(vals, vec![99, 42, 19, 15]);
    }

    #[test]
    fn rates_of_a_process_count_everything_since_the_last_scan() {
        let used = |cpu_secs: u64, disk_read, disk_write| ProcessTotals {
            cpu_ns: cpu_secs * 1_000_000_000,
            disk_read,
            disk_write,
        };
        let now = used(15, 9_000, 4_000);
        assert_eq!(now.rates_since(Some(&used(10, 5_000, 4_000)), 10.0), (50.0, 400, 0));
        // Not seen by the last scan, so it started after it.
        assert_eq!(now.rates_since(None, 10.0), (150.0, 900, 400));
        // Lower totals mean that another process now has this pid.
        assert_eq!(now.rates_since(Some(&used(20, 9_500, 4_500)), 10.0), (0.0, 0, 0));
    }

    /// Keeps every core busy, so that this process is sure to be among the top CPU users.
    fn burn(duration: Duration) {
        let until = Instant::now() + duration;
        std::thread::scope(|s| {
            for _ in 0..std::thread::available_parallelism().map_or(1, |n| n.get()) {
                s.spawn(|| while Instant::now() < until {});
            }
        });
    }

    #[test]
    fn skipped_scans_repeat_the_last_lists_and_do_not_inflate_the_next_rates() {
        let _guard = PROCESS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let pids = |s: &HostSnapshot| {
            let cpu = s.cpu.top_processes.iter().map(|p| p.pid);
            let memory = s.memory.top_processes.iter().map(|p| p.pid);
            (cpu.collect::<Vec<_>>(), memory.collect::<Vec<_>>())
        };
        let mut col = create_collector();
        let first = col.collect(ProcessScan::Usage).snapshot;
        assert!(first.processes_scanned);
        assert!(first.cpu.top_processes.is_empty(), "no rates from a single scan");
        assert!(!first.memory.top_processes.is_empty());

        burn(Duration::from_millis(400));
        let skipped = col.collect(ProcessScan::Skip).snapshot;
        assert_eq!(pids(&skipped), pids(&first));
        assert!(!skipped.processes_scanned);

        // CPU used since the last scan has to be spread over the time since that scan. Spread over
        // the time since the skipped sample, it would come out several times too high.
        burn(Duration::from_millis(100));
        let scanned = col.collect(ProcessScan::Usage).snapshot;
        let own = scanned
            .cpu
            .top_processes
            .iter()
            .find(|p| p.pid == std::process::id())
            .expect("a process that keeps every core busy is a top process");
        let all_cores_pct = scanned.cpu.cores.len() as f64 * 100.0;
        assert!(
            own.cpu_pct <= all_cores_pct * 1.1,
            "{:.0}% is more than all cores together ({all_cores_pct:.0}%)",
            own.cpu_pct
        );
        assert!(own.name.starts_with("fleetd"), "wrong name: {}", own.name);
        assert_eq!(own.user, resolve_uid(&mut Default::default(), unsafe { libc::geteuid() }));
    }
}
