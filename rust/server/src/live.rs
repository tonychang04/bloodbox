//! What goes on inside a running sandbox: background programs, terminals and shared ports.

use std::collections::BTreeMap;
use std::future::ready;
use std::time::Duration;

use axum::body::Bytes;
use bloodbox_agent::protocol::{
    Command, MAX_READ_BYTES, PROXY_PORT, Process, Request, Response, Size, read_message,
    write_message,
};
use futures_util::stream::{once, unfold};
use futures_util::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::time::{Instant, timeout};

use crate::orchestrator::{self, Orchestrator};
use crate::sandboxes::{
    AGENT_GRACE, Error, Sandboxes, invalid, random_hex, unexpected, with_proxy, wrong_state,
};
use crate::store::{Port, State};

/// The longest wait for new output in one request.
const MAX_WAIT_SECONDS: u32 = 30;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewProcess {
    pub command: String,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Output {
    #[serde(flatten)]
    pub process: Process,
    pub output: String,
    /// Where the output starts. Later than what was asked for if older output is gone.
    pub offset: u64,
    /// Ask for this offset next.
    pub next_offset: u64,
}

impl<O: Orchestrator> Sandboxes<O> {
    /// Starts a program that keeps running in the background.
    ///
    /// # Errors
    /// Fails if the request is invalid, too many run already or the sandbox isn't running.
    pub async fn start_process(&self, id: &str, new: NewProcess) -> Result<Process, Error> {
        let command = Command {
            command: new.command,
            env: with_proxy(&self.running(id).await?, new.env),
            cwd: new.cwd,
            timeout_seconds: 0,
        };
        crate::sandboxes::validate_command(&command)?;
        match self.ask_now(id, Request::StartProcess(command)).await? {
            Response::Process(process) => Ok(process),
            _ => Err(unexpected()),
        }
    }

    /// Lists background programs, oldest first. Only the newest ended ones are remembered.
    ///
    /// # Errors
    /// Fails if the sandbox isn't running.
    pub async fn processes(&self, id: &str) -> Result<Vec<Process>, Error> {
        match self.ask_now(id, Request::ListProcesses).await? {
            Response::Processes { all } => Ok(all),
            _ => Err(unexpected()),
        }
    }

    /// Reads a program's output from `offset` on. If there is no whole character yet, waits for it.
    ///
    /// # Errors
    /// Fails if the program doesn't exist, the wait is too long or the sandbox isn't running.
    pub async fn read_process(
        &self,
        id: &str,
        process: u32,
        offset: u64,
        wait_seconds: u32,
    ) -> Result<Output, Error> {
        if wait_seconds > MAX_WAIT_SECONDS {
            let message = format!("wait_seconds must be at most {MAX_WAIT_SECONDS}");
            return Err(invalid("invalid_timeout", message));
        }
        let deadline = Instant::now() + Duration::from_secs(wait_seconds.into());
        loop {
            let wait_ms = left_ms(deadline);
            let (found, start, mut body) = self.ask_output(id, process, offset, wait_ms).await?;
            let end = start.saturating_add(body.len() as u64);
            // The rest of a character that was cut in half comes with the next answer.
            if found.running || body.len() >= MAX_READ_BYTES {
                body.truncate(whole_characters(&body));
            }
            let only_half = body.is_empty() && end > start;
            let wait_ms = left_ms(deadline);
            if only_half && wait_ms > 0 {
                // Asking for the same output again would be answered at once, so wait for what follows it.
                self.ask_output(id, process, end, wait_ms).await?;
                continue;
            }
            return Ok(Output {
                process: found,
                next_offset: start.saturating_add(body.len() as u64),
                offset: start,
                output: String::from_utf8_lossy(&body).into_owned(),
            });
        }
    }

    /// Returns the program, where its output starts, and the output.
    async fn ask_output(
        &self,
        id: &str,
        process: u32,
        offset: u64,
        wait_ms: u32,
    ) -> Result<(Process, u64, Vec<u8>), Error> {
        let request = Request::ReadProcess {
            id: process,
            offset,
            wait_ms,
        };
        let limit = Duration::from_millis(wait_ms.into());
        match self.ask(id, request, &[], limit).await? {
            (Response::ProcessOutput { process, offset }, body) => Ok((process, offset, body)),
            _ => Err(unexpected()),
        }
    }

    /// Everything a program prints, from the oldest kept output until it ends.
    ///
    /// # Errors
    /// Fails if the program doesn't exist or the sandbox isn't running. Later problems end the stream.
    pub async fn follow_process(
        &self,
        id: &str,
        process: u32,
    ) -> Result<impl Stream<Item = Result<Bytes, Error>> + Send + 'static, Error> {
        let first = self.read_process(id, process, 0, 0).await?;
        let (sandboxes, id) = (self.clone(), id.to_owned());
        let start = first.next_offset;
        let first = once(ready(Ok(Bytes::from(first.output))));
        Ok(first.chain(unfold(start, move |offset| {
            let (sandboxes, id) = (sandboxes.clone(), id.clone());
            async move {
                loop {
                    let read = sandboxes.read_process(&id, process, offset, MAX_WAIT_SECONDS);
                    let next = read.await.ok()?;
                    if !next.output.is_empty() {
                        return Some((Ok(Bytes::from(next.output)), next.next_offset));
                    }
                    if !next.process.running {
                        return None;
                    }
                }
            }
        })))
    }

    /// Kills a program and everything it started. An ended one stays as it is.
    ///
    /// # Errors
    /// Fails if the program doesn't exist or the sandbox isn't running.
    pub async fn stop_process(&self, id: &str, process: u32) -> Result<Process, Error> {
        match self
            .ask_now(id, Request::StopProcess { id: process })
            .await?
        {
            Response::Process(process) => Ok(process),
            _ => Err(unexpected()),
        }
    }

    /// Opens a shell. The connection carries `TerminalFrame`s.
    ///
    /// # Errors
    /// Fails if the sandbox isn't running or has no shell.
    pub async fn open_terminal(
        &self,
        id: &str,
        size: Size,
    ) -> Result<Box<dyn orchestrator::Stream>, Error> {
        let env = with_proxy(&self.running(id).await?, BTreeMap::new());
        self.open(id, &Request::Terminal { size, env }).await
    }

    /// Connects to a program that listens on this port in the sandbox.
    ///
    /// # Errors
    /// Fails if the sandbox isn't running or nothing listens there.
    pub async fn connect_port(
        &self,
        id: &str,
        port: u16,
    ) -> Result<Box<dyn orchestrator::Stream>, Error> {
        self.open(id, &Request::Connect { port }).await
    }

    /// Makes a secret link to a port. Sharing a port again gives the same link.
    ///
    /// # Errors
    /// Fails if the sandbox isn't running or is paused, or the port is 0.
    pub async fn share_port(&self, id: &str, port: u16) -> Result<Port, Error> {
        if port == 0 {
            return Err(invalid("invalid_port", "port must be from 1 to 65535"));
        }
        let found = self.get(id).await?;
        let has_proxy = !found.allow_hosts.is_empty() || !found.secrets.is_empty();
        if port == PROXY_PORT && has_proxy {
            let message = "this port is the sandbox's own proxy, which can add secrets";
            return Err(invalid("invalid_port", message));
        }
        if !matches!(found.state, State::Running | State::Paused) {
            return Err(wrong_state(&found));
        }
        let port = Port {
            token: random_hex()?,
            sandbox_id: id.to_owned(),
            port,
        };
        let shared = self.store().share_port(port).await?;
        shared.ok_or_else(|| Error::NotFound("sandbox not found".into()))
    }

    /// # Errors
    /// Fails if the sandbox doesn't exist.
    pub async fn ports(&self, id: &str) -> Result<Vec<Port>, Error> {
        self.get(id).await?;
        Ok(self.store().ports(id.to_owned()).await?)
    }

    /// Ends the link to a port. Succeeds if there is none.
    ///
    /// # Errors
    /// Fails if the database does.
    pub async fn unshare_port(&self, id: &str, port: u16) -> Result<(), Error> {
        Ok(self.store().unshare_port(id.to_owned(), port).await?)
    }

    /// # Errors
    /// Fails if there is no such link.
    pub async fn find_port(&self, token: &str) -> Result<Port, Error> {
        let found = self.store().find_port(token.to_owned()).await?;
        found.ok_or_else(|| Error::NotFound("this link doesn't exist or was removed".into()))
    }

    async fn ask_now(&self, id: &str, request: Request) -> Result<Response, Error> {
        Ok(self.ask(id, request, &[], Duration::ZERO).await?.0)
    }

    /// Sends a request after which the connection carries something else.
    async fn open(
        &self,
        id: &str,
        request: &Request,
    ) -> Result<Box<dyn orchestrator::Stream>, Error> {
        let mut stream = self.connect(id).await?;
        let asking = async {
            write_message(&mut stream, request, &[]).await?;
            read_message(&mut stream).await
        };
        match crate::sandboxes::answer(timeout(AGENT_GRACE, asking).await)? {
            (Response::Started, _) => Ok(stream),
            _ => Err(unexpected()),
        }
    }
}

fn left_ms(deadline: Instant) -> u32 {
    let left = deadline.saturating_duration_since(Instant::now());
    u32::try_from(left.as_millis()).unwrap_or(u32::MAX)
}

/// How much of this is complete UTF-8, or not UTF-8 at all.
fn whole_characters(bytes: &[u8]) -> usize {
    // A character has at most four bytes, so only the last three can be the start of a longer one.
    let from = bytes.len().saturating_sub(3);
    for at in (from..bytes.len()).rev() {
        let length = match bytes[at] {
            0b1100_0000..=0b1101_1111 => 2,
            0b1110_0000..=0b1110_1111 => 3,
            0b1111_0000..=0b1111_0111 => 4,
            0b1000_0000..=0b1011_1111 => continue,
            _ => 1,
        };
        return if at + length > bytes.len() {
            at
        } else {
            bytes.len()
        };
    }
    bytes.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn characters_are_never_cut_in_half() {
        let text = "aé€😀".as_bytes();
        for (length, whole) in [
            (0, 0),
            (1, 1),
            (2, 1),
            (3, 3),
            (4, 3),
            (5, 3),
            (6, 6),
            (7, 6),
            (8, 6),
            (9, 6),
            (10, 10),
        ] {
            assert_eq!(whole_characters(&text[..length]), whole, "{length}");
        }
        // This is no text, so waiting for more wouldn't help.
        assert_eq!(whole_characters(&[0x80, 0x80, 0x80, 0x80]), 4);
    }
}
