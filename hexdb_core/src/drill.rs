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
    pub fn drill_state(&self) -> DrillState {
        let mut state = self.load_drill_state();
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
        match self.verify_in_child(&folder).await {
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

    /// Run `verify_backup` in a child process of this binary, at low priority.
    async fn verify_in_child(&self, folder: &Path) -> Result<VerifyReport> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let exe = std::env::current_exe().context("can't find this hex's own binary")?;
        let mut child = tokio::process::Command::new(exe)
            .arg(VERIFY_ARG)
            .arg(folder)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("can't start the check")?;
        let config = serde_json::to_vec(&self.config)?;
        let mut stdin = child.stdin.take().ok_or_else(|| anyhow!("no pipe to the check"))?;
        stdin.write_all(&config).await?;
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
