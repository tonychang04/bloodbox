//! What can be done with sandboxes. The API and the website both use this.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bloodbox_agent::protocol::{
    Command, ErrorKind, FileEntry, PROXY_PORT, Request, Response, read_message, write_message,
};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::time::error::Elapsed;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;

use crate::config::memory_mb;
use crate::orchestrator::{Orchestrator, Stream, VmError, VmSpec};
use crate::outbound::{Rules, Secret};
use crate::store::{BeginStop, Insert, Sandbox, Snapshot, State, Store, StoreError, Usage};

pub const DEFAULT_TIMEOUT_MINUTES: u32 = 30;
pub const MAX_TIMEOUT_MINUTES: u32 = 24 * 60;
const DEFAULT_COMMAND_SECONDS: u32 = 60;
const MAX_COMMAND_SECONDS: u32 = 10 * 60;
const MAX_NAME_LEN: usize = 40;
const DEFAULT_IMAGE: &str = "default";
const DEFAULT_CPUS: u32 = 1;
const DEFAULT_MEMORY_MB: u32 = 512;
const MAX_CPUS: u32 = 8;
const MIN_MEMORY_MB: u32 = 128;
const MAX_MEMORY_MB: u32 = 16 * 1024;
/// How long the agent may take on top of the command's own time limit.
pub(crate) const AGENT_GRACE: Duration = Duration::from_secs(10);

/// What the server may promise to all sandboxes together, after overselling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Limits {
    pub max_sandboxes: u32,
    pub cpus: u32,
    pub memory_mb: u32,
    /// New sandboxes are refused when the server really has less free memory than this.
    pub min_free_memory_mb: u32,
    /// Paused sandboxes and snapshots together. They only take disk space.
    pub max_saved: u32,
}

/// Everything is optional. A snapshot already decides the image, size and internet access.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct NewSandbox {
    pub name: String,
    pub image: Option<String>,
    pub cpus: Option<u32>,
    pub memory_mb: Option<u32>,
    pub timeout_minutes: Option<u32>,
    pub internet: Option<bool>,
    pub snapshot: Option<String>,
    /// Turns internet access off, except for these hosts.
    pub allow_hosts: Option<Vec<String>>,
    /// Added to requests, so programs can use an API without seeing its key.
    pub secrets: Vec<Secret>,
    /// Pauses the sandbox instead of deleting it when its time is up.
    pub pause_on_timeout: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct NewSnapshot {
    pub name: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Fork {
    /// 1 if it's left out.
    pub count: Option<u32>,
    /// The original's name if it's left out.
    pub name: Option<String>,
    pub timeout_minutes: Option<u32>,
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
    /// Whether sandboxes can be paused, saved and forked.
    pub can_save: bool,
    /// Whether `allow_hosts` and `secrets` work.
    pub can_filter: bool,
}

#[derive(Debug)]
pub enum Error {
    Invalid {
        code: &'static str,
        message: String,
    },
    NotFound(String),
    LimitReached(u32),
    SaveLimitReached(u32),
    /// The backend doesn't have this feature.
    NotSupported(&'static str),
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
            Self::SaveLimitReached(limit) => write!(
                f,
                "this server keeps {limit} paused sandboxes and snapshots, so delete one first"
            ),
            Self::NotSupported(what) => write!(f, "this server's backend can't {what}"),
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

pub struct Sandboxes<O>(pub(crate) Arc<Inner<O>>);

pub(crate) struct Inner<O> {
    pub(crate) store: Store,
    pub(crate) orchestrator: O,
    pub(crate) limits: Limits,
    work: TaskTracker,
    /// Sandboxes that are being started or stopped right now.
    busy: Mutex<HashSet<String>>,
    /// Saving a sandbox cuts its connections. The number is odd while it's being saved, and changes with
    /// each save.
    saves: Mutex<HashMap<String, u64>>,
}

impl<O> Clone for Sandboxes<O> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

/// Marks a sandbox as busy until it is dropped.
pub(crate) struct Busy<O> {
    sandboxes: Sandboxes<O>,
    id: String,
}

impl<O> Drop for Busy<O> {
    fn drop(&mut self) {
        self.sandboxes.busy().remove(&self.id);
    }
}

impl<O> Sandboxes<O> {
    fn busy(&self) -> MutexGuard<'_, HashSet<String>> {
        self.0.busy.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns `None` if the sandbox is already busy.
    pub(crate) fn mark_busy(&self, id: &str) -> Option<Busy<O>> {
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
            saves: Mutex::default(),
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
            can_save: self.can_save(),
            can_filter: self.0.orchestrator.can_filter(),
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
        validate_name(&new.name)?;
        let minutes = new.timeout_minutes.unwrap_or(DEFAULT_TIMEOUT_MINUTES);
        validate_timeout(minutes)?;
        let now = OffsetDateTime::now_utc();
        let mut sandbox = Sandbox {
            id: random_hex()?,
            name: new.name,
            state: State::Starting,
            reason: String::new(),
            created_at: timestamp(now)?,
            expires_at: expiry(now, minutes)?,
            image: new.image.clone().unwrap_or_else(|| DEFAULT_IMAGE.into()),
            cpus: new.cpus.unwrap_or(DEFAULT_CPUS),
            memory_mb: new.memory_mb.unwrap_or(DEFAULT_MEMORY_MB),
            // Limited access never goes through a network device.
            internet: new.internet.unwrap_or(new.allow_hosts.is_none()),
            allow_hosts: new.allow_hosts.clone().unwrap_or_default(),
            secrets: new.secrets,
            pause_on_timeout: new.pause_on_timeout.unwrap_or_default(),
        };
        if sandbox.pause_on_timeout {
            self.need_saving("pause sandboxes")?;
        }
        if let Some(snapshot) = &new.snapshot {
            self.need_saving("start from snapshots")?;
            if new.image.is_some()
                || new.cpus.is_some()
                || new.memory_mb.is_some()
                || new.internet.is_some()
            {
                let message = "a snapshot already decides image, cpus, memory_mb and internet";
                return Err(invalid("invalid_snapshot", message));
            }
            let found = self.get_snapshot(snapshot).await?;
            sandbox.image = found.image;
            sandbox.cpus = found.cpus;
            sandbox.memory_mb = found.memory_mb;
            sandbox.internet = found.internet;
            if new.allow_hosts.is_none() {
                sandbox.allow_hosts = found.allow_hosts;
            }
        } else {
            validate_size(&sandbox)?;
            if !self.0.orchestrator.images().await?.contains(&sandbox.image) {
                let message = format!("there is no image called {:?}", sandbox.image);
                return Err(invalid("invalid_image", message));
            }
        }
        let rules = rules(&sandbox);
        rules.validate()?;
        if rules != Rules::default() && !self.0.orchestrator.can_filter() {
            return Err(Error::NotSupported("limit hosts or add secrets"));
        }
        if sandbox.internet && !sandbox.allow_hosts.is_empty() {
            let message = "allow_hosts only works when internet is off";
            return Err(invalid("invalid_host", message));
        }
        self.check_free_memory()?;
        let this = self.clone();
        self.finish_even_if_disconnected(async move {
            // Before the record exists, so cleanup never sees it as abandoned.
            let _busy = this.mark_busy(&sandbox.id);
            this.insert(vec![sandbox.clone()]).await?;
            this.start(&sandbox, new.snapshot).await
        })
        .await
    }

    pub(crate) fn check_free_memory(&self) -> Result<(), Error> {
        let too_little = |free| free < self.0.limits.min_free_memory_mb;
        if memory_mb("MemAvailable").is_some_and(too_little) {
            return Err(Error::NoCapacity("free memory"));
        }
        Ok(())
    }

    pub(crate) async fn insert(&self, all: Vec<Sandbox>) -> Result<(), Error> {
        let limits = self.0.limits;
        no_room(self.0.store.insert(all, limits).await?, limits)
    }

    /// Starts the VM of a sandbox that is recorded and marked as busy.
    async fn start(&self, sandbox: &Sandbox, snapshot: Option<String>) -> Result<Sandbox, Error> {
        let Inner {
            store,
            orchestrator,
            ..
        } = &*self.0;
        let id = sandbox.id.clone();
        let started = orchestrator.start(&vm_spec(sandbox, snapshot)).await;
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
        let Some(_busy) = self.mark_busy(&id) else {
            return match store.get(id.clone()).await? {
                None => Ok(()),
                Some(found) => Err(busy(&found)),
            };
        };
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
        self.saves().remove(&id);
        store.remove(id).await?;
        Ok(())
    }

    /// Lists snapshots, oldest first.
    ///
    /// # Errors
    /// Fails if the database does.
    pub async fn snapshots(&self) -> Result<Vec<Snapshot>, Error> {
        Ok(self.0.store.snapshots().await?)
    }

    /// # Errors
    /// Fails if the snapshot doesn't exist.
    pub async fn get_snapshot(&self, id: &str) -> Result<Snapshot, Error> {
        let found = self.0.store.snapshot(id.to_owned()).await?;
        found.ok_or_else(|| Error::NotFound("snapshot not found".into()))
    }

    /// Deletes a snapshot. Succeeds if it's already gone. Sandboxes made from it aren't affected.
    ///
    /// # Errors
    /// Fails if the files can't be deleted.
    pub async fn delete_snapshot(&self, id: &str) -> Result<(), Error> {
        if self.0.store.snapshot(id.to_owned()).await?.is_none() {
            return Ok(());
        }
        let this = self.clone();
        let id = id.to_owned();
        self.finish_even_if_disconnected(async move {
            // The record goes last, so a failed delete can be tried again.
            this.0.orchestrator.delete_saved(&id).await?;
            Ok(this.0.store.remove_snapshot(id).await?)
        })
        .await
    }

    pub(crate) async fn forget_saved(&self, id: &str) {
        if let Err(VmError(reason)) = self.0.orchestrator.delete_saved(id).await {
            eprintln!("bloodbox: could not delete saved files {id}: {reason}");
        }
    }

    /// Whether sandboxes can be paused, saved and forked.
    #[must_use]
    pub fn can_save(&self) -> bool {
        self.0.orchestrator.can_save()
    }

    pub(crate) fn need_saving(&self, what: &'static str) -> Result<(), Error> {
        if self.can_save() {
            Ok(())
        } else {
            Err(Error::NotSupported(what))
        }
    }

    /// Marks an existing sandbox as busy, or explains why that isn't possible.
    pub(crate) async fn take(&self, id: &str) -> Result<Busy<O>, Error> {
        match self.mark_busy(id) {
            Some(busy) => Ok(busy),
            None => Err(busy(&self.get(id).await?)),
        }
    }

    pub(crate) async fn running(&self, id: &str) -> Result<Sandbox, Error> {
        let found = self.get(id).await?;
        if found.state == State::Running {
            Ok(found)
        } else {
            // Reading it again could find that it runs by now, which would explain nothing.
            Err(wrong_state(&found))
        }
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
            None => Err(self.why_not(id).await),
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
        let command = Command {
            command: new.command,
            env: with_proxy(&self.running(id).await?, new.env),
            cwd: new.cwd,
            timeout_seconds,
        };
        validate_command(&command)?;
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

    pub(crate) fn store(&self) -> &Store {
        &self.0.store
    }

    /// Connects to the agent of a running sandbox.
    pub(crate) async fn connect(&self, id: &str) -> Result<Box<dyn Stream>, Error> {
        self.running(id).await?;
        Ok(self.0.orchestrator.connect(id).await?)
    }

    pub(crate) async fn ask(
        &self,
        id: &str,
        request: Request,
        body: &[u8],
        limit: Duration,
    ) -> Result<(Response, Vec<u8>), Error> {
        Ok(self.ask_over(id, &request, body, limit).await?.0)
    }

    /// Also returns the connection, which can carry something else afterwards.
    pub(crate) async fn ask_over(
        &self,
        id: &str,
        request: &Request,
        body: &[u8],
        limit: Duration,
    ) -> Result<((Response, Vec<u8>), Box<dyn Stream>), Error> {
        let saves = self.saves_of(id);
        let mut stream = match self.connect(id).await {
            Err(Error::Backend(reason)) => return Err(self.why_lost(id, saves, reason).await),
            other => other?,
        };
        let asking = async {
            write_message(&mut stream, request, body).await?;
            read_message(&mut stream).await
        };
        let result = timeout(limit + AGENT_GRACE, asking).await;
        let is_lost = !matches!(result, Ok(Ok(_)));
        match answer(result) {
            Err(Error::Backend(reason)) if is_lost => Err(self.why_lost(id, saves, reason).await),
            other => Ok((other?, stream)),
        }
    }

    fn saves_of(&self, id: &str) -> u64 {
        self.saves().get(id).copied().unwrap_or_default()
    }

    fn saves(&self) -> MutexGuard<'_, HashMap<String, u64>> {
        self.0.saves.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn begin_save(&self, id: &str) {
        *self.saves().entry(id.to_owned()).or_default() += 1;
    }

    /// A save that failed can have cut the connections too.
    pub(crate) fn end_save(&self, id: &str) {
        self.begin_save(id);
    }

    /// Why a request got no answer. `saves` is from before it was sent.
    async fn why_lost(&self, id: &str, saves: u64, reason: String) -> Error {
        if let Err(error) = self.running(id).await {
            return error;
        }
        let now = self.saves_of(id);
        if now == saves && now.is_multiple_of(2) {
            return Error::Backend(reason);
        }
        Error::Conflict {
            code: "interrupted",
            message: format!(
                "sandbox {id} was being saved, so the answer was lost. What you asked for may still have happened"
            ),
        }
    }

    /// Why something couldn't be done with this sandbox just now.
    pub(crate) async fn why_not(&self, id: &str) -> Error {
        self.get(id)
            .await
            .map_or_else(|error| error, |found| wrong_state(&found))
    }

    /// Axum drops a handler when its client disconnects. Running the work in its own task means a
    /// sandbox can't be left half started or half stopped. The tracker lets shutdown wait for it.
    pub(crate) async fn finish_even_if_disconnected<T: Send + 'static>(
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

pub(crate) fn vm_spec(sandbox: &Sandbox, snapshot: Option<String>) -> VmSpec {
    VmSpec {
        id: sandbox.id.clone(),
        image: sandbox.image.clone(),
        cpus: sandbox.cpus,
        memory_mb: sandbox.memory_mb,
        internet: sandbox.internet,
        snapshot,
        last_use: false,
        rules: rules(sandbox),
    }
}

fn rules(sandbox: &Sandbox) -> Rules {
    Rules {
        allow_hosts: sandbox.allow_hosts.clone(),
        secrets: sandbox.secrets.clone(),
    }
}

/// Tells programs about the proxy, if it's their only way out. The request's own values win.
pub(crate) fn with_proxy(
    sandbox: &Sandbox,
    mut env: BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    if sandbox.internet || sandbox.allow_hosts.is_empty() {
        return env;
    }
    let proxy = format!("http://127.0.0.1:{PROXY_PORT}");
    for (name, value) in [
        ("HTTP_PROXY", proxy.as_str()),
        ("HTTPS_PROXY", &proxy),
        ("http_proxy", &proxy),
        ("https_proxy", &proxy),
        ("NO_PROXY", "localhost,127.0.0.1,::1"),
        ("no_proxy", "localhost,127.0.0.1,::1"),
        // Node.js ignores the others without this.
        ("NODE_USE_ENV_PROXY", "1"),
    ] {
        env.entry(name.to_owned())
            .or_insert_with(|| value.to_owned());
    }
    env
}

pub(crate) fn no_room(answer: Insert, limits: Limits) -> Result<(), Error> {
    match answer {
        Insert::Added => Ok(()),
        Insert::TooMany => Err(Error::LimitReached(limits.max_sandboxes)),
        Insert::NoCpus => Err(Error::NoCapacity("CPU")),
        Insert::NoMemory => Err(Error::NoCapacity("memory")),
    }
}

pub(crate) fn validate_command(command: &Command) -> Result<(), Error> {
    let has_nul = |text: &String| text.contains('\0');
    let bad_env = |(name, value): (&String, &String)| {
        name.is_empty() || name.contains('=') || has_nul(name) || has_nul(value)
    };
    if command.command.trim().is_empty()
        || has_nul(&command.command)
        || command.cwd.as_ref().is_some_and(has_nul)
        || command.env.iter().any(bad_env)
    {
        let message = "command, cwd or env is empty or has characters that aren't allowed";
        return Err(invalid("invalid_command", message));
    }
    Ok(())
}

/// Turns what came back from the agent into an answer or an error.
fn answer(
    result: Result<io::Result<(Response, Vec<u8>)>, Elapsed>,
) -> Result<(Response, Vec<u8>), Error> {
    let (response, body) = result
        .map_err(|_| Error::Backend("the sandbox did not answer in time".into()))?
        .map_err(|error| Error::Backend(format!("the sandbox did not answer: {error}")))?;
    match response {
        Response::Error { kind, message } => Err(match kind {
            ErrorKind::NotFound => Error::NotFound(message),
            ErrorKind::Invalid => invalid("invalid_request", message),
            ErrorKind::Other => Error::Backend(message),
        }),
        response => Ok((response, body)),
    }
}

pub(crate) fn validate_name(name: &str) -> Result<(), Error> {
    let allowed = |byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-');
    if name.len() > MAX_NAME_LEN || !name.bytes().all(allowed) {
        let message = "name must be 1 to 40 lowercase letters, digits or hyphens";
        return Err(invalid("invalid_name", message));
    }
    Ok(())
}

fn validate_size(new: &Sandbox) -> Result<(), Error> {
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
    Ok(())
}

pub(crate) fn validate_timeout(minutes: u32) -> Result<(), Error> {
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

pub(crate) fn invalid(code: &'static str, message: impl Into<String>) -> Error {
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

/// Why something that needs a running sandbox can't be done with this one.
pub(crate) fn wrong_state(found: &Sandbox) -> Error {
    let Sandbox { id, state, .. } = found;
    let (code, message) = match state {
        // It was read after the problem, for example because it was resumed in between.
        State::Running => ("busy", format!("sandbox {id} changed just now, try again")),
        State::Paused => ("paused", format!("sandbox {id} is paused")),
        _ => ("not_running", format!("sandbox {id} is {}", state.as_str())),
    };
    Error::Conflict { code, message }
}

/// Something else is happening to this sandbox right now.
fn busy(found: &Sandbox) -> Error {
    let id = &found.id;
    let (code, what) = match found.state {
        State::Starting => return still_starting(id),
        State::Stopping => ("still_stopping", "already being stopped"),
        State::Pausing => ("still_pausing", "being paused, try again"),
        _ => ("busy", "being copied or changed, try again"),
    };
    Error::Conflict {
        code,
        message: format!("sandbox {id} is {what}"),
    }
}

pub(crate) fn unexpected() -> Error {
    Error::Backend("the sandbox sent an unexpected answer".into())
}

pub(crate) fn expiry(now: OffsetDateTime, minutes: u32) -> Result<String, Error> {
    timestamp(now + Duration::from_secs(u64::from(minutes) * 60))
}

/// Whole seconds always have the same length, so these can be compared as text.
pub(crate) fn timestamp(at: OffsetDateTime) -> Result<String, Error> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_running_sandbox_is_never_refused_because_it_runs() {
        for (state, wanted, text) in [
            (State::Running, "busy", "changed just now, try again"),
            (State::Paused, "paused", "is paused"),
            (State::Pausing, "not_running", "is pausing"),
            (State::Starting, "not_running", "is starting"),
            (State::Failed, "not_running", "is failed"),
        ] {
            let found = Sandbox {
                id: "abc".into(),
                name: String::new(),
                state,
                reason: String::new(),
                created_at: String::new(),
                expires_at: String::new(),
                image: DEFAULT_IMAGE.into(),
                cpus: 1,
                memory_mb: 512,
                internet: true,
                allow_hosts: Vec::new(),
                secrets: Vec::new(),
                pause_on_timeout: false,
            };
            let error = wrong_state(&found);
            assert_eq!(error.to_string(), format!("sandbox abc {text}"));
            assert!(matches!(error, Error::Conflict { code, .. } if code == wanted));
        }
    }
}
