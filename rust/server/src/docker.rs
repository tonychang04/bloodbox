//! Runs each sandbox as a Docker container.
//!
//! This works on machines without KVM, but containers share the server's kernel, so the isolation
//! is weaker than a microVM's. Use it for development, not for code you don't trust.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;
use tokio::time::timeout;

use crate::orchestrator::{Orchestrator, Stream, VmError, VmSpec};

/// Images are Docker images with this name, and sandbox images are their tags.
const IMAGE: &str = "bloodbox";
const NETWORK: &str = "bloodbox";
const PREFIX: &str = "bloodbox-";
const AGENT: &str = "/usr/local/bin/bloodbox-agent";
const TIMEOUT: Duration = Duration::from_mins(1);

pub struct Docker {
    agent_path: PathBuf,
    /// Marks this server's containers, so servers that share a Docker daemon leave each other alone.
    label: String,
}

impl Docker {
    /// The real path of the database tells servers apart.
    ///
    /// # Errors
    /// Fails if Docker isn't running or the agent is missing.
    pub async fn new(agent_path: PathBuf, db_path: &Path) -> Result<Self, VmError> {
        let agent_path = agent_path
            .canonicalize()
            .map_err(|error| VmError(format!("agent {}: {error}", agent_path.display())))?;
        if docker(&["network", "inspect", NETWORK]).await.is_err() {
            // Without inter-container communication, sandboxes can't reach each other.
            let option = "com.docker.network.bridge.enable_icc=false";
            docker(&["network", "create", "--opt", option, NETWORK]).await?;
        }
        Ok(Self {
            agent_path,
            label: format!("bloodbox={}", db_path.display()),
        })
    }
}

impl Orchestrator for Docker {
    async fn start(&self, spec: &VmSpec) -> Result<(), VmError> {
        let name = format!("{PREFIX}{}", spec.id);
        let cpus = spec.cpus.to_string();
        let memory = format!("{}m", spec.memory_mb);
        let agent = format!(
            "type=bind,source={},target={AGENT},readonly",
            self.agent_path.display()
        );
        let image = format!("{IMAGE}:{}", spec.image);
        let network = if spec.internet { NETWORK } else { "none" };
        let started = docker(&[
            "run",
            "--detach",
            "--init",
            "--pull",
            "never",
            "--name",
            &name,
            "--label",
            &self.label,
            "--hostname",
            "sandbox",
            "--cpus",
            &cpus,
            "--memory",
            &memory,
            "--memory-swap",
            &memory,
            "--pids-limit",
            "512",
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--network",
            network,
            "--mount",
            &agent,
            "--entrypoint",
            AGENT,
            &image,
            "--unix",
        ])
        .await;
        let ready = match started {
            // The container could have stopped already, or not be able to run the agent.
            Ok(_) => docker(&["exec", &name, AGENT, "--check"]).await,
            Err(error) => Err(error),
        };
        if let Err(error) = ready {
            // Docker keeps a container that it created but could not start.
            self.stop(&spec.id).await?;
            return Err(error);
        }
        Ok(())
    }

    async fn stop(&self, id: &str) -> Result<(), VmError> {
        // With --force, removing a container that doesn't exist succeeds.
        docker(&["rm", "--force", "--volumes", &format!("{PREFIX}{id}")]).await?;
        Ok(())
    }

    async fn list(&self) -> Result<Vec<String>, VmError> {
        let filter = format!("label={}", self.label);
        let names = docker(&["ps", "--filter", &filter, "--format", "{{.Names}}"]).await?;
        Ok(names
            .lines()
            .filter_map(|name| name.strip_prefix(PREFIX))
            .map(str::to_owned)
            .collect())
    }

    async fn images(&self) -> Result<Vec<String>, VmError> {
        let tags = docker(&["images", IMAGE, "--format", "{{.Tag}}"]).await?;
        Ok(tags.lines().map(str::to_owned).collect())
    }

    async fn connect(&self, id: &str) -> Result<Box<dyn Stream>, VmError> {
        let mut child = Command::new("docker")
            .args([
                "exec",
                "--interactive",
                &format!("{PREFIX}{id}"),
                AGENT,
                "--stdio",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| VmError(format!("docker: {error}")))?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(VmError("docker: no pipes".into()));
        };
        // Collects the exit status, so the process doesn't stay behind as a zombie.
        tokio::spawn(async move { child.wait().await });
        Ok(Box::new(tokio::io::join(stdout, stdin)))
    }
}

async fn docker(args: &[&str]) -> Result<String, VmError> {
    let output = Command::new("docker")
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = timeout(TIMEOUT, output)
        .await
        .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
        .map_err(|error| VmError(format!("docker {}: {error}", args[0])))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        let error = String::from_utf8_lossy(&output.stderr);
        Err(VmError(format!("docker {}: {}", args[0], error.trim())))
    }
}
