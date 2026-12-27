// HexDB Core Background Tasks
// Periodic maintenance: flushing to SSTables, compaction, TTL sweeps, and
// vertex integrity checks. Each task stops when the shutdown channel fires.
//
// The heavy, deferrable work (flushing, compaction, TTL sweeps, file
// extraction and AI tagging, copying file content between hexes, scrubbing,
// vertex checks) runs on a runtime of its own whose threads have a lower OS
// priority (nice 10 on Linux, below normal on Windows). On a throttled CPU
// (a cloud VM's CPU quota, a shared vCPU), requests, discovery and
// replication then get the CPU first, so a hex busy catching up keeps
// answering instead of looking gone to its lattice. The work still gets
// about a tenth of a busy CPU and all of an idle one.

use crate::HexDBEngine;
use std::{future::Future, sync::Arc, time::Duration};
use tokio::sync::watch;
use tracing::{debug, error, warn};

/// Run a background task, and start it again (1 s later, doubling to 60 s
/// while it keeps panicking) if it panics, until the hex shuts down. `start`
/// makes a fresh copy of the task each time. A task that returns is done.
/// Restarts are counted in `/status` (`restarts.tasks`, see `crate::crashes`).
pub fn supervise<F, Fut>(name: impl Into<String>, shutdown_rx: watch::Receiver<()>, start: F)
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    supervise_on(&tokio::runtime::Handle::current(), name.into(), shutdown_rx, start);
}

/// [`supervise`], on the low-priority background runtime (see the module comment).
pub fn supervise_background<F, Fut>(name: impl Into<String>, shutdown_rx: watch::Receiver<()>, start: F)
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    supervise_on(&background(), name.into(), shutdown_rx, start);
}

/// Run `work` on the low-priority background runtime and wait for it: for
/// bulk work done on request, such as serving a catching-up replica its
/// snapshot pages, that mustn't crowd out `/health` and clients.
pub async fn in_background<F>(work: F) -> F::Output
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    match background().spawn(work).await {
        Ok(output) => output,
        Err(e) => match e.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(_) => panic!("background work was cancelled"),
        },
    }
}

/// The background runtime: half the CPUs (at least one) for work, a few
/// blocking threads each, every thread at a lower priority. Made on first use.
fn background() -> tokio::runtime::Handle {
    static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
            let workers = (cpus / 2).max(1);
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(workers)
                .max_blocking_threads((workers * 4).max(4))
                .thread_name("hexdb-background")
                .on_thread_start(lower_this_threads_priority)
                .enable_all()
                .build()
                .expect("the background runtime")
        })
        .handle()
        .clone()
}

/// Lower the calling thread's scheduling priority (Linux and Windows; on
/// macOS a nice value is per process, so it's left alone).
fn lower_this_threads_priority() {
    #[cfg(target_os = "linux")]
    // SAFETY: setpriority with PRIO_PROCESS and 0 changes only the calling thread on Linux.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 10);
    }
    #[cfg(windows)]
    // SAFETY: GetCurrentThread returns a pseudo-handle that's always valid for the calling thread.
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

fn supervise_on<F, Fut>(runtime: &tokio::runtime::Handle, name: String, shutdown_rx: watch::Receiver<()>, start: F)
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    runtime.spawn(async move {
        let mut delay = Duration::from_secs(1);
        loop {
            crate::crashes::task_started(&name);
            let started = std::time::Instant::now();
            let outcome = tokio::spawn(start()).await;
            let panic = match outcome {
                Ok(()) => break,
                Err(e) if e.is_cancelled() => break,
                Err(e) => {
                    let payload = e.into_panic();
                    payload.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| payload.downcast_ref::<String>().cloned()).unwrap_or_else(|| "(no message)".into())
                }
            };
            crate::crashes::task_panicked(&name, &panic);
            // Shutting down (or the sender is gone): don't restart.
            if shutdown_rx.has_changed().unwrap_or(true) {
                break;
            }
            if started.elapsed() > Duration::from_secs(300) {
                delay = Duration::from_secs(1);
            }
            error!("❌ The {} task panicked ({}); restarting it in {} s.", name, panic, delay.as_secs());
            let mut wait_rx = shutdown_rx.clone();
            tokio::select! {
                _ = wait_rx.changed() => break,
                _ = tokio::time::sleep(delay) => {}
            }
            delay = (delay * 2).min(Duration::from_secs(60));
            warn!("♻️  Restarting the {} task.", name);
        }
        crate::crashes::task_stopped(&name);
    });
}

/// Flush unflushed writes to SSTables every `interval`, or sooner when enough
/// data accumulates. Also keeps memory use within budget.
pub fn spawn_flush_task(engine: Arc<HexDBEngine>, interval: Duration, shutdown_rx: watch::Receiver<()>) {
    crate::tasks::supervise_background("flush", shutdown_rx.clone(), move || {
        let (engine, mut shutdown_rx) = (engine.clone(), shutdown_rx.clone());
        async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        debug!("🛑 Flush task is shutting down...");
                        break;
                    }
                    _ = tokio::time::sleep(interval) => {}
                    _ = engine.flush_needed().notified() => {}
                }
                if let Err(e) = engine.flush().await {
                    error!("❌ Flush failed: {:#}", e);
                }
                engine.enforce_memory_budget().await;
            }
        }
    });
}

/// Compact SSTables, and remove file content and vault tokens nothing references, every `interval`.
pub fn spawn_compaction_task(engine: Arc<HexDBEngine>, interval: Duration, shutdown_rx: watch::Receiver<()>) {
    crate::tasks::supervise_background("compaction", shutdown_rx.clone(), move || {
        let (engine, mut shutdown_rx) = (engine.clone(), shutdown_rx.clone());
        async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        debug!("🛑 SST compaction task is shutting down...");
                        break;
                    }
                    _ = tokio::time::sleep(interval) => {
                        if let Err(e) = engine.compact().await {
                            error!("❌ Compaction failed: {:#}", e);
                        }
                        if let Err(e) = engine.collect_file_garbage().await {
                            error!("❌ File garbage collection failed: {:#}", e);
                        }
                        if let Err(e) = engine.collect_vault_garbage().await {
                            error!("❌ Vault cleanup failed: {:#}", e);
                        }
                    }
                }
            }
        }
    });
}

/// On an Overseer, finish transactions across partitions that a failure left, every
/// `partitioning.prepare_timeout_ms` (see `crate::engine::coordinator`).
pub fn spawn_transaction_recovery_task(engine: Arc<HexDBEngine>, shutdown_rx: watch::Receiver<()>) {
    crate::tasks::supervise_background("transaction recovery", shutdown_rx.clone(), move || {
        let (engine, mut shutdown_rx) = (engine.clone(), shutdown_rx.clone());
        async move {
            let interval = engine.prepared.timeout().max(Duration::from_secs(1));
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    _ = tokio::time::sleep(interval) => {}
                }
                if engine.is_writable() {
                    engine.recover_cross_partition().await;
                }
            }
        }
    });
}

/// On partition 0's Overseer of a split lattice, take a cut every
/// `partitioning.cut_interval_ms` (see `crate::engine::cuts`).
pub fn spawn_cut_task(engine: Arc<HexDBEngine>, shutdown_rx: watch::Receiver<()>) {
    engine.set_shared();
    let every = engine.config.partitioning.cut_interval_ms;
    if every == 0 {
        return;
    }
    crate::tasks::supervise_background("cuts", shutdown_rx.clone(), move || {
        let (engine, mut shutdown_rx) = (engine.clone(), shutdown_rx.clone());
        async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    _ = tokio::time::sleep(Duration::from_millis(every)) => {}
                }
                if let Err(e) = engine.take_cut().await {
                    tracing::debug!("✂️ Taking a cut failed: {:#}", e);
                }
            }
        }
    });
}

/// On partition 0's Overseer, tell administrators about hexes that can form a partition
/// (see `HexDBEngine::notice_partition_candidates`), every 30 seconds.
pub fn spawn_partition_notice_task(engine: Arc<HexDBEngine>, shutdown_rx: watch::Receiver<()>) {
    if !engine.config.partitioning.enabled {
        return;
    }
    crate::tasks::supervise_background("partition notices", shutdown_rx.clone(), move || {
        let (engine, mut shutdown_rx) = (engine.clone(), shutdown_rx.clone());
        async move {
            let mut seen = std::collections::HashSet::new();
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                }
                if let Err(e) = engine.notice_partition_candidates(&mut seen).await {
                    tracing::debug!("🧩 Checking for hexes that can form a partition failed: {:#}", e);
                }
            }
        }
    });
}

/// Evict expired documents from memory every `interval`.
pub fn spawn_ttl_sweep_task(engine: Arc<HexDBEngine>, interval: Duration, shutdown_rx: watch::Receiver<()>) {
    crate::tasks::supervise_background("TTL sweep", shutdown_rx.clone(), move || {
        let (engine, mut shutdown_rx) = (engine.clone(), shutdown_rx.clone());
        async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        debug!("🛑 TTL sweep task is shutting down...");
                        break;
                    }
                    _ = tokio::time::sleep(interval) => {
                        engine.sweep_expired().await;
                    }
                }
            }
        }
    });
}

/// Ship base backups, WAL segments and file content for point-in-time restore
/// (see `engine::continuous`), on the Overseer while shipping is configured.
pub fn spawn_continuous_task(engine: Arc<HexDBEngine>, shutdown_rx: watch::Receiver<()>) {
    crate::tasks::supervise_background("continuous shipping", shutdown_rx.clone(), move || {
        let (engine, mut shutdown_rx) = (engine.clone(), shutdown_rx.clone());
        async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    _ = tokio::time::sleep(Duration::from_secs(5)) => engine.ship_continuous().await,
                }
            }
        }
    });
}

/// With a customer-managed key, asks the key service to unwrap the storage key every
/// `storage.key.check_minutes`. A definite refusal means the key was revoked: audit,
/// alert, and request a graceful stop on `stop_tx`. An unreachable key service is only
/// a warning.
pub fn spawn_key_check_task(engine: Arc<HexDBEngine>, stop_tx: Arc<watch::Sender<()>>, shutdown_rx: watch::Receiver<()>) {
    let key = engine.config.storage.key.clone();
    if !key.is_set() || key.check_minutes == 0 {
        return;
    }
    let service = match crate::kms::KeyService::for_key(&key) {
        Ok(service) => Arc::new(service),
        Err(e) => {
            error!("❌ The storage key check can't run: {:#}", e);
            return;
        }
    };
    // Tests check every few seconds instead of every few minutes.
    let every = std::env::var("HEXDB_DEBUG_KEY_CHECK_SECONDS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or_else(|| Duration::from_secs(key.check_minutes.saturating_mul(60)));
    supervise_background("storage key check", shutdown_rx.clone(), move || {
        let (engine, service, key, stop_tx, mut shutdown_rx) = (engine.clone(), service.clone(), key.clone(), stop_tx.clone(), shutdown_rx.clone());
        async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    _ = tokio::time::sleep(every) => {}
                }
                match service.unwrap(&key.wrapped).await {
                    Ok(_) => debug!("🔑 The key service still unwraps the storage key."),
                    Err(crate::kms::KmsError::Unreachable(m)) => warn!("⚠️ The key service can't be reached to check the storage key (the hex keeps running): {}", m),
                    Err(crate::kms::KmsError::Refused(m)) => {
                        let provider = key.provider().map(|p| p.label()).unwrap_or("The key service");
                        // Fence first: no request is served from here on, whatever the audit and alerts take.
                        crate::kms::refuse_key();
                        error!("❌ {} refused to unwrap the storage key: {}. Stopping: the hex won't start until the key is usable again.", provider, m);
                        let alert = crate::alerts::Alert::key_revoked(&engine, provider, &key.key_id, &m);
                        let record = async {
                            tokio::join!(
                                engine.audit("system", "storage.key_revoked", &engine.name, serde_json::json!({ "provider": key.provider, "key_id": key.key_id, "error": m })),
                                engine.send_alert(&alert, None)
                            )
                        };
                        if tokio::time::timeout(Duration::from_secs(15), record).await.is_err() {
                            warn!("⚠️ The audit entry or alert for the refused key took over 15 seconds; stopping without waiting.");
                        }
                        let _ = stop_tx.send(());
                        break;
                    }
                }
            }
        }
    });
}

/// Verify the audit trail's hash chain every hour on the hex that stores events, and raise
/// any new problem (see `crate::audit_chain`).
pub fn spawn_audit_verify_task(engine: Arc<HexDBEngine>, shutdown_rx: watch::Receiver<()>) {
    supervise_background("audit verification", shutdown_rx.clone(), move || {
        let (engine, mut shutdown_rx) = (engine.clone(), shutdown_rx.clone());
        async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    _ = tokio::time::sleep(crate::audit_chain::VERIFY_EVERY) => {}
                }
                if !engine.is_writable() {
                    continue;
                }
                if let Err(e) = engine.verify_audit_and_alert().await {
                    warn!("⚠️ Couldn't verify the audit trail: {:#}", e);
                }
            }
        }
    });
}

/// Prove this hex's newest backup restores, when a drill is due (see `crate::drill`).
pub fn spawn_drill_task(engine: Arc<HexDBEngine>, shutdown_rx: watch::Receiver<()>) {
    supervise_background("restore drill", shutdown_rx.clone(), move || {
        let (engine, mut shutdown_rx) = (engine.clone(), shutdown_rx.clone());
        async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    _ = tokio::time::sleep(crate::drill::CHECK_EVERY) => {}
                }
                if let Err(e) = engine.run_drill(false).await {
                    warn!("⚠️ The restore drill couldn't run: {:#}", e);
                }
                if let Err(e) = engine.run_history_drill(false).await {
                    warn!("⚠️ The history drill couldn't run: {:#}", e);
                }
            }
        }
    });
}

/// Ship new audit events to the write-once archive every 5 minutes, when it's configured
/// (see `crate::audit_archive`).
pub fn spawn_audit_archive_task(engine: Arc<HexDBEngine>, shutdown_rx: watch::Receiver<()>) {
    supervise_background("audit archive", shutdown_rx.clone(), move || {
        let (engine, mut shutdown_rx) = (engine.clone(), shutdown_rx.clone());
        async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    _ = tokio::time::sleep(crate::audit_archive::SHIP_EVERY) => {}
                }
                engine.ship_audit_archive().await;
            }
        }
    });
}

/// IP to location: load the databases at start, download them if missing, and fetch new
/// ones monthly (checked daily; see `crate::geoip`).
pub fn spawn_geoip_task(engine: Arc<HexDBEngine>, shutdown_rx: watch::Receiver<()>) {
    let dir = engine.config.storage_dir();
    engine.geoip.load(&engine.config.geoip, &dir);
    supervise_background("IP to location", shutdown_rx.clone(), move || {
        let (engine, dir, mut shutdown_rx) = (engine.clone(), dir.clone(), shutdown_rx.clone());
        async move {
            loop {
                if let Err(e) = engine.geoip.update(&engine.config.geoip, &dir).await {
                    warn!("⚠️ IP to location: couldn't download the databases: {:#}", e);
                }
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    _ = tokio::time::sleep(crate::geoip::CHECK_EVERY) => {}
                }
            }
        }
    });
}

/// The daily digest: checked every 10 minutes, sent once a day at its hour (see
/// `crate::digest`).
pub fn spawn_digest_task(engine: Arc<HexDBEngine>, shutdown_rx: watch::Receiver<()>) {
    supervise_background("daily digest", shutdown_rx.clone(), move || {
        let (engine, mut shutdown_rx) = (engine.clone(), shutdown_rx.clone());
        async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    _ = tokio::time::sleep(crate::digest::CHECK_EVERY) => {}
                }
                engine.digest_if_due().await;
            }
        }
    });
}

/// Extract metadata from uploaded files (see `crate::extract`), and copy file
/// content from other hexes.
pub fn spawn_extraction_task(engine: Arc<HexDBEngine>, shutdown_rx: watch::Receiver<()>) {
    let (e, rx) = (engine.clone(), shutdown_rx.clone());
    supervise_background("extraction", shutdown_rx.clone(), move || e.clone().run_extraction(rx.clone()));
    let (e, rx) = (engine.clone(), shutdown_rx.clone());
    supervise_background("AI files", shutdown_rx.clone(), move || e.clone().run_ai_files(rx.clone()));
    let (e, rx) = (engine.clone(), shutdown_rx.clone());
    supervise_background("file sync", shutdown_rx.clone(), move || e.clone().run_file_sync(rx.clone()));
    let rx = shutdown_rx.clone();
    supervise_background("content reports", shutdown_rx, move || engine.clone().run_content_reports(rx.clone()));
}

/// Verify every shard in the chunk store and repair bad ones every `interval`.
pub fn spawn_scrub_task(engine: Arc<HexDBEngine>, interval: Duration, shutdown_rx: watch::Receiver<()>) {
    crate::tasks::supervise_background("scrub", shutdown_rx.clone(), move || {
        let (engine, mut shutdown_rx) = (engine.clone(), shutdown_rx.clone());
        async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        debug!("🛑 Scrub task is shutting down...");
                        break;
                    }
                    _ = tokio::time::sleep(interval) => {
                        if let Err(e) = engine.scrub_files(false).await {
                            error!("❌ Scrub failed: {:#}", e);
                        }
                    }
                }
            }
        }
    });
}

/// Verify vertex shards and repair corrupt ones every `interval`.
pub fn spawn_vertex_monitoring_task(engine: Arc<HexDBEngine>, interval: Duration, shutdown_rx: watch::Receiver<()>) {
    crate::tasks::supervise_background("vertex monitoring", shutdown_rx.clone(), move || {
        let (engine, mut shutdown_rx) = (engine.clone(), shutdown_rx.clone());
        async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        debug!("🛑 Vertex monitoring task is shutting down...");
                        break;
                    }
                    _ = tokio::time::sleep(interval) => {
                        engine.check_vertices().await;
                    }
                }
            }
        }
    });
}

/// Record a metrics sample now and then every `interval`, for the dashboard's charts.
pub fn spawn_metrics_task(engine: Arc<HexDBEngine>, interval: Duration, shutdown_rx: watch::Receiver<()>) {
    crate::tasks::supervise("metrics", shutdown_rx.clone(), move || {
        let (engine, mut shutdown_rx) = (engine.clone(), shutdown_rx.clone());
        async move {
            let mut taken: u64 = 0;
            loop {
                engine.refresh_disk_usage().await;
                let sample = crate::metrics::sample(&engine).await;
                engine.history.push(sample);
                taken += 1;
                // Save about once a minute (and at shutdown; see HexDBEngine::shutdown).
                if taken.is_multiple_of(4) {
                    if let Err(e) = engine.save_metrics_history() {
                        tracing::warn!("Couldn't save the metrics history: {:#}", e);
                    }
                }
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        debug!("🛑 Metrics task is shutting down...");
                        break;
                    }
                    _ = tokio::time::sleep(interval) => {}
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[tokio::test]
    async fn a_panicking_task_is_restarted_until_shutdown() {
        let runs = Arc::new(AtomicU32::new(0));
        let (tx, rx) = watch::channel(());
        let counted = runs.clone();
        supervise("test panics once", rx.clone(), move || {
            let runs = counted.clone();
            async move {
                if runs.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("first run");
                }
            }
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while runs.load(Ordering::SeqCst) < 2 && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(runs.load(Ordering::SeqCst), 2, "restarted once, then it finished");
        tokio::time::sleep(Duration::from_millis(100)).await;
        let health = crate::crashes::tasks().into_iter().find(|t| t.name == "test panics once").unwrap();
        assert_eq!(health.restarts, 1);
        assert_eq!(health.last_panic.as_deref(), Some("first run"));
        assert!(!health.running);

        // Shutting down: a panic isn't restarted.
        let runs = Arc::new(AtomicU32::new(0));
        let counted = runs.clone();
        tx.send(()).unwrap();
        supervise("test panics at shutdown", rx, move || {
            let runs = counted.clone();
            async move {
                runs.fetch_add(1, Ordering::SeqCst);
                panic!("always");
            }
        });
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }
}
