use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::process::ExitCode;
use std::time::Duration;

use bloodbox_agent::Background;
use tokio::io::{AsyncWriteExt, copy, stdin, stdout};
use tokio::net::{UnixListener, UnixStream};

/// Where the agent of a container listens, unless the second argument is another path. Any user of the container may use it, because they are all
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

fn socket() -> String {
    std::env::args().nth(2).unwrap_or_else(|| SOCKET.into())
}

async fn listen_unix() -> io::Result<()> {
    let socket = socket();
    // A container that was stopped and started again still has the old one.
    let _ = fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket)?;
    // A server outside may share the folder, and has another user.
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o666))?;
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
    let (mut from_agent, mut to_agent) = UnixStream::connect(socket()).await?.into_split();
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
    while let Err(error) = UnixStream::connect(socket()).await {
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
        // Without this helper, the sandbox could never be restored again, so it goes on after a problem.
        let (stream, from) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                eprintln!("bloodbox-agent: {error}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        if from.cid() != VMADDR_CID_HOST {
            continue;
        }
        // A connection from before a pause can look open forever, so it must not hold up the next one.
        tokio::spawn(async move {
            if let Err(error) = bloodbox_agent::serve_setup(stream).await {
                eprintln!("bloodbox-agent: {error}");
            }
        });
    }
}

#[cfg(target_os = "linux")]
async fn listen() -> io::Result<()> {
    use bloodbox_agent::protocol::VSOCK_PORT;
    use tokio_vsock::{VMADDR_CID_ANY, VsockAddr, VsockListener};

    let listener = VsockListener::bind(VsockAddr::new(VMADDR_CID_ANY, VSOCK_PORT))?;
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
