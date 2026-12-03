// HexDB Core Self-update: moving a hex to another release (see design/self-update.md)
//
// Three ways, chosen per hex by `crate::updates::mover_for`:
//
// - A binary something restarts (systemd, the Windows service, `hexdb supervise`): the hex
//   downloads its platform's release archive, checks it against the release's SHA256SUMS
//   and that file's signature (`crate::release_sig`), renames its running binaries and UI to
//   `*.previous`, puts the new ones in their place, and stops gracefully with exit code 75;
//   its supervisor starts the new version. A hex that can't write to its install folder (a
//   package install) reports `manual` instead, and `*.previous` stays for a manual rollback.
// - A Fly.io Machine: the Overseer moves it with the Fly Machines API and the operator's
//   deploy token (`updates.fly_token`), to `updates.image` (default ghcr.io/dreaminhex/hexdb)
//   tagged with the release.
// - Another hex: the Overseer asks it, with a signed lattice request (`POST
//   /lattice/update-self`), to do the first of these itself.

use crate::engine::HexDBEngine;
use crate::network::discovery::PeerHex;
use anyhow::{anyhow, bail, Context, Result};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The exit code that asks a supervisor to start the (new) binary again.
pub const RESTART_EXIT_CODE: i32 = 75;

static RESTART: AtomicBool = AtomicBool::new(false);
type StopHook = Arc<dyn Fn() + Send + Sync>;
static STOP: Mutex<Option<StopHook>> = Mutex::new(None);

/// How the server stops gracefully (set once by the API at start).
pub fn set_stop_hook(stop: StopHook) {
    *STOP.lock().unwrap() = Some(stop);
}

/// True once a self-update asked the process to restart: it exits with `RESTART_EXIT_CODE`.
pub fn restart_requested() -> bool {
    RESTART.load(Ordering::Acquire)
}

/// The release archive for this platform, e.g. `hexdb-v2.8.0-x86_64-unknown-linux-gnu.tar.gz`.
pub fn archive_name(version: &str) -> Result<String> {
    let target = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "x86_64-unknown-linux-gnu.tar.gz",
        ("linux", "aarch64") => "aarch64-unknown-linux-gnu.tar.gz",
        ("macos", "x86_64") => "x86_64-apple-darwin.tar.gz",
        ("macos", "aarch64") => "aarch64-apple-darwin.tar.gz",
        ("windows", "x86_64") => "x86_64-pc-windows-msvc.zip",
        (os, arch) => bail!("there's no release archive for {} on {}", os, arch),
    };
    Ok(format!("hexdb-v{}-{}", version.trim_start_matches('v'), target))
}

/// The folder this hex's binaries are in, if this process can write to it.
pub fn writable_install_dir() -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let probe = dir.join(".hexdb-update-probe");
    std::fs::write(&probe, b"").ok()?;
    let _ = std::fs::remove_file(&probe);
    Some(dir)
}

/// The checksum `SHA256SUMS` lists for `name`.
fn listed_sha256<'a>(sums: &'a str, name: &str) -> Option<&'a str> {
    sums.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let (sha, file) = (parts.next()?, parts.next()?);
        (file.trim_start_matches('*') == name).then_some(sha)
    })
}

/// Where a release's files are downloaded from.
fn release_base(version: &str) -> String {
    format!("https://github.com/dreaminhex/hexdb/releases/download/v{}", version.trim_start_matches('v'))
}

async fn download(client: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    let response = client.get(url).send().await.with_context(|| format!("couldn't reach {}", url))?;
    if !response.status().is_success() {
        bail!("{} answered {}", url, response.status());
    }
    Ok(response.bytes().await?.to_vec())
}

/// Download this platform's archive of `version` and verify it: the signed SHA256SUMS lists
/// it with this hash. Returns the archive's bytes.
pub async fn fetch_verified(version: &str) -> Result<(String, Vec<u8>)> {
    let version = version.trim_start_matches('v');
    let name = archive_name(version)?;
    let client = crate::crypt::http_client().user_agent(concat!("HexDB/", env!("CARGO_PKG_VERSION"))).timeout(Duration::from_secs(600)).build()?;
    let base = release_base(version);
    let sums = download(&client, &format!("{}/SHA256SUMS", base)).await?;
    let sig = download(&client, &format!("{}/SHA256SUMS.minisig", base)).await.context("the release has no signature (SHA256SUMS.minisig): releases before 2.8 can't be installed this way")?;
    crate::release_sig::verify(&sums, &String::from_utf8_lossy(&sig), version, "SHA256SUMS")?;
    let sums = String::from_utf8_lossy(&sums).to_string();
    let expected = listed_sha256(&sums, &name).ok_or_else(|| anyhow!("SHA256SUMS doesn't list {}", name))?.to_ascii_lowercase();
    let archive = download(&client, &format!("{}/{}", base, name)).await?;
    use sha2::Digest;
    let actual = hex::encode(sha2::Sha256::digest(&archive));
    if actual != expected {
        bail!("{} doesn't match SHA256SUMS (got {}, expected {})", name, actual, expected);
    }
    Ok((name, archive))
}

/// A release's signed manifest (`release.json`).
#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize, PartialEq)]
pub struct Manifest {
    pub version: String,
    #[serde(default)]
    pub emergency: bool,
    #[serde(default)]
    pub reason: String,
}

/// Download `version`'s `release.json` and check its signature. None for a release without
/// one (before 2.8).
pub async fn fetch_manifest(version: &str) -> Result<Option<Manifest>> {
    let version = version.trim_start_matches('v');
    let client = crate::crypt::http_client().user_agent(concat!("HexDB/", env!("CARGO_PKG_VERSION"))).timeout(Duration::from_secs(60)).build()?;
    let base = release_base(version);
    let Ok(manifest) = download(&client, &format!("{}/release.json", base)).await else { return Ok(None) };
    let sig = download(&client, &format!("{}/release.json.minisig", base)).await.context("release.json has no signature")?;
    crate::release_sig::verify(&manifest, &String::from_utf8_lossy(&sig), version, "release.json")?;
    let manifest: Manifest = serde_json::from_slice(&manifest).context("release.json can't be read")?;
    if manifest.version.trim_start_matches('v') != version {
        bail!("release.json names version {}, not {}", manifest.version, version);
    }
    Ok(Some(manifest))
}

/// The files of a verified archive that replace the installed ones: (path in the archive
/// below its top folder, bytes). Only `hexdb_api`, `hexdb` (with `.exe` on Windows) and `ui/`.
fn wanted_files(name: &str, archive: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    let keep = |rel: &str| {
        let rel = rel.trim_start_matches('/');
        ["hexdb_api", "hexdb", "hexdb_api.exe", "hexdb.exe"].contains(&rel) || (rel.starts_with("ui/") && !rel.ends_with('/'))
    };
    let strip = |path: &str| path.split_once('/').map(|(_, rest)| rest.to_string()).unwrap_or_default();
    let mut out = Vec::new();
    if name.ends_with(".zip") {
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(archive))?;
        for i in 0..zip.len() {
            let mut file = zip.by_index(i)?;
            let rel = strip(&file.name()?);
            if keep(&rel) && file.is_file() {
                let mut bytes = Vec::new();
                std::io::Read::read_to_end(&mut file, &mut bytes)?;
                out.push((rel, bytes));
            }
        }
    } else {
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive));
        for entry in tar.entries()? {
            let mut entry = entry?;
            let rel = strip(&entry.path()?.to_string_lossy());
            if keep(&rel) && entry.header().entry_type().is_file() {
                let mut bytes = Vec::new();
                std::io::Read::read_to_end(&mut entry, &mut bytes)?;
                out.push((rel, bytes));
            }
        }
    }
    if !out.iter().any(|(rel, _)| rel.starts_with("hexdb_api")) {
        bail!("{} has no hexdb_api", name);
    }
    // No path may leave the install folder.
    if out.iter().any(|(rel, _)| rel.split('/').any(|p| p == ".." || p.is_empty()) || rel.contains('\\')) {
        bail!("{} has an unexpected path", name);
    }
    Ok(out)
}

/// Put the new files in place: each existing one renamed to `<name>.previous` first (a
/// running binary can be renamed on every platform), the UI folder as a whole.
fn install(dir: &Path, ui_dir: &Path, files: &[(String, Vec<u8>)]) -> Result<()> {
    let staging_ui = ui_dir.with_extension("new");
    let _ = std::fs::remove_dir_all(&staging_ui);
    for (rel, bytes) in files {
        if let Some(sub) = rel.strip_prefix("ui/") {
            let path = staging_ui.join(sub);
            std::fs::create_dir_all(path.parent().unwrap_or(&staging_ui))?;
            std::fs::write(&path, bytes)?;
            continue;
        }
        let path = dir.join(rel);
        let previous = dir.join(format!("{}.previous", rel));
        let _ = std::fs::remove_file(&previous);
        if path.exists() {
            std::fs::rename(&path, &previous).with_context(|| format!("couldn't move {} aside", path.display()))?;
        }
        std::fs::write(&path, bytes).with_context(|| format!("couldn't write {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        }
    }
    if staging_ui.exists() {
        let previous = ui_dir.with_extension("previous");
        let _ = std::fs::remove_dir_all(&previous);
        if ui_dir.exists() {
            std::fs::rename(ui_dir, &previous)?;
        }
        std::fs::rename(&staging_ui, ui_dir)?;
    }
    Ok(())
}

/// Update this hex to `version` and restart it: download, verify, install, stop gracefully.
pub async fn update_this_hex(engine: &HexDBEngine, version: &str) -> Result<()> {
    install_release(engine, version).await?;
    restart();
    Ok(())
}

/// Stop gracefully and exit with `RESTART_EXIT_CODE`, so the supervisor starts the new binary.
pub fn restart() {
    RESTART.store(true, Ordering::Release);
    let stop = STOP.lock().unwrap().clone();
    match stop {
        Some(stop) => stop(),
        None => std::process::exit(RESTART_EXIT_CODE),
    }
}

/// Download, verify and install `version` next to the running binaries (they're replaced
/// on disk; the process keeps running the old ones until it restarts).
pub async fn install_release(engine: &HexDBEngine, version: &str) -> Result<()> {
    if !engine.config.updates.self_update {
        bail!("updates.self_update is off on this hex");
    }
    let dir = writable_install_dir().ok_or_else(|| anyhow!("this hex can't write to its install folder (a package install?): update it with its package manager"))?;
    let (name, archive) = fetch_verified(version).await?;
    let files = wanted_files(&name, &archive)?;
    let ui_dir = PathBuf::from(&engine.config.ui.path);
    // The UI is replaced only when it's the one installed with the binaries.
    let ui_dir_ok = ui_dir.starts_with(&dir) || ui_dir.parent() == Some(dir.as_path());
    let files: Vec<_> = files.into_iter().filter(|(rel, _)| ui_dir_ok || !rel.starts_with("ui/")).collect();
    install(&dir, &ui_dir, &files)?;
    engine.audit("system", "update.installed", version, serde_json::json!({ "archive": name, "dir": dir.display().to_string() })).await;
    tracing::info!("⬆️  Installed HexDB {} ({}); restarting on it.", version, name);
    Ok(())
}

/// Ask another hex to update itself (a signed lattice request it answers before restarting).
pub async fn ask_to_update(engine: &HexDBEngine, hex: &PeerHex, version: &str) -> Result<()> {
    crate::replication::post_to_peer_for(engine, hex, "/lattice/update-self", &serde_json::json!({ "version": version }), Duration::from_secs(900)).await.map(|_| ()).with_context(|| format!("{} couldn't update itself", hex.name))
}

/// Move a Fly.io Machine of this lattice's app to `version` with the Machines API.
pub async fn fly_update_machine(engine: &HexDBEngine, machine: &str, version: &str) -> Result<()> {
    let token = engine.config_secret("updates.fly_token").ok_or_else(|| anyhow!("updates.fly_token isn't set"))?;
    let app = std::env::var("FLY_APP_NAME").map_err(|_| anyhow!("this hex doesn't know its Fly.io app (FLY_APP_NAME)"))?;
    if machine.is_empty() {
        bail!("the hex doesn't report its Fly Machine");
    }
    let image = engine.config_value("updates.image").as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("ghcr.io/dreaminhex/hexdb").to_string();
    let auth = if token.expose().starts_with("FlyV1 ") { token.expose().to_string() } else { format!("Bearer {}", token.expose()) };
    let client = crate::crypt::http_client().timeout(Duration::from_secs(120)).build()?;
    let url = format!("https://api.machines.dev/v1/apps/{}/machines/{}", app, machine);
    let current: serde_json::Value = client.get(&url).header("Authorization", &auth).send().await?.error_for_status().context("reading the Fly Machine")?.json().await?;
    let mut config = current["config"].clone();
    if !config.is_object() {
        bail!("the Fly Machine has no config");
    }
    config["image"] = serde_json::json!(format!("{}:{}", image, version.trim_start_matches('v')));
    let response = client.post(&url).header("Authorization", &auth).json(&serde_json::json!({ "config": config })).send().await?;
    if !response.status().is_success() {
        let status = response.status();
        bail!("Fly answered {} updating machine {}: {}", status, machine, response.text().await.unwrap_or_default().chars().take(300).collect::<String>());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archives_are_named_and_checked() {
        let name = archive_name("v2.8.0").unwrap();
        assert!(name.starts_with("hexdb-v2.8.0-") && (name.ends_with(".tar.gz") || name.ends_with(".zip")), "{}", name);
        let sums = "aa11  hexdb-v2.8.0-x86_64-unknown-linux-gnu.tar.gz\nbb22 *hexdb-v2.8.0-x86_64-pc-windows-msvc.zip\n";
        assert_eq!(listed_sha256(sums, "hexdb-v2.8.0-x86_64-unknown-linux-gnu.tar.gz"), Some("aa11"));
        assert_eq!(listed_sha256(sums, "hexdb-v2.8.0-x86_64-pc-windows-msvc.zip"), Some("bb22"));
        assert_eq!(listed_sha256(sums, "hexdb-v2.8.0-x86_64-apple-darwin.tar.gz"), None);
    }

    #[test]
    fn an_archive_installs_its_binaries_and_ui_and_keeps_the_previous() {
        // A tar.gz like a release's: a top folder with the binaries, the UI and more.
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
        for (path, data) in [("hexdb-v9.9.9-x/hexdb_api", "new api"), ("hexdb-v9.9.9-x/hexdb", "new cli"), ("hexdb-v9.9.9-x/ui/index.html", "new ui"), ("hexdb-v9.9.9-x/MANUAL.md", "skip")] {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, path, data.as_bytes()).unwrap();
        }
        let archive = builder.into_inner().unwrap().finish().unwrap();
        let files = wanted_files("hexdb-v9.9.9-x.tar.gz", &archive).unwrap();
        let mut names: Vec<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
        names.sort();
        assert_eq!(names, vec!["hexdb", "hexdb_api", "ui/index.html"]);

        let dir = std::env::temp_dir().join(format!("hexdb-selfupdate-{}", ulid::Ulid::generate()));
        let ui = dir.join("ui");
        std::fs::create_dir_all(&ui).unwrap();
        std::fs::write(dir.join("hexdb_api"), "old api").unwrap();
        std::fs::write(ui.join("index.html"), "old ui").unwrap();
        install(&dir, &ui, &files).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("hexdb_api")).unwrap(), "new api");
        assert_eq!(std::fs::read_to_string(dir.join("hexdb_api.previous")).unwrap(), "old api");
        assert_eq!(std::fs::read_to_string(ui.join("index.html")).unwrap(), "new ui");
        assert_eq!(std::fs::read_to_string(dir.join("ui.previous").join("index.html")).unwrap(), "old ui");
        std::fs::remove_dir_all(&dir).ok();
    }
}
