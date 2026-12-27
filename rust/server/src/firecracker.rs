//! Runs each sandbox as a Firecracker microVM.
//!
//! The server needs access to `/dev/kvm`, but not root. `deploy/network.sh` prepares one network
//! device per slot as root when the machine boots, and sandboxes take the free ones.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bloodbox_agent::protocol::VSOCK_PORT;
use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::time::{Instant, sleep, timeout};

use crate::orchestrator::{Orchestrator, Stream, VmError, VmSpec};

const BOOT_TIMEOUT: Duration = Duration::from_secs(20);
const COPY_TIMEOUT: Duration = Duration::from_mins(1);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// If the server runs out of memory, Linux should stop a sandbox and not the server.
const OOM_SCORE: &str = "500";
/// 50 MB/s each way, with a short burst.
const NETWORK_BYTES_PER_SECOND: u64 = 50 * 1024 * 1024;

pub struct Firecracker {
    kernel: PathBuf,
    images: PathBuf,
    vms: PathBuf,
    slots: u32,
    running: Mutex<HashMap<String, Vm>>,
}

struct Vm {
    slot: u32,
    /// `None` while the VM's disk is still being copied.
    process: Option<Child>,
}

impl Firecracker {
    /// Stops microVMs that an earlier server left behind.
    ///
    /// # Errors
    /// Fails if KVM, the kernel or the folders can't be used.
    pub fn new(data_dir: &Path, slots: u32) -> Result<Self, VmError> {
        let data_dir = data_dir
            .canonicalize()
            .map_err(|error| failed("data folder", &error))?;
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .map_err(|error| failed("/dev/kvm", &error))?;
        let found = Self {
            kernel: data_dir.join("vmlinux"),
            images: data_dir.join("images"),
            vms: data_dir.join("vms"),
            slots,
            running: Mutex::default(),
        };
        fs::metadata(&found.kernel).map_err(|error| failed("kernel", &error))?;
        fs::create_dir_all(&found.vms).map_err(|error| failed("vms folder", &error))?;
        found
            .remove_leftovers()
            .map_err(|error| failed("leftover VMs", &error))?;
        Ok(found)
    }

    fn running(&self) -> MutexGuard<'_, HashMap<String, Vm>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn remove_leftovers(&self) -> io::Result<()> {
        for entry in fs::read_dir(&self.vms)? {
            let folder = entry?.path();
            kill_leftover(&folder);
            fs::remove_dir_all(&folder)?;
        }
        Ok(())
    }

    /// Reserves a network slot, so two sandboxes never share one.
    fn take_slot(&self, id: &str) -> Result<u32, VmError> {
        let mut running = self.running();
        let slot = (0..self.slots)
            .find(|slot| running.values().all(|vm| vm.slot != *slot))
            .ok_or_else(|| VmError("no free network slot".into()))?;
        running.insert(
            id.to_owned(),
            Vm {
                slot,
                process: None,
            },
        );
        Ok(slot)
    }

    async fn boot(&self, spec: &VmSpec, slot: u32) -> Result<(), VmError> {
        let folder = self.vms.join(&spec.id);
        tokio::fs::create_dir(&folder)
            .await
            .map_err(|error| failed("VM folder", &error))?;
        copy_disk(
            &self.images.join(format!("{}.ext4", spec.image)),
            &folder.join("disk.ext4"),
        )
        .await?;
        let config = vm_config(&self.kernel, spec, slot).to_string();
        tokio::fs::write(folder.join("config.json"), config)
            .await
            .map_err(|error| failed("VM config", &error))?;
        // Paths in the config are relative to the VM's folder, which keeps socket paths short.
        let mut process = Command::new("firecracker")
            .args(["--no-api", "--config-file", "config.json", "--id", &spec.id])
            .current_dir(&folder)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| failed("firecracker", &error))?;
        let console = Console::default();
        if let (Some(stdout), Some(stderr)) = (process.stdout.take(), process.stderr.take()) {
            tokio::spawn(console.clone().follow(stdout));
            tokio::spawn(console.clone().follow(stderr));
        }
        let pid = process.id();
        if let Some(vm) = self.running().get_mut(&spec.id) {
            vm.process = Some(process);
        }
        // From here on, `stop` can end the VM and wait for it.
        if let Some(pid) = pid {
            // Without this file, a crashed server's VM could never be found again.
            fs::write(folder.join("pid"), pid.to_string())
                .map_err(|error| failed("VM process ID", &error))?;
            let _ = fs::write(format!("/proc/{pid}/oom_score_adj"), OOM_SCORE);
        }

        let deadline = Instant::now() + BOOT_TIMEOUT;
        while Instant::now() < deadline {
            if !self.is_alive(&spec.id) {
                return Err(VmError(format!(
                    "the VM stopped while booting: {}",
                    console.last_line()
                )));
            }
            if self.connect(&spec.id).await.is_ok() {
                return Ok(());
            }
            sleep(Duration::from_millis(20)).await;
        }
        Err(VmError("the VM did not boot in time".into()))
    }

    fn is_alive(&self, id: &str) -> bool {
        self.running()
            .get_mut(id)
            .and_then(|vm| vm.process.as_mut())
            .is_some_and(|process| matches!(process.try_wait(), Ok(None)))
    }
}

impl Orchestrator for Firecracker {
    async fn start(&self, spec: &VmSpec) -> Result<(), VmError> {
        let slot = self.take_slot(&spec.id)?;
        if let Err(error) = self.boot(spec, slot).await {
            self.stop(&spec.id).await?;
            return Err(error);
        }
        Ok(())
    }

    async fn stop(&self, id: &str) -> Result<(), VmError> {
        let process = self.running().get_mut(id).and_then(|vm| vm.process.take());
        if let Some(mut process) = process {
            process
                .kill()
                .await
                .map_err(|error| failed("stop", &error))?;
        }
        match tokio::fs::remove_dir_all(self.vms.join(id)).await {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(failed("VM folder", &error));
            }
            _ => {}
        }
        // Only now can another sandbox use the network slot.
        self.running().remove(id);
        Ok(())
    }

    async fn list(&self) -> Result<Vec<String>, VmError> {
        let ids: Vec<_> = self.running().keys().cloned().collect();
        Ok(ids.into_iter().filter(|id| self.is_alive(id)).collect())
    }

    async fn images(&self) -> Result<Vec<String>, VmError> {
        let mut folder = tokio::fs::read_dir(&self.images)
            .await
            .map_err(|error| failed("images", &error))?;
        let mut names = Vec::new();
        while let Some(entry) = folder
            .next_entry()
            .await
            .map_err(|error| failed("images", &error))?
        {
            let name = entry.file_name();
            if let Some(name) = name.to_str().and_then(|name| name.strip_suffix(".ext4")) {
                names.push(name.to_owned());
            }
        }
        names.sort();
        Ok(names)
    }

    async fn connect(&self, id: &str) -> Result<Box<dyn Stream>, VmError> {
        let path = self.vms.join(id).join("agent.sock");
        let connecting = async {
            let mut stream = UnixStream::connect(path).await?;
            stream
                .write_all(format!("CONNECT {VSOCK_PORT}\n").as_bytes())
                .await?;
            // Firecracker answers with "OK <port>". Read one byte at a time, because everything
            // after the line belongs to the agent.
            let mut line = Vec::new();
            while line.last() != Some(&b'\n') && line.len() < 32 {
                line.push(stream.read_u8().await?);
            }
            if line.starts_with(b"OK ") {
                Ok(stream)
            } else {
                Err(io::Error::other("unexpected answer"))
            }
        };
        match timeout(CONNECT_TIMEOUT, connecting).await {
            Ok(Ok(stream)) => Ok(Box::new(stream)),
            Ok(Err(error)) => Err(failed("agent", &error)),
            Err(_) => Err(VmError("agent: no answer".into())),
        }
    }
}

/// The kernel sets up the network from its `ip=` option before anything else runs.
fn vm_config(kernel: &Path, spec: &VmSpec, slot: u32) -> Value {
    let mut ip = String::new();
    let mut interfaces = Vec::new();
    if spec.internet {
        let network = SlotNetwork::new(slot);
        ip = format!(
            " ip={}::{}:255.255.255.252:sandbox:eth0:off",
            network.guest, network.host
        );
        let limiter = json!({
            "bandwidth": { "size": NETWORK_BYTES_PER_SECOND, "refill_time": 1000 }
        });
        interfaces.push(json!({
            "iface_id": "eth0",
            "host_dev_name": network.device,
            "guest_mac": network.mac,
            "rx_rate_limiter": limiter,
            "tx_rate_limiter": limiter,
        }));
    }
    let boot_args = format!(
        "console=ttyS0 reboot=k panic=1 quiet root=/dev/vda rw init=/usr/local/sbin/bloodbox-init{ip}"
    );
    json!({
        "boot-source": { "kernel_image_path": kernel, "boot_args": boot_args },
        "drives": [{
            "drive_id": "rootfs",
            "path_on_host": "disk.ext4",
            "is_root_device": true,
            "is_read_only": false,
        }],
        "machine-config": { "vcpu_count": spec.cpus, "mem_size_mib": spec.memory_mb },
        "network-interfaces": interfaces,
        "vsock": { "guest_cid": 3, "uds_path": "agent.sock" },
    })
}

/// Must match `deploy/network.sh`: slot N uses the N-th block of four addresses in 172.30.0.0/16.
struct SlotNetwork {
    device: String,
    host: String,
    guest: String,
    mac: String,
}

impl SlotNetwork {
    fn new(slot: u32) -> Self {
        let first = slot * 4;
        let (high, low) = (first / 256, first % 256);
        Self {
            device: format!("bloodbox{slot}"),
            host: format!("172.30.{high}.{}", low + 1),
            guest: format!("172.30.{high}.{}", low + 2),
            mac: format!("06:00:ac:1e:{high:02x}:{:02x}", low + 2),
        }
    }
}

/// Copies only the used parts, and shares them on filesystems that can (such as XFS and Btrfs).
async fn copy_disk(from: &Path, to: &Path) -> Result<(), VmError> {
    let copying = Command::new("cp")
        .args(["--reflink=auto", "--sparse=always", "--"])
        .args([from, to])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = timeout(COPY_TIMEOUT, copying)
        .await
        .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
        .map_err(|error| failed("copy disk", &error))?;
    if output.status.success() {
        Ok(())
    } else {
        let error = String::from_utf8_lossy(&output.stderr);
        Err(VmError(format!("copy disk: {}", error.trim())))
    }
}

/// Process IDs are reused, so this checks that the process really is this VM.
fn kill_leftover(folder: &Path) {
    let Some(id) = folder.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    let pid = fs::read_to_string(folder.join("pid")).unwrap_or_default();
    let command = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let is_this_vm = command.starts_with(b"firecracker\0")
        && command
            .split(|byte| *byte == 0)
            .any(|part| part == id.as_bytes());
    if is_this_vm && let Some(pid) = pid.parse().ok().and_then(Pid::from_raw) {
        let _ = kill_process(pid, Signal::KILL);
    }
}

/// The newest output of a VM. It has a fixed size, because a sandbox could print forever.
#[derive(Clone, Default)]
struct Console(Arc<Mutex<Vec<u8>>>);

impl Console {
    const KEEP: usize = 8 * 1024;

    /// Reads until the VM stops, so it never waits for a full pipe.
    async fn follow(self, mut output: impl AsyncRead + Unpin) {
        let mut buffer = [0; 4096];
        while let Ok(count @ 1..) = output.read(&mut buffer).await {
            let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            kept.extend_from_slice(&buffer[..count]);
            let extra = kept.len().saturating_sub(Self::KEEP);
            kept.drain(..extra);
        }
    }

    fn last_line(&self) -> String {
        let kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let text = String::from_utf8_lossy(&kept);
        let line = text.lines().rev().find(|line| !line.trim().is_empty());
        line.unwrap_or("no output").chars().take(300).collect()
    }
}

fn failed(what: &str, error: &io::Error) -> VmError {
    VmError(format!("{what}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(internet: bool) -> VmSpec {
        VmSpec {
            id: "abc".into(),
            image: "default".into(),
            cpus: 2,
            memory_mb: 512,
            internet,
        }
    }

    #[tokio::test]
    async fn the_console_keeps_only_the_newest_output() {
        let console = Console::default();
        let output = "x".repeat(1_000_000) + "\nthe end\n\n";
        console.clone().follow(output.as_bytes()).await;
        assert_eq!(console.last_line(), "the end");
        assert_eq!(
            console.0.lock().map(|kept| kept.len()).ok(),
            Some(Console::KEEP)
        );
    }

    #[test]
    fn slots_have_their_own_addresses() {
        let first = SlotNetwork::new(0);
        assert_eq!(
            (first.host.as_str(), first.guest.as_str()),
            ("172.30.0.1", "172.30.0.2")
        );
        let later = SlotNetwork::new(65);
        assert_eq!(
            (later.host.as_str(), later.guest.as_str()),
            ("172.30.1.5", "172.30.1.6")
        );
        assert_eq!(
            (later.device.as_str(), later.mac.as_str()),
            ("bloodbox65", "06:00:ac:1e:01:06")
        );
    }

    #[test]
    fn a_sandbox_without_internet_has_no_network_device() {
        let config = vm_config(Path::new("/k"), &spec(false), 0);
        assert_eq!(config["network-interfaces"], json!([]));
        assert!(
            !config["boot-source"]["boot_args"]
                .as_str()
                .is_some_and(|args| args.contains("ip="))
        );
        let config = vm_config(Path::new("/k"), &spec(true), 1);
        assert_eq!(
            config["network-interfaces"][0]["host_dev_name"],
            "bloodbox1"
        );
        assert_eq!(
            config["machine-config"],
            json!({ "vcpu_count": 2, "mem_size_mib": 512 })
        );
    }
}
