mod alerts;
mod collector;
mod config;
mod model;
mod server;
mod storage;

use alerts::AlertEngine;
use clap::{Parser, Subcommand};
use config::{AgentConfig, default_config_path, resolve_bind_addresses};
use model::StreamMessage;
use server::{AppState, BroadcastEvent};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use storage::Storage;
use tokio::sync::{Mutex, RwLock, broadcast};
use tracing::{error, info, warn};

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
            let mut cfg = AgentConfig::load_or_create(&cfg_path).unwrap_or_default();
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
            let _ = col.collect(true);
            std::thread::sleep(Duration::from_millis(500));
            let res = col.collect(true);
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
    if let Ok(Some(reboot_ev)) = storage.check_boot_and_record_startup(&boot_id, now_ms) {
        warn!(detail = %reboot_ev.detail, "detected unexpected reboot since last run");
    }

    // Prime initial counters so first published tick has valid deltas
    let _ = platform_collector.collect(false);

    let (tx, _) = broadcast::channel::<BroadcastEvent>(64);
    let bind_addrs = resolve_bind_addresses(&cfg.bind);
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
        sse_slots: AppState::new_sse_semaphore(),
        started_at: Instant::now(),
        last_snapshot_req_ms: AtomicU64::new(0),
    });

    // Background telemetry sampler loop
    let sampler_state = state.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let collector = Arc::new(std::sync::Mutex::new(platform_collector));

        loop {
            ticker.tick().await;
            let collect_net_procs = should_collect_net_procs(
                sampler_state.tx.receiver_count() > 0,
                sampler_state.last_snapshot_req_ms.load(Ordering::Relaxed),
                sampler_state.monotonic_ms(),
                interval_secs,
            );

            let col_clone = collector.clone();
            let result = tokio::task::spawn_blocking(move || {
                let mut guard = col_clone.lock().unwrap();
                guard.collect(collect_net_procs)
            })
            .await;

            let Ok(mut collected) = result else {
                continue;
            };

            let (active_alerts, new_events) = {
                let mut engine = sampler_state.alert_engine.lock().await;
                engine.evaluate(
                    &collected.snapshot,
                    &collected.oom_events,
                    &sampler_state.storage,
                )
            };
            collected.snapshot.active_alerts = active_alerts;

            let snapshot = Arc::new(collected.snapshot);
            publish_snapshot(&sampler_state, snapshot, new_events).await;
        }
    });

    let mut listeners = Vec::new();
    for addr in &bind_addrs {
        match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => {
                info!(
                    bind = %addr,
                    tailscale_only = tailscale_only,
                    auth = auth_mode,
                    version = env!("CARGO_PKG_VERSION"),
                    "fleetd listening"
                );
                listeners.push(l);
            }
            Err(e) => {
                warn!(bind = %addr, error = %e, "failed binding address");
            }
        }
    }

    if listeners.is_empty() {
        return Err(format!("failed binding any address from {bind_addrs:?}"));
    }

    let (shutdown_tx, _) = broadcast::channel::<()>(1);
    let mut handles = Vec::new();
    for listener in listeners {
        let app = server::router(state.clone());
        let mut rx = shutdown_tx.subscribe();
        handles.push(tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                let _ = rx.recv().await;
            })
            .await
            .map_err(|e| format!("server error: {e}"))
        }));
    }

    shutdown_signal(parent_pid).await;
    let _ = shutdown_tx.send(());
    let _ = tokio::time::timeout(Duration::from_millis(300), async {
        for h in handles {
            let _ = h.await;
        }
    })
    .await;

    storage.mark_clean_shutdown();
    info!("fleetd shut down cleanly");
    Ok(())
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
/// Active SSE subscribers always enable collection; HTTP `/v1/snapshot` pollers keep it active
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

/// Persists a snapshot, updates `latest_snapshot`, and then broadcasts to SSE subscribers so
/// any client receiving a broadcast or connecting concurrently sees consistent ordering.
async fn publish_snapshot(
    state: &Arc<AppState>,
    snapshot: Arc<model::HostSnapshot>,
    new_events: Vec<model::FleetEvent>,
) {
    let storage = state.storage.clone();
    let persist_snap = Arc::clone(&snapshot);
    match tokio::task::spawn_blocking(move || storage.record_snapshot(&persist_snap)).await {
        Ok(Err(e)) => warn!(error = %e, "failed persisting telemetry snapshot"),
        Err(e) => warn!(error = %e, "snapshot persistence task failed"),
        Ok(Ok(())) => {}
    }

    {
        let mut latest = state.latest_snapshot.write().await;
        *latest = Some(Arc::clone(&snapshot));
    }

    if state.tx.receiver_count() > 0 {
        if let Some(ev) = BroadcastEvent::from_snapshot(&snapshot) {
            let _ = state.tx.send(ev);
        }
        for fleet_ev in new_events {
            if let Some(ev) = BroadcastEvent::from_message(&StreamMessage::Event {
                data: fleet_ev,
            }) {
                let _ = state.tx.send(ev);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[tokio::test]
    async fn publish_snapshot_updates_latest_before_broadcast() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-pub-test-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let db_path = dir.join("test.db");
        let cfg = AgentConfig {
            db_path: db_path.clone(),
            ..Default::default()
        };
        let storage = Arc::new(Storage::open(&db_path, 2, 7).expect("open storage"));
        let (tx, mut rx) = broadcast::channel::<BroadcastEvent>(8);
        let state = Arc::new(AppState {
            config: RwLock::new(cfg.clone()),
            config_path: dir.join("config.toml"),
            latest_snapshot: RwLock::new(None),
            storage,
            alert_engine: Mutex::new(AlertEngine::new(cfg.alerts)),
            tx,
            sse_slots: AppState::new_sse_semaphore(),
            started_at: Instant::now(),
            last_snapshot_req_ms: AtomicU64::new(0),
        });

        let snap = Arc::new(model::HostSnapshot {
            timestamp: 1_700_000_000_000,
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
        });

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
}
