//! The agent inside every sandbox, and the protocol the server uses to talk to it.
//!
//! Each connection carries one [`Request`] and one [`Response`]. After some requests, it then carries a
//! terminal or a connection to a program in the sandbox. Requests and responses are a frame of JSON followed
//! by a frame of raw bytes. A frame is a big-endian `u32` length and then that many bytes.

mod background;
mod exec;
mod files;
pub mod protocol;
mod setup;
mod terminal;

use std::io;
use std::time::Duration;

use protocol::{Reply, Request, Response, read_message, write_message};
use tokio::io::{AsyncRead, AsyncWrite, copy_bidirectional};
use tokio::net::TcpStream;
use tokio::time::sleep;

pub use background::Background;
pub use setup::serve_setup;

/// `outbound.rs` serves as many for each sandbox.
#[cfg(target_os = "linux")]
const MAX_PROXY_CONNECTIONS: usize = 128;

/// Waits for the next connection. The sandbox can't be used without its agent, so this goes on after a problem.
pub async fn accept<T, F>(mut next: impl FnMut() -> F) -> T
where
    F: Future<Output = io::Result<T>>,
{
    loop {
        match next().await {
            Ok(accepted) => return accepted,
            Err(error) => {
                eprintln!("bloodbox-agent: {error}");
                // Usually too many open files. Trying again at once would keep a CPU busy.
                sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

/// Answers one request. All connections of an agent share `background`.
///
/// # Errors
/// Fails if the connection breaks or the request can't be understood.
pub async fn serve<S>(mut stream: S, background: &Background) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (request, body): (Request, _) = read_message(&mut stream).await?;
    let reply = match request {
        Request::Exec(command) => exec::run(command).await,
        Request::ReadFile { path } => files::read(&path).await,
        Request::WriteFile { path } => files::write(&path, &body).await,
        Request::ListFiles { path } => files::list(&path).await,
        Request::StartProcess(command) => background.start(&command),
        Request::StartProxy => start_proxy().await,
        Request::ListProcesses => Ok(background.list()),
        Request::ReadProcess {
            id,
            offset,
            wait_ms,
        } => background.read(id, offset, wait_ms).await,
        Request::StopProcess { id } => background.stop(id).await,
        Request::Terminal { size, env } => {
            return terminal::run(stream, size, &env).await;
        }
        Request::Connect { port } => match connect(port).await {
            Ok(mut program) => {
                write_message(&mut stream, &Response::Started, &[]).await?;
                copy_bidirectional(&mut stream, &mut program).await?;
                return Ok(());
            }
            Err(error) => Err(error),
        },
    };
    let Reply { response, body } = reply.unwrap_or_else(|error| {
        Response::Error {
            kind: error.kind().into(),
            message: error.to_string(),
        }
        .into()
    });
    write_message(&mut stream, &response, &body).await
}

#[cfg(target_os = "linux")]
async fn start_proxy() -> io::Result<protocol::Reply> {
    static STARTED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    // A restored copy may already have it.
    STARTED
        .get_or_try_init(|| async {
            let listener =
                tokio::net::TcpListener::bind(("127.0.0.1", protocol::PROXY_PORT)).await?;
            tokio::spawn(forward_proxy(listener));
            io::Result::Ok(())
        })
        .await?;
    Ok(Response::Written.into())
}

/// Connects programs to the server's proxy. More programs than the server serves at once wait here, so they
/// can't use up the agent's open files.
#[cfg(target_os = "linux")]
async fn forward_proxy(listener: tokio::net::TcpListener) {
    use std::sync::Arc;
    use tokio::sync::Semaphore;
    use tokio_vsock::{VMADDR_CID_HOST, VsockAddr, VsockStream};

    let free = Arc::new(Semaphore::new(MAX_PROXY_CONNECTIONS));
    loop {
        let Ok(permit) = free.clone().acquire_owned().await else {
            return;
        };
        let (mut program, _) = accept(|| listener.accept()).await;
        tokio::spawn(async move {
            let _permit = permit;
            let proxy = VsockAddr::new(VMADDR_CID_HOST, protocol::PROXY_VSOCK_PORT);
            if let Ok(mut proxy) = VsockStream::connect(proxy).await {
                let _ = copy_bidirectional(&mut program, &mut proxy).await;
            }
        });
    }
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::unused_async)] // The Linux version awaits.
async fn start_proxy() -> io::Result<protocol::Reply> {
    Err(io::Error::other("vsock needs Linux"))
}

/// Many programs listen on only one of these addresses.
async fn connect(port: u16) -> io::Result<TcpStream> {
    match TcpStream::connect(("127.0.0.1", port)).await {
        Ok(stream) => Ok(stream),
        Err(error) => TcpStream::connect(("::1", port)).await.map_err(|_| error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_failed_accept_does_not_end_the_agent() {
        let mut tries = 0;
        let accepted = accept(|| {
            tries += 1;
            std::future::ready(if tries < 3 {
                Err(io::Error::other("too many open files"))
            } else {
                Ok(tries)
            })
        });
        assert_eq!(accepted.await, 3);
    }
}
