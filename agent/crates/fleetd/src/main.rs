mod alerts;
mod collector;
mod config;
mod model;
mod server;
mod storage;

use alerts::AlertEngine;
use clap::{Parser, Subcommand};
use collector::{CollectionResult, PlatformCollector, ProcessScan};
use config::{
    AgentConfig, bind_spec_uses_tailscale, default_config_path, is_tailscale_ip,
    resolve_bind_addresses,
};
use model::StreamMessage;
use server::{AppState, BroadcastEvent};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use storage::Storage;
use tokio::sync::{Mutex, RwLock, broadcast, oneshot};
use tracing::{error, info, warn};

/// How long a sample may wait in memory. Saving fifteen at once writes about as many database pages as
/// saving one.
const HISTORY_SAVE_PERIOD: Duration = Duration::from_secs(30);

#[derive(Parser)]
#[command(
    name = "fleetd",
    version,
    about = "Lightweight telemetry agent for FleetStats"
)]
struct Cli {
    /// Path to config.toml
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Run the telemetry daemon (default)
    Serve {
        /// Override bind address (e.g. 127.0.0.1:9470 or tailscale:9470)
        #[arg(long)]
        bind: Option<String>,
        /// Optional bearer token (prefer FLEETD_TOKEN env var to avoid ps exposure)
        #[arg(long)]
        token: Option<String>,
        /// Disable bearer token authentication for this run (Tailscale-only + anti-browser guards remain active)
        #[arg(long, default_value_t = false)]
        no_token: bool,
        /// Override SQLite database path
        #[arg(long)]
        db: Option<PathBuf>,
        /// Allow non-Tailscale/non-loopback peers (disabled by default; requires a bearer token)
        #[arg(long, default_value_t = false)]
        allow_non_tailscale: bool,
        /// Exit automatically if the given parent PID disappears (used when bundled inside FleetStats.app)
        #[arg(long)]
        parent_pid: Option<i32>,
    },
    /// Initialize config file (zero-token Tailscale-only mode by default)
    Init {
        /// Bind address to write into config.toml (default: tailscale:9470)
        #[arg(long, default_value = "tailscale:9470")]
        bind: String,
        /// Optional explicit bearer token (prefer FLEETD_TOKEN env var)
        #[arg(long)]
        token: Option<String>,
        /// Generate and require a bearer token (optional, for shared Tailnets)
        #[arg(long, default_value_t = false)]
        require_token: bool,
        /// Clear any existing bearer token and use zero-token Tailscale-only mode
        #[arg(long, default_value_t = false)]
        no_token: bool,
    },
    /// Print the configured bearer token
    PrintToken,
    /// Print a single JSON telemetry snapshot and exit
    Snapshot,
}

#[tokio::main(worker_threads = 2)]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("fleetd=info")),
        )
        .init();

    let cli = Cli::parse();
    let cfg_path = cli.config.unwrap_or_else(default_config_path);
    let env_token = std::env::var("FLEETD_TOKEN")
        .ok()
        .filter(|t| !t.trim().is_empty());

    match cli.command.unwrap_or(Commands::Serve {
        bind: None,
        token: None,
        no_token: false,
        db: None,
        allow_non_tailscale: false,
        parent_pid: None,
    }) {
        Commands::Init {
            bind,
            token,
            require_token,
            no_token,
        } => {
            let mut cfg = AgentConfig::load_or_create(&cfg_path).unwrap_or_else(|e| {
                error!(error = %e, "refusing to overwrite an unreadable configuration");
                std::process::exit(1);
            });
            cfg.bind = bind;
            cfg.tailscale_only = true;
            if no_token {
                cfg.token.clear();
            } else if let Some(t) = env_token.or(token) {
                cfg.token = t;
            } else if require_token && cfg.token.trim().is_empty() {
                cfg.token = config::generate_token();
            }
            if let Err(e) = cfg.save(&cfg_path) {
                eprintln!("Error saving config: {e}");
                std::process::exit(1);
            }
            println!("Config written to {}", cfg_path.display());
            println!("Bind:  {}", cfg.bind);
            if cfg.token.trim().is_empty() {
                println!("Auth:  Tailscale-only (no bearer token; browser requests blocked)");
            } else {
                println!("Token: {}", cfg.token);
            }
        }
        Commands::PrintToken => match AgentConfig::load_or_create(&cfg_path) {
            Ok(cfg) => {
                if !cfg.token.trim().is_empty() {
                    println!("{}", cfg.token);
                }
            }
            Err(e) => {
                eprintln!("Error loading config: {e}");
                std::process::exit(1);
            }
        },
        Commands::Snapshot => {
            let mut col = collector::create_collector();
            let _ = col.collect(ProcessScan::UsageAndTraffic);
            std::thread::sleep(Duration::from_millis(500));
            let res = col.collect(ProcessScan::UsageAndTraffic);
            println!(
                "{}",
                serde_json::to_string_pretty(&res.snapshot).unwrap_or_default()
            );
        }
        Commands::Serve {
            bind,
            token,
            no_token,
            db,
            allow_non_tailscale,
            parent_pid,
        } => {
            let mut cfg = match AgentConfig::load_or_create(&cfg_path) {
                Ok(c) => c,
                Err(e) => {
                    error!("Failed loading config: {e}");
                    std::process::exit(1);
                }
            };
            if let Some(b) = bind {
                cfg.bind = b;
            }
            if no_token {
                cfg.token.clear();
            } else if let Some(t) = env_token.or(token) {
                cfg.token = t;
            }
            if let Some(d) = db {
                cfg.db_path = d;
            }
            if allow_non_tailscale {
                cfg.tailscale_only = false;
            }
            let trimmed_token = cfg.token.trim();
            if !trimmed_token.is_empty() && trimmed_token.len() < 24 {
                error!("Refusing to start with a bearer token shorter than 24 characters");
                std::process::exit(1);
            }
            if !cfg.tailscale_only && trimmed_token.is_empty() {
                error!("Refusing to start with --allow-non-tailscale without a bearer token");
                std::process::exit(1);
            }

            if let Err(e) = run_server(cfg, cfg_path, parent_pid).await {
                error!("fleetd exited with error: {e}");
                std::process::exit(1);
            }
        }
    }
}

async fn run_server(
    cfg: AgentConfig,
    config_path: PathBuf,
    parent_pid: Option<i32>,
) -> Result<(), String> {
    let storage = Arc::new(Storage::open(
        &cfg.db_path,
        cfg.raw_retention_hours,
        cfg.rollup_retention_days,
    )?);

    let mut platform_collector = collector::create_collector();
    let boot_id = platform_collector.boot_id();
    let now_ms = chrono::Utc::now().timestamp_millis();
    if let Some(reboot_ev) = storage.check_boot_and_record_startup(&boot_id, now_ms)? {
        warn!(detail = %reboot_ev.detail, "detected unexpected reboot since last run");
    }

    // Prime initial counters so first published tick has valid deltas
    let _ = platform_collector.collect(ProcessScan::Usage);

    let (tx, _) = broadcast::channel::<BroadcastEvent>(64);
    let bind_spec = cfg.bind.clone();
    let uses_tailscale = bind_spec_uses_tailscale(&bind_spec);
    let initial_addrs = resolve_bind_addresses(&bind_spec);
    let tailscale_only = cfg.tailscale_only;
    let auth_mode = if cfg.token.trim().is_empty() {
        "tailscale-trust"
    } else {
        "bearer-token"
    };
    let interval_secs = cfg.sample_interval_secs.max(1);
    let alert_engine = Mutex::new(AlertEngine::new(cfg.alerts.clone()));

    let state = Arc::new(AppState {
        config: RwLock::new(cfg),
        config_path,
        latest_snapshot: RwLock::new(None),
        storage: storage.clone(),
        alert_engine,
        tx: tx.clone(),
        summary_tx: broadcast::Sender::new(64),
        sse_slots: AppState::new_sse_semaphore(),
        started_at: Instant::now(),
        runtime: Default::default(),
        last_snapshot_req_ms: AtomicU64::new(0),
    });

    // Background telemetry sampler loop
    let sampler_state = state.clone();
    let mut stop = state.runtime.shutdown.subscribe();
    let sampler = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let collector = Arc::new(std::sync::Mutex::new(platform_collector));

        // Tick 0 was the priming sample above.
        for tick in 1..=u64::MAX {
            tokio::select! {
                biased;
                _ = stop.changed() => break,
                _ = ticker.tick() => {}
            }
            let demand = sampler_state.demand();
            let collect_net_procs = demand == ProcessScan::UsageAndTraffic
                || should_collect_net_procs(
                    sampler_state.tx.receiver_count() > 0,
                    sampler_state.last_snapshot_req_ms.load(Ordering::Relaxed),
                    sampler_state.monotonic_ms(),
                    interval_secs,
                );
            let instant_cpu_alert = sampler_state
                .alert_engine
                .lock()
                .await
                .config()
                .cpu_duration_secs
                == 0;
            let scan = process_scan_for_tick(
                tick,
                interval_secs,
                collect_net_procs,
                instant_cpu_alert || demand == ProcessScan::Usage,
            );

            let state = sampler_state.clone();
            let col_clone = collector.clone();
            let result = tokio::task::spawn_blocking(move || {
                let mut guard = col_clone.lock().unwrap();
                take_sample(&state, guard.as_mut(), scan)
            })
            .await;

            let (snapshot, new_events) = match result {
                Ok(pair) => pair,
                Err(e) => {
                    sampler_state
                        .runtime
                        .sampler_errors
                        .fetch_add(1, Ordering::Relaxed);
                    error!(error = %e, "telemetry sample failed");
                    continue;
                }
            };
            publish_snapshot(&sampler_state, Arc::new(snapshot), new_events).await;
        }
    });
    let saver = tokio::spawn(save_history_every(HISTORY_SAVE_PERIOD, state.clone()));

    let mut listeners = ListenerManager::new(state.clone(), tailscale_only, auth_mode);
    listeners.reconcile(&initial_addrs).await;

    if listeners.active_count() == 0 {
        if uses_tailscale && initial_addrs.is_empty() {
            warn!(
                bind = %bind_spec,
                "no Tailscale interface IP available yet; waiting for interface to come up"
            );
        } else {
            return Err(format!("failed binding any address from {initial_addrs:?}"));
        }
    }

    // When bound via `tailscale:` / `tailscale-only:`, reconcile listeners periodically so
    // Tailscale IPs assigned after boot (or after a tailscaled restart) bind automatically.
    if uses_tailscale {
        run_reconcile_loop(
            &mut listeners,
            || resolve_bind_addresses(&bind_spec),
            Duration::from_secs(2),
            Duration::from_secs(15),
            shutdown_signal(parent_pid),
        )
        .await;
    } else {
        shutdown_signal(parent_pid).await;
    }

    state.runtime.shutdown.send_replace(true);
    saver.abort();
    // Do not race a final sample that is already running on a blocking worker.
    sampler.await.map_err(|e| e.to_string())?;
    shut_down(listeners, &storage).await?;
    info!("fleetd shut down cleanly");
    Ok(())
}

fn save_quiet_history(state: &AppState) -> Result<(), String> {
    // The sampler holds the same guard while queuing a sample and its transitions.
    // The timer must never separate them or clear a failed incident's health flag.
    let engine = state.alert_engine.blocking_lock();
    if engine.pending_count() == 0 {
        state.storage.save_samples()?;
    }
    Ok(())
}

/// The next sample can be late or never come, so use an independent timer.
async fn save_history_every(period: Duration, state: Arc<AppState>) {
    let mut ticker = tokio::time::interval(period);
    loop {
        ticker.tick().await;
        let state = state.clone();
        let saved = tokio::task::spawn_blocking(move || save_quiet_history(&state)).await;
        if let Ok(Err(e)) = saved {
            warn!(error = %e, "failed saving history samples");
        }
    }
}

async fn shut_down(listeners: ListenerManager, storage: &Arc<Storage>) -> Result<(), String> {
    let state = listeners.state.clone();
    state.runtime.shutdown.send_replace(true);
    let database = storage.clone();
    let flush = tokio::task::spawn_blocking(move || {
        let latest = state.latest_snapshot.blocking_read().clone();
        let host = latest
            .as_ref()
            .map_or("localhost", |s| s.host.hostname.as_str());
        let mut engine = state.alert_engine.blocking_lock();
        // One bounded retry covers transient failures at the shutdown boundary.
        for _ in 0..2 {
            match engine.flush_events(&database, host) {
                Ok(_) => break,
                Err(e) => warn!(error = %e, "retrying final telemetry flush"),
            }
        }
        database.mark_clean_shutdown(engine.pending_count() == 0)
    });
    listeners.shutdown_all().await;
    flush.await.map_err(|e| e.to_string())?
}

async fn run_reconcile_loop<F, S>(
    listeners: &mut ListenerManager,
    mut resolve: F,
    fast_poll: Duration,
    steady_poll: Duration,
    shutdown: S,
) where
    F: FnMut() -> Vec<String>,
    S: std::future::Future<Output = ()>,
{
    tokio::pin!(shutdown);
    loop {
        let poll_delay = if listeners.has_bound_tailscale_ip() {
            steady_poll
        } else {
            fast_poll
        };
        tokio::select! {
            _ = &mut shutdown => break,
            _ = tokio::time::sleep(poll_delay) => {
                let desired = resolve();
                listeners.reconcile(&desired).await;
            }
        }
    }
}

struct ActiveListener {
    shutdown_tx: oneshot::Sender<()>,
    handle: tokio::task::JoinHandle<Result<(), String>>,
}

struct ListenerManager {
    active: HashMap<String, ActiveListener>,
    last_errors: HashMap<String, String>,
    state: Arc<AppState>,
    tailscale_only: bool,
    auth_mode: &'static str,
}

impl ListenerManager {
    fn new(state: Arc<AppState>, tailscale_only: bool, auth_mode: &'static str) -> Self {
        Self {
            active: HashMap::new(),
            last_errors: HashMap::new(),
            state,
            tailscale_only,
            auth_mode,
        }
    }

    fn active_count(&self) -> usize {
        self.active.len()
    }

    fn has_bound_tailscale_ip(&self) -> bool {
        self.active.keys().any(|addr| {
            addr.parse::<SocketAddr>()
                .is_ok_and(|sa| is_tailscale_ip(sa.ip()))
        })
    }

    async fn reconcile(&mut self, desired: &[String]) {
        let desired_set: HashSet<&str> = desired.iter().map(String::as_str).collect();

        // Stop listeners for removed addresses and prune any server task that exited.
        let to_remove: Vec<String> = self
            .active
            .iter()
            .filter(|(addr, entry)| {
                !desired_set.contains(addr.as_str()) || entry.handle.is_finished()
            })
            .map(|(addr, _)| addr.clone())
            .collect();

        for addr in to_remove {
            if let Some(entry) = self.active.remove(&addr) {
                if entry.handle.is_finished() {
                    match entry.handle.await {
                        Ok(Err(e)) => warn!(bind = %addr, error = %e, "listener exited with error"),
                        Err(e) => warn!(bind = %addr, error = %e, "listener task failed"),
                        Ok(Ok(())) => {}
                    }
                } else {
                    info!(bind = %addr, "stopping listener for removed address");
                    let _ = entry.shutdown_tx.send(());
                    let _ = tokio::time::timeout(Duration::from_millis(200), entry.handle).await;
                }
            }
        }

        self.last_errors
            .retain(|addr, _| desired_set.contains(addr.as_str()));

        for addr in desired {
            if self.active.contains_key(addr) {
                continue;
            }
            match tokio::net::TcpListener::bind(addr).await {
                Ok(listener) => {
                    self.last_errors.remove(addr);
                    info!(
                        bind = %addr,
                        tailscale_only = self.tailscale_only,
                        auth = self.auth_mode,
                        version = env!("CARGO_PKG_VERSION"),
                        "fleetd listening"
                    );
                    let app = server::router(self.state.clone());
                    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
                    let handle = tokio::spawn(async move {
                        axum::serve(
                            listener,
                            app.into_make_service_with_connect_info::<SocketAddr>(),
                        )
                        .with_graceful_shutdown(async move {
                            let _ = shutdown_rx.await;
                        })
                        .await
                        .map_err(|e| format!("server error: {e}"))
                    });
                    self.active.insert(
                        addr.clone(),
                        ActiveListener {
                            shutdown_tx,
                            handle,
                        },
                    );
                }
                Err(e) => {
                    let msg = e.to_string();
                    if self.last_errors.get(addr).map(String::as_str) != Some(msg.as_str()) {
                        warn!(bind = %addr, error = %msg, "failed binding address");
                        self.last_errors.insert(addr.clone(), msg);
                    }
                }
            }
        }
    }

    async fn shutdown_all(mut self) {
        let mut handles = Vec::with_capacity(self.active.len());
        for (_, entry) in self.active.drain() {
            let _ = entry.shutdown_tx.send(());
            handles.push(entry.handle);
        }
        let _ = tokio::time::timeout(Duration::from_millis(300), async {
            for h in handles {
                let _ = h.await;
            }
        })
        .await;
    }
}

async fn shutdown_signal(parent_pid: Option<i32>) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    let parent_gone = async {
        let Some(ppid) = parent_pid else {
            return std::future::pending::<()>().await;
        };
        let mut ticker = tokio::time::interval(Duration::from_secs(2));
        loop {
            ticker.tick().await;
            #[cfg(unix)]
            {
                let alive = unsafe { libc::kill(ppid, 0) == 0 };
                if !alive {
                    info!(parent_pid = ppid, "parent process exited; shutting down fleetd");
                    break;
                }
            }
        }
    };

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
        _ = parent_gone => {},
    }
}

/// Returns whether per-process network telemetry should be collected for this tick.
/// Full-detail SSE subscribers always enable collection; HTTP `/v1/snapshot` pollers keep it active
/// for at least 60s (or 6 sampler intervals when `interval_secs > 10`) so slow pollers establish
/// and retain a rate baseline without burning CPU on idle headless hosts.
fn should_collect_net_procs(
    has_stream_clients: bool,
    last_snapshot_req_ms_plus_one: u64,
    now_mono_ms: u64,
    interval_secs: u64,
) -> bool {
    if has_stream_clients {
        return true;
    }
    let Some(last_req_ms) = last_snapshot_req_ms_plus_one.checked_sub(1) else {
        return false;
    };
    let window_ms = interval_secs.saturating_mul(6).max(60).saturating_mul(1_000);
    now_mono_ms.saturating_sub(last_req_ms) < window_ms
}

/// Scanning every process is most of what a sample costs. While nobody watches and nothing is high,
/// the lists only feed the last known stats, which can be this old. History only stores names that
/// belong to the sample itself.
const IDLE_SCAN_SECS: u64 = 10;

/// `instant_cpu_alert`: a CPU alert without a waiting time names the busiest process of a single
/// sample, so it needs process rates over just that sample.
fn process_scan_for_tick(
    tick: u64,
    interval_secs: u64,
    collect_net_procs: bool,
    instant_cpu_alert: bool,
) -> ProcessScan {
    if collect_net_procs {
        ProcessScan::UsageAndTraffic
    } else if instant_cpu_alert || tick.is_multiple_of((IDLE_SCAN_SECS / interval_secs).max(1)) {
        ProcessScan::Usage
    } else {
        ProcessScan::Skip
    }
}

/// Takes a sample, runs the alert rules on it and adds it to the history. Alerts and crash reports name
/// the top process of a sample with high CPU or memory, so such a sample gets a process scan even if
/// `scan` is `Skip`.
fn take_sample(
    state: &AppState,
    collector: &mut dyn PlatformCollector,
    scan: ProcessScan,
) -> (model::HostSnapshot, Vec<model::FleetEvent>) {
    let CollectionResult {
        mut snapshot,
        oom_events,
    } = collector.collect(scan);
    let mut engine = state.alert_engine.blocking_lock();
    let high = engine.exceeds_cpu_or_memory_threshold(&snapshot);
    if scan == ProcessScan::Skip && high {
        (snapshot.cpu.top_processes, snapshot.memory.top_processes, snapshot.disks.top_processes) =
            collector.top_processes_now();
        snapshot.processes_scanned = true;
    }
    snapshot.active_alerts = engine.evaluate(&snapshot, &oom_events, &state.storage);
    let urgent = high
        || !snapshot.active_alerts.is_empty()
        || !oom_events.is_empty()
        || engine.pending_count() != 0;
    let result = state
        .storage
        .record_snapshot(&snapshot, false)
        .and_then(|_| {
            if urgent {
                engine.flush_events(&state.storage, &snapshot.host.hostname)
            } else {
                Ok(Vec::new())
            }
        });
    let new_events = result.unwrap_or_else(|e| {
        warn!(error = %e, "telemetry transaction failed, retaining pending data");
        Vec::new()
    });
    snapshot.storage_degraded = state.storage.degraded();
    (snapshot, new_events)
}

/// Updates `latest_snapshot`, and then broadcasts to SSE subscribers so any client receiving a
/// broadcast or connecting concurrently sees consistent ordering.
async fn publish_snapshot(
    state: &Arc<AppState>,
    snapshot: Arc<model::HostSnapshot>,
    new_events: Vec<model::FleetEvent>,
) {
    state
        .runtime
        .sampled_at
        .store(state.monotonic_ms(), Ordering::Release);
    let previous = state
        .latest_snapshot
        .write()
        .await
        .replace(Arc::clone(&snapshot));

    if state.tx.receiver_count() > 0
        && let Some(ev) = BroadcastEvent::from_snapshot(&snapshot)
    {
        let _ = state.tx.send(ev);
    }

    if state.summary_tx.receiver_count() > 0 {
        // If this host dies, the app keeps showing the last details it received. Send those once a
        // minute, and on every tick while CPU or memory is high.
        let minute = snapshot.timestamp / 60_000;
        let send_details = previous.is_none_or(|p| p.timestamp / 60_000 != minute)
            || state.alert_engine.lock().await.is_cpu_or_memory_high();
        let ev = if send_details {
            BroadcastEvent::from_snapshot(&snapshot)
        } else {
            BroadcastEvent::from_message(&StreamMessage::Summary {
                data: snapshot.as_ref().into(),
            })
        };
        if let Some(ev) = ev {
            let _ = state.summary_tx.send(ev);
        }
    }

    for fleet_ev in new_events {
        if let Some(ev) = BroadcastEvent::from_message(&StreamMessage::Event {
            store_id: state.storage.event_store_id.clone(),
            data: fleet_ev,
        }) {
            let _ = state.tx.send(ev.clone());
            let _ = state.summary_tx.send(ev);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use collector::TopProcesses;
    use model::AlertConfig;

    fn test_state() -> (Arc<AppState>, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-main-test-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let db_path = dir.join("test.db");
        let cfg = AgentConfig {
            db_path: db_path.clone(),
            ..Default::default()
        };
        let state = AppState {
            config: RwLock::new(cfg.clone()),
            config_path: dir.join("config.toml"),
            latest_snapshot: RwLock::new(None),
            storage: Arc::new(Storage::open(&db_path, 2, 7).expect("open storage")),
            alert_engine: Mutex::new(AlertEngine::new(cfg.alerts)),
            tx: broadcast::Sender::new(8),
            summary_tx: broadcast::Sender::new(8),
            sse_slots: AppState::new_sse_semaphore(),
            started_at: Instant::now(),
            runtime: Default::default(),
            last_snapshot_req_ms: AtomicU64::new(0),
        };
        (Arc::new(state), dir)
    }

    pub(crate) fn test_snapshot(timestamp: i64) -> model::HostSnapshot {
        model::HostSnapshot {
            timestamp,
            host: model::HostInfo {
                hostname: "box".into(),
                os: model::OsKind::Macos,
                os_version: "macOS".into(),
                arch: "aarch64".into(),
                uptime_secs: 10,
                boot_id: "b1".into(),
                cpu_model: "M4".into(),
            },
            cpu: model::CpuMetrics {
                total_pct: 5.0,
                user_pct: 4.0,
                system_pct: 1.0,
                iowait_pct: 0.0,
                idle_pct: 95.0,
                load_avg: [0.5, 0.5, 0.5],
                cores: vec![],
                top_processes: vec![],
            },
            memory: model::MemoryMetrics {
                total_bytes: 1000,
                used_bytes: 500,
                used_pct: 50.0,
                app_bytes: 500,
                wired_bytes: 0,
                compressed_bytes: 0,
                cached_bytes: 0,
                free_bytes: 500,
                swap_used_bytes: 0,
                swap_total_bytes: 0,
                pressure_level: model::PressureLevel::Normal,
                pressure_pct: 20.0,
                psi_some_avg10: None,
                psi_full_avg10: None,
                top_processes: vec![],
            },
            disks: model::DiskMetrics {
                primary_used_pct: 50.0,
                total_read_bps: 0,
                total_write_bps: 0,
                volumes: vec![],
                top_processes: vec![],
            },
            network: model::NetworkMetrics {
                upload_bps: 0,
                download_bps: 0,
                interfaces: vec![],
                top_processes: vec![],
            },
            active_alerts: vec![],
            storage_degraded: false,
            processes_scanned: true,
        }
    }

    #[test]
    fn demand_gate_handles_idle_slow_pollers_and_large_intervals() {
        // Idle host: no SSE clients and no snapshot request yet.
        assert!(!should_collect_net_procs(false, 0, 5_000, 2));
        // Active SSE subscriber always enables collection.
        assert!(should_collect_net_procs(true, 0, 5_000, 2));

        // Slow 30s /v1/snapshot poller stays active across the 30s gap (60s window).
        let req_at_10s = 10_000 + 1;
        assert!(should_collect_net_procs(false, req_at_10s, 40_000, 2));
        // Transitions back to idle after 60s without requests.
        assert!(!should_collect_net_procs(false, req_at_10s, 70_000, 2));

        // Large sampler interval (20s) scales window to 6 * 20s = 120s so baselines form.
        assert!(should_collect_net_procs(false, req_at_10s, 125_000, 20));
        assert!(!should_collect_net_procs(false, req_at_10s, 130_000, 20));
    }

    #[test]
    fn idle_hosts_scan_processes_every_ten_seconds() {
        let scans = |interval_secs, collect_net_procs, instant_cpu_alert| {
            (0..6)
                .map(|tick| {
                    process_scan_for_tick(tick, interval_secs, collect_net_procs, instant_cpu_alert)
                })
                .collect::<Vec<_>>()
        };
        use ProcessScan::{Skip, Usage, UsageAndTraffic};
        assert_eq!(scans(2, false, false), [Usage, Skip, Skip, Skip, Skip, Usage]);
        // A slower sampler scans on every sample.
        assert_eq!(scans(15, false, false), [Usage; 6]);
        // An instant CPU alert needs rates over a single sample, and a viewer sees live lists.
        assert_eq!(scans(2, false, true), [Usage; 6]);
        assert_eq!(scans(2, true, false), [UsageAndTraffic; 6]);
    }

    /// Returns the given sample. Its top process is no longer the one that the last scan found.
    struct FakeCollector(model::HostSnapshot);

    impl FakeCollector {
        fn top_process(name: &str) -> TopProcesses {
            let (pid, name, user) = (1, name.to_string(), String::new());
            let cpu = model::ProcessCpu {
                pid,
                name: name.clone(),
                user: user.clone(),
                cpu_pct: 900.0,
                memory_bytes: 1_000,
            };
            let memory = model::ProcessMemory {
                pid,
                name,
                user,
                memory_bytes: 1_000,
                oom_score: None,
            };
            (vec![cpu], vec![memory], vec![])
        }
    }

    impl PlatformCollector for FakeCollector {
        fn boot_id(&self) -> String {
            String::new()
        }

        fn collect(&mut self, scan: ProcessScan) -> CollectionResult {
            let mut snapshot = self.0.clone();
            (snapshot.cpu.top_processes, snapshot.memory.top_processes, _) = Self::top_process("old");
            snapshot.processes_scanned = scan != ProcessScan::Skip;
            CollectionResult {
                snapshot,
                oom_events: vec![],
            }
        }

        fn top_processes_now(&mut self) -> TopProcesses {
            Self::top_process("new")
        }
    }

    #[test]
    fn alerts_and_crash_reports_name_the_top_process_of_the_first_high_sample() {
        use model::PressureLevel::{Critical, Normal};
        for (cpu_pct, mem_pct, pressure_level, high) in [
            (50.0, 50.0, Normal, false),
            (95.0, 50.0, Normal, true),
            (50.0, 96.0, Normal, true),
            (50.0, 50.0, Critical, true),
        ] {
            let (state, dir) = test_state();
            let mut sample = test_snapshot(1_700_000_000_000);
            sample.cpu.total_pct = cpu_pct;
            sample.memory.used_pct = mem_pct;
            sample.memory.pressure_level = pressure_level;
            // Alerts without a waiting time. The sampler decided to skip the scan before this setting
            // arrived.
            state.alert_engine.blocking_lock().update_config(AlertConfig {
                cpu_duration_secs: 0,
                mem_duration_secs: 0,
                ..Default::default()
            });
            state.storage.check_boot_and_record_startup("boot-1", 0).unwrap();
            let (_, events) = take_sample(&state, &mut FakeCollector(sample), ProcessScan::Skip);
            let alerts: Vec<_> = events.into_iter().filter_map(|e| e.process_name).collect();
            assert_eq!(alerts.len(), usize::from(high));
            assert!(alerts.iter().all(|name| name.starts_with("new")), "{alerts:?}");

            // The machine dies before the next sample.
            state.storage.save_samples().unwrap();
            let reboot = state.storage.check_boot_and_record_startup("boot-2", 1_700_000_060_000);
            let detail = reboot.unwrap().unwrap().detail;
            let named = if high { "% (top process: new)" } else { "%" };
            assert!(detail.ends_with(named), "{detail}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn samples_are_saved_at_once_while_something_is_wrong() {
        let now = 1_700_000_000_000;
        for (mem_used_pct, disk_used_pct, alerts, saved) in [
            (50.0, 50.0, 0, 0),
            (96.0, 50.0, 0, 1), // its alert only fires after a minute
            (50.0, 99.0, 1, 1),
        ] {
            let (state, dir) = test_state();
            let mut sample = test_snapshot(now);
            sample.memory.used_pct = mem_used_pct;
            sample.disks.volumes.push(model::DiskVolume {
                id: "disk1".into(),
                name: "Data".into(),
                mount_point: "/data".into(),
                filesystem: "ext4".into(),
                is_external: false,
                is_primary: false,
                total_bytes: 1_000,
                used_bytes: 0,
                free_bytes: 0,
                used_pct: disk_used_pct,
                read_bps: 0,
                write_bps: 0,
            });
            let (snapshot, _) = take_sample(&state, &mut FakeCollector(sample), ProcessScan::Skip);
            assert_eq!(snapshot.active_alerts.len(), alerts);

            // Only sees what a crash would leave behind.
            let disk = Storage::open(&dir.join("test.db"), 2, 7).unwrap();
            let points = disk.query_history("15m", now).unwrap().points;
            assert_eq!(points.len(), saved, "memory {mem_used_pct}%, disk {disk_used_pct}%");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn waiting_samples_are_saved_even_if_no_other_follows() {
        let (state, dir) = test_state();
        let now = 1_700_000_000_000;
        let saver = tokio::spawn(save_history_every(Duration::from_millis(5), state.clone()));

        // Only sees what a crash would leave behind.
        let disk = Storage::open(&dir.join("test.db"), 2, 7).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            for (timestamp, saved) in [(now, 1), (now + 2_000, 2)] {
                state.storage.record_snapshot(&test_snapshot(timestamp), false).unwrap();
                while disk.query_history("15m", now).unwrap().points.len() < saved {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        })
        .await
        .expect("both samples should be saved");
        saver.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stopping_saves_everything_before_the_app_kills_the_agent() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (state, dir) = test_state();
        let now = 1_700_000_000_000;
        state.storage.check_boot_and_record_startup("boot-1", now).unwrap();
        state.storage.record_snapshot(&test_snapshot(now), false).unwrap();

        // Another computer is watching this one.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = port.local_addr().unwrap().to_string();
        drop(port);
        let mut listeners = ListenerManager::new(state.clone(), false, "tailscale-trust");
        listeners.reconcile(std::slice::from_ref(&addr)).await;
        let mut stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
        let request = format!("GET /v1/stream HTTP/1.1\r\nHost: {addr}\r\nX-FleetStats: 1\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut status = [0; 15];
        stream.read_exact(&mut status).await.unwrap();
        assert_eq!(&status, b"HTTP/1.1 200 OK");

        // Keep the lock until the first flush actually encounters contention.
        // Releasing on a timer could pass without ever exercising the retry.
        let writer = rusqlite::Connection::open(dir.join("test.db")).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let release = async {
            while !state.storage.degraded() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            writer.execute_batch("ROLLBACK").unwrap();
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            let (saved, ()) = tokio::join!(shut_down(listeners, &state.storage), release);
            saved.unwrap();
        })
        .await
        .expect("shutdown exceeded supervisor budget");
        assert!(!state.storage.degraded());

        let next_start = Storage::open(&dir.join("test.db"), 2, 7).unwrap();
        let saved = || next_start.query_history("15m", now).unwrap().points.len();
        assert_eq!(saved(), 1);
        // Even a stray write after stop must bypass buffering.
        state
            .storage
            .record_snapshot(&test_snapshot(now + 2_000), false)
            .unwrap();
        assert_eq!(saved(), 2);
        let reboot = next_start.check_boot_and_record_startup("boot-2", now + 60_000).unwrap();
        assert!(reboot.is_none(), "a normal reboot is not unexpected");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn publish_snapshot_updates_latest_before_broadcast() {
        let (state, dir) = test_state();
        let mut rx = state.tx.subscribe();

        let snap = Arc::new(test_snapshot(1_700_000_000_000));

        // Hold a read lock on latest_snapshot so publish_snapshot blocks at the write lock.
        // If broadcast ran before updating latest_snapshot, rx would receive immediately while
        // the read lock is still held.
        let read_guard = state.latest_snapshot.read().await;
        let pub_task = tokio::spawn({
            let state = Arc::clone(&state);
            let snap = Arc::clone(&snap);
            async move {
                publish_snapshot(&state, snap, Vec::new()).await;
            }
        });

        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(
            rx.try_recv().is_err(),
            "broadcast must not fire before latest_snapshot write lock is acquired"
        );
        drop(read_guard);

        pub_task.await.expect("publish task should finish");
        let received = rx.try_recv().expect("subscriber should receive broadcast");
        assert_eq!(received.event, "snapshot");

        let cached = state
            .latest_snapshot
            .read()
            .await
            .clone()
            .expect("latest_snapshot must be populated");
        assert_eq!(cached.timestamp, snap.timestamp);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn summary_clients_get_details_once_a_minute_and_while_memory_is_high() {
        let (state, dir) = test_state();
        let mut watching = state.tx.subscribe();
        let mut background = state.summary_tx.subscribe();
        let minute = 28_333_334 * 60_000;

        for (offset_ms, mem_used_pct, expected) in [
            (0, 50.0, "snapshot"), // first sample
            (2_000, 50.0, "summary"),
            (58_000, 50.0, "summary"),
            (60_000, 50.0, "snapshot"), // next minute
            (62_000, 96.0, "snapshot"), // memory high; its alert only fires after a minute
            (64_000, 50.0, "summary"),
        ] {
            let mut snap = test_snapshot(minute + offset_ms);
            snap.memory.used_pct = mem_used_pct;
            state
                .alert_engine
                .lock()
                .await
                .evaluate(&snap, &[], &state.storage);
            publish_snapshot(&state, Arc::new(snap), Vec::new()).await;

            assert_eq!(
                background.try_recv().expect("one message per sample").event,
                expected,
                "at +{offset_ms} ms"
            );
            assert_eq!(watching.try_recv().unwrap().event, "snapshot");
        }

        // Alerts reach both kinds of client.
        let event = model::FleetEvent {
            id: 1,
            timestamp: minute,
            kind: model::EventKind::AlertTriggered,
            severity: model::AlertSeverity::Critical,
            metric: Some("memory".into()),
            title: "High Memory Pressure".into(),
            detail: "96%".into(),
            process_name: None,
            process_pid: None,
            value: None,
        };
        publish_snapshot(
            &state,
            Arc::new(test_snapshot(minute + 66_000)),
            vec![event],
        )
        .await;
        assert_eq!(background.try_recv().unwrap().event, "summary");
        let event = background.try_recv().unwrap();
        assert_eq!(event.event, "event");
        let body: serde_json::Value = serde_json::from_str(&event.data).unwrap();
        let reopened = Storage::open(&dir.join("test.db"), 2, 7).unwrap();
        assert!(!reopened.event_store_id.is_empty());
        assert_eq!(body["store_id"], reopened.event_store_id);
        let fresh = Storage::open(&dir.join("fresh.db"), 2, 7).unwrap();
        assert_ne!(fresh.event_store_id, reopened.event_store_id);
        assert_eq!(watching.try_recv().unwrap().event, "snapshot");
        assert_eq!(watching.try_recv().unwrap().event, "event");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn listener_manager_reconciles_added_and_removed_addresses() {
        let (state, dir) = test_state();

        // Reserve two distinct ephemeral loopback ports simultaneously before releasing both.
        let guard1 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let guard2 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr1 = guard1.local_addr().unwrap().to_string();
        let addr2 = guard2.local_addr().unwrap().to_string();
        assert_ne!(addr1, addr2);
        drop((guard1, guard2));

        let mut mgr = ListenerManager::new(state, true, "tailscale-trust");

        // Initial boot: only loopback address exists.
        mgr.reconcile(std::slice::from_ref(&addr1)).await;
        assert_eq!(mgr.active_count(), 1);
        assert!(tokio::net::TcpStream::connect(&addr1).await.is_ok());

        // Tailscale interface comes up later: second address binds without disrupting the first.
        mgr.reconcile(&[addr1.clone(), addr2.clone()]).await;
        assert_eq!(mgr.active_count(), 2);
        assert!(tokio::net::TcpStream::connect(&addr1).await.is_ok());
        assert!(tokio::net::TcpStream::connect(&addr2).await.is_ok());

        // Interface goes away: second listener shuts down cleanly while first keeps serving.
        mgr.reconcile(std::slice::from_ref(&addr1)).await;
        assert_eq!(mgr.active_count(), 1);
        assert!(tokio::net::TcpStream::connect(&addr1).await.is_ok());
        assert!(
            std::net::TcpListener::bind(&addr2).is_ok(),
            "removed listener socket should be released"
        );

        mgr.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reconcile_loop_recovers_from_empty_boot_and_transient_bind_failure() {
        let (state, dir) = test_state();

        // Hold a busy socket on addr1 to simulate a transient bind failure (e.g. IPv6 DAD).
        let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr1 = busy.local_addr().unwrap().to_string();
        let mut busy_holder = Some(busy);

        let mut mgr = ListenerManager::new(state, true, "tailscale-trust");
        // Empty initial reconcile (tailscale-only: before interface is up).
        mgr.reconcile(&[]).await;
        assert_eq!(mgr.active_count(), 0);

        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let mut stop_tx = Some(stop_tx);
        let mut tick = 0_usize;
        let addr1_for_resolve = addr1.clone();

        run_reconcile_loop(
            &mut mgr,
            || {
                tick += 1;
                match tick {
                    // Tick 1: still waiting on interface.
                    1 => Vec::new(),
                    // Tick 2: address appears while still transiently busy -> bind fails cleanly.
                    2 => vec![addr1_for_resolve.clone()],
                    // Tick 3: release transient blocker before next poll -> bind succeeds.
                    3 => {
                        busy_holder.take();
                        vec![addr1_for_resolve.clone()]
                    }
                    // Tick 4: bound; signal shutdown to exit loop.
                    _ => {
                        if let Some(tx) = stop_tx.take() {
                            let _ = tx.send(());
                        }
                        vec![addr1_for_resolve.clone()]
                    }
                }
            },
            Duration::from_millis(10),
            Duration::from_millis(10),
            async move {
                let _ = stop_rx.await;
            },
        )
        .await;

        assert_eq!(mgr.active_count(), 1);
        assert!(tokio::net::TcpStream::connect(&addr1).await.is_ok());

        mgr.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn alerts_require_consecutive_breaches_and_cooldown_does_not_hide_escalation() {
        let (state, dir) = test_state();
        let mut engine = AlertEngine::new(AlertConfig {
            cpu_duration_secs: 2,
            ..Default::default()
        });
        let mut tick = |t, value| {
            let mut s = test_snapshot(t);
            s.cpu.total_pct = value;
            let active = engine.evaluate(&s, &[], &state.storage);
            let events = engine.flush_events(&state.storage, "box").unwrap();
            (engine.is_cpu_or_memory_high(), active.len(), events.len())
        };
        assert_eq!(tick(0, 91.), (true, 0, 0));
        assert_eq!(tick(2000, 89.), (false, 0, 0));
        assert_eq!(tick(4000, 91.), (true, 0, 0));
        assert_eq!(tick(6000, 91.), (true, 1, 1));
        assert_eq!(tick(8000, 89.), (true, 1, 0));
        assert_eq!(tick(10000, 20.), (false, 0, 1));
        tick(12000, 91.);
        assert_eq!(tick(14000, 91.), (true, 1, 0));
        assert_eq!(tick(16000, 98.), (true, 1, 1));
        assert_eq!(tick(18000, 20.), (false, 0, 1));
        tick(20000, 91.);
        assert_eq!(tick(22000, 91.), (true, 1, 0));
        assert_eq!(tick(316000, 91.), (true, 1, 1));
        assert_eq!(tick(618000, 91.), (true, 1, 0));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_new_critical_episode_bypasses_a_resolved_warnings_cooldown() {
        use model::AlertSeverity::{Critical, Info, Warning};
        use model::EventKind::{AlertResolved, AlertTriggered};

        // Exercise both an already committed warning and one awaiting a retry.
        for delay_flush in [false, true] {
            let (state, dir) = test_state();
            let mut engine = AlertEngine::new(AlertConfig::default());
            let mut emitted = Vec::new();
            for (seconds, used) in [
                (0, 86.),
                (60, 86.),
                (62, 50.),
                (120, 95.),
                (180, 95.),
                (182, 50.),
                (184, 95.),
                (244, 95.),
            ] {
                let mut s = test_snapshot(seconds * 1000);
                s.memory.used_pct = used;
                engine.evaluate(&s, &[], &state.storage);
                if !delay_flush || seconds == 244 {
                    emitted.extend(engine.flush_events(&state.storage, "box").unwrap());
                }
            }
            // The higher severity is delivered immediately, then an equal
            // re-entry stays on cooldown even when all events flush together.
            assert_eq!(
                emitted
                    .iter()
                    .map(|e| (e.timestamp, e.kind, e.severity))
                    .collect::<Vec<_>>(),
                [
                    (60_000, AlertTriggered, Warning),
                    (62_000, AlertResolved, Info),
                    (180_000, AlertTriggered, Critical),
                    (182_000, AlertResolved, Info),
                ],
                "delay_flush={delay_flush}"
            );
            assert_eq!(state.storage.query_events(10).unwrap().len(), 4);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn incident_retry_commits_event_and_history_once_even_after_recovery() {
        let (state, dir) = test_state();
        state
            .alert_engine
            .blocking_lock()
            .update_config(AlertConfig {
                cpu_duration_secs: 0,
                ..Default::default()
            });
        let disk = rusqlite::Connection::open(dir.join("test.db")).unwrap();
        let t = 1_700_000_000_000;
        let mut c = FakeCollector(test_snapshot(t));
        take_sample(&state, &mut c, ProcessScan::Skip);
        disk.execute_batch("CREATE TRIGGER fail BEFORE INSERT ON events BEGIN SELECT RAISE(ABORT,'write failed'); END;").unwrap();
        c.0.cpu.total_pct = 91.;
        c.0.timestamp += 2000;
        let (s, events) = take_sample(&state, &mut c, ProcessScan::Skip);
        assert!(events.is_empty() && s.storage_degraded);
        assert_eq!(s.active_alerts.len(), 1);
        save_quiet_history(&state).unwrap();
        assert!(state.storage.degraded());
        assert_eq!(
            disk.query_row("SELECT count(*) FROM samples_raw", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        disk.execute_batch("DROP TRIGGER fail").unwrap();
        c.0.cpu.total_pct = 5.;
        c.0.timestamp += 2000;
        let (s, events) = take_sample(&state, &mut c, ProcessScan::Skip);
        assert!(!s.storage_degraded);
        assert_eq!(
            events.iter().map(|e| e.kind).collect::<Vec<_>>(),
            [
                model::EventKind::AlertTriggered,
                model::EventKind::AlertResolved
            ]
        );
        assert!(events[0].id > 0 && events[1].id > events[0].id);
        assert_eq!(events[0].timestamp, t + 2000);
        c.0.timestamp += 2000;
        assert!(take_sample(&state, &mut c, ProcessScan::Skip).1.is_empty());
        assert_eq!(state.storage.query_events(10).unwrap().len(), 2);
        assert_eq!(
            disk.query_row("SELECT count(*) FROM samples_raw", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            3
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn oom_after_pressure_subsides_persists_context_before_next_tick() {
        struct Oom(FakeCollector);
        impl PlatformCollector for Oom {
            fn boot_id(&self) -> String {
                "test".into()
            }
            fn collect(&mut self, scan: ProcessScan) -> CollectionResult {
                let mut sample = self.0.collect(scan);
                sample.oom_events.push(collector::OomEvent {
                    process_name: None,
                    pid: None,
                    detail: "killed".into(),
                });
                sample
            }
            fn top_processes_now(&mut self) -> TopProcesses {
                Default::default()
            }
        }
        let (state, dir) = test_state();
        let t = 1_700_000_000_000;
        state
            .storage
            .record_snapshot(&test_snapshot(t), false)
            .unwrap();
        let (snapshot, events) = take_sample(
            &state,
            &mut Oom(FakeCollector(test_snapshot(t + 2000))),
            ProcessScan::Skip,
        );
        assert!(snapshot.active_alerts.is_empty());
        assert_eq!(events.len(), 1);
        let disk = Storage::open(&dir.join("test.db"), 2, 7).unwrap();
        assert_eq!(disk.query_history("15m", t + 2000).unwrap().points.len(), 2);
        assert_eq!(disk.query_events(5).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }
}
