//! A backend for tests, which needs nothing from the machine.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bloodbox_agent::protocol::{
    ErrorKind, FileEntry, Process, Request, Response, TerminalFrame, read_message, write_message,
};

use crate::orchestrator::{Orchestrator, Stream, VmError, VmSpec};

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
