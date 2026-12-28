//! Messages between the server and the agent.

use std::collections::BTreeMap;
use std::io;
use std::net::Ipv4Addr;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The vsock port the agent listens on inside a microVM.
pub const VSOCK_PORT: u32 = 5000;
/// The vsock port for [`Setup`]. Only root can listen on ports below 1024.
pub const SETUP_PORT: u32 = 1000;
/// The largest file that can be read or written.
pub const MAX_FILE_BYTES: usize = 5 * 1024 * 1024;
/// How much of stdout and of stderr is kept.
pub const MAX_OUTPUT_BYTES: usize = 1024 * 1024;

/// Enough for 1000 of the longest file names, fully escaped.
const MAX_JSON_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Exec(Command),
    ReadFile { path: String },
    WriteFile { path: String },
    ListFiles { path: String },
}

/// What a microVM has to change after it was restored: its clock stood still, and it may have moved to
/// another network device. The answer is [`Response::Written`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Setup {
    /// Milliseconds since 1970.
    pub now_ms: u64,
    pub address: Option<Address>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Address {
    pub guest: Ipv4Addr,
    pub prefix: u8,
    pub gateway: Ipv4Addr,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Command {
    /// Run with `/bin/sh -c`.
    pub command: String,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<String>,
    pub timeout_seconds: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    /// The body is stdout followed by stderr.
    Exec {
        /// `None` if the command was killed.
        exit_code: Option<i32>,
        timed_out: bool,
        /// Some output was dropped because there was too much.
        truncated: bool,
        stdout_bytes: usize,
    },
    /// The body is the file.
    File,
    Written,
    Files {
        entries: Vec<FileEntry>,
    },
    Error {
        kind: ErrorKind,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub name: String,
    pub is_dir: bool,
    pub bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    NotFound,
    Invalid,
    Other,
}

impl From<io::ErrorKind> for ErrorKind {
    fn from(kind: io::ErrorKind) -> Self {
        match kind {
            io::ErrorKind::NotFound => Self::NotFound,
            io::ErrorKind::PermissionDenied
            | io::ErrorKind::IsADirectory
            | io::ErrorKind::NotADirectory
            | io::ErrorKind::InvalidInput
            | io::ErrorKind::FileTooLarge => Self::Invalid,
            _ => Self::Other,
        }
    }
}

pub(crate) struct Reply {
    pub response: Response,
    pub body: Vec<u8>,
}

/// # Errors
/// Fails if the connection breaks or the message is too large.
pub async fn write_message<T: Serialize>(
    stream: &mut (impl AsyncWrite + Unpin),
    message: &T,
    body: &[u8],
) -> io::Result<()> {
    for frame in [serde_json::to_vec(message)?.as_slice(), body] {
        let length = u32::try_from(frame.len()).map_err(|_| too_large())?;
        stream.write_u32(length).await?;
        stream.write_all(frame).await?;
    }
    stream.flush().await
}

/// # Errors
/// Fails if the connection breaks, or the message is too large or isn't what was expected.
pub async fn read_message<T: DeserializeOwned>(
    stream: &mut (impl AsyncRead + Unpin),
) -> io::Result<(T, Vec<u8>)> {
    let json = read_frame(stream, MAX_JSON_BYTES).await?;
    let body = read_frame(stream, MAX_FILE_BYTES).await?;
    Ok((serde_json::from_slice(&json)?, body))
}

/// Sandboxes are not trusted, so this never allocates more than what has really arrived.
async fn read_frame(stream: &mut (impl AsyncRead + Unpin), limit: usize) -> io::Result<Vec<u8>> {
    let length = stream.read_u32().await?;
    if length as usize > limit {
        return Err(too_large());
    }
    let mut frame = Vec::new();
    stream.take(length.into()).read_to_end(&mut frame).await?;
    if frame.len() != length as usize {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(frame)
}

fn too_large() -> io::Error {
    io::Error::new(io::ErrorKind::FileTooLarge, "message is too large")
}
