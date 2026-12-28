//! Pausing, resuming, saving and forking sandboxes.

use time::OffsetDateTime;

use crate::orchestrator::{Orchestrator, VmError, VmSpec};
use crate::sandboxes::{
    DEFAULT_TIMEOUT_MINUTES, Error, Fork, Inner, NewSnapshot, Sandboxes, expiry, invalid, no_room,
    random_hex, timestamp, validate_name, validate_timeout, vm_spec, wrong_state,
};
use crate::store::{Move, STOPPED_WHILE_PAUSING, Sandbox, Snapshot, State};

impl<O: Orchestrator> Sandboxes<O> {
    /// Saves a running sandbox with its memory and frees its CPUs and memory. It doesn't expire until
    /// it's resumed.
    ///
    /// # Errors
    /// Fails if the sandbox isn't running, too much is saved already, or it can't be saved.
    pub async fn pause(&self, id: &str) -> Result<Sandbox, Error> {
        self.pause_if_over(id, None).await
    }

    /// With `over_at`, only if its time was up then.
    pub(crate) async fn pause_if_over(
        &self,
        id: &str,
        over_at: Option<String>,
    ) -> Result<Sandbox, Error> {
        self.need_saving("pause sandboxes")?;
        let this = self.clone();
        let id = id.to_owned();
        self.finish_even_if_disconnected(async move { this.do_pause(id, over_at).await })
            .await
    }

    async fn do_pause(&self, id: String, over_at: Option<String>) -> Result<Sandbox, Error> {
        let Inner {
            store,
            orchestrator,
            limits,
            ..
        } = &*self.0;
        let _busy = self.take(&id).await?;
        match store
            .begin_pause(id.clone(), limits.max_saved, over_at)
            .await?
        {
            Move::Moved => {}
            Move::WrongState => return Err(self.why_not(&id).await),
            Move::Full(_) => return Err(Error::SaveLimitReached(limits.max_saved)),
        }
        self.begin_save(&id);
        let paused = orchestrator.pause(&id).await;
        self.end_save(&id);
        if let Err(VmError(reason)) = paused {
            // It may still be running, for example because the disk is full.
            if orchestrator.list().await?.contains(&id) {
                store.cancel_pause(id).await?;
            } else {
                store
                    .fail(id, State::Pausing, STOPPED_WHILE_PAUSING)
                    .await?;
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
        self.begin_save(id);
        let result = self.0.orchestrator.snapshot(id, saved).await;
        self.end_save(id);
        result.map_err(|VmError(reason)| Error::Backend(format!("could not save: {reason}")))
    }
}
