#![allow(clippy::unwrap_used)] // A failed unwrap is a failed test.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use bloodbox_agent::Background;
use bloodbox_agent::protocol::{
    Command, ErrorKind, MAX_FILE_BYTES, MAX_OUTPUT_BYTES, Process, Request, Response, Size,
    TerminalFrame, read_message, write_message,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::task::JoinHandle;

trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}

/// Connects to an agent in this process. With `AGENT_SOCKET`, connects to one that already runs there instead, so
/// these tests also work for the Blood version.
async fn connect(background: &Background) -> (Box<dyn Stream>, JoinHandle<std::io::Result<()>>) {
    if let Ok(socket) = std::env::var("AGENT_SOCKET") {
        let stream = tokio::net::UnixStream::connect(socket).await.unwrap();
        return (Box::new(stream), tokio::spawn(async { Ok(()) }));
    }
    let (here, there) = tokio::io::duplex(64 * 1024);
    let background = background.clone();
    let agent = tokio::spawn(async move { bloodbox_agent::serve(there, &background).await });
    (Box::new(here), agent)
}

async fn ask(request: Request, body: &[u8]) -> (Response, Vec<u8>) {
    ask_agent(&Background::default(), request, body).await
}

async fn ask_agent(background: &Background, request: Request, body: &[u8]) -> (Response, Vec<u8>) {
    let (mut here, agent) = connect(background).await;
    write_message(&mut here, &request, body).await.unwrap();
    let answer = read_message(&mut here).await.unwrap();
    agent.await.unwrap().unwrap();
    answer
}

fn command(command: &str) -> Command {
    Command {
        command: command.into(),
        env: BTreeMap::new(),
        cwd: None,
        timeout_seconds: 10,
    }
}

async fn run(command: Command) -> (Option<i32>, bool, bool, String, String) {
    let (response, body) = ask(Request::Exec(command), b"").await;
    let Response::Exec {
        exit_code,
        timed_out,
        truncated,
        stdout_bytes,
    } = response
    else {
        panic!("{response:?}")
    };
    let (stdout, stderr) = body.split_at(stdout_bytes);
    let text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).unwrap();
    (exit_code, timed_out, truncated, text(stdout), text(stderr))
}

#[tokio::test]
async fn a_command_returns_its_output_and_exit_code() {
    let answer = run(command("echo out; echo err >&2; exit 3")).await;
    assert_eq!(
        answer,
        (Some(3), false, false, "out\n".into(), "err\n".into())
    );
}

#[tokio::test]
async fn a_command_gets_its_environment_and_folder() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("here"), "").unwrap();
    let answer = run(Command {
        env: BTreeMap::from([("NAME".into(), "a b".into())]),
        cwd: Some(folder.path().to_str().unwrap().into()),
        ..command("echo \"$NAME\"; ls")
    });
    assert_eq!(answer.await.3, "a b\nhere\n");
}

#[tokio::test]
async fn a_slow_command_and_its_children_are_killed() {
    let folder = tempfile::tempdir().unwrap();
    let late = folder.path().join("late");
    let started = Instant::now();
    let answer = run(Command {
        timeout_seconds: 1,
        ..command(&format!(
            "echo before; (sleep 2; touch {}) & sleep 30",
            late.display()
        ))
    })
    .await;
    assert_eq!(
        (answer.0, answer.1, answer.3.as_str()),
        (None, true, "before\n")
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!late.exists(), "the child kept running");
}

#[tokio::test]
async fn a_background_process_does_not_hold_up_the_answer() {
    let started = Instant::now();
    let answer = run(command("sleep 5 & echo done")).await;
    assert_eq!((answer.0, answer.3.as_str()), (Some(0), "done\n"));
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn too_much_output_is_cut_off() {
    let answer = run(command(
        "head -c 3000000 /dev/zero | tr '\\0' x; echo end >&2",
    ))
    .await;
    assert_eq!((answer.0, answer.2), (Some(0), true));
    assert_eq!(answer.3.len(), MAX_OUTPUT_BYTES);
    assert_eq!(answer.4, "end\n");
}

#[tokio::test]
async fn files_can_be_written_read_and_listed() {
    let folder = tempfile::tempdir().unwrap();
    let path = |name: &str| folder.path().join(name).to_str().unwrap().to_owned();
    let body = [0, 159, 146, 150];
    let written = ask(
        Request::WriteFile {
            path: path("a/b.bin"),
        },
        &body,
    )
    .await;
    assert_eq!(written.0, Response::Written);
    let read = ask(
        Request::ReadFile {
            path: path("a/b.bin"),
        },
        b"",
    )
    .await;
    assert_eq!(read, (Response::File, body.to_vec()));

    let (Response::Files { entries }, _) = ask(Request::ListFiles { path: path("a") }, b"").await
    else {
        panic!()
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(
        (
            entries[0].name.as_str(),
            entries[0].is_dir,
            entries[0].bytes
        ),
        ("b.bin", false, 4)
    );
}

#[tokio::test]
async fn a_failed_write_keeps_the_old_file_and_leaves_nothing_behind() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("file");
    std::fs::write(&path, "old").unwrap();
    std::fs::set_permissions(folder.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
    let request = Request::WriteFile {
        path: path.to_str().unwrap().into(),
    };
    let (response, _) = ask(request.clone(), b"new").await;
    std::fs::set_permissions(folder.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(matches!(response, Response::Error { .. }));
    assert_eq!(std::fs::read(&path).unwrap(), b"old");

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let link = folder.path().join("link");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    let request = Request::WriteFile {
        path: link.to_str().unwrap().into(),
    };
    assert_eq!(ask(request, b"new").await.0, Response::Written);
    assert_eq!(std::fs::read(&path).unwrap(), b"new");
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert!(link.is_symlink());
    assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 2);

    std::fs::remove_file(&path).unwrap();
    let request = Request::WriteFile {
        path: link.to_str().unwrap().into(),
    };
    let (response, _) = ask(request, b"new").await;
    assert!(matches!(
        response,
        Response::Error {
            kind: ErrorKind::Invalid,
            ..
        }
    ));
    assert!(link.is_symlink());
}

#[tokio::test]
async fn reading_a_pipe_without_a_writer_fails_right_away() {
    let folder = tempfile::tempdir().unwrap();
    let pipe = folder.path().join("pipe");
    let made = std::process::Command::new("mkfifo")
        .arg(&pipe)
        .status()
        .unwrap();
    assert!(made.success());
    let request = Request::ReadFile {
        path: pipe.to_str().unwrap().into(),
    };
    let asking = tokio::time::timeout(Duration::from_secs(2), ask(request, b""));
    assert!(matches!(
        asking.await.unwrap().0,
        Response::Error {
            kind: ErrorKind::Invalid,
            ..
        }
    ));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_child_in_its_own_group_is_killed_too() {
    let folder = tempfile::tempdir().unwrap();
    let late = folder.path().join("late");
    let script = format!("timeout 30 sh -c 'sleep 2; touch {}'", late.display());
    let answer = run(Command {
        timeout_seconds: 1,
        ..command(&script)
    })
    .await;
    assert!(answer.1);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!late.exists(), "the child kept running");
}

#[tokio::test]
async fn file_problems_are_reported() {
    let folder = tempfile::tempdir().unwrap();
    let path = |name: &str| folder.path().join(name).to_str().unwrap().to_owned();
    let big = std::fs::File::create(path("big")).unwrap();
    big.set_len(MAX_FILE_BYTES as u64 + 1).unwrap();
    for (request, wanted) in [
        (
            Request::ReadFile {
                path: path("missing"),
            },
            ErrorKind::NotFound,
        ),
        (
            Request::ListFiles {
                path: path("missing"),
            },
            ErrorKind::NotFound,
        ),
        (Request::ReadFile { path: path("") }, ErrorKind::Invalid),
        (Request::ReadFile { path: path("big") }, ErrorKind::Invalid),
        (
            Request::ReadFile {
                path: "/dev/zero".into(),
            },
            ErrorKind::Invalid,
        ),
        (
            Request::WriteFile {
                path: "/dev/null".into(),
            },
            ErrorKind::Invalid,
        ),
        (Request::ListFiles { path: path("big") }, ErrorKind::Invalid),
    ] {
        let (response, _) = ask(request.clone(), b"").await;
        let Response::Error { kind, .. } = response else {
            panic!("{request:?}: {response:?}")
        };
        assert_eq!(kind, wanted, "{request:?}");
    }
}

#[tokio::test]
async fn a_huge_or_cut_off_message_is_refused() {
    if std::env::var("AGENT_SOCKET").is_ok() {
        // Another process can only be seen from outside: it closes the connection.
        let (mut here, _) = connect(&Background::default()).await;
        here.write_u32(u32::MAX).await.unwrap();
        assert_eq!(here.read(&mut [0; 1]).await.unwrap_or(0), 0);
        return;
    }
    let (mut here, agent) = connect(&Background::default()).await;
    here.write_u32(u32::MAX).await.unwrap();
    assert!(agent.await.unwrap().is_err());

    let (mut here, agent) = connect(&Background::default()).await;
    here.write_u32(10).await.unwrap();
    here.write_all(b"abc").await.unwrap();
    drop(here);
    assert!(agent.await.unwrap().is_err());
}

/// A sandbox's agent, for tests that send several requests.
#[derive(Default)]
struct Agent(Background);

impl Agent {
    async fn ask(&self, request: Request) -> (Response, Vec<u8>) {
        ask_agent(&self.0, request, b"").await
    }

    async fn start(&self, script: &str) -> u32 {
        let answer = self.ask(Request::StartProcess(command(script))).await;
        let Response::Process(started) = answer.0 else {
            panic!("{answer:?}")
        };
        assert!(started.running);
        started.id
    }

    async fn read(&self, id: u32, offset: u64, wait_ms: u32) -> (Process, u64, String) {
        let request = Request::ReadProcess {
            id,
            offset,
            wait_ms,
        };
        let (response, body) = self.ask(request).await;
        let Response::ProcessOutput { process, offset } = response else {
            panic!("{response:?}")
        };
        (process, offset, String::from_utf8(body).unwrap())
    }
}

#[tokio::test]
async fn a_background_program_can_be_followed_until_it_ends() {
    let agent = Agent::default();
    let id = agent
        .start("echo one; sleep 0.3; echo two >&2; exit 4")
        .await;
    let (process, offset, output) = agent.read(id, 0, 5000).await;
    assert_eq!(
        (process.running, offset, output.as_str()),
        (true, 0, "one\n")
    );
    // Nothing new yet, so this waits.
    let (_, offset, output) = agent.read(id, 4, 5000).await;
    assert_eq!((offset, output.as_str()), (4, "two\n"));
    let (process, _, output) = agent.read(id, 8, 5000).await;
    assert_eq!((process.exit_code, output.as_str()), (Some(4), ""));
    // It can be read again.
    assert_eq!(agent.read(id, 0, 0).await.2, "one\ntwo\n");
}

#[tokio::test]
async fn waiting_for_output_ends_in_time() {
    let agent = Agent::default();
    let id = agent.start("sleep 20").await;
    let started = Instant::now();
    let (process, offset, output) = agent.read(id, 7, 100).await;
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!((process.running, offset, output.as_str()), (true, 7, ""));
    agent.ask(Request::StopProcess { id }).await;
}

#[tokio::test]
async fn stopping_a_background_program_ends_everything_it_started() {
    let folder = tempfile::tempdir().unwrap();
    let late = folder.path().join("late");
    let agent = Agent::default();
    let script = format!("(sleep 1; touch {}) & echo up; wait", late.display());
    let id = agent.start(&script).await;
    assert_eq!(agent.read(id, 0, 5000).await.2, "up\n");
    let (response, _) = agent.ask(Request::StopProcess { id }).await;
    let Response::Process(stopped) = response else {
        panic!("{response:?}")
    };
    assert_eq!((stopped.running, stopped.exit_code), (false, None));
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(!late.exists());
    // Stopping it again changes nothing.
    let again = agent.ask(Request::StopProcess { id }).await;
    assert_eq!(again.0, Response::Process(stopped));
}

#[tokio::test]
async fn a_program_whose_launcher_exited_still_runs_and_can_be_stopped() {
    let agent = Agent::default();
    let id = agent.start("sleep 30 & echo up; exit 3").await;
    assert_eq!(agent.read(id, 0, 5000).await.2, "up\n");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(agent.read(id, 0, 0).await.0.running);
    let (response, _) = agent.ask(Request::StopProcess { id }).await;
    let Response::Process(stopped) = response else {
        panic!("{response:?}")
    };
    assert_eq!((stopped.running, stopped.exit_code), (false, Some(3)));
}

#[tokio::test]
async fn both_outputs_stay_in_order() {
    let agent = Agent::default();
    let script = "for i in 1 2 3 4 5 6 7 8 9; do echo o$i; echo e$i >&2; done";
    let id = agent.start(script).await;
    while agent.read(id, u64::MAX / 2, 100).await.0.running {}
    let wanted: Vec<_> = (1..10).map(|i| format!("o{i}\ne{i}\n")).collect();
    assert_eq!(agent.read(id, 0, 0).await.2, wanted.concat());
}

#[tokio::test]
async fn only_the_newest_output_is_kept() {
    let agent = Agent::default();
    let id = agent
        .start("head -c 5000000 /dev/zero | tr '\\0' x; echo end")
        .await;
    let mut next = 0;
    let mut all = String::new();
    loop {
        let (process, offset, output) = agent.read(id, next, 5000).await;
        if !process.running && output.is_empty() {
            break;
        }
        next = offset + output.len() as u64;
        all = output;
    }
    assert_eq!(next, 5_000_004);
    assert!(all.ends_with("end\n"));
    let (_, oldest, output) = agent.read(id, 0, 0).await;
    assert!(oldest >= 5_000_004 - 2 * MAX_OUTPUT_BYTES as u64);
    assert!(!output.is_empty());
}

#[tokio::test]
async fn background_programs_are_limited_and_old_ones_forgotten() {
    let agent = Agent::default();
    let first = agent.start("true").await;
    while agent.read(first, 0, 100).await.0.running {}
    let running: Vec<u32> = {
        let mut ids = Vec::new();
        for _ in 0..32 {
            ids.push(agent.start("sleep 20").await);
        }
        ids
    };
    let (refused, _) = agent.ask(Request::StartProcess(command("true"))).await;
    let kind = ErrorKind::Invalid;
    assert!(matches!(refused, Response::Error { kind: found, .. } if found == kind));
    for id in running {
        agent.ask(Request::StopProcess { id }).await;
    }
    agent.start("true").await;
    let (response, _) = agent.ask(Request::ListProcesses).await;
    let Response::Processes { all } = response else {
        panic!("{response:?}")
    };
    assert_eq!(all.len(), 32);
    assert!(all.iter().all(|process| process.id != first));
}

#[tokio::test]
async fn a_program_that_listens_can_be_reached() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut client, _) = listener.accept().await.unwrap();
        let (mut from, mut to) = client.split();
        tokio::io::copy(&mut from, &mut to).await.unwrap();
    });
    let (mut here, _agent) = connect(&Background::default()).await;
    write_message(&mut here, &Request::Connect { port }, b"")
        .await
        .unwrap();
    let (answer, _): (Response, _) = read_message(&mut here).await.unwrap();
    assert_eq!(answer, Response::Started);
    here.write_all(b"hello").await.unwrap();
    let mut echoed = [0; 5];
    here.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"hello");

    let (refused, _) = ask(Request::Connect { port: 1 }, b"").await;
    let kind = ErrorKind::Invalid;
    assert!(matches!(refused, Response::Error { kind: found, .. } if found == kind));
}

#[tokio::test]
async fn terminal_frames_survive_the_trip() {
    let frames = [
        TerminalFrame::Data(b"ls\n".to_vec()),
        TerminalFrame::Resize(Size { cols: 80, rows: 24 }),
        TerminalFrame::Exit(Some(-1)),
        TerminalFrame::Exit(None),
    ];
    let mut sent = Vec::new();
    for frame in &frames {
        frame.write(&mut sent).await.unwrap();
    }
    let mut received = sent.as_slice();
    for frame in &frames {
        assert_eq!(&TerminalFrame::read(&mut received).await.unwrap(), frame);
    }
    let too_long = [0, 0xff, 0xff, 0xff, 0xff];
    assert!(TerminalFrame::read(&mut too_long.as_slice()).await.is_err());
}

/// The program prints everything it reads, so the agent has to read and write at the same time.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_large_paste_does_not_freeze_a_terminal() {
    const PASTED: usize = 400_000;
    let (mut here, _agent) = connect(&Background::default()).await;
    let terminal = Request::Terminal {
        size: Size { cols: 80, rows: 24 },
        env: BTreeMap::new(),
    };
    write_message(&mut here, &terminal, b"").await.unwrap();
    let (answer, _): (Response, _) = read_message(&mut here).await.unwrap();
    assert_eq!(answer, Response::Started);
    let (mut from_agent, mut to_agent) = tokio::io::split(here);
    let start = TerminalFrame::Data(b"stty raw -echo; echo ready; sleep 1; cat\n".to_vec());
    start.write(&mut to_agent).await.unwrap();
    let mut pasting = None;
    let mut to_agent = Some(to_agent);
    let (mut count, mut shown) = (0, String::new());
    let reading = async {
        while count < PASTED {
            let TerminalFrame::Data(bytes) = TerminalFrame::read(&mut from_agent).await.unwrap()
            else {
                panic!("the terminal ended")
            };
            let text = String::from_utf8_lossy(&bytes);
            count += text.matches('x').count();
            if pasting.is_none() {
                shown.push_str(&text);
            }
            // The echo of the command has this word too, but not on a line of its own.
            if pasting.is_none() && shown.contains("ready\n") {
                let mut to_agent = to_agent.take().unwrap();
                pasting = Some(tokio::spawn(async move {
                    for part in vec![b'x'; PASTED].chunks(10_000) {
                        let frame = TerminalFrame::Data(part.to_vec());
                        frame.write(&mut to_agent).await.unwrap();
                    }
                    to_agent
                }));
            }
        }
    };
    let finished = tokio::time::timeout(Duration::from_secs(30), reading).await;
    assert!(finished.is_ok(), "only {count} bytes came back");
}

/// macOS has no `setsid` program.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_terminal_runs_a_shell() {
    let (mut here, agent) = connect(&Background::default()).await;
    let size = Size { cols: 90, rows: 30 };
    write_message(
        &mut here,
        &Request::Terminal {
            size,
            env: BTreeMap::new(),
        },
        b"",
    )
    .await
    .unwrap();
    let (answer, _): (Response, _) = read_message(&mut here).await.unwrap();
    assert_eq!(answer, Response::Started);
    TerminalFrame::Resize(Size {
        cols: 100,
        rows: 40,
    })
    .write(&mut here)
    .await
    .unwrap();
    // `tty` and Ctrl-C only work if this is the shell's own terminal.
    TerminalFrame::Data(b"stty size; tty; sleep 60\n".to_vec())
        .write(&mut here)
        .await
        .unwrap();
    let mut shown = String::new();
    let mut interrupted = false;
    let code = loop {
        match TerminalFrame::read(&mut here).await.unwrap() {
            TerminalFrame::Data(bytes) => shown.push_str(&String::from_utf8_lossy(&bytes)),
            TerminalFrame::Exit(code) => break code,
            TerminalFrame::Resize(_) => panic!("the agent never sends this"),
        }
        if !interrupted && shown.contains("/dev/pts/") {
            interrupted = true;
            // The job in the background keeps the terminal open, but must not keep the shell's exit back.
            for input in [&b"\x03"[..], b"sleep 30 & exit 5\n"] {
                tokio::time::sleep(Duration::from_millis(300)).await;
                TerminalFrame::Data(input.to_vec())
                    .write(&mut here)
                    .await
                    .unwrap();
            }
        }
    };
    assert_eq!(code, Some(5), "{shown}");
    assert!(shown.contains("40 100"), "{shown}");
    agent.await.unwrap().unwrap();
}
