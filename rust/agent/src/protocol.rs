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
/// Programs in a microVM find the proxy of `outbound.rs` here, on `127.0.0.1`.
pub const PROXY_PORT: u16 = 3128;
/// The vsock port of the same proxy on the server's side.
pub const PROXY_VSOCK_PORT: u32 = 1080;
/// The largest file that can be read or written.
pub const MAX_FILE_BYTES: usize = 5 * 1024 * 1024;
/// How much of stdout and of stderr is kept.
pub const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
/// The most output of a background program in one answer.
pub const MAX_READ_BYTES: usize = 256 * 1024;

/// Enough for 1000 of the longest file names, fully escaped.
const MAX_JSON_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Exec(Command),
    ReadFile {
        path: String,
    },
    WriteFile {
        path: String,
    },
    ListFiles {
        path: String,
    },
    /// Starts a program that keeps running after this request. Its `timeout_seconds` is ignored.
    StartProcess(Command),
    ListProcesses,
    /// Reads a program's output from `offset` on. If there is none yet, waits for it up to `wait_ms`.
    ReadProcess {
        id: u32,
        offset: u64,
        wait_ms: u32,
    },
    /// Kills a program and everything it started.
    StopProcess {
        id: u32,
    },
    /// Opens a shell. After [`Response::Started`], both sides send [`TerminalFrame`]s.
    Terminal {
        #[serde(flatten)]
        size: Size,
        /// Agents in older snapshots don't know this.
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    /// Offers the server's proxy on [`PROXY_PORT`]. Only microVMs have one.
    StartProxy,
    /// Connects to a program that listens in the sandbox. After [`Response::Started`], the connection
    /// carries that program's bytes.
    Connect {
        port: u16,
    },
}

/// The size of a terminal, in characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
}

/// A program that runs in the background.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Process {
    pub id: u32,
    pub command: String,
    pub running: bool,
    /// `None` while it runs, or if it was killed.
    pub exit_code: Option<i32>,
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
    Process(Process),
    Processes {
        all: Vec<Process>,
    },
    /// The body is stdout and stderr together, in the order they were written.
    ProcessOutput {
        process: Process,
        /// Where the body starts. Later than what was asked for if older output is gone.
        offset: u64,
    },
    /// From here on, the connection carries something else.
    Started,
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
            | io::ErrorKind::ConnectionRefused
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

impl From<Response> for Reply {
    fn from(response: Response) -> Self {
        Self {
            response,
            body: Vec::new(),
        }
    }
}

/// What the two sides of a terminal send each other: a kind, a big-endian `u32` length and the content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalFrame {
    /// What was typed, or what the terminal shows.
    Data(Vec<u8>),
    /// Only sent to the agent.
    Resize(Size),
    /// The last frame from the agent. `None` if the shell was killed.
    Exit(Option<i32>),
}

impl TerminalFrame {
    const LONGEST: usize = 64 * 1024;

    /// # Errors
    /// Fails if the connection breaks.
    pub async fn write(&self, stream: &mut (impl AsyncWrite + Unpin)) -> io::Result<()> {
        let (kind, content) = match self {
            Self::Data(bytes) => (0, bytes.clone()),
            Self::Resize(size) => (
                1,
                [size.cols.to_be_bytes(), size.rows.to_be_bytes()].concat(),
            ),
            Self::Exit(code) => (
                2,
                code.map_or(Vec::new(), |code| code.to_be_bytes().to_vec()),
            ),
        };
        if kind == 0 && content.len() > Self::LONGEST {
            return Err(too_large());
        }
        let length = u32::try_from(content.len()).map_err(|_| too_large())?;
        stream.write_u8(kind).await?;
        stream.write_u32(length).await?;
        stream.write_all(&content).await?;
        stream.flush().await
    }

    /// Not safe to cancel: a frame could be read halfway.
    ///
    /// # Errors
    /// Fails if the connection breaks or the frame makes no sense.
    pub async fn read(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<Self> {
        let kind = stream.read_u8().await?;
        let content = read_frame(stream, Self::LONGEST).await?;
        let invalid = || io::Error::from(io::ErrorKind::InvalidData);
        match (kind, content.as_slice()) {
            (0, _) => Ok(Self::Data(content)),
            (1, &[a, b, c, d]) => Ok(Self::Resize(Size {
                cols: u16::from_be_bytes([a, b]),
                rows: u16::from_be_bytes([c, d]),
            })),
            (2, []) => Ok(Self::Exit(None)),
            (2, &[a, b, c, d]) => Ok(Self::Exit(Some(i32::from_be_bytes([a, b, c, d])))),
            _ => Err(invalid()),
        }
    }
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
