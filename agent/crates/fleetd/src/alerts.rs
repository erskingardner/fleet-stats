use crate::collector::OomEvent;
use crate::model::{
    ActiveAlert, AlertConfig, AlertSeverity, EventKind, FleetEvent, HostSnapshot, PressureLevel,
    WebhookKind, WebhookTarget,
};
use crate::storage::Storage;
use std::collections::HashMap;
use std::sync::OnceLock;
use tracing::{info, warn};

#[derive(Default)]
struct RuleTracker {
    breach_since_ms: Option<i64>,
    active_severity: Option<AlertSeverity>,
    last_notification: Option<(i64, AlertSeverity)>,
    triggered_at_ms: i64,
    announced: bool,
}

pub(crate) struct PendingEvent {
    pub event: FleetEvent,
    webhook: bool,
    rule: Option<String>,
}

pub struct AlertEngine {
    config: AlertConfig,
    trackers: HashMap<String, RuleTracker>,
    pending: Vec<PendingEvent>,
    http: OnceLock<reqwest::Client>,
}

impl AlertEngine {
    pub fn new(config: AlertConfig) -> Self {
        Self {
            config,
            trackers: HashMap::new(),
            pending: Vec::new(),
            http: OnceLock::new(),
        }
    }

    fn http_client(&self) -> &reqwest::Client {
        self.http.get_or_init(|| {
            reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(8))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_default()
        })
    }

    pub fn config(&self) -> &AlertConfig {
        &self.config
    }

    pub fn update_config(&mut self, config: AlertConfig) {
        self.config = config;
    }

    /// True while CPU or memory is over its alert threshold, including before the alert fires.
    pub fn is_cpu_or_memory_high(&self) -> bool {
        ["cpu", "memory"].iter().any(|id| {
            self.trackers
                .get(*id)
                .is_some_and(|t| t.breach_since_ms.is_some())
        })
    }

    /// True when CPU or memory is over an alert threshold in this sample, which need not have been
    /// evaluated yet.
    pub fn exceeds_cpu_or_memory_threshold(&self, snap: &HostSnapshot) -> bool {
        let c = &self.config;
        snap.cpu.total_pct >= c.cpu_warn_pct.min(c.cpu_crit_pct)
            || self.effective_mem_pct(snap) >= c.mem_warn_pct.min(c.mem_crit_pct)
    }

    /// Memory use, raised to the matching threshold when the system itself reports pressure.
    fn effective_mem_pct(&self, snap: &HostSnapshot) -> f64 {
        match snap.memory.pressure_level {
            PressureLevel::Critical => snap.memory.used_pct.max(self.config.mem_crit_pct),
            PressureLevel::Warn => snap.memory.used_pct.max(self.config.mem_warn_pct),
            PressureLevel::Normal => snap.memory.used_pct,
        }
    }

    /// Evaluate sustained thresholds on a new snapshot plus any immediate OOM events.
    /// Returns `(active_alerts, newly_emitted_events)`.
    pub fn evaluate(
        &mut self,
        snap: &HostSnapshot,
        oom_events: &[OomEvent],
        storage: &Storage,
    ) -> Vec<ActiveAlert> {
        let now_ms = snap.timestamp;
        let mut active = Vec::new();

        // 1. CPU sustained rule
        let top_cpu_proc = snap
            .cpu
            .top_processes
            .first()
            .map(|p| format!("{} ({:.0}%)", p.name, p.cpu_pct));
        self.check_threshold(
            "cpu",
            "cpu",
            "High CPU Load",
            snap.cpu.total_pct,
            self.config.cpu_warn_pct,
            self.config.cpu_crit_pct,
            self.config.cpu_duration_secs,
            now_ms,
            top_cpu_proc,
            storage,
            &mut active,
        );

        // 2. Memory & Memory Pressure sustained rule
        let top_mem_proc = snap
            .memory
            .top_processes
            .first()
            .map(|p| format!("{} ({})", p.name, format_bytes(p.memory_bytes)));
        self.check_threshold(
            "memory",
            "memory",
            "High Memory Pressure",
            self.effective_mem_pct(snap),
            self.config.mem_warn_pct,
            self.config.mem_crit_pct,
            self.config.mem_duration_secs,
            now_ms,
            top_mem_proc,
            storage,
            &mut active,
        );

        // 3. Per-volume disk space rules (immediate once crossed, with cooldown)
        for vol in &snap.disks.volumes {
            let key = format!("disk:{}", vol.mount_point);
            let title = format!("Low Disk Space ({})", vol.name);
            self.check_threshold(
                &key,
                "disk",
                &title,
                vol.used_pct,
                self.config.disk_warn_pct,
                self.config.disk_crit_pct,
                0,
                now_ms,
                Some(format!("{} free", format_bytes(vol.free_bytes))),
                storage,
                &mut active,
            );
        }

        // 5. Immediate Linux OOM Killer events
        if self.config.oom_alerts_enabled {
            for oom in oom_events {
                let title = match &oom.process_name {
                    Some(name) => format!("OOM Killer Terminated {name}"),
                    None => "Linux OOM Killer Triggered".to_string(),
                };
                self.enqueue(
                    storage,
                    PendingEvent {
                        event: FleetEvent {
                            id: 0,
                            timestamp: now_ms,
                            kind: EventKind::OomKill,
                            severity: AlertSeverity::Critical,
                            metric: Some("oom".into()),
                            title,
                            detail: oom.detail.clone(),
                            process_name: oom.process_name.clone(),
                            process_pid: oom.pid,
                            value: Some(snap.memory.used_pct),
                        },
                        rule: None,
                        webhook: true,
                    },
                );
            }
        }
        active
    }

    fn enqueue(&mut self, storage: &Storage, event: PendingEvent) {
        if self.pending.len() >= 512 {
            storage.note_drop();
            warn!("incident queue full, dropped event");
            return;
        }
        self.pending.push(event);
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// The caller publishes only committed IDs. Failed transitions stay ordered even
    /// if the condition resolves before the next successful transaction.
    pub fn flush_events(
        &mut self,
        storage: &Storage,
        hostname: &str,
    ) -> Result<Vec<FleetEvent>, String> {
        storage.save_with_events(&mut self.pending)?;
        // Keep trigger and resolution in order after recovery. Even a full
        // backlog needs only one delivery task per enabled target.
        self.dispatch_webhooks(hostname, &self.pending);
        let mut emitted = Vec::with_capacity(self.pending.len());
        for pending in std::mem::take(&mut self.pending) {
            let ev = pending.event;
            if let Some(key) = pending.rule
                && let Some(tracker) = self.trackers.get_mut(&key)
            {
                tracker.last_notification = Some((ev.timestamp, ev.severity));
            }
            emitted.push(ev);
        }
        Ok(emitted)
    }

    #[allow(clippy::too_many_arguments)]
    fn check_threshold(
        &mut self,
        id: &str,
        metric: &str,
        title: &str,
        value: f64,
        warn_thresh: f64,
        crit_thresh: f64,
        duration_secs: u64,
        now_ms: i64,
        top_process: Option<String>,
        storage: &Storage,
        active: &mut Vec<ActiveAlert>,
    ) {
        let desired_severity = if value >= crit_thresh {
            Some((AlertSeverity::Critical, crit_thresh))
        } else if value >= warn_thresh {
            Some((AlertSeverity::Warning, warn_thresh))
        } else {
            None
        };

        let cooldown_ms = self
            .config
            .cooldown_secs
            .saturating_mul(1000)
            .min(i64::MAX as u64) as i64;
        let duration_ms = duration_secs.saturating_mul(1000).min(i64::MAX as u64) as i64;
        let mut transition = None;

        {
            let tracker = self.trackers.entry(id.to_string()).or_default();

            match desired_severity {
                Some((sev, thresh)) => {
                    let since = *tracker.breach_since_ms.get_or_insert(now_ms);
                    if now_ms - since >= duration_ms {
                        let escalated = tracker.active_severity.is_some_and(|prev| sev > prev);
                        let first = tracker.active_severity.is_none();
                        // Resolution ends the episode, not its cooldown. A more
                        // severe incident must still be announced, even while
                        // an earlier warning is waiting for storage to recover.
                        let due = !tracker.announced
                            && match self
                                .pending
                                .iter()
                                .rev()
                                .find(|e| e.rule.as_deref() == Some(id))
                            {
                                Some(pending) => sev > pending.event.severity,
                                None => tracker.last_notification.is_none_or(|(last, previous)| {
                                    sev > previous || now_ms.saturating_sub(last) >= cooldown_ms
                                }),
                            };
                        if first {
                            tracker.triggered_at_ms = now_ms;
                        }
                        tracker.active_severity = Some(sev);
                        if escalated || due {
                            tracker.announced = true;
                            let detail = format!(
                                "{title} at {:.1}% (threshold {:.0}%){}",
                                value,
                                thresh,
                                top_process
                                    .as_ref()
                                    .map(|p| format!(" — top: {p}"))
                                    .unwrap_or_default()
                            );
                            transition = Some(PendingEvent {
                                event: FleetEvent {
                                    id: 0,
                                    timestamp: now_ms,
                                    kind: EventKind::AlertTriggered,
                                    severity: sev,
                                    metric: Some(metric.into()),
                                    title: title.into(),
                                    detail,
                                    process_name: top_process.clone(),
                                    process_pid: None,
                                    value: Some(value),
                                },
                                webhook: true,
                                rule: Some(id.into()),
                            });
                        }

                        let detail = format!(
                            "{:.1}% (threshold {:.0}%){}",
                            value,
                            thresh,
                            top_process
                                .as_ref()
                                .map(|p| format!(" · {p}"))
                                .unwrap_or_default()
                        );
                        active.push(ActiveAlert {
                            id: id.to_string(),
                            metric: metric.to_string(),
                            severity: sev,
                            title: title.to_string(),
                            detail,
                            value,
                            threshold: thresh,
                            triggered_at: tracker.triggered_at_ms,
                            top_process,
                        });
                    }
                }
                None => {
                    // Pending breaches require consecutive samples. Only established
                    // alerts get a recovery band.
                    if tracker.active_severity.is_none() || value < (warn_thresh - 3.0).max(0.0) {
                        if let Some(prev_sev) = tracker.active_severity.take()
                            && tracker.announced
                        {
                            tracker.announced = false;
                            transition = Some(PendingEvent {
                                event: FleetEvent {
                                    id: 0,
                                    timestamp: now_ms,
                                    kind: EventKind::AlertResolved,
                                    severity: AlertSeverity::Info,
                                    metric: Some(metric.into()),
                                    title: format!("Resolved: {title}"),
                                    detail: format!("{title} recovered (now {:.1}%)", value),
                                    process_name: None,
                                    process_pid: None,
                                    value: Some(value),
                                },
                                webhook: prev_sev >= AlertSeverity::Critical,
                                rule: None,
                            });
                        }
                        tracker.breach_since_ms = None;
                    } else if let Some(sev) = tracker.active_severity {
                        active.push(ActiveAlert {
                            id: id.to_string(),
                            metric: metric.to_string(),
                            severity: sev,
                            title: title.to_string(),
                            detail: format!("{:.1}%", value),
                            value,
                            threshold: warn_thresh,
                            triggered_at: tracker.triggered_at_ms,
                            top_process,
                        });
                    }
                }
            }
        }

        if let Some(ev) = transition {
            self.enqueue(storage, ev);
        }
    }

    fn dispatch_webhooks(&self, hostname: &str, pending: &[PendingEvent]) {
        for target in &self.config.webhooks {
            if !target.enabled {
                continue;
            }
            let events: Vec<_> = pending
                .iter()
                .filter(|p| {
                    p.webhook
                        && (p.event.kind == EventKind::AlertResolved
                            || p.event.severity >= target.min_severity)
                })
                .map(|p| p.event.clone())
                .collect();
            if events.is_empty() {
                continue;
            }
            let client = self.http_client().clone();
            let target = target.clone();
            let host = hostname.to_string();
            tokio::spawn(async move {
                for ev in events {
                    if let Err(err) = send_webhook(&client, &target, &host, &ev).await {
                        warn!(webhook = %target.name, event_id = ev.id, error = %err, "failed sending alert webhook");
                    } else {
                        info!(webhook = %target.name, event_id = ev.id, "dispatched alert webhook");
                    }
                }
            });
        }
    }
}

async fn send_webhook(
    client: &reqwest::Client,
    target: &WebhookTarget,
    hostname: &str,
    ev: &FleetEvent,
) -> Result<(), String> {
    let header_title = format!("[{hostname}] {}", ev.title);
    match target.kind {
        WebhookKind::Ntfy => {
            let priority = match ev.severity {
                AlertSeverity::Critical => "urgent",
                AlertSeverity::Warning => "high",
                AlertSeverity::Info => "default",
            };
            let mut req = client
                .post(&target.url)
                .header("Title", header_title)
                .header("Priority", priority)
                .body(ev.detail.clone());
            if let Some(tok) = &target.token_or_key {
                if !tok.is_empty() {
                    req = req.bearer_auth(tok);
                }
            }
            req.send()
                .await
                .map_err(|e| e.to_string())?
                .error_for_status()
                .map_err(|e| e.to_string())?;
        }
        WebhookKind::Pushover => {
            let url = if target.url.is_empty() {
                "https://api.pushover.net/1/messages.json"
            } else {
                &target.url
            };
            let priority = if ev.severity == AlertSeverity::Critical {
                "1"
            } else {
                "0"
            };
            let payload = serde_json::json!({
                "token": target.token_or_key.clone().unwrap_or_default(),
                "user": target.user_key.clone().unwrap_or_default(),
                "title": header_title,
                "message": ev.detail,
                "priority": priority,
            });
            client
                .post(url)
                .json(&payload)
                .send()
                .await
                .map_err(|e| e.to_string())?
                .error_for_status()
                .map_err(|e| e.to_string())?;
        }
        WebhookKind::Discord => {
            let color = match ev.severity {
                AlertSeverity::Critical => 0xEF4444_u32,
                AlertSeverity::Warning => 0xF59E0B_u32,
                AlertSeverity::Info => 0x22C55E_u32,
            };
            let payload = serde_json::json!({
                "embeds": [{
                    "title": header_title,
                    "description": ev.detail,
                    "color": color,
                }]
            });
            client
                .post(&target.url)
                .json(&payload)
                .send()
                .await
                .map_err(|e| e.to_string())?
                .error_for_status()
                .map_err(|e| e.to_string())?;
        }
        WebhookKind::Generic => {
            let payload = serde_json::json!({
                "hostname": hostname,
                "event": ev,
            });
            let mut req = client.post(&target.url).json(&payload);
            if let Some(tok) = &target.token_or_key {
                if !tok.is_empty() {
                    req = req.bearer_auth(tok);
                }
            }
            req.send()
                .await
                .map_err(|e| e.to_string())?
                .error_for_status()
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut val = bytes as f64;
    let mut idx = 0;
    while val >= 1024.0 && idx < UNITS.len() - 1 {
        val /= 1024.0;
        idx += 1;
    }
    if idx <= 1 {
        format!("{:.0} {}", val, UNITS[idx])
    } else {
        format!("{:.1} {}", val, UNITS[idx])
    }
}

/// Validate webhook targets to block SSRF against localhost, metadata IPs, or plaintext endpoints.
pub fn validate_alert_config(cfg: &AlertConfig) -> Result<(), String> {
    if cfg.webhooks.len() > 8 {
        return Err("at most 8 webhooks are allowed".to_string());
    }
    for wh in &cfg.webhooks {
        if wh.kind == WebhookKind::Pushover && wh.url.trim().is_empty() {
            continue;
        }
        validate_webhook_url(&wh.url)?;
    }
    Ok(())
}

pub fn validate_webhook_url(raw: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(raw.trim())
        .map_err(|_| format!("invalid webhook URL: {raw}"))?;
    if parsed.scheme() != "https" {
        return Err("webhook URLs must use https://".to_string());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "webhook URL must include a host".to_string())?
        .to_ascii_lowercase();
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
    {
        return Err(format!("webhook host '{host}' is not allowed"));
    }
    if let Ok(ip) = host.trim_matches(|c| c == '[' || c == ']').parse::<std::net::IpAddr>() {
        if is_private_or_special_ip(ip) {
            return Err(format!("webhook IP '{ip}' is not allowed"));
        }
    }
    Ok(())
}

fn is_private_or_special_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_multicast()
                || (o[0] == 100 && (64..=127).contains(&o[1]))
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_private_or_special_ip(std::net::IpAddr::V4(v4));
            }
            let seg = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xfe00) == 0xfc00 // ULA fc00::/7
                || (seg[0] & 0xffc0) == 0xfe80 // Link-local fe80::/10
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webhook_ssrf_validation() {
        assert!(validate_webhook_url("https://ntfy.sh/my-fleet-alerts").is_ok());
        assert!(validate_webhook_url("https://discord.com/api/webhooks/123/abc").is_ok());

        assert!(validate_webhook_url("http://ntfy.sh/my-fleet-alerts").is_err());
        assert!(validate_webhook_url("https://127.0.0.1:8080/hook").is_err());
        assert!(validate_webhook_url("https://localhost/hook").is_err());
        assert!(validate_webhook_url("https://169.254.169.254/latest/meta-data/").is_err());
        assert!(validate_webhook_url("https://10.0.0.1/internal").is_err());
        assert!(validate_webhook_url("https://100.64.1.2/tailnet").is_err());
    }

    #[test]
    fn alert_engine_defers_http_client_until_webhook_dispatch() {
        let engine = AlertEngine::new(AlertConfig::default());
        assert!(
            engine.http.get().is_none(),
            "reqwest::Client should not be initialized when no webhooks are dispatched"
        );
    }
}
