//! What can be done with sandboxes. The API and the website both use this.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::future::Future;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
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
use crate::store::{BeginStop, Insert, Move, Sandbox, Snapshot, State, Store, StoreError, Usage};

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
        };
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

    fn check_free_memory(&self) -> Result<(), Error> {
        let too_little = |free| free < self.0.limits.min_free_memory_mb;
        if memory_mb("MemAvailable").is_some_and(too_little) {
            return Err(Error::NoCapacity("free memory"));
        }
        Ok(())
    }

    async fn insert(&self, all: Vec<Sandbox>) -> Result<(), Error> {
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
        store.remove(id).await?;
        Ok(())
    }

    /// Saves a running sandbox with its memory and frees its CPUs and memory. It doesn't expire until
    /// it's resumed.
    ///
    /// # Errors
    /// Fails if the sandbox isn't running, too much is saved already, or it can't be saved.
    pub async fn pause(&self, id: &str) -> Result<Sandbox, Error> {
        self.need_saving("pause sandboxes")?;
        let this = self.clone();
        let id = id.to_owned();
        self.finish_even_if_disconnected(async move { this.do_pause(id).await })
            .await
    }

    async fn do_pause(&self, id: String) -> Result<Sandbox, Error> {
        let Inner {
            store,
            orchestrator,
            limits,
            ..
        } = &*self.0;
        let _busy = self.take(&id).await?;
        match store.begin_pause(id.clone(), limits.max_saved).await? {
            Move::Moved => {}
            Move::WrongState => return Err(self.why_not(&id).await),
            Move::Full(_) => return Err(Error::SaveLimitReached(limits.max_saved)),
        }
        let paused = orchestrator.pause(&id).await;
        if let Err(VmError(reason)) = paused {
            // It may still be running, for example because the disk is full.
            if orchestrator.list().await?.contains(&id) {
                store.cancel_pause(id).await?;
            } else {
                let failure = "the sandbox stopped while it was being paused";
                store.fail(id, State::Pausing, failure).await?;
            }
            return Err(Error::Backend(format!("could not pause: {reason}")));
        }
        store
            .finish_pause(id.clone(), State::Pausing, String::new())
            .await?
            .ok_or_else(|| Error::Internal(format!("sandbox {id} changed while pausing")))
    }

    /// Continues a paused sandbox where it stopped.
    ///
    /// # Errors
    /// Fails if the sandbox isn't paused, there is no room for it or it can't be restored.
    pub async fn resume(&self, id: &str, timeout_minutes: Option<u32>) -> Result<Sandbox, Error> {
        self.need_saving("resume sandboxes")?;
        let minutes = timeout_minutes.unwrap_or(DEFAULT_TIMEOUT_MINUTES);
        validate_timeout(minutes)?;
        self.check_free_memory()?;
        let expires_at = expiry(OffsetDateTime::now_utc(), minutes)?;
        let this = self.clone();
        let id = id.to_owned();
        self.finish_even_if_disconnected(async move { this.do_resume(id, expires_at).await })
            .await
    }

    async fn do_resume(&self, id: String, expires_at: String) -> Result<Sandbox, Error> {
        let Inner {
            store,
            orchestrator,
            limits,
            ..
        } = &*self.0;
        let _busy = self.take(&id).await?;
        let moved = store.begin_resume(id.clone(), expires_at, *limits).await?;
        match moved {
            Move::Moved => {}
            Move::WrongState => {
                let found = self.get(&id).await?;
                return Err(if found.state == State::Running {
                    Error::Conflict {
                        code: "already_running",
                        message: format!("sandbox {id} is running"),
                    }
                } else {
                    wrong_state(&found)
                });
            }
            Move::Full(what) => no_room(what, *limits)?,
        }
        let sandbox = self.get(&id).await?;
        if let Err(VmError(reason)) = orchestrator.resume(&vm_spec(&sandbox, None)).await {
            // Usually it's still saved, and can be tried again.
            if orchestrator.saved().await?.contains(&id) {
                store
                    .finish_pause(id.clone(), State::Starting, reason.clone())
                    .await?;
            } else {
                store.finish_start(id.clone(), Err(reason.clone())).await?;
            }
            return Err(Error::StartFailed { id, reason });
        }
        store
            .finish_start(id.clone(), Ok(()))
            .await?
            .ok_or_else(|| Error::Internal(format!("sandbox {id} changed while resuming")))
    }

    /// Saves a copy of a running sandbox. New sandboxes can start from it.
    ///
    /// # Errors
    /// Fails if the sandbox isn't running, too much is saved already, or it can't be saved.
    pub async fn snapshot(&self, id: &str, new: NewSnapshot) -> Result<Snapshot, Error> {
        self.need_saving("save snapshots")?;
        validate_name(&new.name)?;
        let max_saved = self.0.limits.max_saved;
        // Saving takes a while, so don't start if there's no room. The insert checks again.
        if self.0.store.usage().await?.saved >= max_saved {
            return Err(Error::SaveLimitReached(max_saved));
        }
        let this = self.clone();
        let id = id.to_owned();
        self.finish_even_if_disconnected(async move {
            let _busy = this.take(&id).await?;
            let found = this.running(&id).await?;
            let snapshot = Snapshot {
                id: random_hex()?,
                name: new.name,
                created_at: timestamp(OffsetDateTime::now_utc())?,
                image: found.image,
                cpus: found.cpus,
                memory_mb: found.memory_mb,
                internet: found.internet,
                allow_hosts: found.allow_hosts,
            };
            // Before the files exist, so cleanup never sees them as abandoned.
            let _saving = this.mark_busy(&snapshot.id);
            this.save(&id, &snapshot.id).await?;
            let added = this
                .0
                .store
                .insert_snapshot(snapshot.clone(), max_saved)
                .await;
            if matches!(added, Ok(true)) {
                return Ok(snapshot);
            }
            this.forget_saved(&snapshot.id).await;
            added?;
            Err(Error::SaveLimitReached(max_saved))
        })
        .await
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

    /// Makes copies of a running sandbox, with its files, memory and running programs. Makes all of them
    /// or none.
    ///
    /// # Errors
    /// Fails if the sandbox isn't running, there is no room for all copies, or one can't start.
    pub async fn fork(&self, id: &str, fork: Fork) -> Result<Vec<Sandbox>, Error> {
        self.need_saving("fork sandboxes")?;
        let count = fork.count.unwrap_or(1);
        let max = self.0.limits.max_sandboxes;
        if !(1..=max).contains(&count) {
            return Err(invalid(
                "invalid_count",
                format!("count must be from 1 to {max}"),
            ));
        }
        validate_name(fork.name.as_deref().unwrap_or_default())?;
        let minutes = fork.timeout_minutes.unwrap_or(DEFAULT_TIMEOUT_MINUTES);
        validate_timeout(minutes)?;
        self.check_free_memory()?;
        let this = self.clone();
        let id = id.to_owned();
        self.finish_even_if_disconnected(async move {
            this.do_fork(&id, count, fork.name, minutes).await
        })
        .await
    }

    async fn do_fork(
        &self,
        id: &str,
        count: u32,
        name: Option<String>,
        minutes: u32,
    ) -> Result<Vec<Sandbox>, Error> {
        let _busy = self.take(id).await?;
        let original = self.running(id).await?;
        let now = OffsetDateTime::now_utc();
        let mut copies = Vec::new();
        for _ in 0..count {
            copies.push(Sandbox {
                id: random_hex()?,
                name: name.clone().unwrap_or_else(|| original.name.clone()),
                state: State::Starting,
                created_at: timestamp(now)?,
                expires_at: expiry(now, minutes)?,
                ..original.clone()
            });
        }
        let saved = random_hex()?;
        let _saving = self.mark_busy(&saved);
        let _starting: Vec<_> = copies.iter().map(|copy| self.mark_busy(&copy.id)).collect();
        self.insert(copies.clone()).await?;
        let made = match self.save(id, &saved).await {
            Ok(()) => self.start_copies(&copies, &saved).await,
            Err(error) => Err(error),
        };
        self.forget_saved(&saved).await;
        if made.is_err() {
            for copy in &copies {
                self.discard(&copy.id).await;
            }
        }
        made
    }

    /// Nobody can use a copy before all of them run, so nothing is lost if they have to be removed again.
    async fn start_copies(&self, copies: &[Sandbox], saved: &str) -> Result<Vec<Sandbox>, Error> {
        for (left, copy) in (0..copies.len()).rev().zip(copies) {
            let spec = VmSpec {
                last_use: left == 0,
                ..vm_spec(copy, Some(saved.to_owned()))
            };
            let started = self.0.orchestrator.start(&spec).await;
            started.map_err(|VmError(reason)| Error::StartFailed {
                id: copy.id.clone(),
                reason,
            })?;
        }
        let mut made = Vec::new();
        for Sandbox { id, .. } in copies {
            let started = self.0.store.finish_start(id.clone(), Ok(())).await?;
            let changed = || Error::Internal(format!("sandbox {id} changed while starting"));
            made.push(started.ok_or_else(changed)?);
        }
        Ok(made)
    }

    /// Removes a copy that nobody has been told about. If stopping it fails, clean-up tries again.
    async fn discard(&self, id: &str) {
        let Inner {
            store,
            orchestrator,
            ..
        } = &*self.0;
        let discarded: Result<(), Error> = async {
            // One that didn't get to start is still `starting`, and can't be deleted like that.
            store
                .fail(id.to_owned(), State::Starting, "the fork failed")
                .await?;
            store.begin_stop(id.to_owned()).await?;
            orchestrator.stop(id).await?;
            Ok(store.remove(id.to_owned()).await?)
        }
        .await;
        if let Err(error) = discarded {
            eprintln!("bloodbox: could not remove sandbox {id}: {error}");
        }
    }

    async fn save(&self, id: &str, saved: &str) -> Result<(), Error> {
        let result = self.0.orchestrator.snapshot(id, saved).await;
        result.map_err(|VmError(reason)| Error::Backend(format!("could not save: {reason}")))
    }

    async fn forget_saved(&self, id: &str) {
        if let Err(VmError(reason)) = self.0.orchestrator.delete_saved(id).await {
            eprintln!("bloodbox: could not delete saved files {id}: {reason}");
        }
    }

    /// Whether sandboxes can be paused, saved and forked.
    #[must_use]
    pub fn can_save(&self) -> bool {
        self.0.orchestrator.can_save()
    }

    fn need_saving(&self, what: &'static str) -> Result<(), Error> {
        if self.can_save() {
            Ok(())
        } else {
            Err(Error::NotSupported(what))
        }
    }

    /// Marks an existing sandbox as busy, or explains why that isn't possible.
    async fn take(&self, id: &str) -> Result<Busy<O>, Error> {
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
        let mut stream = self.connect(id).await?;
        let asking = async {
            write_message(&mut stream, &request, body).await?;
            read_message(&mut stream).await
        };
        answer(timeout(limit + AGENT_GRACE, asking).await)
    }

    /// Why something couldn't be done with this sandbox just now.
    async fn why_not(&self, id: &str) -> Error {
        self.get(id)
            .await
            .map_or_else(|error| error, |found| wrong_state(&found))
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
        let alive = orchestrator.list().await?;
        let saved = orchestrator.saved().await?;
        for Sandbox { id, .. } in store.list().await? {
            if let Some(_busy) = self.mark_busy(&id) {
                self.correct_record(id, &alive, &saved).await?;
            }
        }
        for id in &alive {
            let Some(_busy) = self.mark_busy(id) else {
                continue;
            };
            // Read it now that nothing else can start or stop it. An older answer could be from before
            // the sandbox finished starting.
            let state = store.get(id.clone()).await?.map(|found| found.state);
            // Never a paused one: it may have been paused since the VMs were listed, and stopping it would
            // delete what was saved.
            if matches!(state, None | Some(State::Starting | State::Failed)) {
                // One stuck VM must not hold up the rest. The next run tries it again.
                if let Err(VmError(reason)) = orchestrator.stop(id).await {
                    eprintln!("bloodbox: could not stop sandbox {id}: {reason}");
                }
            }
        }
        self.clean_up_saved(&saved).await?;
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

    /// Fixes a record that doesn't fit what really exists. Nothing else can change this sandbox now, but it
    /// may have changed since the lists were made, so anything suspicious is checked again.
    async fn correct_record(
        &self,
        id: String,
        alive: &[String],
        saved: &[String],
    ) -> Result<(), Error> {
        let Inner {
            store,
            orchestrator,
            ..
        } = &*self.0;
        let Some(Sandbox { state, .. }) = store.get(id.clone()).await? else {
            return Ok(());
        };
        let fits = match state {
            State::Running => alive.contains(&id) || orchestrator.list().await?.contains(&id),
            // Another backend may have saved it.
            State::Paused if !self.can_save() => true,
            State::Paused => saved.contains(&id) || orchestrator.saved().await?.contains(&id),
            State::Starting | State::Pausing => false,
            State::Failed => !saved.contains(&id),
            State::Stopping => true,
        };
        if fits {
            return Ok(());
        }
        let reason = match state {
            // Only a crash leaves these behind. If everything was saved, nothing is lost.
            State::Starting | State::Pausing | State::Failed if saved.contains(&id) => {
                store.finish_pause(id, state, String::new()).await?;
                return Ok(());
            }
            State::Starting => "the server stopped while this was starting",
            State::Pausing => "the server stopped while this was being paused",
            State::Paused => "what was saved is missing",
            _ => "the sandbox stopped unexpectedly",
        };
        Ok(store.fail(id, state, reason).await?)
    }

    /// Deletes saved files that no record needs, and records whose files are gone.
    async fn clean_up_saved(&self, saved: &[String]) -> Result<(), Error> {
        let store = &self.0.store;
        for id in saved {
            let Some(_busy) = self.mark_busy(id) else {
                continue;
            };
            // Read it now, because it may have been recorded after the files were listed.
            let state = store.get(id.clone()).await?.map(|found| found.state);
            let needed = match state {
                None => store.snapshot(id.clone()).await?.is_some(),
                Some(state) => state != State::Running,
            };
            if !needed {
                self.forget_saved(id).await;
            }
        }
        if self.can_save() {
            for snapshot in store.snapshots().await? {
                // It may be newer than the list.
                let gone = !saved.contains(&snapshot.id)
                    && !self.0.orchestrator.saved().await?.contains(&snapshot.id);
                if gone {
                    eprintln!("bloodbox: the files of snapshot {} are gone", snapshot.id);
                    store.remove_snapshot(snapshot.id).await?;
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

fn vm_spec(sandbox: &Sandbox, snapshot: Option<String>) -> VmSpec {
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

fn no_room(answer: Insert, limits: Limits) -> Result<(), Error> {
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
pub(crate) fn answer(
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

fn validate_name(name: &str) -> Result<(), Error> {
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
            };
            let error = wrong_state(&found);
            assert_eq!(error.to_string(), format!("sandbox abc {text}"));
            assert!(matches!(error, Error::Conflict { code, .. } if code == wanted));
        }
    }
}
