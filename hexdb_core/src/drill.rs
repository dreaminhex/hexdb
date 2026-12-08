// HexDB Core: the restore drill (design/verified-recovery.md)
//
// Every `backup.drill.every_days` (7), each hex that holds backups proves its
// newest one restores: it runs its own binary as a low-priority child process
// (`VERIFY_ARG`), which opens a copy of the backup as an offline hex and reads
// everything back (crate::verify). The check runs in its own process so the
// serving hex never shares process-wide state with a second engine, and a
// crash in the check can't take the hex down.
//
// The child gets the hex's configuration, storage key included, on a pipe
// (never the command line or a file), so it checks with exactly the keys the
// hex runs with. A failure is audited, alerted and emailed to administrators;
// a drill that can't run (not enough disk) is audited as skipped, and three
// skips in a row are raised like a failure: an unverifiable backup is what the
// drill is here to catch.

use crate::engine::HexDBEngine;
use crate::verify::VerifyReport;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tracing::{error, info, warn};

/// The server binary's first argument that makes it a backup check instead of a hex.
pub const VERIFY_ARG: &str = "--hexdb-verify-backup";
/// ... or a check of the point-in-time history: restore the newest moment into a scratch folder,
/// read it back, delete it.
pub const VERIFY_HISTORY_ARG: &str = "--hexdb-verify-history";
/// How often the drill looks whether one is due.
pub const CHECK_EVERY: Duration = Duration::from_secs(3600);
/// The longest a check may take.
const TIMEOUT: Duration = Duration::from_secs(6 * 3600);
/// The drill's record, sealed, in the data folder.
const STATE_FILE: &str = "drill.hxe";
const DAY_MS: i64 = 24 * 3600 * 1000;
/// Skips in a row that are raised like a failure.
const SKIPS_ALERTED: u32 = 3;

static RUNNING: AtomicBool = AtomicBool::new(false);

/// One drill.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DrillRecord {
    pub at: i64,
    /// The backup checked (its folder name).
    pub backup: String,
    /// `ok`, `failed` or `skipped`.
    pub outcome: String,
    /// Why it failed or was skipped, in a line.
    pub reason: Option<String>,
    pub report: Option<serde_json::Value>,
}

/// What `GET /backups/drill` shows.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DrillState {
    pub last: Option<DrillRecord>,
    /// The last successful drill.
    pub last_ok: Option<i64>,
    pub skipped_in_row: u32,
    /// The last drill of the point-in-time history (`backup.drill.history`, off by default).
    #[serde(default)]
    pub history: Option<DrillRecord>,
    #[serde(default)]
    pub history_last_ok: Option<i64>,
    /// Whether history drills are on, and whether this hex is the one that runs them.
    #[serde(default, skip_deserializing)]
    pub history_enabled: bool,
    #[serde(default, skip_deserializing)]
    pub history_here: bool,
    #[serde(default, skip_deserializing)]
    pub running: bool,
    #[serde(default, skip_deserializing)]
    pub every_days: u64,
    /// When the next drill is due (epoch ms), if drills are on.
    #[serde(default, skip_deserializing)]
    pub next: Option<i64>,
}

impl HexDBEngine {
    fn drill_every_days(&self) -> u64 {
        self.config_value("backup.drill.every_days").as_u64().unwrap_or(7)
    }

    fn load_drill_state(&self) -> DrillState {
        crate::crypt::read_sealed_file(&self.config.storage_dir().join(STATE_FILE), &self.keys)
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn save_drill_state(&self, state: &DrillState) -> Result<()> {
        crate::crypt::write_sealed_file(&self.config.storage_dir().join(STATE_FILE), &self.keys, &serde_json::to_vec(state)?)
    }

    /// The drill's record, with whether one is running and when the next is due.
    pub async fn drill_state(&self) -> DrillState {
        let mut state = self.load_drill_state();
        state.history_enabled = self.history_drill_enabled();
        state.history_here = state.history_enabled && self.runs_history_drill().await;
        state.running = RUNNING.load(Ordering::Acquire);
        state.every_days = self.drill_every_days();
        state.next = self.drill_due_at(&state);
        state
    }

    /// When the next drill is due: `every_days` after the last, or a day after a skip.
    fn drill_due_at(&self, state: &DrillState) -> Option<i64> {
        let every = self.drill_every_days() as i64;
        if every == 0 {
            return None;
        }
        Some(match &state.last {
            None => 0,
            Some(last) if last.outcome == "skipped" => last.at + DAY_MS,
            Some(last) => last.at + every * DAY_MS,
        })
    }

    /// Run the drill if one is due (or now, when `forced`). None when there was nothing to do.
    pub async fn run_drill(&self, forced: bool) -> Result<Option<DrillRecord>> {
        let mut state = self.load_drill_state();
        let now = jiff::Timestamp::now().as_millisecond();
        if !forced && self.drill_due_at(&state).is_none_or(|due| now < due) {
            return Ok(None);
        }
        let Some(newest) = self.list_backups()?.into_iter().next() else {
            if forced {
                bail!("This hex has no backup to check (storage.backup_path).");
            }
            return Ok(None);
        };
        if RUNNING.swap(true, Ordering::AcqRel) {
            if forced {
                return Err(crate::engine::EngineError::Conflict("A restore drill is already running on this hex.".into()).into());
            }
            return Ok(None);
        }
        let result = self.drill(&newest, &mut state, now).await;
        RUNNING.store(false, Ordering::Release);
        let record = result?;
        state.last = Some(record.clone());
        self.save_drill_state(&state)?;
        Ok(Some(record))
    }

    async fn drill(&self, newest: &serde_json::Value, state: &mut DrillState, now: i64) -> Result<DrillRecord> {
        let name = newest["name"].as_str().unwrap_or_default().to_string();
        let folder = std::path::PathBuf::from(newest["path"].as_str().unwrap_or_default());
        let mut record = DrillRecord { at: now, backup: name.clone(), outcome: "ok".into(), reason: None, report: None };

        // Room for the copy: everything but the SSTables, which are linked.
        let needed = copy_size(&folder).map(|b| b + b / 10).unwrap_or(0);
        let free = free_space(folder.parent().unwrap_or(&folder));
        if let Some(free) = free.filter(|f| *f < needed) {
            state.skipped_in_row += 1;
            record.outcome = "skipped".into();
            record.reason = Some(format!("not enough disk space for a copy of {}: {} MB free, {} MB needed", name, free >> 20, needed >> 20));
            warn!("⚠️ Restore drill skipped: {}.", record.reason.as_deref().unwrap_or_default());
            self.audit("system", "backup.drill_skipped", &name, json!({ "reason": record.reason, "in_a_row": state.skipped_in_row })).await;
            if state.skipped_in_row >= SKIPS_ALERTED {
                self.raise_drill(&record, &format!("The restore drill couldn't run {} times in a row, so nothing has proven the backups on this hex restore. Last reason: {}.", state.skipped_in_row, record.reason.as_deref().unwrap_or_default())).await;
            }
            return Ok(record);
        }
        state.skipped_in_row = 0;

        info!("🧪 Restore drill: checking backup {}.", name);
        // Partition 0's part of a backup at a cut: the other partitions' parts must be there too.
        let missing_parts = self.missing_cut_parts(newest).await;
        match self.check_in_child(VERIFY_ARG, &folder, serde_json::to_vec(&self.config)?).await {
            Ok(report) if report.ok && !missing_parts.is_empty() => {
                record.outcome = "failed".into();
                record.reason = Some(format!("this part restores, but not every partition's part is there: {}", missing_parts.join("; ")));
                record.report = Some(serde_json::to_value(&report)?);
                error!("❌ Restore drill: backup {}: {}.", name, record.reason.as_deref().unwrap_or_default());
                self.audit("system", "backup.verify_failed", &name, json!({ "missing_parts": missing_parts })).await;
                self.raise_drill(&record, &format!("Backup {} was taken at a cut across partitions, and not every partition's part is on that partition's Overseer:\n- {}\n\nWithout every part the lattice can't be restored to that point. If a partition's Overseer changed since, the part is on the previous one. Take a new backup.", name, missing_parts.join("\n- "))).await;
            }
            Ok(report) if report.ok => {
                state.last_ok = Some(now);
                info!("🧪 Restore drill: backup {} restores ({} documents, {} file chunks, {} ms).", name, report.content.documents, report.content.chunks, report.millis);
                record.report = Some(serde_json::to_value(&report)?);
                self.audit("system", "backup.verified", &name, json!({ "documents": report.content.documents, "chunks": report.content.chunks, "sequence": report.content.sequence, "millis": report.millis })).await;
            }
            Ok(report) => {
                record.outcome = "failed".into();
                record.reason = Some(format!("{} problem(s): {}", report.content.failures, report.content.errors.first().cloned().unwrap_or_default()));
                record.report = Some(serde_json::to_value(&report)?);
                error!("❌ Restore drill: backup {} doesn't restore as it should: {}.", name, record.reason.as_deref().unwrap_or_default());
                self.audit("system", "backup.verify_failed", &name, json!({ "failures": report.content.failures, "errors": report.content.errors })).await;
                let detail = report.content.errors.iter().map(|e| format!("- {}", e)).collect::<Vec<_>>().join("\n");
                self.raise_drill(&record, &format!("The restore drill opened a copy of backup {} as a hex and it didn't read back whole ({} problem(s)):\n{}\n\nThat backup can't be relied on. Take a new backup and check it with `hexdb verify-backup`.", name, report.content.failures, detail)).await;
            }
            Err(e) => {
                record.outcome = "failed".into();
                record.reason = Some(format!("the check didn't run: {:#}", e));
                error!("❌ Restore drill: {}.", record.reason.as_deref().unwrap_or_default());
                self.audit("system", "backup.verify_failed", &name, json!({ "error": record.reason })).await;
                self.raise_drill(&record, &format!("The restore drill couldn't check backup {}: {:#}.", name, e)).await;
            }
        }
        Ok(record)
    }

    /// Alert every channel and email administrators about a drill.
    async fn raise_drill(&self, record: &DrillRecord, text: &str) {
        let alert = crate::alerts::Alert::restore_drill(self, record, text);
        let (_, emailed) = tokio::join!(self.send_alert(&alert, None), self.email_administrators(&alert.title, &alert.text));
        if let Err(e) = emailed {
            warn!("⚠️ Couldn't email administrators about the restore drill: {:#}", e);
        }
    }

    /// Run a check (`arg`: `VERIFY_ARG` or `VERIFY_HISTORY_ARG`) on `folder` in a child process of
    /// this binary, at low priority, with `input` (the configuration, and the store) on its stdin.
    async fn check_in_child(&self, arg: &str, folder: &Path, input: Vec<u8>) -> Result<VerifyReport> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let exe = std::env::current_exe().context("can't find this hex's own binary")?;
        let mut child = tokio::process::Command::new(exe)
            .arg(arg)
            .arg(folder)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("can't start the check")?;
        let mut stdin = child.stdin.take().ok_or_else(|| anyhow!("no pipe to the check"))?;
        stdin.write_all(&input).await?;
        drop(stdin);
        let (mut out, mut err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        let read = async {
            let (mut o, mut e) = (Vec::new(), Vec::new());
            let _ = tokio::join!(out.read_to_end(&mut o), err.read_to_end(&mut e));
            let status = child.wait().await;
            (o, e, status)
        };
        let (stdout, stderr, status) = tokio::time::timeout(TIMEOUT, read).await.map_err(|_| anyhow!("the check took longer than {} hours", TIMEOUT.as_secs() / 3600))?;
        let status = status?;
        if !status.success() {
            let message = String::from_utf8_lossy(&stderr);
            bail!("the check stopped ({}): {}", status, message.trim().lines().last().unwrap_or_default());
        }
        serde_json::from_slice(&stdout).context("the check's report can't be read")
    }
}

/// What a history check's child gets on stdin: the configuration and where the history is.
#[derive(Serialize, Deserialize)]
struct HistoryInput {
    config: crate::config::HexConfig,
    endpoint: String,
    bucket: String,
    region: String,
    access_key_id: String,
    secret_access_key: String,
    prefix: String,
}

impl HexDBEngine {
    /// `backup.drill.history`: off by default, since each drill downloads the whole history.
    fn history_drill_enabled(&self) -> bool {
        self.config_value("backup.drill.history").as_bool() == Some(true) && self.continuous_config().is_some() && self.drill_every_days() > 0
    }

    /// Whether this hex runs the lattice's history drill: the active Replicant with the lowest ID,
    /// else the Harvester with the lowest ID, else the Overseer. Every hex works it out the same
    /// way from the lattice it sees, so one runs it and the hex taking writes is spared if it can be.
    async fn runs_history_drill(&self) -> bool {
        let mut hexes: Vec<(String, String)> = vec![(self.role().to_string(), self.id.to_string())];
        for peer in self.peers.lock().await.iter().filter(|p| p.status == "active") {
            hexes.push((peer.hex.role.clone(), peer.hex.id.to_string()));
        }
        let rank = |role: &str| match role.to_ascii_lowercase().as_str() {
            "replicant" => Some(0),
            "harvester" => Some(1),
            "overseer" => Some(2),
            _ => None,
        };
        hexes.into_iter().filter_map(|(role, id)| rank(&role).map(|r| (r, id))).min().is_some_and(|(_, id)| id == self.id.to_string())
    }

    /// Run the point-in-time history drill if it's on, due, and this hex's to run (or now, when
    /// `forced`). None when there was nothing to do.
    pub async fn run_history_drill(&self, forced: bool) -> Result<Option<DrillRecord>> {
        let Some(store) = self.continuous_config().filter(|_| forced || self.history_drill_enabled()) else {
            if forced {
                bail!("Point-in-time restore isn't set up (backup.continuous), so there's no history to check.");
            }
            return Ok(None);
        };
        let mut state = self.load_drill_state();
        let now = jiff::Timestamp::now().as_millisecond();
        let every = self.drill_every_days() as i64;
        let due = state.history.as_ref().map(|h| h.at + if h.outcome == "skipped" { DAY_MS } else { every * DAY_MS }).unwrap_or(0);
        if !forced && (now < due || !self.runs_history_drill().await) {
            return Ok(None);
        }
        if RUNNING.swap(true, Ordering::AcqRel) {
            if forced {
                return Err(crate::engine::EngineError::Conflict("A restore drill is already running on this hex.".into()).into());
            }
            return Ok(None);
        }
        let result = self.history_drill(store, &mut state, now).await;
        RUNNING.store(false, Ordering::Release);
        let record = result?;
        state.history = Some(record.clone());
        self.save_drill_state(&state)?;
        Ok(Some(record))
    }

    async fn history_drill(&self, store: crate::engine::continuous::ContinuousConfig, state: &mut DrillState, now: i64) -> Result<DrillRecord> {
        let source = format!("{}/{}", store.store.bucket, store.prefix);
        let mut record = DrillRecord { at: now, backup: source.clone(), outcome: "ok".into(), reason: None, report: None };
        let root = self.backup_dir();
        std::fs::create_dir_all(&root).with_context(|| format!("can't create {}", root.display()))?;
        let scratch = root.join(format!(".history-check-{}", ulid::Ulid::generate().to_string().to_ascii_lowercase()));

        // Room for the restored lattice: about the size of this hex's own data.
        let needed = dir_size(&self.config.storage_dir()).map(|b| b + b / 10).unwrap_or(0);
        if let Some(free) = free_space(&root).filter(|f| *f < needed) {
            record.outcome = "skipped".into();
            record.reason = Some(format!("not enough disk space to restore the history: {} MB free, about {} MB needed", free >> 20, needed >> 20));
            warn!("⚠️ History drill skipped: {}.", record.reason.as_deref().unwrap_or_default());
            self.audit("system", "backup.drill_skipped", &source, json!({ "history": true, "reason": record.reason })).await;
            return Ok(record);
        }

        info!("🧪 History drill: restoring the newest moment of {} to check it.", source);
        let input = HistoryInput {
            config: self.config.clone(),
            endpoint: store.store.endpoint.clone(),
            bucket: store.store.bucket.clone(),
            region: store.store.region.clone(),
            access_key_id: store.store.access_key_id.clone(),
            secret_access_key: store.store.secret_access_key.clone(),
            prefix: store.prefix.clone(),
        };
        let result = self.check_in_child(VERIFY_HISTORY_ARG, &scratch, serde_json::to_vec(&input)?).await;
        let _ = std::fs::remove_dir_all(&scratch);
        match result {
            Ok(report) if report.ok => {
                state.history_last_ok = Some(now);
                info!("🧪 History drill: {} restores ({} documents, {} ms).", source, report.content.documents, report.millis);
                record.report = Some(serde_json::to_value(&report)?);
                self.audit("system", "backup.verified", &source, json!({ "history": true, "documents": report.content.documents, "sequence": report.content.sequence, "millis": report.millis })).await;
            }
            Ok(report) => {
                record.outcome = "failed".into();
                record.reason = Some(format!("{} problem(s): {}", report.content.failures, report.content.errors.first().cloned().unwrap_or_default()));
                record.report = Some(serde_json::to_value(&report)?);
                error!("❌ History drill: {} doesn't restore as it should: {}.", source, record.reason.as_deref().unwrap_or_default());
                self.audit("system", "backup.verify_failed", &source, json!({ "history": true, "failures": report.content.failures, "errors": report.content.errors })).await;
                let detail = report.content.errors.iter().map(|e| format!("- {}", e)).collect::<Vec<_>>().join("\n");
                self.raise_drill(&record, &format!("The history drill restored the newest moment of the point-in-time history in {} and it didn't read back whole ({} problem(s)):\n{}\n\nA point-in-time restore can't be relied on until this is fixed.", source, report.content.failures, detail)).await;
            }
            Err(e) => {
                record.outcome = "failed".into();
                record.reason = Some(format!("the history couldn't be restored: {:#}", e));
                error!("❌ History drill: {}.", record.reason.as_deref().unwrap_or_default());
                self.audit("system", "backup.verify_failed", &source, json!({ "history": true, "error": record.reason })).await;
                self.raise_drill(&record, &format!("The history drill couldn't restore the point-in-time history in {}: {:#}.", source, e)).await;
            }
        }
        Ok(record)
    }
}

/// The history check's child: restore the newest moment into the folder, read it back, delete it.
pub fn verify_history_worker_main() -> ! {
    lower_process_priority();
    let code = match history_worker() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{:#}", e);
            2
        }
    };
    std::process::exit(code)
}

fn history_worker() -> Result<()> {
    use std::io::Read;
    let folder = std::path::PathBuf::from(std::env::args().nth(2).context("no folder given")?);
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input)?;
    let input: HistoryInput = serde_json::from_slice(&input).context("the input on stdin can't be read")?;
    let keys = std::sync::Arc::new(input.config.key_ring()?);
    let store = crate::objstore::StoreConfig {
        endpoint: input.endpoint,
        bucket: input.bucket.clone(),
        region: input.region,
        access_key_id: input.access_key_id,
        secret_access_key: input.secret_access_key,
    };
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let report = runtime.block_on(async {
        let restored = crate::restore::restore(store, &input.prefix, None, &folder, &keys).await?;
        let when = restored.target.and_then(|t| jiff::Timestamp::from_millisecond(t).ok()).map(|t| t.to_string()).unwrap_or_else(|| "the newest moment".into());
        crate::verify::verify_restored(&folder, format!("{}/{} at {}", input.bucket, input.prefix, when), &input.config, keys.clone()).await
    });
    let _ = std::fs::remove_dir_all(&folder);
    println!("{}", serde_json::to_string(&report?)?);
    Ok(())
}

/// Bytes under a folder.
fn dir_size(folder: &Path) -> Result<u64> {
    let mut total = 0;
    let mut stack = vec![folder.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                stack.push(entry.path());
            } else {
                total += entry.metadata()?.len();
            }
        }
    }
    Ok(total)
}

/// The child: read the configuration from stdin, check the backup folder, print the report as
/// JSON. Exits 0 when a report was printed (whatever it says), 2 when the check couldn't run.
pub fn verify_worker_main() -> ! {
    lower_process_priority();
    let code = match worker() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{:#}", e);
            2
        }
    };
    std::process::exit(code)
}

fn worker() -> Result<()> {
    use std::io::Read;
    let folder = std::env::args().nth(2).context("no backup folder given")?;
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input)?;
    let config: crate::config::HexConfig = serde_json::from_slice(&input).context("the configuration on stdin can't be read")?;
    let keys = std::sync::Arc::new(config.key_ring()?);
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let report = runtime.block_on(crate::verify::verify_backup(Path::new(&folder), &config, keys))?;
    println!("{}", serde_json::to_string(&report)?);
    Ok(())
}

/// Lower this whole process's priority (before any thread starts, so all inherit it).
fn lower_process_priority() {
    #[cfg(unix)]
    // SAFETY: setpriority on the calling process with a nice value; no memory is touched.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 10);
    }
    #[cfg(windows)]
    // SAFETY: GetCurrentProcess returns a pseudo-handle that's always valid for this process.
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetPriorityClass, BELOW_NORMAL_PRIORITY_CLASS};
        SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS);
    }
}

/// Bytes a check's copy of a backup takes: everything but the SSTables (linked).
fn copy_size(folder: &Path) -> Result<u64> {
    let mut total = 0;
    let mut stack = vec![folder.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_none_or(|e| e != "hxs") {
                total += entry.metadata()?.len();
            }
        }
    }
    Ok(total)
}

/// Free bytes on the file system holding `path`, if the system says.
fn free_space(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: statvfs is plain data; all zeroes is a valid value for it.
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: `c` is a valid NUL-terminated path and `stat` a valid out-pointer.
        if unsafe { libc::statvfs(c.as_ptr(), &mut stat) } != 0 {
            return None;
        }
        Some(stat.f_bavail as u64 * stat.f_frsize as u64)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut available = 0u64;
        // SAFETY: `wide` is NUL-terminated and the out-pointer is valid; the others may be null.
        let ok = unsafe { windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, std::ptr::null_mut(), std::ptr::null_mut()) };
        (ok != 0).then_some(available)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}
