//! The command-line client for a bloodbox server.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::process::ExitCode;
use std::time::Duration;

use bloodbox_agent::protocol::{MAX_FILE_BYTES, Process};
use clap::{Args, Subcommand};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use ureq::http::{Request, Response};
use ureq::{Agent, Body};

use crate::live::Output;
use crate::outbound::Secret;
use crate::sandboxes::CommandResult;
use crate::shell;
use crate::store::{Sandbox, Snapshot};

/// Longer than the longest command a server runs.
const TIMEOUT: Duration = Duration::from_mins(11);
const MAX_ANSWER_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Subcommand)]
pub enum Command {
    /// Run the server (this is the default)
    Serve,
    /// Create a sandbox and print its ID
    Create(Create),
    /// List sandboxes
    Ls,
    /// Run a command in a sandbox and exit with its exit code
    Exec(Exec),
    /// Open a shell in a sandbox. It ends when you type `exit`
    Shell { id: String },
    /// Start a program in the background and print its number
    Start(Start),
    /// List background programs
    Ps { id: String },
    /// Print the output of a background program
    Logs {
        id: String,
        process: u32,
        /// Wait for more until the program ends
        #[arg(short, long)]
        follow: bool,
    },
    /// Stop a background program and everything it started
    Stop { id: String, process: u32 },
    /// Print a secret link to a web server in a sandbox. Anyone with the link can open it
    Share {
        id: String,
        port: u16,
        /// Remove the link
        #[arg(long)]
        remove: bool,
    },
    /// Copy a file. One side is a path in a sandbox, like `ID:/work/file`
    Cp { from: String, to: String },
    /// Keep a sandbox for at least this many minutes from now
    Extend { id: String, minutes: u32 },
    /// Save a sandbox with its memory and free its CPUs and memory
    Pause { id: String },
    /// Continue a paused sandbox
    Resume {
        id: String,
        /// Minutes until the sandbox is deleted
        #[arg(long, default_value_t = 30)]
        minutes: u32,
    },
    /// Copy a running sandbox, with its files and running programs, and print the new IDs
    Fork {
        id: String,
        /// How many copies to make
        #[arg(short = 'n', long, default_value_t = 1)]
        count: u32,
        /// Minutes until the copies are deleted
        #[arg(long, default_value_t = 30)]
        minutes: u32,
    },
    /// Save, list and delete snapshots
    #[command(subcommand)]
    Snapshot(SnapshotCommand),
    /// Delete sandboxes
    Rm {
        #[arg(required = true)]
        ids: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum SnapshotCommand {
    /// Save a copy of a running sandbox and print the snapshot's ID
    Save {
        id: String,
        #[arg(long, default_value = "")]
        name: String,
    },
    /// List snapshots
    Ls,
    /// Delete snapshots
    Rm {
        #[arg(required = true)]
        ids: Vec<String>,
    },
}

#[derive(Args)]
pub struct Create {
    #[arg(long, default_value = "")]
    name: String,
    /// The image to start from [default: default]
    #[arg(long)]
    image: Option<String>,
    /// [default: 1]
    #[arg(long)]
    cpus: Option<u32>,
    /// Memory in MB [default: 512]
    #[arg(long)]
    memory: Option<u32>,
    /// Start from this snapshot, which already decides the image, size and internet access
    #[arg(long, conflicts_with_all = ["image", "cpus", "memory", "no_internet"])]
    snapshot: Option<String>,
    /// Minutes until the sandbox is deleted
    #[arg(long, default_value_t = 30)]
    minutes: u32,
    /// Pause the sandbox instead of deleting it when its time is up
    #[arg(long)]
    pause_on_timeout: bool,
    /// Start without internet access
    #[arg(long)]
    no_internet: bool,
    /// Only allow this host, like example.com or *.example.com. Can be repeated
    #[arg(long, conflicts_with = "no_internet")]
    allow_host: Vec<String>,
    /// Add a header to requests for a host, without showing it to the sandbox. `NAME` is an environment
    /// variable of this command, so the value doesn't end up in your shell history. Can be repeated
    #[arg(long, value_name = "HOST:HEADER=NAME", value_parser = parse_secret)]
    secret: Vec<Secret>,
}

#[derive(Args)]
pub struct Exec {
    id: String,
    /// Set an environment variable, like NAME=value
    #[arg(short, long, value_parser = parse_env)]
    env: Vec<(String, String)>,
    /// The folder to run in
    #[arg(short, long)]
    cwd: Option<String>,
    /// Seconds until the command is stopped
    #[arg(short, long, default_value_t = 60, value_parser = clap::value_parser!(u32).range(1..=600))]
    timeout: u32,
    /// The command. Several words are run as they are; a single one can be a whole shell script
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<String>,
}

#[derive(Args)]
pub struct Start {
    id: String,
    /// Set an environment variable, like NAME=value
    #[arg(short, long, value_parser = parse_env)]
    env: Vec<(String, String)>,
    /// The folder to run in
    #[arg(short, long)]
    cwd: Option<String>,
    /// The command. One argument is run as a shell script, and several are passed on unchanged
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<String>,
}

fn parse_secret(text: &str) -> Result<Secret, String> {
    let parts = text
        .split_once(':')
        .and_then(|(host, rest)| Some((host, rest.split_once('=')?)));
    let (host, (header, name)) = parts.ok_or("use HOST:HEADER=NAME")?;
    let value = env::var(name).map_err(|_| format!("the environment variable {name} isn't set"))?;
    Ok(Secret {
        host: host.to_owned(),
        header: header.to_owned(),
        value,
    })
}

fn parse_env(text: &str) -> Result<(String, String), String> {
    let (name, value) = text.split_once('=').ok_or("use NAME=value")?;
    Ok((name.to_owned(), value.to_owned()))
}

type Result<T, E = String> = std::result::Result<T, E>;

struct Client {
    agent: Agent,
    url: String,
    key: String,
}

/// Looks at the whole host, because `http://localhost:80@example.com` leads to example.com.
fn is_local(url: &str) -> bool {
    let authority = url
        .strip_prefix("http://")
        .and_then(|rest| rest.split('/').next())
        .unwrap_or_default();
    ["127.0.0.1", "localhost", "[::1]"].iter().any(|host| {
        let port = authority.strip_prefix(host);
        port.is_some_and(|port| {
            let digits = port.strip_prefix(':').unwrap_or_default();
            port.is_empty() || digits.parse::<u16>().is_ok()
        })
    })
}

impl Client {
    fn from_env() -> Result<Self> {
        let url = env::var("BLOODBOX_URL").unwrap_or_else(|_| "http://127.0.0.1:8080".into());
        let key = env::var("BLOODBOX_API_KEY")
            .map_err(|_| "set BLOODBOX_API_KEY to your server's key")?;
        if !url.starts_with("https://") && !is_local(&url) {
            return Err(
                "BLOODBOX_URL must start with https://, or your key could be read on the way"
                    .into(),
            );
        }
        let config = Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(TIMEOUT))
            // A redirect could send files or commands somewhere else.
            .max_redirects(0)
            .build();
        Ok(Self {
            agent: config.into(),
            url: url.trim_end_matches('/').to_owned(),
            key,
        })
    }

    fn send(&self, method: &str, path: &str, body: &[u8]) -> Result<Vec<u8>> {
        #[derive(Deserialize)]
        struct Problem {
            message: String,
        }
        let request = Request::builder()
            .method(method)
            .uri(format!("{}/v1{path}", self.url))
            .header("Authorization", format!("Bearer {}", self.key))
            .body(body)
            .map_err(|error| format!("BLOODBOX_URL or BLOODBOX_API_KEY isn't valid: {error}"))?;
        let mut response: Response<Body> = self
            .agent
            .run(request)
            .map_err(|error| format!("could not reach {}: {error}", self.url))?;
        let status = response.status();
        let answer = response
            .body_mut()
            .with_config()
            .limit(MAX_ANSWER_BYTES)
            .read_to_vec()
            .map_err(|error| format!("could not read the answer: {error}"))?;
        if status.is_success() {
            return Ok(answer);
        }
        let problem = serde_json::from_slice::<Problem>(&answer);
        Err(problem.map_or_else(
            |_| format!("the server answered {status}"),
            |found| found.message,
        ))
    }

    fn json<T: DeserializeOwned>(&self, method: &str, path: &str, body: &Value) -> Result<T> {
        let body = if body.is_null() {
            Vec::new()
        } else {
            body.to_string().into_bytes()
        };
        let answer = self.send(method, path, &body)?;
        serde_json::from_slice(&answer).map_err(|error| format!("unexpected answer: {error}"))
    }
}

/// Runs a client command. `Serve` isn't one.
#[must_use]
pub fn run(command: Command) -> ExitCode {
    match try_run(command) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("bloodbox: {error}");
            ExitCode::FAILURE
        }
    }
}

fn try_run(command: Command) -> Result<ExitCode> {
    let client = Client::from_env()?;
    match command {
        Command::Serve => return Err("serve isn't a client command".into()),
        Command::Create(new) => {
            let mut body = json!({
                "name": new.name,
                "image": new.image,
                "cpus": new.cpus,
                "memory_mb": new.memory,
                "timeout_minutes": new.minutes,
                "snapshot": new.snapshot,
            });
            if new.pause_on_timeout {
                body["pause_on_timeout"] = true.into();
            }
            if new.no_internet {
                body["internet"] = false.into();
            }
            if !new.allow_host.is_empty() {
                body["allow_hosts"] = json!(new.allow_host);
            }
            if !new.secret.is_empty() {
                let with_values = |secret: &Secret| json!({ "host": secret.host, "header": secret.header, "value": secret.value });
                body["secrets"] = new.secret.iter().map(with_values).collect();
            }
            let made: Sandbox = client.json("POST", "/sandboxes", &body)?;
            println!("{}", made.id);
        }
        Command::Ls => {
            let all: Vec<Sandbox> = client.json("GET", "/sandboxes", &Value::Null)?;
            println!(
                "{:<32}  {:<16}  {:<8}  {:>4}  {:>6}  EXPIRES",
                "ID", "NAME", "STATE", "CPUS", "MB"
            );
            for found in all {
                let Sandbox {
                    id,
                    name,
                    state,
                    cpus,
                    memory_mb,
                    expires_at,
                    ..
                } = found;
                println!(
                    "{id:<32}  {name:<16}  {:<8}  {cpus:>4}  {memory_mb:>6}  {expires_at}",
                    state.as_str()
                );
            }
        }
        Command::Exec(exec) => return run_command(&client, exec),
        Command::Shell { id } => return shell::run(&client.url, &client.key, &sandbox(&id)),
        command @ (Command::Start(_)
        | Command::Ps { .. }
        | Command::Logs { .. }
        | Command::Stop { .. }) => programs(&client, command)?,
        Command::Share { id, port, remove } => {
            let path = format!("{}/ports", sandbox(&id));
            if remove {
                client.send("DELETE", &format!("{path}/{port}"), &[])?;
            } else {
                let shared: Value = client.json("POST", &path, &json!({ "port": port }))?;
                println!("{}", shared["url"].as_str().unwrap_or_default());
            }
        }
        Command::Cp { from, to } => copy(&client, &from, &to)?,
        Command::Extend { id, minutes } => {
            let body = json!({ "timeout_minutes": minutes });
            let path = format!("{}/extend", sandbox(&id));
            let found: Sandbox = client.json("POST", &path, &body)?;
            println!("{}", found.expires_at);
        }
        Command::Pause { id } => {
            client.send("POST", &format!("{}/pause", sandbox(&id)), &[])?;
        }
        Command::Resume { id, minutes } => {
            let body = json!({ "timeout_minutes": minutes });
            let path = format!("{}/resume", sandbox(&id));
            let found: Sandbox = client.json("POST", &path, &body)?;
            println!("{}", found.expires_at);
        }
        Command::Fork { id, count, minutes } => {
            let body = json!({ "count": count, "timeout_minutes": minutes });
            let path = format!("{}/fork", sandbox(&id));
            for made in client.json::<Vec<Sandbox>>("POST", &path, &body)? {
                println!("{}", made.id);
            }
        }
        Command::Snapshot(command) => snapshots(&client, command)?,
        Command::Rm { ids } => {
            for id in ids {
                client.send("DELETE", &sandbox(&id), &[])?;
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn snapshots(client: &Client, command: SnapshotCommand) -> Result<()> {
    match command {
        SnapshotCommand::Save { id, name } => {
            let path = format!("{}/snapshot", sandbox(&id));
            let made: Snapshot = client.json("POST", &path, &json!({ "name": name }))?;
            println!("{}", made.id);
        }
        SnapshotCommand::Ls => {
            let all: Vec<Snapshot> = client.json("GET", "/snapshots", &Value::Null)?;
            println!(
                "{:<32}  {:<16}  {:>4}  {:>6}  SAVED",
                "ID", "NAME", "CPUS", "MB"
            );
            for found in all {
                println!(
                    "{:<32}  {:<16}  {:>4}  {:>6}  {}",
                    found.id, found.name, found.cpus, found.memory_mb, found.created_at
                );
            }
        }
        SnapshotCommand::Rm { ids } => {
            for id in ids {
                client.send("DELETE", &format!("/snapshots/{}", encode(&id)), &[])?;
            }
        }
    }
    Ok(())
}

/// The API path of a sandbox.
fn sandbox(id: &str) -> String {
    format!("/sandboxes/{}", encode(id))
}

fn run_command(client: &Client, exec: Exec) -> Result<ExitCode> {
    let command = shell_command(&exec.command);
    let body = json!({
        "command": command,
        "env": exec.env.into_iter().collect::<BTreeMap<_, _>>(),
        "cwd": exec.cwd,
        "timeout_seconds": exec.timeout,
    });
    let path = format!("{}/exec", sandbox(&exec.id));
    let result: CommandResult = client.json("POST", &path, &body)?;
    // Unlike `print!`, this doesn't panic if nobody reads the output anymore.
    print(io::stdout(), &result.stdout)?;
    print(io::stderr(), &result.stderr)?;
    if result.truncated {
        eprintln!("bloodbox: some output was cut off");
    }
    if result.timed_out {
        eprintln!(
            "bloodbox: the command was stopped after {} seconds",
            exec.timeout
        );
        return Ok(ExitCode::from(124)); // Like timeout(1).
    }
    let code = result.exit_code.and_then(|code| u8::try_from(code).ok());
    Ok(code.map_or(ExitCode::FAILURE, ExitCode::from))
}

/// The commands for background programs.
fn programs(client: &Client, command: Command) -> Result<()> {
    match command {
        Command::Start(new) => {
            let body = json!({
                "command": shell_command(&new.command),
                "env": new.env.into_iter().collect::<BTreeMap<_, _>>(),
                "cwd": new.cwd,
            });
            let path = format!("{}/processes", sandbox(&new.id));
            println!("{}", client.json::<Process>("POST", &path, &body)?.id);
        }
        Command::Ps { id } => {
            let path = format!("{}/processes", sandbox(&id));
            println!("{:>4}  {:<10}  COMMAND", "ID", "STATE");
            for found in client.json::<Vec<Process>>("GET", &path, &Value::Null)? {
                let state = match (found.running, found.exit_code) {
                    (true, _) => "running".to_owned(),
                    (false, Some(code)) => format!("exit {code}"),
                    (false, None) => "killed".to_owned(),
                };
                println!("{:>4}  {state:<10}  {}", found.id, found.command);
            }
        }
        Command::Logs {
            id,
            process,
            follow,
        } => logs(
            client,
            &format!("{}/processes/{process}", sandbox(&id)),
            follow,
        )?,
        Command::Stop { id, process } => {
            let path = format!("{}/processes/{process}", sandbox(&id));
            client.send("DELETE", &path, &[])?;
        }
        _ => return Err("this isn't about a program".into()),
    }
    Ok(())
}

fn print(mut to: impl Write, text: &str) -> Result<()> {
    to.write_all(text.as_bytes())
        .and_then(|()| to.flush())
        .map_err(|error| error.to_string())
}

/// Asks for the next part of the output again and again.
fn logs(client: &Client, path: &str, follow: bool) -> Result<()> {
    let mut stdout = io::stdout().lock();
    let mut offset = 0;
    let wait = if follow { 20 } else { 0 };
    loop {
        let path = format!("{path}?offset={offset}&wait_seconds={wait}");
        let next: Output = client.json("GET", &path, &Value::Null)?;
        print(&mut stdout, &next.output)?;
        if next.output.is_empty() && !(follow && next.process.running) {
            return Ok(());
        }
        offset = next.next_offset;
    }
}

fn copy(client: &Client, from: &str, to: &str) -> Result<()> {
    match (remote(from), remote(to)) {
        (Some(from), None) => {
            let body = client.send("GET", &from, &[])?;
            if to == "-" {
                let mut stdout = io::stdout().lock();
                stdout.write_all(&body).map_err(|error| error.to_string())
            } else {
                fs::write(to, body).map_err(|error| format!("{to}: {error}"))
            }
        }
        (None, Some(to)) => {
            let body = if from == "-" {
                let stdin = io::stdin().lock();
                if stdin.is_terminal() {
                    return Err("there is nothing on stdin".into());
                }
                read_limited(stdin)
            } else {
                fs::File::open(from).and_then(read_limited)
            };
            let body = body.map_err(|error| format!("{from}: {error}"))?;
            client.send("PUT", &to, &body).map(drop)
        }
        _ => Err("one side must be a path in a sandbox, like ID:/work/file".into()),
    }
}

fn read_limited(from: impl Read) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    from.take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut body)?;
    if body.len() > MAX_FILE_BYTES {
        return Err(io::Error::other("files can be up to 5 MB"));
    }
    Ok(body)
}

/// Turns `ID:/path` into its API path. Returns `None` for local paths.
fn remote(text: &str) -> Option<String> {
    let (id, path) = text.split_once(":/")?;
    let is_id = id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit());
    is_id.then(|| format!("{}/files?path={}", sandbox(id), encode(&format!("/{path}"))))
}

/// Percent-encodes everything that isn't always safe in a URL.
fn encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

/// One argument is a script. Several are a program and its arguments.
fn shell_command(words: &[String]) -> String {
    match words {
        [script] => script.clone(),
        words => {
            let quoted: Vec<_> = words.iter().map(|word| quote(word)).collect();
            quoted.join(" ")
        }
    }
}

/// Quotes a word for `/bin/sh`.
fn quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_only_goes_to_this_machine_without_https() {
        for url in [
            "http://127.0.0.1",
            "http://localhost:8080/",
            "http://[::1]:8080",
        ] {
            assert!(is_local(url), "{url}");
        }
        for url in [
            "http://localhost:8080@example.com",
            "http://localhost:@example.com/",
            "http://localhost.example.com",
            "http://127.0.0.1?@example.com",
            "http://example.com",
        ] {
            assert!(!is_local(url), "{url}");
        }
    }

    #[test]
    fn sandbox_paths_are_recognized_and_encoded() {
        let id = "0123456789abcdef0123456789abcdef";
        let path = format!("/sandboxes/{id}/files?path=%2Fwork%2Fa%20b%26c");
        assert_eq!(remote(&format!("{id}:/work/a b&c")), Some(path));
        for local in ["/work/file", "file", "./a:/b", ":/a", "C:/file"] {
            assert_eq!(remote(local), None, "{local}");
        }
    }

    #[test]
    fn words_survive_the_shell() {
        assert_eq!(quote("it's $HOME"), r"'it'\''s $HOME'");
    }
}
