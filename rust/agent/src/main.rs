use std::fs;
use std::io;
use std::process::ExitCode;
use std::time::Duration;

use bloodbox_agent::Background;
use tokio::io::{AsyncWriteExt, copy, stdin, stdout};
use tokio::net::{UnixListener, UnixStream};

/// Where the agent of a container listens. Any user of the container may use it, because they are all
/// the same person.
const SOCKET: &str = "/tmp/.bloodbox-agent.sock";

#[tokio::main]
async fn main() -> ExitCode {
    let result = match std::env::args().nth(1).as_deref() {
        // The main program of a container.
        Some("--unix") => listen_unix().await,
        // Connects stdin and stdout to the agent of this container, for `docker exec`.
        Some("--stdio") => bridge().await,
        Some("--vsock") => listen().await,
        // Runs as root in a microVM, next to `--vsock`.
        Some("--setup") => listen_for_setup().await,
        // Waits until the agent of this container answers.
        Some("--check") => check().await,
        _ => Err(io::Error::other(
            "usage: bloodbox-agent --vsock | --setup | --unix | --stdio | --check",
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

async fn listen_unix() -> io::Result<()> {
    // A container that was stopped and started again still has the old one.
    let _ = fs::remove_file(SOCKET);
    let listener = UnixListener::bind(SOCKET)?;
    let background = Background::default();
    loop {
        let (stream, _) = listener.accept().await?;
        let background = background.clone();
        tokio::spawn(async move {
            if let Err(error) = bloodbox_agent::serve(stream, &background).await {
                eprintln!("bloodbox-agent: {error}");
            }
        });
    }
}

async fn bridge() -> io::Result<()> {
    let (mut from_agent, mut to_agent) = UnixStream::connect(SOCKET).await?.into_split();
    let sending = async {
        copy(&mut stdin(), &mut to_agent).await?;
        to_agent.shutdown().await?;
        // The answer may still be on its way.
        std::future::pending::<io::Result<()>>().await
    };
    let mut stdout = stdout();
    tokio::select! {
        result = sending => result?,
        result = copy(&mut from_agent, &mut stdout) => {
            result?;
            stdout.flush().await?;
        }
    }
    // Only this closes stdout, which tells the server that the answer is complete. Returning would wait for
    // stdin first.
    std::process::exit(0)
}

async fn check() -> io::Result<()> {
    let mut tries = 0;
    while let Err(error) = UnixStream::connect(SOCKET).await {
        tries += 1;
        if tries == 100 {
            return Err(error);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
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
    let background = Background::default();
    tokio::spawn(async {
        if let Err(error) = forward_proxy().await {
            eprintln!("bloodbox-agent: proxy: {error}");
        }
    });
    loop {
        let (stream, _) = listener.accept().await?;
        let background = background.clone();
        tokio::spawn(async move {
            if let Err(error) = bloodbox_agent::serve(stream, &background).await {
                eprintln!("bloodbox-agent: {error}");
            }
        });
    }
}

/// Connects programs to the server's proxy. If this sandbox has none, their connections just end.
#[cfg(target_os = "linux")]
async fn forward_proxy() -> io::Result<()> {
    use bloodbox_agent::protocol::{PROXY_PORT, PROXY_VSOCK_PORT};
    use tokio::net::TcpListener;
    use tokio_vsock::{VMADDR_CID_HOST, VsockAddr, VsockStream};

    let listener = TcpListener::bind(("127.0.0.1", PROXY_PORT)).await?;
    loop {
        let (mut program, _) = listener.accept().await?;
        tokio::spawn(async move {
            let proxy = VsockAddr::new(VMADDR_CID_HOST, PROXY_VSOCK_PORT);
            if let Ok(mut proxy) = VsockStream::connect(proxy).await {
                let _ = tokio::io::copy_bidirectional(&mut program, &mut proxy).await;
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
