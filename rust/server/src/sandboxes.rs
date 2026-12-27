//! What can be done with sandboxes. The API and the website both use this.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bloodbox_agent::protocol::{
    Command, ErrorKind, FileEntry, Request, Response, read_message, write_message,
};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;

use crate::config::memory_mb;
use crate::orchestrator::{Orchestrator, VmError, VmSpec};
use crate::store::{BeginStop, Insert, Sandbox, State, Store, StoreError, Usage};

pub const DEFAULT_TIMEOUT_MINUTES: u32 = 30;
pub const MAX_TIMEOUT_MINUTES: u32 = 24 * 60;
const DEFAULT_COMMAND_SECONDS: u32 = 60;
const MAX_COMMAND_SECONDS: u32 = 10 * 60;
const MAX_NAME_LEN: usize = 40;
const MAX_CPUS: u32 = 8;
const MIN_MEMORY_MB: u32 = 128;
const MAX_MEMORY_MB: u32 = 16 * 1024;
/// How long the agent may take on top of the command's own time limit.
const AGENT_GRACE: Duration = Duration::from_secs(10);

/// What the server may promise to all sandboxes together, after overselling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Limits {
    pub max_sandboxes: u32,
    pub cpus: u32,
    pub memory_mb: u32,
    /// New sandboxes are refused when the server really has less free memory than this.
    pub min_free_memory_mb: u32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct NewSandbox {
    pub name: String,
    pub image: String,
    pub cpus: u32,
    pub memory_mb: u32,
    pub timeout_minutes: u32,
    pub internet: bool,
}

impl Default for NewSandbox {
    fn default() -> Self {
        Self {
            name: String::new(),
            image: "default".into(),
            cpus: 1,
            memory_mb: 512,
            timeout_minutes: DEFAULT_TIMEOUT_MINUTES,
            internet: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewCommand {
    pub command: String,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub timeout_seconds: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandResult {
    pub stdout: String,
    pub stderr: String,
    /// `null` if the command was killed.
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServerInfo {
    pub images: Vec<String>,
    pub limits: Limits,
    pub used: Usage,
}

#[derive(Debug)]
pub enum Error {
    Invalid {
        code: &'static str,
        message: String,
    },
    NotFound(String),
    LimitReached(u32),
    NoCapacity(&'static str),
    /// The sandbox is in the wrong state for this.
    Conflict {
        code: &'static str,
        message: String,
    },
    StartFailed {
        id: String,
        reason: String,
    },
    StopFailed {
        id: String,
        reason: String,
    },
    /// The backend or the agent failed.
    Backend(String),
    /// Clients don't see this text.
    Internal(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid { message, .. }
            | Self::NotFound(message)
            | Self::Conflict { message, .. }
            | Self::Backend(message)
            | Self::Internal(message) => f.write_str(message),
            Self::LimitReached(limit) => write!(
                f,
                "this server allows {limit} sandboxes, so delete one before creating another"
            ),
            Self::NoCapacity(what) => write!(f, "the server doesn't have enough {what} left"),
            Self::StartFailed { id, reason } => write!(f, "sandbox {id} could not start: {reason}"),
            Self::StopFailed { id, reason } => {
                write!(f, "sandbox {id} could not be stopped, try again: {reason}")
            }
        }
    }
}

impl std::error::Error for Error {}

impl From<StoreError> for Error {
    fn from(error: StoreError) -> Self {
        Self::Internal(error.to_string())
    }
}

impl From<VmError> for Error {
    fn from(error: VmError) -> Self {
        Self::Backend(error.0)
    }
}

pub struct Sandboxes<O>(Arc<Inner<O>>);

struct Inner<O> {
    store: Store,
    orchestrator: O,
    limits: Limits,
    work: TaskTracker,
    /// Sandboxes that are being started or stopped right now.
    busy: Mutex<HashSet<String>>,
}

impl<O> Clone for Sandboxes<O> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

/// Marks a sandbox as busy until it is dropped.
struct Busy<O> {
    sandboxes: Sandboxes<O>,
    id: String,
}

impl<O> Drop for Busy<O> {
    fn drop(&mut self) {
        self.sandboxes.busy().remove(&self.id);
    }
}

impl<O> Sandboxes<O> {
    fn busy(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.0.busy.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns `None` if the sandbox is already busy.
    fn mark_busy(&self, id: &str) -> Option<Busy<O>> {
        self.busy().insert(id.to_owned()).then(|| Busy {
            sandboxes: self.clone(),
            id: id.to_owned(),
        })
    }
}

impl<O: Orchestrator> Sandboxes<O> {
    #[must_use]
    pub fn new(store: Store, orchestrator: O, limits: Limits) -> Self {
        Self(Arc::new(Inner {
            store,
            orchestrator,
            limits,
            work: TaskTracker::new(),
            busy: Mutex::default(),
        }))
    }

    /// Waits for creates and deletes whose clients may already have left.
    pub async fn finish_work(&self) {
        self.0.work.close();
        self.0.work.wait().await;
    }

    /// # Errors
    /// Fails if the database or the backend does.
    pub async fn info(&self) -> Result<ServerInfo, Error> {
        Ok(ServerInfo {
            images: self.0.orchestrator.images().await?,
            limits: self.0.limits,
            used: self.0.store.usage().await?,
        })
    }

    /// Lists sandboxes, oldest first.
    ///
    /// # Errors
    /// Fails if the database does.
    pub async fn list(&self) -> Result<Vec<Sandbox>, Error> {
        Ok(self.0.store.list().await?)
    }

    /// # Errors
    /// Fails if the sandbox doesn't exist.
    pub async fn get(&self, id: &str) -> Result<Sandbox, Error> {
        let found = self.0.store.get(id.to_owned()).await?;
        found.ok_or_else(|| Error::NotFound("sandbox not found".into()))
    }

    /// # Errors
    /// Fails if the request is invalid, the server is full or the VM can't start.
    pub async fn create(&self, new: NewSandbox) -> Result<Sandbox, Error> {
        validate(&new)?;
        if !self.0.orchestrator.images().await?.contains(&new.image) {
            return Err(invalid(
                "invalid_image",
                format!("there is no image called {:?}", new.image),
            ));
        }
        if memory_mb("MemAvailable").is_some_and(|free| free < self.0.limits.min_free_memory_mb) {
            return Err(Error::NoCapacity("free memory"));
        }
        let id = random_hex()?;
        let now = OffsetDateTime::now_utc();
        let sandbox = Sandbox {
            id: id.clone(),
            name: new.name,
            state: State::Starting,
            reason: String::new(),
            created_at: timestamp(now)?,
            expires_at: expiry(now, new.timeout_minutes)?,
            image: new.image.clone(),
            cpus: new.cpus,
            memory_mb: new.memory_mb,
            internet: new.internet,
        };
        let spec = VmSpec {
            id,
            image: new.image,
            cpus: new.cpus,
            memory_mb: new.memory_mb,
            internet: new.internet,
        };
        let this = self.clone();
        self.finish_even_if_disconnected(async move { this.start(sandbox, spec).await })
            .await
    }

    async fn start(&self, sandbox: Sandbox, spec: VmSpec) -> Result<Sandbox, Error> {
        let Inner {
            store,
            orchestrator,
            limits,
            ..
        } = &*self.0;
        let id = spec.id.clone();
        // Before the record exists, so cleanup never sees it as abandoned.
        let _busy = self.mark_busy(&id);
        match store.insert(sandbox, *limits).await? {
            Insert::Added => {}
            Insert::TooMany => return Err(Error::LimitReached(limits.max_sandboxes)),
            Insert::NoCpus => return Err(Error::NoCapacity("CPU")),
            Insert::NoMemory => return Err(Error::NoCapacity("memory")),
        }
        let started = orchestrator.start(&spec).await;
        let outcome = started.clone().map_err(|VmError(reason)| reason);
        let saved = store.finish_start(id.clone(), outcome).await;
        if let Err(VmError(reason)) = started {
            saved?;
            return Err(Error::StartFailed { id, reason });
        }
        let cause = match saved {
            Ok(Some(made)) => return Ok(made),
            Ok(None) => format!("sandbox {id} changed while starting"),
            Err(error) => error.to_string(),
        };
        // The VM is running, but its record doesn't say so. Don't leave it behind.
        if let Err(VmError(reason)) = orchestrator.stop(&id).await {
            eprintln!("bloodbox: could not stop sandbox {id}: {reason}");
        }
        Err(Error::Internal(cause))
    }

    /// Stops a sandbox and removes its record. Succeeds if it's already gone.
    ///
    /// # Errors
    /// Fails if the sandbox is still starting or stopping, or if its VM can't be stopped.
    pub async fn delete(&self, id: &str) -> Result<(), Error> {
        let this = self.clone();
        let id = id.to_owned();
        self.finish_even_if_disconnected(async move { this.stop(id).await })
            .await
    }

    async fn stop(&self, id: String) -> Result<(), Error> {
        let Inner {
            store,
            orchestrator,
            ..
        } = &*self.0;
        let busy = self.mark_busy(&id);
        if busy.is_none() {
            let state = store.get(id.clone()).await?.map(|found| found.state);
            return match state {
                None => Ok(()),
                Some(State::Starting) => Err(still_starting(&id)),
                Some(_) => Err(Error::Conflict {
                    code: "still_stopping",
                    message: format!("sandbox {id} is already being stopped"),
                }),
            };
        }
        match store.begin_stop(id.clone()).await? {
            BeginStop::Missing => return Ok(()),
            BeginStop::StillStarting => return Err(still_starting(&id)),
            BeginStop::Stopping => {}
        }
        if let Err(VmError(reason)) = orchestrator.stop(&id).await {
            store
                .record_stop_failure(id.clone(), reason.clone())
                .await?;
            return Err(Error::StopFailed { id, reason });
        }
        store.remove(id).await?;
        Ok(())
    }

    /// Keeps a running sandbox for at least this many minutes from now. Never shortens its time.
    ///
    /// # Errors
    /// Fails if the time is invalid or the sandbox isn't running.
    pub async fn extend(&self, id: &str, timeout_minutes: u32) -> Result<Sandbox, Error> {
        validate_timeout(timeout_minutes)?;
        let expires_at = expiry(OffsetDateTime::now_utc(), timeout_minutes)?;
        match self.0.store.extend(id.to_owned(), expires_at).await? {
            Some(extended) => Ok(extended),
            None => Err(self.why_not_running(id).await),
        }
    }

    /// # Errors
    /// Fails if the request is invalid, the sandbox isn't running or the agent can't be reached.
    pub async fn exec(&self, id: &str, new: NewCommand) -> Result<CommandResult, Error> {
        let timeout_seconds = new.timeout_seconds.unwrap_or(DEFAULT_COMMAND_SECONDS);
        if !(1..=MAX_COMMAND_SECONDS).contains(&timeout_seconds) {
            let message = format!("timeout_seconds must be from 1 to {MAX_COMMAND_SECONDS}");
            return Err(invalid("invalid_timeout", message));
        }
        let has_nul = |text: &String| text.contains('\0');
        let bad_env = |(name, value): (&String, &String)| {
            name.is_empty() || name.contains('=') || has_nul(name) || has_nul(value)
        };
        if new.command.trim().is_empty()
            || has_nul(&new.command)
            || new.cwd.as_ref().is_some_and(has_nul)
            || new.env.iter().any(bad_env)
        {
            let message = "command, cwd or env is empty or has characters that aren't allowed";
            return Err(invalid("invalid_command", message));
        }
        let command = Command {
            command: new.command,
            env: new.env,
            cwd: new.cwd,
            timeout_seconds,
        };
        let limit = Duration::from_secs(timeout_seconds.into());
        let (response, body) = self.ask(id, Request::Exec(command), &[], limit).await?;
        let Response::Exec {
            exit_code,
            timed_out,
            truncated,
            stdout_bytes,
        } = response
        else {
            return Err(unexpected());
        };
        let (stdout, stderr) = body.split_at_checked(stdout_bytes).ok_or_else(unexpected)?;
        Ok(CommandResult {
            stdout: String::from_utf8_lossy(stdout).into_owned(),
            stderr: String::from_utf8_lossy(stderr).into_owned(),
            exit_code,
            timed_out,
            truncated,
        })
    }

    /// # Errors
    /// Fails if the file can't be read or the sandbox isn't running.
    pub async fn read_file(&self, id: &str, path: &str) -> Result<Vec<u8>, Error> {
        let path = absolute(path)?;
        match self
            .ask(id, Request::ReadFile { path }, &[], Duration::ZERO)
            .await?
        {
            (Response::File, body) => Ok(body),
            _ => Err(unexpected()),
        }
    }

    /// # Errors
    /// Fails if the file can't be written or the sandbox isn't running.
    pub async fn write_file(&self, id: &str, path: &str, body: &[u8]) -> Result<(), Error> {
        let path = absolute(path)?;
        match self
            .ask(id, Request::WriteFile { path }, body, Duration::ZERO)
            .await?
        {
            (Response::Written, _) => Ok(()),
            _ => Err(unexpected()),
        }
    }

    /// # Errors
    /// Fails if the folder can't be listed or the sandbox isn't running.
    pub async fn list_files(&self, id: &str, path: &str) -> Result<Vec<FileEntry>, Error> {
        let path = absolute(path)?;
        match self
            .ask(id, Request::ListFiles { path }, &[], Duration::ZERO)
            .await?
        {
            (Response::Files { entries }, _) => Ok(entries),
            _ => Err(unexpected()),
        }
    }

    async fn ask(
        &self,
        id: &str,
        request: Request,
        body: &[u8],
        limit: Duration,
    ) -> Result<(Response, Vec<u8>), Error> {
        if self.get(id).await?.state != State::Running {
            return Err(self.why_not_running(id).await);
        }
        let mut stream = self.0.orchestrator.connect(id).await?;
        let asking = async {
            write_message(&mut stream, &request, body).await?;
            read_message(&mut stream).await
        };
        let (response, body) = timeout(limit + AGENT_GRACE, asking)
            .await
            .map_err(|_| Error::Backend("the sandbox did not answer in time".into()))?
            .map_err(|error| Error::Backend(format!("the sandbox did not answer: {error}")))?;
        match response {
            Response::Error {
                kind: ErrorKind::NotFound,
                message,
            } => Err(Error::NotFound(message)),
            Response::Error {
                kind: ErrorKind::Invalid,
                message,
            } => Err(invalid("invalid_request", message)),
            Response::Error {
                kind: ErrorKind::Other,
                message,
            } => Err(Error::Backend(message)),
            response => Ok((response, body)),
        }
    }

    async fn why_not_running(&self, id: &str) -> Error {
        match self.get(id).await {
            Ok(found) => Error::Conflict {
                code: "not_running",
                message: format!("sandbox {id} is {}", found.state.as_str()),
            },
            Err(error) => error,
        }
    }

    /// Makes the records and the real VMs agree again, and deletes expired sandboxes. Runs when the
    /// server starts and then regularly.
    ///
    /// # Errors
    /// Fails if the database or the backend does. The next run continues where this one stopped.
    pub async fn clean_up(&self) -> Result<(), Error> {
        let Inner {
            store,
            orchestrator,
            ..
        } = &*self.0;
        // The order matters. A sandbox that was running before `alive` was listed must be in it, and
        // every VM in it must have a record afterwards.
        let before = store.list().await?;
        let alive: HashSet<_> = orchestrator.list().await?.into_iter().collect();
        let after = store.list().await?;

        for sandbox in before {
            let id = sandbox.id;
            let Some(_busy) = self.mark_busy(&id) else {
                continue;
            };
            match sandbox.state {
                State::Starting => {
                    let reason = "the server stopped while this was starting";
                    store.fail(id, State::Starting, reason).await?;
                }
                State::Running if !alive.contains(&id) => {
                    store
                        .fail(id, State::Running, "the sandbox stopped unexpectedly")
                        .await?;
                }
                _ => {}
            }
        }
        for id in &alive {
            let state = after
                .iter()
                .find(|found| found.id == *id)
                .map(|found| found.state);
            if matches!(state, None | Some(State::Starting | State::Failed))
                && let Some(_busy) = self.mark_busy(id)
            {
                // One stuck VM must not hold up the rest. The next run tries it again.
                if let Err(VmError(reason)) = orchestrator.stop(id).await {
                    eprintln!("bloodbox: could not stop sandbox {id}: {reason}");
                }
            }
        }
        store
            .stop_expired(timestamp(OffsetDateTime::now_utc())?)
            .await?;
        for sandbox in store.list().await? {
            if sandbox.state == State::Stopping {
                match self.delete(&sandbox.id).await {
                    Ok(()) | Err(Error::Conflict { .. }) => {}
                    Err(error) => eprintln!("bloodbox: {error}"),
                }
            }
        }
        Ok(())
    }

    /// Axum drops a handler when its client disconnects. Running the work in its own task means a
    /// sandbox can't be left half started or half stopped. The tracker lets shutdown wait for it.
    async fn finish_even_if_disconnected<T: Send + 'static>(
        &self,
        work: impl Future<Output = Result<T, Error>> + Send + 'static,
    ) -> Result<T, Error> {
        self.0
            .work
            .spawn(work)
            .await
            .map_err(|error| Error::Internal(format!("task: {error}")))?
    }
}

fn validate(new: &NewSandbox) -> Result<(), Error> {
    let allowed = |byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-');
    if new.name.len() > MAX_NAME_LEN || !new.name.bytes().all(allowed) {
        let message = "name must be 1 to 40 lowercase letters, digits or hyphens";
        return Err(invalid("invalid_name", message));
    }
    if !(1..=MAX_CPUS).contains(&new.cpus) {
        return Err(invalid(
            "invalid_cpus",
            format!("cpus must be from 1 to {MAX_CPUS}"),
        ));
    }
    if !(MIN_MEMORY_MB..=MAX_MEMORY_MB).contains(&new.memory_mb) {
        let message = format!("memory_mb must be from {MIN_MEMORY_MB} to {MAX_MEMORY_MB}");
        return Err(invalid("invalid_memory", message));
    }
    validate_timeout(new.timeout_minutes)
}

fn validate_timeout(minutes: u32) -> Result<(), Error> {
    if (1..=MAX_TIMEOUT_MINUTES).contains(&minutes) {
        Ok(())
    } else {
        let message = format!("timeout_minutes must be from 1 to {MAX_TIMEOUT_MINUTES}");
        Err(invalid("invalid_timeout", message))
    }
}

fn absolute(path: &str) -> Result<String, Error> {
    if path.starts_with('/') && !path.contains('\0') {
        Ok(path.to_owned())
    } else {
        Err(invalid("invalid_path", "path must start with /"))
    }
}

fn invalid(code: &'static str, message: impl Into<String>) -> Error {
    Error::Invalid {
        code,
        message: message.into(),
    }
}

fn still_starting(id: &str) -> Error {
    Error::Conflict {
        code: "still_starting",
        message: format!("sandbox {id} is still starting, try again"),
    }
}

fn unexpected() -> Error {
    Error::Backend("the sandbox sent an unexpected answer".into())
}

fn expiry(now: OffsetDateTime, minutes: u32) -> Result<String, Error> {
    timestamp(now + Duration::from_secs(u64::from(minutes) * 60))
}

/// Whole seconds always have the same length, so these can be compared as text.
fn timestamp(at: OffsetDateTime) -> Result<String, Error> {
    at.replace_nanosecond(0)
        .map_err(|error| error.to_string())
        .and_then(|at| at.format(&Rfc3339).map_err(|error| error.to_string()))
        .map_err(|error| Error::Internal(format!("clock: {error}")))
}

pub(crate) fn random_hex() -> Result<String, Error> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes)
        .map_err(|error| Error::Internal(format!("random bytes: {error}")))?;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}
