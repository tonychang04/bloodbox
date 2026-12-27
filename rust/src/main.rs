use std::env;
use std::error::Error;
use std::net::Ipv4Addr;
use std::process::ExitCode;

use bloodbox::api::{ApiKey, router};
use bloodbox::orchestrator::FakeOrchestrator;
use bloodbox::store::Store;
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::task::TaskTracker;

const PORT: u16 = 8080;

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("bloodbox: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Box<dyn Error>> {
    let key = env::var("BLOODBOX_API_KEY")
        .ok()
        .and_then(|key| ApiKey::new(&key))
        .ok_or("set BLOODBOX_API_KEY to at least 32 visible ASCII characters, with no spaces or line breaks")?;
    let db_path = env::var_os("BLOODBOX_DB").unwrap_or_else(|| "bloodbox.db".into());

    // Take the port first. If another copy is running, this fails before touching its records.
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, PORT))
        .await
        .map_err(|error| format!("could not listen on port {PORT}: {error}"))?;
    let store = Store::open(&db_path)
        .map_err(|error| format!("could not open {}: {error}", db_path.display()))?;
    store.recover_interrupted().await?;

    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    eprintln!("bloodbox: http://127.0.0.1:{PORT} (fake orchestrator, no VMs are started)");
    let work = TaskTracker::new();
    axum::serve(listener, router(store, FakeOrchestrator, key, work.clone()))
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
            }
        })
        .await?;
    // Clients may have left, but their creates and deletes still have to finish.
    work.close();
    work.wait().await;
    Ok(())
}
