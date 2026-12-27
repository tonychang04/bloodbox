//! Starts and stops the microVM behind each sandbox.

use std::future::Future;

/// Why a microVM could not be started or stopped. API clients can see this text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmError(pub String);

pub trait Orchestrator: Send + Sync + 'static {
    fn start(&self, id: &str) -> impl Future<Output = Result<(), VmError>> + Send;

    /// Succeeds if the VM is already gone, so a failed delete can be retried. Two deletes may call
    /// this at the same time for the same sandbox.
    fn stop(&self, id: &str) -> impl Future<Output = Result<(), VmError>> + Send;
}

/// Accepts every request without starting a VM.
pub struct FakeOrchestrator;

impl Orchestrator for FakeOrchestrator {
    async fn start(&self, _id: &str) -> Result<(), VmError> {
        Ok(())
    }

    async fn stop(&self, _id: &str) -> Result<(), VmError> {
        Ok(())
    }
}
