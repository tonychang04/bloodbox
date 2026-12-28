//! What a VM backend has to do. `fake.rs` has one for tests.
//!
//! To add a backend, implement [`Orchestrator`] and add it to `main.rs`. Commands and files work
//! through the agent, so a backend only has to start sandboxes and connect to them.

use std::fmt;
use std::future::Future;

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
