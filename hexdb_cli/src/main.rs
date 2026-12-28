use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use hexdb_core::{
    load_config_from, runtime::local_base_url_with, user_config_dir, HexConfig, RuntimeInfo, CONFIG_FILE_NAME, LOCAL_CONFIG_FILE_NAME,
    SHUTDOWN_TOKEN_HEADER,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

mod api;
mod config;
mod deletes;
mod docs;
mod files;
mod lattice;
mod service;
mod supervise;

#[derive(Parser)]
#[command(name = "hexdb", about = " ⌬  HexDB CLI", version)]
struct Cli {
    /// Path to hexdb.toml. Defaults to $HEXDB_CONFIG, ./hexdb.toml, or hexdb.toml next to the executable.
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,

    /// API key (or session token) for commands that need credentials, such as
    /// `status`. Create one on the admin UI's Account page. Prefer the
    /// HEXDB_TOKEN environment variable to keep it out of shell history.
    #[arg(long, global = true, env = "HEXDB_TOKEN", hide_env_values = true)]
    token: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Create a private configuration with a new encryption key (hexdb start does this on first use)
    Init {
        /// Folder for hexdb.toml, hexdb.local.toml and the data. Defaults to the
        /// user's HexDB folder (%LOCALAPPDATA%\HexDB, ~/Library/Application
        /// Support/HexDB or ~/.config/hexdb), or the folder of --config.
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Start the HexDB server
    Start {
        /// Run in the background. Output goes to hexdb.log in the data directory.
        #[arg(short, long)]
        silent: bool,

        /// Path to the hexdb_api server binary. Defaults to the one next to this CLI, then PATH.
        #[arg(long, env = "HEXDB_SERVER_BIN")]
        server_bin: Option<PathBuf>,

        /// In the background, don't restart the server if it crashes.
        #[arg(long)]
        no_restart: bool,
    },
    /// Run HexDB as a Windows service (install, uninstall, start, stop, status)
    Service {
        #[command(subcommand)]
        action: ServiceCommand,
    },
    /// Run the server and restart it if it crashes (used by `start --silent`)
    #[command(hide = true)]
    Supervise {
        #[arg(long)]
        server: PathBuf,
        #[arg(long)]
        log: PathBuf,
    },
    /// Stop a running HexDB server gracefully
    Stop {
        /// Seconds to wait for the server to stop
        #[arg(long, default_value_t = 30)]
        timeout: u64,

        /// Kill the server if it can't be stopped gracefully. Unflushed writes may be lost.
        #[arg(long)]
        force: bool,
    },
    /// Give a user (the first administrator by default) a new password, from the server's machine
    ResetPassword {
        /// The user's login. Defaults to security.admin_login from the config.
        #[arg(short, long)]
        login: Option<String>,
        /// Also turn off the user's MFA (lost authenticator and backup codes)
        #[arg(long)]
        mfa_off: bool,
    },
    /// Check server health
    Health {
        /// Server address, e.g. 127.0.0.1:7700. Defaults to network.api_endpoint from the config.
        #[arg(short, long)]
        url: Option<String>,
    },
    /// Show server status and metrics
    Status {
        /// Server address, e.g. 127.0.0.1:7700. Defaults to network.api_endpoint from the config.
        #[arg(short, long)]
        url: Option<String>,
    },
    /// Manage plugins
    Plugins {
        #[command(subcommand)]
        sub: PluginCommand,
    },
    /// Run more hexes on this machine that join this lattice
    Lattice {
        #[command(subcommand)]
        sub: LatticeCommand,
    },
    /// Print a new random key for storage.encryption_key or network.lattice_secret
    Secret,
    /// Customer-managed keys: the storage key wrapped by AWS KMS or Azure Key Vault
    /// ([storage.key]; credentials from AWS_* or AZURE_* environment variables)
    Keys {
        #[command(subcommand)]
        sub: KeysCommand,
    },
    /// Run a SQL SELECT and print the rows as a table, or a DELETE ... WHERE (needs a token with read access; write to delete)
    Sql {
        /// The statement, e.g. "SELECT customer, COUNT(*) FROM orders GROUP BY customer"
        statement: String,
        /// A value for the next ? placeholder: JSON (42, true, "text") or plain text
        #[arg(short, long = "param")]
        params: Vec<String>,
        /// Print the server's JSON answer (every page) instead of a table
        #[arg(long)]
        json: bool,
        /// DELETE: only say what would go
        #[arg(long)]
        dry_run: bool,
        /// DELETE: refuse unless exactly this many documents and files would go (the cascade included)
        #[arg(long)]
        expect: Option<usize>,
        /// DELETE without a WHERE: yes, every document
        #[arg(long)]
        all: bool,
        /// Server address, e.g. 127.0.0.1:7700. Defaults to network.api_endpoint from the config.
        #[arg(short, long)]
        url: Option<String>,
    },
    /// Verify the audit trail's hash chain on the running server (needs an administrator's token)
    AuditVerify {
        /// Also check the trail against the write-once archive, read with the credentials in
        /// HEXDB_ARCHIVE_ACCESS_KEY_ID and HEXDB_ARCHIVE_SECRET_ACCESS_KEY (read-only ones;
        /// the server doesn't keep them)
        #[arg(long)]
        archive: bool,
        /// Server address, e.g. 127.0.0.1:7700. Defaults to network.api_endpoint from the config.
        #[arg(short, long)]
        url: Option<String>,
    },
    /// Back up the running server's data (needs a token with the maintenance permission)
    Backup {
        /// Folder name for the backup (default: date, time and sequence number)
        #[arg(long)]
        name: Option<String>,
        /// List existing backups instead of making one
        #[arg(long)]
        list: bool,
        /// Back up only what this hex holds (a sliced replica's part), instead of the
        /// whole lattice (which a replica without all of it passes to the Overseer)
        #[arg(long)]
        hex: bool,
        /// Server address, e.g. 127.0.0.1:7700. Defaults to network.api_endpoint from the config.
        #[arg(short, long)]
        url: Option<String>,
    },
    /// Rebuild a data folder as the lattice was at a moment, from what point-in-time restore
    /// shipped to an S3-compatible store (credentials: HEXDB_S3_ACCESS_KEY_ID and
    /// HEXDB_S3_SECRET_ACCESS_KEY, or AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY; with none,
    /// this machine's AWS identity for an AWS S3 endpoint)
    Restore {
        /// The store's endpoint, e.g. https://s3.us-east-1.amazonaws.com
        #[arg(long)]
        endpoint: String,
        #[arg(long)]
        bucket: String,
        /// Folder in the bucket (default: the lattice's name)
        #[arg(long)]
        prefix: Option<String>,
        #[arg(long, default_value = "us-east-1")]
        region: String,
        /// The moment to restore, RFC 3339 (e.g. 2026-11-23T14:05:00Z); default: the newest shipped
        #[arg(long)]
        until: Option<String>,
        /// An empty folder for the restored data
        #[arg(long)]
        to: PathBuf,
        /// Then open the restored folder as a hex, offline, and read everything back
        #[arg(long)]
        check: bool,
    },
    /// Prove a backup restores: check its files against the list it keeps, open a copy as a
    /// hex (offline, with this config's keys), read everything back, then delete the copy.
    /// Exits with an error unless everything matched.
    VerifyBackup {
        /// The backup folder (one of those `hexdb backup --list` shows)
        folder: PathBuf,
        /// Print the report as JSON
        #[arg(long)]
        json: bool,
    },
    /// Before starting a split lattice's backup taken at a cut: rewrite the partition map in
    /// partition 0's part to list only the hexes that took the parts, so one hex started on
    /// each part leads its partition (add the others afterwards)
    RestoreMap {
        /// Partition 0's part (a backup folder whose backup.json names the cut)
        folder: PathBuf,
    },
    /// Upload files to a files tessellation (needs a token with write access)
    Put {
        /// The files tessellation, e.g. media
        tessellation: String,
        /// Files (and with -r, folders) to upload
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// Folder to upload into, e.g. /photos/2024
        #[arg(long, default_value = "/")]
        to: String,
        /// Upload folders with their contents
        #[arg(short, long)]
        recursive: bool,
        /// Server address, e.g. 127.0.0.1:7700. Defaults to network.api_endpoint from the config.
        #[arg(short, long)]
        url: Option<String>,
    },
    /// Download a file from a files tessellation, by path (folder/name) or ID
    Get {
        tessellation: String,
        /// The file: photos/2024/IMG_1.jpg, or its ID
        file: String,
        /// Where to save it (a file or a folder; default: its name, here)
        #[arg(short, long)]
        out: Option<PathBuf>,
        /// An earlier version
        #[arg(long)]
        version: Option<u64>,
        /// Server address, e.g. 127.0.0.1:7700. Defaults to network.api_endpoint from the config.
        #[arg(short, long)]
        url: Option<String>,
    },
    /// Show or change the lattice configuration (storage backend, AI), its history, and roll back (needs an admin's token)
    Config {
        #[command(subcommand)]
        sub: ConfigCommand,
        /// Server address, e.g. 127.0.0.1:7700. Defaults to network.api_endpoint from the config.
        #[arg(short, long, global = true)]
        url: Option<String>,
    },
    /// Delete documents (by ID or --filter) or a folder of files, showing what
    /// would go first and asking (needs a token with write access)
    Rm {
        tessellation: String,
        /// Document IDs, or a folder of a files tessellation (starting with /)
        targets: Vec<String>,
        /// Delete the documents matching this filter, e.g. '{"status": "draft"}'
        #[arg(short, long)]
        filter: Option<String>,
        /// Delete every document in the tessellation (or the whole root folder)
        #[arg(long)]
        all: bool,
        /// With a folder: everything below it too
        #[arg(short, long)]
        recursive: bool,
        /// Don't ask (for scripts); the delete still fails if more would go than the preview counted
        #[arg(short, long)]
        yes: bool,
        /// Print the server's JSON answer
        #[arg(long)]
        json: bool,
        /// Idempotency key for the delete (default: a new one; a lost answer is retried with it)
        #[arg(long)]
        idempotency_key: Option<String>,
        /// Server address, e.g. 127.0.0.1:7700. Defaults to network.api_endpoint from the config.
        #[arg(short, long)]
        url: Option<String>,
    },
    /// Read and write documents: get, insert, replace, patch, upsert, update by filter (needs a token with write access)
    Doc {
        #[command(subcommand)]
        sub: DocCommand,
        /// Server address, e.g. 127.0.0.1:7700. Defaults to network.api_endpoint from the config.
        #[arg(short, long, global = true)]
        url: Option<String>,
    },
    /// Run a transaction: operations across tessellations, all or nothing
    Tx {
        /// {"operations": [...]} or the array of operations: JSON, @file.json, or - for standard input
        data: String,
        /// Idempotency key (default: a new one; a lost answer is retried with it)
        #[arg(long)]
        idempotency_key: Option<String>,
        #[arg(long)]
        json: bool,
        /// Server address, e.g. 127.0.0.1:7700. Defaults to network.api_endpoint from the config.
        #[arg(short, long)]
        url: Option<String>,
    },
    /// Show, check or set a tessellation's schema, including parent links (needs manage to set)
    Schema {
        #[command(subcommand)]
        sub: SchemaCommand,
        /// Server address, e.g. 127.0.0.1:7700. Defaults to network.api_endpoint from the config.
        #[arg(short, long, global = true)]
        url: Option<String>,
    },
    /// The delete history: list deletes, show one, restore it, or purge it for good
    Deletes {
        #[command(subcommand)]
        sub: DeletesCommand,
        /// Server address, e.g. 127.0.0.1:7700. Defaults to network.api_endpoint from the config.
        #[arg(short, long, global = true)]
        url: Option<String>,
    },
    /// List what's in a tessellation's trash
    Trash {
        tessellation: String,
        #[arg(long)]
        json: bool,
        /// Server address, e.g. 127.0.0.1:7700. Defaults to network.api_endpoint from the config.
        #[arg(short, long)]
        url: Option<String>,
    },
    /// List a folder of a files tessellation, or search its names and metadata
    Ls {
        tessellation: String,
        /// Folder, e.g. /photos/2024
        #[arg(default_value = "/")]
        folder: String,
        /// Full-text search instead of listing a folder
        #[arg(short, long)]
        search: Option<String>,
        /// Server address, e.g. 127.0.0.1:7700. Defaults to network.api_endpoint from the config.
        #[arg(short, long)]
        url: Option<String>,
    },
}

/// Options shared by document writes.
#[derive(clap::Args)]
struct WriteArgs {
    /// Idempotency key: the same write sent again with it returns the first result instead of writing twice (default: a new one per command; a lost answer is retried with it)
    #[arg(long)]
    idempotency_key: Option<String>,
    /// Expire the document this many seconds after the write
    #[arg(long)]
    ttl: Option<u64>,
    /// Print the server's JSON answer
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand)]
enum DocCommand {
    /// Print a document
    Get { tessellation: String, id: String },
    /// Insert a document, or an array of them in one atomic write (JSON, @file.json, or - for standard input)
    Insert {
        tessellation: String,
        data: String,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Replace a document's fields with these (PUT)
    Replace {
        tessellation: String,
        id: String,
        data: String,
        /// Only if the document is at this version (`hexdb doc get` shows it as _version); 409 otherwise
        #[arg(long)]
        if_version: Option<u64>,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Merge these fields into a document (PATCH; null removes a field)
    Patch {
        tessellation: String,
        id: String,
        data: String,
        /// Only if the document is at this version; 409 otherwise
        #[arg(long)]
        if_version: Option<u64>,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Insert, or replace the document whose key fields match (e.g. an ID from another system)
    Upsert {
        tessellation: String,
        /// Key fields, comma-separated
        #[arg(long, value_delimiter = ',', required = true)]
        on: Vec<String>,
        data: String,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Merge fields into every document matching a filter; says how many first and asks
    Update {
        tessellation: String,
        /// Which documents, e.g. '{"status": "draft"}'
        #[arg(short, long)]
        filter: Option<String>,
        /// Every document in the tessellation (instead of a filter)
        #[arg(long)]
        all: bool,
        /// The fields to merge in, e.g. '{"status": "published"}'
        #[arg(long)]
        set: String,
        /// Don't ask (for scripts)
        #[arg(short, long)]
        yes: bool,
        #[command(flatten)]
        write: WriteArgs,
    },
}

#[derive(Subcommand)]
enum SchemaCommand {
    /// The schema versions, migration progress, parent links and the links pointing here
    Show { tessellation: String },
    /// Check a version without registering it: compatibility, and how many documents would fit
    Check { tessellation: String, data: String },
    /// Register a new version (JSON, @file.json, or -); existing documents migrate in the background
    Set { tessellation: String, data: String },
}

#[derive(Subcommand)]
enum DeletesCommand {
    /// Recent deletes, newest first (yours, or everyone's with the audit permission)
    List {
        /// Who deleted
        #[arg(long)]
        by: Option<String>,
        /// Deletes from this tessellation
        #[arg(long)]
        tessellation: Option<String>,
        /// delete, filter, transaction or folder
        #[arg(long)]
        kind: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// One delete: what it removed and what's still in the trash
    Show { batch: String },
    /// Put back everything a delete removed, in one step
    Restore {
        batch: String,
        /// Leave out documents whose IDs exist again instead of refusing
        #[arg(long)]
        skip_existing: bool,
    },
    /// Delete what a delete left in the trash, for good
    Purge {
        batch: String,
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Show every setting (or one), the overrides, and which version each hex runs
    Get {
        key: Option<String>,
        /// Print the server's JSON
        #[arg(long)]
        json: bool,
    },
    /// Change a setting. Secrets are prompted for (or read with --stdin), never taken as arguments
    Set {
        /// e.g. ai.provider, ai.tagging.enabled
        key: String,
        /// The value: JSON (true, 42, ["metadata","text"]) or plain text. Not for secrets
        value: Option<String>,
        /// Read the value from standard input
        #[arg(long)]
        stdin: bool,
        /// Why, for the history
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Go back to the default
    Unset {
        key: String,
        #[arg(short, long)]
        message: Option<String>,
    },
    /// List versions, newest first, with what each changed
    History {
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Show one version (secrets as fingerprints)
    Show { version: u64 },
    /// Show what differs between two versions
    Diff { from: u64, to: u64 },
    /// Make a tiny call to the configured AI provider to check the provider, model and key
    AiTest,
    /// Show the AI provider in use and this month's token usage and budget
    AiUsage {
        #[arg(long)]
        json: bool,
    },
    /// Estimate the tokens AI tagging and AI video thumbnails would use, per files tessellation
    AiEstimate,
    /// Tag a files tessellation's existing files with the AI (those not tagged for their current content)
    AiTag {
        tessellation: String,
        /// Every file, even those already tagged
        #[arg(long)]
        all: bool,
    },
    /// Let the AI choose the thumbnails of a files tessellation's existing videos
    AiThumbnails {
        tessellation: String,
        #[arg(long)]
        all: bool,
    },
    /// Save an earlier version's settings as a new version
    Rollback {
        version: u64,
        #[arg(short, long)]
        message: Option<String>,
    },
}

#[derive(Subcommand)]
enum KeysCommand {
    /// Make a new random storage key, wrapped, and print the [storage.key] section
    New {
        /// aws_kms or azure_key_vault
        #[arg(long)]
        provider: String,
        /// The KMS key's ARN, or the Key Vault key's URL
        #[arg(long)]
        key_id: String,
    },
    /// Wrap the configuration's plain storage.encryption_key (then remove the plain key)
    Wrap {
        #[arg(long)]
        provider: String,
        #[arg(long)]
        key_id: String,
    },
    /// Unwrap [storage.key] and wrap it again under another key (no data is rewritten)
    Rewrap {
        /// The new KMS key's ARN, or the Key Vault key's URL (a new version)
        #[arg(long)]
        key_id: String,
    },
    /// Ask the key service to unwrap [storage.key] once and report (the key isn't printed)
    Check,
}

#[derive(Subcommand)]
enum LatticeCommand {
    /// Start hexes that join the lattice of the hex this config describes
    Spawn {
        /// How many hexes to start
        #[arg(long, default_value_t = 1)]
        count: usize,
        /// Their role: harvester (read replica that can be elected), replicant (never elected), or auto
        #[arg(long, default_value = "harvester", value_parser = lattice::role)]
        role: String,
        /// Path to the hexdb_api server binary. Defaults to the one next to this CLI, then PATH.
        #[arg(long, env = "HEXDB_SERVER_BIN")]
        server_bin: Option<PathBuf>,
    },
    /// List the hexes started with `spawn`
    List,
    /// Stop the hexes started with `spawn`
    Stop {
        /// Also delete their folders and data
        #[arg(long)]
        remove: bool,
    },
}

#[derive(Subcommand)]
enum ServiceCommand {
    /// Register the service (starts with Windows, restarts after a crash). Needs an elevated prompt.
    Install {
        /// Service name
        #[arg(long, default_value = "HexDB")]
        name: String,
        /// Path to the hexdb_api server binary. Defaults to the one next to this CLI, then PATH.
        #[arg(long, env = "HEXDB_SERVER_BIN")]
        server_bin: Option<PathBuf>,
        /// Account to run as. Defaults to the service's own virtual account, NT SERVICE\<name>.
        #[arg(long)]
        account: Option<String>,
    },
    /// Stop and remove the service (data and configuration stay)
    Uninstall {
        #[arg(long, default_value = "HexDB")]
        name: String,
    },
    /// Start the service
    Start {
        #[arg(long, default_value = "HexDB")]
        name: String,
    },
    /// Stop the service gracefully
    Stop {
        #[arg(long, default_value = "HexDB")]
        name: String,
    },
    /// Show the service's state and configuration
    Status {
        #[arg(long, default_value = "HexDB")]
        name: String,
    },
}

#[derive(Subcommand)]
enum PluginCommand {
    /// Register a plugin from the plugins directory
    Add {
        id: String,
    },
    /// Unregister a plugin
    Remove {
        id: String,
    },
    /// List registered plugins
    List,
}

#[derive(Serialize, Deserialize)]
struct PluginEntry {
    path: String,
    #[serde(rename = "type", alias = "plugin_type")]
    plugin_type: String,
}

const REGISTRY_PATH: &str = "plugins.json";

fn main() -> Result<()> {
    // The command dispatch below is one large future; Windows gives the main
    // thread 1 MB of stack, so it runs on a thread with room to spare.
    std::thread::Builder::new()
        .name("hexdb".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(run()))?
        .join()
        .map_err(|_| anyhow!("The command panicked."))?
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    let config_path = cli.config.as_deref();
    let token = cli.token.as_deref();

    match cli.command {
        Commands::Init { dir } => {
            let target = init_target(config_path, dir)?;
            let created = init(&target)?;
            print_init(&target, &created);
            Ok(())
        }
        Commands::Start { silent, server_bin, no_restart } => start(config_path, silent, server_bin, !no_restart).await,
        Commands::Service { action } => service_command(config_path, action),
        Commands::Supervise { server, log } => {
            let config = load(config_path)?;
            supervise::supervise(&server, config.source.as_deref(), &config.storage_dir(), &log).await
        }
        Commands::Stop { timeout, force } => stop(config_path, Duration::from_secs(timeout), force).await,
        Commands::ResetPassword { login, mfa_off } => reset_password(config_path, login, mfa_off).await,
        Commands::Health { url } => {
            let (base, config) = base_url(config_path, url)?;
            println!("{}", pretty(&get_text(&config, &base, "/health", token).await?));
            Ok(())
        }
        Commands::Status { url } => {
            let (base, config) = base_url(config_path, url)?;
            if token.is_none() {
                bail!("`hexdb status` needs credentials: set HEXDB_TOKEN (or pass --token) to an admin's API key.");
            }
            println!("{}", pretty(&get_text(&config, &base, "/status", token).await?));
            Ok(())
        }
        Commands::Plugins { sub } => match sub {
            PluginCommand::Add { id } => add_plugin(&id),
            PluginCommand::Remove { id } => remove_plugin(&id),
            PluginCommand::List => list_plugins(),
        },
        Commands::Lattice { sub } => {
            let config = load_unwrapped(config_path).await?;
            match sub {
                LatticeCommand::Spawn { count, role, server_bin } => lattice::spawn(&config, count.max(1), &role, &resolve_server_bin(server_bin)).await,
                LatticeCommand::List => lattice::list(&config),
                LatticeCommand::Stop { remove } => lattice::stop(&config, remove).await,
            }
        }
        Commands::Secret => {
            println!("{}", lattice::new_secret());
            Ok(())
        }
        Commands::Keys { sub } => keys_command(config_path, sub).await,
        Commands::Sql { statement, params, json, dry_run, expect, all, url } => {
            let (base, config) = base_url(config_path, url)?;
            if token.is_none() {
                bail!("`hexdb sql` needs credentials: set HEXDB_TOKEN (or pass --token) to an API key with read access (write access to delete).");
            }
            let params: Vec<serde_json::Value> =
                params.iter().map(|p| serde_json::from_str(p).unwrap_or_else(|_| serde_json::Value::String(p.clone()))).collect();
            let mut cursor: Option<String> = None;
            let mut columns: Vec<String> = Vec::new();
            let mut rows: Vec<Vec<serde_json::Value>> = Vec::new();
            loop {
                let mut body = serde_json::json!({ "sql": statement, "params": params, "cursor": cursor });
                if dry_run || all || expect.is_some() {
                    body = serde_json::json!({ "sql": statement, "params": params, "dry_run": dry_run, "all": all, "expect": expect });
                }
                let text = request_text(&config, &base, reqwest::Method::POST, "/sql", token, Some(&body)).await?;
                let page: serde_json::Value = serde_json::from_str(&text)?;
                if !json && page.get("delete").is_some() {
                    print_sql_delete(&page);
                    return Ok(());
                }
                if json {
                    println!("{}", pretty(&text));
                } else {
                    if columns.is_empty() {
                        columns = page["columns"].as_array().into_iter().flatten().filter_map(|c| c["name"].as_str().map(String::from)).collect();
                    }
                    rows.extend(page["rows"].as_array().into_iter().flatten().filter_map(|r| r.as_array().cloned()));
                }
                match page["next"].as_str() {
                    Some(next) => cursor = Some(next.to_string()),
                    None => break,
                }
            }
            if !json {
                print_table(&columns, &rows);
            }
            Ok(())
        }
        Commands::Put { tessellation, paths, to, recursive, url } => {
            let (base, config) = base_url(config_path, url)?;
            files::put(&config, &base, token, &tessellation, &paths, &to, recursive).await
        }
        Commands::Get { tessellation, file, out, version, url } => {
            let (base, config) = base_url(config_path, url)?;
            files::get(&config, &base, token, &tessellation, &file, out, version).await
        }
        Commands::Config { sub, url } => {
            let (base, config) = base_url(config_path, url)?;
            if token.is_none() {
                bail!("`hexdb config` needs credentials: set HEXDB_TOKEN (or pass --token) to an admin's API key.");
            }
            let target = config::Target { config: &config, base: &base, token };
            match sub {
                ConfigCommand::Get { key, json } => config::get(&target, key.as_deref(), json).await,
                ConfigCommand::Set { key, value, stdin, message } => config::set(&target, &key, value.as_deref(), stdin, message.as_deref()).await,
                ConfigCommand::Unset { key, message } => config::unset(&target, &key, message.as_deref()).await,
                ConfigCommand::History { limit, json } => config::history(&target, limit, json).await,
                ConfigCommand::Show { version } => config::show(&target, version).await,
                ConfigCommand::Diff { from, to } => config::diff(&target, from, to).await,
                ConfigCommand::AiTest => config::ai_test(&target).await,
                ConfigCommand::AiEstimate => config::ai_estimate(&target).await,
                ConfigCommand::AiTag { tessellation, all } => config::ai_queue(&target, &tessellation, "_ai_tag", all).await,
                ConfigCommand::AiThumbnails { tessellation, all } => config::ai_queue(&target, &tessellation, "_ai_thumbnails", all).await,
                ConfigCommand::AiUsage { json } => config::ai_usage(&target, json).await,
                ConfigCommand::Rollback { version, message } => config::rollback(&target, version, message.as_deref()).await,
            }
        }
        Commands::Rm { tessellation, targets, filter, all, recursive, yes, json, idempotency_key, url } => {
            let (base, config) = base_url(config_path, url)?;
            if token.is_none() {
                bail!("`hexdb rm` needs credentials: set HEXDB_TOKEN (or pass --token) to an API key with write access.");
            }
            let target = api::Target { config: &config, base: &base, token };
            let args = deletes::RmArgs { tessellation: &tessellation, targets: &targets, filter: filter.as_deref(), all, recursive, yes, json, key: idempotency_key.as_deref() };
            deletes::rm(&target, args).await
        }
        Commands::Doc { sub, url } => {
            let (base, config) = base_url(config_path, url)?;
            if token.is_none() {
                bail!("`hexdb doc` needs credentials: set HEXDB_TOKEN (or pass --token) to an API key.");
            }
            let target = api::Target { config: &config, base: &base, token };
            fn options(w: &WriteArgs) -> docs::WriteOptions<'_> {
                docs::WriteOptions { key: w.idempotency_key.as_deref(), ttl: w.ttl, json: w.json }
            }
            match &sub {
                DocCommand::Get { tessellation, id } => docs::get(&target, tessellation, id).await,
                DocCommand::Insert { tessellation, data, write } => docs::insert(&target, tessellation, data, &options(write)).await,
                DocCommand::Replace { tessellation, id, data, if_version, write } => docs::modify(&target, "replace", tessellation, id, data, *if_version, &options(write)).await,
                DocCommand::Patch { tessellation, id, data, if_version, write } => docs::modify(&target, "patch", tessellation, id, data, *if_version, &options(write)).await,
                DocCommand::Upsert { tessellation, on, data, write } => docs::upsert(&target, tessellation, on, data, &options(write)).await,
                DocCommand::Update { tessellation, filter, all, set, yes, write } => docs::update(&target, tessellation, filter.as_deref(), *all, set, *yes, &options(write)).await,
            }
        }
        Commands::Tx { data, idempotency_key, json, url } => {
            let (base, config) = base_url(config_path, url)?;
            if token.is_none() {
                bail!("`hexdb tx` needs credentials: set HEXDB_TOKEN (or pass --token) to an API key.");
            }
            let target = api::Target { config: &config, base: &base, token };
            docs::transaction(&target, &data, &docs::WriteOptions { key: idempotency_key.as_deref(), ttl: None, json }).await
        }
        Commands::Schema { sub, url } => {
            let (base, config) = base_url(config_path, url)?;
            if token.is_none() {
                bail!("`hexdb schema` needs credentials: set HEXDB_TOKEN (or pass --token) to an API key.");
            }
            let target = api::Target { config: &config, base: &base, token };
            match sub {
                SchemaCommand::Show { tessellation } => docs::schema_show(&target, &tessellation).await,
                SchemaCommand::Check { tessellation, data } => docs::schema_check(&target, &tessellation, &data).await,
                SchemaCommand::Set { tessellation, data } => docs::schema_set(&target, &tessellation, &data).await,
            }
        }
        Commands::Deletes { sub, url } => {
            let (base, config) = base_url(config_path, url)?;
            if token.is_none() {
                bail!("`hexdb deletes` needs credentials: set HEXDB_TOKEN (or pass --token) to an API key.");
            }
            let target = api::Target { config: &config, base: &base, token };
            match sub {
                DeletesCommand::List { by, tessellation, kind, limit, json } => {
                    let query = [("by", by), ("tessellation", tessellation), ("kind", kind), ("limit", Some(limit.to_string()))];
                    deletes::list(&target, &query, json).await
                }
                DeletesCommand::Show { batch } => deletes::show(&target, &batch).await,
                DeletesCommand::Restore { batch, skip_existing } => deletes::restore(&target, &batch, skip_existing).await,
                DeletesCommand::Purge { batch, yes } => deletes::purge(&target, &batch, yes).await,
            }
        }
        Commands::Trash { tessellation, json, url } => {
            let (base, config) = base_url(config_path, url)?;
            let target = api::Target { config: &config, base: &base, token };
            deletes::trash(&target, &tessellation, json).await
        }
        Commands::Ls { tessellation, folder, search, url } => {
            let (base, config) = base_url(config_path, url)?;
            files::ls(&config, &base, token, &tessellation, &folder, search.as_deref()).await
        }
        Commands::VerifyBackup { folder, json } => {
            let config = load_unwrapped(config_path).await?;
            let keys = config.key_ring().context("The lattice's storage key (storage.encryption_key or [storage.key]) is needed to read the backup")?;
            let report = hexdb_core::verify::verify_backup(&folder, &config, Arc::new(keys)).await?;
            print_verify_report(&report, json)
        }
        Commands::RestoreMap { folder } => {
            let config = load_unwrapped(config_path).await?;
            let keys = config.key_ring().context("The lattice's storage key (storage.encryption_key or [storage.key]) is needed to open the backup")?;
            let hexes = hexdb_core::restore::restore_map(&folder, &config, Arc::new(keys)).await?;
            println!("The map in {} now lists one hex per partition:", folder.display());
            for (partition, hex) in &hexes {
                println!("  partition {}: hex {} (start it on that partition's part)", partition, hex);
            }
            println!("Start each part on its hex's machine; each leads its partition. Then add more hexes to each partition (PUT /status/partitions on partition 0's Overseer).");
            Ok(())
        }
        Commands::Restore { endpoint, bucket, prefix, region, until, to, check } => {
            let config = load_unwrapped(config_path).await?;
            let keys = config.key_ring().context("The lattice's storage key (storage.encryption_key or [storage.key]) is needed to read what was shipped")?;
            let env = |names: [&str; 2]| names.iter().find_map(|n| std::env::var(n).ok().filter(|v| !v.is_empty()));
            // Neither set: the machine's AWS identity (an IAM role) signs, for AWS S3 endpoints.
            let access_key_id = env(["HEXDB_S3_ACCESS_KEY_ID", "AWS_ACCESS_KEY_ID"]).unwrap_or_default();
            let secret_access_key = match env(["HEXDB_S3_SECRET_ACCESS_KEY", "AWS_SECRET_ACCESS_KEY"]) {
                Some(secret) => secret,
                None if access_key_id.is_empty() => String::new(),
                None => anyhow::bail!("Set HEXDB_S3_SECRET_ACCESS_KEY (or AWS_SECRET_ACCESS_KEY) with the access key ID"),
            };
            let prefix = match prefix {
                Some(p) => p,
                None => hexdb_core::network::discovery::resolve_lattice_name(&config, &keys)?.0,
            };
            let until = match until {
                Some(t) => Some(t.parse::<jiff::Timestamp>().with_context(|| format!("--until '{}' isn't an RFC 3339 time", t))?.as_millisecond()),
                None => None,
            };
            let bucket_name = bucket.clone();
            let store = hexdb_core::objstore::StoreConfig { endpoint, bucket, region, access_key_id, secret_access_key };
            let when = |ms: i64| jiff::Timestamp::from_millisecond(ms).map(|t| t.to_string()).unwrap_or_default();
            if hexdb_core::restore::shipped_split(store.clone(), &prefix).await? {
                // A split lattice: every partition at one cut, so cross-partition commits are whole.
                let keys = Arc::new(keys);
                let report = hexdb_core::restore::restore_to_cut(store, &prefix, until, &to, &config, keys.clone()).await?;
                if let Some(requested) = until.filter(|t| *t > report.search_until) {
                    println!(
                        "Partition 0 could not prove the requested time {}. Searched for a common cut at or before {}.",
                        when(requested),
                        when(report.search_until)
                    );
                }
                println!(
                    "Restored the split lattice to cut {} ({}, the latest available common cut), map epoch {}:",
                    report.cut,
                    when(report.time),
                    report.epoch
                );
                for (partition, r) in &report.partitions {
                    let folder = to.join(format!("partition-{}", partition));
                    println!("  partition {}: base {} and {} WAL segment(s), {} pack file(s), into {}", partition, r.base_sequence, r.segments, r.packs, folder.display());
                    if check {
                        let source = format!("{}/{}/partition-{} at cut {}", bucket_name, prefix, partition, report.cut);
                        let verified = hexdb_core::verify::verify_restored(&folder, source, &config, keys.clone()).await?;
                        print_verify_report(&verified, false)?;
                    }
                }
                for skipped in &report.skipped {
                    println!("  passed over a later cut: {}", skipped);
                }
                for (partition, hex) in &report.hexes {
                    println!("  partition {} restores as hex {}", partition, hex);
                }
                println!("To start it: start one hex on each partition's folder, with the same storage key and the lattice's config. The restored map lists only those hexes, so each leads its partition; commits prepared but not decided at the cut are settled as they start. Then add more hexes to each partition (PUT /status/partitions on partition 0's Overseer): they join and copy from it.");
                return Ok(());
            }
            let report = hexdb_core::restore::restore(store, &prefix, until, &to, &keys).await?;
            println!(
                "Restored{} from base {} (shipped {}) and {} WAL segment(s){} into {}, with {} pack file(s).",
                report.target.map(|t| format!(" to {}", when(t))).unwrap_or_default(),
                report.base_sequence,
                when(report.base_created),
                report.segments,
                if report.cut { ", the last cut at the target" } else { "" },
                to.display(),
                report.packs
            );
            if !report.verified {
                println!("That base was shipped by HexDB 2.7.0: its files and segments weren't checked against an index, and catalog changes made after it (indexes, schemas, drops) aren't restored.");
            }
            if check {
                let source = format!("{}/{} at {}", bucket_name, prefix, report.target.map(when).unwrap_or_else(|| "the newest moment".into()));
                let verified = hexdb_core::verify::verify_restored(&to, source, &config, Arc::new(keys)).await?;
                print_verify_report(&verified, false)?;
            }
            println!("To start it: point storage.path at that folder (with the same storage key) and start the hex.");
            Ok(())
        }
        Commands::AuditVerify { url, archive } => {
            let (base, config) = base_url(config_path, url)?;
            if token.is_none() {
                bail!("`hexdb audit-verify` needs credentials: set HEXDB_TOKEN (or pass --token) to an administrator's API key.");
            }
            let report: serde_json::Value = serde_json::from_str(&get_text(&config, &base, "/audit/verify", token).await?)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            let problems = report["problems"].as_array().map(Vec::len).unwrap_or(0);
            if problems > 0 {
                bail!("the audit trail has {} problem(s): events were changed or removed", problems);
            }
            println!("The audit trail is whole: {} chained event(s) in {} chain(s).", report["events"], report["chains"].as_array().map(Vec::len).unwrap_or(0));
            if archive {
                let var = |name: &str| std::env::var(name).map_err(|_| anyhow::anyhow!("--archive needs {} (read-only credentials for the archive bucket)", name));
                let body = serde_json::json!({ "access_key_id": var("HEXDB_ARCHIVE_ACCESS_KEY_ID")?, "secret_access_key": var("HEXDB_ARCHIVE_SECRET_ACCESS_KEY")? });
                let text = request_text(&config, &base, reqwest::Method::POST, "/audit/archive/verify", token, Some(&body)).await?;
                let report: serde_json::Value = serde_json::from_str(&text)?;
                println!("{}", serde_json::to_string_pretty(&report)?);
                let problems = report["problems"].as_array().map(Vec::len).unwrap_or(0);
                if problems > 0 {
                    bail!("{} archived event(s) were removed from the trail or changed", problems);
                }
                println!("Every archived event is in the trail unchanged ({} of {}; {} expired).", report["matched"], report["archived"], report["expired"]);
            }
            Ok(())
        }
        Commands::Backup { name, list, hex, url } => {
            let (base, config) = base_url(config_path, url)?;
            if token.is_none() {
                bail!("`hexdb backup` needs credentials: set HEXDB_TOKEN (or pass --token) to an API key with the maintenance permission.");
            }
            if list {
                println!("{}", pretty(&get_text(&config, &base, "/backups", token).await?));
                return Ok(());
            }
            let body = serde_json::json!({ "name": name });
            let path = if hex { "/backup?scope=hex" } else { "/backup" };
            let text = request_text(&config, &base, reqwest::Method::POST, path, token, Some(&body)).await?;
            let info: serde_json::Value = serde_json::from_str(&text)?;
            println!(
                "Backed up {} file(s), {} bytes, up to sequence {} to {}",
                info["files"], info["bytes"], info["sequence"], info["path"].as_str().unwrap_or_default()
            );
            if info["complete"] == false {
                println!(
                    "This hex keeps only part of the lattice ({} of 64 slices; {} file chunk(s) missing): leave out --hex for all of it.",
                    info["slices"], info["missing_file_chunks"]
                );
            }
            println!("To restore: stop the server, point storage.path at that folder (same encryption keys), and start it.");
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// Server lifecycle
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn service_command(config_path: Option<&Path>, action: ServiceCommand) -> Result<()> {
    match action {
        ServiceCommand::Install { name, server_bin, account } => {
            let config = load(config_path)?;
            let Some(source) = config.source.clone() else {
                bail!("No hexdb.toml found. Pass --config <path>, or run `hexdb init` first: the service needs a configuration file.");
            };
            let server = resolve_server_bin(server_bin);
            let server = if server.components().count() == 1 { which_server(&server).unwrap_or(server) } else { server };
            service::install(&name, &server, &source, &config.storage_dir(), account.as_deref())
        }
        ServiceCommand::Uninstall { name } => service::uninstall(&name),
        ServiceCommand::Start { name } => service::start(&name),
        ServiceCommand::Stop { name } => service::stop(&name),
        ServiceCommand::Status { name } => service::status(&name),
    }
}

/// Find a bare program name on PATH.
#[cfg(windows)]
fn which_server(name: &Path) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| std::env::split_paths(&paths).map(|dir| dir.join(name)).find(|p| p.is_file()))
}

#[cfg(not(windows))]
fn service_command(_config_path: Option<&Path>, _action: ServiceCommand) -> Result<()> {
    service::unsupported()
}

async fn start(config_path: Option<&Path>, silent: bool, server_bin: Option<PathBuf>, restart: bool) -> Result<()> {
    let mut config = load(config_path)?;
    // First run of an installed HexDB: no config anywhere and no key in the
    // environment. Create the user's own configuration rather than fail.
    if config.source.is_none() && config.storage.encryption_key.is_empty() {
        if let Some(dir) = user_config_dir() {
            let target = dir.join(CONFIG_FILE_NAME);
            let created = init(&target)?;
            print_init(&target, &created);
            println!();
            config = load(Some(&target))?;
        }
    }
    let storage_dir = config.storage_dir();
    let base = local_base_url_with(&config.network.api_endpoint, config.tls.enabled());

    if let Some(info) = RuntimeInfo::read(&storage_dir)? {
        if is_healthy(&config, &base).await {
            bail!("HexDB is already running (PID {}) at {}.", info.pid, base);
        }
    }

    let server = resolve_server_bin(server_bin);
    let mut cmd = Command::new(&server);
    match &config.source {
        Some(source) => {
            cmd.arg("--config").arg(source);
        }
        None => eprintln!("⚠️ No hexdb.toml found. The server will use built-in defaults and HEXDB_* environment variables."),
    }

    if !silent {
        // Foreground: the server shares this console and handles Ctrl+C itself.
        // Ignore Ctrl+C here so the CLI waits for the server's graceful shutdown.
        let mut child = tokio::process::Command::from(cmd)
            .spawn()
            .with_context(|| spawn_hint(&server))?;
        tokio::spawn(async {
            while tokio::signal::ctrl_c().await.is_ok() {}
        });

        let status = child.wait().await?;
        if !status.success() {
            bail!("HexDB exited with {}.", status);
        }
        return Ok(());
    }

    // Background: detach from this console and log to a file.
    fs::create_dir_all(&storage_dir)
        .with_context(|| format!("Failed to create {}", storage_dir.display()))?;
    let log_path = storage_dir.join("hexdb.log");
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("Failed to open {}", log_path.display()))?;
    // Run the server under `hexdb supervise`, which restarts it if it crashes.
    if restart {
        let cli = std::env::current_exe().context("Can't find this executable to run the supervisor")?;
        cmd = Command::new(cli);
        if let Some(source) = &config.source {
            cmd.arg("--config").arg(source);
        }
        cmd.arg("supervise").arg("--server").arg(&server).arg("--log").arg(&log_path);
    }
    cmd.stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    platform::detach(&mut cmd);

    let mut child = cmd.spawn().with_context(|| spawn_hint(&server))?;
    let pid = child.id();

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait()? {
            bail!("HexDB exited during startup ({}). See {}.", status, log_path.display());
        }
        if is_healthy(&config, &base).await {
            let pid = RuntimeInfo::read(&storage_dir).ok().flatten().map(|info| info.pid).unwrap_or(pid);
            let restarts = if restart { ", restarted if it crashes" } else { "" };
            println!("⌬  HexDB started in the background (PID {}{}) at {}.", pid, restarts, base);
            println!("   Admin UI: {}/ui/", base);
            println!("   Logs: {}", log_path.display());
            let first_password = storage_dir.join("initial-admin-password.txt");
            if first_password.is_file() {
                println!(
                    "   First sign-in: {} with the password in {} (change it, then delete the file).",
                    config.security.admin_login,
                    first_password.display()
                );
            }
            return Ok(());
        }
        if Instant::now() > deadline {
            bail!(
                "HexDB (PID {}) did not become healthy within 30 seconds. See {}.",
                pid,
                log_path.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Generate a new password, leave its hash in the storage folder for the
/// server, and wait for the server's answer.
async fn reset_password(config_path: Option<&Path>, login: Option<String>, mfa_off: bool) -> Result<()> {
    use hexdb_core::recovery;
    let config = load(config_path)?;
    let storage_dir = config.storage_dir();
    if !storage_dir.is_dir() {
        bail!("{} doesn't exist. Run this on the server's machine, with its configuration (--config).", storage_dir.display());
    }
    let login = login.unwrap_or_else(|| config.security.admin_login.clone());
    let (request, password) = recovery::ResetRequest::generate(&login, mfa_off);
    recovery::write_request(&storage_dir, &request)?;
    let done = |login: &str| {
        println!("  login:    {}", login);
        println!("  password: {}", password);
        println!("It works once: the sign-in that uses it chooses a new password.");
    };

    // A Windows service's runtime file is private to its account: unknown counts as maybe running.
    let running = match RuntimeInfo::read(&storage_dir) {
        Ok(Some(info)) => platform::process_alive(info.pid) && is_same_server(&info),
        Ok(None) => false,
        Err(_) => true,
    };
    if running {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if let Some(result) = recovery::take_result(&storage_dir)? {
                if let Some(error) = result.error {
                    bail!("The server refused the reset: {}", error);
                }
                println!("The password was reset and the user's sessions signed out{}.", if mfa_off { "; MFA is off" } else { "" });
                done(&result.login);
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        println!("The server hasn't taken the request yet (a hex still in its first election takes it after).");
    } else {
        println!("HexDB isn't running.");
    }
    println!(
        "This password takes effect when the server takes {}{}:",
        recovery::request_path(&storage_dir).display(),
        if mfa_off { ", with MFA turned off" } else { "" }
    );
    done(&request.login);
    Ok(())
}

async fn stop(config_path: Option<&Path>, timeout: Duration, force: bool) -> Result<()> {
    let config = load(config_path)?;
    let storage_dir = config.storage_dir();
    // Tell `hexdb supervise` (if it runs this server) not to restart it.
    supervise::request_stop(&storage_dir);

    let Some(info) = RuntimeInfo::read(&storage_dir)? else {
        bail!(
            "No running HexDB found (no runtime file at {}).",
            RuntimeInfo::path(&storage_dir).display()
        );
    };

    if !platform::process_alive(info.pid) || !is_same_server(&info) {
        RuntimeInfo::remove(&storage_dir);
        println!("HexDB (PID {}) is not running. Removed the stale runtime file.", info.pid);
        return Ok(());
    }

    let base = local_base_url_with(&info.api_endpoint, info.tls);
    match request_shutdown(&config, &base, &info.shutdown_token).await {
        Ok(()) => {
            println!("🛑 Shutdown requested. Waiting for HexDB (PID {}) to stop...", info.pid);
            if wait_for_exit(info.pid, timeout).await {
                RuntimeInfo::remove(&storage_dir);
                println!("✅ HexDB stopped.");
                return Ok(());
            }
            if !force {
                bail!(
                    "HexDB (PID {}) did not stop within {} seconds. Re-run with --force to kill it.",
                    info.pid,
                    timeout.as_secs()
                );
            }
        }
        Err(e) => {
            if !force {
                bail!(
                    "Could not ask HexDB to shut down at {}: {}. If PID {} is HexDB, re-run with --force to kill it.",
                    base,
                    e,
                    info.pid
                );
            }
            eprintln!("⚠️ Graceful shutdown failed: {}", e);
        }
    }

    // Kill only a process we can positively identify as this server: PIDs are
    // reused, and the runtime file could be stale.
    if !is_same_server(&info) {
        bail!(
            "Refusing to kill PID {}: it can't be confirmed to be the HexDB server that wrote {} (different executable or start time). Stop it by hand if it is.",
            info.pid,
            RuntimeInfo::path(&storage_dir).display()
        );
    }
    platform::force_kill(info.pid)?;
    wait_for_exit(info.pid, Duration::from_secs(5)).await;
    RuntimeInfo::remove(&storage_dir);
    println!("⚠️ HexDB (PID {}) was forcefully terminated. Unflushed writes may be lost.", info.pid);
    Ok(())
}

/// True if `info.pid` is still the process that wrote the runtime file:
/// same executable, started within a few seconds of the recorded time.
fn is_same_server(info: &RuntimeInfo) -> bool {
    if info.exe.is_empty() || info.started_at == 0 {
        // A runtime file from an older HexDB: identity can't be checked.
        return false;
    }
    match platform::process_identity(info.pid) {
        Some((exe, started_ms)) => {
            let same_exe = if cfg!(windows) { exe.eq_ignore_ascii_case(&info.exe) } else { exe == info.exe };
            // The server records its start time early in main(); allow for process start-up.
            let close_in_time = started_ms.is_none_or(|ms| (info.started_at - ms).abs() <= 10_000);
            same_exe && close_in_time
        }
        None => false,
    }
}

async fn request_shutdown(config: &HexConfig, base: &str, token: &str) -> Result<()> {
    let res = http_client(config)?
        .post(format!("{}/shutdown", base))
        .header(SHUTDOWN_TOKEN_HEADER, token)
        .send()
        .await?;

    match res.status() {
        s if s.is_success() => Ok(()),
        reqwest::StatusCode::UNAUTHORIZED => Err(anyhow!(
            "the server rejected the shutdown token (the runtime file may belong to a different server)"
        )),
        s => Err(anyhow!("unexpected response {}", s)),
    }
}

async fn wait_for_exit(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !platform::process_alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    !platform::process_alive(pid)
}

/// The server binary: an explicit path, else `hexdb_api` next to this CLI, else `hexdb_api` on PATH.
fn resolve_server_bin(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(path) = explicit {
        return path;
    }

    let file = format!("hexdb_api{}", std::env::consts::EXE_SUFFIX);
    if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        let candidate = dir.join(&file);
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from(file)
}

// ---------------------------------------------------------------------------
// hexdb init
// ---------------------------------------------------------------------------

/// The config file `init` writes: `--dir`, else the `--config` path, else the user's HexDB folder.
fn init_target(config_path: Option<&Path>, dir: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(dir) = dir {
        return Ok(dir.join(CONFIG_FILE_NAME));
    }
    if let Some(path) = config_path {
        return Ok(path.to_path_buf());
    }
    user_config_dir()
        .map(|d| d.join(CONFIG_FILE_NAME))
        .ok_or_else(|| anyhow!("No home folder is known. Pass --dir <folder> or set HEXDB_HOME."))
}

/// Writes `config_file` and `hexdb.local.toml` beside it, each only if it is
/// missing, so running it twice never replaces a key. Returns what it created.
fn init(config_file: &Path) -> Result<Vec<PathBuf>> {
    let dir = config_file.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    if !dir.exists() {
        fs::create_dir_all(dir).with_context(|| format!("Failed to create {}", dir.display()))?;
        platform::restrict_dir(dir);
    }
    let mut created = Vec::new();
    if !config_file.exists() {
        fs::write(config_file, config_template(installed_ui_dir().as_deref()))
            .with_context(|| format!("Failed to write {}", config_file.display()))?;
        created.push(config_file.to_path_buf());
    }
    let local = dir.join(LOCAL_CONFIG_FILE_NAME);
    if !local.exists() {
        let text = format!(
            "# Secrets for hexdb.toml. Keep this file private and back it up: without the\n# encryption key the data can't be read.\n\n[storage]\nencryption_key = \"{}\"\n",
            lattice::new_secret()
        );
        write_private(&local, &text).with_context(|| format!("Failed to write {}", local.display()))?;
        created.push(local);
    }
    Ok(created)
}

fn print_init(config_file: &Path, created: &[PathBuf]) {
    let dir = config_file.parent().unwrap_or(Path::new("."));
    if created.is_empty() {
        println!("⌬  HexDB is already set up in {}. Nothing changed.", dir.display());
        return;
    }
    println!("⌬  Created your HexDB configuration in {}", dir.display());
    for path in created {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if name == LOCAL_CONFIG_FILE_NAME {
            println!("   {}   your encryption key. Back it up: without it the data can't be read.", name);
        } else {
            println!("   {}         settings; the data goes in the data folder beside it", name);
        }
    }
    println!("   Start the server with `hexdb start`.");
}

/// The admin UI shipped with this copy of HexDB: next to the executable
/// (archives, MSI, macOS package) or in ../share/hexdb/ui (Debian, Homebrew,
/// the install script).
fn installed_ui_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe = fs::canonicalize(&exe).unwrap_or(exe);
    let dir = exe.parent()?;
    [dir.join("ui"), dir.join("..").join("share").join("hexdb").join("ui")]
        .into_iter()
        .find(|p| p.join("index.html").is_file())
        .map(|p| fs::canonicalize(&p).unwrap_or(p))
        .map(|p| PathBuf::from(p.to_string_lossy().trim_start_matches(r"\\?\")))
}

fn config_template(ui: Option<&Path>) -> String {
    let ui_line = match ui {
        Some(path) => format!("path = {}", toml::Value::String(path.to_string_lossy().into_owned())),
        None => "# path = \"/path/to/hexdb_admin/dist\"   # the built admin UI; not found next to hexdb".to_string(),
    };
    format!(
        "# HexDB configuration, created by `hexdb init`. Every setting is described in\n\
         # MANUAL.md. Secrets go in hexdb.local.toml beside this file.\n\
         \n\
         [network]\n\
         api_endpoint = \"127.0.0.1:7700\"\n\
         discovery_endpoint = \"127.0.0.1:7702\"\n\
         \n\
         [storage]\n\
         path = \"./data\"\n\
         \n\
         [ui]\n\
         {}\n",
        ui_line
    )
}

/// Writes a file only its owner can read (0600 on Unix; on Windows the user's
/// profile folders are already private).
fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(text.as_bytes())
}

fn spawn_hint(server: &Path) -> String {
    format!(
        "Failed to start {}. Build it with `cargo build -p hexdb_api`, install it with `cargo install --path hexdb_api`, or pass --server-bin.",
        server.display()
    )
}

// ---------------------------------------------------------------------------
// HTTP helpers
// ---------------------------------------------------------------------------

/// A restore check's report, as text or JSON; an error unless everything matched.
fn print_verify_report(report: &hexdb_core::verify::VerifyReport, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(report)?);
    } else {
        let c = &report.content;
        println!("Checked {} ({}) in {} ms:", report.source, report.kind, report.millis);
        if let Some(files) = report.files_listed {
            println!("  {} file(s) against the backup's list", files);
        }
        match report.expected_sequence {
            Some(expected) => println!("  recovery reached sequence {} (the backup holds everything up to {})", c.sequence, expected),
            None => println!("  recovery reached sequence {}", c.sequence),
        }
        println!("  {} document(s) in {} tessellation(s), {} file chunk(s) read", c.documents, c.tessellations.len(), c.chunks);
        for error in &c.errors {
            println!("  problem: {}", error);
        }
        if c.failures > c.errors.len() {
            println!("  ...and {} more", c.failures - c.errors.len());
        }
    }
    if !report.ok {
        bail!("{} problem(s): this doesn't restore as it should", report.content.failures);
    }
    if !json {
        println!("It restores: everything read back.");
    }
    Ok(())
}

fn load(config_path: Option<&Path>) -> Result<HexConfig> {
    load_config_from(config_path).map_err(|e| anyhow!("Failed to load configuration: {}", e))
}

/// The configuration with a customer-managed key unwrapped (in memory), for commands
/// that read the data folder or what was shipped.
async fn load_unwrapped(config_path: Option<&Path>) -> Result<HexConfig> {
    let mut config = load(config_path)?;
    hexdb_core::kms::resolve(&mut config, std::time::Duration::from_secs(30)).await?;
    Ok(config)
}

/// `hexdb keys ...`.
async fn keys_command(config_path: Option<&Path>, sub: KeysCommand) -> Result<()> {
    use hexdb_core::kms::{KeyService, ManagedKey, Provider};
    let print = |provider: Provider, wrapped: hexdb_core::kms::Wrapped| {
        let key = ManagedKey { provider: provider.name().into(), key_id: wrapped.key_id, wrapped: wrapped.wrapped, ..Default::default() };
        println!("{}", key.toml());
    };
    match sub {
        KeysCommand::New { provider, key_id } => {
            let provider = Provider::parse(&provider)?;
            let data = hexdb_core::random_bytes(hexdb_core::crypt::ENCRYPTION_KEY_LEN);
            let wrapped = KeyService::new(provider, &key_id)?.wrap(&data).await?;
            eprintln!("# A new storage key, wrapped by {}. Put this in hexdb.toml (or hexdb.local.toml) and leave storage.encryption_key empty.", provider.label());
            print(provider, wrapped);
            Ok(())
        }
        KeysCommand::Wrap { provider, key_id } => {
            let provider = Provider::parse(&provider)?;
            let config = load(config_path)?;
            let data = hexdb_core::decode_encryption_key(&config.storage.encryption_key)?;
            let wrapped = KeyService::new(provider, &key_id)?.wrap(&data).await?;
            eprintln!("# The configuration's storage key, wrapped by {}. Add this, then remove storage.encryption_key everywhere it's set.", provider.label());
            print(provider, wrapped);
            Ok(())
        }
        KeysCommand::Rewrap { key_id } => {
            let config = load(config_path)?;
            let current = &config.storage.key;
            if !current.is_set() {
                bail!("There's no [storage.key] to rewrap.");
            }
            let provider = current.provider()?;
            let data = KeyService::for_key(current)?.unwrap(&current.wrapped).await.map_err(|e| anyhow!("{} didn't unwrap the storage key: {}", provider.label(), e))?;
            let wrapped = KeyService::new(provider, &key_id)?.wrap(&data).await?;
            eprintln!("# The same storage key, now wrapped by {}. Replace [storage.key] on every hex; no data is rewritten.", key_id);
            let key = ManagedKey { provider: provider.name().into(), key_id: wrapped.key_id, wrapped: wrapped.wrapped, check_minutes: current.check_minutes };
            println!("{}", key.toml());
            Ok(())
        }
        KeysCommand::Check => {
            let config = load(config_path)?;
            let current = &config.storage.key;
            if !current.is_set() {
                bail!("There's no [storage.key] in the configuration.");
            }
            let provider = current.provider()?;
            let data = KeyService::for_key(current)?.unwrap(&current.wrapped).await.map_err(|e| anyhow!("{} didn't unwrap the storage key: {}", provider.label(), e))?;
            let data: [u8; hexdb_core::crypt::ENCRYPTION_KEY_LEN] = data.as_slice().try_into().map_err(|_| anyhow!("The unwrapped key is {} bytes, not 32.", data.len()))?;
            println!("{} unwrapped the storage key ({}); its ID is {:016x}.", provider.label(), current.key_id, hexdb_core::KeyRing::key_id(&data));
            Ok(())
        }
    }
}

/// The server's base URL (`https://` when the config enables TLS) and the config.
fn base_url(config_path: Option<&Path>, url: Option<String>) -> Result<(String, HexConfig)> {
    let config = load(config_path).unwrap_or_default();
    let endpoint = url.unwrap_or_else(|| config.network.api_endpoint.clone());
    Ok((local_base_url_with(&endpoint, config.tls.enabled()), config))
}

/// Refuse to send credentials in clear text: over plain HTTP they go only to
/// this machine. `HEXDB_ALLOW_PLAINTEXT=1` allows another host (a network you
/// trust, e.g. a private LAN without TLS).
pub(crate) fn check_transport(base: &str, token: Option<&str>) -> Result<()> {
    if token.is_none() || !base.starts_with("http://") || std::env::var("HEXDB_ALLOW_PLAINTEXT").is_ok_and(|v| v == "1") {
        return Ok(());
    }
    let url = reqwest::Url::parse(base).with_context(|| format!("Bad server address {}", base))?;
    let host = url.host_str().unwrap_or_default().trim_start_matches('[').trim_end_matches(']');
    let local = host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if !local {
        bail!(
            "Not sending credentials to {} over plain HTTP: anyone on the network could read them. Use https:// (configure [tls] on the server), or set HEXDB_ALLOW_PLAINTEXT=1 if you trust the network.",
            url.host_str().unwrap_or(base)
        );
    }
    Ok(())
}

/// An HTTP client that also trusts `tls.ca_file` (for private certificates).
fn http_client(config: &HexConfig) -> Result<reqwest::Client> {
    let mut builder = hexdb_core::crypt::http_client().timeout(Duration::from_secs(5));
    if !config.tls.ca_file.is_empty() {
        let pem = fs::read(&config.tls.ca_file).with_context(|| format!("Failed to read tls.ca_file {}", config.tls.ca_file))?;
        for cert in reqwest::Certificate::from_pem_bundle(&pem)? {
            builder = builder.add_root_certificate(cert);
        }
    }
    Ok(builder.build()?)
}

async fn get_text(config: &HexConfig, base: &str, path: &str, token: Option<&str>) -> Result<String> {
    request_text(config, base, reqwest::Method::GET, path, token, None).await
}

async fn request_text(
    config: &HexConfig,
    base: &str,
    method: reqwest::Method,
    path: &str,
    token: Option<&str>,
    body: Option<&serde_json::Value>,
) -> Result<String> {
    check_transport(base, token)?;
    let mut request = http_client(config)?.request(method, format!("{}{}", base, path));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    if let Some(body) = body {
        request = request.json(body);
    }
    let res = request
        .send()
        .await
        .map_err(|e| {
            if e.is_connect() || e.is_timeout() {
                anyhow!("HexDB is not reachable at {}.", base)
            } else {
                anyhow!(e)
            }
        })?;

    let status = res.status();
    let body = res.text().await?;
    if status == reqwest::StatusCode::UNAUTHORIZED {
        bail!("{}{} needs valid credentials: set HEXDB_TOKEN (or --token) to an API key.", base, path);
    }
    if status == reqwest::StatusCode::FORBIDDEN {
        bail!("{}{} isn't allowed with this API key (check its user's roles).", base, path);
    }
    if !status.is_success() {
        bail!("{}{} returned {}: {}", base, path, status, body);
    }
    Ok(body)
}

async fn is_healthy(config: &HexConfig, base: &str) -> bool {
    get_text(config, base, "/health", None).await.is_ok()
}

/// Rows as an aligned text table; long values are cut at 60 characters.
fn print_table(columns: &[String], rows: &[Vec<serde_json::Value>]) {
    let cell = |v: &serde_json::Value| -> String {
        let text = match v {
            serde_json::Value::Null => "NULL".to_string(),
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let text = text.replace(['\n', '\r', '\t'], " ");
        if text.chars().count() > 60 {
            format!("{}...", text.chars().take(57).collect::<String>())
        } else {
            text
        }
    };
    let cells: Vec<Vec<String>> = rows.iter().map(|r| r.iter().map(cell).collect()).collect();
    let mut widths: Vec<usize> = columns.iter().map(|c| c.chars().count()).collect();
    for row in &cells {
        for (w, c) in widths.iter_mut().zip(row) {
            *w = (*w).max(c.chars().count());
        }
    }
    let line = |values: &[String]| {
        let padded: Vec<String> = values.iter().zip(&widths).map(|(v, w)| format!("{:<width$}", v, width = *w)).collect();
        println!("{}", padded.join(" | ").trim_end());
    };
    line(columns);
    println!("{}", widths.iter().map(|w| "-".repeat(*w)).collect::<Vec<_>>().join("-+-"));
    for row in &cells {
        line(row);
    }
    println!("({} row{})", rows.len(), if rows.len() == 1 { "" } else { "s" });
}

/// A DELETE's answer, in a sentence or two.
fn print_sql_delete(page: &serde_json::Value) {
    let summary = &page["delete"];
    let table = page["translated"]["delete"].as_str().unwrap_or("the table");
    let total = summary["total"].as_u64().unwrap_or(0);
    let matched = summary["matched"].as_u64().unwrap_or(0);
    let cascade = if total > matched { format!(" ({} in all, with what cascades)", total) } else { String::new() };
    if summary["dry_run"] == true {
        println!("Would delete {} document(s) from {}{}. Nothing was deleted; run it again with --expect {} to delete exactly these.", matched, table, cascade, total);
    } else if let Some(batch) = summary["batch"].as_str() {
        println!("Deleted {} document(s) from {}{}. Delete batch {}: restore it from the admin UI's Deletes page or POST /deletes/{}/restore.", matched, table, cascade, batch, batch);
    } else {
        println!("Nothing matched; nothing was deleted.");
    }
}

fn pretty(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .and_then(|v| serde_json::to_string_pretty(&v))
        .unwrap_or_else(|_| body.to_string())
}

// ---------------------------------------------------------------------------
// Platform-specific process handling
// ---------------------------------------------------------------------------

#[cfg(unix)]
mod platform {
    use anyhow::Result;
    use nix::{
        errno::Errno,
        sys::signal::{kill, Signal},
        unistd::Pid,
    };
    use std::process::Command;

    /// Put the server in its own process group so terminal signals don't reach it.
    pub fn detach(cmd: &mut Command) {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    /// Make a folder `hexdb init` created private to its owner (0700).
    pub fn restrict_dir(dir: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }

    pub fn process_alive(pid: u32) -> bool {
        match kill(Pid::from_raw(pid as i32), None) {
            Ok(()) => true,
            Err(Errno::EPERM) => true, // exists, owned by someone else
            Err(_) => false,
        }
    }

    pub fn force_kill(pid: u32) -> Result<()> {
        kill(Pid::from_raw(pid as i32), Signal::SIGKILL)?;
        Ok(())
    }

    /// The executable path and start time in epoch ms of a process.
    #[cfg(target_os = "linux")]
    pub fn process_identity(pid: u32) -> Option<(String, Option<i64>)> {
        {
            let exe = std::fs::read_link(format!("/proc/{}/exe", pid)).ok()?.display().to_string();
            // Field 22 of /proc/<pid>/stat is the start time in clock ticks after boot.
            let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
            let after_name = stat.rsplit_once(')')?.1;
            let ticks: i64 = after_name.split_whitespace().nth(19)?.parse().ok()?;
            let boot: i64 = std::fs::read_to_string("/proc/stat")
                .ok()?
                .lines()
                .find_map(|l| l.strip_prefix("btime "))?
                .trim()
                .parse()
                .ok()?;
            // Linux reports USER_HZ, which is 100 on every mainstream build.
            Some((exe, Some(boot * 1000 + ticks * 10)))
        }
    }

    /// The executable path of a process (no start time outside Linux).
    #[cfg(not(target_os = "linux"))]
    pub fn process_identity(pid: u32) -> Option<(String, Option<i64>)> {
        {
            let output = Command::new("ps").args(["-o", "comm=", "-p", &pid.to_string()]).output().ok()?;
            let exe = String::from_utf8_lossy(&output.stdout).trim().to_string();
            (!exe.is_empty()).then_some((exe, None))
        }
    }
}

#[cfg(windows)]
mod platform {
    use anyhow::{bail, Result};
    use std::process::Command;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ACCESS_DENIED, STILL_ACTIVE};
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, TerminateProcess,
        CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    };

    /// Nothing to do: the default folder is under %LOCALAPPDATA%, which only
    /// the user (plus SYSTEM and administrators) can open.
    pub fn restrict_dir(_dir: &std::path::Path) {}

    /// The executable path and start time (epoch ms) of a process.
    pub fn process_identity(pid: u32) -> Option<(String, Option<i64>)> {
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return None;
            }
            let mut buffer = [0u16; 1024];
            let mut len = buffer.len() as u32;
            let named = QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, buffer.as_mut_ptr(), &mut len);
            let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
            let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
            let timed = GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user);
            CloseHandle(handle);
            if named == 0 {
                return None;
            }
            let exe = String::from_utf16_lossy(&buffer[..len as usize]);
            // FILETIME counts 100 ns intervals since 1601-01-01.
            let started = (timed != 0).then(|| {
                let ticks = ((created.dwHighDateTime as i64) << 32) | created.dwLowDateTime as i64;
                ticks / 10_000 - 11_644_473_600_000
            });
            Some((exe, started))
        }
    }

    /// Run the server without a console window, in its own process group so Ctrl+C here doesn't reach it.
    pub fn detach(cmd: &mut Command) {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};

        // Windows children inherit every inheritable handle, not just their own
        // stdio. If this CLI's output is a pipe (e.g. `hexdb start -s | more` or a
        // CI log), the server would hold that pipe open and whoever reads it would
        // wait until the server exits. The server's stdio is redirected to the log
        // file explicitly, so stop our own handles from being inherited.
        unsafe {
            for std_handle in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                let handle = GetStdHandle(std_handle);
                if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                    SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
                }
            }
        }
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }

    pub fn process_alive(pid: u32) -> bool {
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                // Exists but owned by someone else.
                return GetLastError() == ERROR_ACCESS_DENIED;
            }
            let mut code: u32 = 0;
            let ok = GetExitCodeProcess(handle, &mut code);
            CloseHandle(handle);
            ok != 0 && code == STILL_ACTIVE as u32
        }
    }

    pub fn force_kill(pid: u32) -> Result<()> {
        unsafe {
            let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if handle.is_null() {
                bail!("Could not open process {} to terminate it.", pid);
            }
            let ok = TerminateProcess(handle, 1);
            CloseHandle(handle);
            if ok == 0 {
                bail!("Failed to terminate process {}.", pid);
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Plugins
// ---------------------------------------------------------------------------

fn resolve_registry_path() -> PathBuf {
    shellexpand::tilde(REGISTRY_PATH).to_string().into()
}

fn load_registry() -> Result<std::collections::HashMap<String, PluginEntry>> {
    let path = resolve_registry_path();
    if !path.exists() {
        return Ok(Default::default());
    }
    let data = fs::read_to_string(path)?;
    Ok(serde_json::from_str(&data)?)
}

fn save_registry(registry: &std::collections::HashMap<String, PluginEntry>) -> Result<()> {
    let path = resolve_registry_path();
    let json = serde_json::to_string_pretty(registry)?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, json)?;
    Ok(())
}

fn add_plugin(id: &str) -> Result<()> {
    let plugin_dir = format!("plugins/{}", id.replace('@', ""));
    let toml_path = format!("{}/plugin.toml", plugin_dir);

    let content = fs::read_to_string(&toml_path)
        .with_context(|| format!("Failed to read {}", toml_path))?;
    let parsed: toml::Value = toml::from_str(&content)?;

    let plugin_type = parsed
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();

    let mut registry = load_registry()?;
    registry.insert(
        id.to_string(),
        PluginEntry {
            path: plugin_dir.clone(),
            plugin_type,
        },
    );
    save_registry(&registry)?;
    println!("📦 Plugin {} added from {}", id, plugin_dir);
    Ok(())
}

fn remove_plugin(id: &str) -> Result<()> {
    let mut registry = load_registry()?;
    if registry.remove(id).is_some() {
        save_registry(&registry)?;
        println!("🗑️ Removed plugin {}", id);
    } else {
        println!("❗ Plugin {} not found", id);
    }
    Ok(())
}

fn list_plugins() -> Result<()> {
    let registry = load_registry()?;
    if registry.is_empty() {
        println!("(no plugins installed)");
    } else {
        println!("📦 Installed Plugins:");
        for (id, entry) in registry {
            println!("  {} [{}] @ {}", id, entry.plugin_type, entry.path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_only_go_over_tls_or_to_this_machine() {
        assert!(check_transport("http://127.0.0.1:7700", Some("k")).is_ok());
        assert!(check_transport("http://localhost:7700", Some("k")).is_ok());
        assert!(check_transport("http://[::1]:7700", Some("k")).is_ok());
        assert!(check_transport("https://db.example.com", Some("k")).is_ok());
        assert!(check_transport("http://db.example.com:7700", None).is_ok(), "nothing to leak");
        assert!(check_transport("http://192.168.1.20:7700", Some("k")).is_err());
        assert!(check_transport("http://db.example.com:7700", Some("k")).is_err());
        assert!(check_transport("http://127.0.0.1.evil.example:7700", Some("k")).is_err());
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hexdb-cli-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn init_creates_a_loadable_config_and_never_replaces_the_key() {
        let dir = temp_dir("init");
        let file = dir.join(CONFIG_FILE_NAME);

        let created = init(&file).unwrap();
        assert_eq!(created.len(), 2);
        let key = load_config_from(Some(&file)).unwrap().storage.encryption_key;
        assert!(key.starts_with("base64:"));

        // A second run leaves both files alone.
        assert!(init(&file).unwrap().is_empty());
        let config = load_config_from(Some(&file)).unwrap();
        assert_eq!(config.storage.encryption_key, key);
        assert_eq!(PathBuf::from(&config.storage.path), std::path::absolute(dir.join("data")).unwrap());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.join(LOCAL_CONFIG_FILE_NAME)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn template_escapes_windows_paths() {
        let text = config_template(Some(Path::new(r"C:\Program Files\HexDB\ui")));
        let parsed: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(parsed["ui"]["path"].as_str(), Some(r"C:\Program Files\HexDB\ui"));
        assert!(toml::from_str::<toml::Value>(&config_template(None)).is_ok());
    }
}
