use std::io;
use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    let result = match std::env::args().nth(1).as_deref() {
        // One request over stdin and stdout, for `docker exec`.
        Some("--stdio") => {
            bloodbox_agent::serve(tokio::io::join(tokio::io::stdin(), tokio::io::stdout())).await
        }
        Some("--vsock") => listen().await,
        // Runs as root in a microVM, next to `--vsock`.
        Some("--setup") => listen_for_setup().await,
        // Shows that the agent can run here.
        Some("--check") => Ok(()),
        _ => Err(io::Error::other(
            "usage: bloodbox-agent --stdio | --vsock | --setup | --check",
        )),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("bloodbox-agent: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Only the server may change the clock and the address, not programs in the sandbox.
#[cfg(target_os = "linux")]
async fn listen_for_setup() -> io::Result<()> {
    use bloodbox_agent::protocol::SETUP_PORT;
    use tokio_vsock::{VMADDR_CID_ANY, VMADDR_CID_HOST, VsockAddr, VsockListener};

    let listener = VsockListener::bind(VsockAddr::new(VMADDR_CID_ANY, SETUP_PORT))?;
    loop {
        let (stream, from) = listener.accept().await?;
        if from.cid() == VMADDR_CID_HOST
            && let Err(error) = bloodbox_agent::serve_setup(stream).await
        {
            eprintln!("bloodbox-agent: {error}");
        }
    }
}

#[cfg(target_os = "linux")]
async fn listen() -> io::Result<()> {
    use bloodbox_agent::protocol::VSOCK_PORT;
    use tokio_vsock::{VMADDR_CID_ANY, VsockAddr, VsockListener};

    let listener = VsockListener::bind(VsockAddr::new(VMADDR_CID_ANY, VSOCK_PORT))?;
    loop {
        let (stream, _) = listener.accept().await?;
        tokio::spawn(async move {
            if let Err(error) = bloodbox_agent::serve(stream).await {
                eprintln!("bloodbox-agent: {error}");
            }
        });
    }
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::unused_async)] // The Linux version awaits.
async fn listen() -> io::Result<()> {
    Err(io::Error::other("vsock needs Linux"))
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::unused_async)] // The Linux version awaits.
async fn listen_for_setup() -> io::Result<()> {
    Err(io::Error::other("vsock needs Linux"))
}
