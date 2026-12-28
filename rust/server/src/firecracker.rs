//! Runs each sandbox as a Firecracker microVM.
//!
//! The server needs access to `/dev/kvm`, but not root. `deploy/network.sh` prepares one network
//! device per slot as root when the machine boots, and sandboxes take the free ones.
//!
//! A running microVM has a folder in `vms`, and a paused one or a snapshot has one in `saved`. A saved
//! folder holds the disk, the memory and the state of the VM. It gets its name last, so a crash never
//! leaves half a save that looks complete.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::net::Ipv4Addr;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use bloodbox_agent::protocol::{
    Address, PROXY_VSOCK_PORT, Request, Response, SETUP_PORT, Setup, VSOCK_PORT, read_message,
    write_message,
};
use rustix::fs::statvfs;
use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tokio::time::{Instant, sleep, timeout};
use tokio_util::task::AbortOnDropHandle;

use crate::orchestrator::{Orchestrator, Stream, VmError, VmSpec};
use crate::outbound::{self, Rules};

const BOOT_TIMEOUT: Duration = Duration::from_secs(20);
const COPY_TIMEOUT: Duration = Duration::from_mins(1);
const RESTORE_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Saving writes all of the sandbox's memory to the disk.
const SAVE_TIMEOUT: Duration = Duration::from_mins(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a frozen VM gets to go on before it's ended.
const UNFREEZE_TIMEOUT: Duration = Duration::from_mins(5);
/// The same if Firecracker answers, but always refuses.
const MAX_REFUSED: u32 = 50;
/// Saving is refused if less than this would be left for running sandboxes.
const KEEP_FREE_DISK_MB: u64 = 1024;
const DISK: &str = "disk.ext4";
/// A disk that is still being copied.
const COPY: &str = "copy.ext4";
const MEMORY: &str = "memory";
const STATE: &str = "state";
/// The end of the name of a save that isn't complete.
const PART: &str = ".part";
/// In the folder of a restored VM that hasn't run yet. Its disk still fits what was saved.
const UNTOUCHED: &str = "untouched";
/// If the server runs out of memory, Linux should stop a sandbox and not the server.
const OOM_SCORE: &str = "500";
/// 50 MB/s each way, with a short burst.
const NETWORK_BYTES_PER_SECOND: u64 = 50 * 1024 * 1024;

pub struct Firecracker {
    kernel: PathBuf,
    images: PathBuf,
    vms: PathBuf,
    saved: PathBuf,
    slots: u32,
    running: Mutex<HashMap<String, Vm>>,
    /// Held while saving, because each save keeps the disk busy.
    saving: tokio::sync::Mutex<()>,
    /// How many MB the copies and saves that are running now may still write.
    reserved: Mutex<u64>,
}

/// Disk space for one copy or save, until it's dropped.
struct Reserved<'a> {
    all: &'a Mutex<u64>,
    mb: u64,
}

impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        *self.all.lock().unwrap_or_else(PoisonError::into_inner) -= self.mb;
    }
}

struct Vm {
    slot: u32,
    memory_mb: u32,
    /// `None` while the VM's disk is still being copied.
    process: Option<Child>,
    /// The proxy that lets a limited sandbox out.
    proxy: Option<AbortOnDropHandle<()>>,
    /// It's being saved, so it can't answer.
    is_frozen: bool,
    /// Its connections are gone once it goes on.
    will_be_cut: bool,
    /// Changes each time the VM's connections were cut.
    cuts: watch::Sender<u64>,
}

/// A connection to the agent. Saving makes the VM drop all its connections, but nobody closes them on this
/// side, so this ends them. What arrived before that is still read.
struct Connection {
    inner: UnixStream,
    /// `None` once it was cut.
    cut: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

impl Connection {
    fn new(inner: UnixStream, mut cuts: watch::Receiver<u64>) -> Self {
        let cut = async move {
            let _ = cuts.changed().await;
        };
        Self {
            inner,
            cut: Some(Box::pin(cut)),
        }
    }
}

impl AsyncRead for Connection {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        into: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let read = Pin::new(&mut self.inner).poll_read(context, into);
        if read.is_ready() {
            return read;
        }
        if let Some(cut) = &mut self.cut {
            if cut.as_mut().poll(context).is_pending() {
                return Poll::Pending;
            }
            self.cut = None;
        }
        Poll::Ready(Err(io::Error::other("a save cut the connection")))
    }
}

impl AsyncWrite for Connection {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(context, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(context)
    }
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
            saved: data_dir.join("saved"),
            slots,
            running: Mutex::default(),
            saving: tokio::sync::Mutex::default(),
            reserved: Mutex::default(),
        };
        fs::metadata(&found.kernel).map_err(|error| failed("kernel", &error))?;
        for folder in [&found.vms, &found.saved] {
            fs::create_dir_all(folder)
                .map_err(|error| failed(&folder.display().to_string(), &error))?;
        }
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
            let entry = entry?;
            let folder = entry.path();
            kill_leftover(&folder);
            // The server stopped in the middle of a resume.
            let saved = self.saved.join(entry.file_name());
            if folder.join(UNTOUCHED).exists() && folder.join(DISK).exists() && saved.exists() {
                fs::rename(folder.join(DISK), saved.join(DISK))?;
            }
            fs::remove_dir_all(&folder)?;
        }
        for entry in fs::read_dir(&self.saved)? {
            let folder = entry?.path();
            if !is_complete(&folder) {
                fs::remove_dir_all(&folder)?;
            } else if folder.extension().is_some() {
                // The server stopped just before giving this its real name.
                fs::rename(&folder, folder.with_extension(""))?;
            }
        }
        Ok(())
    }

    /// Reserves a network slot, so two sandboxes never share one.
    fn take_slot(&self, spec: &VmSpec) -> Result<u32, VmError> {
        let mut running = self.running();
        let slot = (0..self.slots)
            .find(|slot| running.values().all(|vm| vm.slot != *slot))
            .ok_or_else(|| VmError("no free network slot".into()))?;
        running.insert(
            spec.id.clone(),
            Vm {
                slot,
                memory_mb: spec.memory_mb,
                process: None,
                proxy: None,
                is_frozen: false,
                will_be_cut: false,
                cuts: watch::Sender::new(0),
            },
        );
        Ok(slot)
    }

    async fn boot(&self, spec: &VmSpec, slot: u32) -> Result<(), VmError> {
        let folder = self.vms.join(&spec.id);
        tokio::fs::create_dir(&folder)
            .await
            .map_err(|error| failed("VM folder", &error))?;
        if let Some(snapshot) = &spec.snapshot {
            let saved = self.saved.join(snapshot);
            // This is quick and comes first, so the memory can't be deleted while the disk is copied.
            link_memory(&saved, &folder)?;
            if spec.last_use {
                fs::rename(saved.join(DISK), folder.join(DISK))
                    .map_err(|error| failed("disk", &error))?;
            } else {
                let _space = self.reserve_space(disk_mb(&saved.join(DISK))?)?;
                copy_disk(&saved.join(DISK), &folder.join(DISK)).await?;
            }
            self.restore(spec, slot).await?;
            return self.run_restored(spec, slot).await;
        }
        let image = self.images.join(format!("{}.ext4", spec.image));
        let space = self.reserve_space(disk_mb(&image)?)?;
        copy_disk(&image, &folder.join(DISK)).await?;
        drop(space);
        let config = vm_config(&self.kernel, spec, slot).to_string();
        tokio::fs::write(folder.join("config.json"), config)
            .await
            .map_err(|error| failed("VM config", &error))?;
        let console = self.launch(spec, &["--config-file", "config.json"])?;
        self.wait_for_agent(&spec.id, &console).await?;
        self.offer_proxy(spec).await
    }

    /// Without this, a program could think that it has the proxy and get no answer.
    async fn offer_proxy(&self, spec: &VmSpec) -> Result<(), VmError> {
        if spec.rules == Rules::default() {
            return Ok(());
        }
        let asking = async {
            let mut stream = self
                .connect_to(&spec.id, VSOCK_PORT)
                .await
                .map_err(|error| io::Error::other(error.0))?;
            write_message(&mut stream, &Request::StartProxy, &[]).await?;
            read_message(&mut stream).await
        };
        match timeout(REQUEST_TIMEOUT, asking).await {
            Ok(Ok((Response::Written, _))) => Ok(()),
            Ok(Ok((Response::Error { message, .. }, _))) => {
                Err(VmError(format!("proxy in the sandbox: {message}")))
            }
            _ => {
                let message =
                    "this sandbox's image or snapshot is too old for allow_hosts and secrets";
                Err(VmError(message.into()))
            }
        }
    }

    /// Starts the Firecracker process. Paths are relative to the VM's folder, which keeps socket paths
    /// short and lets a snapshot be restored in another folder.
    fn launch(&self, spec: &VmSpec, args: &[&str]) -> Result<Console, VmError> {
        let folder = self.vms.join(&spec.id);
        let proxy = start_proxy(&folder, &spec.rules)?;
        if let Some(vm) = self.running().get_mut(&spec.id) {
            vm.proxy = proxy;
        }
        let mut process = Command::new("firecracker")
            .args(["--api-sock", "api.sock", "--id", &spec.id])
            .args(args)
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
        Ok(console)
    }

    /// Loads the saved memory and state into a new process, but doesn't let it run yet. Until then, the
    /// disk stays unchanged and everything can be tried again.
    async fn restore(&self, spec: &VmSpec, slot: u32) -> Result<(), VmError> {
        let console = self.launch(spec, &[])?;
        let socket = self.vms.join(&spec.id).join("api.sock");
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        while UnixStream::connect(&socket).await.is_err() {
            if Instant::now() > deadline || !self.is_alive(&spec.id) {
                return Err(VmError(format!(
                    "firecracker did not start: {}",
                    console.last_line()
                )));
            }
            sleep(Duration::from_millis(5)).await;
        }
        let mut load = json!({
            "snapshot_path": STATE,
            "mem_backend": { "backend_type": "File", "backend_path": MEMORY },
        });
        if spec.internet {
            let device = SlotNetwork::new(slot).device;
            load["network_overrides"] = json!([{ "iface_id": "eth0", "host_dev_name": device }]);
        }
        self.request(&spec.id, "PUT", "/snapshot/load", &load, SAVE_TIMEOUT)
            .await
    }

    /// Lets a restored VM run, then corrects its clock and its address.
    async fn run_restored(&self, spec: &VmSpec, slot: u32) -> Result<(), VmError> {
        // This has to come first. If the VM ran while the mark was still there, a crash could combine a
        // changed disk with the old memory.
        remove_file(&self.vms.join(&spec.id).join(UNTOUCHED))?;
        self.set_running(&spec.id, true).await?;
        // The VM closes its old connections when it goes on, and a new one can get lost at that moment. A busy
        // disk can also make its first steps slow. Doing this twice does no harm, so ask until it answers.
        let deadline = Instant::now() + RESTORE_TIMEOUT;
        // A lost request is never answered, so the first tries are short. A slow VM gets more time later.
        let mut patience = Duration::from_millis(250);
        let answer = loop {
            let answer = self.set_up(spec, slot, patience).await;
            patience = (patience * 2).min(REQUEST_TIMEOUT);
            match answer {
                Ok(answer) => break answer,
                Err(error) if Instant::now() > deadline || !self.is_alive(&spec.id) => {
                    return Err(failed("setup after restoring", &error));
                }
                Err(_) => sleep(Duration::from_millis(20)).await,
            }
        };
        match answer {
            Response::Written => {}
            Response::Error { message, .. } => {
                return Err(VmError(format!("setup after restoring: {message}")));
            }
            _ => return Err(VmError("setup after restoring: unexpected answer".into())),
        }
        while let Err(error) = self.connect(&spec.id).await {
            if Instant::now() > deadline || !self.is_alive(&spec.id) {
                return Err(error);
            }
            sleep(Duration::from_millis(20)).await;
        }
        self.offer_proxy(spec).await
    }

    /// Gives a restored VM the right time and address. Fails if the VM doesn't answer.
    async fn set_up(&self, spec: &VmSpec, slot: u32, limit: Duration) -> io::Result<Response> {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        let network = SlotNetwork::new(slot);
        let setup = Setup {
            now_ms: u64::try_from(now.as_millis()).unwrap_or(u64::MAX),
            address: spec.internet.then_some(Address {
                guest: network.guest,
                prefix: 30,
                gateway: network.host,
            }),
        };
        let asking = async {
            let mut stream = self
                .connect_to(&spec.id, SETUP_PORT)
                .await
                .map_err(|error| io::Error::other(error.0))?;
            write_message(&mut stream, &setup, &[]).await?;
            read_message(&mut stream).await
        };
        let (answer, _) = timeout(limit, asking).await??;
        Ok(answer)
    }

    /// Pauses or continues the VM's CPUs.
    async fn set_running(&self, id: &str, running: bool) -> Result<(), VmError> {
        let state = json!({ "state": if running { "Resumed" } else { "Paused" } });
        self.request(id, "PATCH", "/vm", &state, REQUEST_TIMEOUT)
            .await
    }

    fn set_frozen(&self, id: &str, is_frozen: bool) {
        if let Some(vm) = self.running().get_mut(id) {
            vm.is_frozen = is_frozen;
        }
    }

    fn will_be_cut(&self, id: &str) {
        if let Some(vm) = self.running().get_mut(id) {
            vm.will_be_cut = true;
        }
    }

    fn thaw(&self, id: &str) {
        if let Some(vm) = self.running().get_mut(id) {
            vm.is_frozen = false;
            if std::mem::take(&mut vm.will_be_cut) {
                vm.cuts.send_modify(|cuts| *cuts += 1);
            }
        }
    }

    /// Not if the VM has ended, because nothing may wait for it then.
    fn is_frozen(&self, id: &str) -> bool {
        let is_marked = self.running().get(id).is_some_and(|vm| vm.is_frozen);
        is_marked && self.is_alive(id)
    }

    /// Lets a VM go on after saving. If that's impossible, ends it, so that it doesn't look like it runs.
    async fn unfreeze(&self, id: &str) -> Result<(), VmError> {
        // Firecracker does one thing after another, so it only answers once a slow save is done.
        let deadline = Instant::now() + UNFREEZE_TIMEOUT;
        let mut refused = 0;
        loop {
            let asked = Instant::now();
            let result = self.set_running(id, true).await;
            if result.is_ok() {
                self.thaw(id);
                return result;
            }
            if asked.elapsed() < Duration::from_secs(1) {
                refused += 1;
            }
            if refused >= MAX_REFUSED || Instant::now() > deadline || !self.is_alive(id) {
                self.end_process(id).await?;
                return result;
            }
            sleep(Duration::from_millis(100)).await;
        }
    }

    /// Writes the memory and state of a VM whose CPUs are paused.
    async fn write_memory(&self, id: &str, into: &Path) -> Result<(), VmError> {
        self.will_be_cut(id);
        let paths = json!({
            "snapshot_type": "Full",
            "snapshot_path": into.join(STATE),
            "mem_file_path": into.join(MEMORY),
        });
        self.request(id, "PUT", "/snapshot/create", &paths, SAVE_TIMEOUT)
            .await
    }

    /// Sends one request to Firecracker's API.
    async fn request(
        &self,
        id: &str,
        method: &str,
        path: &str,
        body: &Value,
        limit: Duration,
    ) -> Result<(), VmError> {
        let socket = self.vms.join(id).join("api.sock");
        let body = body.to_string();
        let asking = async {
            let mut stream = UnixStream::connect(socket).await?;
            let request = format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(request.as_bytes()).await?;
            read_answer(&mut stream).await
        };
        match timeout(limit, asking).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(reason))) => Err(VmError(format!("firecracker: {reason}"))),
            Ok(Err(error)) => Err(failed("firecracker", &error)),
            Err(_) => Err(VmError(format!("firecracker: {path} took too long"))),
        }
    }

    /// How much disk space the memory of a running sandbox needs.
    fn memory_mb(&self, id: &str) -> u64 {
        self.running().get(id).map_or(0, |vm| vm.memory_mb.into())
    }

    /// Refuses if the disk could fill up, because running sandboxes write to it too. What a running copy has
    /// already written counts twice, so this can only refuse too early.
    fn reserve_space(&self, needed_mb: u64) -> Result<Reserved<'_>, VmError> {
        let mut reserved = self.reserved.lock().unwrap_or_else(PoisonError::into_inner);
        let space = statvfs(&self.saved).map_err(|error| failed("free space", &error.into()))?;
        let free_mb = space.f_bavail.saturating_mul(space.f_frsize) / (1024 * 1024);
        if free_mb < *reserved + needed_mb + KEEP_FREE_DISK_MB {
            return Err(VmError(format!(
                "not enough free disk space: this needs {needed_mb} MB"
            )));
        }
        *reserved += needed_mb;
        Ok(Reserved {
            all: &self.reserved,
            mb: needed_mb,
        })
    }

    /// Makes the folder that a save is written to. [`Self::finish_save`] gives it its real name.
    fn begin_save(&self, saved: &str) -> Result<PathBuf, VmError> {
        let part = self.saved.join(format!("{saved}{PART}"));
        fs::create_dir(&part).map_err(|error| failed("saved folder", &error))?;
        Ok(part)
    }

    /// Without the helper in the VM, a save could never be used. Images from an older version of
    /// bloodbox don't have it.
    async fn check_setup(&self, id: &str) -> Result<(), VmError> {
        self.connect_to(id, SETUP_PORT)
            .await
            .map(drop)
            .map_err(|_| {
                VmError("this sandbox's image is too old for this. Build the image again.".into())
            })
    }

    /// Gives a complete save its real name.
    fn finish_save(&self, part: &Path, saved: &str) -> Result<(), VmError> {
        fs::rename(part, self.saved.join(saved)).map_err(|error| failed("saved folder", &error))
    }

    async fn dig_holes(&self, part: &Path) {
        // Unused memory is all zeros. Without this, it would take real disk space.
        let digging = Command::new("fallocate")
            .args(["--dig-holes", MEMORY])
            .current_dir(part)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output();
        if !matches!(timeout(SAVE_TIMEOUT, digging).await, Ok(Ok(output)) if output.status.success())
        {
            eprintln!(
                "bloodbox: {} takes more disk space than it needs",
                part.display()
            );
        }
    }

    async fn save_and_end(&self, id: &str) -> Result<(), VmError> {
        let _saving = self.saving.lock().await;
        let _space = self.reserve_space(self.memory_mb(id))?;
        let part = self.begin_save(id)?;
        let paused = self.pause_into(id, &part).await;
        if paused.is_err() {
            // A complete save gets its name when the server starts again.
            if !is_complete(&part) {
                remove_folder(&part).await?;
            }
            if self.is_alive(id) {
                return paused;
            }
        }
        self.forget(id).await?;
        paused
    }

    async fn pause_into(&self, id: &str, part: &Path) -> Result<(), VmError> {
        self.set_frozen(id, true);
        let moved = async {
            self.set_running(id, false).await?;
            self.move_into(id, part).await
        }
        .await;
        // The VM is only frozen, so if anything here fails, it goes on and nothing is lost. A request to freeze
        // it that wasn't answered in time may still have worked.
        if let Err(error) = moved {
            self.unfreeze(id).await?;
            return Err(error);
        }
        self.dig_holes(part).await;
        self.end_process(id).await?;
        self.finish_save(part, id)
    }

    /// The disk goes last, because it makes the save complete.
    async fn move_into(&self, id: &str, part: &Path) -> Result<(), VmError> {
        self.write_memory(id, part).await?;
        // What an earlier resume left. It has no disk, so it can't be used anymore.
        self.delete_saved(id).await?;
        fs::rename(self.vms.join(id).join(DISK), part.join(DISK))
            .map_err(|error| failed("disk", &error))
    }

    async fn snapshot_into(&self, id: &str, part: &Path) -> Result<(), VmError> {
        self.set_frozen(id, true);
        let saved = async {
            self.set_running(id, false).await?;
            self.write_memory(id, part).await?;
            copy_disk(&self.vms.join(id).join(DISK), &part.join(COPY)).await
        }
        .await;
        // Whatever happened, the sandbox has to go on.
        let goes_on = self.unfreeze(id).await;
        saved?;
        // Then the copy is all that's left of the sandbox, so keep it.
        if let Err(error) = goes_on {
            eprintln!("bloodbox: sandbox {id} was saved, but then stopped: {error}");
        }
        self.dig_holes(part).await;
        fs::rename(part.join(COPY), part.join(DISK)).map_err(|error| failed("disk", &error))
    }

    async fn end_process(&self, id: &str) -> Result<(), VmError> {
        let process = self.running().get_mut(id).and_then(|vm| vm.process.take());
        if let Some(mut process) = process {
            process
                .kill()
                .await
                .map_err(|error| failed("stop", &error))?;
        }
        Ok(())
    }

    /// Removes everything of a VM that isn't running anymore.
    async fn forget(&self, id: &str) -> Result<(), VmError> {
        remove_folder(&self.vms.join(id)).await?;
        // Only now can another sandbox use the network slot.
        self.running().remove(id);
        Ok(())
    }

    async fn wait_for_agent(&self, id: &str, console: &Console) -> Result<(), VmError> {
        let deadline = Instant::now() + BOOT_TIMEOUT;
        while Instant::now() < deadline {
            if !self.is_alive(id) {
                return Err(VmError(format!(
                    "the VM stopped while booting: {}",
                    console.last_line()
                )));
            }
            if self.connect(id).await.is_ok() {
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
        let slot = self.take_slot(spec)?;
        if let Err(error) = self.boot(spec, slot).await {
            self.stop(&spec.id).await?;
            return Err(error);
        }
        Ok(())
    }

    async fn stop(&self, id: &str) -> Result<(), VmError> {
        self.end_process(id).await?;
        self.delete_saved(id).await?;
        self.forget(id).await
    }

    fn can_filter(&self) -> bool {
        true
    }

    fn can_save(&self) -> bool {
        true
    }

    async fn pause(&self, id: &str) -> Result<(), VmError> {
        self.check_setup(id).await?;
        self.save_and_end(id).await
    }

    async fn resume(&self, spec: &VmSpec) -> Result<(), VmError> {
        let slot = self.take_slot(spec)?;
        let folder = self.vms.join(&spec.id);
        let saved = self.saved.join(&spec.id);
        let loading = async {
            fs::create_dir(&folder).map_err(|error| failed("VM folder", &error))?;
            fs::write(folder.join(UNTOUCHED), "").map_err(|error| failed("VM folder", &error))?;
            link_memory(&saved, &folder)?;
            fs::rename(saved.join(DISK), folder.join(DISK))
                .map_err(|error| failed("disk", &error))?;
            self.restore(spec, slot).await
        };
        if let Err(error) = loading.await {
            self.end_process(&spec.id).await?;
            // The VM never ran, so its disk still fits the saved memory.
            if folder.join(DISK).exists() {
                fs::rename(folder.join(DISK), saved.join(DISK))
                    .map_err(|error| failed("disk", &error))?;
            }
            self.forget(&spec.id).await?;
            return Err(error);
        }
        if let Err(error) = self.run_restored(spec, slot).await {
            // It ran, so its disk may have changed. Save it again as it is now.
            if let Err(VmError(reason)) = self.save_and_end(&spec.id).await {
                self.stop(&spec.id).await?;
                return Err(VmError(format!(
                    "{error}. It could not be saved again: {reason}"
                )));
            }
            return Err(error);
        }
        // The sandbox runs, so this is no reason to give it up. Without its disk, the rest can't be used by
        // mistake, and it's removed at the next pause or when the sandbox is deleted.
        if let Err(error) = self.delete_saved(&spec.id).await {
            eprintln!("bloodbox: could not delete what was saved: {error}");
        }
        Ok(())
    }

    async fn snapshot(&self, id: &str, snapshot: &str) -> Result<(), VmError> {
        let _saving = self.saving.lock().await;
        self.check_setup(id).await?;
        let disk = disk_mb(&self.vms.join(id).join(DISK))?;
        let _space = self.reserve_space(self.memory_mb(id) + disk)?;
        let part = self.begin_save(snapshot)?;
        let saved = match self.snapshot_into(id, &part).await {
            Ok(()) => self.finish_save(&part, snapshot),
            Err(error) => Err(error),
        };
        if saved.is_err() {
            remove_folder(&part).await?;
        }
        saved
    }

    async fn saved(&self) -> Result<Vec<String>, VmError> {
        let folders = fs::read_dir(&self.saved).map_err(|error| failed("saved", &error))?;
        Ok(folders
            .filter_map(|entry| {
                let entry = entry.ok()?;
                let named = entry.path().extension().is_none();
                (named && is_complete(&entry.path()))
                    .then(|| entry.file_name().into_string().ok())?
            })
            .collect())
    }

    async fn delete_saved(&self, id: &str) -> Result<(), VmError> {
        remove_folder(&self.saved.join(id)).await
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
        loop {
            while self.is_frozen(id) {
                sleep(Duration::from_millis(50)).await;
            }
            let cuts = self.running().get(id).map(|vm| vm.cuts.subscribe());
            let cuts = cuts.ok_or_else(|| VmError("agent: the VM is gone".into()))?;
            let connected = self.connect_to(id, VSOCK_PORT).await;
            // If it was saved in between, this connection may be dead. Nothing was sent yet, so it can be
            // tried again once the VM goes on.
            if !self.is_frozen(id) && matches!(cuts.has_changed(), Ok(false) | Err(_)) {
                return Ok(Box::new(Connection::new(connected?, cuts)));
            }
        }
    }
}

impl Firecracker {
    /// Connects to a vsock port in the VM.
    async fn connect_to(&self, id: &str, port: u32) -> Result<UnixStream, VmError> {
        let path = self.vms.join(id).join("agent.sock");
        let connecting = async {
            let mut stream = UnixStream::connect(path).await?;
            stream
                .write_all(format!("CONNECT {port}\n").as_bytes())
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
            Ok(Ok(stream)) => Ok(stream),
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
            "path_on_host": DISK,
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
    host: Ipv4Addr,
    guest: Ipv4Addr,
    mac: String,
}

impl SlotNetwork {
    fn new(slot: u32) -> Self {
        let first = slot * 4;
        // The installer allows at most 16384 slots, so this always fits.
        let [_, _, high, low] = first.to_be_bytes();
        Self {
            device: format!("bloodbox{slot}"),
            host: Ipv4Addr::new(172, 30, high, low + 1),
            guest: Ipv4Addr::new(172, 30, high, low + 2),
            mac: format!("06:00:ac:1e:{high:02x}:{:02x}", low + 2),
        }
    }
}

/// Whether a save has everything. The disk is always added last.
fn is_complete(saved: &Path) -> bool {
    [DISK, MEMORY, STATE]
        .iter()
        .all(|file| saved.join(file).exists())
}

/// Shares the saved memory with a new VM. The VM never changes these files, and they stay until nobody
/// uses them, so the saved folder can be deleted while the VM runs.
fn link_memory(saved: &Path, folder: &Path) -> Result<(), VmError> {
    for file in [MEMORY, STATE] {
        fs::hard_link(saved.join(file), folder.join(file))
            .map_err(|error| failed("saved memory", &error))?;
    }
    Ok(())
}

fn remove_file(path: &Path) -> Result<(), VmError> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            Err(failed(&path.display().to_string(), &error))
        }
        _ => Ok(()),
    }
}

/// How much space a disk really takes. Its unused parts take none.
fn disk_mb(disk: &Path) -> Result<u64, VmError> {
    let found = fs::metadata(disk).map_err(|error| failed("disk", &error))?;
    Ok(found.blocks() * 512 / (1024 * 1024))
}

async fn remove_folder(folder: &Path) -> Result<(), VmError> {
    match tokio::fs::remove_dir_all(folder).await {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            Err(failed(&folder.display().to_string(), &error))
        }
        _ => Ok(()),
    }
}

/// Firecracker connects a VM's vsock port N to the socket `agent.sock_N`.
fn start_proxy(folder: &Path, rules: &Rules) -> Result<Option<AbortOnDropHandle<()>>, VmError> {
    if *rules == Rules::default() {
        return Ok(None);
    }
    let path = folder.join(format!("agent.sock_{PROXY_VSOCK_PORT}"));
    let listener = UnixListener::bind(path).map_err(|error| failed("proxy", &error))?;
    let proxy = tokio::spawn(outbound::serve(listener, rules.clone()));
    Ok(Some(AbortOnDropHandle::new(proxy)))
}

/// Reads an HTTP answer. The inner error is what Firecracker says went wrong.
async fn read_answer(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<Result<(), String>> {
    const LONGEST: usize = 64 * 1024;
    let unexpected = || io::Error::other("unexpected answer");
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > LONGEST {
            return Err(unexpected());
        }
        head.push(stream.read_u8().await?);
    }
    let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
    let status: u16 = head
        .split(' ')
        .nth(1)
        .and_then(|status| status.parse().ok())
        .ok_or_else(unexpected)?;
    let length: usize = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .map_or(Ok(0), |length| length.trim().parse())
        .map_err(|_| unexpected())?;
    let mut body = vec![0; length.min(LONGEST)];
    stream.read_exact(&mut body).await?;
    if (200..300).contains(&status) {
        return Ok(Ok(()));
    }
    let answer: Value = serde_json::from_slice(&body).unwrap_or_default();
    let reason = answer["fault_message"].as_str().unwrap_or("unknown error");
    Ok(Err(reason.to_owned()))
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
            snapshot: None,
            last_use: false,
            rules: Rules::default(),
        }
    }

    #[tokio::test]
    async fn answers_from_firecracker_are_understood() {
        let good = b"HTTP/1.1 204 No Content\r\nServer: x\r\n\r\n";
        assert_eq!(read_answer(&mut good.as_slice()).await.ok(), Some(Ok(())));
        let bad =
            b"HTTP/1.1 400 Bad Request\r\nContent-Length: 24\r\n\r\n{\"fault_message\":\"nope\"}";
        let answer = read_answer(&mut bad.as_slice()).await.ok();
        assert_eq!(answer, Some(Err("nope".into())));
        for cut in [&b"HTTP/1.1 2"[..], b"hello\r\n\r\n"] {
            assert!(read_answer(&mut { cut }).await.is_err());
        }
    }

    fn firecracker(data: &Path) -> Firecracker {
        Firecracker {
            kernel: PathBuf::new(),
            images: PathBuf::new(),
            vms: data.join("vms"),
            saved: data.join("saved"),
            slots: 1,
            running: Mutex::default(),
            saving: tokio::sync::Mutex::default(),
            reserved: Mutex::default(),
        }
    }

    /// Answers like Firecracker, but takes too long for the first requests, although it does what they ask.
    /// The result tells whether the VM is frozen.
    fn slow_api(vm: &Path, mut slow: u32) -> io::Result<Arc<Mutex<bool>>> {
        let listener = UnixListener::bind(vm.join("api.sock"))?;
        let frozen = Arc::new(Mutex::new(false));
        let now = Arc::clone(&frozen);
        tokio::spawn(async move {
            let mut unanswered = Vec::new();
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = vec![0; 1024];
                let count = stream.read(&mut request).await.unwrap_or_default();
                let request = String::from_utf8_lossy(&request[..count]).into_owned();
                if request.contains("/vm ") {
                    *now.lock().unwrap_or_else(PoisonError::into_inner) =
                        request.contains("Paused");
                }
                if slow > 0 {
                    slow -= 1;
                    unanswered.push(stream);
                    continue;
                }
                let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\n\r\n").await;
            }
        });
        Ok(frozen)
    }

    /// Time that only passes while waiting is skipped.
    #[tokio::test(start_paused = true)]
    async fn a_vm_goes_on_if_freezing_it_takes_too_long() -> io::Result<()> {
        // More than three requests in a row can take too long.
        for (slow, pause) in [(1, true), (1, false), (8, true), (8, false)] {
            let data = tempfile::tempdir()?;
            let firecracker = firecracker(data.path());
            let vm = firecracker.vms.join("abc");
            save(&vm, &[DISK])?;
            fs::create_dir_all(&firecracker.saved)?;
            let frozen = slow_api(&vm, slow)?;
            assert!(firecracker.take_slot(&spec(false)).is_ok());
            let process = Command::new("sleep").arg("60").kill_on_drop(true).spawn()?;
            if let Some(vm) = firecracker.running().get_mut("abc") {
                vm.process = Some(process);
            }
            let result = if pause {
                firecracker.save_and_end("abc").await
            } else {
                let part = firecracker.saved.join("copy.part");
                fs::create_dir(&part)?;
                firecracker.snapshot_into("abc", &part).await
            };
            assert!(result.is_err_and(|error| error.0.contains("took too long")));
            assert!(firecracker.is_alive("abc"), "slow {slow}, pause {pause}");
            assert!(frozen.lock().is_ok_and(|frozen| !*frozen));
            assert!(!firecracker.is_frozen("abc"));
            // Without a freeze that worked, nothing was saved.
            let cuts = firecracker.running().get("abc").map(|vm| *vm.cuts.borrow());
            assert_eq!(cuts, Some(0));
            assert!(vm.join(DISK).exists());
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_waits_until_a_frozen_vm_goes_on() -> io::Result<()> {
        let data = tempfile::tempdir()?;
        let firecracker = firecracker(data.path());
        let vm = firecracker.vms.join("abc");
        fs::create_dir_all(&vm)?;
        assert!(firecracker.take_slot(&spec(false)).is_ok());
        let process = Command::new("sleep").arg("60").kill_on_drop(true).spawn()?;
        if let Some(vm) = firecracker.running().get_mut("abc") {
            vm.process = Some(process);
        }
        let agent = UnixListener::bind(vm.join("agent.sock"))?;
        firecracker.set_frozen("abc", true);
        let goes_on = async {
            sleep(Duration::from_secs(20)).await;
            firecracker.set_frozen("abc", false);
            let (mut stream, _) = agent.accept().await?;
            stream.write_all(b"OK 1\nhi").await?;
            io::Result::Ok(stream)
        };
        let (connected, agent_side) = tokio::join!(firecracker.connect("abc"), goes_on);
        let (Ok(mut connected), Ok(_agent_side)) = (connected, agent_side) else {
            panic!("no connection");
        };
        // The next save cuts it, although the other side stays open.
        firecracker.set_frozen("abc", true);
        firecracker.will_be_cut("abc");
        firecracker.thaw("abc");
        let mut received = Vec::new();
        let ended = timeout(Duration::from_mins(1), connected.read_to_end(&mut received)).await;
        assert!(ended.is_ok_and(|result| result.is_err()));
        assert_eq!(received, b"hi");
        // It could not go on, so it was ended.
        firecracker.set_frozen("abc", true);
        drop(agent);
        assert!(firecracker.end_process("abc").await.is_ok());
        let refused = timeout(Duration::from_mins(1), firecracker.connect("abc")).await;
        assert!(refused.is_ok_and(|result| result.is_err()));
        Ok(())
    }

    #[tokio::test]
    async fn the_memory_of_a_snapshot_is_kept_before_its_disk_is_copied() -> io::Result<()> {
        let data = tempfile::tempdir()?;
        let firecracker = firecracker(data.path());
        fs::create_dir(&firecracker.vms)?;
        // The snapshot is being deleted, and its disk is already gone.
        save(&firecracker.saved.join("snapshot"), &[MEMORY, STATE])?;
        let spec = VmSpec {
            snapshot: Some("snapshot".into()),
            ..spec(false)
        };
        assert!(firecracker.boot(&spec, 0).await.is_err());
        assert!(firecracker.vms.join("abc").join(MEMORY).exists());
        Ok(())
    }

    #[test]
    fn two_copies_never_count_on_the_same_space() -> io::Result<()> {
        let data = tempfile::tempdir()?;
        let firecracker = firecracker(data.path());
        fs::create_dir(&firecracker.saved)?;
        let space = statvfs(&firecracker.saved)?;
        let free_mb = space.f_bavail.saturating_mul(space.f_frsize) / (1024 * 1024);
        // One fits, but two don't.
        let most = free_mb.saturating_sub(KEEP_FREE_DISK_MB) * 2 / 3;
        let first = firecracker.reserve_space(most);
        assert!(first.is_ok());
        assert!(firecracker.reserve_space(most).is_err());
        drop(first);
        assert!(firecracker.reserve_space(most).is_ok());
        Ok(())
    }

    fn save(folder: &Path, files: &[&str]) -> io::Result<()> {
        fs::create_dir_all(folder)?;
        files
            .iter()
            .try_for_each(|file| fs::write(folder.join(file), file))
    }

    #[test]
    fn a_crash_never_loses_a_complete_save() -> io::Result<()> {
        let data = tempfile::tempdir()?;
        let (vms, saved) = (data.path().join("vms"), data.path().join("saved"));
        let firecracker = firecracker(data.path());
        let all = [MEMORY, STATE, DISK];
        save(&saved.join("paused"), &all)?;
        // Only the last step was missing.
        save(&saved.join("almost.part"), &all)?;
        save(&saved.join("half.part"), &[MEMORY, STATE, COPY])?;
        // Resumes that were interrupted before and after the VM ran.
        save(&saved.join("resuming"), &[MEMORY, STATE])?;
        save(&vms.join("resuming"), &[MEMORY, STATE, DISK, UNTOUCHED])?;
        save(&saved.join("ran"), &[MEMORY, STATE])?;
        save(&vms.join("ran"), &all)?;

        firecracker.remove_leftovers()?;
        let mut left: Vec<_> = fs::read_dir(&saved)?
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .collect();
        left.sort();
        assert_eq!(left, ["almost", "paused", "resuming"]);
        assert!(left.iter().all(|name| is_complete(&saved.join(name))));
        assert_eq!(fs::read_dir(&vms)?.count(), 0);
        Ok(())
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
            (first.host, first.guest),
            (Ipv4Addr::new(172, 30, 0, 1), Ipv4Addr::new(172, 30, 0, 2))
        );
        let later = SlotNetwork::new(65);
        assert_eq!(
            (later.host, later.guest),
            (Ipv4Addr::new(172, 30, 1, 5), Ipv4Addr::new(172, 30, 1, 6))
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
