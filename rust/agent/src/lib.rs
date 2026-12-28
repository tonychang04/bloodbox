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

use protocol::{Reply, Request, Response, read_message, write_message};
use tokio::io::{AsyncRead, AsyncWrite, copy_bidirectional};
use tokio::net::TcpStream;

pub use background::Background;
pub use setup::serve_setup;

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

/// Connects programs to the server's proxy.
#[cfg(target_os = "linux")]
async fn forward_proxy(listener: tokio::net::TcpListener) {
    use tokio_vsock::{VMADDR_CID_HOST, VsockAddr, VsockStream};

    loop {
        let Ok((mut program, _)) = listener.accept().await else {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            continue;
        };
        tokio::spawn(async move {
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
