use std::error::Error;
use std::fs::{self, File, Permissions, TryLockError};
use std::future::IntoFuture;
use std::net::Ipv4Addr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use bloodbox::cli::{self, Command};
use bloodbox::config::Config;
use bloodbox::docker::Docker;
use bloodbox::fake::FakeOrchestrator;
use bloodbox::firecracker::Firecracker;
use bloodbox::orchestrator::Orchestrator;
use bloodbox::sandboxes::Sandboxes;
use bloodbox::store::Store;
use bloodbox::{api, preview, web};
use clap::Parser;
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::time::{MissedTickBehavior, interval, sleep};
use tokio_util::sync::CancellationToken;

const CLEAN_UP_EVERY: Duration = Duration::from_secs(15);
/// How long running requests may take after the server is asked to stop.
const LAST_ANSWERS: Duration = Duration::from_secs(10);

/// Self-hosted sandboxes for AI agents
///
/// Client commands use `BLOODBOX_API_KEY`, and `BLOODBOX_URL` if the server isn't on this machine.
#[derive(Parser)]
#[command(version)]
struct Arguments {
    #[command(subcommand)]
    command: Option<Command>,
}

fn main() -> ExitCode {
    match Arguments::parse().command {
        None | Some(Command::Serve) => run_server(),
        Some(command) => cli::run(command),
    }
}

#[tokio::main]
async fn run_server() -> ExitCode {
    match start().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("bloodbox: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn start() -> Result<(), Box<dyn Error>> {
    let mut config = Config::from_env()?;
    let port = config.port;
    // Take the port first. If another copy is running, this fails before touching its sandboxes.
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|error| format!("could not listen on port {port}: {error}"))?;
    // Another copy could use another port, so the database and the VMs need their own locks.
    // They use the real path, because a link could lead to the same database.
    config.db_path = real_path(&config.db_path)
        .map_err(|error| format!("{}: {error}", config.db_path.display()))?;
    // It has the secrets of sandboxes.
    fs::set_permissions(&config.db_path, Permissions::from_mode(0o600))
        .map_err(|error| format!("{}: {error}", config.db_path.display()))?;
    let _database = lock(&with_suffix(&config.db_path, ".lock"))?;
    match config.backend.as_str() {
        "firecracker" => {
            let _vms = lock(&config.data_dir.join("lock"))?;
            let slots = config.limits.max_sandboxes;
            let backend = Firecracker::new(&config.data_dir, slots).map_err(|error| error.0)?;
            serve(listener, config, backend).await
        }
        "docker" => {
            eprintln!(
                "bloodbox: Docker sandboxes can reach this machine's network, including cloud metadata. \
                 Don't run code you don't trust."
            );
            let backend = Docker::new(config.agent_path.clone(), &config.db_path)
                .await
                .map_err(|error| error.0)?;
            serve(listener, config, backend).await
        }
        "fake" => serve(listener, config, FakeOrchestrator::default()).await,
        other => {
            Err(format!("BLOODBOX_BACKEND: {other:?} isn't firecracker, docker or fake").into())
        }
    }
}

/// Holds a file for as long as the result is kept. The system releases it if the server crashes.
fn lock(path: &Path) -> Result<File, String> {
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(format!(
            "{} is in use by another bloodbox server",
            path.display()
        )),
        Err(TryLockError::Error(error)) => Err(format!("{}: {error}", path.display())),
    }
}

/// Creates the file if it doesn't exist yet. `SQLite` accepts an empty file as a new database.
fn real_path(path: &Path) -> std::io::Result<PathBuf> {
    File::options().create(true).append(true).open(path)?;
    path.canonicalize()
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut path = path.as_os_str().to_owned();
    path.push(suffix);
    path.into()
}

async fn serve(
    listener: TcpListener,
    config: Config,
    backend: impl Orchestrator,
) -> Result<(), Box<dyn Error>> {
    let store = Store::open(&config.db_path)
        .map_err(|error| format!("could not open {}: {error}", config.db_path.display()))?;
    let sandboxes = Sandboxes::new(store, backend, config.limits);
    sandboxes.clean_up().await?;

    let cleaner = tokio::spawn({
        let sandboxes = sandboxes.clone();
        async move {
            let mut ticks = interval(CLEAN_UP_EVERY);
            ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
            ticks.tick().await; // The first tick is immediate, and startup just cleaned up.
            loop {
                ticks.tick().await;
                if let Err(error) = sandboxes.clean_up().await {
                    eprintln!("bloodbox: clean-up: {error}");
                }
            }
        }
    });
    // Saving can take minutes, and the clean-up must not wait for it.
    let pauser = tokio::spawn({
        let sandboxes = sandboxes.clone();
        async move {
            loop {
                sleep(CLEAN_UP_EVERY).await;
                if let Err(error) = sandboxes.pause_expired().await {
                    eprintln!("bloodbox: clean-up: {error}");
                }
            }
        }
    });

    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let backend = &config.backend;
    eprintln!(
        "bloodbox: http://127.0.0.1:{} ({backend} backend)",
        config.port
    );
    let previews = config.preview_url;
    let site = web::router(
        sandboxes.clone(),
        config.key.clone(),
        config.public_url,
        previews.clone(),
    );
    let app = api::router(sandboxes.clone(), config.key, previews.clone()).merge(site);
    let app = preview::attach(app, sandboxes.clone(), previews);
    let stopping = CancellationToken::new();
    let stop = stopping.clone().cancelled_owned();
    let serving = axum::serve(listener, app).with_graceful_shutdown(stop);
    let signals = async {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
        stopping.cancel();
        // Some answers never end, such as the output of a program that keeps running.
        sleep(LAST_ANSWERS).await;
    };
    tokio::select! {
        result = serving.into_future() => result?,
        () = signals => {}
    }
    cleaner.abort();
    pauser.abort();
    sandboxes.finish_work().await;
    Ok(())
}
