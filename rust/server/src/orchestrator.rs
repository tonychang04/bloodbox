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
    ErrorKind, FileEntry, Process, Request, Response, TerminalFrame, read_message, write_message,
};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::outbound::Rules;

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
    /// Start from this snapshot instead of the image.
    pub snapshot: Option<String>,
    /// Nobody needs the snapshot after this start, so a backend can take its files instead of copying them.
    pub last_use: bool,
    /// What the proxy lets through. Only used by backends where `can_filter` is true.
    pub rules: Rules,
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

    /// Whether sandboxes can use the proxy in `outbound.rs`. The backend has to connect it to the agent.
    fn can_filter(&self) -> bool {
        false
    }

    /// Whether the functions below work. A backend without them leaves them out.
    fn can_save(&self) -> bool {
        false
    }

    /// Saves a running sandbox with its memory, under its own ID, and stops it. If this fails, `list`
    /// tells whether the sandbox is still running. `stop` also deletes what was saved.
    fn pause(&self, _id: &str) -> impl Future<Output = Result<(), VmError>> + Send {
        async { Err(cannot_save()) }
    }

    /// Continues a paused sandbox. If this fails, `saved` tells whether it can be tried again.
    fn resume(&self, _spec: &VmSpec) -> impl Future<Output = Result<(), VmError>> + Send {
        async { Err(cannot_save()) }
    }

    /// Saves a copy of a running sandbox under a new ID. The sandbox keeps running.
    fn snapshot(
        &self,
        _id: &str,
        _snapshot: &str,
    ) -> impl Future<Output = Result<(), VmError>> + Send {
        async { Err(cannot_save()) }
    }

    /// The IDs of everything that is completely saved: paused sandboxes and snapshots.
    fn saved(&self) -> impl Future<Output = Result<Vec<String>, VmError>> + Send {
        async { Ok(Vec::new()) }
    }

    /// Succeeds if it's already gone. Sandboxes made from it keep working.
    fn delete_saved(&self, _id: &str) -> impl Future<Output = Result<(), VmError>> + Send {
        async { Ok(()) }
    }
}

fn cannot_save() -> VmError {
    VmError("this backend can't save sandboxes".into())
}

/// The files in each fake sandbox.
type FakeFiles = HashMap<String, BTreeMap<String, Vec<u8>>>;

/// Keeps sandboxes in memory. Files work, but commands are only echoed, never run.
#[derive(Clone, Default)]
pub struct FakeOrchestrator {
    files: Arc<Mutex<FakeFiles>>,
    saved: Arc<Mutex<FakeFiles>>,
    programs: Arc<Mutex<HashMap<String, Vec<Process>>>>,
}

impl FakeOrchestrator {
    fn sandboxes(&self) -> MutexGuard<'_, FakeFiles> {
        self.files.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn saves(&self) -> MutexGuard<'_, FakeFiles> {
        self.saved.lock().unwrap_or_else(PoisonError::into_inner)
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
            Request::Terminal { .. } => (Response::Started, Vec::new()),
            Request::Connect { port } => {
                let message = format!("nothing listens on port {port} of a fake sandbox");
                let kind = ErrorKind::Invalid;
                (Response::Error { kind, message }, Vec::new())
            }
            request => self
                .answer_programs(id, request)
                .unwrap_or_else(|| missing("no such process")),
        }
    }
}

impl FakeOrchestrator {
    /// Every fake program prints its command and ends.
    fn answer_programs(&self, id: &str, request: Request) -> Option<(Response, Vec<u8>)> {
        let mut programs = self.programs.lock().unwrap_or_else(PoisonError::into_inner);
        let all = programs.entry(id.to_owned()).or_default();
        let find = |id: u32| all.iter().find(|program| program.id == id).cloned();
        Some(match request {
            Request::StartProcess(command) => {
                let program = Process {
                    id: u32::try_from(all.len()).ok()? + 1,
                    command: command.command,
                    running: false,
                    exit_code: Some(0),
                };
                all.push(program.clone());
                (Response::Process(program), Vec::new())
            }
            Request::ListProcesses => (Response::Processes { all: all.clone() }, Vec::new()),
            Request::StopProcess { id } => (Response::Process(find(id)?), Vec::new()),
            Request::ReadProcess { id, offset, .. } => {
                let process = find(id)?;
                let output = format!("fake: {}\n", process.command).into_bytes();
                let skip = usize::try_from(offset).ok()?.min(output.len());
                let new = output[skip..].to_vec();
                (Response::ProcessOutput { process, offset }, new)
            }
            _ => return None,
        })
    }
}

fn missing() -> VmError {
    VmError("no such sandbox".into())
}

impl Orchestrator for FakeOrchestrator {
    async fn start(&self, spec: &VmSpec) -> Result<(), VmError> {
        let files = match &spec.snapshot {
            Some(snapshot) => self.saves().get(snapshot).cloned().ok_or_else(missing)?,
            None => BTreeMap::new(),
        };
        // Like a real backend, so that starting too much from it is noticed.
        if let Some(snapshot) = spec.snapshot.as_ref().filter(|_| spec.last_use) {
            self.saves().remove(snapshot);
        }
        self.sandboxes().insert(spec.id.clone(), files);
        Ok(())
    }

    async fn stop(&self, id: &str) -> Result<(), VmError> {
        self.sandboxes().remove(id);
        self.saves().remove(id);
        let mut programs = self.programs.lock().unwrap_or_else(PoisonError::into_inner);
        programs.remove(id);
        Ok(())
    }

    fn can_filter(&self) -> bool {
        true
    }

    fn can_save(&self) -> bool {
        true
    }

    async fn pause(&self, id: &str) -> Result<(), VmError> {
        let files = self.sandboxes().remove(id).ok_or_else(missing)?;
        self.saves().insert(id.to_owned(), files);
        Ok(())
    }

    async fn resume(&self, spec: &VmSpec) -> Result<(), VmError> {
        let files = self.saves().remove(&spec.id).ok_or_else(missing)?;
        self.sandboxes().insert(spec.id.clone(), files);
        Ok(())
    }

    async fn snapshot(&self, id: &str, snapshot: &str) -> Result<(), VmError> {
        let files = self.sandboxes().get(id).cloned().ok_or_else(missing)?;
        self.saves().insert(snapshot.to_owned(), files);
        Ok(())
    }

    async fn saved(&self) -> Result<Vec<String>, VmError> {
        Ok(self.saves().keys().cloned().collect())
    }

    async fn delete_saved(&self, id: &str) -> Result<(), VmError> {
        self.saves().remove(id);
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
            let is_terminal = matches!(request, Request::Terminal { .. });
            let (response, body) = fake.answer(&id, request, body);
            write_message(&mut there, &response, &body).await?;
            // A fake terminal only repeats what is typed.
            if is_terminal {
                loop {
                    if let typed @ TerminalFrame::Data(_) = TerminalFrame::read(&mut there).await? {
                        typed.write(&mut there).await?;
                    }
                }
            }
            io::Result::Ok(())
        });
        Ok(Box::new(here))
    }
}
