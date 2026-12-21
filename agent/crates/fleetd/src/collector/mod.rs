use crate::model::HostSnapshot;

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

pub trait PlatformCollector: Send {
    fn boot_id(&self) -> String;
    fn collect(&mut self, collect_net_procs: bool) -> CollectionResult;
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

    #[test]
    fn top_k_by_selects_and_sorts_highest_k_items() {
        let mut vals = vec![3, 19, 1, 42, 7, 15, 2, 99, 5];
        top_k_by(&mut vals, 4, |a, b| b.cmp(a));
        assert_eq!(vals, vec![99, 42, 19, 15]);
    }
}
