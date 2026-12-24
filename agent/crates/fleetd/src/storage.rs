use crate::alerts::PendingEvent;
use crate::model::{
    AlertSeverity, EventKind, FleetEvent, HistoryPoint, HistoryResponse, HostSnapshot,
};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tracing::warn;

/// How often `last_seen_ms` is saved.
const HEARTBEAT_MS: i64 = 60_000;

// At the minimum one-second interval this retains five minutes through a write outage.
const MAX_PENDING: usize = 300;

pub struct Storage {
    /// Event IDs are unique only within one SQLite database.
    pub event_store_id: String,
    reader: Mutex<Connection>,
    week: Mutex<Option<(u64, i64, HistoryResponse)>>,
    revision: AtomicU64,
    failed: AtomicBool,
    dropped: AtomicU64,
    incomplete_shutdown: AtomicBool,
    conn: Mutex<Connection>,
    unsaved: Mutex<Vec<HistoryPoint>>,
    stopping: AtomicBool,
    raw_retention_ms: i64,
    rollup_retention_ms: i64,
    last_rollup_bucket: Mutex<i64>,
    last_prune_ms: Mutex<i64>,
}

impl Storage {
    pub fn open(
        path: &Path,
        raw_retention_hours: u64,
        rollup_retention_days: u64,
    ) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed creating db dir {}: {e}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .map_err(|e| format!("failed opening sqlite db {}: {e}", path.display()))?;

        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA temp_store = MEMORY;
            PRAGMA cache_size = -1024;
            PRAGMA busy_timeout = 600;

            CREATE TABLE IF NOT EXISTS meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS samples_raw (
                ts INTEGER PRIMARY KEY,
                cpu_pct REAL NOT NULL,
                mem_used_pct REAL NOT NULL,
                mem_pressure_pct REAL NOT NULL,
                swap_used_pct REAL NOT NULL,
                disk_primary_pct REAL NOT NULL,
                disk_read_bps INTEGER NOT NULL,
                disk_write_bps INTEGER NOT NULL,
                net_up_bps INTEGER NOT NULL,
                net_down_bps INTEGER NOT NULL,
                top_cpu_proc TEXT,
                top_mem_proc TEXT
            );

            CREATE TABLE IF NOT EXISTS samples_1m (
                bucket_ts INTEGER PRIMARY KEY,
                sample_count INTEGER NOT NULL,
                cpu_avg REAL NOT NULL,
                cpu_max REAL NOT NULL,
                mem_avg REAL NOT NULL,
                mem_max REAL NOT NULL,
                mem_pressure_max REAL NOT NULL,
                swap_max REAL NOT NULL,
                disk_primary_max REAL NOT NULL,
                disk_read_bps INTEGER NOT NULL,
                disk_write_bps INTEGER NOT NULL,
                net_up_bps INTEGER NOT NULL,
                net_down_bps INTEGER NOT NULL,
                top_cpu_proc TEXT,
                top_mem_proc TEXT
            );

            CREATE TABLE IF NOT EXISTS events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                ts INTEGER NOT NULL,
                kind TEXT NOT NULL,
                severity TEXT NOT NULL,
                metric TEXT,
                title TEXT NOT NULL,
                detail TEXT NOT NULL,
                process_name TEXT,
                process_pid INTEGER,
                value REAL
            );
            CREATE INDEX IF NOT EXISTS idx_events_ts ON events(ts DESC);
            ",
        )
        .map_err(|e| format!("failed initializing schema: {e}"))?;

        conn.execute(
            "INSERT OR IGNORE INTO meta(key,value) VALUES ('event_store_id', ?1)",
            params![format!("{:032x}", rand::random::<u128>())],
        )
        .map_err(|e| format!("failed initializing event store ID: {e}"))?;
        let event_store_id = conn
            .query_row(
                "SELECT value FROM meta WHERE key='event_store_id'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| format!("failed reading event store ID: {e}"))?;

        let reader = Connection::open(path).map_err(|e| e.to_string())?;
        reader
            .execute_batch("PRAGMA query_only=ON; PRAGMA cache_size=-512; PRAGMA busy_timeout=600;")
            .map_err(|e| e.to_string())?;
        let incomplete = conn
            .query_row("SELECT value FROM meta WHERE key='flush_failed'", [], |r| {
                r.get::<_, String>(0)
            })
            .optional()
            .map_err(|e| e.to_string())?
            .as_deref()
            == Some("1");
        Ok(Self {
            event_store_id,
            reader: Mutex::new(reader),
            week: Mutex::new(None),
            revision: AtomicU64::new(0),
            failed: AtomicBool::new(false),
            dropped: AtomicU64::new(0),
            incomplete_shutdown: AtomicBool::new(incomplete),
            conn: Mutex::new(conn),
            unsaved: Mutex::new(Vec::new()),
            stopping: AtomicBool::new(false),
            raw_retention_ms: (raw_retention_hours.max(1) as i64) * 3_600_000,
            rollup_retention_ms: (rollup_retention_days.max(1) as i64) * 86_400_000,
            last_rollup_bucket: Mutex::new(0),
            last_prune_ms: Mutex::new(0),
        })
    }

    /// Compare persisted boot_id with current boot_id. If changed and we had a recent
    /// heartbeat without clean shutdown, record an `UnexpectedReboot` forensics event.
    pub fn check_boot_and_record_startup(
        &self,
        boot_id: &str,
        now_ms: i64,
    ) -> Result<Option<FleetEvent>, String> {
        let mut writer = self.conn.lock().map_err(|e| e.to_string())?;
        let conn = writer.transaction().map_err(|e| e.to_string())?;
        let prev_boot: Option<String> = conn
            .query_row("SELECT value FROM meta WHERE key = 'boot_id'", [], |r| {
                r.get(0)
            })
            .optional()
            .map_err(|e| e.to_string())?;
        let prev_clean: Option<String> = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'clean_shutdown'",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let prev_seen: Option<i64> = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'last_seen_ms'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .and_then(|s| s.parse().ok());

        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('boot_id', ?1)",
            params![boot_id],
        )
        .map_err(|e| e.to_string())?;
        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('clean_shutdown', '0')",
            [],
        )
        .map_err(|e| e.to_string())?;
        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('last_seen_ms', ?1)",
            params![now_ms.to_string()],
        )
        .map_err(|e| e.to_string())?;

        if let Some(old_boot) = prev_boot {
            if old_boot != boot_id && prev_clean.as_deref() != Some("1") {
                // Find peak memory & top process from 5 minutes before last_seen up to the crash. The
                // last samples can be newer than last_seen by up to a heartbeat.
                let detail = if let Some(seen) = prev_seen {
                    let window_start = seen - 300_000;
                    let peak: Option<(f64, i64)> = conn
                        .query_row(
                            "SELECT mem_used_pct, ts FROM samples_raw WHERE ts BETWEEN ?1 AND ?2 ORDER BY mem_used_pct DESC LIMIT 1",
                            params![window_start, seen + HEARTBEAT_MS],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .ok();
                    if let Some((peak_mem, peak_ts)) = peak {
                        // The sample at the peak may not have looked at the processes. Name the
                        // top process of the last one that did, and say how much earlier it was.
                        let top_proc = conn
                            .query_row(
                                "SELECT top_mem_proc, ?2 - ts FROM samples_raw WHERE ts BETWEEN ?1 AND ?2 AND top_mem_proc IS NOT NULL ORDER BY ts DESC LIMIT 1",
                                params![window_start, peak_ts],
                                |r| {
                                    let (name, age_ms): (String, i64) = (r.get(0)?, r.get(1)?);
                                    Ok(match age_ms {
                                        0 => format!(" (top process: {name})"),
                                        _ => format!(
                                            " (top process {:.0} s earlier: {name})",
                                            age_ms as f64 / 1000.0
                                        ),
                                    })
                                },
                            )
                            .unwrap_or_default();
                        format!(
                            "System rebooted unexpectedly (previous boot ended cleanly=false). Peak RAM before crash: {peak_mem:.1}%{top_proc}"
                        )
                    } else {
                        "System rebooted unexpectedly since last fleetd heartbeat.".to_string()
                    }
                } else {
                    "System rebooted unexpectedly since last fleetd heartbeat.".to_string()
                };

                let ev = Self::insert_event_on(
                    &conn,
                    now_ms,
                    EventKind::UnexpectedReboot,
                    AlertSeverity::Critical,
                    Some("host"),
                    "Unexpected Reboot Detected",
                    &detail,
                    None,
                    None,
                    None,
                )?;
                conn.commit().map_err(|e| e.to_string())?;
                return Ok(Some(ev));
            }
        }

        conn.commit().map_err(|e| e.to_string())?;
        Ok(None)
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
    pub fn degraded(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
            || self.dropped() > 0
            || self.incomplete_shutdown.load(Ordering::Relaxed)
    }

    pub fn note_drop(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// The process stopped intentionally even if history could not be flushed.
    /// Keep a separate durable warning so this is not mistaken for a host crash.
    pub fn mark_clean_shutdown(&self, events_saved: bool) -> Result<(), String> {
        self.stopping.store(true, Ordering::Relaxed);
        let saved = self.save_samples();
        let incomplete = saved.is_err() || !events_saved || self.dropped() > 0;
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        conn.execute(
            "INSERT OR REPLACE INTO meta(key,value) VALUES ('clean_shutdown','1'),('flush_failed',?1)",
            [if incomplete { "1" } else { "0" }],
        ).map_err(|e| e.to_string())?;
        saved?;
        if incomplete {
            return Err("agent stopped with incomplete telemetry".into());
        }
        Ok(())
    }

    pub fn record_snapshot(&self, snap: &HostSnapshot, save_now: bool) -> Result<(), String> {
        {
            let mut queue = self.unsaved.lock().map_err(|e| e.to_string())?;
            if queue.len() == MAX_PENDING {
                queue.remove(0);
                self.note_drop();
                warn!("history queue full, dropped oldest point");
            }
            queue.push(snap.into());
            self.revision.fetch_add(1, Ordering::Relaxed);
        }
        if save_now || self.stopping.load(Ordering::Relaxed) {
            self.save_samples()
        } else {
            Ok(())
        }
    }

    pub fn save_samples(&self) -> Result<(), String> {
        self.save_with_events(&mut [])
    }

    pub fn save_with_events(&self, events: &mut [PendingEvent]) -> Result<(), String> {
        let saved = self.commit_pending(events);
        self.failed.store(saved.is_err(), Ordering::Relaxed);
        saved
    }

    fn commit_pending(&self, events: &mut [PendingEvent]) -> Result<(), String> {
        let mut samples = self.unsaved.lock().map_err(|e| e.to_string())?;
        if samples.is_empty() && events.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().map_err(|e| e.to_string())?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| format!("failed starting snapshot tx: {e}"))?;
        for pending in events {
            let ev = &mut pending.event;
            ev.id = Self::insert_event_on(
                &tx,
                ev.timestamp,
                ev.kind,
                ev.severity,
                ev.metric.as_deref(),
                &ev.title,
                &ev.detail,
                ev.process_name.as_deref(),
                ev.process_pid,
                ev.value,
            )?
            .id;
        }
        if let Some(latest) = samples.last() {
            let mut last_bucket = self.last_rollup_bucket.lock().map_err(|e| e.to_string())?;
            let mut last_prune = self.last_prune_ms.lock().map_err(|e| e.to_string())?;
            let mut newest_bucket = *last_bucket;
            let heartbeat = latest.timestamp;
            let should_prune = heartbeat - *last_prune >= HEARTBEAT_MS;

            for sample in samples.iter() {
                let mut stmt = tx
                    .prepare_cached(
                        "INSERT INTO samples_raw (
                            ts, cpu_pct, mem_used_pct, mem_pressure_pct, swap_used_pct,
                            disk_primary_pct, disk_read_bps, disk_write_bps,
                            net_up_bps, net_down_bps, top_cpu_proc, top_mem_proc
                        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12) ON CONFLICT(ts) DO NOTHING",
                    )
                    .map_err(|e| format!("failed preparing raw sample insert: {e}"))?;
                let inserted = stmt
                    .execute(params![
                        sample.timestamp,
                        sample.cpu_pct,
                        sample.mem_used_pct,
                        sample.mem_pressure_pct,
                        sample.swap_used_pct,
                        sample.disk_primary_pct,
                        sample.disk_read_bps as i64,
                        sample.disk_write_bps as i64,
                        sample.net_up_bps as i64,
                        sample.net_down_bps as i64,
                        sample.top_cpu_proc,
                        sample.top_mem_proc,
                    ])
                    .map_err(|e| format!("failed inserting raw sample: {e}"))?;

                if inserted == 0 {
                    continue;
                }

                // Update 1-minute rollup bucket incrementally. A sample that did not look at the
                // processes has no names, so the bucket keeps the ones it has.
                let bucket_ts = (sample.timestamp / 60_000) * 60_000;
                if bucket_ts < newest_bucket {
                    continue;
                }
                newest_bucket = bucket_ts;
                let mut stmt = tx
                    .prepare_cached(
                        "INSERT INTO samples_1m (
                            bucket_ts, sample_count, cpu_avg, cpu_max, mem_avg, mem_max,
                            mem_pressure_max, swap_max, disk_primary_max,
                            disk_read_bps, disk_write_bps, net_up_bps, net_down_bps,
                            top_cpu_proc, top_mem_proc
                        ) VALUES (?1, 1, ?2, ?2, ?3, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                        ON CONFLICT(bucket_ts) DO UPDATE SET
                            cpu_avg = ((cpu_avg * sample_count) + excluded.cpu_avg) / (sample_count + 1),
                            cpu_max = MAX(cpu_max, excluded.cpu_max),
                            mem_avg = ((mem_avg * sample_count) + excluded.mem_avg) / (sample_count + 1),
                            mem_max = MAX(mem_max, excluded.mem_max),
                            mem_pressure_max = MAX(mem_pressure_max, excluded.mem_pressure_max),
                            swap_max = MAX(swap_max, excluded.swap_max),
                            disk_primary_max = MAX(disk_primary_max, excluded.disk_primary_max),
                            disk_read_bps = ((disk_read_bps * sample_count) + excluded.disk_read_bps) / (sample_count + 1),
                            disk_write_bps = ((disk_write_bps * sample_count) + excluded.disk_write_bps) / (sample_count + 1),
                            net_up_bps = ((net_up_bps * sample_count) + excluded.net_up_bps) / (sample_count + 1),
                            net_down_bps = ((net_down_bps * sample_count) + excluded.net_down_bps) / (sample_count + 1),
                            top_cpu_proc = COALESCE(CASE WHEN excluded.cpu_max >= cpu_max THEN excluded.top_cpu_proc END, top_cpu_proc, excluded.top_cpu_proc),
                            top_mem_proc = COALESCE(CASE WHEN excluded.mem_max >= mem_max THEN excluded.top_mem_proc END, top_mem_proc, excluded.top_mem_proc),
                            sample_count = sample_count + 1",
                    )
                    .map_err(|e| format!("failed preparing 1m rollup upsert: {e}"))?;
                stmt.execute(params![
                    bucket_ts,
                    sample.cpu_pct,
                    sample.mem_used_pct,
                    sample.mem_pressure_pct,
                    sample.swap_used_pct,
                    sample.disk_primary_pct,
                    sample.disk_read_bps as i64,
                    sample.disk_write_bps as i64,
                    sample.net_up_bps as i64,
                    sample.net_down_bps as i64,
                    sample.top_cpu_proc,
                    sample.top_mem_proc,
                ])
                .map_err(|e| format!("failed upserting 1m rollup: {e}"))?;
            }

            // Periodic heartbeat + retention prune (every 60s)
            if should_prune {
                let raw_cutoff = latest.timestamp - self.raw_retention_ms;
                let rollup_cutoff = latest.timestamp - self.rollup_retention_ms;
                tx.execute(
                    "INSERT OR REPLACE INTO meta (key, value) VALUES ('last_seen_ms', ?1)",
                    [latest.timestamp.to_string()],
                )
                .map_err(|e| e.to_string())?;
                for (sql, cutoff) in [
                    ("DELETE FROM samples_raw WHERE ts < ?1", raw_cutoff),
                    ("DELETE FROM samples_1m WHERE bucket_ts < ?1", rollup_cutoff),
                    ("DELETE FROM events WHERE ts < ?1", rollup_cutoff),
                ] {
                    tx.execute(sql, [cutoff]).map_err(|e| e.to_string())?;
                }
            }

            tx.commit()
                .map_err(|e| format!("failed committing snapshot tx: {e}"))?;

            samples.clear();
            *last_bucket = newest_bucket;
            if should_prune {
                *last_prune = heartbeat;
            }
        } else {
            tx.commit().map_err(|e| e.to_string())?;
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_event_on(
        conn: &Connection,
        ts: i64,
        kind: EventKind,
        severity: AlertSeverity,
        metric: Option<&str>,
        title: &str,
        detail: &str,
        process_name: Option<&str>,
        process_pid: Option<u32>,
        value: Option<f64>,
    ) -> Result<FleetEvent, String> {
        let kind_str = serde_json::to_string(&kind)
            .unwrap_or_else(|_| "\"alert_triggered\"".to_string())
            .trim_matches('"')
            .to_string();
        let sev_str = serde_json::to_string(&severity)
            .unwrap_or_else(|_| "\"warning\"".to_string())
            .trim_matches('"')
            .to_string();

        conn.execute(
            "INSERT INTO events (ts, kind, severity, metric, title, detail, process_name, process_pid, value)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                ts,
                kind_str,
                sev_str,
                metric,
                title,
                detail,
                process_name,
                process_pid.map(|p| p as i64),
                value,
            ],
        )
        .map_err(|e| format!("failed inserting event: {e}"))?;
        let id = conn.last_insert_rowid();

        Ok(FleetEvent {
            id,
            timestamp: ts,
            kind,
            severity,
            metric: metric.map(String::from),
            title: title.to_string(),
            detail: detail.to_string(),
            process_name: process_name.map(String::from),
            process_pid,
            value,
        })
    }

    pub fn query_history(&self, window: &str, now_ms: i64) -> Result<HistoryResponse, String> {
        let (duration_ms, raw) = match window {
            "15m" => (900_000, true),
            "6h" => (6 * 3_600_000, false),
            "24h" => (86_400_000, false),
            "7d" => (7 * 86_400_000, false),
            _ => (3_600_000, true),
        };
        let since = now_ms - duration_ms;
        let mut reader = self.reader.lock().map_err(|e| e.to_string())?;
        // A single reader serializes identical simultaneous week requests. Cache only the
        // downsampled result and expire on the next sample or window boundary.
        let cache_key = (
            self.revision.load(Ordering::Relaxed),
            since.div_euclid(60_000),
        );
        if window == "7d"
            && let Some((revision, minute, result)) =
                self.week.lock().map_err(|e| e.to_string())?.as_ref()
            && (*revision, *minute) == cache_key
        {
            return Ok(result.clone());
        }

        // Pin a WAL snapshot before releasing the queue. A concurrent commit can then
        // neither hide points nor make us count the pending batch twice.
        let (tx, pending) = {
            let queue = self.unsaved.lock().map_err(|e| e.to_string())?;
            let tx = reader.transaction().map_err(|e| e.to_string())?;
            tx.query_row("SELECT count(*) FROM meta", [], |_| Ok(()))
                .map_err(|e| e.to_string())?;
            (tx, queue.clone())
        };
        let sql = if raw {
            "SELECT ts, cpu_pct, cpu_pct, mem_used_pct, mem_used_pct, mem_pressure_pct, swap_used_pct,
                    disk_primary_pct, disk_read_bps, disk_write_bps, net_up_bps, net_down_bps,
                    top_cpu_proc, top_mem_proc, 1 FROM samples_raw WHERE ts >= ?1 ORDER BY ts"
        } else {
            "SELECT bucket_ts, cpu_avg, cpu_max, mem_avg, mem_max, mem_pressure_max, swap_max,
                    disk_primary_max, disk_read_bps, disk_write_bps, net_up_bps, net_down_bps,
                    top_cpu_proc, top_mem_proc, sample_count FROM samples_1m
                    WHERE bucket_ts >= ?1 ORDER BY bucket_ts"
        };
        let mut points = Vec::new();
        let mut count = 0;
        {
            let mut stmt = tx.prepare_cached(sql).map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([since], |r| {
                    Ok((
                        HistoryPoint {
                            timestamp: r.get(0)?,
                            cpu_pct: r.get(1)?,
                            cpu_max_pct: r.get(2)?,
                            mem_used_pct: r.get(3)?,
                            mem_max_pct: r.get(4)?,
                            mem_pressure_pct: r.get(5)?,
                            swap_used_pct: r.get(6)?,
                            disk_primary_pct: r.get(7)?,
                            disk_read_bps: r.get::<_, i64>(8)?.max(0) as u64,
                            disk_write_bps: r.get::<_, i64>(9)?.max(0) as u64,
                            net_up_bps: r.get::<_, i64>(10)?.max(0) as u64,
                            net_down_bps: r.get::<_, i64>(11)?.max(0) as u64,
                            top_cpu_proc: r.get(12)?,
                            top_mem_proc: r.get(13)?,
                        },
                        r.get::<_, i64>(14)? as u64,
                    ))
                })
                .map_err(|e| e.to_string())?;
            for row in rows {
                let (point, n) = row.map_err(|e| e.to_string())?;
                count = n;
                points.push(point);
            }
        }
        let mut seen = std::collections::HashSet::new();
        let mut exists = tx
            .prepare_cached("SELECT 1 FROM samples_raw WHERE ts=?1")
            .map_err(|e| e.to_string())?;
        for mut p in pending {
            if p.timestamp < since
                || !seen.insert(p.timestamp)
                || exists.exists([p.timestamp]).map_err(|e| e.to_string())?
            {
                continue;
            }
            if raw {
                points.push(p);
            } else {
                p.timestamp = p.timestamp / 60_000 * 60_000;
                if p.timestamp < since {
                    continue;
                }
                if let Some(last) = points.last_mut() {
                    if p.timestamp < last.timestamp {
                        continue;
                    }
                    if p.timestamp == last.timestamp {
                        merge_minute(last, count, &p);
                        count += 1;
                        continue;
                    }
                }
                points.push(p);
                count = 1;
            }
        }
        if raw {
            points.sort_by_key(|p| p.timestamp);
        }
        if points.len() > 240 {
            points = downsample_points(&points, 240);
        }
        let mut gaps: Vec<_> = points
            .windows(2)
            .map(|p| p[1].timestamp - p[0].timestamp)
            .collect();
        let resolution_secs = if gaps.is_empty() {
            if raw { 2 } else { 60 }
        } else {
            let mid = gaps.len() / 2;
            ((*gaps.select_nth_unstable(mid).1 as u64 + 500) / 1000).max(1)
        };
        let result = HistoryResponse {
            window: window.to_string(),
            resolution_secs,
            points,
        };
        if window == "7d" {
            *self.week.lock().map_err(|e| e.to_string())? =
                Some((cache_key.0, cache_key.1, result.clone()));
        }
        Ok(result)
    }

    pub fn query_events(&self, limit: usize) -> Result<Vec<FleetEvent>, String> {
        let conn = self.reader.lock().map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare_cached(
                "SELECT id, ts, kind, severity, metric, title, detail, process_name, process_pid, value
                 FROM events ORDER BY ts DESC, id DESC LIMIT ?1",
            )
            .map_err(|e| e.to_string())?;

        let rows = stmt
            .query_map(params![limit.min(500) as i64], |r| {
                let kind_s: String = r.get(2)?;
                let sev_s: String = r.get(3)?;
                let kind = serde_json::from_str(&format!("\"{kind_s}\""))
                    .unwrap_or(EventKind::AlertTriggered);
                let severity = serde_json::from_str(&format!("\"{sev_s}\""))
                    .unwrap_or(AlertSeverity::Warning);
                Ok(FleetEvent {
                    id: r.get(0)?,
                    timestamp: r.get(1)?,
                    kind,
                    severity,
                    metric: r.get(4)?,
                    title: r.get(5)?,
                    detail: r.get(6)?,
                    process_name: r.get(7)?,
                    process_pid: r.get::<_, Option<i64>>(8)?.map(|p| p as u32),
                    value: r.get(9)?,
                })
            })
            .map_err(|e| e.to_string())?;

        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| e.to_string())
    }
}

/// Match the incremental SQLite upsert, including integer rounding and peak attribution.
fn merge_minute(b: &mut HistoryPoint, n: u64, p: &HistoryPoint) {
    let mean = |a: f64, v: f64| (a * n as f64 + v) / (n + 1) as f64;
    let rate = |a: u64, v: u64| ((a as u128 * n as u128 + v as u128) / (n + 1) as u128) as u64;
    if (p.cpu_pct >= b.cpu_max_pct || b.top_cpu_proc.is_none()) && p.top_cpu_proc.is_some() {
        b.top_cpu_proc.clone_from(&p.top_cpu_proc);
    }
    if (p.mem_used_pct >= b.mem_max_pct || b.top_mem_proc.is_none()) && p.top_mem_proc.is_some() {
        b.top_mem_proc.clone_from(&p.top_mem_proc);
    }
    b.cpu_pct = mean(b.cpu_pct, p.cpu_pct);
    b.cpu_max_pct = b.cpu_max_pct.max(p.cpu_pct);
    b.mem_used_pct = mean(b.mem_used_pct, p.mem_used_pct);
    b.mem_max_pct = b.mem_max_pct.max(p.mem_used_pct);
    b.mem_pressure_pct = b.mem_pressure_pct.max(p.mem_pressure_pct);
    b.swap_used_pct = b.swap_used_pct.max(p.swap_used_pct);
    b.disk_primary_pct = b.disk_primary_pct.max(p.disk_primary_pct);
    b.disk_read_bps = rate(b.disk_read_bps, p.disk_read_bps);
    b.disk_write_bps = rate(b.disk_write_bps, p.disk_write_bps);
    b.net_up_bps = rate(b.net_up_bps, p.net_up_bps);
    b.net_down_bps = rate(b.net_down_bps, p.net_down_bps);
}

fn downsample_points(points: &[HistoryPoint], target: usize) -> Vec<HistoryPoint> {
    if points.len() <= target || target == 0 {
        return points.to_vec();
    }
    let chunk_size = (points.len() as f64 / target as f64).ceil() as usize;
    points
        .chunks(chunk_size.max(1))
        .map(|chunk| {
            let n = chunk.len() as f64;
            let last = &chunk[chunk.len() - 1];
            let peak_cpu_pt = chunk
                .iter()
                .max_by(|a, b| a.cpu_max_pct.total_cmp(&b.cpu_max_pct))
                .unwrap_or(last);
            let peak_mem_pt = chunk
                .iter()
                .max_by(|a, b| a.mem_max_pct.total_cmp(&b.mem_max_pct))
                .unwrap_or(last);
            HistoryPoint {
                timestamp: last.timestamp,
                cpu_pct: chunk.iter().map(|p| p.cpu_pct).sum::<f64>() / n,
                cpu_max_pct: peak_cpu_pt.cpu_max_pct,
                mem_used_pct: chunk.iter().map(|p| p.mem_used_pct).sum::<f64>() / n,
                mem_max_pct: peak_mem_pt.mem_max_pct,
                mem_pressure_pct: chunk
                    .iter()
                    .map(|p| p.mem_pressure_pct)
                    .fold(0.0, f64::max),
                swap_used_pct: chunk.iter().map(|p| p.swap_used_pct).fold(0.0, f64::max),
                disk_primary_pct: chunk
                    .iter()
                    .map(|p| p.disk_primary_pct)
                    .fold(0.0, f64::max),
                disk_read_bps: (chunk.iter().map(|p| p.disk_read_bps as u128).sum::<u128>()
                    / chunk.len() as u128) as u64,
                disk_write_bps: (chunk.iter().map(|p| p.disk_write_bps as u128).sum::<u128>()
                    / chunk.len() as u128) as u64,
                net_up_bps: (chunk.iter().map(|p| p.net_up_bps as u128).sum::<u128>()
                    / chunk.len() as u128) as u64,
                net_down_bps: (chunk.iter().map(|p| p.net_down_bps as u128).sum::<u128>()
                    / chunk.len() as u128) as u64,
                top_cpu_proc: peak_cpu_pt.top_cpu_proc.clone(),
                top_mem_proc: peak_mem_pt.top_mem_proc.clone(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;

    fn sample_snapshot(ts: i64, cpu: f64, mem: f64) -> HostSnapshot {
        HostSnapshot {
            timestamp: ts,
            host: HostInfo {
                hostname: "test-box".into(),
                os: OsKind::Linux,
                os_version: "Debian 12".into(),
                arch: "x86_64".into(),
                uptime_secs: 100,
                boot_id: "boot-1".into(),
                cpu_model: "Test CPU".into(),
            },
            cpu: CpuMetrics {
                total_pct: cpu,
                user_pct: cpu,
                system_pct: 0.0,
                iowait_pct: 0.0,
                idle_pct: 100.0 - cpu,
                load_avg: [1.0, 1.0, 1.0],
                cores: vec![],
                top_processes: vec![ProcessCpu {
                    pid: 10,
                    name: "agent".into(),
                    user: "jeff".into(),
                    cpu_pct: cpu,
                    memory_bytes: 1024,
                }],
            },
            memory: MemoryMetrics {
                total_bytes: 1000,
                used_bytes: (mem * 10.0) as u64,
                used_pct: mem,
                app_bytes: (mem * 10.0) as u64,
                wired_bytes: 0,
                compressed_bytes: 0,
                cached_bytes: 0,
                free_bytes: 1000 - (mem * 10.0) as u64,
                swap_used_bytes: 0,
                swap_total_bytes: 0,
                pressure_level: PressureLevel::Normal,
                pressure_pct: mem,
                psi_some_avg10: None,
                psi_full_avg10: None,
                top_processes: vec![ProcessMemory {
                    pid: 10,
                    name: "leaky-worker".into(),
                    user: "jeff".into(),
                    memory_bytes: 900,
                    oom_score: Some(850),
                }],
            },
            disks: DiskMetrics {
                primary_used_pct: 55.0,
                total_read_bps: 100,
                total_write_bps: 200,
                volumes: vec![],
                top_processes: vec![],
            },
            network: NetworkMetrics {
                upload_bps: 300,
                download_bps: 400,
                interfaces: vec![],
                top_processes: vec![],
            },
            active_alerts: vec![],
            storage_degraded: false,
            processes_scanned: true,
        }
    }

    #[test]
    fn records_history_and_detects_unexpected_reboot() {
        let dir = std::env::temp_dir().join(format!("fleetd-test-{}", uuid::Uuid::new_v4()));
        let db = dir.join("test.db");
        let st = Storage::open(&db, 2, 7).expect("open db");

        let t0 = 1_700_000_000_000_i64;
        assert!(st.check_boot_and_record_startup("boot-1", t0).unwrap().is_none());
        st.record_snapshot(&sample_snapshot(t0 + 2_000, 40.0, 96.5), true).unwrap();
        st.record_snapshot(&sample_snapshot(t0 + 4_000, 50.0, 98.2), true).unwrap();

        let hist = st.query_history("1h", t0 + 5_000).unwrap();
        assert_eq!(hist.points.len(), 2);
        assert_eq!(hist.points[1].top_mem_proc.as_deref(), Some("leaky-worker"));

        // Simulate crash (no mark_clean_shutdown) + new boot_id
        let reboot_ev = st
            .check_boot_and_record_startup("boot-2", t0 + 30_000)
            .unwrap()
            .expect("should detect unexpected reboot");
        assert_eq!(reboot_ev.kind, EventKind::UnexpectedReboot);
        // The peak came after the last heartbeat, which is only saved once a minute.
        assert!(
            reboot_ev.detail.contains("98.2% (top process: leaky-worker)"),
            "{}",
            reboot_ev.detail
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn samples_are_saved_in_batches_unless_they_must_not_wait() {
        let dir = std::env::temp_dir().join(format!("fleetd-test-{}", uuid::Uuid::new_v4()));
        let db = dir.join("test.db");
        let st = Storage::open(&db, 2, 7).expect("open db");
        // Another connection only sees what a crash would leave behind.
        let disk = Connection::open(&db).unwrap();
        let saved = || -> i64 {
            disk.query_row("SELECT COUNT(*) FROM samples_raw", [], |r| r.get(0)).unwrap()
        };

        let t0 = 28_333_334 * 60_000_i64; // start of a minute
        for (offset_ms, cpu, save_now, expected) in [
            (0, 10.0, false, 0),
            (2_000, 20.0, false, 0),
            (4_000, 30.0, true, 3), // memory is high
            (6_000, 40.0, false, 3),
            (-20_000, 90.0, false, 3), // the clock was set back
        ] {
            st.record_snapshot(&sample_snapshot(t0 + offset_ms, cpu, 50.0), save_now).unwrap();
            assert_eq!(saved(), expected, "at +{offset_ms} ms");
        }
        st.save_samples().unwrap();
        assert_eq!(saved(), 5);

        st.record_snapshot(&sample_snapshot(t0 + 8_000, 50.0, 50.0), false).unwrap();
        let history = |window| st.query_history(window, t0 + 10_000).unwrap().points;
        assert_eq!(history("15m").len(), 6, "a query also finds the sample that was not saved yet");
        let minutes: Vec<_> = history("6h").iter().map(|p| (p.timestamp, p.cpu_pct)).collect();
        assert_eq!(minutes, [(t0, 30.0)], "each sample counts once, and never for an earlier minute");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn process_names_only_count_for_the_moment_they_were_looked_up() {
        let dir = std::env::temp_dir().join(format!("fleetd-test-{}", uuid::Uuid::new_v4()));
        let st = Storage::open(&dir.join("test.db"), 2, 7).expect("open db");

        let t0 = 28_333_334 * 60_000_i64; // start of a minute
        st.check_boot_and_record_startup("boot-1", t0).unwrap();
        // The samples that did not look at the processes repeat the last list.
        for (offset_ms, pct, top, scanned) in [
            (0, 40.0, "first", true),
            (2_000, 50.0, "before", true),
            (8_000, 80.0, "before", false), // the peak
            (12_000, 60.0, "after", true),
            (60_000, 50.0, "after", false), // next minute
            (62_000, 40.0, "last", true),
        ] {
            let mut snap = sample_snapshot(t0 + offset_ms, pct, pct);
            snap.cpu.top_processes[0].name = top.into();
            snap.memory.top_processes[0].name = top.into();
            snap.processes_scanned = scanned;
            st.record_snapshot(&snap, false).unwrap();
        }

        let names = |window| {
            let points = st.query_history(window, t0 + 64_000).unwrap().points;
            points.into_iter().map(|p| (p.top_cpu_proc, p.top_mem_proc)).collect::<Vec<_>>()
        };
        let both = |name: &str| (Some(name.to_string()), Some(name.to_string()));
        let none = (None, None);
        assert_eq!(
            names("1h"),
            [both("first"), both("before"), none.clone(), both("after"), none, both("last")]
        );
        assert_eq!(names("6h"), [both("before"), both("last")], "one name per minute");

        st.save_samples().unwrap();
        let reboot = st
            .check_boot_and_record_startup("boot-2", t0 + 90_000)
            .unwrap()
            .unwrap();
        assert!(
            reboot.detail.ends_with("80.0% (top process 6 s earlier: before)"),
            "{}",
            reboot.detail
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_transactions_retain_the_batch_and_reads_never_flush_it() {
        let dir = std::env::temp_dir().join(format!("fleetd-test-{}", uuid::Uuid::new_v4()));
        let path = dir.join("test.db");
        let st = Storage::open(&path, 2, 7).unwrap();
        let other = Connection::open(&path).unwrap();
        let t = 1_700_000_000_000;
        for i in 0..4 {
            st.record_snapshot(&sample_snapshot(t + i * 2000, (i * 10) as f64, 42.), false)
                .unwrap();
        }
        let count = || {
            other
                .query_row("SELECT count(*) FROM samples_raw", [], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap()
        };
        let verify = || {
            assert!(st.degraded());
            assert_eq!(st.query_history("15m", t + 8000).unwrap().points.len(), 4);
            assert_eq!(
                st.query_history("6h", t + 8000).unwrap().points[0].cpu_pct,
                15.
            );
            assert_eq!(count(), 0);
        };
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(
            st.save_samples()
                .unwrap_err()
                .contains("failed starting snapshot tx")
        );
        verify();
        other
            .execute_batch(
                "ROLLBACK;
            CREATE TRIGGER fail BEFORE INSERT ON samples_raw WHEN NEW.cpu_pct=20
            BEGIN SELECT RAISE(ABORT,'middle insert'); END;",
            )
            .unwrap();
        assert!(st.save_samples().unwrap_err().contains("middle insert"));
        verify();
        other.execute_batch("DROP TRIGGER fail").unwrap();
        st.conn.lock().unwrap().execute_batch("PRAGMA foreign_keys=ON;
            CREATE TABLE invalid(id INTEGER REFERENCES events(id) DEFERRABLE INITIALLY DEFERRED);
            CREATE TRIGGER fail AFTER INSERT ON samples_raw BEGIN INSERT INTO invalid VALUES(99); END;").unwrap();
        assert!(st.save_samples().unwrap_err().contains("committing"));
        verify();
        other.execute_batch("DROP TRIGGER fail").unwrap();
        st.save_samples().unwrap();
        st.save_samples().unwrap();
        assert!(!st.degraded());
        assert_eq!(count(), 4);
        assert_eq!(
            other
                .query_row("select sum(sample_count) from samples_1m", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            4
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn week_cache_tracks_pending_peaks_and_actual_spacing() {
        let dir = std::env::temp_dir().join(format!("fleetd-test-{}", uuid::Uuid::new_v4()));
        let st = Storage::open(&dir.join("test.db"), 2, 7).unwrap();
        let start = 1_700_000_040_000;
        for i in 0..250 {
            st.record_snapshot(&sample_snapshot(start + i * 60_000, 10., 50.), false)
                .unwrap();
        }
        st.save_samples().unwrap();
        let now = start + 249 * 60_000 + 2_000;
        let old = st.query_history("7d", now).unwrap();
        assert_eq!(old.resolution_secs, 120);
        let mut peak = sample_snapshot(now, 98., 88.);
        peak.cpu.top_processes[0].name = "peak".into();
        st.record_snapshot(&peak, false).unwrap();
        let check = || {
            let recent = st.query_history("7d", now).unwrap();
            let point = recent.points.last().unwrap();
            assert_eq!(recent.points.len(), 125);
            assert_eq!(point.cpu_pct, 32.);
            assert_eq!(point.cpu_max_pct, 98.);
            assert_eq!(point.top_cpu_proc.as_deref(), Some("peak"));
        };
        check();
        st.save_samples().unwrap();
        *st.week.lock().unwrap() = None;
        check();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn queue_is_bounded_and_incomplete_stop_is_distinct_from_reboot() {
        let dir = std::env::temp_dir().join(format!("fleetd-test-{}", uuid::Uuid::new_v4()));
        let path = dir.join("test.db");
        let st = Storage::open(&path, 2, 7).unwrap();
        let t = 1_700_000_000_000;
        st.check_boot_and_record_startup("first", t).unwrap();
        for i in 0..=MAX_PENDING {
            st.record_snapshot(&sample_snapshot(t + i as i64 * 2000, 40., 42.), false)
                .unwrap();
        }
        assert_eq!(st.dropped(), 1);
        assert_eq!(st.unsaved.lock().unwrap().len(), MAX_PENDING);
        let live = st.query_history("15m", t + 601000).unwrap();
        assert_eq!(live.resolution_secs, 4);
        st.conn
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail BEFORE INSERT ON samples_raw
            BEGIN SELECT RAISE(ABORT,'no space'); END;",
            )
            .unwrap();
        assert!(
            st.mark_clean_shutdown(true)
                .unwrap_err()
                .contains("no space")
        );
        drop(st);
        let next = Storage::open(&path, 2, 7).unwrap();
        assert!(next.degraded());
        assert!(
            next.check_boot_and_record_startup("second", t + 700000)
                .unwrap()
                .is_none()
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
