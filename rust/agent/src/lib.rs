//! The agent inside every sandbox, and the protocol the server uses to talk to it.
//!
//! Each connection carries one [`Request`] and one [`Response`]. Both are a frame of JSON followed
//! by a frame of raw bytes. A frame is a big-endian `u32` length and then that many bytes.

mod exec;
mod files;
pub mod protocol;
mod setup;

use std::io;

use protocol::{Reply, Request, Response, read_message, write_message};
use tokio::io::{AsyncRead, AsyncWrite};

pub use setup::serve_setup;

/// Answers one request.
///
/// # Errors
/// Fails if the connection breaks or the request can't be understood.
pub async fn serve<S: AsyncRead + AsyncWrite + Unpin>(mut stream: S) -> io::Result<()> {
    let (request, body): (Request, _) = read_message(&mut stream).await?;
    let reply = match request {
        Request::Exec(command) => exec::run(command).await,
        Request::ReadFile { path } => files::read(&path).await,
        Request::WriteFile { path } => files::write(&path, &body).await,
        Request::ListFiles { path } => files::list(&path).await,
    };
    let Reply { response, body } = reply.unwrap_or_else(|error| Reply {
        response: Response::Error {
            kind: error.kind().into(),
            message: error.to_string(),
        },
        body: Vec::new(),
    });
    write_message(&mut stream, &response, &body).await
}
