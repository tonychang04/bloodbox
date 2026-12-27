//! What a VM backend has to do, and a fake one for tests.
//!
//! To add a backend, implement [`Orchestrator`] and add it to `main.rs`. Commands and files work
//! through the agent, so a backend only has to start sandboxes and connect to them.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::future::Future;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bloodbox_agent::protocol::{
    ErrorKind, FileEntry, Request, Response, read_message, write_message,
};
use tokio::io::{AsyncRead, AsyncWrite};

/// Why a backend could not do something. API clients can see this text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmError(pub String);

impl fmt::Display for VmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmSpec {
    /// 32 lowercase hexadecimal digits.
    pub id: String,
    pub image: String,
    pub cpus: u32,
    pub memory_mb: u32,
    pub internet: bool,
}

/// A connection to the agent in a sandbox.
pub trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}

pub trait Orchestrator: Send + Sync + 'static {
    /// Returns once the agent in the sandbox can be reached. Cleans up after itself if it fails.
    fn start(&self, spec: &VmSpec) -> impl Future<Output = Result<(), VmError>> + Send;

    /// Succeeds if the VM is already gone, so a failed delete can be retried. Two deletes may call
    /// this at the same time for the same sandbox.
    fn stop(&self, id: &str) -> impl Future<Output = Result<(), VmError>> + Send;

    /// The IDs of all running sandboxes, including ones from before a restart.
    fn list(&self) -> impl Future<Output = Result<Vec<String>, VmError>> + Send;

    /// The images a sandbox can start from.
    fn images(&self) -> impl Future<Output = Result<Vec<String>, VmError>> + Send;

    fn connect(&self, id: &str) -> impl Future<Output = Result<Box<dyn Stream>, VmError>> + Send;
}

/// The files in each fake sandbox.
type FakeFiles = HashMap<String, BTreeMap<String, Vec<u8>>>;

/// Keeps sandboxes in memory. Files work, but commands are only echoed, never run.
#[derive(Clone, Default)]
pub struct FakeOrchestrator {
    files: Arc<Mutex<FakeFiles>>,
}

impl FakeOrchestrator {
    fn sandboxes(&self) -> MutexGuard<'_, FakeFiles> {
        self.files.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn answer(&self, id: &str, request: Request, body: Vec<u8>) -> (Response, Vec<u8>) {
        let mut sandboxes = self.sandboxes();
        let missing = |message: &str| {
            let message = message.to_owned();
            (
                Response::Error {
                    kind: ErrorKind::NotFound,
                    message,
                },
                Vec::new(),
            )
        };
        let Some(files) = sandboxes.get_mut(id) else {
            return missing("no such sandbox");
        };
        match request {
            Request::Exec(command) => {
                let stdout = format!("fake: {}\n", command.command).into_bytes();
                let response = Response::Exec {
                    exit_code: Some(0),
                    timed_out: false,
                    truncated: false,
                    stdout_bytes: stdout.len(),
                };
                (response, stdout)
            }
            Request::ReadFile { path } => match files.get(&path) {
                Some(body) => (Response::File, body.clone()),
                None => missing("no such file"),
            },
            Request::WriteFile { path } => {
                files.insert(path, body);
                (Response::Written, Vec::new())
            }
            Request::ListFiles { path } => {
                if files.contains_key(&path) {
                    let message = "not a folder".to_owned();
                    let kind = ErrorKind::Invalid;
                    return (Response::Error { kind, message }, Vec::new());
                }
                let folder = format!("{}/", path.trim_end_matches('/'));
                // The same folder can hold many files, so a map lists it once.
                let entries: BTreeMap<_, _> = files
                    .iter()
                    .filter_map(|(path, body)| {
                        let rest = path.strip_prefix(&folder)?;
                        let (name, is_dir) = match rest.split_once('/') {
                            Some((name, _)) => (name.to_owned(), true),
                            None => (rest.to_owned(), false),
                        };
                        let bytes = if is_dir { 0 } else { body.len() as u64 };
                        Some((
                            name.clone(),
                            FileEntry {
                                name,
                                is_dir,
                                bytes,
                            },
                        ))
                    })
                    .collect();
                if entries.is_empty() && folder != "/" {
                    return missing("no such folder");
                }
                let entries = entries.into_values().collect();
                (Response::Files { entries }, Vec::new())
            }
        }
    }
}

impl Orchestrator for FakeOrchestrator {
    async fn start(&self, spec: &VmSpec) -> Result<(), VmError> {
        self.sandboxes().insert(spec.id.clone(), BTreeMap::new());
        Ok(())
    }

    async fn stop(&self, id: &str) -> Result<(), VmError> {
        self.sandboxes().remove(id);
        Ok(())
    }

    async fn list(&self) -> Result<Vec<String>, VmError> {
        Ok(self.sandboxes().keys().cloned().collect())
    }

    async fn images(&self) -> Result<Vec<String>, VmError> {
        Ok(vec!["default".into()])
    }

    async fn connect(&self, id: &str) -> Result<Box<dyn Stream>, VmError> {
        let (here, mut there) = tokio::io::duplex(64 * 1024);
        let fake = self.clone();
        let id = id.to_owned();
        tokio::spawn(async move {
            let (request, body) = read_message(&mut there).await?;
            let (response, body) = fake.answer(&id, request, body);
            write_message(&mut there, &response, &body).await?;
            io::Result::Ok(())
        });
        Ok(Box::new(here))
    }
}
