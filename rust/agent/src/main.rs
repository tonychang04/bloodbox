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
        // Shows that the agent can run here.
        Some("--check") => Ok(()),
        _ => Err(io::Error::other(
            "usage: bloodbox-agent --stdio | --vsock | --check",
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
