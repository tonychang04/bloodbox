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

/// Many programs listen on only one of these addresses.
async fn connect(port: u16) -> io::Result<TcpStream> {
    match TcpStream::connect(("127.0.0.1", port)).await {
        Ok(stream) => Ok(stream),
        Err(error) => TcpStream::connect(("::1", port)).await.map_err(|_| error),
    }
}
