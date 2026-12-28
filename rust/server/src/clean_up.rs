//! Makes the records and what really exists agree again, for example after a crash.

use time::OffsetDateTime;

use crate::orchestrator::{Orchestrator, VmError};
use crate::sandboxes::{Error, Inner, Sandboxes, timestamp};
use crate::store::{CRASHED_WHILE_PAUSING, STOPPED_WHILE_PAUSING, Sandbox, State};

/// How long a sandbox goes on if it could not be paused when its time was up.
const PAUSE_AGAIN_MINUTES: u32 = 5;

impl<O: Orchestrator> Sandboxes<O> {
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
            let found = store.get(id.clone()).await?;
            // Never a paused one: it may have been paused since the VMs were listed, and stopping it would
            // delete what was saved.
            let is_left_over = found.is_none_or(|found| match found.state {
                State::Starting => true,
                State::Failed => {
                    ![STOPPED_WHILE_PAUSING, CRASHED_WHILE_PAUSING].contains(&found.reason.as_str())
                }
                _ => false,
            });
            if is_left_over {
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

    /// Pauses the sandboxes whose time is up and that should be kept. Saving takes a while, so this isn't part
    /// of the clean-up that has to end before the server starts.
    ///
    /// # Errors
    /// Fails if the database can't be used.
    pub async fn pause_expired(&self) -> Result<(), Error> {
        let store = &self.0.store;
        for Sandbox { id, .. } in store.list().await? {
            // Read it again, because its time may have been extended while others were saved.
            let Some(found) = store.get(id.clone()).await? else {
                continue;
            };
            let now = timestamp(OffsetDateTime::now_utc())?;
            let is_over = !found.expires_at.is_empty() && found.expires_at <= now;
            if found.state != State::Running || !found.pause_on_timeout || !is_over {
                continue;
            }
            match self.pause_if_over(&id, Some(now)).await {
                // Something else is using it, or its time was just extended. The next run tries it again.
                Ok(_) | Err(Error::Conflict { .. }) => {}
                Err(error) => {
                    eprintln!(
                        "bloodbox: could not pause sandbox {id} when its time was up: {error}"
                    );
                    // It keeps running, because deleting it would lose what's inside.
                    match self.extend(&id, PAUSE_AGAIN_MINUTES).await {
                        Ok(_) | Err(Error::Conflict { .. } | Error::NotFound(_)) => {}
                        Err(error) => return Err(error),
                    }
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
            State::Pausing => CRASHED_WHILE_PAUSING,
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
}
