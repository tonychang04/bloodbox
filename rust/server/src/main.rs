use std::error::Error;
use std::net::Ipv4Addr;
use std::process::ExitCode;
use std::time::Duration;

use bloodbox::cli::{self, Command};
use bloodbox::config::Config;
use bloodbox::docker::Docker;
use bloodbox::firecracker::Firecracker;
use bloodbox::orchestrator::{FakeOrchestrator, Orchestrator};
use bloodbox::sandboxes::Sandboxes;
use bloodbox::store::Store;
use bloodbox::{api, web};
use clap::Parser;
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::time::{MissedTickBehavior, interval};

const CLEAN_UP_EVERY: Duration = Duration::from_secs(15);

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
    let config = Config::from_env()?;
    let port = config.port;
    // Take the port first. If another copy is running, this fails before touching its sandboxes.
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|error| format!("could not listen on port {port}: {error}"))?;
    match config.backend.as_str() {
        "firecracker" => {
            let slots = config.limits.max_sandboxes;
            let backend = Firecracker::new(&config.data_dir, slots).map_err(|error| error.0)?;
            serve(listener, config, backend).await
        }
        "docker" => {
            let backend = Docker::new(config.agent_path.clone())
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

    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let backend = &config.backend;
    eprintln!(
        "bloodbox: http://127.0.0.1:{} ({backend} backend)",
        config.port
    );
    let site = web::router(sandboxes.clone(), config.key.clone());
    let app = api::router(sandboxes.clone(), config.key).merge(site);
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
            }
        })
        .await?;
    cleaner.abort();
    sandboxes.finish_work().await;
    Ok(())
}
