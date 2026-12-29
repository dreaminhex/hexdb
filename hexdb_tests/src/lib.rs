//! End-to-end test harness for HexDB.
//!
//! [`TestServer`] runs the real `hexdb_api` binary in its own temporary
//! directory with its own config, data folder, and free ports, so tests can
//! run in parallel and exercise restarts and crashes.
//!
//! The server binary is built once per test run with `cargo build -p hexdb_api`.
//! Set `HEXDB_SERVER_BIN` to use a prebuilt binary instead, and
//! `HEXDB_TEST_KEEP=1` to keep test directories for inspection.

pub mod mcp_mock;

use anyhow::{anyhow, bail, Context, Result};
use hexdb_core::{RuntimeInfo, SHUTDOWN_TOKEN_HEADER};
use reqwest::blocking::{Client, Response};
use reqwest::{header::HeaderMap, Method, StatusCode};
use serde_json::Value;
use std::{
    collections::VecDeque,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;

/// A fixed AES-256 key (bytes 0..32) used by every test server.
pub const TEST_ENCRYPTION_KEY: &str = "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
/// The administrator every test server is created with.
pub const TEST_ADMIN_LOGIN: &str = "admin";
pub const TEST_ADMIN_PASSWORD: &str = "Correct horse battery 2026";

const STARTUP_TIMEOUT: Duration = Duration::from_secs(120);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------------------
// Server binary
// ---------------------------------------------------------------------------

static SERVER_BIN: OnceLock<std::result::Result<PathBuf, String>> = OnceLock::new();
static CLI_BIN: OnceLock<std::result::Result<PathBuf, String>> = OnceLock::new();

/// Path to an up-to-date `hexdb_api` binary, building it on first use.
pub fn server_bin() -> Result<PathBuf> {
    SERVER_BIN
        .get_or_init(|| build_server().map_err(|e| format!("{:#}", e)))
        .clone()
        .map_err(|e| anyhow!(e))
}

/// Path to the `hexdb` CLI, built on first use.
pub fn cli_bin() -> Result<PathBuf> {
    CLI_BIN.get_or_init(|| build_bin("hexdb_cli", "hexdb").map_err(|e| format!("{:#}", e))).clone().map_err(|e| anyhow!(e))
}

fn build_server() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("HEXDB_SERVER_BIN").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    build_bin("hexdb_api", "hexdb_api")
}

fn build_bin(package: &str, name: &str) -> Result<PathBuf> {

    // A release test binary builds a release server. Where Cargo puts test binaries changed
    // (`<target>/<profile>/deps`, then `<target>/<profile>/build/<crate>/<hash>` with the new
    // build-dir layout), so the profile is any component of the path, and the binary's path
    // comes from Cargo itself.
    let exe = std::env::current_exe()?;
    let release = exe.components().any(|c| c.as_os_str() == "release");

    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or_else(|| anyhow!("hexdb_tests must live inside the workspace"))?;
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());

    let mut cmd = Command::new(cargo);
    cmd.args(["build", "--quiet", "--message-format=json-render-diagnostics", "-p", package]).current_dir(workspace);
    if release {
        cmd.arg("--release");
    }
    cmd.stdout(std::process::Stdio::piped());
    let output = cmd.output().with_context(|| format!("Failed to run `cargo build -p {}`", package))?;
    if !output.status.success() {
        bail!("`cargo build -p {}` failed ({})", package, output.status);
    }
    let bin = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|m| m["reason"] == "compiler-artifact" && m["target"]["name"] == name)
        .find_map(|m| m["executable"].as_str().map(PathBuf::from))
        .ok_or_else(|| anyhow!("`cargo build -p {}` named no executable {}", package, name))?;
    if !bin.is_file() {
        bail!("Server binary not found at {}", bin.display());
    }
    Ok(bin)
}

/// Ports for test servers come from 20000-31999: below the ranges operating
/// systems hand out for outgoing connections (Linux from 32768, Windows and
/// macOS from 49152), so a client connection can't take a port between the
/// test picking it and the server binding it. Each test process starts at its
/// own place in the range and moves on from there.
const TEST_PORTS: std::ops::Range<u16> = 20000..32000;
static NEXT_PORT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);

fn free_port() -> Result<u16> {
    use std::sync::atomic::Ordering;
    let span = (TEST_PORTS.end - TEST_PORTS.start) as u32;
    let _ = NEXT_PORT.compare_exchange(u32::MAX, std::process::id().wrapping_mul(2654435761) % span, Ordering::SeqCst, Ordering::SeqCst);
    for _ in 0..span {
        let port = TEST_PORTS.start + (NEXT_PORT.fetch_add(1, Ordering::SeqCst) % span) as u16;
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return Ok(port);
        }
    }
    bail!("No free port in {}-{}", TEST_PORTS.start, TEST_PORTS.end - 1)
}

// ---------------------------------------------------------------------------
// Test server
// ---------------------------------------------------------------------------

/// A running `hexdb_api` process with its own temporary directory.
/// A blocking HTTP client builder with the TLS crypto provider installed
/// (reqwest panics without one). Every test client starts here.
pub fn http() -> reqwest::blocking::ClientBuilder {
    hexdb_core::crypt::install_tls_provider();
    Client::builder()
}

pub struct TestServer {
    dir: Option<TempDir>,
    child: Option<Child>,
    base_url: String,
    launches: u32,
    /// Sends the admin's session token with every request.
    client: Client,
    /// Sends no credentials.
    anon: Client,
    token: Option<String>,
    options: TestOptions,
    /// How long the last launch took from spawning the process until /health answered.
    last_startup: Duration,
}

/// Settings for a test server. The defaults give an isolated single hex.
#[derive(Debug, Clone, Default)]
pub struct TestOptions {
    /// Lattice name; defaults to a name unique to this server.
    pub lattice: Option<String>,
    /// Discovery port; defaults to a free port chosen at each launch.
    pub discovery_port: Option<u16>,
    /// Discovery endpoints of other test servers to probe.
    pub peers: Vec<String>,
    /// RAM in MB, which also ranks hexes in elections (default 1024).
    pub ram_mb: Option<u64>,
    /// Role preference: auto, overseer, harvester or replicant.
    pub role: Option<String>,
    /// Seconds between discovery rounds (default 10).
    pub discovery_interval_seconds: Option<u64>,
    /// Extra TOML appended to the config (whole sections only).
    pub extra_toml: String,
    /// Extra `key = value` lines for the `[network]` section.
    pub network_toml: String,
    /// Extra lines for the `[identity]` section (e.g. `region = "iad"`).
    pub identity_toml: String,
    /// Extra `key = value` lines for the `[storage]` section.
    pub storage_toml: String,
    /// Extra `key = value` lines for the `[security]` section.
    pub security_toml: String,
    /// `storage.disk_mb` (default 1024).
    pub disk_mb: Option<u64>,
    /// Don't configure an admin password (HexDB generates one) and don't sign in.
    pub no_admin_password: bool,
    /// Serve HTTPS with this certificate: (PEM chain, PEM key). The
    /// certificate is also trusted as the CA, by the harness and by the server
    /// when it talks to other hexes.
    pub tls: Option<(String, String)>,
    /// Storage key (default: [`TEST_ENCRYPTION_KEY`]) and previous keys.
    pub encryption_key: Option<String>,
    pub previous_encryption_keys: Vec<String>,
    /// Extra environment variables for the server process (e.g. debug hooks).
    pub env: Vec<(String, String)>,
    /// Run this `hexdb_api` binary instead of [`server_bin`] (the benchmark compares versions).
    pub server_bin: Option<PathBuf>,
}

/// A self-signed certificate for localhost and 127.0.0.1: (PEM cert, PEM key).
pub fn self_signed_certificate() -> Result<(String, String)> {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string(), "127.0.0.1".to_string()])?;
    Ok((cert.cert.pem(), cert.signing_key.serialize_pem()))
}

impl TestServer {
    /// Create a fresh directory and start an isolated server in it.
    pub fn start() -> Result<Self> {
        Self::start_with(TestOptions::default())
    }

    /// Create a fresh directory and start a server with the given options.
    pub fn start_with(options: TestOptions) -> Result<Self> {
        let mut server = Self::create(options)?;
        server.launch()?;
        Ok(server)
    }

    /// Create a fresh directory and a server with the given options, not started yet.
    pub fn create(options: TestOptions) -> Result<Self> {
        // HEXDB_TEST_DIR puts test servers in a known folder (CI keeps their logs from there).
        let dir = match std::env::var_os("HEXDB_TEST_DIR") {
            Some(base) => {
                fs::create_dir_all(&base)?;
                tempfile::Builder::new().prefix("hexdb-test-").tempdir_in(base)?
            }
            None => tempfile::Builder::new().prefix("hexdb-test-").tempdir()?,
        };
        // Which test this server belongs to (test threads are named after their test).
        let _ = fs::write(dir.path().join("test.txt"), thread::current().name().unwrap_or("unnamed"));
        let mut server = Self {
            dir: Some(dir),
            child: None,
            base_url: String::new(),
            launches: 0,
            client: http().timeout(Duration::from_secs(10)).build()?,
            anon: http().timeout(Duration::from_secs(10)).build()?,
            token: None,
            last_startup: Duration::ZERO,
            options,
        };
        server.client = server.client_builder()?.build()?;
        server.anon = server.client_builder()?.build()?;
        Ok(server)
    }

    /// A free TCP port, e.g. to give a test server a known discovery port.
    pub fn free_port() -> Result<u16> {
        free_port()
    }

    /// The test's temporary directory (contains hexdb.toml, server.log, and data/).
    pub fn dir(&self) -> &Path {
        self.dir.as_ref().expect("test dir").path()
    }

    /// The server's storage directory.
    pub fn data_dir(&self) -> PathBuf {
        self.dir().join("data")
    }

    /// The newest write-ahead log segment, if any.
    pub fn newest_wal_segment(&self) -> Option<PathBuf> {
        let mut segments: Vec<PathBuf> = fs::read_dir(self.data_dir().join("wal"))
            .ok()?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "wal"))
            .collect();
        segments.sort();
        segments.pop()
    }

    /// Combined server output across all launches.
    pub fn log_path(&self) -> PathBuf {
        self.dir().join("server.log")
    }

    pub fn is_running(&self) -> bool {
        self.child.is_some()
    }

    /// True once the server process has ended (on its own or killed); forgets it then.
    pub fn has_exited(&mut self) -> bool {
        match self.child.as_mut().map(|c| c.try_wait()) {
            None => true,
            Some(Ok(Some(_))) => {
                self.child = None;
                true
            }
            _ => false,
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    /// Start the server process (again) on fresh ports, reusing the same data directory.
    /// Retries if a port was taken between choosing and binding it.
    pub fn launch(&mut self) -> Result<()> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            match self.try_launch() {
                Ok(()) => return Ok(()),
                Err(e) if attempt < 3 && e.to_string().contains("Failed to bind") => continue,
                Err(e) => return Err(e),
            }
        }
    }

    fn try_launch(&mut self) -> Result<()> {
        if self.child.is_some() {
            bail!("Server is already running");
        }

        let api = free_port()?;
        let discovery = match self.options.discovery_port {
            Some(port) => port,
            None => free_port()?,
        };
        let lattice = self.options.lattice.clone().unwrap_or_else(|| {
            self.dir()
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        });
        let peers = self
            .options
            .peers
            .iter()
            .map(|p| format!("\"{}\"", p))
            .collect::<Vec<_>>()
            .join(", ");
        let ram_mb = self.options.ram_mb.unwrap_or(1024);
        let interval = self.options.discovery_interval_seconds.unwrap_or(10);
        let role = self.options.role.clone().unwrap_or_else(|| "auto".into());

        // Background tasks run hourly so they don't interfere unless a test triggers them.
        // Local port scanning is off so tests never touch a developer's running server.
        let config = format!(
            r#"[network]
api_endpoint = "127.0.0.1:{api}"
discovery_endpoint = "127.0.0.1:{discovery}"
lattice_name = "{lattice}"
peers = [{peers}]
scan_local_ports = false
discovery_interval_seconds = {interval}
{network_extra}

[identity]
role = "{role}"
{identity_extra}

[memory]
ram_mb = {ram_mb}
ttl_scan_frequency = 3600
vertex_integrity_check_frequency = 3600

[storage]
path = "./data"
disk_mb = {disk_mb}
encryption_key = "{key}"
previous_encryption_keys = [{previous}]
compaction_frequency = 3600
wal_flush_check_frequency = 3600
{storage_extra}

[ui]
path = "./no-ui"

[security]
admin_login = "{admin}"
admin_password = "{password}"
admin_email = "admin@example.com"
{first_password}{security_extra}
"#,
            key = self.options.encryption_key.as_deref().unwrap_or(TEST_ENCRYPTION_KEY),
            previous = self.options.previous_encryption_keys.iter().map(|k| format!("\"{}\"", k)).collect::<Vec<_>>().join(", "),
            admin = TEST_ADMIN_LOGIN,
            network_extra = self.options.network_toml,
            identity_extra = self.options.identity_toml,
            storage_extra = self.options.storage_toml,
            security_extra = self.options.security_toml,
            // Tests sign in with the configured password over and over; a test of the
            // one-time first password turns it back on in `security_toml`.
            first_password = if self.options.security_toml.contains("change_first_password") { "" } else { "change_first_password = false\n" },
            disk_mb = self.options.disk_mb.unwrap_or(1024),
            password = if self.options.no_admin_password { "" } else { TEST_ADMIN_PASSWORD },
        ) + &self.options.extra_toml;
        let config = match &self.options.tls {
            Some((cert, key)) => {
                fs::write(self.dir().join("cert.pem"), cert)?;
                fs::write(self.dir().join("key.pem"), key)?;
                config + "\n[tls]\ncert_file = \"./cert.pem\"\nkey_file = \"./key.pem\"\nca_file = \"./cert.pem\"\n"
            }
            None => config,
        };
        let config_path = self.dir().join("hexdb.toml");
        fs::write(&config_path, config)?;

        self.launches += 1;
        let mut log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log_path())?;
        use std::io::Write;
        writeln!(log, "\n===== launch {} =====", self.launches)?;

        let bin = match &self.options.server_bin {
            Some(path) => path.clone(),
            None => server_bin()?,
        };
        let mut cmd = Command::new(bin);
        cmd.arg("--config")
            .arg(&config_path)
            .current_dir(self.dir())
            .env("RUST_LOG", "info")
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        // Keep the developer's HEXDB_* settings out of the test server.
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("HEXDB_") {
                cmd.env_remove(&key);
            }
        }
        // Test servers don't ask GitHub for new releases.
        cmd.env("HEXDB_UPDATES__CHECK", "false");
        for (key, value) in &self.options.env {
            cmd.env(key, value);
        }

        let spawned = Instant::now();
        self.child = Some(cmd.spawn().context("Failed to start hexdb_api")?);
        let scheme = if self.options.tls.is_some() { "https" } else { "http" };
        self.base_url = format!("{}://127.0.0.1:{}", scheme, api);

        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            if let Some(status) = self.child.as_mut().unwrap().try_wait()? {
                self.child = None;
                // The error comes before any backtrace (CI sets RUST_BACKTRACE),
                // so name it from this launch's whole log, not just its tail:
                // `launch` retries "Failed to bind" (another test took the port).
                let this_launch = self.launch_log();
                let error = this_launch
                    .lines()
                    .find(|l| l.starts_with("Error:"))
                    .or_else(|| this_launch.lines().find(|l| l.contains("ERROR")))
                    .unwrap_or("(no error line)")
                    .to_string();
                bail!(
                    "Server exited during startup ({}): {}. Log tail:\n{}",
                    status,
                    error.trim(),
                    self.log_tail(30)
                );
            }
            // Tests run in parallel, so another test's server can answer on
            // this port while ours is still failing to bind it: only a server
            // whose runtime file names our process and port is ours.
            if self.health_ok() && self.runtime_is_ours(api) {
                self.last_startup = spawned.elapsed();
                if !self.options.no_admin_password {
                    self.sign_in()?;
                }
                return Ok(());
            }
            if Instant::now() > deadline {
                self.kill();
                bail!("Server did not become healthy within {:?}. Log tail:\n{}", STARTUP_TIMEOUT, self.log_tail(30));
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// The server process's ID while it runs.
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    /// True if this test's server wrote its runtime file for this port.
    fn runtime_is_ours(&self, api: u16) -> bool {
        let Some(pid) = self.child.as_ref().map(Child::id) else { return false };
        RuntimeInfo::read(&self.data_dir())
            .ok()
            .flatten()
            .is_some_and(|info| info.pid == pid && info.api_endpoint.ends_with(&format!(":{}", api)))
    }

    /// A client builder that trusts this server's test certificate, if any.
    fn client_builder(&self) -> Result<reqwest::blocking::ClientBuilder> {
        let mut builder = http().timeout(Duration::from_secs(10));
        if let Some((cert, _)) = &self.options.tls {
            builder = builder.add_root_certificate(reqwest::Certificate::from_pem(cert.as_bytes())?);
        }
        Ok(builder)
    }

    /// Sign in as the test administrator and send that session with every
    /// request. Replicas only have users after their first sync: wait until the
    /// hex is ready (its data copied) first, so early attempts don't fail and
    /// trip the sign-in throttle (429); then retry what still fails.
    fn sign_in(&mut self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline && !self.anon.get(self.url("/ready")).send().is_ok_and(|r| r.status().is_success()) {
            thread::sleep(Duration::from_millis(100));
        }
        loop {
            let res = self
                .anon
                .post(self.url("/auth/login"))
                .json(&serde_json::json!({ "login": TEST_ADMIN_LOGIN, "password": TEST_ADMIN_PASSWORD, "return_token": true }))
                .send()?;
            if res.status() == reqwest::StatusCode::FORBIDDEN {
                // A one-time first password (a test turned `change_first_password` on):
                // the test signs in itself, so the server stays without a session here.
                let body: Value = res.json().unwrap_or_default();
                if body["error"]["code"] == "password_change_required" {
                    return Ok(());
                }
                bail!("Could not sign in as the test admin: 403 {}", body);
            }
            if res.status().is_success() {
                let body: Value = res.json()?;
                let token = body["token"].as_str().ok_or_else(|| anyhow!("login returned no token: {}", body))?.to_string();
                let mut headers = reqwest::header::HeaderMap::new();
                headers.insert(reqwest::header::AUTHORIZATION, format!("Bearer {}", token).parse()?);
                self.client = self.client_builder()?.default_headers(headers).build()?;
                self.token = Some(token);
                return Ok(());
            }
            if Instant::now() > deadline {
                bail!("Could not sign in as the test admin: {} {}", res.status(), res.text().unwrap_or_default());
            }
            thread::sleep(Duration::from_millis(200));
        }
    }

    /// Change the options used by the next [`launch`](Self::launch).
    pub fn set_options(&mut self, options: TestOptions) {
        self.options = options;
    }

    /// The test administrator's session token.
    pub fn token(&self) -> &str {
        self.token.as_deref().unwrap_or_default()
    }

    /// Send a request with the given bearer token (`None`: no credentials).
    pub fn request_as(
        &self,
        token: Option<&str>,
        method: Method,
        path: &str,
        body: Option<&Value>,
        headers: &[(&str, &str)],
    ) -> Result<ApiResponse> {
        let mut builder = self.anon.request(method, self.url(path));
        if let Some(token) = token {
            builder = builder.bearer_auth(token);
        }
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        if let Some(body) = body {
            builder = builder.json(body);
        }
        let res = builder.send()?;
        let status = res.status();
        let headers = res.headers().clone();
        let text = res.text()?;
        let body = if text.is_empty() { Value::Null } else { serde_json::from_str(&text).unwrap_or(Value::String(text)) };
        Ok(ApiResponse { status, headers, body })
    }

    /// Create a user with these roles and return an API key for them.
    pub fn user_with_roles(&self, login: &str, roles: Value) -> Result<String> {
        let password = "Sturdy test passphrase 2026".to_string();
        let res = self.request(
            Method::POST,
            "/users",
            Some(&serde_json::json!({ "login": login, "password": password, "email_address": format!("{}@example.com", login), "roles": roles })),
            &[],
        )?;
        if !res.status.is_success() {
            bail!("Creating user {} returned {}: {}", login, res.status, res.body);
        }
        let login_res = self.request_as(
            None,
            Method::POST,
            "/auth/login",
            Some(&serde_json::json!({ "login": login, "password": password, "return_token": true })),
            &[],
        )?;
        let session = login_res.body["token"].as_str().ok_or_else(|| anyhow!("no token: {}", login_res.body))?.to_string();
        let key = self.request_as(Some(&session), Method::POST, "/auth/keys", Some(&serde_json::json!({ "name": "test" })), &[])?;
        key.body["key"].as_str().map(String::from).ok_or_else(|| anyhow!("no key: {}", key.body))
    }

    /// A user's ID (its reference in connections), by login, from the user list.
    pub fn principal_ref(&self, login: &str) -> Result<String> {
        let users = self.request(Method::GET, "/users", None, &[])?.body;
        let list = users.as_array().or_else(|| users["users"].as_array()).cloned().unwrap_or_default();
        list.iter().find(|u| u["login"] == login).and_then(|u| u["id"].as_str()).map(String::from).ok_or_else(|| anyhow!("no user {}", login))
    }

    fn health_ok(&self) -> bool {
        self.anon
            .get(self.url("/health"))
            .send()
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    }

    /// Stop the server gracefully through the token-protected shutdown endpoint.
    pub fn stop(&mut self) -> Result<()> {
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };

        let info = RuntimeInfo::read(&self.data_dir())?
            .ok_or_else(|| anyhow!("Runtime file missing; cannot request shutdown"))?;
        self.client
            .post(self.url("/shutdown"))
            .header(SHUTDOWN_TOKEN_HEADER, &info.shutdown_token)
            .send()?
            .error_for_status()?;

        let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        loop {
            if child.try_wait()?.is_some() {
                return Ok(());
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                bail!("Server did not stop within {:?}", SHUTDOWN_TIMEOUT);
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Kill the server immediately, simulating a crash or power loss.
    pub fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Graceful stop followed by a new launch on the same data.
    pub fn restart(&mut self) -> Result<()> {
        self.stop()?;
        self.launch()
    }

    /// Gracefully upgrade this isolated test server in place, preserving its data.
    pub fn upgrade_to(&mut self, binary: PathBuf) -> Result<()> {
        self.stop()?;
        self.options.server_bin = Some(binary);
        self.launch()
    }

    /// Time from spawning the process until /health answered, for the last launch.
    pub fn last_startup(&self) -> Duration {
        self.last_startup
    }

    /// Hard kill followed by a new launch on the same data.
    pub fn crash_and_restart(&mut self) -> Result<()> {
        self.kill();
        self.launch()
    }

    /// The last `lines` lines of the server log.
    /// The server log since the latest launch.
    fn launch_log(&self) -> String {
        let text = fs::read_to_string(self.log_path()).unwrap_or_default();
        let marker = format!("===== launch {} =====", self.launches);
        match text.rfind(&marker) {
            Some(at) => text[at..].to_string(),
            None => text,
        }
    }

    pub fn log_tail(&self, lines: usize) -> String {
        let text = fs::read_to_string(self.log_path()).unwrap_or_default();
        let all: Vec<&str> = text.lines().collect();
        all[all.len().saturating_sub(lines)..].join("\n")
    }

    // -----------------------------------------------------------------------
    // HTTP helpers
    // -----------------------------------------------------------------------

    pub fn get(&self, path: &str) -> Result<Response> {
        Ok(self.client.get(self.url(path)).send()?)
    }

    /// Send any request and return the status, headers and JSON body
    /// (`Value::Null` for empty bodies). Errors are not treated as failures.
    pub fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        headers: &[(&str, &str)],
    ) -> Result<ApiResponse> {
        let mut builder = self.client.request(method, self.url(path));
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        if let Some(body) = body {
            builder = builder.json(body);
        }
        let res = builder.send()?;
        let status = res.status();
        let headers = res.headers().clone();
        let text = res.text()?;
        let body = if text.is_empty() { Value::Null } else { serde_json::from_str(&text).unwrap_or(Value::String(text)) };
        Ok(ApiResponse { status, headers, body })
    }

    /// An admin request that may take longer than the client's usual 10 seconds
    /// (a script's first run starts its runtime, slow on a cold CI machine).
    pub fn request_slow(&self, method: Method, path: &str, body: Option<&Value>, timeout: Duration) -> Result<ApiResponse> {
        let mut builder = self.client.request(method, self.url(path)).timeout(timeout);
        if let Some(body) = body {
            builder = builder.json(body);
        }
        let res = builder.send()?;
        let status = res.status();
        let headers = res.headers().clone();
        let text = res.text()?;
        let body = if text.is_empty() { Value::Null } else { serde_json::from_str(&text).unwrap_or(Value::String(text)) };
        Ok(ApiResponse { status, headers, body })
    }

    /// Insert a document and return its ID.
    pub fn insert(&self, tessellation: &str, doc: &Value) -> Result<String> {
        self.insert_with_query(tessellation, "", doc)
    }

    /// Insert a document with a query string (e.g. `"?ttl=60"`) and return its ID.
    pub fn insert_with_query(&self, tessellation: &str, query: &str, doc: &Value) -> Result<String> {
        let res = self.request(Method::POST, &format!("/{}{}", tessellation, query), Some(doc), &[])?;
        if res.status != StatusCode::CREATED {
            bail!("Insert returned {}: {}", res.status, res.body);
        }
        res.body
            .get("id")
            .and_then(Value::as_str)
            .map(String::from)
            .ok_or_else(|| anyhow!("Insert response has no id: {}", res.body))
    }

    /// Insert a document without reading its ID. Safe to call from several threads.
    pub fn post_document(&self, tessellation: &str, doc: &Value) -> Result<()> {
        self.client
            .post(self.url(&format!("/{}", tessellation)))
            .json(doc)
            .send()?
            .error_for_status()?;
        Ok(())
    }

    /// Fetch a document. Returns `None` when it doesn't exist.
    pub fn get_doc(&self, tessellation: &str, id: &str) -> Result<Option<Value>> {
        let res = self.get(&format!("/{}/{}", tessellation, id))?;
        if res.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(res.error_for_status()?.json()?))
    }

    /// Partially update a document. `doc` must include `"id"`.
    pub fn patch(&self, tessellation: &str, doc: &Value) -> Result<()> {
        let id = doc.get("id").and_then(Value::as_str).ok_or_else(|| anyhow!("patch needs an id"))?;
        self.client
            .patch(self.url(&format!("/{}/{}", tessellation, id)))
            .json(doc)
            .send()?
            .error_for_status()?;
        Ok(())
    }

    pub fn delete(&self, tessellation: &str, id: &str) -> Result<()> {
        self.client
            .delete(self.url(&format!("/{}/{}", tessellation, id)))
            .send()?
            .error_for_status()?;
        Ok(())
    }

    /// Number of documents in a tessellation (errors if it doesn't exist).
    pub fn count(&self, tessellation: &str) -> Result<usize> {
        let body: Value = self.get(&format!("/{}/count", tessellation))?.error_for_status()?.json()?;
        body.get("count")
            .and_then(Value::as_u64)
            .map(|c| c as usize)
            .with_context(|| format!("Unexpected count response: {}", body))
    }

    /// POST a JSON body and return the status code without treating errors as failures.
    pub fn post_status(&self, path: &str, body: &Value) -> Result<StatusCode> {
        Ok(self.client.post(self.url(path)).json(body).send()?.status())
    }

    /// Delete a tessellation and all of its documents.
    pub fn delete_tessellation(&self, name: &str) -> Result<()> {
        self.client
            .delete(self.url(&format!("/tessellations/{}", name)))
            .send()?
            .error_for_status()?;
        Ok(())
    }

    /// Flush in-memory documents to SSTables.
    pub fn flush(&self) -> Result<()> {
        self.client.post(self.url("/flush")).send()?.error_for_status()?;
        Ok(())
    }

    /// Send raw bytes as the body (a file upload) and return the JSON response.
    pub fn send_bytes(&self, method: Method, path: &str, bytes: Vec<u8>, headers: &[(&str, &str)]) -> Result<ApiResponse> {
        let mut builder = self.client.request(method, self.url(path)).timeout(Duration::from_secs(120)).body(bytes);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let res = builder.send()?;
        let status = res.status();
        let headers = res.headers().clone();
        let text = res.text()?;
        let body = if text.is_empty() { Value::Null } else { serde_json::from_str(&text).unwrap_or(Value::String(text)) };
        Ok(ApiResponse { status, headers, body })
    }

    /// Send raw bytes as another user (`None`: no credentials).
    pub fn send_bytes_as(&self, token: Option<&str>, method: Method, path: &str, bytes: Vec<u8>) -> Result<ApiResponse> {
        let mut builder = self.anon.request(method, self.url(path)).timeout(Duration::from_secs(120)).body(bytes);
        if let Some(token) = token {
            builder = builder.bearer_auth(token);
        }
        let res = builder.send()?;
        let status = res.status();
        let headers = res.headers().clone();
        let text = res.text()?;
        let body = if text.is_empty() { Value::Null } else { serde_json::from_str(&text).unwrap_or(Value::String(text)) };
        Ok(ApiResponse { status, headers, body })
    }

    /// GET a raw response body (a file download): status, headers and bytes.
    pub fn get_bytes(&self, path: &str, headers: &[(&str, &str)]) -> Result<(StatusCode, HeaderMap, Vec<u8>)> {
        let mut builder = self.client.get(self.url(path)).timeout(Duration::from_secs(120));
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let res = builder.send()?;
        let status = res.status();
        let headers = res.headers().clone();
        Ok((status, headers, res.bytes()?.to_vec()))
    }

    /// Like [`TestServer::get_bytes`], with an API key or session token, or none (anonymous).
    pub fn get_bytes_as(&self, token: Option<&str>, path: &str, headers: &[(&str, &str)]) -> Result<(StatusCode, HeaderMap, Vec<u8>)> {
        let mut builder = self.anon.get(self.url(path)).timeout(Duration::from_secs(120));
        if let Some(token) = token {
            builder = builder.bearer_auth(token);
        }
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let res = builder.send()?;
        let status = res.status();
        let headers = res.headers().clone();
        Ok((status, headers, res.bytes()?.to_vec()))
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let failed = thread::panicking();
        if failed {
            eprintln!("---- server log tail ({}) ----\n{}", self.log_path().display(), self.log_tail(60));
        }
        self.kill();

        if failed || std::env::var_os("HEXDB_TEST_KEEP").is_some() {
            if let Some(dir) = self.dir.take() {
                eprintln!("Keeping test directory {}", dir.keep().display());
            }
        }
    }
}

/// Read a document field. Accepts both the current tagged format
/// (`{"type": "...", "value": ...}` under `data`) and plain JSON, so tests
/// keep working when the API starts returning plain documents.
/// A response from [`TestServer::request`].
#[derive(Debug)]
pub struct ApiResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Value,
}

impl ApiResponse {
    /// True if the response was replayed from an idempotency record.
    pub fn replayed(&self) -> bool {
        self.headers.get("idempotent-replayed").is_some_and(|v| v == "true")
    }

    /// The error code from an error response.
    pub fn error_code(&self) -> Option<&str> {
        self.body.pointer("/error/code").and_then(Value::as_str)
    }
}

pub fn field(doc: &Value, name: &str) -> Option<Value> {
    let data = doc.get("data").unwrap_or(doc);
    data.get(name).map(untag)
}

/// Recursively convert tagged values (`{"type": "...", "value": ...}`) to plain JSON.
pub fn untag(value: &Value) -> Value {
    match value {
        Value::Object(map) if map.len() <= 2 && map.get("type").is_some_and(Value::is_string) => {
            match map.get("value") {
                Some(inner) => untag(inner),
                None => Value::Null, // {"type": "Null"}
            }
        }
        Value::Object(map) => Value::Object(map.iter().map(|(k, v)| (k.clone(), untag(v))).collect()),
        Value::Array(items) => Value::Array(items.iter().map(untag).collect()),
        other => other.clone(),
    }
}

/// What the simulated Slack does with the next message.
#[derive(Clone, Copy)]
pub enum SlackReply {
    Ok,
    Archived,
    /// 429 with Retry-After in seconds.
    Throttled(u64),
    /// Read the message, then drop the connection without answering.
    Close,
}

/// A simulated Slack incoming webhook: answers each message with the next scripted
/// reply (`Ok` once the script runs out) and keeps every message body it read.
pub struct SimulatedSlack {
    pub base: String,
    received: Arc<Mutex<Vec<String>>>,
    script: Arc<Mutex<VecDeque<SlackReply>>>,
    /// Messages accepted per second before a 429 (Slack allows about one), and the
    /// current window: its start and how many it accepted.
    limit: Arc<Mutex<Option<(u32, Instant, u32)>>>,
    posted: Arc<std::sync::atomic::AtomicUsize>,
}

impl SimulatedSlack {
    pub fn start() -> Result<SimulatedSlack> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let base = format!("http://{}", listener.local_addr()?);
        let (received, script) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(VecDeque::new())));
        let limit = Arc::new(Mutex::new(None::<(u32, Instant, u32)>));
        let posted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (sink, replies, window, accepted) = (received.clone(), script.clone(), limit.clone(), posted.clone());
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; length];
                if reader.read_exact(&mut body).is_err() {
                    continue;
                }
                sink.lock().unwrap().push(String::from_utf8_lossy(&body).to_string());
                let mut reply = replies.lock().unwrap().pop_front().unwrap_or(SlackReply::Ok);
                if let (SlackReply::Ok, Some((per_second, start, accepted))) = (reply, window.lock().unwrap().as_mut()) {
                    if start.elapsed() >= Duration::from_secs(1) {
                        (*start, *accepted) = (Instant::now(), 0);
                    }
                    if *accepted >= *per_second {
                        reply = SlackReply::Throttled(1);
                    } else {
                        *accepted += 1;
                    }
                }
                let (status, headers, text) = match reply {
                    SlackReply::Ok => {
                        accepted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        ("200 OK", String::new(), "ok")
                    }
                    SlackReply::Archived => ("410 Gone", String::new(), "channel_is_archived"),
                    SlackReply::Throttled(seconds) => ("429 Too Many Requests", format!("retry-after: {seconds}\r\n"), "rate_limited"),
                    SlackReply::Close => continue,
                };
                let mut stream = reader.into_inner();
                let _ = stream.write_all(format!("HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n{headers}\r\n{text}", text.len()).as_bytes());
            }
        });
        Ok(SimulatedSlack { base, received, script, limit, posted })
    }

    pub fn webhook(&self, name: &str) -> String {
        format!("{}/services/T0/B0/{name}", self.base)
    }

    /// Accept at most `per_second` messages a second and answer the rest 429 with
    /// Retry-After: 1, as Slack rate limits a webhook; `None` lifts the limit.
    pub fn limit(&self, per_second: Option<u32>) {
        *self.limit.lock().unwrap() = per_second.map(|n| (n, Instant::now(), 0));
    }

    /// Messages answered 200 (throttled and refused ones are received but not posted).
    pub fn posted(&self) -> usize {
        self.posted.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn then(&self, replies: &[SlackReply]) {
        self.script.lock().unwrap().extend(replies.iter().copied());
    }

    pub fn count(&self) -> usize {
        self.received.lock().unwrap().len()
    }

    pub fn messages(&self) -> Vec<String> {
        self.received.lock().unwrap().clone()
    }

    pub fn message(&self, i: usize) -> Value {
        serde_json::from_str(&self.received.lock().unwrap()[i]).unwrap_or(Value::Null)
    }
}

/// A simulated HubSpot account for import tests: contacts served by HubSpot's CRM v3
/// list and search endpoints, two to a page, to the right bearer token only.
pub struct SimulatedHubSpot {
    pub base: String,
    contacts: Arc<Mutex<Vec<Value>>>,
    requests: Arc<Mutex<Vec<String>>>,
}

impl SimulatedHubSpot {
    pub fn start(token: &str) -> Result<SimulatedHubSpot> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let base = format!("http://{}", listener.local_addr()?);
        let (contacts, requests) = (Arc::new(Mutex::new(Vec::<Value>::new())), Arc::new(Mutex::new(Vec::new())));
        let (served, seen, token) = (contacts.clone(), requests.clone(), format!("bearer {}", token.to_ascii_lowercase()));
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream);
                let (mut length, mut line, mut authorized) = (0, String::new(), false);
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                        break;
                    }
                    let lower = header.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap_or(0);
                    }
                    authorized |= lower.strip_prefix("authorization:").is_some_and(|v| v.trim() == token);
                }
                let mut body = vec![0; length];
                if reader.read_exact(&mut body).is_err() {
                    continue;
                }
                seen.lock().unwrap().push(line.trim().to_string());
                let target = line.split(' ').nth(1).unwrap_or_default().to_string();
                let url = reqwest::Url::parse(&format!("http://x{target}")).unwrap();
                let query: std::collections::HashMap<String, String> = url.query_pairs().into_owned().collect();
                let modified = |c: &Value| c["updatedAt"].as_str().and_then(|t| t.parse::<jiff::Timestamp>().ok()).map_or(0, |t| t.as_millisecond());
                let (status, reply) = if !authorized {
                    ("401 Unauthorized", serde_json::json!({ "status": "error" }))
                } else if url.path() == "/crm/v3/objects/contacts" {
                    let items: Vec<Value> = if query.get("archived").map(String::as_str) == Some("true") { Vec::new() } else { served.lock().unwrap().clone() };
                    ("200 OK", Self::page(&items, query.get("after").and_then(|a| a.parse().ok()).unwrap_or(0)))
                } else if url.path() == "/crm/v3/objects/contacts/search" {
                    let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let since: i64 = request["filterGroups"][0]["filters"][0]["value"].as_str().and_then(|v| v.parse().ok()).unwrap_or(0);
                    let mut items: Vec<Value> = served.lock().unwrap().iter().filter(|c| modified(c) >= since).cloned().collect();
                    items.sort_by_key(modified);
                    ("200 OK", Self::page(&items, request["after"].as_str().and_then(|a| a.parse().ok()).unwrap_or(0)))
                } else {
                    ("404 Not Found", serde_json::json!({}))
                };
                let reply = reply.to_string();
                let mut stream = reader.into_inner();
                let _ = stream.write_all(format!("HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}", reply.len()).as_bytes());
            }
        });
        Ok(SimulatedHubSpot { base, contacts, requests })
    }

    fn page(items: &[Value], after: usize) -> Value {
        let end = (after + 2).min(items.len());
        let mut body = serde_json::json!({ "results": items[after.min(end)..end] });
        if end < items.len() {
            body["paging"] = serde_json::json!({ "next": { "after": end.to_string() } });
        }
        body
    }

    /// Add or change a contact, modified now.
    pub fn put(&self, id: &str, properties: Value) {
        let now = jiff::Timestamp::now().to_string();
        let mut properties = properties;
        properties["lastmodifieddate"] = Value::String(now.clone());
        let contact = serde_json::json!({ "id": id, "properties": properties, "updatedAt": now, "archived": false });
        let mut contacts = self.contacts.lock().unwrap();
        match contacts.iter_mut().find(|c| c["id"] == id) {
            Some(existing) => *existing = contact,
            None => contacts.push(contact),
        }
    }

    pub fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}
