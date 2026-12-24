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
    pub started: u64,
    pub cpu_ns: u64,
    pub disk: Option<(u64, u64)>,
}

impl ProcessTotals {
    /// Count lifetime counters only for a process known to have started after the
    /// previous scan. Missing counters for an older process establish a baseline.
    pub fn rates_since(
        &self,
        prev: Option<&Self>,
        last_scan: Option<u64>,
        dt_secs: f64,
    ) -> (f64, u64, u64) {
        let baseline = Self {
            started: self.started,
            cpu_ns: 0,
            disk: Some((0, 0)),
        };
        let prev = match prev {
            Some(p) if p.started == self.started => p,
            _ if last_scan.is_some_and(|at| self.started > at) => &baseline,
            _ => return (0., 0, 0),
        };
        let per_sec = |now: u64, prev: u64| now.saturating_sub(prev) as f64 / dt_secs;
        let (r, w) = match (self.disk, prev.disk) {
            (Some((r, w)), Some((pr, pw))) => (per_sec(r, pr) as u64, per_sec(w, pw) as u64),
            _ => (0, 0),
        };
        (per_sec(self.cpu_ns, prev.cpu_ns) / 10_000_000., r, w)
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
            started: 100,
            disk: Some((disk_read, disk_write)),
        };
        let now = used(15, 9_000, 4_000);
        assert_eq!(
            now.rates_since(Some(&used(10, 5_000, 4_000)), Some(110), 10.0),
            (50.0, 400, 0)
        );
        // New process, transient access failure, reused PID, and missing I/O.
        assert_eq!(now.rates_since(None, Some(110), 10.0), (0., 0, 0));
        let other = ProcessTotals {
            started: 70,
            ..used(2, 0, 0)
        };
        assert_eq!(now.rates_since(Some(&other), Some(110), 10.0), (0., 0, 0));
        let hidden = ProcessTotals {
            disk: None,
            ..used(10, 0, 0)
        };
        assert_eq!(now.rates_since(Some(&hidden), Some(110), 10.0), (50., 0, 0));
        assert_eq!(now.rates_since(None, Some(90), 10.0), (150.0, 900, 400));
        // Lower totals mean that another process now has this pid.
        assert_eq!(
            now.rates_since(Some(&used(20, 9_500, 4_500)), Some(110), 10.0),
            (0.0, 0, 0)
        );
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
